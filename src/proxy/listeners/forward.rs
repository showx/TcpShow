use super::*;
use std::future::Future;
use std::io;
use tokio::io::{copy_bidirectional, ReadBuf};

pub(in crate::proxy) const MAX_CLIENTS: usize = 128;
const PREVIEW: usize = 4096;
const UDP_IDLE: Duration = Duration::from_secs(60);

// One store entry per TCP connection or active UDP source. Keep live byte
// totals independently of the bounded content retained by the inspector.
struct Recording {
    store: Arc<Store>,
    id: u64,
    start: Instant,
    last_update: Instant,
    sent: u64,
    received: u64,
    request: Vec<u8>,
    response: Vec<u8>,
    first_response: Option<Duration>,
    error: Option<String>,
}

impl Recording {
    fn observe(&mut self, outbound: bool, bytes: &[u8]) {
        let (size, preview) = if outbound {
            (&mut self.sent, &mut self.request)
        } else {
            self.first_response
                .get_or_insert_with(|| self.start.elapsed());
            (&mut self.received, &mut self.response)
        };
        let first = *size == 0;
        *size += bytes.len() as u64;
        let keep = (PREVIEW - preview.len()).min(bytes.len());
        preview.extend_from_slice(&bytes[..keep]);
        // Small final datagrams might be followed by a minute of silence.
        // Publish preview changes promptly, then throttle byte-only updates.
        if first || keep != 0 || self.last_update.elapsed() >= Duration::from_millis(250) {
            self.publish(false);
        }
    }

    fn publish(&mut self, finished: bool) {
        self.last_update = Instant::now();
        self.store.finish(self.id, |s| {
            if s.req_body.len() != self.request.len() {
                s.req_body.clone_from(&self.request);
                s.req_display = preview(&self.request);
            }
            if s.resp_size.min(PREVIEW as u64) != self.response.len() as u64 {
                s.resp_display = preview(&self.response);
            }
            s.req_size = self.sent;
            s.resp_size = self.received;
            s.req_truncated = self.sent > PREVIEW as u64;
            s.resp_truncated = self.received > PREVIEW as u64;
            s.capture.response_headers_after = self.first_response;
            if finished {
                s.duration = Some(self.start.elapsed());
                s.error = self.error.take().unwrap_or_default();
                s.capture.request_size_known = true;
                s.capture.response_size_known = true;
            }
        });
    }
}

fn preview(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => text.to_owned(),
        _ => decode_for_display(&[], bytes),
    }
}

pub(in crate::proxy) struct Traffic {
    pub(in crate::proxy) stats: Arc<Stats>,
    counted: bool,
    recording: Option<Recording>,
}

impl Traffic {
    pub(in crate::proxy) fn new(stats: Arc<Stats>) -> Self {
        stats.connections.fetch_add(1, Ordering::Relaxed);
        Self {
            stats,
            counted: true,
            recording: None,
        }
    }

    // Each SOCKS5 association is counted once by its TCP control socket.
    // Individual destinations keep independent capture records and share totals.
    pub(in crate::proxy) fn udp_destination(&self) -> Self {
        Self {
            stats: self.stats.clone(),
            counted: false,
            recording: None,
        }
    }

    pub(in crate::proxy) async fn record(
        &mut self,
        state: &State,
        config: &Config,
        peer: SocketAddr,
        tool: &str,
    ) {
        let uri = &config.target;
        if !state.store.recording() || !state.rules.snapshot().should_record(uri) {
            return;
        }
        let start = Instant::now();
        let mut capture = CaptureMeta::new(http::Version::HTTP_11);
        capture.request_size_known = false;
        capture.tools = format!(
            "{tool} · 127.0.0.1:{} · 来源 {peer}",
            self.stats.port.load(Ordering::Relaxed)
        );
        if let Some(note) = state.dns.snapshot().note(uri) {
            capture.tools.push_str(" · ");
            capture.tools.push_str(&note);
        }
        if config.protocol == Protocol::Tcp {
            state
                .source
                .associate(&state.store, uri, &mut capture)
                .await;
        }
        let id = state.store.begin(Session {
            id: 0,
            updated: 0,
            capture,
            scheme: uri.scheme_str().unwrap().into(),
            method: config.protocol.name().into(),
            host: display_host(uri),
            path: "/".into(),
            url: uri.to_string(),
            status: 0,
            content_type: String::new(),
            req_headers: Vec::new(),
            resp_headers: Vec::new(),
            req_body: Vec::new(),
            req_display: String::new(),
            resp_display: String::new(),
            req_truncated: false,
            resp_truncated: false,
            req_size: 0,
            resp_size: 0,
            duration: None,
            error: String::new(),
        });
        self.recording = id.map(|id| Recording {
            store: state.store.clone(),
            id,
            start,
            last_update: start,
            sent: 0,
            received: 0,
            request: Vec::new(),
            response: Vec::new(),
            first_response: None,
            error: None,
        });
    }

    pub(in crate::proxy) fn observe(&mut self, outbound: bool, bytes: &[u8]) {
        let counter = if outbound {
            &self.stats.sent
        } else {
            &self.stats.received
        };
        counter.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if let Some(recording) = &mut self.recording {
            recording.observe(outbound, bytes);
        }
    }

