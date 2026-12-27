//! The shared HTTP fields of Charles' interchange formats. Ignore opaque Java
//! flow metadata, TLS objects, and host processes. Never instantiate them.
use super::*;
use crate::store::{
    decode_for_display, header_value, CaptureMeta, NetworkTiming, RawResponse, Session, DISPLAY_CAP,
};
use http::{HeaderName, HeaderValue, Method, Uri, Version};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Record {
    pub status: String,
    pub method: String,
    pub protocol_version: String,
    #[serde(alias = "protocol")]
    pub scheme: String,
    pub host: String,
    pub port: i32,
    pub actual_port: i32,
    pub path: Option<String>,
    pub query: Option<String>,
    pub tunnel: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub times: Times,
    pub durations: Durations,
    pub total_size: u64,
    pub request: Part,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<Part>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_show_state: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Times {
    pub start: String,
    pub request_begin: Option<String>,
    pub request_complete: Option<String>,
    pub response_begin: Option<String>,
    pub end: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Durations {
    pub total: Option<i64>,
    pub dns: Option<i64>,
    pub connect: Option<i64>,
    pub ssl: Option<i64>,
    pub request: Option<i64>,
    pub response: Option<i64>,
    pub latency: Option<i64>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Part {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub sizes: Sizes,
    pub mime_type: Option<String>,
    pub charset: Option<String>,
    pub content_encoding: Option<String>,
    pub header: Option<Head>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Body>,
    #[serde(skip)]
    pub bytes: Vec<u8>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Sizes {
    pub headers: Option<i64>,
    pub body: Option<i64>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Head {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_line: Option<String>,
    #[serde(deserialize_with = "fields")]
    pub headers: Vec<Field>,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Field {
    pub name: String,
    pub value: String,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Body {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoded: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub charset: Option<String>,
}
fn fields<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<Field>, D::Error> {
    use serde::de::{Error, SeqAccess, Visitor};
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = Vec<Field>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("HTTP 消息头数组")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut fields = Vec::new();
            let mut total = 0;
            while let Some(f) = seq.next_element::<Field>()? {
                total += f.name.len() + f.value.len();
                if total > 131072 || fields.len() >= 4096 {
                    return Err(A::Error::custom("消息头过多或过大"));
                }
                fields.push(f);
            }
            Ok(fields)
        }
    }
    de.deserialize_seq(Fields)
}

pub(super) fn date(s: &str) -> Result<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).context("会话时间格式无效")
}
pub(super) fn timestamp(t: OffsetDateTime) -> Result<String> {
    // Charles uses millisecond precision even for exact seconds.
    let value = t.to_offset(time::UtcOffset::UTC).format(&Rfc3339)?;
    Ok(format!("{}.{:03}+00:00", &value[..19], t.millisecond()))
}
fn ms(d: Duration) -> i64 {
    d.as_millis().min(i64::MAX as u128) as i64
}
fn duration(ms: Option<i64>) -> Option<Duration> {
    ms.filter(|&n| n >= 0)
        .map(|n| Duration::from_millis(n as u64))
}
fn version(s: &str) -> Result<Version> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "http/1.0" | "1.0" => Version::HTTP_10,
        "http/0.9" => Version::HTTP_09,
        "" | "http/1.1" | "1.1" => Version::HTTP_11,
        "http/2" | "http/2.0" | "h2" | "2.0" | "2" => Version::HTTP_2,
        "http/3" | "http/3.0" | "h3" => Version::HTTP_3,
        _ => bail!("不支持的 HTTP 版本"),
    })
}

