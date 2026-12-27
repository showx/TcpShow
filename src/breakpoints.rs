//! The proxy awaits a single decision per intercepted exchange. The UI only
//! takes snapshots of immutable originals, never a lock across a frame or await.
mod editor;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode, Uri};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio::time::Instant;

pub use editor::Editor;

const MAX_WAITING: usize = 32;
const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub struct Message {
    pub method: Method,
    pub uri: Uri,
    /// None on the request side. On responses the method and URI are read-only.
    pub status: Option<StatusCode>,
    pub headers: HeaderMap,
    /// None leaves the proxy's original stream untouched.
    pub body: Option<Bytes>,
}

#[derive(Debug)]
pub enum Decision {
    Execute(Box<Message>),
    Cancel,
    Abort,
}

struct Item {
    id: u64,
    message: Message,
    deadline: Instant,
}

struct Waiting {
    item: Arc<Item>,
    reply: oneshot::Sender<Decision>,
}

#[derive(Default)]
struct Queue {
    disabled: bool,
    next_id: u64,
    waiting: Vec<Waiting>,
}

#[derive(Clone, Default)]
pub struct Breakpoints(Arc<Mutex<Queue>>);

// If the client disconnects or the runtime shuts down while suspended, the
// waiting future is dropped. Remove its editor even if it never received a reply.
struct Registration<'a>(&'a Breakpoints, u64);

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.0.remove(self.1);
    }
}

impl Breakpoints {
    pub async fn pause(&self, msg: Message) -> Decision {
        self.pause_for(msg, TIMEOUT).await
    }

    async fn pause_for(&self, message: Message, duration: Duration) -> Decision {
        let (reply, answer) = oneshot::channel();
        let deadline = Instant::now() + duration;
        let id = {
            let mut queue = self.0.lock();
            if queue.disabled || queue.waiting.len() >= MAX_WAITING {
                return Decision::Cancel;
            }
            queue.next_id += 1;
            let id = queue.next_id;
            let item = Arc::new(Item {
                id,
                message,
                deadline,
            });
            queue.waiting.push(Waiting { item, reply });
            id
        };
        let _registration = Registration(self, id);
        match tokio::time::timeout_at(deadline, answer).await {
            Ok(Ok(decision)) => decision,
            _ => Decision::Cancel,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.0.lock().waiting.len()
    }

    fn items(&self) -> Vec<Arc<Item>> {
        self.0
            .lock()
            .waiting
            .iter()
            .map(|w| w.item.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn next_pending(&self) -> Option<(u64, Message)> {
        let item = self.0.lock().waiting.first()?.item.clone();
        Some((item.id, item.message.clone()))
    }

    fn remove(&self, id: u64) -> Option<Waiting> {
        let mut queue = self.0.lock();
        let index = queue.waiting.iter().position(|w| w.item.id == id)?;
        Some(queue.waiting.remove(index))
    }

    pub(crate) fn resolve(&self, id: u64, decision: Decision) {
        if let Some(waiting) = self.remove(id) {
            let _ = waiting.reply.send(decision);
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        // A worker may have matched the previous configuration just before
        // disabling breakpoints. Check the same flag under the enqueue lock.
        let pending = {
            let mut queue = self.0.lock();
            queue.disabled = !enabled;
            if enabled {
                return;
            }
            std::mem::take(&mut queue.waiting)
        };
        drop(pending);
    }

    pub fn resume_all(&self) {
        // Closing the channels means "cancel edits, forward the original".
        let pending = std::mem::take(&mut self.0.lock().waiting);
        drop(pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Message {
        Message {
            method: Method::POST,
            uri: "https://example.test/items".parse().unwrap(),
            status: None,
            headers: HeaderMap::new(),
            body: Some(Bytes::from_static(b"x")),
        }
    }

    pub(super) async fn enqueue(
        broker: &Breakpoints,
        message: Message,
    ) -> tokio::task::JoinHandle<Decision> {
        let old = broker.len();
        let clone = broker.clone();
        let task = tokio::spawn(async move { clone.pause(message).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while broker.len() == old {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        task
    }

    #[tokio::test]
    async fn each_reply_goes_only_to_its_own_waiter() {
        let broker = Breakpoints::default();
        let first = enqueue(&broker, request()).await;
        let mut response = request();
        response.status = Some(StatusCode::OK);
        let second = enqueue(&broker, response).await;
        let (id, mut draft) = broker.next_pending().unwrap();
        let second_id = broker.items()[1].id;
        broker.resolve(second_id, Decision::Abort);
        broker.resolve(second_id, Decision::Cancel);
        assert!(matches!(second.await.unwrap(), Decision::Abort));
        assert_eq!(broker.len(), 1);
        draft.body = Some(Bytes::from_static(b"changed"));
        broker.resolve(id, Decision::Execute(Box::new(draft)));
        let Decision::Execute(sent) = first.await.unwrap() else {
            panic!()
        };
        assert_eq!(sent.body.unwrap(), "changed");
        assert_eq!(broker.len(), 0);
    }

    #[tokio::test]
    async fn timeout_and_caller_cancellation_both_remove_waiters() {
        let broker = Breakpoints::default();
        let outcome = broker.pause_for(request(), Duration::from_millis(2)).await;
        assert!(matches!(outcome, Decision::Cancel));
        assert_eq!(broker.len(), 0);
        let task = enqueue(&broker, request()).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(broker.len(), 0);
    }

    #[tokio::test]
    async fn saturation_and_resume_all_forward_originals() {
        let broker = Breakpoints::default();
        let mut tasks = Vec::new();
        for _ in 0..MAX_WAITING {
            tasks.push(enqueue(&broker, request()).await);
        }
        assert!(matches!(broker.pause(request()).await, Decision::Cancel));
        broker.resume_all();
        assert_eq!(broker.len(), 0);
        for task in tasks {
            assert!(matches!(task.await.unwrap(), Decision::Cancel));
        }
    }

    #[tokio::test]
    async fn disabling_skips_even_matches_arriving_after_the_queue_was_drained() {
        let broker = Breakpoints::default();
        let first = enqueue(&broker, request()).await;
        broker.set_enabled(false);
        assert!(matches!(first.await.unwrap(), Decision::Cancel));
        let late = tokio::time::timeout(Duration::from_secs(1), broker.pause(request())).await;
        assert!(matches!(late, Ok(Decision::Cancel)));
        assert_eq!(broker.len(), 0);
        broker.set_enabled(true);
        let next = enqueue(&broker, request()).await;
        broker.resume_all();
        assert!(matches!(next.await.unwrap(), Decision::Cancel));
    }
}
