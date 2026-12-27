//! Native gRPC and gRPC-Web. Envelopes may cross any number of HTTP frames.
//! The proxy retains bounded byte prefixes. Parsing and decompression happen
//! outside the store lock. Only final trailers are needed for list filters.
pub mod descriptors;
pub mod pause;
pub mod replay;
mod web;
pub use web::{har_web_trailers, web_trailers};
mod protobuf;
#[cfg(test)]
mod tests;

use std::borrow::Cow;

use http::HeaderMap;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};

use crate::store::{self, header_value, Session, DISPLAY_CAP};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    #[serde(default, skip_serializing_if = "no_edits")]
    pub edited: [u32; 2],
    // Stored as a separate length-prefixed block, like Session::req_body.
    #[serde(skip)]
    pub response: Vec<u8>,
    // HAR content.text is the decoded entity even if the headers still
    // advertise HTTP compression. Live captures hold on-wire bytes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub web_http_decoded: bool,
    pub trailers: Vec<(String, String)>,
    pub request_trailers: Vec<(String, String)>,
}

fn no_edits(count: &[u32; 2]) -> bool {
    *count == [0, 0]
}

pub fn is_grpc(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_content_type)
}

pub fn is_web(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_web_content_type)
}

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Native,
    Binary,
    Text,
}

#[derive(Clone, Copy)]
struct Format<'a> {
    transport: Transport,
    codec: &'a str,
}

fn format(value: &str) -> Option<Format<'_>> {
    let mime = value.split(';').next()?.trim();
    let (prefix, codec) = mime.split_once('+').unwrap_or((mime, "proto"));
    if codec.is_empty()
        || !codec
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
    {
        return None;
    }
    let transport = if prefix.eq_ignore_ascii_case("application/grpc") {
        Transport::Native
    } else if prefix.eq_ignore_ascii_case("application/grpc-web") {
        Transport::Binary
    } else if prefix.eq_ignore_ascii_case("application/grpc-web-text") {
        Transport::Text
    } else {
        return None;
    };
    Some(Format { transport, codec })
}

pub fn is_content_type(value: &str) -> bool {
    format(value).is_some_and(|f| f.transport == Transport::Native)
}

pub fn is_web_content_type(value: &str) -> bool {
    format(value).is_some_and(|f| f.transport != Transport::Native)
}

pub fn is_rpc_content_type(value: &str) -> bool {
    format(value).is_some()
}

// Trailers-only responses carry the final status in the initial header block.
fn final_value<'a>(session: &'a Session, name: &str) -> Option<&'a str> {
    session
        .capture
        .grpc
        .as_ref()
        .and_then(|capture| header_value(&capture.trailers, name))
        .or_else(|| header_value(&session.resp_headers, name))
}

pub fn status(session: &Session) -> Option<u32> {
    parse_status(final_value(session, "grpc-status")?)
}

pub(crate) fn parse_status(value: &str) -> Option<u32> {
    let value = value.trim();
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

pub fn status_name(code: u32) -> &'static str {
    match code {
        0 => "OK",
        1 => "CANCELLED",
        2 => "UNKNOWN",
        3 => "INVALID_ARGUMENT",
        4 => "DEADLINE_EXCEEDED",
        5 => "NOT_FOUND",
        6 => "ALREADY_EXISTS",
        7 => "PERMISSION_DENIED",
        8 => "RESOURCE_EXHAUSTED",
        9 => "FAILED_PRECONDITION",
        10 => "ABORTED",
        11 => "OUT_OF_RANGE",
        12 => "UNIMPLEMENTED",
        13 => "INTERNAL",
        14 => "UNAVAILABLE",
        15 => "DATA_LOSS",
        16 => "UNAUTHENTICATED",
        _ => "未定义状态",
    }
}

#[derive(Clone)]
pub struct Exchange {
    pub edited: [u32; 2],
    pub path: String,
    pub status: Option<u32>,
    pub invalid_status: bool,
    pub message: String,
    pub streams: [Stream; 2],
}