struct Entity {
    headers: Vec<(String, String)>,
    data: Vec<u8>,
    size: u64,
    clipped: bool,
}
impl Part {
    pub fn inline(&mut self) {
        if !self.bytes.is_empty() {
            self.body = Some(Body {
                encoding: Some("base64".into()),
                encoded: Some(STANDARD.encode(&self.bytes)),
                ..Default::default()
            });
        }
    }
    fn entity(mut self, no_body: bool) -> Result<Entity> {
        let expected = self.sizes.body.filter(|&n| n >= 0).map(|n| n as u64);
        let mut headers = Vec::new();
        let mut length = 0;
        if let Some(head) = self.header {
            for Field { name, value } in head.headers {
                if name.starts_with(':') {
                    continue;
                }
                length += name.len() + value.len();
                ensure!(
                    headers.len() < 4096
                        && length <= 131072
                        && HeaderName::from_bytes(name.as_bytes()).is_ok()
                        && HeaderValue::from_bytes(value.as_bytes()).is_ok(),
                    "消息头无效或过大"
                );
                headers.push((name, value));
            }
        }
        for (name, value) in [
            ("Content-Type", self.mime_type),
            ("Content-Encoding", self.content_encoding),
        ] {
            if let Some(v) =
                value.filter(|v| !v.is_empty() && header_value(&headers, name).is_none())
            {
                ensure!(
                    v.len() <= 2048 && HeaderValue::from_bytes(v.as_bytes()).is_ok(),
                    "媒体类型或编码无效"
                );
                headers.push((name.into(), v));
            }
        }
        if let Some(b) = self.body {
            ensure!(self.bytes.is_empty(), "发现重复正文");
            if let Some(s) = b.encoded.or_else(|| {
                if b.encoding.as_deref() == Some("base64") {
                    b.text.clone()
                } else {
                    None
                }
            }) {
                ensure!(
                    b.encoding
                        .as_deref()
                        .is_none_or(|e| e.eq_ignore_ascii_case("base64")),
                    "不支持的正文编码"
                );
                self.bytes = STANDARD
                    .decode(
                        s.bytes()
                            .filter(|v| !v.is_ascii_whitespace())
                            .collect::<Vec<_>>(),
                    )
                    .context("正文 Base64 无效")?;
            } else if let Some(text) = b.text {
                let charset = b
                    .charset
                    .or(self.charset)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                // Charles' default text representation can map each byte to a
                // Latin-1 character. A declared length disambiguates UTF-8.
                let latin = matches!(charset.as_str(), "iso-8859-1" | "latin1")
                    || (charset.is_empty()
                        && expected != Some(text.len() as u64)
                        && expected == Some(text.chars().count() as u64));
                self.bytes = if latin && text.chars().all(|c| u32::from(c) < 256) {
                    text.chars().map(|c| c as u8).collect()
                } else {
                    text.into_bytes()
                };
            }
        }
        let n = self.bytes.len() as u64;
        let size = expected.unwrap_or(n);
        let clipped = self.truncated
            || (!no_body && size != n)
            || n > DISPLAY_CAP as u64
            || !no_body
                && header_value(&headers, "content-length")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .is_some_and(|v| v != n);
        self.bytes.truncate(DISPLAY_CAP);
        self.bytes.shrink_to_fit();
        Ok(Entity {
            headers,
            data: self.bytes,
            size,
            clipped,
        })
    }
    fn capture(s: &Session, response: bool, path: &str) -> Self {
        let (headers, sz, clipped, first) = if response {
            let reason = http::StatusCode::from_u16(s.status)
                .ok()
                .and_then(|v| v.canonical_reason())
                .unwrap_or("");
            (
                &s.resp_headers,
                s.resp_size,
                s.resp_truncated,
                format!(
                    "{:?} {} {reason}",
                    s.capture
                        .response_version
                        .unwrap_or(s.capture.request_version),
                    s.status
                ),
            )
        } else {
            (
                &s.req_headers,
                s.req_size,
                s.req_truncated,
                format!("{} {} {:?}", s.method, path, s.capture.request_version),
            )
        };
        let bytes = s.body_bytes(response).unwrap_or_default().to_owned();
        let decoded = (response
            && s.capture
                .raw_response
                .as_ref()
                .is_some_and(|v| v.har_decoded))
            || s.capture.grpc.as_ref().is_some_and(|v| v.web_http_decoded);
        let mut fields: Vec<_> = headers
            .iter()
            .filter(|(k, _)| {
                !decoded
                    || !(k.eq_ignore_ascii_case("content-encoding")
                        || k.eq_ignore_ascii_case("content-length"))
            })
            .map(|(k, v)| Field {
                name: k.clone(),
                value: v.clone(),
            })
            .collect();
        if response {
            if let Some(grpc) = &s.capture.grpc {
                for (k, v) in &grpc.trailers {
                    if !k.starts_with(':') && header_value(headers, k).is_none() {
                        fields.push(Field {
                            name: k.clone(),
                            value: v.clone(),
                        });
                    }
                }
            }
        }
        let first_line = if s.capture.request_version == Version::HTTP_2 {
            let mut pseudo = if response {
                vec![Field {
                    name: ":status".into(),
                    value: s.status.to_string(),
                }]
            } else {
                vec![
                    Field {
                        name: ":method".into(),
                        value: s.method.clone(),
                    },
                    Field {
                        name: ":scheme".into(),
                        value: s.scheme.clone(),
                    },
                    Field {
                        name: ":authority".into(),
                        value: s.host.clone(),
                    },
                    Field {
                        name: ":path".into(),
                        value: path.into(),
                    },
                ]
            };
            fields.retain(|f| !f.name.starts_with(':'));
            pseudo.append(&mut fields);
            fields = pseudo;
            None
        } else {
            Some(first)
        };
        let count = first_line.as_ref().map_or(2, |line| line.len() + 4)
            + fields
                .iter()
                .map(|f| f.name.len() + f.value.len() + 4)
                .sum::<usize>();
        let mime = header_value(headers, "content-type").unwrap_or_default();
        let mut parts = mime.split(';');
        let mime_type = parts
            .next()
            .filter(|s| !s.is_empty())
            .map(|s| s.trim().to_string());
        let charset = parts
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("charset"))
            .map(|(_, v)| v.trim().trim_matches('"').to_string());
        let size = if decoded { bytes.len() as u64 } else { sz };
        Self {
            status: response.then_some(s.status),
            sizes: Sizes {
                headers: Some(count as i64),
                body: Some(size.min(i64::MAX as u64) as i64),
            },
            mime_type,
            charset,
            content_encoding: if decoded {
                None
            } else {
                header_value(headers, "content-encoding").map(str::to_string)
            },
            header: Some(Head {
                first_line,
                headers: fields,
            }),
            body: None,
            truncated: clipped || bytes.len() as u64 != size,
            bytes,
        }
    }
}

