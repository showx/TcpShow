//! Each direction owns its reader, writer, compression history and edit queue.
//! Only messages eligible for an active breakpoint are held until FIN.
use super::{deflate, preview, Capture, WebSocketFrame, WS_FRAME_CAP};
use crate::ws_edit::{Decision, Injection, EDIT_LIMIT};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

pub(super) type Inbox = tokio::sync::mpsc::Receiver<Injection>;
const FRAGMENTS: usize = 256;
const MAX_WIRE: usize = EDIT_LIMIT * 2;

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_owned())
}

struct Header {
    raw: [u8; 14],
    used: usize,
    len: u64,
    opcode: u8,
    fin: bool,
    compressed: bool,
    mask: [u8; 4],
}

impl Header {
    async fn read(
        first: u8,
        src: &mut (impl AsyncRead + Unpin),
        outbound: bool,
    ) -> io::Result<Self> {
        let mut raw = [0; 14];
        raw[0] = first;
        raw[1] = src.read_u8().await?;
        let opcode = first & 15;
        let fin = first & 128 != 0;
        let compressed = first & 64 != 0;
        let masked = raw[1] & 128 != 0;
        let size = raw[1] & 127;
        if masked != outbound
            || first & 48 != 0
            || !matches!(opcode, 0..=2|8..=10)
            || compressed && !matches!(opcode, 1 | 2)
            || opcode >= 8 && (!fin || size > 125)
        {
            return Err(invalid("WebSocket 帧头无效"));
        }
        let prefix = match size {
            126 => 4,
            127 => 10,
            _ => 2,
        };
        let used = prefix + if masked { 4 } else { 0 };
        src.read_exact(&mut raw[2..used]).await?;
        let len = match size {
            126 => u16::from_be_bytes(raw[2..4].try_into().unwrap()) as u64,
            127 => u64::from_be_bytes(raw[2..10].try_into().unwrap()),
            _ => u64::from(size),
        };
        if len >> 63 != 0 || size == 126 && len < 126 || size == 127 && len < 65536 {
            return Err(invalid("WebSocket 帧长度无效"));
        }
        let mask = if masked {
            raw[prefix..used].try_into().unwrap()
        } else {
            [0; 4]
        };
        Ok(Self {
            raw,
            used,
            len,
            opcode,
            fin,
            compressed,
            mask,
        })
    }
}

