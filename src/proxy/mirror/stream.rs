//! Never poll the network ahead or block its executor on a file or decoder.
//! Coalesce tiny frames so the bounded queue also bounds allocation count.
use std::io::{self, BufWriter, Read, Write};
use std::pin::Pin;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes};
use http::{header, HeaderMap};
use http_body::{Body, Frame, SizeHint};

use super::super::{DynErr, OutBody};
use super::LIMIT;

const CHUNK: usize = 64 * 1024;
const QUEUE: usize = 256; // at most 16 MiB per response
const TOO_LARGE: &str = "镜像响应或解压结果超过 512 MiB";

pub(super) enum Coding {
    Identity,
    Gzip,
    Deflate,
    Brotli,
}

impl Coding {
    pub(super) fn parse(headers: &HeaderMap) -> Result<Self, &'static str> {
        let mut coding = Self::Identity;
        for header in headers.get_all(header::CONTENT_ENCODING) {
            let header = header.to_str().map_err(|_| "响应编码无效")?;
            for part in header.split(',').map(str::trim) {
                if part.is_empty() || part.eq_ignore_ascii_case("identity") {
                    continue;
                }
                if !matches!(coding, Self::Identity) {
                    return Err("镜像暂不支持多层压缩");
                }
                coding = match part.to_ascii_lowercase().as_str() {
                    "gzip" | "x-gzip" => Self::Gzip,
                    "deflate" => Self::Deflate,
                    "br" => Self::Brotli,
                    _ => return Err("不支持此响应编码，已跳过镜像"),
                };
            }
        }
        Ok(coding)
    }
}

enum Packet {
    Data(Bytes),
    End(Result<Instant, &'static str>),
}

pub(super) struct Tee {
    body: OutBody,
    sender: Option<SyncSender<Packet>>,
    buffer: Vec<u8>,
    sent_at: Instant,
    expected: Option<u64>,
    received: u64,
}

impl Tee {
    pub(super) fn new(body: OutBody, expected: Option<u64>) -> (Self, Input) {
        let (sender, receiver) = sync_channel(QUEUE + 1);
        (
            Self {
                body,
                sender: Some(sender),
                buffer: Vec::new(),
                sent_at: Instant::now(),
                expected,
                received: 0,
            },
            Input {
                receiver,
                current: Bytes::new(),
                completed: None,
            },
        )
    }

    fn data(&mut self, mut data: &[u8]) {
        let Some(tx) = &self.sender else { return };
        self.received += data.len() as u64;
        if self.received > LIMIT {
            self.finish(Err(TOO_LARGE));
            return;
        }
        while !data.is_empty() {
            if self.buffer.is_empty() {
                self.buffer.reserve_exact(CHUNK);
            }
            let count = data.len().min(CHUNK - self.buffer.len());
            self.buffer.extend_from_slice(&data[..count]);
            data = &data[count..];
            // Also deliver partial blocks on slow connections, so the worker
            // can distinguish activity from a stalled transfer.
            if self.buffer.len() == CHUNK || self.sent_at.elapsed() >= Duration::from_secs(1) {
                let packet = Packet::Data(std::mem::take(&mut self.buffer).into());
                if tx.try_send(packet).is_err() {
                    self.sender = None;
                    return;
                }
                self.sent_at = Instant::now();
            }
        }
    }

    fn finish(&mut self, result: Result<(), &'static str>) {
        let Some(tx) = self.sender.take() else { return };
        let result = result.and_then(|()| {
            if self.expected.is_some_and(|n| n != self.received) {
                Err("镜像正文长度与声明不符")
            } else {
                Ok(Instant::now())
            }
        });
        if result.is_ok()
            && !self.buffer.is_empty()
            && tx
                .try_send(Packet::Data(std::mem::take(&mut self.buffer).into()))
                .is_err()
        {
            return;
        }
        let _ = tx.try_send(Packet::End(result));
    }
}

impl Body for Tee {
    type Data = Bytes;
    type Error = DynErr;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, DynErr>>> {
        let frame = std::task::ready!(Pin::new(&mut self.body).poll_frame(cx));
        match &frame {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    self.data(data);
                }
                if frame.is_trailers() || self.body.is_end_stream() {
                    self.finish(Ok(()));
                }
            }
            Some(Err(_)) => self.finish(Err("读取响应中断")),
            None => self.finish(Ok(())),
        }
        Poll::Ready(frame)
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
}

