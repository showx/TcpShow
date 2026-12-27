//! Read HAR 1.2 entries directly into a temporary, offline store. No request
//! is issued, and a parse error or budget overflow discards the entire import.
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose, read::DecoderReader};
use http::{HeaderName, HeaderValue, Method, StatusCode, Uri, Version};
use serde::de::{Error, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::store::{decode_for_display, CaptureMeta, Session, Store, DISPLAY_CAP, MAX_SESSIONS};

const FILE_CAP: u64 = 64 * 1024 * 1024;
const FIELD_COUNT: usize = 4096;
const HEADER_CAP: usize = 128 * 1024;
type Headers = Vec<(String, String)>;

pub fn read(path: &Path) -> Result<Store> {
    let file = File::open(path).context("无法打开 HAR 文件")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= FILE_CAP,
        "请选择不超过 64 MiB 的 HAR 文件。"
    );
    let mut reader = BufReader::new(file.take(FILE_CAP + 1));
    if reader.fill_buf()?.starts_with(&[0xef, 0xbb, 0xbf]) {
        reader.consume(3);
    }
    let document: Document = serde_json::from_reader(&mut reader)
        .map_err(|e| anyhow::anyhow!("无法读取 HAR 1.2 文件 · {e}"))?;
    ensure!(reader.get_ref().limit() > 0, "HAR 文件超过 64 MiB。");
    ensure!(document.log.version == "1.2", "只支持 HAR 1.2 文件。");
    let store = document.log.entries;
    ensure!(store.len() != 0, "HAR 文件中没有会话。");
    store.set_recording(false);
    Ok(store)
}

#[derive(Deserialize)]
struct Document {
    log: Log,
}
#[derive(Deserialize)]
struct Log {
    version: String,
    #[serde(deserialize_with = "entries")]
    entries: Store,
}

fn entries<'de, D: Deserializer<'de>>(de: D) -> Result<Store, D::Error> {
    struct Entries;
    impl<'de> Visitor<'de> for Entries {
        type Value = Store;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("HAR 会话数组")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Store, A::Error> {
            let store = Store::new();
            let mut count = 0;
            while let Some(entry) = seq.next_element::<Entry>()? {
                count += 1;
                if count > MAX_SESSIONS {
                    return Err(A::Error::custom("HAR 会话超过 10,000 条"));
                }
                let session = entry.into_session().map_err(|error| {
                    A::Error::custom(format!("第 {count} 条会话无效 · {error}"))
                })?;
                // begin() normally evicts old sessions. Never return a partial
                // snapshot if the live store's memory budget would be exceeded.
                if store.begin(session).is_none() || store.len() != count {
                    return Err(A::Error::custom("HAR 会话超过本地缓存上限"));
                }
            }
            Ok(store)
        }
    }
    de.deserialize_seq(Entries)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    started_date_time: String,
    time: f64,
    request: Request,
    response: Response,
    #[serde(default)]
    timings: Timings,
    #[serde(rename = "_captureState")]
    state: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    method: String,
    url: String,
    #[serde(default)]
    http_version: String,
    #[serde(default, deserialize_with = "fields")]
    headers: Vec<Field>,
    body_size: Option<i64>,
    post_data: Option<Content>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    status: u16,
    #[serde(default)]
    http_version: String,
    #[serde(default, deserialize_with = "fields")]
    headers: Vec<Field>,
    body_size: Option<i64>,
    #[serde(default)]
    content: Content,
}

#[derive(Default, Deserialize)]
struct Timings {
    blocked: Option<f64>,
    dns: Option<f64>,
    connect: Option<f64>,
    ssl: Option<f64>,
    send: Option<f64>,
    wait: Option<f64>,
    receive: Option<f64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Content {
    mime_type: Option<String>,
    text: Option<String>,
    size: Option<i64>,
    #[serde(alias = "_encoding")]
    encoding: Option<String>,
    #[serde(default, alias = "_truncated")]
    truncated: bool,
    #[serde(default, deserialize_with = "fields")]
    params: Vec<Field>,
}

#[derive(Deserialize)]
struct Field {
    name: String,
    value: Option<String>,
}

fn fields<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<Field>, D::Error> {
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = Vec<Field>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("HAR 名称和值数组")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<Field>, A::Error> {
            let mut out = Vec::new();
            let mut bytes = 0;
            while let Some(field) = seq.next_element::<Field>()? {
                bytes += field.name.len() + field.value.as_ref().map_or(0, String::len);
                if out.len() == FIELD_COUNT || bytes > HEADER_CAP {
                    return Err(A::Error::custom("HAR 消息头或表单字段过多或过大"));
                }
                out.push(field);
            }
            Ok(out)
        }
    }
    de.deserialize_seq(Fields)
}