impl Record {
    pub fn into_session(self) -> Result<Session> {
        let scheme = self.scheme.to_ascii_lowercase();
        ensure!(
            matches!(scheme.as_str(), "http" | "https"),
            "只支持 HTTP 和 HTTPS 事务"
        );
        ensure!(
            self.method.len() <= 256 && Method::from_bytes(self.method.as_bytes()).is_ok(),
            "方法无效"
        );
        let host = if self.host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("[{}]", self.host)
        } else {
            self.host
        };
        ensure!(
            !host.contains(['@', '/', '?', '#', '\\'])
                && host
                    .parse::<http::uri::Authority>()
                    .is_ok_and(|a| a.host() == host),
            "主机名无效"
        );
        let default = if scheme == "https" { 443 } else { 80 };
        ensure!((-1..=65535).contains(&self.port), "端口无效");
        let host = if self.port <= 0 || self.port == default {
            host
        } else {
            format!("{host}:{}", self.port)
        };
        let mut path = self
            .path
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/".into());
        if self.method == "CONNECT" && !path.starts_with('/') {
            path = "/".into();
        }
        if let Some(query) = self.query.filter(|_| !path.contains('?')) {
            path.push('?');
            path.push_str(&query);
        }
        ensure!(
            path.starts_with('/') && !path.contains(['#', '\\']),
            "路径无效"
        );
        let url = format!("{scheme}://{host}{path}");
        ensure!(
            url.len() <= 65535 && crate::rules::rewrite::valid_url(&url.parse::<Uri>()?),
            "URL 无效"
        );
        let mut meta = CaptureMeta::new(version(&self.protocol_version)?);
        meta.notes = self.notes.unwrap_or_default();
        ensure!(meta.notes.chars().count() <= 4096, "备注超过 4096 字符");
        meta.started_at = date(&self.times.start)?;
        let after = |s: &Option<String>| -> Option<Duration> {
            (date(s.as_ref()?).ok()? - meta.started_at).try_into().ok()
        };
        let total = after(&self.times.end)
            .or_else(|| duration(self.durations.total))
            .unwrap_or_default();
        let state = self.tcp_show_state.as_deref().unwrap_or(&self.status);
        let pending = matches!(state, "PENDING" | "ACTIVE" | "IN_PROGRESS");
        let start_headers = after(&self.times.response_begin)
            .or_else(|| duration(self.durations.response).map(|v| total.saturating_sub(v)))
            .unwrap_or(total)
            .min(total);
        meta.response_headers_after = Some(start_headers);
        let ds = self.durations;
        let net = NetworkTiming {
            dns: duration(ds.dns),
            tcp: duration(ds.connect),
            tls: duration(ds.ssl),
            send: duration(ds.request),
            ..Default::default()
        };
        meta.request_ready_after = after(&self.times.request_begin)
            .unwrap_or_default()
            .min(start_headers)
            .saturating_sub(net.setup());
        if net.dns.is_some() || net.tcp.is_some() || net.tls.is_some() || net.send.is_some() {
            meta.network = Some(net);
        }
        let resp = self.response.unwrap_or_default();
        let status = resp.status.unwrap_or(0);
        ensure!(
            status == 0 || http::StatusCode::from_u16(status).is_ok(),
            "状态码无效"
        );
        if let Some(v) = resp
            .header
            .as_ref()
            .and_then(|h| h.first_line.as_ref())
            .and_then(|v| v.split_whitespace().next())
        {
            meta.response_version = version(v).ok();
        }
        let missing_header = self.request.header.is_none();
        let req = self.request.entity(false)?;
        let res = resp.entity(self.method == "HEAD" || matches!(status, 204 | 304))?;
        let content_type = header_value(&res.headers, "content-type")
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_owned();
        let req_display = decode_for_display(&req.headers, &req.data);
        let resp_display = decode_for_display(&res.headers, &res.data);
        if crate::grpc::is_rpc_content_type(&content_type)
            || header_value(&req.headers, "content-type")
                .is_some_and(crate::grpc::is_rpc_content_type)
        {
            let trailers = if crate::grpc::is_web_content_type(&content_type) && !res.clipped {
                crate::grpc::web_trailers(&res.headers, &res.data)
            } else {
                Vec::new()
            };
            meta.grpc = Some(Box::new(crate::grpc::Capture {
                response: res.data,
                trailers,
                ..Default::default()
            }));
        } else if !res.data.is_empty() {
            meta.raw_response = Some(RawResponse {
                bytes: res.data,
                har_decoded: false,
            });
        }
        let error = if !pending && (status == 0 || matches!(state, "FAILED" | "ABORTED" | "ERROR"))
        {
            "Charles 中的请求未成功完成".into()
        } else {
            String::new()
        };
        Ok(Session {
            id: 0,
            updated: 0,
            capture: meta,
            scheme,
            method: self.method,
            host,
            path,
            url,
            status,
            content_type,
            req_headers: req.headers,
            resp_headers: res.headers,
            req_body: req.data,
            req_display,
            resp_display,
            req_truncated: req.clipped || missing_header || pending,
            resp_truncated: res.clipped || pending,
            req_size: req.size,
            resp_size: res.size,
            duration: (!pending).then_some(total),
            error,
        })
    }
    pub fn capture(s: &Session) -> Result<Self> {
        let uri = s.url.parse::<Uri>()?;
        ensure!(crate::rules::rewrite::valid_url(&uri), "会话 URL 无效");
        let meta = &s.capture;
        let total = s.duration.unwrap_or_default();
        let headers = meta.response_headers_after.unwrap_or(total).min(total);
        let ready = meta.request_ready_after.min(headers);
        let net = meta.network.unwrap_or_default();
        let [before, dns, tcp, tls, send, wait] = net.parts(headers - ready);
        let begin = ready + before + dns + tcp + tls;
        let at = |d: Duration| -> Result<String> {
            timestamp(
                meta.started_at
                    .checked_add(time::Duration::try_from(d)?)
                    .context("时间超出范围")?,
            )
        };
        let times = Times {
            start: at(Duration::ZERO)?,
            request_begin: Some(at(begin)?),
            request_complete: Some(at(begin + send)?),
            response_begin: Some(at(headers)?),
            end: Some(at(total)?),
        };
        let request = Part::capture(s, false, uri.path_and_query().map_or("/", |s| s.as_str()));
        let response = Part::capture(s, true, "");
        let total_size = [&request, &response]
            .iter()
            .flat_map(|p| [p.sizes.body, p.sizes.headers])
            .flatten()
            .map(|n| n as u64)
            .fold(0, u64::saturating_add);
        Ok(Self {
            status: "COMPLETE".into(),
            tcp_show_state: if s.duration.is_none() {
                Some("PENDING".into())
            } else if s.error.is_empty() {
                None
            } else {
                Some("FAILED".into())
            },
            method: s.method.clone(),
            protocol_version: if meta.request_version == Version::HTTP_2 {
                "HTTP/2".into()
            } else {
                format!("{:?}", meta.request_version)
            },
            scheme: s.scheme.clone(),
            host: uri.host().context("缺少主机")?.to_string(),
            port: uri
                .port_u16()
                .unwrap_or(if s.scheme == "https" { 443 } else { 80 })
                .into(),
            actual_port: -1,
            path: Some(uri.path().into()),
            query: uri.query().map(str::to_owned),
            notes: (!meta.notes.is_empty()).then(|| meta.notes.clone()),
            tunnel: s.method == "CONNECT",
            times,
            durations: Durations {
                total: Some(ms(total)),
                dns: net.dns.map(ms),
                connect: net.tcp.map(ms),
                ssl: net.tls.map(ms),
                request: Some(ms(send)),
                response: Some(ms(total - headers)),
                latency: Some(ms(wait)),
            },
            total_size,
            request,
            response: (s.status != 0 || !response.bytes.is_empty()).then_some(response),
        })
    }
}
