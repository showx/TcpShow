//! Build a read-only projection of retained frame previews. These octets
//! have already been unmasked and inflated with the sender's live dictionary.
//! Re-inflating them (especially after a history eviction) would be incorrect.
use super::{WebSocketFrame, WebSocketLog};
use crate::store::WS_FRAME_CAP;
use std::borrow::Cow;
use std::fmt::Write;

pub(super) struct Message {
    pub numbers: Vec<u64>,
    pub frame: WebSocketFrame,
    pub decoded: usize,
    pub warning: Option<&'static str>,
}

impl Message {
    pub fn first(&self) -> u64 {
        self.numbers[0]
    }

    pub fn last(&self) -> u64 {
        *self.numbers.last().unwrap()
    }
}

struct Parts<'a> {
    frames: Vec<(u64, &'a WebSocketFrame)>,
}

fn payload(frame: &WebSocketFrame) -> Option<Cow<'_, [u8]>> {
    let data = if frame.hex {
        let mut bytes = Vec::new();
        for pair in frame.preview.split_ascii_whitespace() {
            if pair.len() != 2 || !pair.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            bytes.push(u8::from_str_radix(pair, 16).ok()?);
        }
        Cow::Owned(bytes)
    } else {
        Cow::Borrowed(frame.preview.as_bytes())
    };
    // Compressed lengths are wire sizes, not the decoded preview size.
    if data.len() > WS_FRAME_CAP
        || (!frame.compressed && !frame.truncated && data.len() as u64 != frame.len)
    {
        return None;
    }
    Some(data)
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 3);
    for b in bytes {
        if !text.is_empty() {
            text.push(' ');
        }
        let _ = write!(text, "{b:02x}");
    }
    text
}

impl Parts<'_> {
    fn accepts(&self, next: &WebSocketFrame) -> bool {
        let last = self.frames.last().unwrap().1;
        last.compressed == next.compressed
            && match (last.data_sequence, next.data_sequence) {
                (Some(a), Some(b)) => a.checked_add(1) == Some(b),
                (None, None) => true, // older recordings are labelled below
                _ => false,
            }
    }

    fn finish(self, interrupted: bool) -> Message {
        let mut frame = self.frames[0].1.clone();
        // Most connections are dominated by ordinary single-frame text.
        // Share its preview between both views instead of copying the log.
        if frame.fin
            && frame.opcode == 1
            && !frame.hex
            && !frame.truncated
            && payload(&frame).is_some()
        {
            return Message {
                numbers: vec![self.frames[0].0],
                decoded: frame.preview.len(),
                frame,
                warning: None,
            };
        }
        let mut bytes = Vec::new();
        let mut warning = None;
        let mut numbers = Vec::new();
        frame.len = 0;
        for (n, piece) in self.frames {
            numbers.push(n);
            frame.len = frame.len.saturating_add(piece.len);
            frame.fin = piece.fin;
            frame.modified |= piece.modified;
            frame.injected |= piece.injected;
            // Never glue an unrelated suffix onto a shortened prefix.
            if warning.is_some() {
                continue;
            }
            match payload(piece) {
                Some(data) => {
                    bytes.extend_from_slice(&data);
                    if piece.truncated {
                        warning = Some("帧预览已截断，仅显示截断位置之前的内容。");
                    }
                }
                None => warning = Some("帧预览与载荷不符，无法还原后续内容。"),
            }
        }
        frame.hex = frame.opcode != 1;
        let decoded = bytes.len();
        frame.preview = if frame.hex {
            hex(&bytes).into()
        } else if let Ok(text) = std::str::from_utf8(&bytes) {
            text.into()
        } else {
            // Fragments are permitted to end in the middle of a UTF-8 code
            // point. Do not introduce replacement characters into a draft.
            if frame.fin {
                warning.get_or_insert("文本无法完整解码为 UTF-8，显示已保留字节。");
            }
            frame.hex = true;
            hex(&bytes).into()
        };
        if frame.opcode == 0 {
            warning = Some("缺少起始帧，仅显示已保留的续帧字节。");
        } else if interrupted {
            warning = Some("分片序号或状态不连续，已停止合并。");
        } else if numbers.len() > 1 && frame.data_sequence.is_none() {
            warning.get_or_insert("旧记录未保存分片序号，合并结果无法排除中途缺帧。");
        }
        frame.truncated = warning.is_some();
        Message {
            numbers,
            frame,
            decoded,
            warning,
        }
    }
}

pub(super) fn collect(log: &WebSocketLog) -> Vec<Message> {
    let base = log.total.saturating_sub(log.frames.len() as u64);
    let mut messages = Vec::new();
    let mut active: [Option<Parts<'_>>; 2] = [None, None];
    for (i, frame) in log.frames.iter().enumerate() {
        if matches!(frame.opcode, 9 | 10) {
            continue;
        }
        let pending = &mut active[frame.outbound as usize];
        if frame.opcode != 0 || pending.as_ref().is_some_and(|p| !p.accepts(frame)) {
            if let Some(parts) = pending.take() {
                messages.push(parts.finish(true));
            }
        }
        if frame.opcode > 2 {
            continue;
        }
        let number = base + i as u64 + 1;
        pending
            .get_or_insert_with(|| Parts { frames: Vec::new() })
            .frames
            .push((number, frame));
        if frame.fin {
            messages.push(pending.take().unwrap().finish(false));
        }
    }
    for parts in active.into_iter().flatten() {
        messages.push(parts.finish(false));
    }
    // Keep the selected identifier stable as a message grows. The newest
    // updated message should still appear last when following the stream.
    messages.sort_unstable_by_key(Message::last);
    messages
}
