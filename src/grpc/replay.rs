//! Editing works on a snapshot. Untouched envelopes keep their original bytes,
//! including message compression. The outer transport is rebuilt only on edit.
use super::{descriptors, format, Exchange, Index, Stream, Transport, DISPLAY_CAP};
use crate::store::{header_value, Session};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use flate2::{
    write::{GzEncoder, ZlibEncoder},
    Compression,
};
use prost_reflect::{
    prost::Message, text_format::FormatOptions, DynamicMessage, MessageDescriptor,
};
use std::collections::BTreeMap;
use std::io::Write;

pub const MESSAGE_CAP: usize = 64 * 1024;
pub const INPUT_CAP: usize = 4 * MESSAGE_CAP;

pub struct Messages {
    stream: Stream,
    index: Index,
    schema: Option<MessageDescriptor>,
    // Only edited messages have copies. Store compressed payloads so that
    // switching between them never expands every message in a long stream.
    edits: BTreeMap<usize, Vec<u8>>,
    size: usize,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Json,
    Protobuf,
    Hex,
}

pub struct Draft {
    pub mode: Mode,
    pub text: String,
    initial: String,
}

impl Draft {
    pub fn dirty(&self) -> bool {
        self.text != self.initial
    }
}

impl Messages {
    // A breakpoint edits one already-unwrapped envelope. The streaming
    // adapter owns HTTP/Base64 framing on either side of this editor.
    pub(super) fn single(
        mut stream: Stream,
        index: Index,
        schema: Option<MessageDescriptor>,
    ) -> Self {
        if stream.transport == Transport::Text {
            stream.transport = Transport::Binary;
        }
        Self {
            size: stream.data.len(),
            schema: schema.filter(|_| stream.protobuf()),
            stream,
            index,
            edits: BTreeMap::new(),
        }
    }

