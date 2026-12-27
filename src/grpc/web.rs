//! HTTP content decoding precedes gRPC-Web text decoding. Base64 flushes
//! may be padded in the middle of an envelope, independent of HTTP chunks.
use super::{format, header_value, parse_status, store, Exchange, Stream, Transport, DISPLAY_CAP};
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine,
};
use http::{HeaderName, HeaderValue};
use percent_encoding::percent_decode_str;

type Headers = Vec<(String, String)>;
type Warning = &'static str;

fn text(bytes: &[u8], done: bool) -> (Vec<u8>, Option<Warning>) {
    let mut data = Vec::with_capacity(bytes.len() / 4 * 3);
    let mut encoded = [0; 4];
    let mut used = 0;
    let mut decoded = [0; 3];
    for &byte in bytes {
        if byte.is_ascii_whitespace() {
            continue;
        }
        encoded[used] = byte;
        used += 1;
        if used == 4 {
            let Ok(n) = STANDARD.decode_slice(encoded, &mut decoded) else {
                return (
                    data,
                    Some("gRPC-Web 文本中的 Base64 无效，仅显示此前的消息"),
                );
            };
            data.extend_from_slice(&decoded[..n]);
            used = 0;
        }
    }
    if used > 0 && done {
        if let Ok(n) = STANDARD_NO_PAD.decode_slice(&encoded[..used], &mut decoded) {
            data.extend_from_slice(&decoded[..n]);
        } else {
            return (data, Some("gRPC-Web 文本末尾的 Base64 不完整"));
        }
    }
    (data, None)
}

fn trailer_fields(payload: &[u8]) -> Result<Headers, Warning> {
    const BAD_HEADER: &str = "gRPC-Web 尾部格式无效";
    if payload.len() > 128 * 1024 {
        return Err("gRPC-Web 尾部超过 128 KiB");
    }
    let block = std::str::from_utf8(payload).map_err(|_| BAD_HEADER)?;
    let mut fields = Vec::new();
    for line in block.trim_end_matches("\r\n").split("\r\n") {
        if fields.len() >= 512 {
            return Err("gRPC-Web 尾部超过 512 项");
        }
        let (k, v) = line.split_once(':').ok_or(BAD_HEADER)?;
        let k = HeaderName::from_bytes(k.as_bytes()).map_err(|_| BAD_HEADER)?;
        HeaderValue::from_bytes(v.as_bytes()).map_err(|_| BAD_HEADER)?;
        fields.push((k.to_string(), v.trim_matches([' ', '\t']).into()));
    }
    Ok(fields)
}

// Find a final trailer at envelope boundaries, never by scanning payload
// strings for "grpc-status". Strip even a partial trailer from the data list.
fn split_trailers(data: &mut Vec<u8>, encoding: &str, done: bool) -> Result<Headers, Warning> {
    let mut start = 0;
    while start < data.len() {
        let frame = &data[start..];
        let trailer = frame[0] & 0x80 != 0;
        if frame.len() < 5
            || u32::from_be_bytes(frame[1..5].try_into().unwrap()) as usize > frame.len() - 5
        {
            if trailer {
                data.truncate(start);
                if done {
                    return Err("gRPC-Web 尾部帧不完整");
                }
            }
            break;
        }
        let len = u32::from_be_bytes(frame[1..5].try_into().unwrap()) as usize;
        if !trailer {
            if frame[0] > 1 {
                return Err("gRPC-Web 数据帧标志无效");
            }
            start += 5 + len;
            continue;
        }
        let fields = if frame.len() != len + 5 {
            Err("gRPC-Web 尾部之后仍有数据")
        } else {
            match frame[0] {
                0x80 => trailer_fields(&frame[5..]),
                0x81 => store::decode_one(encoding, &frame[5..])
                    .ok_or("gRPC-Web 压缩尾部无法解码")
                    .and_then(|payload| trailer_fields(&payload)),
                _ => Err("gRPC-Web 尾部标志无效"),
            }
        };
        data.truncate(start);
        return fields;
    }
    Ok(Vec::new())
}

pub(super) fn unpack(
    data: &mut Vec<u8>,
    transport: Transport,
    http_encoding: &str,
    encoding: &str,
    done: bool,
    response: bool,
) -> Result<Headers, Warning> {
    for (i, codec) in http_encoding
        .split(',')
        .rev()
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("identity"))
        .enumerate()
    {
        if !done {
            data.clear();
            return Ok(Vec::new());
        }
        if i >= 4 {
            data.clear();
            return Err("HTTP 压缩层数过多");
        }
        let raw = std::mem::take(data);
        *data = store::decode_one(codec, &raw).ok_or("gRPC-Web 的 HTTP 正文解压失败")?;
        if data.len() > DISPLAY_CAP {
            data.clear();
            return Err("HTTP 解压后超过 2 MiB，已停止解析");
        }
    }
    let mut warning = None;
    if transport == Transport::Text {
        (*data, warning) = text(data, done);
    }
    let trailers = if response {
        split_trailers(data, encoding, done)?
    } else {
        Vec::new()
    };
    match warning {
        Some(reason) => Err(reason),
        None => Ok(trailers),
    }
}

pub fn web_trailers(headers: &[(String, String)], body: &[u8]) -> Headers {
    read_trailers(
        headers,
        body,
        header_value(headers, "content-encoding").unwrap_or(""),
    )
}

pub fn har_web_trailers(headers: &[(String, String)], body: &[u8]) -> Headers {
    read_trailers(headers, body, "")
}

fn read_trailers(headers: &[(String, String)], body: &[u8], http_encoding: &str) -> Headers {
    let Some(media) = header_value(headers, "content-type").and_then(format) else {
        return Vec::new();
    };
    if media.transport == Transport::Native || body.is_empty() || body.len() > DISPLAY_CAP {
        return Vec::new();
    }
    let encoding = header_value(headers, "grpc-encoding").unwrap_or("");
    unpack(
        &mut body.to_vec(),
        media.transport,
        http_encoding,
        encoding,
        true,
        true,
    )
    .unwrap_or_default()
}

impl Stream {
    pub fn transport_label(&self) -> Option<&'static str> {
        match self.transport {
            Transport::Native => None,
            Transport::Binary => Some("Web · 二进制"),
            Transport::Text => Some("Web · Base64"),
        }
    }
}

impl Exchange {
    pub fn unpack_web(&mut self) {
        for (i, s) in self.streams.iter_mut().enumerate() {
            if s.transport == Transport::Native {
                continue;
            }
            match unpack(
                &mut s.data,
                s.transport,
                &s.http_encoding,
                &s.encoding,
                s.done || s.truncated,
                i == 1,
            ) {
                Err(reason) => s.warning = Some(reason),
                Ok(fields) if !fields.is_empty() && !s.truncated => {
                    // A live stream or an older snapshot may still lack the
                    // parsed trailers saved at response completion.
                    if s.trailers.is_empty() {
                        s.trailers = fields;
                    }
                    if let Some(status) = header_value(&s.trailers, "grpc-status") {
                        self.status = parse_status(status);
                        self.invalid_status = self.status.is_none();
                    }
                    if let Some(msg) = header_value(&s.trailers, "grpc-message") {
                        self.message = percent_decode_str(msg).decode_utf8_lossy().into_owned();
                    }
                }
                Ok(_) => {}
            }
        }
    }
}
