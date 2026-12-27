//! Interactive editing belongs to a live tunnel, never to a saved capture.
//! A relay waits for its own decision only. The editor never holds a lock
//! across rendering, socket I/O or a wait for another direction.
mod editor;

use std::{collections::HashMap, sync::Arc, time::Duration};

use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

pub use editor::Editor;
pub const EDIT_LIMIT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(120);
const MAX_WAITING: usize = 32;
const SEND_QUEUE: usize = 4;

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Pass,
    Replace(Vec<u8>),
    Drop,
}

pub struct Injection {
    pub opcode: u8,
    pub payload: Vec<u8>,
    /// Acknowledgement follows a successful socket write, not enqueue.
    pub reply: oneshot::Sender<Result<(), String>>,
}

type Receipt = oneshot::Receiver<Result<(), String>>;

struct Connection {
    generation: u64,
    url: Arc<str>,
    cleared: bool,
    enabled: [bool; 2],
    send: [mpsc::Sender<Injection>; 2],
}

struct Message {
    id: u64,
    session: u64,
    url: Arc<str>,
    outbound: bool,
    opcode: u8,
    compressed: bool,
    payload: Vec<u8>,
    deadline: Instant,
}

struct Waiting {
    msg: Arc<Message>,
    answer: oneshot::Sender<Decision>,
}

struct Compose {
    session: u64,
    url: Arc<str>,
    outbound: bool,
    opcode: u8,
    contents: String,
}

#[derive(Default)]
struct State {
    sequence: u64,
    live: HashMap<u64, Connection>,
    waiting: Vec<Waiting>,
    compose: Option<Compose>,
}

impl State {
    fn remove(&mut self, session: u64) {
        self.live.remove(&session);
        self.waiting.retain(|w| w.msg.session != session);
        if self.compose.as_ref().is_some_and(|c| c.session == session) {
            self.compose = None;
        }
    }
}

#[derive(Clone, Default)]
pub struct Broker(Arc<Mutex<State>>);

pub struct Registration {
    broker: Broker,
    session: u64,
    generation: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut state = self.broker.0.lock();
        if state
            .live
            .get(&self.session)
            .is_some_and(|c| c.generation == self.generation)
        {
            state.remove(self.session);
        }
    }
}

struct Pending<'a> {
    broker: &'a Broker,
    id: u64,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.broker.0.lock().waiting.retain(|w| w.msg.id != self.id);
    }
}

fn editable(opcode: u8, payload: &[u8]) -> bool {
    payload.len() <= EDIT_LIMIT
        && (opcode == 2 || opcode == 1 && std::str::from_utf8(payload).is_ok())
}

impl Broker {
    pub fn register(
        &self,
        session: u64,
        url: String,
    ) -> (
        Registration,
        mpsc::Receiver<Injection>,
        mpsc::Receiver<Injection>,
    ) {
        let (server, to_server) = mpsc::channel(SEND_QUEUE);
        let (client, to_client) = mpsc::channel(SEND_QUEUE);
        let mut state = self.0.lock();
        state.remove(session);
        state.sequence += 1;
        let generation = state.sequence;
        state.live.insert(
            session,
            Connection {
                generation,
                url: url.into(),
                cleared: false,
                enabled: [false; 2],
                send: [client, server],
            },
        );
        (
            Registration {
                broker: self.clone(),
                session,
                generation,
            },
            to_server,
            to_client,
        )
    }

    pub fn clear(&self) {
        self.clear_matching(|_| true);
    }

    pub(crate) fn clear_matching(&self, matches: impl Fn(u64) -> bool) {
        let mut state = self.0.lock();
        // Keep the senders alive. Closing them would wake idle relays even
        // though clearing the log should not interrupt existing connections.
        for (&id, c) in &mut state.live {
            if !matches(id) {
                continue;
            }
            c.cleared = true;
            c.url = Arc::default();
            c.enabled = [false; 2];
        }
        state.waiting.retain(|w| !matches(w.msg.session));
        if state.compose.as_ref().is_some_and(|c| matches(c.session)) {
            state.compose = None;
        }
    }