    pub fn new(session: &Session, schema: Option<MessageDescriptor>) -> Result<Self> {
        ensure!(session.method == "POST", "只能重发 POST 方式的 RPC");
        ensure!(
            session.capture.request_size_known
                && !session.req_truncated
                && session.req_size == session.req_body.len() as u64
                && session.req_body.len() <= DISPLAY_CAP,
            "请求流尚未结束或只保留了部分数据，不能重发"
        );
        for field in ["content-type", "content-encoding", "grpc-encoding"] {
            ensure!(
                session
                    .req_headers
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case(field))
                    .count()
                    <= 1,
                "请求含多个 {field}，无法确定编码"
            );
        }
        let kind = header_value(&session.req_headers, "content-type")
            .and_then(format)
            .context("请求缺少有效的 gRPC 或 gRPC-Web 类型")?;
        let exchange = Exchange::new(session);
        ensure!(
            kind.transport != Transport::Native
                || exchange.streams[0].http_encoding.trim().is_empty()
                || exchange.streams[0]
                    .http_encoding
                    .eq_ignore_ascii_case("identity"),
            "原生 gRPC 暂不支持 HTTP 层压缩"
        );
        // Only decode the outbound stream. A long-running server stream need
        // not finish before a completed request can be replayed.
        let [mut stream, _] = exchange.streams;
        ensure!(stream.trailers.is_empty(), "暂不支持含独立请求尾部的 RPC");
        if stream.transport != Transport::Native {
            super::web::unpack(
                &mut stream.data,
                stream.transport,
                &stream.http_encoding,
                &stream.encoding,
                true,
                false,
            )
            .map_err(anyhow::Error::msg)?;
        }
        let size = stream.data.len();
        let mut index = Index::default();
        index.update(&stream.data);
        ensure!(
            index.len() != 0 && index.partial(&stream.data).is_none(),
            "请求中没有完整的 RPC 消息或存在未收完的消息"
        );
        for n in 0..index.len() {
            let flag = index.message(&stream.data, n).flag;
            ensure!(flag <= 1, "第 {} 条消息的压缩标志无效", n + 1);
            ensure!(
                flag == 0
                    || (!stream.encoding.is_empty()
                        && !stream.encoding.eq_ignore_ascii_case("identity")),
                "压缩消息缺少有效的 grpc-encoding"
            );
        }
        let schema = schema.filter(|_| stream.protobuf());
        Ok(Self {
            stream,
            index,
            schema,
            edits: BTreeMap::new(),
            size,
        })
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }
    pub fn changed(&self) -> usize {
        self.edits.len()
    }
    pub fn reset_all(&mut self) {
        self.edits.clear();
        self.size = self.stream.data.len();
    }
    pub fn schema_name(&self) -> Option<&str> {
        self.schema.as_ref().map(|s| s.full_name())
    }
    pub fn has_text_mode(&self) -> bool {
        self.schema.is_some() || self.stream.codec.eq_ignore_ascii_case("json")
    }
    pub fn transport(&self) -> &'static str {
        self.stream
            .transport_label()
            .unwrap_or("原生 gRPC · HTTP/2")
    }
    pub fn compression(&self, n: usize) -> &str {
        self.stream
            .compression(self.index.message(&self.stream.data, n).flag)
    }
    pub fn reset(&mut self, n: usize) {
        if let Some(previous) = self.edits.remove(&n) {
            self.size =
                self.size - previous.len() + self.index.message(&self.stream.data, n).payload.len();
        }
    }

    pub fn draft(&self, n: usize, hex: bool) -> Result<Draft> {
        let mut msg = self.index.message(&self.stream.data, n);
        if let Some(data) = self.edits.get(&n) {
            msg.payload = data;
        }
        let bytes = self.stream.decompress(&msg).map_err(anyhow::Error::msg)?;
        ensure!(
            bytes.len() <= MESSAGE_CAP,
            "单条消息解压后超过 64 KiB，仅可保留原样"
        );
        let (mode, text) = if !hex && self.stream.codec.eq_ignore_ascii_case("json") {
            (
                Mode::Json,
                String::from_utf8(bytes.into_owned()).context("JSON 不是 UTF-8")?,
            )
        } else if let Some(schema) = self.schema.as_ref().filter(|_| !hex) {
            let preview =
                descriptors::render(schema.clone(), &bytes).map_err(anyhow::Error::msg)?;
            ensure!(
                preview.warning.is_none(),
                "消息包含未知字段或超出解析上限，改用 HEX 可保留所有字节"
            );
            let msg = DynamicMessage::decode(schema.clone(), bytes.as_ref())?;
            let text = msg
                .to_text_format_with_options(&FormatOptions::new().pretty(true).expand_any(false));
            // Retain opaque fields rather than discard them silently when a
            // partial descriptor was imported or text cannot round-trip.
            ensure!(
                text.len() <= INPUT_CAP && parse_proto(schema, &text)? == msg,
                "当前定义无法无损转为 Protobuf 文本，请用 HEX"
            );
            (Mode::Protobuf, text)
        } else {
            use std::fmt::Write;
            let mut text = String::with_capacity(bytes.len() * 3);
            for (i, byte) in bytes.iter().enumerate() {
                if i != 0 {
                    text.push(if i % 16 == 0 { '\n' } else { ' ' });
                }
                write!(text, "{byte:02X}").unwrap();
            }
            (Mode::Hex, text)
        };
        Ok(Draft {
            mode,
            initial: text.clone(),
            text,
        })
    }

    pub fn apply(&mut self, n: usize, draft: &mut Draft) -> Result<()> {
        if !draft.dirty() {
            return Ok(());
        }
        let input = draft.text.as_str();
        ensure!(input.len() <= INPUT_CAP, "编辑文本不能超过 256 KiB");
        let mut data = match draft.mode {
            Mode::Json => input.as_bytes().to_vec(),
            Mode::Protobuf => {
                parse_proto(self.schema.as_ref().context("未找到请求类型")?, input)?.encode_to_vec()
            }
            Mode::Hex => hex_bytes(input)?,
        };
        ensure!(data.len() <= MESSAGE_CAP, "编辑后单条消息不能超过 64 KiB");
        if self.stream.codec.eq_ignore_ascii_case("json") {
            serde_json::from_slice::<serde_json::Value>(&data).context("JSON 语法错误")?;
        }
        let original = self.index.message(&self.stream.data, n);
        if self
            .stream
            .decompress(&original)
            .map_err(anyhow::Error::msg)?
            .as_ref()
            == data
        {
            self.reset(n);
            draft.initial.clone_from(&draft.text);
            return Ok(());
        }
        if original.flag == 1 {
            data = compress(&self.stream.encoding, &data)?;
        }
        let current = self.edits.get(&n).map_or(original.payload.len(), Vec::len);
        let size = self.size - current + data.len();
        ensure!(size <= DISPLAY_CAP, "修改后的请求流超过 2 MiB");
        self.size = size;
        self.edits.insert(n, data);
        draft.initial.clone_from(&draft.text);
        Ok(())
    }

    /// None means to send the exact original body, including any unusual
    /// padding boundaries in gRPC-Web text and original HTTP coding.
    pub fn body(&self) -> Result<Option<Vec<u8>>> {
        if self.edits.is_empty() {
            return Ok(None);
        }
        let mut data = Vec::with_capacity(self.size);
        for i in 0..self.len() {
            let message = self.index.message(&self.stream.data, i);
            let payload = self.edits.get(&i).map_or(message.payload, Vec::as_slice);
            data.push(message.flag);
            data.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            data.extend_from_slice(payload);
        }
        if self.stream.transport == Transport::Text {
            data = STANDARD.encode(data).into_bytes();
        }
        for codec in self
            .stream
            .http_encoding
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("identity"))
        {
            data = compress(codec, &data)?;
        }
        ensure!(data.len() <= DISPLAY_CAP, "重建后的请求超过 2 MiB");
        Ok(Some(data))
    }
}

