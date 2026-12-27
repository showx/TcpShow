//! Instrument hyper's normal resolver and TCP connector. Each dial owns its
//! measurements, so concurrent DNS resolutions and cancelled pool races cannot
//! overwrite the connection selected by hyper.
use super::*;
use crate::dns::Table;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::OnceLock;

use crate::store::NetworkTiming;
use hyper::rt::{Read, ReadBufCursor, Write};
use hyper_util::client::legacy::connect::{
    dns::{GaiResolver, Name},
    Connected, Connection, HttpInfo,
};
use tower_service::Service;

type Pending<T, E> = Pin<Box<dyn Future<Output = Result<T, E>> + Send>>;

#[derive(Clone, Default)]
struct Dns {
    elapsed: Arc<OnceLock<Duration>>,
    table: Arc<Table>,
}

impl Service<Name> for Dns {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future = Pending<Self::Response, io::Error>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let duration = self.elapsed.clone();
        let override_ip = self.table.resolve(name.as_str());
        Box::pin(async move {
            let started = Instant::now();
            let result = if let Some(ip) = override_ip {
                // Hyper supplies the original port. Host and TLS server name
                // stay attached to the untouched request URI.
                Ok(vec![SocketAddr::new(ip, 0)].into_iter())
            } else {
                GaiResolver::new()
                    .call(name)
                    .await
                    .map(|it| it.collect::<Vec<_>>().into_iter())
            };
            let _ = duration.set(started.elapsed());
            result
        })
    }
}

#[derive(Clone)]
pub(super) struct Tcp(pub Arc<Table>);

impl Service<Uri> for Tcp {
    type Response = Stream;
    type Error = DynErr;
    type Future = Pending<Stream, DynErr>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), DynErr>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let table = self.0.clone();
        Box::pin(async move {
            let https = uri.scheme_str() == Some("https");
            let dns = Dns {
                table,
                ..Default::default()
            };
            let mut tcp = HttpConnector::new_with_resolver(dns.clone());
            tcp.enforce_http(false);
            let start = Instant::now();
            let io = tcp.call(uri).await?;
            let connected = Instant::now();
            Ok(Stream {
                io,
                start,
                connected,
                dns: dns.elapsed.get().copied(),
                https,
            })
        })
    }
}

pub(super) struct Stream {
    io: TokioIo<tokio::net::TcpStream>,
    start: Instant,
    connected: Instant,
    dns: Option<Duration>,
    https: bool,
}

struct Dial {
    start: Instant,
    timing: NetworkTiming,
    claimed: AtomicBool,
}

impl Connection for Stream {
    fn connected(&self) -> Connected {
        // MaybeHttpsStream calls through here once the TLS handshake is
        // complete. Preserve the underlying socket metadata and ALPN choice.
        self.io.connected().extra(Arc::new(Dial {
            start: self.start,
            timing: NetworkTiming {
                dns: self.dns,
                tcp: Some(
                    (self.connected - self.start).saturating_sub(self.dns.unwrap_or_default()),
                ),
                tls: self.https.then(|| self.connected.elapsed()),
                ..Default::default()
            },
            claimed: AtomicBool::new(false),
        }))
    }
}

impl Read for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl Write for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, data)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, data)
    }
    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

struct Upload {
    inner: OutBody,
    end: Arc<OnceLock<Instant>>,
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = DynErr;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, DynErr>>> {
        let result = Pin::new(&mut self.inner).poll_frame(cx);
        if matches!(result, Poll::Ready(None)) || self.inner.is_end_stream() {
            let _ = self.end.set(Instant::now());
        }
        result
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
}

/// Dedicated direct pool: no proxy recursion, redirect handling or retry
/// of stale pooled connections. Share exactly the proxy's timing boundaries.
#[derive(Clone)]
pub(crate) struct RepeatClient(HttpClient);

impl RepeatClient {
    pub(crate) fn new(table: Arc<Table>, h2c: bool) -> anyhow::Result<Self> {
        install_crypto();
        let config = ClientConfig::builder()
            .with_native_roots()?
            .with_no_client_auth();
        Ok(Self(
            Client::builder(TokioExecutor::new())
                .http2_only(h2c)
                .retry_canceled_requests(false)
                .pool_idle_timeout(Duration::from_secs(60))
                .build(connector(config, true, table)),
        ))
    }

    pub(crate) async fn execute(
        &self,
        request: reqwest::Request,
        store: &Store,
        id: Option<u64>,
        started: Instant,
    ) -> anyhow::Result<Response<Incoming>> {
        let request: Request<reqwest::Body> = request.try_into()?;
        let request = request.map(|body| body.map_err(|e| Box::new(e) as DynErr).boxed());
        Ok(send_upstream(store, &self.0, request, id, started).await?)
    }
}

pub(super) async fn send_upstream(
    store: &Store,
    client: &HttpClient,
    mut request: Request<OutBody>,
    id: Option<u64>,
    started: Instant,
) -> Result<Response<Incoming>, hyper_util::client::legacy::Error> {
    let sent = Arc::new(OnceLock::new());
    if id.is_some() && !request.body().is_end_stream() {
        request = request.map(|inner| {
            Upload {
                inner,
                end: sent.clone(),
            }
            .boxed()
        });
    }
    let issued = Instant::now();
    let response = client.request(request).await?;
    let headers_after = started.elapsed();
    if let Some(dial) = response.extensions().get::<Arc<Dial>>() {
        // Shared HTTP/2 streams and subsequent pooled requests must never
        // inherit an earlier request's DNS/handshake cost.
        let reused = dial.start < issued || dial.claimed.swap(true, Ordering::Relaxed);
        let mut timing = if reused {
            NetworkTiming::default()
        } else {
            dial.timing
        };
        timing.reused = Some(reused);
        timing.remote = response
            .extensions()
            .get::<HttpInfo>()
            .map(HttpInfo::remote_addr);
        let begin = if reused { issued } else { dial.start };
        if let Some(id) = id {
            store.finish(id, |s| {
                timing.before = (begin - started).saturating_sub(s.capture.request_ready_after);
                timing.send = sent.get().map(|end| {
                    end.saturating_duration_since(begin)
                        .saturating_sub(timing.setup())
                });
                s.capture.network = Some(timing);
                s.capture.response_headers_after = Some(headers_after);
            });
        }
    }
    Ok(response)
}