    pub(crate) fn controls(&self, session: u64) -> Option<[bool; 2]> {
        self.0
            .lock()
            .live
            .get(&session)
            .filter(|c| !c.cleared)
            .map(|c| c.enabled)
    }

    pub fn enabled(&self, session: u64, outbound: bool) -> bool {
        self.controls(session)
            .is_some_and(|flags| flags[outbound as usize])
    }

    pub(crate) fn set_enabled(&self, session: u64, outbound: bool, enabled: bool) {
        let mut state = self.0.lock();
        if let Some(c) = state.live.get_mut(&session).filter(|c| !c.cleared) {
            c.enabled[outbound as usize] = enabled;
            if !enabled {
                state
                    .waiting
                    .retain(|w| w.msg.session != session || w.msg.outbound != outbound);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.0.lock().waiting.len()
    }

    pub async fn pause(
        &self,
        session: u64,
        outbound: bool,
        opcode: u8,
        payload: Vec<u8>,
        compressed: bool,
    ) -> Decision {
        self.pause_for(session, outbound, opcode, payload, compressed, TIMEOUT)
            .await
    }

    async fn pause_for(
        &self,
        session: u64,
        outbound: bool,
        opcode: u8,
        payload: Vec<u8>,
        compressed: bool,
        timeout: Duration,
    ) -> Decision {
        if !editable(opcode, &payload) {
            return Decision::Pass;
        }
        let deadline = Instant::now() + timeout;
        let (answer, rx) = oneshot::channel();
        let id = {
            let mut state = self.0.lock();
            let Some(c) = state.live.get(&session) else {
                return Decision::Pass;
            };
            if !c.enabled[outbound as usize] || state.waiting.len() >= MAX_WAITING {
                return Decision::Pass;
            }
            let url = c.url.clone();
            state.sequence += 1;
            let id = state.sequence;
            state.waiting.push(Waiting {
                msg: Arc::new(Message {
                    id,
                    session,
                    url,
                    outbound,
                    opcode,
                    payload,
                    compressed,
                    deadline,
                }),
                answer,
            });
            id
        };
        // Drop removes the entry even if the relay task itself is cancelled.
        let _pending = Pending { broker: self, id };
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(decision)) => decision,
            _ => Decision::Pass,
        }
    }

    #[cfg(test)]
    pub(crate) fn next_pending(&self) -> Option<(u64, Vec<u8>)> {
        self.0
            .lock()
            .waiting
            .first()
            .map(|w| (w.msg.id, w.msg.payload.clone()))
    }

    pub(crate) fn resolve(&self, id: u64, decision: Decision) {
        let waiting = {
            let mut state = self.0.lock();
            let Some(i) = state.waiting.iter().position(|w| w.msg.id == id) else {
                return;
            };
            state.waiting.remove(i)
        };
        let decision = match &decision {
            Decision::Replace(bytes)
                if !editable(waiting.msg.opcode, bytes) || *bytes == waiting.msg.payload =>
            {
                Decision::Pass
            }
            _ => decision,
        };
        let _ = waiting.answer.send(decision);
    }

    pub(crate) fn compose(&self, session: u64, outbound: bool, opcode: u8, contents: String) {
        let mut state = self.0.lock();
        if let Some(c) = state.live.get(&session).filter(|c| !c.cleared) {
            state.compose = Some(Compose {
                session,
                url: c.url.clone(),
                outbound,
                opcode,
                contents,
            });
        }
    }

    pub(crate) fn inject(
        &self,
        session: u64,
        outbound: bool,
        opcode: u8,
        payload: Vec<u8>,
    ) -> Result<Receipt, String> {
        if !editable(opcode, &payload) {
            return Err("请选择文本或二进制消息，最大 64 KiB。".into());
        }
        let state = self.0.lock();
        let c = state
            .live
            .get(&session)
            .filter(|c| !c.cleared)
            .ok_or("此 WebSocket 连接已断开。")?;
        let (reply, receipt) = oneshot::channel();
        c.send[outbound as usize]
            .try_send(Injection {
                opcode,
                payload,
                reply,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => "发送队列已满，请稍后重试。",
                mpsc::error::TrySendError::Closed(_) => "该方向的连接已关闭。",
            })?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests;
