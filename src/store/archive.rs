//! .tcpshow v1: magic + one gzip stream. Each record is JSON metadata, raw
//! request bytes and the two display strings, each prefixed by a little-endian
//! u32 byte count. A record with capture.grpc or capture.raw_response has a raw response block.
//! A zero metadata length ends the stream. Gzip adds a CRC.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};
use http::Version;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use time::OffsetDateTime;

use super::{
    slot_cost, CaptureMeta, Session, Store, WebSocketLog, DISPLAY_CAP, MAX_SESSIONS,
    SESSION_BUDGET, WS_COUNT, WS_FRAME_CAP, WS_PREVIEWS,
};

const MAGIC: &[u8] = b"TcpShow\x01";
const METADATA_CAP: usize = 2 * 1024 * 1024;
// Allow JSON escaping and framing overhead in addition to retained memory.
const STREAM_CAP: u64 = 2 * SESSION_BUDGET as u64;

impl Store {
    /// Preserve the original IDs. Records cleared or evicted while saving are
    /// skipped. Never hold the live store lock during compression or file I/O.
    pub fn save_archive(&self, ids: &[u64], path: &Path) -> Result<usize> {
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut file = NamedTempFile::new_in(path.parent().context("保存位置无效")?)?;
        file.write_all(MAGIC)?;
        let mut writer = GzEncoder::new(BufWriter::new(&mut file), Compression::fast());
        let mut count = 0;
        let mut heap = 0;
        let mut bytes = 4;
        for id in ids {
            let Some(session) = self.inspect(id, Session::clone) else {
                continue;
            };
            count += 1;
            heap += session.heap_bytes();
            ensure!(
                count <= MAX_SESSIONS && heap + slot_cost(count) <= SESSION_BUDGET,
                "保存期间会话内容超出缓存上限，请缩小筛选范围。"
            );
            validate_http(&session)?;
            let metadata = serde_json::to_vec(&session)?;
            let blocks = [
                (metadata.as_slice(), METADATA_CAP),
                (session.req_body.as_slice(), DISPLAY_CAP),
                (session.req_display.as_bytes(), DISPLAY_CAP),
                (session.resp_display.as_bytes(), DISPLAY_CAP),
            ];
            let response = session
                .capture
                .raw_response
                .as_ref()
                .map(|r| r.bytes.as_slice())
                .or_else(|| session.capture.grpc.as_ref().map(|g| g.response.as_slice()))
                .map(|data| (data, DISPLAY_CAP));
            for (block, cap) in blocks.into_iter().chain(response) {
                bytes += 4 + block.len() as u64;
                ensure!(
                    block.len() <= cap && bytes <= STREAM_CAP,
                    "会话文件超出大小上限。"
                );
                writer.write_all(&(block.len() as u32).to_le_bytes())?;
                writer.write_all(block)?;
            }
        }
        ensure!(count > 0, "所选会话已移除，本次没有可保存的记录。");
        writer.write_all(&0u32.to_le_bytes())?;
        writer.finish()?.flush()?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(count)
    }

    /// Loading is all-or-nothing. In particular, do not use begin(), which
    /// assigns new IDs and silently evicts earlier records on budget pressure.
    pub fn open_archive(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let info = file.metadata()?;
        ensure!(
            info.is_file() && info.len() <= STREAM_CAP * 2,
            "会话文件无效或过大。"
        );
        let mut input = BufReader::new(file);
        let mut magic = [0; MAGIC.len()];
        ensure!(
            input.read_exact(&mut magic).is_ok() && magic == MAGIC,
            "请打开支持的 TcpShow 会话文件（.tcpshow）。"
        );
        let mut decoder = GzDecoder::new(&mut input).take(STREAM_CAP + 1);
        let store = read_records(&mut decoder, SESSION_BUDGET)
            .map_err(|e| anyhow::anyhow!("无法读取会话文件 · {e}"))?;
        // Read through the gzip trailer to verify the CRC, then require EOF
        // on both sides so truncation and appended streams cannot go unnoticed.
        ensure!(
            decoder.read(&mut [0])? == 0 && decoder.limit() > 0 && input.fill_buf()?.is_empty(),
            "会话文件已损坏或包含多余数据。"
        );
        Ok(store)
    }
}