fn encode(first: u8, payload: &[u8], outbound: bool) -> io::Result<Vec<u8>> {
    let mut wire = Vec::with_capacity(payload.len() + 14);
    wire.push(first);
    let mask_bit = if outbound { 128 } else { 0 };
    match payload.len() {
        n @ 0..=125 => wire.push(n as u8 | mask_bit),
        n @ 126..=65535 => {
            wire.push(126 | mask_bit);
            wire.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            wire.push(127 | mask_bit);
            wire.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    if outbound {
        let mut mask = [0; 4];
        getrandom::fill(&mut mask).map_err(|e| io::Error::other(e.to_string()))?;
        wire.extend_from_slice(&mask);
        wire.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    } else {
        wire.extend_from_slice(payload);
    }
    Ok(wire)
}

#[derive(Default)]
struct Draft {
    wire: Vec<u8>,
    frames: Vec<WebSocketFrame>,
    payload: Vec<u8>,
}

struct Direction<'a> {
    active: &'a Capture,
    outbound: bool,
    compression: Option<deflate::Negotiated>,
    inflater: Option<deflate::Inflater>,
    // After an edit a back-reference may point to different bytes at the
    // receiver. Decode sender history, then use independent DEFLATE blocks.
    diverged: bool,
    opcode: u8,
    compressed: bool,
    draft: Option<Draft>,
    data_sequence: u64,
}
impl Direction<'_> {
    fn recording(&self) -> bool {
        self.active.store.recording()
    }

    fn edit_enabled(&self) -> bool {
        let store = &self.active.store;
        self.recording()
            && store.ws.enabled(self.active.id, self.outbound)
            && store.inspect(self.active.id, |_| ()).is_some()
    }

    fn record(&self, frames: impl IntoIterator<Item = WebSocketFrame>) {
        self.active.store.finish(self.active.id, |s| {
            if let Some(log) = &mut s.capture.websocket {
                for frame in frames {
                    let label = if frame.modified {
                        Some("WS 修改")
                    } else if frame.injected {
                        Some("WS 新发")
                    } else {
                        None
                    };
                    if let Some(label) = label {
                        if !s.capture.tools.contains(label) {
                            if !s.capture.tools.is_empty() {
                                s.capture.tools.push_str(" · ");
                            }
                            s.capture.tools.push_str(label);
                        }
                    }
                    log.push(frame);
                }
            }
        });
    }

    fn frame(
        &self,
        opcode: u8,
        fin: bool,
        len: u64,
        plain: &[u8],
        compressed: bool,
    ) -> WebSocketFrame {
        let text = opcode == 1 || opcode == 0 && self.opcode == 1;
        let truncated = plain.len() > WS_FRAME_CAP;
        let (preview, hex) = preview(
            &plain[..plain.len().min(WS_FRAME_CAP)],
            opcode,
            text,
            truncated,
        );
        WebSocketFrame {
            elapsed_ms: self.active.started.elapsed().as_millis() as u64,
            outbound: self.outbound,
            opcode,
            fin,
            len,
            hex,
            preview,
            compressed,
            modified: false,
            injected: false,
            truncated,
            data_sequence: None,
        }
    }

    async fn send(
        &self,
        dst: &mut (impl AsyncWrite + Unpin),
        opcode: u8,
        payload: &[u8],
        injected: bool,
    ) -> io::Result<()> {
        let compressed = if !injected && self.compressed {
            self.compression
                .map(|c| c.compress(self.outbound, payload))
                .transpose()?
        } else {
            None
        };
        let bytes = compressed.as_deref().unwrap_or(payload);
        let wire = encode(
            128 | opcode | if compressed.is_some() { 64 } else { 0 },
            bytes,
            self.outbound,
        )?;
        dst.write_all(&wire).await?;
        dst.flush().await?;
        if self.recording() {
            let mut frame = self.frame(
                opcode,
                true,
                bytes.len() as u64,
                payload,
                compressed.is_some(),
            );
            frame.injected = injected;
            frame.modified = !injected;
            self.record([frame]);
        }
        Ok(())
    }

    async fn release(&mut self, dst: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        if let Some(draft) = self.draft.take() {
            if self.recording() && !draft.frames.is_empty() {
                self.record(draft.frames);
            }
            dst.write_all(&draft.wire).await?;
        }
        Ok(())
    }

    async fn finish(&mut self, dst: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        let Some(draft) = self.draft.as_mut() else {
            return Ok(());
        };
        let payload = std::mem::take(&mut draft.payload);
        let decision = if self.edit_enabled() {
            self.active
                .store
                .ws
                .pause(
                    self.active.id,
                    self.outbound,
                    self.opcode,
                    payload,
                    self.compressed,
                )
                .await
        } else {
            Decision::Pass
        };
        if decision == Decision::Pass {
            return self.release(dst).await;
        }
        self.draft = None;
        if self.compressed && self.compression.is_some_and(|c| c.takeover(self.outbound)) {
            self.diverged = true;
        }
        match decision {
            Decision::Replace(new) => self.send(dst, self.opcode, &new, false).await?,
            Decision::Drop => self.active.store.finish(self.active.id, |s| {
                if !s.capture.tools.contains("WS 丢弃") {
                    if !s.capture.tools.is_empty() {
                        s.capture.tools.push_str(" · ");
                    }
                    s.capture.tools.push_str("WS 丢弃");
                }
            }),
            Decision::Pass => unreachable!(),
        }
        Ok(())
    }

    async fn write(&mut self, dst: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
        if let Some(draft) = &mut self.draft {
            if draft.wire.len() + bytes.len() <= MAX_WIRE {
                draft.wire.extend_from_slice(bytes);
                return Ok(());
            }
            self.release(dst).await?;
        }
        dst.write_all(bytes).await
    }

    fn log_data(&mut self, record: bool, opcode: u8, fin: bool, len: u64, plain: &[u8]) {
        // Count even unrecorded fragments so a gap can never look like a
        // complete message after pause/resume. Ping and pong don't count.
        self.data_sequence = self.data_sequence.saturating_add(1);
        if !record {
            return;
        }
        let mut frame = self.frame(opcode, fin, len, plain, self.compressed);
        if opcode == 0 || !fin {
            frame.data_sequence = Some(self.data_sequence);
        }
        if let Some(draft) = &mut self.draft {
            draft.frames.push(frame);
        } else {
            self.record([frame]);
        }
    }

    async fn control(
        &mut self,
        h: &Header,
        src: &mut (impl AsyncRead + Unpin),
        dst: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        let mut bytes = vec![0; h.len as usize]; // At most 125 bytes.
        src.read_exact(&mut bytes).await?;
        if h.opcode == 8 {
            self.release(dst).await?;
        }
        dst.write_all(&h.raw[..h.used]).await?;
        dst.write_all(&bytes).await?;
        if self.recording() {
            for (i, b) in bytes.iter_mut().enumerate() {
                *b ^= h.mask[i % 4];
            }
            self.record([self.frame(h.opcode, true, h.len, &bytes, false)]);
        }
        Ok(())
    }

    async fn data(
        &mut self,
        h: Header,
        src: &mut (impl AsyncRead + Unpin),
        dst: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        if (h.opcode == 0) != (self.opcode != 0) {
            return Err(invalid("WebSocket 消息分片顺序无效"));
        }
        if h.opcode != 0 {
            self.opcode = h.opcode;
            self.compressed = h.compressed;
            self.draft = self.edit_enabled().then(Draft::default);
        }
        let mut record = self.recording();
        if self.draft.as_ref().is_some_and(|d| {
            !record
                || d.frames.len() >= FRAGMENTS
                || h.len > MAX_WIRE as u64
                || (!self.compressed && h.len > EDIT_LIMIT as u64)
        }) {
            self.release(dst).await?;
        }
        let translate = self.compressed && self.diverged;
        if !translate {
            self.write(dst, &h.raw[..h.used]).await?;
        }
        let mut opcode = h.opcode;
        let mut sample = Vec::new();
        let mut expanded = Vec::new();
        let mut offset = 0u64;
        let mut chunk = [0; 8192];
        loop {
            // Bound expanded data per iteration, even for highly compressible messages.
            let limit = if self.compressed { 512 } else { chunk.len() };
            let take = (h.len - offset).min(limit as u64) as usize;
            let n = if take == 0 {
                0
            } else {
                let n = src.read(&mut chunk[..take]).await?;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                n
            };
            record &= self.recording();
            let bytes = &mut chunk[..n];
            if !translate {
                self.write(dst, bytes).await?;
            }
            for (i, b) in bytes.iter_mut().enumerate() {
                *b ^= h.mask[(offset as usize + i) % 4];
            }
            offset += n as u64;
            let fin = h.fin && offset == h.len;
            let plain = if self.compressed {
                expanded.clear();
                self.inflater
                    .as_mut()
                    .ok_or_else(|| invalid("WebSocket 未协商压缩"))?
                    .feed(bytes, fin, |part| {
                        expanded.extend_from_slice(part);
                        Ok(())
                    })?;
                expanded.as_slice()
            } else {
                &*bytes
            };
            if let Some(draft) = &mut self.draft {
                if !record
                    || draft.frames.len() >= FRAGMENTS
                    || draft.payload.len() + plain.len() > EDIT_LIMIT
                {
                    self.release(dst).await?;
                } else {
                    draft.payload.extend_from_slice(plain);
                }
            }
            if translate {
                // Reframe a chunk at a time. No data message can be injected
                // between these fragments or interleave with a pending draft.
                if !plain.is_empty() || offset == h.len {
                    let settings = self
                        .compression
                        .ok_or_else(|| invalid("WebSocket 未协商压缩"))?;
                    let mut encoded = settings.compress(self.outbound, plain)?;
                    // An independent sync-flushed block needs no old history.
                    // Only strip its last four bytes at the end of the message.
                    if !fin {
                        encoded.extend_from_slice(&[0, 0, 255, 255]);
                    }
                    let flags = if fin { 128 } else { 0 } | if opcode == 0 { 0 } else { 64 };
                    let bytes = encode(opcode | flags, &encoded, self.outbound)?;
                    self.write(dst, &bytes).await?;
                    self.log_data(record, opcode, fin, encoded.len() as u64, plain);
                    opcode = 0;
                }
            } else if record {
                let keep = plain.len().min(WS_FRAME_CAP + 1 - sample.len());
                sample.extend_from_slice(&plain[..keep]);
            }
            if offset == h.len {
                break;
            }
        }
        if !translate {
            self.log_data(record, h.opcode, h.fin, h.len, &sample);
        }
        if h.fin {
            self.finish(dst).await?;
            self.opcode = 0;
        }
        Ok(())
    }
}

