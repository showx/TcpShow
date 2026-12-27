//! One lazy transformer per matched direction. No body task or read-ahead:
//! hyper can poll the other direction even while a message waits.
use super::*;
use crate::grpc::pause::Lane;
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine,
};
use bytes::Buf;
use std::future::Future;

const FRAME_CAP: usize = 128 * 1024;
const WIRE_CAP: usize = 256 * 1024;
const ASSEMBLY_IDLE: Duration = Duration::from_secs(5);

fn affected(name: &str) -> bool {
    matches!(
        name,
        "content-length" | "content-md5" | "digest" | "content-digest" | "repr-digest" | "etag"
    )
}

pub(super) fn wrap(
    body: OutBody,
    headers: &mut HeaderMap,
    store: &Arc<Store>,
    lane: Lane,
) -> OutBody {
    if body.is_end_stream() {
        return body;
    }
    // Replacements can change the content length. HTTP/1.1 can use chunked
    // transfer. HTTP/2 must not carry stale length or validators.
    let stale: Vec<_> = headers
        .keys()
        .filter(|k| affected(k.as_str()))
        .cloned()
        .collect();
    for name in stale {
        headers.remove(name);
    }
    if !lane.response {
        store.finish(lane.session, |s| {
            s.req_headers
                .retain(|(k, _)| !affected(&k.to_ascii_lowercase()))
        });
    }
    let wire = Wire {
        text: lane.text(),
        ..Default::default()
    };
    Paused {
        flow: Some(Flow {
            body,
            lane,
            store: store.clone(),
            wire,
            chunk: Bytes::new(),
            end: None,
            finished: false,
            bypass: false,
            sequence: 0,
        }),
        polling: None,
    }
    .boxed()
}

type Packet = Result<Frame<Bytes>, DynErr>;
type Next = Pin<Box<dyn Future<Output = (Flow, Option<Packet>)> + Send + Sync>>;
struct Paused {
    flow: Option<Flow>,
    polling: Option<Next>,
}
impl HttpBody for Paused {
    type Data = Bytes;
    type Error = DynErr;
    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Packet>> {
        if let Some(mut flow) = self.flow.take() {
            self.polling = Some(Box::pin(async move {
                let out = flow.next().await;
                (flow, out)
            }));
        }
        let (flow, out) = std::task::ready!(self.polling.as_mut().unwrap().as_mut().poll(cx));
        self.flow = Some(flow);
        self.polling = None;
        Poll::Ready(out)
    }
    fn is_end_stream(&self) -> bool {
        self.flow.as_ref().is_some_and(|f| {
            f.chunk.is_empty()
                && f.wire.raw.is_empty()
                && f.end.is_none()
                && (f.finished || f.body.is_end_stream())
        })
    }
}

struct Flow {
    body: OutBody,
    lane: Lane,
    store: Arc<Store>,
    wire: Wire,
    chunk: Bytes,
    end: Option<Packet>,
    finished: bool,
    bypass: bool,
    sequence: usize,
}