fn read_block(reader: &mut impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let size = u32::from_le_bytes(length) as usize;
    ensure!(size <= limit, "单条会话超出大小上限。");
    let mut block = vec![0; size];
    reader.read_exact(&mut block)?;
    Ok(block)
}

// Imported records may later be copied as cURL or loaded into the composer.
// Enforce the same HTTP syntax on both paths, including the absence of line
// breaks in individual header values.
fn validate_http(session: &Session) -> Result<()> {
    let url = session.url.parse::<http::Uri>().context("会话地址无效。")?;
    ensure!(
        url.scheme().is_some()
            && url.authority().is_some()
            && http::Method::from_bytes(session.method.as_bytes()).is_ok()
            && (session.status == 0 || http::StatusCode::from_u16(session.status).is_ok()),
        "会话中的 HTTP 信息无效。"
    );
    ensure!(
        [
            session.capture.websocket.is_some(),
            session.capture.grpc.is_some(),
            session.capture.raw_response.is_some()
        ]
        .into_iter()
        .filter(|present| *present)
        .count()
            <= 1,
        "会话协议冲突。"
    );
    let trailers = session
        .capture
        .grpc
        .iter()
        .flat_map(|grpc| [&grpc.request_trailers, &grpc.trailers]);
    for headers in [&session.req_headers, &session.resp_headers]
        .into_iter()
        .chain(trailers)
    {
        ensure!(
            headers.len() <= 32_768
                && headers.iter().all(|(k, v)| {
                    http::HeaderName::from_bytes(k.as_bytes()).is_ok()
                        && http::HeaderValue::from_bytes(v.as_bytes()).is_ok()
                }),
            "会话中的消息头无效。"
        );
    }
    Ok(())
}

fn read_records(reader: &mut impl Read, budget: usize) -> Result<Store> {
    let mut store = Store::with_budget(budget);
    let inner = store.inner.get_mut();
    inner.recording = false;
    loop {
        let metadata = read_block(reader, METADATA_CAP)?;
        if metadata.is_empty() {
            break;
        }
        ensure!(inner.sessions.len() < MAX_SESSIONS, "会话数量超过上限。");
        let mut session: Session = serde_json::from_slice(&metadata).context("会话元数据无效。")?;
        ensure!(
            (inner.next_id..=i64::MAX as u64).contains(&session.id)
                && (1..=i64::MAX as u64).contains(&session.updated),
            "会话编号无效或顺序错误。"
        );
        validate_http(&session)?;
        // Serde grows these vectors geometrically. Discard spare capacity
        // before charging so an archive that filled the live store still fits.
        session.req_headers.shrink_to_fit();
        session.resp_headers.shrink_to_fit();
        session.req_body = read_block(reader, DISPLAY_CAP)?;
        session.req_display = String::from_utf8(read_block(reader, DISPLAY_CAP)?)?;
        session.resp_display = String::from_utf8(read_block(reader, DISPLAY_CAP)?)?;
        if let Some(response) = &mut session.capture.raw_response {
            response.bytes = read_block(reader, DISPLAY_CAP)?;
        }
        if let Some(grpc) = &mut session.capture.grpc {
            grpc.request_trailers.shrink_to_fit();
            grpc.trailers.shrink_to_fit();
            grpc.response = read_block(reader, DISPLAY_CAP)?;
        }
        inner.heap_bytes += session.heap_bytes();
        ensure!(
            inner.heap_bytes + slot_cost(inner.sessions.len() + 1) <= budget,
            "会话内容超过缓存上限。"
        );
        inner.next_id = session.id + 1;
        inner.revision = inner.revision.max(session.updated + 1);
        inner.sessions.push_back(session);
    }
    ensure!(!inner.sessions.is_empty(), "文件中没有会话。");
    inner.sessions.shrink_to_fit();
    Ok(store)
}

