//! Bounded AMF reader. Captured values are data only. Reference markers
//! remain links by index so cyclic graphs cannot expand recursively.
use super::Mode;
use anyhow::{bail, ensure, Context, Result};
use std::rc::Rc;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const MAX_ROWS: usize = 8192;
const MAX_DEPTH: usize = 48;
const MAX_TEXT: usize = 1024 * 1024;
const MAX_STRING: usize = 2048;

pub(super) struct Row {
    pub depth: usize,
    pub text: String,
}

#[derive(Default)]
pub(super) struct Tree {
    pub title: String,
    pub rows: Vec<Row>,
    pub shortened: bool,
}

impl Tree {
    pub fn text(&self) -> String {
        let mut s = String::new();
        for row in &self.rows {
            s.push_str(&"  ".repeat(row.depth));
            s.push_str(&row.text);
            s.push('\n');
        }
        s
    }
}

pub(super) fn parse(data: &[u8], mode: Mode, hint: Option<Mode>) -> Result<Tree, String> {
    if data.is_empty() {
        return Err("AMF 正文为空".into());
    }
    let modes: &[Mode] = match mode {
        Mode::Auto if data.len() >= 6 && matches!(data[..2], [0, 0 | 3]) => {
            &[Mode::Packet, Mode::Amf0]
        }
        Mode::Auto if hint == Some(Mode::Amf3) => &[Mode::Amf3, Mode::Amf0],
        Mode::Auto => &[Mode::Amf0, Mode::Amf3],
        _ => std::slice::from_ref(&mode),
    };
    let mut failure = String::new();
    for &kind in modes {
        let mut reader = Reader {
            bytes: data,
            ..Default::default()
        };
        match reader.read(kind, mode != Mode::Auto) {
            Ok(()) => return Ok(reader.tree),
            Err(e) if failure.is_empty() => {
                failure = format!("AMF 解析失败 · 偏移 0x{:X} · {e}", reader.pos);
            }
            _ => {}
        }
    }
    Err(failure)
}

#[derive(Default)]
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    refs: References<'a>,
    tree: Tree,
    text_size: usize,
}

#[derive(Default)]
struct References<'a> {
    objects0: usize,
    strings: Vec<&'a str>,
    objects: Vec<u8>,
    traits: Vec<Rc<Traits<'a>>>,
}

struct Traits<'a> {
    class: &'a str,
    sealed: Vec<&'a str>,
    dynamic: bool,
    external: bool,
}

