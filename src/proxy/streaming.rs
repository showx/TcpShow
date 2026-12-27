//! Observe uploads on demand. Hyper polls the request body independently of
//! the response future on HTTP/2, including after response headers arrive.
use super::*;
use tokio::sync::oneshot;

pub(super) enum Deadline {
    Buffered(UploadDelay),
    Streaming {
        started: oneshot::Receiver<()>,
        done: oneshot::Receiver<()>,
    },
}

impl Deadline {
    pub(super) async fn timeout(self, limit: Duration) {
        match self {
            Self::Buffered(delay) => delay.timeout(limit).await,
            Self::Streaming { started, done } => {
                // Bound connect/header waits, but never time out a client
                // streaming RPC just because its upload spans many minutes.
                if tokio::time::timeout(limit, started).await.is_ok() {
                    let _ = done.await;
                    tokio::time::sleep(limit).await;
                }
            }
        }
    }
}

pub(super) fn upload(
    body: OutBody,
    store: &Arc<Store>,
    id: Option<u64>,
    effects: Effects,
    cross_origin: bool,
) -> (OutBody, Deadline) {
    let (begin, started) = oneshot::channel();
    let (end, done) = oneshot::channel();
    let upload = Upload {
        body: Paced::new(body, effects.upload_kib, None),
        preview: id.map(|id| Preview {
            store: store.clone(),
            id,
            total: 0,
            last_update: None,
            trailers: Vec::new(),
        }),
        begin: Some(begin),
        end: Some(end),
        effects,
        cross_origin,
    };
    (upload.boxed(), Deadline::Streaming { started, done })
}

// Trailers are a separate header block. Apply the same privacy restrictions
// even when capture is disabled, without adding synthetic cache headers.
pub(super) fn filter_trailers(fields: &mut HeaderMap, effects: Effects, outbound: bool) {
    *fields = cleaned_headers(fields);
    fields.remove(header::HOST);
    fields.remove(header::CONTENT_LENGTH);
    if effects.block_cookies {
        fields.remove(if outbound {
            header::COOKIE
        } else {
            header::SET_COOKIE
        });
    }
    if !outbound && effects.no_cache {
        fields.remove(header::ETAG);
        fields.remove(header::LAST_MODIFIED);
    }
}

struct Upload {
    body: Paced<OutBody>,
    preview: Option<Preview>,
    begin: Option<oneshot::Sender<()>>,
    end: Option<oneshot::Sender<()>>,
    effects: Effects,
    cross_origin: bool,
}

struct Preview {
    store: Arc<Store>,
    id: u64,
    total: u64,
    last_update: Option<Instant>,
    trailers: Vec<(String, String)>,
}

impl Preview {
    fn observe(&mut self, data: &[u8]) {
        let keep = data
            .len()
            .min((DISPLAY_CAP as u64).saturating_sub(self.total) as usize);
        self.total += data.len() as u64;
        // A short final frame can be followed by a long idle period. Publish
        // every retained byte and throttle only counters after the cap. The
        // store owns the sole prefix so clearing a live tab frees it at once.
        if keep != 0
            || self
                .last_update
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            self.store.finish(self.id, |session| {
                session.req_size = self.total;
                session.req_truncated = self.total > DISPLAY_CAP as u64;
                session.req_body.extend_from_slice(&data[..keep]);
            });
            self.last_update = Some(Instant::now());
        }
    }

    fn finish(self, complete: bool) {
        let Some((headers, bytes)) = self
            .store
            .inspect(self.id, |s| (s.req_headers.clone(), s.req_body.clone()))
        else {
            return;
        };
        let display = decode_for_display(&headers, &bytes);
        self.store.finish(self.id, |s| {
            s.req_truncated = !complete || self.total > s.req_body.len() as u64;
            s.req_size = self.total;
            s.capture.request_size_known = complete;
            s.req_display = display;
            if let Some(grpc) = &mut s.capture.grpc {
                grpc.request_trailers = self.trailers;
            }
        });
    }
}

impl Upload {
    fn finish(&mut self, complete: bool) {
        if let Some(preview) = self.preview.take() {
            preview.finish(complete);
        }
        if let Some(end) = self.end.take() {
            let _ = end.send(());
        }
    }
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = DynErr;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if let Some(begin) = self.begin.take() {
            let _ = begin.send(());
        }
        let mut next = std::task::ready!(Pin::new(&mut self.body).poll_frame(cx));
        match &mut next {
            Some(Ok(frame)) => {
                if let Some(trailers) = frame.trailers_mut() {
                    filter_trailers(trailers, self.effects, true);
                    if self.cross_origin {
                        intercept::strip_credentials(trailers);
                    }
                    if let Some(preview) = &mut self.preview {
                        preview.trailers = pretty_headers(trailers);
                    }
                }
                if let (Some(preview), Some(data)) = (&mut self.preview, frame.data_ref()) {
                    preview.observe(data);
                }
                if frame.is_trailers() || self.body.is_end_stream() {
                    self.finish(true);
                }
            }
            Some(Err(_)) => self.finish(false),
            None => self.finish(true),
        }
        Poll::Ready(next)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.finish(self.body.is_end_stream());
    }
}