#[derive(Clone)]
pub struct Stream {
    pub data: Vec<u8>,
    transport: Transport,
    http_encoding: String,
    pub warning: Option<&'static str>,
    pub trailers: Vec<(String, String)>,
    encoding: String,
    codec: String,
    pub done: bool,
    pub truncated: bool,
}

impl Exchange {
    pub fn new(session: &Session) -> Self {
        let capture = session.capture.grpc.as_deref();
        let decoded = capture.is_some_and(|c| c.web_http_decoded);
        let request = header_value(&session.req_headers, "content-type").and_then(format);
        let response =
            header_value(&session.resp_headers, "content-type").unwrap_or(&session.content_type);
        let response = format(response);
        let fallback = Format {
            transport: Transport::Native,
            codec: "proto",
        };
        let req = request.or(response).unwrap_or(fallback);
        let resp = response.or(request).unwrap_or(fallback);
        let http_encoding = |headers: &[(String, String)]| {
            if decoded {
                String::new()
            } else {
                header_value(headers, "content-encoding")
                    .unwrap_or("")
                    .to_owned()
            }
        };
        let request_stream = Stream {
            transport: req.transport,
            codec: req.codec.into(),
            warning: None,
            http_encoding: http_encoding(&session.req_headers),
            data: session.req_body.clone(),
            trailers: capture
                .map(|c| c.request_trailers.clone())
                .unwrap_or_default(),
            encoding: header_value(&session.req_headers, "grpc-encoding")
                .unwrap_or("")
                .trim()
                .into(),
            done: session.capture.request_size_known || session.duration.is_some(),
            truncated: session.req_truncated,
        };
        let response_stream = Stream {
            data: capture.map(|c| c.response.clone()).unwrap_or_default(),
            trailers: capture.map(|c| c.trailers.clone()).unwrap_or_default(),
            encoding: header_value(&session.resp_headers, "grpc-encoding")
                .unwrap_or("")
                .trim()
                .into(),
            codec: resp.codec.into(),
            transport: resp.transport,
            warning: None,
            http_encoding: http_encoding(&session.resp_headers),
            done: session.capture.response_size_known || session.duration.is_some(),
            truncated: session.resp_truncated || (capture.is_none() && session.resp_size > 0),
        };
        let status = status(session);
        Self {
            edited: capture.map(|c| c.edited).unwrap_or_default(),
            path: session.path.clone(),
            status,
            invalid_status: status.is_none() && final_value(session, "grpc-status").is_some(),
            message: percent_decode_str(final_value(session, "grpc-message").unwrap_or_default())
                .decode_utf8_lossy()
                .into_owned(),
            streams: [request_stream, response_stream],
        }
    }
}

#[derive(Default)]
pub struct Index {
    offsets: Vec<u32>,
    // An incomplete final envelope is retried when more bytes arrive.
    consumed: usize,
}

impl Index {
    // Captures are append-only. A 2 MiB prefix needs at most 419,430 offsets,
    // even if every message is empty. No payload copies or eager decoding.
    pub fn update(&mut self, data: &[u8]) {
        if self.consumed > data.len() {
            *self = Self::default();
        }
        while data.len().saturating_sub(self.consumed) >= 5 {
            let bytes = &data[self.consumed..];
            let len = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
            if len > bytes.len() - 5 {
                break;
            }
            self.offsets.push(self.consumed as u32);
            self.consumed += 5 + len;
        }
    }

    pub fn len(&self) -> usize {
        self.offsets.len()
    }

    pub fn partial(&self, data: &[u8]) -> Option<String> {
        let rest = data.get(self.consumed..)?;
        match rest.len() {
            0 => None,
            1..=4 => Some(format!("消息头 {}/5 B", rest.len())),
            n => Some(format!(
                "载荷 {}/{} B",
                n - 5,
                u32::from_be_bytes(rest[1..5].try_into().unwrap())
            )),
        }
    }