fn compress(encoding: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    match encoding.to_ascii_lowercase().as_str() {
        "gzip" | "x-gzip" => {
            let mut writer = GzEncoder::new(&mut data, Compression::fast());
            writer.write_all(bytes)?;
            writer.finish()?;
        }
        "deflate" => {
            let mut writer = ZlibEncoder::new(&mut data, Compression::fast());
            writer.write_all(bytes)?;
            writer.finish()?;
        }
        "br" => brotli::CompressorWriter::new(&mut data, 4096, 3, 18).write_all(bytes)?,
        _ => bail!("不支持此压缩算法"),
    };
    Ok(data)
}

fn hex_bytes(input: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut hi = None;
    for ch in input.chars().filter(|c| !c.is_ascii_whitespace()) {
        let n = ch
            .to_digit(16)
            .context("请按十六进制填写字节，例如 08 2A")? as u8;
        match hi.take() {
            Some(h) => bytes.push(h * 16 + n),
            None => hi = Some(n),
        }
    }
    ensure!(hi.is_none(), "每个字节需要两位十六进制数字");
    Ok(bytes)
}

fn parse_proto(schema: &MessageDescriptor, input: &str) -> Result<DynamicMessage> {
    // prost-reflect's TextFormat parser is recursive. Bound nesting before
    // passing arbitrary pasted text, without counting brackets in strings.
    let (mut depth, mut quote, mut escape, mut comment) = (0usize, None, false, false);
    for c in input.chars() {
        if comment {
            comment = c != '\n';
        } else if escape {
            escape = false;
        } else if let Some(q) = quote {
            if c == '\\' {
                escape = true;
            } else if c == q {
                quote = None;
            }
        } else if c == '#' {
            comment = true;
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if matches!(c, '{' | '<' | '[') {
            depth += 1;
            ensure!(depth <= 32, "Protobuf 文本嵌套超过 32 层");
        } else if matches!(c, '}' | '>' | ']') {
            depth = depth.saturating_sub(1);
        }
    }
    DynamicMessage::parse_text_format(schema.clone(), input).context("Protobuf 文本无效")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::sample;
    use prost_reflect::DescriptorPool;

    fn envelope(flag: u8, bytes: &[u8]) -> Vec<u8> {
        let mut data = vec![flag];
        data.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        data.extend_from_slice(bytes);
        data
    }
    fn source(mime: &str, data: Vec<u8>) -> Session {
        let mut s = sample("POST", "rpc.test", "/demo/Run", "http://rpc.test/demo/Run");
        s.req_headers = vec![("content-type".into(), mime.into())];
        s.req_size = data.len() as u64;
        s.req_body = data;
        s
    }

    #[test]
    fn imported_proto_text_edits_rebuild_lengths_but_unknowns_require_hex() {
        let schema = DescriptorPool::global()
            .get_message_by_name("google.protobuf.Int32Value")
            .unwrap();
        let mut data = envelope(0, &[8, 42]);
        data.extend(envelope(0, &[16, 4]));
        let source = source("application/grpc", data);
        let mut messages = Messages::new(&source, Some(schema.clone())).unwrap();
        let mut draft = messages.draft(0, false).unwrap();
        assert!(draft.text.contains("value: 42"));
        draft.text = "bad: 1".into();
        assert!(messages.apply(0, &mut draft).is_err());
        assert!(messages.body().unwrap().is_none());
        draft.text = "value: 150".into();
        messages.apply(0, &mut draft).unwrap();
        assert_eq!(
            messages.body().unwrap().unwrap(),
            [0, 0, 0, 0, 3, 8, 150, 1, 0, 0, 0, 0, 2, 16, 4]
        );
        assert!(messages.draft(1, false).is_err());
        let mut raw = messages.draft(1, true).unwrap();
        assert_eq!(raw.text, "10 04");
        raw.text = "10 06".into();
        messages.apply(1, &mut raw).unwrap();
        assert_eq!(messages.changed(), 2);
        messages.reset(0);
        assert_eq!(
            messages.body().unwrap().unwrap(),
            [0, 0, 0, 0, 2, 8, 42, 0, 0, 0, 0, 2, 16, 6]
        );
        messages.reset_all();
        assert!(messages.body().unwrap().is_none());
        assert!(parse_proto(&schema, &"a {".repeat(40)).is_err());
    }

    #[test]
    fn web_binary_and_text_preserve_http_and_message_compression() {
        for (mime, text) in [
            ("application/grpc-web+json", false),
            ("application/grpc-web-text+json", true),
        ] {
            for encoding in ["gzip", "br", "deflate"] {
                let mut inner = envelope(1, &compress(encoding, b"{}").unwrap());
                let preserved = envelope(1, &compress(encoding, b"[1]").unwrap());
                inner.extend(&preserved);
                let raw = if text {
                    STANDARD.encode(inner).into_bytes()
                } else {
                    inner
                };
                let mut s = source(mime, compress("gzip", &raw).unwrap());
                s.req_headers
                    .push(("Content-Encoding".into(), "gzip".into()));
                s.req_headers
                    .push(("grpc-encoding".into(), encoding.into()));
                let mut messages = Messages::new(&s, None).unwrap();
                let mut draft = messages.draft(0, false).unwrap();
                assert_eq!(draft.text, "{}");
                draft.text = r#"{"test":true}"#.into();
                messages.apply(0, &mut draft).unwrap();
                s.req_body = messages.body().unwrap().unwrap();
                s.req_size = s.req_body.len() as u64;
                let decoded = Messages::new(&s, None).unwrap();
                assert_eq!(decoded.draft(0, false).unwrap().text, draft.text);
                assert_eq!(decoded.draft(1, false).unwrap().text, "[1]");
                assert!(decoded.stream.data.ends_with(&preserved));
                assert_eq!(decoded.stream.data[0], 1);
            }
        }
    }

    #[test]
    fn large_payloads_can_remain_unchanged_but_edits_are_bounded() {
        let mut blob = envelope(0, &vec![7; MESSAGE_CAP + 1]);
        blob.extend(envelope(0, &[8, 1]));
        let mut messages = Messages::new(&source("application/grpc", blob), None).unwrap();
        assert!(messages.draft(0, true).is_err());
        assert!(messages.body().unwrap().is_none());
        let mut draft = messages.draft(1, true).unwrap();
        draft.text = "00".repeat(MESSAGE_CAP + 1);
        assert!(messages.apply(1, &mut draft).is_err());
        draft.text = "00".repeat(INPUT_CAP);
        assert!(messages.apply(1, &mut draft).is_err());
        assert_eq!(messages.changed(), 0);
        draft.text = "08 ff 01".into();
        messages.apply(1, &mut draft).unwrap();
        assert!(messages
            .body()
            .unwrap()
            .unwrap()
            .ends_with(&[0, 0, 0, 0, 3, 8, 255, 1]));
    }
}
