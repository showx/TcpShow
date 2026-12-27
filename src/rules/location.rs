//! Match the original HTTP location, independently of its query string.
use std::fmt;

use http::Uri;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub scheme: String,
    pub host: String,
    pub port: String,
    pub path: String,
}

impl Location {
    pub fn from_uri(uri: &Uri) -> Self {
        Self {
            scheme: uri.scheme_str().unwrap_or_default().into(),
            host: uri.host().unwrap_or_default().into(),
            port: port(uri).map(|p| p.to_string()).unwrap_or_default(),
            path: uri.path().into(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !matches!(
            self.scheme.to_ascii_lowercase().as_str(),
            "" | "*" | "http" | "https"
        ) {
            return Err("协议可选 HTTP、HTTPS 或 *".into());
        }
        if !valid_host(&self.host) {
            return Err("请填写主机名或 *，不要在主机中包含协议、端口或路径".into());
        }
        if !matches!(self.port.as_str(), "" | "*")
            && !(self.port.bytes().all(|c| c.is_ascii_digit())
                && matches!(self.port.parse::<u16>(), Ok(1..)))
        {
            return Err("端口应为 1 到 65535，也可留空或使用 *".into());
        }
        if !self.path.is_empty()
            && (!self.path.starts_with(['/', '*'])
                || self.path.contains(['?', '#', '\\'])
                || self
                    .path
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control()))
        {
            return Err("路径应以 / 或 * 开头，不含查询参数和片段，空格请用 %20".into());
        }
        Ok(())
    }

    pub fn matches(&self, uri: &Uri) -> bool {
        let (Some(scheme @ ("http" | "https")), Some(host)) = (uri.scheme_str(), uri.host()) else {
            return false;
        };
        let scheme_matches =
            matches!(self.scheme.as_str(), "" | "*") || self.scheme.eq_ignore_ascii_case(scheme);
        let port_matches = matches!(self.port.as_str(), "" | "*")
            || self.port.parse::<u16>().is_ok_and(|n| port(uri) == Some(n));
        if !scheme_matches || !port_matches {
            return false;
        }
        let host_matches = match self.host.as_str() {
            "*" => true,
            pattern if pattern.contains('*') => {
                wildcard(&pattern.to_ascii_lowercase(), &host.to_ascii_lowercase())
            }
            exact => exact.eq_ignore_ascii_case(host),
        };
        host_matches
            && (self.path.is_empty()
                || wildcard(&self.path, uri.path())
                || (self.path != "/"
                    && self.path.ends_with('/')
                    && uri.path().starts_with(&self.path)))
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.scheme.is_empty() {
            "*"
        } else {
            &self.scheme
        };
        write!(f, "{scheme}://{}", self.host)?;
        if !matches!(self.port.as_str(), "" | "*") {
            write!(f, ":{}", self.port)?;
        }
        if !self.path.starts_with('/') {
            write!(f, "/")?;
        }
        f.write_str(if self.path.is_empty() {
            "*"
        } else {
            &self.path
        })
    }
}

pub(super) fn valid_host(host: &str) -> bool {
    if let Some(address) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return address.parse::<std::net::Ipv6Addr>().is_ok();
    }
    !host.is_empty()
        && !host.starts_with('.')
        && !host.contains("..")
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b'*'))
}

fn port(uri: &Uri) -> Option<u16> {
    uri.port_u16().or(match uri.scheme_str() {
        Some("https") => Some(443),
        Some("http") => Some(80),
        _ => None,
    })
}

// Anchor both ends. Each internal literal is searched only in the remaining
// text, avoiding recursive backtracking on many consecutive '*' characters.
fn wildcard(pattern: &str, value: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return pattern == value;
    };
    let (middle, suffix) = rest.rsplit_once('*').unwrap_or(("", rest));
    let Some(mut tail) = value
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(suffix))
    else {
        return false;
    };
    for part in middle.split('*').filter(|s| !s.is_empty()) {
        let Some((_, next)) = tail.split_once(part) else {
            return false;
        };
        tail = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_locations_ignore_query_but_not_path_case_or_port() {
        let rule = Location {
            scheme: "https".into(),
            host: "*.Example.test".into(),
            port: "443".into(),
            path: "/API/*/users/*.json".into(),
        };
        assert!(rule.validate().is_ok());
        let applies = |url: &str| rule.matches(&url.parse().unwrap());
        assert!(applies("https://MOCK.example.test/API/v1/users/a.json?q=x"));
        assert!(applies(
            "https://mock.example.test:443/API/v2/users/dir/a.json"
        ));
        assert!(!applies(
            "https://mock.example.test:444/API/v1/users/a.json"
        ));
        assert!(!applies("http://mock.example.test:443/API/v1/users/a.json"));
        assert!(!applies("https://example.test/API/v1/users/a.json"));
        assert!(!applies("https://x.example.test/api/v1/users/a.json"));
        assert!(!applies("https://x.example.test/API/v1/users/a?x=.json"));
        assert!(!wildcard("ab*bc", "abc"));
        assert!(wildcard("a**b***c", "abbbc"));
    }

    #[test]
    fn selection_preserves_location_and_explicit_root() {
        let src = "https://[::1]/?id=4".parse().unwrap();
        let mut rule = Location::from_uri(&src);
        assert!(rule.validate().is_ok());
        assert_eq!(rule.to_string(), "https://[::1]:443/");
        assert!(rule.matches(&"https://[::1]:443/?id=9".parse().unwrap()));
        assert!(!rule.matches(&"https://[::1]/about".parse().unwrap()));
        rule.path = "/v1/".into();
        assert!(rule.matches(&"https://[::1]/v1/users".parse().unwrap()));
        assert!(!rule.matches(&"https://[::1]/v10/users".parse().unwrap()));
        rule.path.clear();
        rule.port = "*".into();
        assert!(rule.matches(&"https://[::1]:8080/v10".parse().unwrap()));
    }

    #[test]
    fn validates_host_port_and_path() {
        let mut rule = Location::default();
        for host in ["", "host:80", "h@x", "/path", "https://x", "[x]", "a b"] {
            rule.host = host.into();
            assert!(rule.validate().is_err(), "{host}");
        }
        rule.host = "*".into();
        assert!(rule.validate().is_ok());
        for port in ["0", "+443", "65536", "a"] {
            rule.port = port.into();
            assert!(rule.validate().is_err());
        }
        rule.port.clear();
        for path in ["/a?x=1", "v1", "/x#y", "/a b"] {
            rule.path = path.into();
            assert!(rule.validate().is_err());
        }
    }
}