fn date(ms: f64) -> String {
    if ms.is_finite() {
        if let Ok(dt) = OffsetDateTime::from_unix_timestamp_nanos((ms * 1e6) as i128) {
            if let Ok(s) = dt.format(&Rfc3339) {
                return format!("{s} ({ms} ms)");
            }
        }
    }
    format!("{ms} ms")
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (data, rest) = self
            .bytes
            .split_at_checked(n)
            .context("数据不完整或长度无效")?;
        self.pos += n;
        self.bytes = rest;
        Ok(data)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<usize> {
        Ok(u16::from_be_bytes(self.fixed()?) as usize)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.fixed()?))
    }

    fn double(&mut self) -> Result<f64> {
        Ok(f64::from_be_bytes(self.fixed()?))
    }

    fn utf8(&mut self, n: usize) -> Result<&'a str> {
        std::str::from_utf8(self.take(n)?).context("无效的 UTF-8 文本")
    }

    fn short_utf8(&mut self) -> Result<&'a str> {
        let n = self.u16()?;
        self.utf8(n)
    }

    fn quoted(&mut self, text: &str) -> String {
        if text.len() > MAX_STRING {
            self.tree.shortened = true;
            format!(
                "{:?}… ({} B)",
                &text[..text.floor_char_boundary(MAX_STRING)],
                text.len()
            )
        } else {
            format!("{text:?}")
        }
    }

    fn row(&mut self, depth: usize, key: &str, value: impl std::fmt::Display) -> Result<()> {
        ensure!(depth <= MAX_DEPTH, "嵌套超过 {MAX_DEPTH} 层");
        ensure!(self.tree.rows.len() < MAX_ROWS, "字段数超过 {MAX_ROWS}");
        let text = format!("{key}: {value}");
        self.text_size += text.len();
        ensure!(self.text_size <= MAX_TEXT, "解析预览超过 1 MiB");
        self.tree.rows.push(Row { depth, text });
        Ok(())
    }

    fn read(&mut self, mode: Mode, sequence: bool) -> Result<()> {
        if mode == Mode::Packet {
            self.packet()?;
        } else {
            let mut i = 0;
            self.tree.title = if mode == Mode::Amf0 { "AMF0" } else { "AMF3" }.into();
            loop {
                let key = format!("[{i}]");
                if mode == Mode::Amf0 {
                    self.amf0(0, &key)?;
                } else {
                    self.amf3(0, &key)?;
                }
                i += 1;
                if self.bytes.is_empty() || !sequence {
                    break;
                }
            }
        }
        ensure!(
            self.bytes.is_empty(),
            "结尾仍有 {} 字节未解析",
            self.bytes.len()
        );
        Ok(())
    }

    fn packet(&mut self) -> Result<()> {
        let version = self.u16()?;
        ensure!(matches!(version, 0 | 3), "封包版本应为 0 或 3");
        let headers = self.u16()?;
        for i in 0..headers {
            let name = self.short_utf8()?;
            let required = self.byte()? != 0;
            let name = self.quoted(name);
            self.row(
                0,
                &format!("消息头 #{}", i + 1),
                format_args!("{name} · mustUnderstand={required}"),
            )?;
            self.segment()?;
        }
        let count = self.u16()?;
        self.tree.title = format!("AMF{version} 封包 · {headers} 个消息头 · {count} 条消息");
        for i in 0..count {
            let target = self.short_utf8()?;
            let reply = self.short_utf8()?;
            let target = self.quoted(target);
            let reply = self.quoted(reply);
            self.row(
                0,
                &format!("消息 #{}", i + 1),
                format_args!("目标 {target} · 响应 {reply}"),
            )?;
            self.segment()?;
        }
        Ok(())
    }

    // AMF packet framing always uses AMF0, with marker 0x11 to switch the
    // current value to AMF3. Reference tables start afresh for each segment.
    fn segment(&mut self) -> Result<()> {
        let n = self.u32()?;
        self.refs = References::default();
        if n == u32::MAX {
            return self.amf0(1, "数据");
        }
        let (data, rest) = self
            .bytes
            .split_at_checked(n as usize)
            .context("封包消息长度超过剩余字节")?;
        self.bytes = data;
        self.amf0(1, "数据")?;
        ensure!(self.bytes.is_empty(), "封包声明的消息长度与实际内容不符");
        self.bytes = rest;
        Ok(())
    }

    fn amf0(&mut self, depth: usize, key: &str) -> Result<()> {
        let marker = self.byte()?;
        let value = match marker {
            0 => format!("Number {}", self.double()?),
            1 => format!("Boolean {}", self.byte()? != 0),
            2 => {
                let text = self.short_utf8()?;
                format!("String {}", self.quoted(text))
            }
            3 | 8 | 10 | 16 => return self.object0(depth, key, marker),
            5 => "null".into(),
            6 => "undefined".into(),
            7 => {
                let index = self.u16()?;
                ensure!(index < self.refs.objects0, "无效的 AMF0 对象引用 #{index}");
                format!("引用 AMF0 #{index}")
            }
            11 => {
                let ms = self.double()?;
                self.take(2)?; // Reserved time zone, dates are UTC.
                format!("Date {}", date(ms))
            }
            12 | 15 => {
                let size = self.u32()? as usize;
                let text = self.utf8(size)?;
                let name = if marker == 12 {
                    "LongString"
                } else {
                    "XMLDocument"
                };
                format!("{name} {}", self.quoted(text))
            }
            13 => "Unsupported".into(),
            17 => return self.amf3(depth, &format!("{key} · AMF3")),
            _ => bail!("不支持的 AMF0 标记 0x{marker:02X}"),
        };
        self.row(depth, key, value)
    }

    fn object0(&mut self, depth: usize, key: &str, marker: u8) -> Result<()> {
        let index = self.refs.objects0;
        self.refs.objects0 += 1;
        if marker == 10 {
            let n = self.u32()?;
            self.row(depth, key, format_args!("Array[{n}] #{index}"))?;
            for i in 0..n {
                self.amf0(depth + 1, &format!("[{i}]"))?;
            }
            return Ok(());
        }
        let name = match marker {
            8 => format!("ECMA Array[{}]", self.u32()?),
            16 => {
                let class = self.short_utf8()?;
                format!("Object {}", self.quoted(class))
            }
            _ => "Object".into(),
        };
        self.row(depth, key, format_args!("{name} #{index}"))?;
        loop {
            let field = self.short_utf8()?;
            if field.is_empty() && self.bytes.first() == Some(&9) {
                self.byte()?;
                return Ok(());
            }
            let field = self.quoted(field);
            self.amf0(depth + 1, &field)?;
        }
    }

    // U29 carries seven payload bits in each of the first three octets,
    // then all eight bits of the final octet if present.
    fn u29(&mut self) -> Result<usize> {
        let mut n = 0;
        for _ in 0..3 {
            let b = self.byte()? as usize;
            n = (n << 7) | (b & 127);
            if b < 128 {
                return Ok(n);
            }
        }
        Ok((n << 8) | self.byte()? as usize)
    }

    fn string3(&mut self) -> Result<&'a str> {
        let tag = self.u29()?;
        let index = tag >> 1;
        if tag & 1 == 0 {
            return self
                .refs
                .strings
                .get(index)
                .copied()
                .context("AMF3 字符串引用越界");
        }
        let s = self.utf8(index)?;
        if !s.is_empty() {
            ensure!(self.refs.strings.len() < MAX_ROWS * 2, "AMF3 字符串表过大");
            self.refs.strings.push(s);
        }
        Ok(s)
    }

    fn amf3(&mut self, depth: usize, key: &str) -> Result<()> {
        let marker = self.byte()?;
        let value = match marker {
            0 => "undefined".into(),
            1 => "null".into(),
            2 | 3 => format!("Boolean {}", marker == 3),
            4 => {
                let signed = ((self.u29()? as i32) << 3) >> 3;
                format!("Integer {signed}")
            }
            5 => format!("Double {}", self.double()?),
            6 => {
                let s = self.string3()?;
                format!("String {}", self.quoted(s))
            }
            7..=17 => return self.complex3(depth, key, marker),
            _ => bail!("不支持的 AMF3 标记 0x{marker:02X}"),
        };
        self.row(depth, key, value)
    }

    fn complex3(&mut self, depth: usize, key: &str, marker: u8) -> Result<()> {
        let tag = self.u29()?;
        let n = tag >> 1;
        if tag & 1 == 0 {
            ensure!(
                self.refs.objects.get(n) == Some(&marker),
                "无效的 AMF3 对象引用 #{n}"
            );
            return self.row(depth, key, format_args!("引用 AMF3 #{n}"));
        }
        let id = self.refs.objects.len();
        self.refs.objects.push(marker);
        match marker {
            7 | 11 => {
                let text = self.utf8(n)?;
                let name = if marker == 7 { "XMLDocument" } else { "XML" };
                let value = self.quoted(text);
                self.row(depth, key, format_args!("{name} #{id} {value}"))
            }
            8 => {
                let ms = self.double()?;
                self.row(depth, key, format_args!("Date #{id} {}", date(ms)))
            }
            9 => {
                self.row(depth, key, format_args!("Array[{n}] #{id}"))?;
                self.dynamic(depth + 1)?;
                for i in 0..n {
                    self.amf3(depth + 1, &format!("[{i}]"))?;
                }
                Ok(())
            }
            10 => {
                let traits = self.traits(tag)?;
                let class = if traits.class.is_empty() {
                    String::new()
                } else {
                    format!(" {}", self.quoted(traits.class))
                };
                self.row(depth, key, format_args!("Object{class} #{id}"))?;
                if traits.external {
                    return match traits.class {
                        "flex.messaging.io.ArrayCollection" => self.amf3(depth + 1, "source"),
                        "flex.messaging.io.ObjectProxy"
                        | "flex.messaging.io.ManagedObjectProxy" => self.amf3(depth + 1, "object"),
                        "DSA" | "flex.messaging.messages.AsyncMessageExt" => {
                            self.flex_message(depth + 1, None)
                        }
                        "DSC" | "flex.messaging.messages.CommandMessageExt" => {
                            self.flex_message(depth + 1, Some(&["operation"]))
                        }
                        "DSK" | "flex.messaging.messages.AcknowledgeMessageExt" => {
                            self.flex_message(depth + 1, Some(&[]))
                        }
                        _ => bail!("不支持自定义 Externalizable 类{class}"),
                    };
                }
                for name in &traits.sealed {
                    let label = self.quoted(name);
                    self.amf3(depth + 1, &label)?;
                }
                if traits.dynamic {
                    self.dynamic(depth + 1)?;
                }
                Ok(())
            }
            12 => {
                let data = self.take(n)?;
                self.tree.shortened |= n > 64;
                let hex = &data[..n.min(64)];
                let more = if n > 64 { "…" } else { "" };
                self.row(
                    depth,
                    key,
                    format_args!("ByteArray[{n}] #{id} {hex:02X?}{more}"),
                )
            }
            13..=16 => {
                let fixed = self.byte()? != 0;
                let name = match marker {
                    13 => "int".into(),
                    14 => "uint".into(),
                    15 => "Number".into(),
                    _ => {
                        let class = self.string3()?;
                        self.quoted(class)
                    }
                };
                self.row(
                    depth,
                    key,
                    format_args!("Vector<{name}>[{n}] #{id} · fixed={fixed}"),
                )?;
                for i in 0..n {
                    let label = format!("[{i}]");
                    match marker {
                        13 => {
                            let v = self.u32()? as i32;
                            self.row(depth + 1, &label, v)?;
                        }
                        14 => {
                            let v = self.u32()?;
                            self.row(depth + 1, &label, v)?;
                        }
                        15 => {
                            let v = self.double()?;
                            self.row(depth + 1, &label, v)?;
                        }
                        _ => self.amf3(depth + 1, &label)?,
                    }
                }
                Ok(())
            }
            17 => {
                let weak = self.byte()? != 0;
                self.row(
                    depth,
                    key,
                    format_args!("Dictionary[{n}] #{id} · weakKeys={weak}"),
                )?;
                for i in 0..n {
                    self.amf3(depth + 1, &format!("[{i}] 键"))?;
                    self.amf3(depth + 1, &format!("[{i}] 值"))?;
                }
                Ok(())
            }
            _ => unreachable!(),
        }
    }

    fn dynamic(&mut self, depth: usize) -> Result<()> {
        loop {
            let field = self.string3()?;
            if field.is_empty() {
                return Ok(());
            }
            let label = self.quoted(field);
            self.amf3(depth, &label)?;
        }
    }

    // Apache Flex AbstractMessage and AsyncMessage serialize a separate set
    // of flags for each class in the chain. Each flag octet covers seven
    // fields; the high bit indicates another octet before the field values.
    fn flex_message(&mut self, depth: usize, extra: Option<&[&str]>) -> Result<()> {
        self.flex_fields(
            depth,
            &[
                "body",
                "clientId",
                "destination",
                "headers",
                "messageId",
                "timestamp",
                "timeToLive",
                "clientIdBytes",
                "messageIdBytes",
            ],
        )?;
        self.flex_fields(depth, &["correlationId", "correlationIdBytes"])?;
        if let Some(names) = extra {
            self.flex_fields(depth, names)?;
        }
        Ok(())
    }

    fn flex_fields(&mut self, depth: usize, names: &[&str]) -> Result<()> {
        let mut flags = Vec::new();
        loop {
            ensure!(flags.len() < 16, "Flex 消息标记过长");
            let b = self.byte()?;
            flags.push(b);
            if b & 128 == 0 {
                break;
            }
        }
        for (i, byte) in flags.into_iter().enumerate() {
            for bit in 0..7 {
                if byte & (1 << bit) != 0 {
                    let index = i * 7 + bit;
                    if let Some(field) = names.get(index) {
                        self.amf3(depth, field)?;
                    } else {
                        self.amf3(depth, &format!("扩展字段[{index}]"))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn traits(&mut self, tag: usize) -> Result<Rc<Traits<'a>>> {
        if tag & 2 == 0 {
            return self
                .refs
                .traits
                .get(tag >> 2)
                .cloned()
                .context("AMF3 类定义引用越界");
        }
        let n = tag >> 4;
        ensure!(n <= MAX_ROWS, "AMF3 属性过多");
        let class = self.string3()?;
        let mut sealed = Vec::new();
        for _ in 0..n {
            sealed.push(self.string3()?);
        }
        let traits = Rc::new(Traits {
            class,
            sealed,
            dynamic: tag & 8 != 0,
            external: tag & 4 != 0,
        });
        self.refs.traits.push(traits.clone());
        Ok(traits)
    }
}
