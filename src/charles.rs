//! Offline exchange with Charles. All readers feed a temporary store, so a
//! corrupt entry or an exhausted budget cannot replace a user's current tab.
mod archive;
mod legacy;
mod model;
#[cfg(test)]
mod tests;
mod trace;
mod xml;

use crate::store::{Store, MAX_SESSIONS};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use model::*;
use std::{
    fs::File,
    io::{BufWriter, Read, Write},
    path::Path,
};

const LIMIT: u64 = 128 * 1024 * 1024;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Zip,
    Json,
    Xml,
    Trace,
    Legacy,
}
impl Format {
    pub const ALL: [Self; 5] = [Self::Zip, Self::Json, Self::Xml, Self::Trace, Self::Legacy];
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "chlz" => Self::Zip,
            "chlsj" => Self::Json,
            "chlsx" | "xml" => Self::Xml,
            "trace" => Self::Trace,
            "chls" => Self::Legacy,
            _ => return None,
        })
    }
    pub fn label(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Zip => ("Charles 会话 (.chlz)…", "chlz", "Charles 会话已导出"),
            Self::Json => ("Charles JSON (.chlsj)…", "chlsj", "Charles JSON 已导出"),
            Self::Xml => ("Charles XML (.chlsx)…", "chlsx", "Charles XML 已导出"),
            Self::Trace => ("Charles Trace (.trace)…", "trace", "Charles Trace 已导出"),
            Self::Legacy => ("旧版 Charles (.chls)…", "chls", "旧版会话已导出"),
        }
    }
}
pub(crate) fn open(path: &Path) -> Result<Store> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "har" => return crate::har::read(path),
        "tcpshow" => return Store::open_archive(path),
        _ => {}
    }
    let kind = Format::parse(&ext).context("请选择 TcpShow、HAR 或 Charles 会话文件")?;
    let file = File::open(path).context("无法打开 Charles 文件")?;
    let info = file.metadata()?;
    ensure!(
        info.is_file() && info.len() <= LIMIT,
        "Charles 文件需要是 128 MiB 以内的普通文件"
    );
    let output = Store::new();
    let mut count = 0;
    let mut add = |r: Record| -> Result<()> {
        count += 1;
        ensure!(count <= MAX_SESSIONS, "Charles 会话超过 10,000 条");
        let session = r
            .into_session()
            .map_err(|e| anyhow::anyhow!("第 {count} 条 Charles 会话无效 · {e}"))?;
        ensure!(
            output.begin(session).is_some() && output.len() == count,
            "Charles 会话超过缓存上限"
        );
        Ok(())
    };
    if kind == Format::Zip {
        archive::read(file, &mut add)?;
    } else {
        let mut data = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut data)?;
        ensure!(data.len() as u64 <= LIMIT, "Charles 文件超过 128 MiB");
        let data = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&data);
        match kind {
            Format::Json => read_json(data, &mut add)?,
            Format::Trace => trace::read(data, &mut add)?,
            Format::Xml => xml::read(data, &mut add)?,
            Format::Legacy => legacy::read(data, &mut add)?,
            Format::Zip => unreachable!(),
        }
    }
    ensure!(output.len() > 0, "文件中没有 Charles HTTP 会话");
    output.set_recording(false);
    Ok(output)
}

type Add<'a> = dyn FnMut(Record) -> Result<()> + 'a;

fn read_json(data: &[u8], add: &mut Add<'_>) -> Result<()> {
    use serde::de::{Deserializer, Error, SeqAccess, Visitor};
    struct Batch<'a, 'b>(&'a mut Add<'b>);
    impl<'de> Visitor<'de> for Batch<'_, '_> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("Charles 事务数组")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while let Some(r) = seq.next_element::<Record>()? {
                (self.0)(r).map_err(A::Error::custom)?;
            }
            Ok(())
        }
    }
    let mut de = serde_json::Deserializer::from_slice(data);
    de.deserialize_seq(Batch(add))?;
    Ok(de.end()?)
}

fn each(
    store: &Store,
    ids: &[u64],
    mut output: impl FnMut(usize, Record) -> Result<()>,
) -> Result<usize> {
    let mut n = 0;
    for &id in ids {
        if let Some(record) = store
            .inspect(id, |s| {
                (!s.is_stream() && matches!(s.scheme.as_str(), "http" | "https"))
                    .then(|| Record::capture(s))
            })
            .flatten()
        {
            output(n, record?)?;
            n += 1;
        }
    }
    ensure!(n > 0, "没有可导出的 HTTP(S) 会话");
    Ok(n)
}

pub(crate) fn save(store: &Store, ids: &[u64], path: &Path, kind: Format) -> Result<usize> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("保存目录无效")?)?;
    let count = match kind {
        Format::Zip => archive::write(store, ids, temp.as_file_mut())?,
        Format::Legacy => legacy::write(store, ids, temp.as_file_mut())?,
        _ => {
            let mut writer = BufWriter::new(temp.as_file_mut());
            match kind {
                Format::Json => writer.write_all(b"[")?,
                Format::Xml => writer.write_all(
                    b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<charles-session>\n",
                )?,
                _ => writer.write_all(b"HTTP-Trace-Version: 1.0\nGenerator: TcpShow/1.0\n\n")?,
            }
            let n = each(store, ids, |i, mut r| {
                match kind {
                    Format::Json => {
                        if i != 0 {
                            writer.write_all(b",\n")?;
                        }
                        r.request.inline();
                        if let Some(p) = &mut r.response {
                            p.inline();
                        }
                        serde_json::to_writer(&mut writer, &r)?;
                    }
                    Format::Trace => trace::write(&mut writer, &r)?,
                    _ => xml::write(&mut writer, &r)?,
                }
                Ok(())
            })?;
            match kind {
                Format::Json => writer.write_all(b"]\n")?,
                Format::Xml => writer.write_all(b"</charles-session>\n")?,
                _ => {}
            }
            writer.flush()?;
            n
        }
    };
    ensure!(
        temp.as_file().metadata()?.len() <= LIMIT,
        "导出超过 128 MiB，请按筛选条件分批保存"
    );
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(count)
}
