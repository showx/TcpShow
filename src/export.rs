//! Small, redacted summaries. Never serialize a Session wholesale: a capture
//! can contain credentials, private bodies, peer addresses and process data.
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::Serialize;
use time::format_description::well_known::Rfc3339;

use crate::store::{Session, Store};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Csv,
    Json,
}

/// Finish the entire export before replacing the file approved in the chooser.
fn publish(path: &Path, render: impl FnOnce(&mut dyn Write) -> Result<usize>) -> Result<usize> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("保存位置无效")?)?;
    let mut writer = BufWriter::new(file.as_file_mut());
    let count = render(&mut writer)?;
    writer.flush()?;
    drop(writer);
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(count)
}

pub(crate) fn save_har(store: &Store, ids: &[u64], path: &Path) -> Result<usize> {
    publish(path, |writer| {
        let count = crate::har::write(store, ids, writer)?;
        ensure!(
            count > 0,
            "没有可导出的 HTTP 记录。TCP 和 UDP 转发会话可保存为 .tcpshow 文件。"
        );
        Ok(count)
    })
}

pub(crate) fn save(store: &Store, ids: &[u64], path: &Path, format: Format) -> Result<usize> {
    publish(path, |writer| {
        match format {
            Format::Csv => writeln!(writer, "id,started_at,method,scheme,host,path,http_version,status,grpc_status,request_bytes,response_bytes,duration_ms,state\r")?,
            Format::Json => writer.write_all(b"[\n")?,
        }
        let mut count = 0;
        for &id in ids {
            // A live capture may be cleared or evicted during export. Never do
            // file I/O under the store lock or retain references to live bodies.
            let Some(row) = store.inspect(id, Row::from_session) else {
                continue;
            };
            let row = row?;
            match format {
                Format::Csv => row.write_csv(writer)?,
                Format::Json => {
                    if count != 0 {
                        writer.write_all(b",\n")?;
                    }
                    serde_json::to_writer(&mut *writer, &row)?;
                }
            }
            count += 1;
        }
        ensure!(count != 0, "所选会话已移除，本次没有可导出的记录。");
        if format == Format::Json {
            writer.write_all(b"\n]\n")?;
        }
        Ok(count)
    })
}

#[derive(Serialize)]
struct Row {
    id: u64,
    started_at: String,
    method: String,
    scheme: String,
    host: String,
    path: String,
    http_version: Option<String>,
    status: Option<u16>,
    grpc_status: Option<u32>,
    request_bytes: Option<u64>,
    response_bytes: Option<u64>,
    duration_ms: Option<f64>,
    state: &'static str,
}

impl Row {
    fn from_session(s: &Session) -> Result<Self> {
        let uri: http::Uri = s.url.parse().context("会话地址无效")?;
        let authority = uri.authority().context("会话缺少主机名")?.as_str();
        // Do not trust the cached display path or host from an imported file.
        let host = authority.rsplit('@').next().unwrap_or_default();
        let state = if s.has_error() {
            "failed"
        } else if s.duration.is_none() {
            "pending"
        } else {
            "complete"
        };
        Ok(Self {
            id: s.id,
            started_at: s.capture.started_at.format(&Rfc3339)?,
            method: s.method.clone(),
            scheme: uri.scheme_str().unwrap_or_default().into(),
            host: host.into(),
            path: uri.path().into(),
            http_version: (!s.is_stream()).then(|| format!("{:?}", s.capture.request_version)),
            status: (s.status != 0).then_some(s.status),
            grpc_status: s.grpc_status(),
            request_bytes: s.capture.request_size_known.then_some(s.req_size),
            response_bytes: s.capture.response_size_known.then_some(s.resp_size),
            duration_ms: s.duration.map(|time| time.as_secs_f64() * 1000.),
            state,
        })
    }

    fn write_csv(&self, out: &mut dyn Write) -> std::io::Result<()> {
        fn number(value: Option<impl ToString>) -> String {
            value.map(|v| v.to_string()).unwrap_or_default()
        }
        write!(out, "{}", self.id)?;
        for field in [
            &self.started_at[..],
            &self.method,
            &self.scheme,
            &self.host,
            &self.path,
            self.http_version.as_deref().unwrap_or_default(),
        ] {
            // Quoted text alone does not stop spreadsheet formula evaluation.
            out.write_all(b",\"")?;
            if field
                .trim_start()
                .starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
                || field.starts_with(['\r', '\n', '\t'])
            {
                out.write_all(b"'")?;
            }
            out.write_all(field.replace('"', "\"\"").as_bytes())?;
            out.write_all(b"\"")?;
        }
        write!(
            out,
            ",{},{},{},{},{},{}\r\n",
            number(self.status),
            number(self.grpc_status),
            number(self.request_bytes),
            number(self.response_bytes),
            number(self.duration_ms),
            self.state
        )
    }
}