fn headers(fields: Vec<Field>, mime: Option<&str>, request: bool) -> Result<Headers> {
    let mut output = Vec::new();
    for Field { name, value } in fields {
        let value = value.context("消息头缺少值")?;
        ensure!(
            HeaderValue::from_bytes(value.as_bytes()).is_ok(),
            "消息头值无效"
        );
        // Chromium exports HTTP/2 pseudo-headers as well as the actual method,
        // URL and status. Never pass a pseudo-header to an HTTP/1.1 replayer.
        if (request
            && matches!(
                name.as_str(),
                ":method" | ":path" | ":scheme" | ":authority" | ":protocol"
            ))
            || (!request && name == ":status")
        {
            continue;
        }
        ensure!(
            HeaderName::from_bytes(name.as_bytes()).is_ok(),
            "消息头名称无效"
        );
        output.push((name, value));
    }
    if let Some(mime) = mime.filter(|s| !s.is_empty()) {
        ensure!(
            mime.len() <= 2048 && HeaderValue::from_bytes(mime.as_bytes()).is_ok(),
            "媒体类型无效"
        );
        if header(&output, "content-type").is_none() {
            output.push(("Content-Type".into(), mime.into()));
        }
    }
    output.shrink_to_fit();
    Ok(output)
}

fn header<'a>(headers: &'a Headers, key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.as_str())
}

fn version(name: &str) -> Result<Version> {
    ensure!(name.len() <= 32, "HTTP 版本无效");
    Ok(match name.trim().to_ascii_lowercase().as_str() {
        "http/0.9" => Version::HTTP_09,
        "http/1.0" => Version::HTTP_10,
        "" | "http/1.1" => Version::HTTP_11,
        "http/2" | "http/2.0" | "h2" | "h2c" => Version::HTTP_2,
        "http/3" | "http/3.0" | "h3" | "quic" => Version::HTTP_3,
        h3 if h3.starts_with("h3-") => Version::HTTP_3,
        _ => bail!("HTTP 版本无效"),
    })
}

fn size(value: Option<i64>) -> Result<Option<u64>> {
    match value {
        None | Some(-1) => Ok(None),
        Some(n) if n >= 0 => Ok(Some(n as u64)),
        _ => bail!("正文长度无效"),
    }
}

struct Payload {
    bytes: Vec<u8>,
    actual: u64,
    truncated: bool,
}

impl Content {
    fn payload(self, expected: Option<u64>) -> Result<Payload> {
        let mut truncated = self.truncated;
        let (mut bytes, actual) = if let Some(mut text) = self.text {
            match self.encoding.as_deref().unwrap_or("") {
                "" | "identity" => {
                    let length = text.len();
                    text.truncate(text.floor_char_boundary(length.min(DISPLAY_CAP)));
                    (text.into_bytes(), length as u64)
                }
                format if format.eq_ignore_ascii_case("base64") => {
                    text.retain(|c| !c.is_ascii_whitespace());
                    let engine = if text.ends_with('=') {
                        &general_purpose::STANDARD
                    } else {
                        &general_purpose::STANDARD_NO_PAD
                    };
                    let mut reader = DecoderReader::new(text.as_bytes(), engine);
                    let mut decoded = Vec::new();
                    let used = reader
                        .by_ref()
                        .take(DISPLAY_CAP as u64)
                        .read_to_end(&mut decoded)
                        .context("base64 正文无效")?;
                    // Drain the remainder through a fixed-size sink. This both
                    // validates and counts data beyond the saved preview.
                    let rest = io::copy(&mut reader, &mut io::sink()).context("base64 正文无效")?;
                    (decoded, used as u64 + rest)
                }
                _ => bail!("正文编码暂不支持"),
            }
        } else if !self.params.is_empty() {
            // HAR may only include parsed form values. They are safe to view,
            // but are not the original bytes (especially for uploaded files).
            truncated = true;
            let mut form = form_urlencoded::Serializer::new(String::new());
            for Field { name, value } in self.params {
                form.append_pair(&name, value.as_deref().unwrap_or(""));
            }
            let preview = form.finish().into_bytes();
            (preview, 0)
        } else {
            truncated |= expected != Some(0);
            (Vec::new(), 0)
        };
        bytes.shrink_to_fit();
        truncated |= actual > DISPLAY_CAP as u64 || expected.is_some_and(|n| n != actual);
        Ok(Payload {
            bytes,
            actual,
            truncated,
        })
    }
}