impl Drop for Tee {
    fn drop(&mut self) {
        // Hyper can stop polling immediately after sending the last known byte.
        if self.body.is_end_stream() || self.expected == Some(self.received) {
            self.finish(Ok(()));
        } else {
            self.finish(Err("响应在完成前关闭"));
        }
    }
}

pub(super) struct Input {
    receiver: Receiver<Packet>,
    current: Bytes,
    completed: Option<Instant>,
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.completed.is_some() {
            return Ok(0);
        }
        if self.current.is_empty() {
            match self.receiver.recv_timeout(Duration::from_secs(90)) {
                Ok(Packet::Data(data)) => self.current = data,
                Ok(Packet::End(result)) => {
                    self.completed = Some(result.map_err(io::Error::other)?);
                    return Ok(0);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err(io::Error::other("等待镜像数据超时"))
                }
                Err(_) => return Err(io::Error::other("镜像队列已满或传输中断")),
            }
        }
        let count = self.current.len().min(buf.len());
        self.current.copy_to_slice(&mut buf[..count]);
        Ok(count)
    }
}

impl Input {
    pub(super) fn decode(mut self, coding: Coding, file: impl Write) -> io::Result<(u64, Instant)> {
        let mut output = BufWriter::with_capacity(CHUNK, file);
        let bytes = match coding {
            Coding::Identity => io::copy(&mut self, &mut output)?,
            Coding::Gzip => {
                copy_decoded(flate2::read::MultiGzDecoder::new(&mut self), &mut output)?
            }
            Coding::Brotli => {
                // Restrict Brotli to the standard 16 MiB window. This decoder
                // also accepts the large-window extension (up to 1 GiB).
                let mut first = [0];
                self.read_exact(&mut first)?;
                if first[0] == 0x11 {
                    return Err(io::Error::other("不支持大窗口 Brotli 扩展"));
                }
                let input = Read::chain(first.as_slice(), &mut self);
                let mut reader = brotli::Decompressor::new(input, CHUNK);
                let bytes = copy_decoded(&mut reader, &mut output)?;
                // This decoder reports buffered trailing data on its next read.
                require_end(&mut reader)?;
                bytes
            }
            Coding::Deflate => deflate(&mut self, &mut output)?,
        };
        // A decoder may reach its own end marker before HTTP completes.
        require_end(&mut self)?;
        output.flush()?;
        let completed = self
            .completed
            .ok_or_else(|| io::Error::other("响应未完成"))?;
        Ok((bytes, completed))
    }
}

fn require_end(reader: &mut impl Read) -> io::Result<()> {
    if reader.read(&mut [0])? != 0 {
        return Err(io::Error::other("压缩流尾部含多余数据"));
    }
    Ok(())
}

fn copy_decoded(reader: impl Read, out: &mut impl Write) -> io::Result<u64> {
    let n = io::copy(&mut reader.take(LIMIT + 1), out)?;
    if n > LIMIT {
        return Err(io::Error::other(TOO_LARGE));
    }
    Ok(n)
}

// HTTP deflate is zlib-wrapped. Also recognize legacy raw DEFLATE streams.
// Require StreamEnd: a reader reaching EOF can mean a truncated response.
fn deflate(reader: &mut impl Read, out: &mut impl Write) -> io::Result<u64> {
    use flate2::{Decompress, FlushDecompress, Status};
    let mut input = vec![0; CHUNK];
    let mut output = vec![0; CHUNK];
    reader.read_exact(&mut input[..2])?;
    let zlib = input[0] & 0x0f == 8
        && input[0] >> 4 <= 7
        && u16::from_be_bytes([input[0], input[1]]).is_multiple_of(31);
    let mut decoder = Decompress::new(zlib);
    let mut available = &input[..2];
    loop {
        let before = (decoder.total_in(), decoder.total_out());
        let status = decoder.decompress(available, &mut output, FlushDecompress::None)?;
        let used = (decoder.total_in() - before.0) as usize;
        let written = (decoder.total_out() - before.1) as usize;
        if decoder.total_out() > LIMIT {
            return Err(io::Error::other(TOO_LARGE));
        }
        out.write_all(&output[..written])?;
        available = &available[used..];
        if status == Status::StreamEnd {
            if !available.is_empty() {
                return Err(io::Error::other("deflate 尾部含多余数据"));
            }
            return Ok(decoder.total_out());
        }
        if used == 0 && written == 0 {
            return Err(io::Error::other("deflate 响应不完整"));
        }
        if available.is_empty() {
            let count = reader.read(&mut input)?;
            available = &input[..count];
        }
    }
}