// Use explicit wire values for the two foreign types that do not implement
// serde. Capture times from the proxy are UTC and retain nanosecond precision.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Capture {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    notes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_response: Option<super::RawResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_lookup: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process: Option<crate::process::ClientProcess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network: Option<super::NetworkTiming>,
    started_at_ns: i128,
    request_version: String,
    response_version: Option<String>,
    request_ready_after: Duration,
    response_headers_after: Option<Duration>,
    request_size_known: bool,
    response_size_known: bool,
    tools: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    websocket: Option<Box<WebSocketLog>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grpc: Option<Box<crate::grpc::Capture>>,
}

impl From<CaptureMeta> for Capture {
    fn from(meta: CaptureMeta) -> Self {
        Self {
            notes: meta.notes,
            raw_response: meta.raw_response,
            started_at_ns: meta.started_at.unix_timestamp_nanos(),
            request_version: format!("{:?}", meta.request_version),
            response_version: meta.response_version.map(|v| format!("{v:?}")),
            request_ready_after: meta.request_ready_after,
            response_headers_after: meta.response_headers_after,
            request_size_known: meta.request_size_known,
            response_size_known: meta.response_size_known,
            tools: meta.tools,
            process_lookup: meta.process_lookup,
            process: meta.process,
            network: meta.network,
            websocket: meta.websocket,
            grpc: meta.grpc,
        }
    }
}

impl TryFrom<Capture> for CaptureMeta {
    type Error = anyhow::Error;