    pub fn message<'a>(&self, data: &'a [u8], n: usize) -> Message<'a> {
        let start = self.offsets[n] as usize;
        let end = self
            .offsets
            .get(n + 1)
            .map_or(self.consumed, |v| *v as usize);
        Message {
            flag: data[start],
            payload: &data[start + 5..end],
        }
    }
}

pub struct Message<'a> {
    pub flag: u8,
    pub payload: &'a [u8],
}

pub struct Preview {
    pub kind: &'static str,
    pub text: String,
    pub warning: Option<String>,
}

impl Stream {
    pub fn protobuf(&self) -> bool {
        self.codec.eq_ignore_ascii_case("proto") || self.codec.eq_ignore_ascii_case("protobuf")
    }

    pub fn compression(&self, flag: u8) -> &str {
        match flag {
            0 => "未压缩",
            1 if self.encoding.is_empty() => "缺少 grpc-encoding",
            1 => &self.encoding,
            _ => "无效压缩标志",
        }
    }

    fn decompress<'a>(&self, message: &Message<'a>) -> Result<Cow<'a, [u8]>, &'static str> {
        match message.flag {
            0 => Ok(Cow::Borrowed(message.payload)),
            1 => {
                match self.encoding.to_ascii_lowercase().as_str() {
                    "gzip" | "deflate" | "br" => {}
                    "" | "identity" => return Err("压缩消息缺少有效的 grpc-encoding"),
                    _ => return Err("暂不支持此压缩算法"),
                }
                let bytes =
                    store::decode_one(&self.encoding, message.payload).ok_or("消息解压失败")?;
                if bytes.len() > DISPLAY_CAP {
                    return Err("解压后超过 2 MiB，已停止解析");
                }
                Ok(Cow::Owned(bytes))
            }
            _ => Err("无效的消息压缩标志，应为 0 或 1"),
        }
    }

    pub fn decode(&self, message: &Message<'_>) -> Preview {
        self.decode_with(message, None)
    }

    pub fn decode_with(
        &self,
        message: &Message<'_>,
        descriptor: Option<prost_reflect::MessageDescriptor>,
    ) -> Preview {
        let binary = |bytes, warning: &str| Preview {
            kind: "HEX",
            text: store::hex_dump(bytes),
            warning: Some(warning.into()),
        };
        let data = match self.decompress(message) {
            Ok(data) => data,
            Err(warning) => return binary(message.payload, warning),
        };
        if self.codec.eq_ignore_ascii_case("json") {
            let Ok(text) = std::str::from_utf8(&data) else {
                return binary(&data, "JSON 消息不是有效的 UTF-8");
            };
            // Bound allocations when formatting very large JSON arrays.
            if data.len() > 256 * 1024 {
                return Preview {
                    kind: "JSON",
                    text: text.into(),
                    warning: Some("消息较大，显示原文".into()),
                };
            }
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(&data) else {
                return binary(&data, "JSON 格式无效或嵌套过深");
            };
            return Preview {
                kind: "JSON",
                text: store::pretty_json(&value).unwrap_or_else(|| text.into()),
                warning: None,
            };
        }
        if !self.protobuf() {
            return binary(&data, "未知消息类型，显示二进制预览");
        }
        preview_protobuf(&data, descriptor)
    }
}

pub(crate) fn preview_protobuf(
    data: &[u8],
    descriptor: Option<prost_reflect::MessageDescriptor>,
) -> Preview {
    let fallback = if let Some(descriptor) = descriptor {
        match descriptors::render(descriptor, data) {
            Ok(preview) => return preview,
            Err(reason) => Some(reason),
        }
    } else {
        None
    };
    match protobuf::describe(data) {
        Ok((text, warning)) => Preview {
            kind: "Protobuf",
            text,
            warning: fallback.or(warning).map(str::to_owned),
        },
        Err(error) => Preview {
            kind: "HEX",
            text: store::hex_dump(data),
            warning: Some(error.into()),
        },
    }
}