impl Flow {
    async fn next(&mut self) -> Option<Packet> {
        loop {
            if self.bypass || !self.lane.active() {
                self.bypass = true;
                if !self.wire.raw.is_empty() {
                    return Some(Ok(Frame::data(std::mem::take(&mut self.wire.raw).into())));
                }
                if !self.chunk.is_empty() {
                    return Some(Ok(Frame::data(std::mem::take(&mut self.chunk))));
                }
                return if self.finished {
                    self.end.take()
                } else {
                    self.body.frame().await
                };
            }
            match self.wire.feed(&mut self.chunk, self.finished) {
                Step::Complete(len) => {
                    self.sequence += 1;
                    if self.store.inspect(self.lane.session, |_| ()).is_none() {
                        self.bypass = true;
                        continue;
                    }
                    let edited = self.lane.edit(self.sequence, &self.wire.plain[..len]).await;
                    if edited.is_some() {
                        self.store.finish(self.lane.session, |s| {
                            if let Some(g) = &mut s.capture.grpc {
                                let count = &mut g.edited[self.lane.response as usize];
                                *count = count.saturating_add(1);
                            }
                        });
                    }
                    let data = self.wire.finish(len, edited);
                    return Some(Ok(Frame::data(data)));
                }
                Step::Bypass => {
                    self.bypass = true;
                    continue;
                }
                Step::More => {}
            }
            if self.finished {
                self.bypass = true;
                continue;
            }
            let input = if self.wire.raw.is_empty() {
                self.body.frame().await
            } else {
                match tokio::time::timeout(ASSEMBLY_IDLE, self.body.frame()).await {
                    Ok(next) => next,
                    Err(_) => {
                        self.bypass = true;
                        continue;
                    }
                }
            };
            match input {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => self.chunk = data,
                    Err(t) => {
                        self.finished = true;
                        self.end = Some(Ok(t));
                    }
                },
                other => {
                    self.finished = true;
                    self.end = other;
                }
            }
        }
    }
}

enum Step {
    More,
    Complete(usize),
    Bypass,
}

#[derive(Default)]
struct Wire {
    text: bool,
    raw: Vec<u8>,
    plain: Vec<u8>,
    quartet: [u8; 4],
    used: usize,
    prefix: usize,
}
impl Wire {
    fn feed(&mut self, input: &mut Bytes, finished: bool) -> Step {
        loop {
            if self.plain.first().is_some_and(|flag| *flag > 1) {
                // The Web trailer and subsequent bytes remain untouched.
                return Step::Bypass;
            }
            let target = if self.plain.len() >= 5 {
                let len = u32::from_be_bytes(self.plain[1..5].try_into().unwrap()) as usize;
                if len > FRAME_CAP {
                    return Step::Bypass;
                }
                if self.plain.len() >= 5 + len {
                    return Step::Complete(5 + len);
                }
                5 + len
            } else {
                5
            };
            if self.raw.len() >= WIRE_CAP {
                return Step::Bypass;
            }
            if self.text {
                while self.used < 4 && !input.is_empty() && self.raw.len() < WIRE_CAP {
                    let byte = input.get_u8();
                    self.raw.push(byte);
                    if !byte.is_ascii_whitespace() {
                        self.quartet[self.used] = byte;
                        self.used += 1;
                    }
                }
                if self.used < 4 && (!finished || self.used == 0) {
                    return Step::More;
                }
                let engine = if self.used == 4 {
                    STANDARD
                } else {
                    STANDARD_NO_PAD
                };
                let mut bytes = [0u8; 3];
                let Ok(n) = engine.decode_slice(&self.quartet[..self.used], &mut bytes) else {
                    return Step::Bypass;
                };
                self.used = 0;
                self.plain.extend_from_slice(&bytes[..n]);
            } else {
                if input.is_empty() {
                    return Step::More;
                }
                let n = (target - self.plain.len()).min(input.len());
                self.raw.extend_from_slice(&input[..n]);
                self.plain.extend_from_slice(&input[..n]);
                input.advance(n);
            }
        }
    }

    fn finish(&mut self, len: usize, edit: Option<Vec<u8>>) -> Bytes {
        // A Base64 quartet can straddle two messages. Its at most two
        // look-ahead bytes are the next flag and the high length byte.
        // Edits retain the flag and bounded sizes keep this high byte zero.
        let tail = self.plain.split_off(len);
        let out = match edit {
            None => std::mem::take(&mut self.raw),
            Some(mut edited) if self.text => {
                debug_assert_eq!(&self.plain[..self.prefix], &edited[..self.prefix]);
                edited.extend_from_slice(&tail);
                STANDARD.encode(&edited[self.prefix..]).into_bytes()
            }
            Some(edited) => edited,
        };
        self.raw.clear();
        self.prefix = tail.len();
        self.plain = tail;
        out.into()
    }
}

#[cfg(test)]
mod tests;