    pub(in crate::proxy) fn fail(&mut self, err: &anyhow::Error) {
        if let Some(recording) = &mut self.recording {
            recording.error = Some(format!("{err:#}"));
        }
    }
}

impl Drop for Traffic {
    fn drop(&mut self) {
        if self.counted {
            self.stats.connections.fetch_sub(1, Ordering::Relaxed);
        }
        if let Some(recording) = &mut self.recording {
            recording.publish(true);
        }
    }
}

// Hyper passes the client socket to an independent task after a WebSocket
// upgrade. Keep cancellation on the socket so stopping this listener closes
// those upgraded streams too.
pub(in crate::proxy) struct Meter {
    stream: TcpStream,
    traffic: Traffic,
    stop: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Meter {
    pub(in crate::proxy) async fn relay(mut self, mut upstream: TcpStream) -> anyhow::Result<()> {
        if let Err(err) = copy_bidirectional(&mut self, &mut upstream)
            .await
            .context("TCP 转发失败")
        {
            if self.stop.is_some() {
                self.traffic.fail(&err);
                return Err(err);
            }
        }
        Ok(())
    }

    pub(in crate::proxy) fn new(
        stream: TcpStream,
        traffic: Traffic,
        mut shutdown: watch::Receiver<bool>,
    ) -> Self {
        let stop = Box::pin(async move {
            let _ = shutdown.changed().await;
        });
        Self {
            stream,
            traffic,
            stop: Some(stop),
        }
    }

    fn check_stop(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self
            .stop
            .as_mut()
            .is_some_and(|stop| stop.as_mut().poll(cx).is_pending())
        {
            return Ok(());
        }
        self.stop = None;
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "监听已停止",
        ))
    }
}

impl AsyncRead for Meter {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check_stop(cx)?;
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut self.stream).poll_read(cx, buf))?;
        self.traffic.observe(true, &buf.filled()[before..]);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Meter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check_stop(cx)?;
        let sent = std::task::ready!(Pin::new(&mut self.stream).poll_write(cx, buf))?;
        self.traffic.observe(false, &buf[..sent]);
        Poll::Ready(Ok(sent))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check_stop(cx)?;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

pub(super) async fn tcp(
    mut client: Meter,
    destinations: &[SocketAddr],
    peer: SocketAddr,
    state: State,
    config: &Config,
) -> anyhow::Result<()> {
    client
        .traffic
        .record(&state, config, peer, "端口转发")
        .await;
    match timeout(Duration::from_secs(15), TcpStream::connect(destinations))
        .await
        .context("连接目标超时")
        .and_then(|outcome| outcome.context("连接目标失败"))
    {
        Ok(upstream) => client.relay(upstream).await,
        Err(err) => {
            client.traffic.fail(&err);
            Err(err)
        }
    }
}

// Give every UDP source its own connected upstream socket. Replies may
// arrive out of order or in bursts and are never routed to a different peer.
pub(super) async fn udp(
    socket: UdpSocket,
    destination: SocketAddr,
    state: State,
    config: Config,
    stats: Arc<Stats>,
) -> anyhow::Result<()> {
    let socket = Arc::new(socket);
    let mut clients = JoinSet::new();
    let mut peers = HashMap::<SocketAddr, mpsc::Sender<Vec<u8>>>::new();
    let mut data = vec![0; 65536];
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {
                peers.retain(|_, tx| !tx.is_closed());
            }
            result = socket.recv_from(&mut data) => {
                let (len, peer) = result?;
                if !peers.get(&peer).is_some_and(|tx| !tx.is_closed()) {
                    if clients.len() >= MAX_CLIENTS {
                        stats.fail("UDP 客户端数量已达上限，已丢弃数据报");
                        continue;
                    }
                    let (tx, rx) = mpsc::channel(8);
                    peers.insert(peer, tx);
                    let socket = socket.clone();
                    let config = config.clone();
                    let state = state.clone();
                    let mut traffic = Traffic::new(stats.clone());
                    clients.spawn(async move {
                        traffic.record(&state, &config, peer, "端口转发").await;
                        if let Err(err) = relay_udp(&socket, peer, destination, rx, &mut traffic).await {
                            traffic.stats.fail(&err);
                            traffic.fail(&err);
                        }
                    });
                }
                if peers[&peer].try_send(data[..len].to_vec()).is_err() {
                    stats.fail("UDP 转发繁忙，已丢弃数据报");
                }
            }
        }
    }
}

async fn relay_udp(
    socket: &UdpSocket,
    peer: SocketAddr,
    destination: SocketAddr,
    mut rx: mpsc::Receiver<Vec<u8>>,
    traffic: &mut Traffic,
) -> anyhow::Result<()> {
    let bind = if destination.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let upstream = UdpSocket::bind(bind).await?;
    upstream.connect(destination).await?;
    let mut response = vec![0; 65536];
    loop {
        tokio::select! {
            packet = rx.recv() => {
                let Some(packet) = packet else { return Ok(()) };
                upstream.send(&packet).await.context("UDP 发送失败")?;
                traffic.observe(true, &packet);
            }
            got = upstream.recv(&mut response) => {
                let len = got.context("UDP 接收失败")?;
                socket.send_to(&response[..len], peer).await.context("UDP 回传失败")?;
                traffic.observe(false, &response[..len]);
            }
            _ = tokio::time::sleep(UDP_IDLE) => return Ok(()),
        }
    }
}
