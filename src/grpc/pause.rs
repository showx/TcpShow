//! Optional live RPC message breakpoints. The immutable route is captured once
//! at request admission. Replacing a rule immediately releases older waiters.
mod editor;
pub use editor::Editor;

use super::{format, replay, Index, Stream, Transport};
use crate::rules::location::Location;
use http::{header, HeaderMap, Uri};
use parking_lot::Mutex;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{oneshot, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

const SLOTS: usize = 32;
const MAX_PENDING: usize = 16;
const WAIT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(crate) struct Rule {
    pub location: Location,
    pub directions: [bool; 2],
}
impl Default for Rule {
    fn default() -> Self {
        Self {
            location: Location::default(),
            directions: [true, false],
        }
    }
}

#[derive(Default)]
struct State {
    rule: Option<Rule>,
    generation: u64,
    serial: u64,
    waiting: Vec<Entry>,
}
#[derive(Clone)]
pub struct Broker {
    state: Arc<Mutex<State>>,
    slots: Arc<Semaphore>,
}
impl Default for Broker {
    fn default() -> Self {
        Self {
            state: Default::default(),
            slots: Arc::new(Semaphore::new(SLOTS)),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Route {
    broker: Broker,
    uri: Uri,
    generation: u64,
    directions: [bool; 2],
}

pub(crate) struct Lane {
    route: Route,
    _slot: OwnedSemaphorePermit,
    stream: Stream,
    pub response: bool,
    pub session: u64,
}

pub(crate) struct Item {
    pub serial: u64,
    session: u64,
    uri: Uri,
    pub response: bool,
    sequence: usize,
    pub stream: Stream,
    until: Instant,
}
struct Entry {
    item: Arc<Item>,
    reply: oneshot::Sender<Option<Vec<u8>>>,
}

impl Broker {
    pub fn active(&self) -> bool {
        self.state.lock().rule.is_some()
    }
    pub fn waiting(&self) -> usize {
        self.state.lock().waiting.len()
    }
    pub(crate) fn configure(&self, rule: Option<Rule>) {
        let mut state = self.state.lock();
        state.generation += 1;
        state.rule = rule;
        state.waiting.clear();
    }
    pub(crate) fn route(&self, uri: &Uri) -> Option<Route> {
        let state = self.state.lock();
        let rule = state.rule.as_ref()?;
        rule.location.matches(uri).then(|| Route {
            broker: self.clone(),
            uri: uri.clone(),
            generation: state.generation,
            directions: rule.directions,
        })
    }
    pub(crate) fn release(&self, matches: impl Fn(u64) -> bool) {
        self.state
            .lock()
            .waiting
            .retain(|e| !matches(e.item.session));
    }
    pub(crate) fn queue(&self) -> Vec<Arc<Item>> {
        self.state
            .lock()
            .waiting
            .iter()
            .map(|e| e.item.clone())
            .collect()
    }
    pub(crate) fn decide(&self, serial: u64, replacement: Option<Vec<u8>>) -> bool {
        let mut state = self.state.lock();
        let Some(i) = state.waiting.iter().position(|e| e.item.serial == serial) else {
            return false;
        };
        state.waiting.remove(i).reply.send(replacement).is_ok()
    }
}

fn field<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    let mut values = headers.get_all(key).iter();
    let value = match values.next() {
        Some(v) => v.to_str().ok()?.trim(),
        None => "",
    };
    values.next().is_none().then_some(value)
}
impl Route {
    pub fn lane(&self, session: u64, response: bool, headers: &HeaderMap) -> Option<Lane> {
        if !self.directions[response as usize]
            || self.generation != self.broker.state.lock().generation
        {
            return None;
        }
        let media = format(field(headers, header::CONTENT_TYPE.as_str())?)?;
        let encoding = field(headers, "grpc-encoding")?;
        let content = field(headers, "content-encoding")?;
        if !content.is_empty() && !content.eq_ignore_ascii_case("identity") {
            return None;
        }
        let slot = self.broker.slots.clone().try_acquire_owned().ok()?;
        Some(Lane {
            route: self.clone(),
            session,
            response,
            _slot: slot,
            stream: Stream {
                data: Vec::new(),
                transport: media.transport,
                codec: media.codec.to_owned(),
                http_encoding: String::new(),
                encoding: encoding.into(),
                done: true,
                truncated: false,
                warning: None,
                trailers: Vec::new(),
            },
        })
    }
}

struct Pending<'a> {
    broker: &'a Broker,
    serial: u64,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.broker
            .state
            .lock()
            .waiting
            .retain(|e| e.item.serial != self.serial);
    }
}

impl Lane {
    pub fn active(&self) -> bool {
        self.route.generation == self.route.broker.state.lock().generation
    }
    pub fn text(&self) -> bool {
        self.stream.transport == Transport::Text
    }
    pub async fn edit(&self, sequence: usize, frame: &[u8]) -> Option<Vec<u8>> {
        self.with_timeout(sequence, frame, WAIT).await
    }
    async fn with_timeout(
        &self,
        sequence: usize,
        frame: &[u8],
        timeout: Duration,
    ) -> Option<Vec<u8>> {
        let message = super::Message {
            flag: frame[0],
            payload: &frame[5..],
        };
        if self.stream.decompress(&message).ok()?.len() > replay::MESSAGE_CAP {
            return None;
        }
        let broker = &self.route.broker;
        let (tx, rx) = oneshot::channel();
        let until = Instant::now() + timeout;
        let _pending = {
            let mut state = broker.state.lock();
            if state.generation != self.route.generation || state.waiting.len() >= MAX_PENDING {
                return None;
            }
            state.serial += 1;
            let serial = state.serial;
            let mut stream = self.stream.clone();
            stream.data = frame.to_vec();
            let item = Arc::new(Item {
                serial,
                session: self.session,
                response: self.response,
                uri: self.route.uri.clone(),
                stream,
                sequence,
                until,
            });
            state.waiting.push(Entry { item, reply: tx });
            Pending { broker, serial }
        };
        let replacement = tokio::time::timeout_at(until, rx).await.ok()?.ok()??;
        if replacement.len() < 5
            || replacement[0] != frame[0]
            || u32::from_be_bytes(replacement[1..5].try_into().ok()?) as usize
                != replacement.len() - 5
            || replacement.len() > 128 * 1024 + 5
        {
            return None;
        }
        Some(replacement)
    }
}
impl Item {
    fn messages(&self, ctx: &egui::Context) -> replay::Messages {
        let mut index = Index::default();
        index.update(&self.stream.data);
        let schema = super::descriptors::Current::get(ctx).resolve(self.uri.path(), self.response);
        replay::Messages::single(self.stream.clone(), index, schema)
    }
}
