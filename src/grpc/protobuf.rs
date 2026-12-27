//! A schema-free wire view. Length-delimited data might be a string, bytes,
//! packed scalars or another message. Never infer field names or signedness.
use std::fmt::Write;

const MAX_DEPTH: usize = 8;
const MAX_FIELDS: usize = 1024;
const MAX_TEXT: usize = 256 * 1024;

enum Error {
    Invalid,
    Limit,
}

type Result<T> = std::result::Result<T, Error>;

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (value, remaining) = bytes.split_at_checked(n).ok_or(Error::Invalid)?;
    *bytes = remaining;
    Ok(value)
}

fn varint(bytes: &mut &[u8]) -> Result<u64> {
    let mut value = 0;
    for shift in (0..=63).step_by(7) {
        let b = take(bytes, 1)?[0];
        if shift == 63 && b > 1 {
            return Err(Error::Invalid);
        }
        value |= u64::from(b & 127) << shift;
        if b < 128 {
            return Ok(value);
        }
    }
    Err(Error::Invalid)
}

#[derive(Default)]
struct Tree {
    text: String,
    fields: usize,
    depth_limited: bool,
}

impl Tree {
    fn parse(&mut self, bytes: &mut &[u8], depth: usize, group: Option<u64>) -> Result<()> {
        while !bytes.is_empty() {
            let tag = varint(bytes)?;
            let number = tag >> 3;
            let wire = tag & 7;
            if !(1..=0x1fff_ffff).contains(&number) {
                return Err(Error::Invalid);
            }
            if wire == 4 {
                return if group == Some(number) {
                    Ok(())
                } else {
                    Err(Error::Invalid)
                };
            }
            // Failed guesses at embedded messages also spend this budget.
            if self.fields >= MAX_FIELDS || self.text.len() >= MAX_TEXT {
                return Err(Error::Limit);
            }
            self.fields += 1;
            let _ = write!(self.text, "{:width$}#{number}  ", "", width = depth * 2);
            match wire {
                0 => {
                    let _ = writeln!(self.text, "varint  {}", varint(bytes)?);
                }
                1 => {
                    let value = u64::from_le_bytes(take(bytes, 8)?.try_into().unwrap());
                    let _ = writeln!(self.text, "fixed64  0x{value:016x}");
                }
                2 => {
                    let len = usize::try_from(varint(bytes)?).map_err(|_| Error::Invalid)?;
                    self.delimited(take(bytes, len)?, depth)?;
                }
                3 => {
                    self.text.push_str("group\n");
                    if depth >= MAX_DEPTH {
                        return Err(Error::Limit);
                    }
                    self.parse(bytes, depth + 1, Some(number))?;
                }
                5 => {
                    let value = u32::from_le_bytes(take(bytes, 4)?.try_into().unwrap());
                    let _ = writeln!(self.text, "fixed32  0x{value:08x}");
                }
                _ => return Err(Error::Invalid),
            }
        }
        if group.is_some() {
            Err(Error::Invalid)
        } else {
            Ok(())
        }
    }

    fn delimited(&mut self, bytes: &[u8], depth: usize) -> Result<()> {
        let _ = write!(self.text, "len  {} B  ", bytes.len());
        let utf8 = std::str::from_utf8(bytes).ok();
        let printable = utf8.filter(|s| !s.chars().any(char::is_control));
        if printable.is_none() {
            if depth < MAX_DEPTH {
                let mark = self.text.len();
                self.text.push_str("可能是子消息\n");
                match self.parse(&mut &bytes[..], depth + 1, None) {
                    Ok(()) => return Ok(()),
                    Err(Error::Limit) => return Err(Error::Limit),
                    Err(Error::Invalid) => self.text.truncate(mark),
                }
            } else {
                self.depth_limited = true;
            }
        }
        if let Some(text) = utf8.filter(|s| {
            s.chars()
                .all(|c| !c.is_control() || matches!(c, '\r' | '\n' | '\t'))
        }) {
            let end = text.floor_char_boundary(256);
            let _ = write!(self.text, "{:?}", &text[..end]);
            if end < text.len() {
                self.text.push('…');
            }
        } else {
            for b in bytes.iter().take(32) {
                let _ = write!(self.text, "{b:02x} ");
            }
            if bytes.len() > 32 {
                self.text.push('…');
            }
        }
        self.text.push('\n');
        Ok(())
    }
}

pub(super) fn describe(
    data: &[u8],
) -> std::result::Result<(String, Option<&'static str>), &'static str> {
    if data.is_empty() {
        return Ok(("空消息".into(), None));
    }
    let mut tree = Tree::default();
    let warning = match tree.parse(&mut &data[..], 0, None) {
        Err(Error::Invalid) => return Err("无法解析为 Protobuf，字段格式无效或数据不完整"),
        Err(Error::Limit) => Some("字段数量、嵌套层数或文本长度已达预览上限"),
        Ok(()) if tree.depth_limited => Some("最深显示 8 层，后续内容按字节预览"),
        Ok(()) => None,
    };
    Ok((tree.text, warning))
}