    fn try_from(mut meta: Capture) -> Result<Self> {
        ensure!(meta.notes.chars().count() <= 4096, "备注太长");
        if let Some(log) = &mut meta.websocket {
            for frame in &mut log.frames {
                if !frame.compressed && frame.len > WS_FRAME_CAP as u64 {
                    frame.truncated = true;
                }
            }
            log.preview_bytes = log.frames.iter().map(|frame| frame.preview.len()).sum();
            ensure!(
                log.frames.len() <= WS_COUNT
                    && log.total >= log.frames.len() as u64
                    && log.preview_bytes <= WS_PREVIEWS
                    && log
                        .frames
                        .iter()
                        .all(|f| f.opcode <= 15 && f.preview.len() <= 3 * WS_FRAME_CAP),
                "WebSocket 帧记录无效或过大。"
            );
        }
        let version = |text: &str| match text {
            "HTTP/0.9" => Ok(Version::HTTP_09),
            "HTTP/1.0" => Ok(Version::HTTP_10),
            "HTTP/1.1" => Ok(Version::HTTP_11),
            "HTTP/2.0" => Ok(Version::HTTP_2),
            "HTTP/3.0" => Ok(Version::HTTP_3),
            _ => anyhow::bail!("不支持的 HTTP 版本。"),
        };
        Ok(Self {
            notes: meta.notes,
            tab: 0,
            raw_response: meta.raw_response,
            started_at: OffsetDateTime::from_unix_timestamp_nanos(meta.started_at_ns)?,
            request_version: version(&meta.request_version)?,
            response_version: meta.response_version.as_deref().map(version).transpose()?,
            request_ready_after: meta.request_ready_after,
            response_headers_after: meta.response_headers_after,
            request_size_known: meta.request_size_known,
            response_size_known: meta.response_size_known,
            tools: meta.tools,
            process_lookup: meta.process_lookup,
            process: meta.process,
            network: meta.network,
            websocket: meta.websocket,
            grpc: meta.grpc,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::tests::sample;
    use super::*;

    #[test]
    fn raw_http_bytes_survive_between_older_sessions_without_inventing_missing_data() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("bodies.tcpshow");
        let store = Store::new();
        let make = || sample("GET", "files.test", "/", "http://files.test/");
        let mut legacy = make();
        legacy.resp_display = "[binary]\n00 41".into();
        let a = store.begin(legacy).unwrap();
        let mut current = make();
        current.capture.raw_response = Some(crate::store::RawResponse {
            bytes: vec![0, 0xfe, 42, 0x80],
            har_decoded: false,
        });
        current.resp_truncated = true;
        let b = store.begin(current).unwrap();
        let c = store.begin(make()).unwrap();
        assert_eq!(store.save_archive(&[a, b, c], &file)?, 3);
        let loaded = Store::open_archive(&file)?;
        for id in [a, c] {
            assert_eq!(
                loaded.inspect(id, |s| s.body_bytes(true).is_none()),
                Some(true)
            );
        }
        let detail = loaded.detail(b).unwrap();
        assert!(detail.resp_truncated);
        assert_eq!(detail.raw_response.unwrap().bytes, [0, 0xfe, 42, 0x80]);
        Ok(())
    }

    #[test]
    fn grpc_binary_response_and_trailers_roundtrip_between_legacy_records() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mixed.tcpshow");
        let live = Store::new();
        let old = || sample("GET", "x", "/", "http://x/");
        let first = live.begin(old()).unwrap();
        let mut rpc = sample("POST", "x", "/svc/Call", "https://x/svc/Call");
        rpc.req_body = vec![0, 0, 0, 0, 2, 8, 42];
        rpc.capture.request_version = Version::HTTP_2;
        rpc.capture.grpc = Some(Box::new(crate::grpc::Capture {
            edited: [0, 0],
            response: vec![0xff; DISPLAY_CAP],
            web_http_decoded: false,
            request_trailers: vec![("x-custom".into(), "outbound".into())],
            trailers: vec![("grpc-status".into(), "14".into())],
        }));
        assert!(serde_json::to_vec(&rpc)?.len() < 4096);
        let second = live.begin(rpc).unwrap();
        let last = live.begin(old()).unwrap();
        live.save_archive(&[first, second, last], &path)?;
        let loaded = Store::open_archive(&path)?;
        assert_eq!(loaded.len(), 3);
        assert!(loaded.detail(first).unwrap().grpc.is_none());
        assert!(loaded.detail(last).unwrap().grpc.is_none());
        let detail = loaded.detail(second).unwrap();
        assert!(!detail.editable && detail.meta.contains("HTTP/2"));
        let grpc = detail.grpc.unwrap();
        assert_eq!(grpc.status, Some(14));
        assert_eq!(grpc.streams[0].trailers[0].1, "outbound");
        assert_eq!(grpc.streams[0].data, [0, 0, 0, 0, 2, 8, 42]);
        assert_eq!(grpc.streams[1].data, vec![0xff; DISPLAY_CAP]);
        live.finish(second, |s| {
            s.capture.grpc.as_mut().unwrap().response.push(0)
        });
        assert!(live.save_archive(&[second], &path).is_err());
        live.finish(second, |s| {
            let grpc = s.capture.grpc.as_mut().unwrap();
            grpc.response.clear();
            grpc.trailers[0].1.push_str("\r\nmalformed");
        });
        assert!(live.save_archive(&[second], &path).is_err());
        assert_eq!(Store::open_archive(&path)?.len(), 3);
        Ok(())
    }

    #[test]
    fn restores_filtered_records_including_binary_truncated_and_pending() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("会话.tcpshow");
        let live = Store::new();
        let skip = live.begin(sample("GET", "x", "/", "http://x/")).unwrap();
        let mut failed = sample("POST", "x", "/?key=secret", "https://x/?key=secret");
        failed.scheme = "https".into();
        failed.capture.started_at =
            OffsetDateTime::from_unix_timestamp_nanos(1_753_214_521_987_654_321)?;
        failed.capture.response_version = Some(Version::HTTP_2);
        failed.capture.request_ready_after = Duration::from_nanos(42);
        failed.capture.response_headers_after = Some(Duration::from_nanos(1234));
        failed.capture.request_size_known = false;
        failed.capture.tools = "弱网".into();
        failed.req_headers.push(("Cookie".into(), "k=v".into()));
        failed.resp_headers = vec![
            ("Set-Cookie".into(), "a=1".into()),
            ("Set-Cookie".into(), "a=2".into()),
        ];
        failed.status = 200;
        failed.req_body = vec![0, 0xff, 9, 0];
        failed.req_display = "[binary]\n00000000  00 ff 09 00".into();
        failed.resp_display = "进度\n".repeat(1024);
        failed.req_size = 8_123_456;
        failed.req_truncated = true;
        failed.resp_size = 998_765;
        failed.resp_truncated = true;
        failed.error = "响应中断".into();
        failed.duration = Some(Duration::from_millis(7));
        let first = live.begin(failed).unwrap();
        let pending = live.begin(sample("GET", "y", "/", "http://y/")).unwrap();
        let ids = [pending, first, first, 1000];
        assert_eq!(live.save_archive(&ids, &path)?, 2);
        let offline = Store::open_archive(&path)?;
        assert!(!offline.recording());
        assert!(live.recording());
        assert!(offline.detail(skip).is_none());
        assert_eq!(offline.filtered("scheme:https")[0].scheme, "https");
        assert_eq!(offline.detail(first).unwrap().tools, "弱网");
        for id in [first, pending] {
            let original = live.inspect(id, Session::clone).unwrap();
            let loaded = offline.inspect(id, Session::clone).unwrap();
            assert_eq!(serde_json::to_vec(&loaded)?, serde_json::to_vec(&original)?);
            assert_eq!(loaded.req_body, original.req_body);
            assert_eq!(loaded.req_display, original.req_display);
            assert_eq!(loaded.resp_display, original.resp_display);
        }
        live.clear();
        assert!(live.save_archive(&ids, &path).is_err());
        assert_eq!(Store::open_archive(&path)?.len(), 2);
        Ok(())
    }