fn elapsed(ms: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(ms / 1000.0).context("HAR 耗时无效")
}

impl Entry {
    fn into_session(self) -> Result<Session> {
        let req = self.request;
        let resp = self.response;
        ensure!(
            req.method.len() <= 256 && Method::from_bytes(req.method.as_bytes()).is_ok(),
            "请求方法无效"
        );
        ensure!(
            req.url.len() <= 65535 && !req.url.contains(['#', '\\']),
            "请求地址无效"
        );
        let uri: Uri = req.url.parse().context("请求地址无效")?;
        ensure!(
            crate::rules::rewrite::valid_url(&uri),
            "仅支持不含账号的 HTTP(S) 地址"
        );
        let scheme = uri.scheme_str().unwrap();
        let host = match (scheme, uri.port_u16()) {
            ("http", Some(80)) | ("https", Some(443)) | (_, None) => uri.host().unwrap(),
            _ => uri.authority().unwrap().as_str(),
        };
        let path = uri.path_and_query().map_or("/", |p| p.as_str());
        ensure!(
            resp.status == 0 || StatusCode::from_u16(resp.status).is_ok(),
            "状态码无效"
        );
        let req_size = size(req.body_size)?;
        let resp_size = size(resp.body_size)?;
        let content_size = size(resp.content.size)?;
        let req_headers = headers(
            req.headers,
            req.post_data.as_ref().and_then(|c| c.mime_type.as_deref()),
            true,
        )?;
        let resp_headers = headers(resp.headers, resp.content.mime_type.as_deref(), false)?;
        let content_type = header(&resp_headers, "content-type")
            .unwrap_or("")
            .to_owned();
        let mut request = req.post_data.unwrap_or_default().payload(req_size)?;
        // TcpShow's metadata export also omits the query string. Even a
        // nominally bodyless redacted request must never be replayed.
        request.truncated |= self.state.is_some()
            || req_headers.iter().any(|(k, v)| {
                v == "[redacted]"
                    || k.eq_ignore_ascii_case("content-length")
                        && v.parse::<u64>().ok() != Some(request.actual)
                    || k.eq_ignore_ascii_case("content-encoding")
                        && !v.eq_ignore_ascii_case("identity")
            });
        let no_response_body = req.method == "HEAD" || matches!(resp.status, 101 | 204 | 205 | 304);
        let expected = if no_response_body {
            Some(0)
        } else {
            content_size.or_else(|| {
                header(&resp_headers, "content-encoding")
                    .is_none()
                    .then_some(resp_size)
                    .flatten()
            })
        };
        let response = resp.content.payload(expected)?;
        let total = elapsed(self.time)?;
        let receive = elapsed(self.timings.receive.unwrap_or(0.).max(0.))?;
        let headers_after = total.saturating_sub(receive);
        let mut capture = CaptureMeta::new(version(&req.http_version)?);
        capture.started_at =
            OffsetDateTime::parse(&self.started_date_time, &Rfc3339).context("请求开始时间无效")?;
        capture.response_version = (resp.status != 0)
            .then(|| version(&resp.http_version))
            .transpose()?;
        capture.response_headers_after = (resp.status != 0).then_some(headers_after);
        capture.request_ready_after = match self.timings.wait {
            Some(wait) if wait >= 0. => headers_after.saturating_sub(elapsed(wait)?),
            _ => elapsed(self.timings.send.unwrap_or(0.).max(0.))?.min(headers_after),
        };
        let known = |ms: Option<f64>| ms.filter(|&v| v >= 0.).map(elapsed).transpose();
        let blocked = known(self.timings.blocked)?;
        let dns = known(self.timings.dns)?;
        let connect = known(self.timings.connect)?;
        let tls = known(self.timings.ssl)?.map(|d| d.min(connect.unwrap_or(d)));
        if blocked.is_some() || dns.is_some() || connect.is_some() || tls.is_some() {
            let mut net = crate::store::NetworkTiming {
                dns,
                tcp: connect.map(|d| d.saturating_sub(tls.unwrap_or_default())),
                tls,
                send: known(self.timings.send)?,
                ..Default::default()
            };
            let ready = blocked.unwrap_or_default().min(headers_after);
            let [_, dns, tcp, tls, send, _] = net.parts(headers_after - ready);
            net.dns = net.dns.map(|_| dns);
            net.tcp = net.tcp.map(|_| tcp);
            net.tls = net.tls.map(|_| tls);
            net.send = net.send.map(|_| send);
            capture.network = Some(net);
            capture.request_ready_after = ready;
        }
        capture.request_size_known = req_size.is_some() || !request.truncated;
        capture.response_size_known = resp_size.is_some();
        let pending = self.state.as_deref() == Some("pending");
        let error = if self.state.as_deref() == Some("failed") || (resp.status == 0 && !pending) {
            "HAR 记录的请求未成功完成".into()
        } else {
            String::new()
        };
        // HAR content.text is already decoded, even if the original
        // Content-Encoding header still says gzip, br, etc.
        let req_display = decode_for_display(&[], &request.bytes);
        let resp_display = decode_for_display(&[], &response.bytes);
        // HAR can carry a complete binary stream in content.text. Keep the
        // envelope bytes so the inspector doesn't have to parse a hex preview.
        if crate::grpc::is_rpc_content_type(&content_type)
            || header(&req_headers, "content-type").is_some_and(crate::grpc::is_rpc_content_type)
        {
            let web = crate::grpc::is_web_content_type(&content_type)
                || header(&req_headers, "content-type")
                    .is_some_and(crate::grpc::is_web_content_type);
            let trailers = if web && !response.truncated && !pending {
                crate::grpc::har_web_trailers(&resp_headers, &response.bytes)
            } else {
                Vec::new()
            };
            capture.grpc = Some(Box::new(crate::grpc::Capture {
                response: response.bytes,
                web_http_decoded: web,
                trailers,
                ..Default::default()
            }));
        } else if !response.bytes.is_empty() {
            capture.raw_response = Some(crate::store::RawResponse {
                bytes: response.bytes,
                har_decoded: true,
            });
        }
        Ok(Session {
            id: 0,
            updated: 0,
            capture,
            scheme: scheme.into(),
            method: req.method,
            host: host.into(),
            path: path.into(),
            url: req.url,
            status: resp.status,
            content_type,
            req_headers,
            resp_headers,
            req_body: request.bytes,
            req_display,
            resp_display,
            req_truncated: request.truncated,
            resp_truncated: response.truncated,
            req_size: req_size.unwrap_or(request.actual),
            resp_size: resp_size.or(content_size).unwrap_or(response.actual),
            duration: (!pending).then_some(total),
            error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composer::Draft;
    use serde_json::{json, Value};
    use std::io::Write;

    fn entry() -> Value {
        json!({
            "startedDateTime":"2025-01-03T13:14:15.220+08:00", "time":16.5,
            "request":{"method":"POST","url":"https://api.example.test:8443/chat?a=1&a=2","httpVersion":"h2",
              "headers":[{"name":":method","value":"POST"},{"name":"X-App","value":"Test"}],
              "bodySize":3, "postData":{"mimeType":"text/plain","text":"好"}},
            "response":{"status":200,"httpVersion":"HTTP/2.0","headers":[
                {"name":"Set-Cookie","value":"a=b"},{"name":"Set-Cookie","value":"b=c"},
                {"name":"Content-Encoding","value":"gzip"}],
                "bodySize":24, "content":{"mimeType":"application/json","size":7,"text":"eyJhIjoxfQ==","encoding":"base64"}},
            "timings":{"send":2.5,"wait":10,"receive":4}
        })
    }

    fn load(entries: Vec<Value>) -> Result<Store> {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(&[0xef, 0xbb, 0xbf])?;
        serde_json::to_writer(
            file.as_file_mut(),
            &json!({"log":{"version":"1.2","entries":entries}}),
        )?;
        read(file.path())
    }

    #[test]
    fn binary_grpc_messages_survive_har_import_and_native_save() -> Result<()> {
        let mut rpc = entry();
        let payload = json!({"mimeType":"application/grpc+proto","size":7,
            "encoding":"base64","text":"AAAAAAIIKg=="});
        rpc["request"]["postData"] = payload.clone();
        rpc["request"]["bodySize"] = json!(7);
        rpc["response"]["content"] = payload;
        rpc["response"]["headers"] = json!([{"name":"grpc-status","value":"0"}]);
        rpc["response"]["bodySize"] = json!(7);
        let store = load(vec![rpc])?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rpc.tcpshow");
        store.save_archive(&[1], &path)?;
        for records in [&store, &Store::open_archive(&path)?] {
            assert_eq!(records.filtered("grpcstatus:0 version:2").len(), 1);
            let exchange = records.detail(1).unwrap().grpc.unwrap();
            for stream in &exchange.streams {
                assert_eq!(stream.data, [0, 0, 0, 0, 2, 8, 42]);
                assert!(!stream.truncated);
            }
        }
        Ok(())
    }

    #[test]
    fn grpc_web_har_decodes_once_and_saves_in_body_status() -> Result<()> {
        use base64::Engine;
        let mut rpc = entry();
        let msg = [0, 0, 0, 0, 2, 8, 42];
        let trailer = b"grpc-status: 7\r\n";
        let body = [&msg[..], &[128, 0, 0, 0, trailer.len() as u8], trailer].concat();
        let encoded = general_purpose::STANDARD.encode(body);
        rpc["request"]["postData"] = json!({"mimeType":"application/grpc-web",
            "encoding":"base64","text":general_purpose::STANDARD.encode(msg)});
        rpc["request"]["bodySize"] = json!(msg.len());
        // Like browsers, keep the original Content-Encoding header even
        // though HAR has already removed HTTP compression.
        rpc["response"]["content"] = json!({"mimeType":"application/grpc-web-text+proto",
            "size":encoded.len(),"text":encoded});
        let store = load(vec![rpc])?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rpc-web.tcpshow");
        store.save_archive(&[1], &path)?;
        for records in [&store, &Store::open_archive(&path)?] {
            assert_eq!(records.filtered("grpcweb:true grpcstatus:7").len(), 1);
            let exchange = records.detail(1).unwrap().grpc.unwrap();
            assert_eq!(exchange.status, Some(7));
            for stream in &exchange.streams {
                assert_eq!(stream.data, msg);
                assert!(stream.warning.is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn reads_browser_har_with_headers_binary_encoding_and_elapsed_times() -> Result<()> {
        let store = load(vec![entry()])?;
        assert!(!store.recording());
        let s = store.inspect(1, Session::clone).unwrap();
        assert_eq!(s.host, "api.example.test:8443");
        assert_eq!(s.path, "/chat?a=1&a=2");
        assert_eq!(s.capture.request_version, Version::HTTP_2);
        assert_eq!(s.capture.response_version, Some(Version::HTTP_2));
        assert_eq!(s.duration, Some(Duration::from_micros(16500)));
        assert_eq!(s.capture.request_ready_after, Duration::from_micros(2500));
        assert_eq!(
            s.capture.response_headers_after,
            Some(Duration::from_micros(12500))
        );
        assert_eq!(
            s.resp_headers
                .iter()
                .filter(|(k, _)| k == "Set-Cookie")
                .count(),
            2
        );
        assert_eq!(s.req_headers.len(), 2);
        assert_eq!(s.req_body, "好".as_bytes());
        assert!(!s.req_truncated && !s.resp_truncated);
        assert!(s.resp_display.contains("\"a\": 1"));
        assert_eq!(s.body_bytes(true), Some(&br#"{"a":1}"#[..]));
        assert!(s.capture.raw_response.as_ref().unwrap().har_decoded);
        assert_eq!(s.resp_size, 24);
        assert_eq!(Draft::from_session(&s).unwrap().body, "好");
        assert!(s.curl().is_ok());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("import.tcpshow");
        store.save_archive(&[1], &path)?;
        assert_eq!(Store::open_archive(&path)?.len(), 1);
        Ok(())
    }

    #[test]
    fn tcp_show_metadata_is_view_only_even_when_get_has_no_body() -> Result<()> {
        let mut item = entry();
        let request = &mut item["request"];
        request["method"] = json!("GET");
        request["postData"] = Value::Null;
        request["bodySize"] = json!(0);
        let store = load(vec![item])?;
        let mut file = tempfile::NamedTempFile::new()?;
        crate::har::write(&store, &[1], file.as_file_mut())?;
        let imported = read(file.path())?;
        let s = imported.inspect(1, Session::clone).unwrap();
        assert!(s.req_truncated && s.resp_truncated);
        assert!(s.curl().is_err() && Draft::from_session(&s).is_err());
        assert_eq!(s.path, "/chat");
        assert_eq!(s.status, 200);
        assert_eq!(s.resp_size, 24);
        Ok(())
    }

    #[test]
    fn incomplete_bodies_are_not_available_for_replay() -> Result<()> {
        let mut entries = Vec::new();
        for body in [
            Value::Null,
            json!({"text":"x"}),
            json!({"text":"abc","_truncated":true}),
            json!({"params":[{"name":"a","value":"x"}]}),
        ] {
            let mut item = entry();
            item["request"]["postData"] = body;
            entries.push(item);
        }
        let mut large = entry();
        large["request"]["bodySize"] = json!(DISPLAY_CAP + 1);
        large["request"]["postData"]["text"] = json!("a".repeat(DISPLAY_CAP + 1));
        entries.push(large);
        let store = load(entries)?;
        for id in 1..=5 {
            let s = store.inspect(id, Session::clone).unwrap();
            assert!(s.req_truncated);
            assert!(s.req_body.len() <= DISPLAY_CAP);
            assert!(s.curl().is_err() && Draft::from_session(&s).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_entries_without_partial_results_and_checks_file_limits() -> Result<()> {
        for (key, value) in [
            ("/request/headers/1/name", "bad name"),
            ("/request/headers/1/value", "a\r\nx-bad: injected"),
            ("/request/method", "GET /"),
            ("/request/url", "file:///test"),
            ("/response/content/text", "%%%!!"),
            ("/response/content/mimeType", "text/plain\r\nbad"),
            ("/startedDateTime", "not a date"),
        ] {
            let mut bad = entry();
            *bad.pointer_mut(key).unwrap() = json!(value);
            assert!(load(vec![entry(), bad]).is_err(), "{key}");
        }
        assert!(load(vec![]).is_err());
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(br#"{"log":{"version":"1.1","entries":[]}}"#)?;
        assert!(read(file.path()).is_err());
        file.as_file().set_len(FILE_CAP + 1)?;
        assert!(read(file.path()).is_err());
        Ok(())
    }

    #[test]
    fn preserves_pending_and_failed_states_and_binary_previews() -> Result<()> {
        let mut pending = entry();
        pending["_captureState"] = json!("pending");
        pending["response"]["status"] = json!(0);
        pending["response"]["httpVersion"] = json!("");
        let mut failed = pending.clone();
        failed["_captureState"] = json!("failed");
        let mut binary = entry();
        binary["response"]["content"] = json!({"text":"AP8=", "encoding":"base64","size":2,"mimeType":"application/octet-stream"});
        let store = load(vec![pending, failed, binary])?;
        assert!(store
            .inspect(1, |s| s.duration.is_none() && s.error.is_empty())
            .unwrap());
        assert!(store
            .inspect(2, |s| s.duration.is_some() && !s.error.is_empty())
            .unwrap());
        assert!(store
            .inspect(3, |s| s.resp_display.contains("00 ff"))
            .unwrap());
        Ok(())
    }
}