pub(super) async fn relay(
    source: impl AsyncRead + Unpin,
    mut dst: impl AsyncWrite + Unpin,
    active: &Capture,
    outbound: bool,
    compression: Option<deflate::Negotiated>,
    mut inbox: Inbox,
    closing: &AtomicBool,
) -> io::Result<bool> {
    let mut src = BufReader::new(source);
    let mut dir = Direction {
        active,
        outbound,
        compression,
        inflater: compression.map(|c| c.inflater(outbound)),
        diverged: false,
        opcode: 0,
        compressed: false,
        draft: None,
        data_sequence: 0,
    };
    let mut one = [0];
    loop {
        // Only this single-byte read can race a manual send. Reading the rest
        // of a frame is never cancelled by another message.
        tokio::select! {
            n = src.read(&mut one) => if n? == 0 {
                closing.store(true, Ordering::Release);
                dst.shutdown().await?;
                return Ok(dir.opcode != 0);
            },
            Some(job) = inbox.recv(), if dir.opcode == 0 => {
                if closing.load(Ordering::Acquire) || active.store.ws.controls(active.id).is_none() || active.store.inspect(active.id, |_| ()).is_none() {
                    let _ = job.reply.send(Err("连接正在关闭或会话已移除".into()));
                    continue;
                }
                let result = dir.send(&mut dst,job.opcode,&job.payload,true).await;
                let _ = job.reply.send(result.as_ref().map(|_|()).map_err(|e|e.to_string()));
                result?;
                continue;
            }
        }
        let header = Header::read(one[0], &mut src, outbound).await?;
        if header.opcode >= 8 {
            if header.opcode == 8 {
                closing.store(true, Ordering::Release);
            }
            dir.control(&header, &mut src, &mut dst).await?;
        } else {
            dir.data(header, &mut src, &mut dst).await?;
        }
        dst.flush().await?;
    }
}

#[cfg(test)]
mod tests;
