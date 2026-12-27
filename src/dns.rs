//! Domain-to-IP overrides. A request retains one immutable snapshot for
//! routing, the connection pool and the session annotation.
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

pub(crate) const LIMIT: usize = 256;
const FILE_LIMIT: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub enabled: bool,
    pub domain: String,
    pub ip: String,
}

impl Entry {
    pub fn new(domain: &str) -> Self {
        Self {
            enabled: true,
            domain: domain.to_owned(),
            ip: String::new(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Table {
    exact: HashMap<String, IpAddr>,
    suffix: HashMap<String, IpAddr>,
}

fn domain(input: &str) -> Result<String> {
    let raw = input.trim();
    let raw = raw.strip_suffix('.').unwrap_or(raw);
    ensure!(
        !raw.is_empty()
            && raw.len() <= 253
            && raw.split('.').all(|s| !s.is_empty()
                && s.len() <= 63
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')),
        "只填域名，例如 api.example.test 或 *.example.test。国际域名请用 Punycode"
    );
    let name = raw.to_ascii_lowercase();
    let url = reqwest::Url::parse(&format!("http://{name}/")).context("域名无效")?;
    ensure!(
        url.domain() == Some(name.as_str()),
        "请填写域名，不能用 IP 地址"
    );
    Ok(name)
}

impl Table {
    pub fn compile(entries: &[Entry]) -> Result<Self> {
        ensure!(entries.len() <= LIMIT, "最多可设置 {LIMIT} 条映射");
        let mut table = Self::default();
        for (idx, row) in entries.iter().enumerate() {
            let n = idx + 1;
            let raw = row.domain.trim();
            let (names, key) = match raw.strip_prefix("*.") {
                Some(key) => (&mut table.suffix, key),
                None => (&mut table.exact, raw),
            };
            let host = domain(key).map_err(|e| anyhow::anyhow!("第 {n} 行 · {e}"))?;
            let ip = row
                .ip
                .trim()
                .parse::<IpAddr>()
                .map_err(|_| anyhow::anyhow!("第 {n} 行 · 请填写 IPv4 或 IPv6 地址，不带端口"))?
                .to_canonical();
            ensure!(
                !ip.is_unspecified()
                    && !ip.is_multicast()
                    && !matches!(ip, IpAddr::V4(v) if v.is_broadcast()),
                "第 {n} 行 · 请填写可连接的单播地址"
            );
            if row.enabled {
                ensure!(
                    names.insert(host, ip).is_none(),
                    "第 {n} 行 · 已有相同的启用域名"
                );
            }
        }
        Ok(table)
    }
    pub fn len(&self) -> usize {
        self.exact.len() + self.suffix.len()
    }
    pub fn resolve(&self, host: &str) -> Option<IpAddr> {
        if self.len() == 0
            || host.len() > 254
            || host.starts_with('[')
            || host.parse::<IpAddr>().is_ok()
        {
            return None;
        }
        let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        self.exact.get(&name).copied().or_else(|| {
            // Most specific suffix wins. A wildcard does not match its apex.
            name.match_indices('.')
                .find_map(|(i, _)| self.suffix.get(&name[i + 1..]).copied())
        })
    }

    pub fn note(&self, uri: &http::Uri) -> Option<String> {
        let host = uri.host()?;
        self.resolve(host)
            .map(|ip| format!("自定义 DNS · {host} → {ip}"))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Overrides(Arc<RwLock<Arc<Table>>>);
impl Overrides {
    pub fn snapshot(&self) -> Arc<Table> {
        self.0.read().clone()
    }
    pub fn resolve(&self, host: &str) -> Option<IpAddr> {
        self.0.read().resolve(host)
    }
    pub fn replace(&self, table: Table) {
        *self.0.write() = Arc::new(table);
    }
    pub fn detached(&self) -> Self {
        Self(Arc::new(RwLock::new(self.snapshot())))
    }
}

pub fn path() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("无法定位配置目录")?
        .join("TcpShow")
        .join("dns.json"))
}

// Only rows persist. Activating a resolver always requires a local action.
pub fn read(path: &Path) -> Result<Vec<Entry>> {
    match path.symlink_metadata() {
        Ok(m) => ensure!(m.is_file() && m.len() <= FILE_LIMIT, "DNS 文件无效或过大"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    }
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(FILE_LIMIT + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= FILE_LIMIT, "DNS 文件过大");
    let entries: Vec<Entry> = serde_json::from_slice(&data)?;
    Table::compile(&entries)?;
    Ok(entries)
}

pub fn save(path: &Path, entries: &[Entry]) -> Result<()> {
    let parent = path.parent().context("无法定位配置目录")?;
    let data = serde_json::to_vec_pretty(entries)?;
    if data.len() as u64 > FILE_LIMIT {
        bail!("DNS 文件过大");
    }
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(&data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(domain: &str, ip: &str) -> Entry {
        Entry {
            domain: domain.into(),
            ip: ip.into(),
            enabled: true,
        }
    }

    #[test]
    fn exact_and_longest_suffix_rules_keep_the_apex_and_ip_literals_separate() {
        let mut disabled = entry("x.api.example.test", "127.0.0.4");
        disabled.enabled = false;
        let table = Table::compile(&[
            entry("*.example.test", "127.0.0.1"),
            entry("*.api.example.test", "127.0.0.2"),
            entry("Test.api.EXAMPLE.test.", "::1"),
            disabled,
        ])
        .unwrap();
        for (host, ip) in [
            ("test.api.example.test", "::1"),
            ("X.API.example.test.", "127.0.0.2"),
            ("api.example.test", "127.0.0.1"),
        ] {
            assert_eq!(table.resolve(host).unwrap().to_string(), ip);
        }
        for host in ["example.test", "notexample.test", "127.0.0.1", "[::1]"] {
            assert_eq!(table.resolve(host), None);
        }
    }

    #[test]
    fn validate_save_reload_and_replace_atomically() -> Result<()> {
        for bad in [
            "*",
            "*.test:80",
            "-foo",
            "a..test",
            "http://test",
            "127.0.0.1",
            "127.1",
            "a@b",
            "foo/bar",
        ] {
            assert!(Table::compile(&[entry(bad, "::1")]).is_err(), "{bad}");
        }
        for ip in ["0.0.0.0", "::", "224.0.0.1", "127.0.0.1:80", "host"] {
            assert!(Table::compile(&[entry("foo", ip)]).is_err());
        }
        assert!(Table::compile(&[entry("foo.", "::1"), entry("FOO", "::2")]).is_err());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sub/dns.json");
        assert!(read(&path)?.is_empty());
        let rows = [entry("example.test", "127.0.0.1")];
        save(&path, &rows)?;
        assert_eq!(read(&path)?, rows);
        let runtime = Overrides::default();
        assert!(runtime.resolve("example.test").is_none());
        runtime.replace(Table::compile(&rows)?);
        let old = runtime.detached();
        runtime.replace(Table::default());
        assert!(runtime.resolve("example.test").is_none());
        assert!(old.resolve("example.test").is_some());
        Ok(())
    }
}