    #[test]
    fn rejects_truncation_wrong_format_corruption_and_trailing_data() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("archive.tcpshow");
        let store = Store::new();
        let id = store.begin(sample("GET", "x", "/", "http://x/")).unwrap();
        store.save_archive(&[id], &path)?;
        let original = fs::read(&path)?;
        for length in [0, MAGIC.len(), original.len() / 2, original.len() - 1] {
            fs::write(&path, &original[..length])?;
            assert!(Store::open_archive(&path).is_err());
        }
        for index in [0, original.len() - 8] {
            let mut corrupt = original.clone();
            corrupt[index] ^= 1;
            fs::write(&path, corrupt)?;
            assert!(Store::open_archive(&path).is_err());
        }
        fs::write(&path, [original, vec![0]].concat())?;
        assert!(Store::open_archive(&path).is_err());
        Ok(())
    }

    #[test]
    fn rejects_unbounded_lengths_duplicate_ids_and_budget_overflow() -> Result<()> {
        let mut session = sample("GET", "x", "/", "http://x/");
        session.id = 3;
        session.updated = 4;
        let json = serde_json::to_vec(&session)?;
        let mut data = (json.len() as u32).to_le_bytes().to_vec();
        data.extend_from_slice(&json);
        data.extend_from_slice(&[0; 12]);
        let one = [data.clone(), vec![0; 4]].concat();
        assert!(read_records(&mut &one[..], SESSION_BUDGET).is_ok());
        assert!(read_records(&mut &one[..], slot_cost(1)).is_err());
        data.extend_from_slice(&one);
        assert!(read_records(&mut &data[..], SESSION_BUDGET).is_err());
        assert!(read_records(&mut &[0xff; 4][..], SESSION_BUDGET).is_err());
        Ok(())
    }

    #[test]
    fn invalid_record_never_replaces_an_existing_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("archive.tcpshow");
        let store = Store::new();
        let id = store.begin(sample("GET", "x", "/", "http://x/")).unwrap();
        store.save_archive(&[id], &path)?;
        let mut malformed = sample("GET", "y", "/", "http://y/");
        malformed
            .req_headers
            .push(("X-Name".into(), "a\r\nX-Injected: b".into()));
        let bad_id = store.begin(malformed).unwrap();
        assert!(store.save_archive(&[id, bad_id], &path).is_err());
        let saved = Store::open_archive(&path)?;
        assert_eq!(saved.len(), 1);
        assert!(saved.detail(id).is_some());
        Ok(())
    }
}
