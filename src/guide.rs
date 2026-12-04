use std::net::Ipv4Addr;

use http::{HeaderMap, Method, Uri};

use crate::lan;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Home,
    Cert,
    Pem,
    Profile,
    Pac,
    Missing,
}

pub struct Document {
    pub status: u16,
    pub content_type: &'static str,
    pub filename: Option<&'static str>,
    pub body: Vec<u8>,
}

pub fn classify(method: &Method, uri: &Uri, headers: &HeaderMap, listen_port: u16) -> Option<Page> {
    if *method != Method::GET && *method != Method::HEAD {
        return our_host(uri, headers, listen_port).then_some(Page::Missing);
    }
    if !our_host(uri, headers, listen_port) {
        return None;
    }
    Some(match uri.path() {
        "/" | "/index.html" => Page::Home,
        "/proxy.pac" => Page::Pac,
        "/cert" | "/cert.crt" | "/ca.crt" | "/ssl" => Page::Cert,
        "/cert.pem" | "/ca.pem" => Page::Pem,
        "/ios" | "/apple.mobileconfig" => Page::Profile,
        _ => Page::Missing,
    })
}

pub fn render(
    page: Page,
    seen_host: &str,
    listen_port: u16,
    cert_der: Option<&[u8]>,
    cert_pem: Option<&str>,
) -> Document {
    match page {
        Page::Home | Page::Pac => {
            let Some(ip) = phone_ip(seen_host) else {
                return if page == Page::Pac {
                    Document { status: 503, content_type: "text/plain; charset=utf-8", filename: None,
                        body: "请先在电脑上连接局域网，再重新获取代理配置。".as_bytes().to_vec() }
                } else {
                    Document { status: 200, content_type: "text/html; charset=utf-8", filename: None,
                        body: r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>等待局域网 · TcpShow</title><h1>等待局域网地址</h1><p>请将电脑和手机连接同一 Wi-Fi，再刷新本页获取代理设置。</p><p><a href="/ios">iPhone 描述文件</a> · <a href="/cert.crt">Android CA 证书</a></p></html>"#.as_bytes().to_vec() }
                };
            };
            connection_document(page, ip, listen_port)
        }
        Page::Cert => {
            cert_document(cert_der, "application/x-x509-ca-cert", Some("TcpShow-CA.cer"), false, None)
        }
        Page::Pem => cert_document(
            cert_pem.map(str::as_bytes),
            "application/x-pem-file",
            Some("TcpShow-CA.pem"),
            false,
            None,
        ),
        Page::Profile => match cert_der {
            Some(der) => Document {
                status: 200,
                content_type: "application/x-apple-aspen-config",
                filename: Some("TcpShow.mobileconfig"),
                body: mobileconfig(der).into_bytes(),
            },
            None => missing_cert(),
        },
        Page::Missing => Document {
            status: 404,
            content_type: "text/html; charset=utf-8",
            filename: None,
            body: "<!doctype html><meta charset=\"utf-8\"><title>TcpShow</title><p>这个地址没有页面。</p><p><a href=\"/\">回到安装页</a></p>".as_bytes().to_vec(),
        },
    }
}

fn cert_document(
    bytes: Option<&[u8]>,
    content_type: &'static str,
    filename: Option<&'static str>,
    _pem: bool,
    _unused: Option<()>,
) -> Document {
    match bytes {
        Some(bytes) => Document {
            status: 200,
            content_type,
            filename,
            body: bytes.to_vec(),
        },
        None => missing_cert(),
    }
}

fn missing_cert() -> Document {
    Document {
        status: 503,
        content_type: "text/plain; charset=utf-8",
        filename: None,
        body: "证书还没生成，请先在电脑上打开 TcpShow。\n".into(),
    }
}

pub fn phone_url(ip: Ipv4Addr, port: u16) -> String {
    format!("http://{ip}:{port}/")
}

pub fn seen_host(uri: &Uri, headers: &HeaderMap) -> String {
    if let Some(authority) = uri.authority() {
        return authority.to_string();
    }
    headers
        .get(http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

fn phone_ip(seen_host: &str) -> Option<Ipv4Addr> {
    let (host, _) = split_host_port(seen_host);
    host.parse::<Ipv4Addr>()
        .ok()
        .filter(|ip| lan::ipv4_addrs().contains(ip))
        .or_else(lan::preferred_ipv4)
}

fn our_host(uri: &Uri, headers: &HeaderMap, listen_port: u16) -> bool {
    let host = if let Some(authority) = uri.authority() {
        authority.as_str().to_string()
    } else {
        headers
            .get(http::header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    if host.is_empty() {
        return false;
    }
    let (name, port) = split_host_port(&host);
    if port.unwrap_or(80) != listen_port {
        return false;
    }
    is_local_name(&name)
}

fn is_local_name(name: &str) -> bool {
    if name.eq_ignore_ascii_case("localhost")
        || name == "127.0.0.1"
        || name == "::1"
        || name.eq_ignore_ascii_case("tcpshow.local")
    {
        return true;
    }
    if let Ok(ip) = name.parse::<Ipv4Addr>() {
        return ip.is_loopback() || lan::ipv4_addrs().contains(&ip);
    }
    false
}

fn split_host_port(host: &str) -> (String, Option<u16>) {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some((name, rest)) = rest.split_once(']') {
            let port = rest.strip_prefix(':').and_then(|value| value.parse().ok());
            return (name.to_string(), port);
        }
    }
    if let Some((name, port)) = host.rsplit_once(':') {
        if !name.is_empty() && !name.contains(':') && port.chars().all(|ch| ch.is_ascii_digit()) {
            return (name.to_string(), port.parse().ok());
        }
    }
    (host.to_string(), None)
}

fn connection_document(page: Page, ip: Ipv4Addr, port: u16) -> Document {
    let (content_type, body) = if page == Page::Pac {
        let endpoint = format!("{ip}:{port}");
        let origin = if port == 80 {
            format!("http://{ip}/")
        } else {
            format!("http://{endpoint}/")
        };
        let pac = format!(
            r#"function FindProxyForURL(url, host) {{
    if (host === "{ip}" && (url.indexOf("{origin}") === 0 || url.indexOf("http://{endpoint}/") === 0)) return "DIRECT";
    if (url.indexOf("http:") === 0 || url.indexOf("https:") === 0) return "PROXY {endpoint}";
    return "DIRECT";
}}
"#
        );
        ("application/x-ns-proxy-autoconfig", pac)
    } else {
        let html = include_str!("pairing.html")
            .replace("{{PAC}}", &format!("http://{ip}:{port}/proxy.pac"))
            .replace("{{IP}}", &ip.to_string())
            .replace("{{PORT}}", &port.to_string());
        ("text/html; charset=utf-8", html)
    };
    Document {
        status: 200,
        content_type,
        filename: None,
        body: body.into_bytes(),
    }
}

pub fn check_document(https: bool) -> Document {
    let (title, note) = if https {
        (
            "HTTPS 连接已建立",
            "当前浏览器已通过 TcpShow 建立 TLS 连接。可以返回电脑，查看接下来的 HTTPS 请求。",
        )
    } else {
        (
            "HTTP 代理已连接",
            "这条 HTTP 请求已经到达电脑上的 TcpShow。需要查看 HTTPS 时，请回到连接页安装证书。",
        )
    };
    let body = format!(
        r##"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title} · TcpShow</title></head><body style="margin:0;background:#101722;color:#edf4f6;font:16px/1.7 system-ui,sans-serif"><main style="max-width:35em;margin:12vh auto;padding:24px"><strong style="color:#71d9bc">TcpShow</strong><h1 style="font-size:29px">{title}</h1><p>{note}</p><p style="color:#afbdc9">关闭此标签页即可返回。</p></main></body></html>"##
    );
    Document {
        status: 200,
        content_type: "text/html; charset=utf-8",
        filename: None,
        body: body.into_bytes(),
    }
}

fn mobileconfig(der: &[u8]) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>PayloadDisplayName</key><string>TcpShow CA</string>
<key>PayloadIdentifier</key><string>com.showx.tcpshow.ca</string>
<key>PayloadType</key><string>Configuration</string>
<key>PayloadUUID</key><string>8C1B6B2E-7A1D-4E5A-9C1A-6B2E8C1B6B2E</string>
<key>PayloadVersion</key><integer>1</integer>
<key>PayloadContent</key>
<array><dict>
<key>PayloadType</key><string>com.apple.security.root</string>
<key>PayloadIdentifier</key><string>com.showx.tcpshow.ca.cert</string>
<key>PayloadUUID</key><string>7B1A6A1D-6A0C-4D49-8B09-5A1D7B1A6A1D</string>
<key>PayloadVersion</key><integer>1</integer>
<key>PayloadDisplayName</key><string>TcpShow CA</string>
<key>PayloadCertificateFileName</key><string>TcpShow-CA.cer</string>
<key>PayloadContent</key><data>{data}</data>
</dict></array>
</dict></plist>
"#,
        data = base64(der),
    )
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) & 63] as char);
        out.push(TABLE[(n >> 12) & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn only_our_host_is_the_install_page() {
        let headers = host("127.0.0.1:8888");
        let uri = Uri::from_static("/cert.crt");
        assert_eq!(
            classify(&Method::GET, &uri, &headers, 8888),
            Some(Page::Cert)
        );
        let foreign = Uri::from_static("http://example.com/cert.crt");
        assert_eq!(classify(&Method::GET, &foreign, &headers, 8888), None);
        let other_port = host("127.0.0.1:80");
        let uri = Uri::from_static("/");
        assert_eq!(classify(&Method::GET, &uri, &other_port, 8888), None);
    }

    #[test]
    fn profile_contains_the_certificate() {
        let doc = render(
            Page::Profile,
            "127.0.0.1:8888",
            8888,
            Some(&[0x30, 0x01, 0x00]),
            None,
        );
        let text = String::from_utf8(doc.body).unwrap();
        assert!(text.contains("com.apple.security.root"));
        assert!(text.contains("MAEA"));
        assert_eq!(doc.filename, Some("TcpShow.mobileconfig"));
    }

    #[test]
    fn pac_is_limited_to_the_local_listener() {
        let uri = Uri::from_static("/proxy.pac");
        let headers = host("localhost:8123");
        for method in [Method::GET, Method::HEAD] {
            assert_eq!(classify(&method, &uri, &headers, 8123), Some(Page::Pac));
        }
        assert_eq!(
            classify(&Method::POST, &uri, &headers, 8123),
            Some(Page::Missing)
        );
        assert_eq!(classify(&Method::GET, &uri, &headers, 9000), None);
        assert_eq!(
            classify(
                &Method::GET,
                &Uri::from_static("http://example.org/proxy.pac"),
                &headers,
                8123
            ),
            None
        );
        let ip = Ipv4Addr::new(192, 168, 8, 12);
        let doc = connection_document(Page::Pac, ip, 8123);
        assert_eq!(doc.content_type, "application/x-ns-proxy-autoconfig");
        let text = String::from_utf8(doc.body).unwrap();
        assert!(text.contains("PROXY 192.168.8.12:8123"));
        assert!(text.contains("http://192.168.8.12:8123/"));
        assert!(text.contains("return \"DIRECT\";"));
        let foreign = render(Page::Pac, "203.0.113.55:1234;untrusted", 8123, None, None);
        assert!(!String::from_utf8(foreign.body)
            .unwrap()
            .contains("untrusted"));
    }

    #[test]
    fn mobile_instructions_include_matching_endpoints_and_certificate_downloads() {
        let doc = connection_document(Page::Home, Ipv4Addr::new(10, 5, 0, 23), 8123);
        let html = String::from_utf8(doc.body).unwrap();
        for expected in [
            "http://10.5.0.23:8123/proxy.pac",
            "value=\"10.5.0.23\"",
            "value=\"8123\"",
            "http://check.tcpshow.test/",
            "https://check.tcpshow.test/",
            "href=\"/ios\"",
            "href=\"/cert.crt\"",
            "恢复为原设置",
            "setSelectionRange",
            "长按",
        ] {
            assert!(html.contains(expected), "{expected}");
        }
        assert!(!html.contains("{{"));
        for (https, title) in [(false, "HTTP 代理已连接"), (true, "HTTPS 连接已建立")] {
            let response = check_document(https);
            assert_eq!(response.status, 200);
            let html = String::from_utf8(response.body).unwrap();
            assert!(html.contains(title));
            assert!(!html.contains("<script"));
        }
    }

    fn host(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::HOST, HeaderValue::from_str(value).unwrap());
        headers
    }
}
