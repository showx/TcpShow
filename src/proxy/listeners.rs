//! Extra loopback endpoints share the main proxy runtime and its recording policy.
pub(super) mod forward;
#[cfg(test)]
mod tests;

use super::*;
use anyhow::{ensure, Context as _};
use forward::{Traffic, MAX_CLIENTS};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicU64};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{lookup_host, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    Http,
    Https,
    Tcp,
    Udp,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Https => "HTTPS",
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }

    pub fn reverse(self) -> bool {
        matches!(self, Self::Http | Self::Https)
    }
}

#[derive(Clone)]
pub(crate) struct Config {
    pub protocol: Protocol,
    pub local_port: u16,
    pub target: Uri,
    pub remote_port: u16,
}

impl Config {
    pub fn new(
        protocol: Protocol,
        local: &str,
        host: &str,
        remote: &str,
    ) -> Result<Self, &'static str> {
        let local_port = local
            .trim()
            .parse::<u16>()
            .map_err(|_| "本地端口应为 0 至 65535")?;
        let remote_port = remote
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&p| p != 0)
            .ok_or("目标端口应为 1 至 65535")?;
        let host = host.trim();
        let host = match host.parse::<std::net::Ipv6Addr>() {
            Ok(ip) => format!("[{ip}]"),
            Err(_) => host.to_owned(),
        };
        let default_port = matches!(
            (protocol, remote_port),
            (Protocol::Http, 80) | (Protocol::Https, 443)
        );
        let authority = if default_port {
            host.clone()
        } else {
            format!("{host}:{remote_port}")
        };
        let target = Uri::builder()
            .scheme(protocol.name().to_ascii_lowercase().as_str())
            .authority(authority)
            .path_and_query("/")
            .build()
            .map_err(|_| "目标主机无效，请只填写域名或 IP 地址")?;
        if host.is_empty() || target.host() != Some(&host) || host.contains('@') {
            return Err("目标主机无效，请将端口单独填写");
        }
        Ok(Self {
            protocol,
            local_port,
            target,
            remote_port,
        })
    }

    pub fn local_address(&self, port: u16) -> String {
        if self.protocol.reverse() {
            format!("{}://127.0.0.1:{port}/", self.target.scheme_str().unwrap())
        } else {
            format!("127.0.0.1:{port}")
        }
    }
}

#[derive(Default)]
pub(super) struct Stats {
    pub(super) port: AtomicU16,
    pub(super) connections: AtomicU64,
    sent: AtomicU64,
    received: AtomicU64,
    error: Mutex<Option<String>>,
}

impl Stats {
    pub(super) fn fail(&self, error: impl std::fmt::Display) {
        *self.error.lock() = Some(format!("{error:#}"));
    }
}

pub(crate) struct Status {
    pub stopped: bool,
    pub stopping: bool,
    pub port: u16,
    pub connections: u64,
    pub sent: u64,
    pub received: u64,
    pub error: Option<String>,
}

// Each row owns the only sender. Removing a row also stops its listener.
pub(crate) struct Active {
    shutdown: watch::Sender<bool>,
    stats: Arc<Stats>,
}

impl Active {
    pub(super) fn channel() -> (Self, Arc<Stats>, watch::Receiver<bool>) {
        let (shutdown, rx) = watch::channel(false);
        let stats = Arc::<Stats>::default();
        (
            Self {
                shutdown,
                stats: stats.clone(),
            },
            stats,
            rx,
        )
    }

    pub fn listening(&self) -> bool {
        self.stats.port.load(Ordering::Relaxed) != 0
            && !self.shutdown.is_closed()
            && !*self.shutdown.borrow()
    }

    pub fn status(&self) -> Status {
        let connections = self.stats.connections.load(Ordering::Relaxed);
        Status {
            stopped: self.shutdown.is_closed() && connections == 0,
            stopping: *self.shutdown.borrow(),
            port: self.stats.port.load(Ordering::Relaxed),
            connections,
            sent: self.stats.sent.load(Ordering::Relaxed),
            received: self.stats.received.load(Ordering::Relaxed),
            error: self.stats.error.lock().clone(),
        }
    }

    pub fn stop(&self) {
        self.shutdown.send_replace(true);
    }
}

pub struct Listeners(mpsc::UnboundedSender<Start>);
pub(super) struct Runner(mpsc::UnboundedReceiver<Start>);

struct Start {
    config: Config,
    stats: Arc<Stats>,
    shutdown: watch::Receiver<bool>,
}

impl Listeners {
    pub(super) fn new() -> (Self, Runner) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self(tx), Runner(rx))
    }

    pub(crate) fn start(&self, config: &Config) -> Active {
        let (active, stats, shutdown) = Active::channel();
        let request = Start {
            config: config.clone(),
            stats,
            shutdown,
        };
        if self.0.send(request).is_err() {
            active.stats.fail("主代理已停止");
        }
        active
    }
}

impl Runner {
    pub(super) async fn run(mut self, state: State) {
        let routes = Routes::default();
        while let Some(Start {
            config,
            stats,
            mut shutdown,
        }) = self.0.recv().await
        {
            let state = state.clone();
            let routes = routes.clone();
            tokio::spawn(async move {
                let stop = shutdown.clone();
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => {}
                    result = listen(config, state, stats.clone(), routes, stop) => {
                        if let Err(err) = result {
                            stats.fail(err);
                        }
                    }
                }
            });
        }
    }
}

// Track edges only for destinations on this host. A -> B -> A is as unsafe
// as a single listener targeting itself, especially for raw UDP datagrams.
type Routes = Arc<Mutex<HashMap<(bool, u16), u16>>>;
struct Route(Routes, (bool, u16));

impl Route {
    fn reserve(routes: Routes, udp: bool, local: u16, remote: u16) -> anyhow::Result<Self> {
        let mut edges = routes.lock();
        let mut next = remote;
        while let Some(&port) = edges.get(&(udp, next)) {
            next = port;
        }
        ensure!(next != local, "目标指向本机监听端口，会形成转发循环");
        edges.insert((udp, local), remote);
        drop(edges);
        Ok(Self(routes, (udp, local)))
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

pub(super) fn is_local(addr: &SocketAddr) -> bool {
    let ip = addr.ip().to_canonical();
    ip.is_loopback()
        || ip.is_unspecified()
        || matches!(ip, IpAddr::V4(ip) if crate::lan::ipv4_addrs().contains(&ip))
}

async fn listen(
    config: Config,
    state: State,
    stats: Arc<Stats>,
    routes: Routes,
    shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    // Pin the same resolver used to check the listener graph. A change
    // elsewhere must never make a running reverse proxy target itself.
    let mut state = state;
    state.dns = state.dns.detached();
    state.clients.pools = Default::default();
    let host = config.target.host().unwrap().trim_matches(['[', ']']);
    let mut destinations = if let Some(ip) = state.dns.resolve(host) {
        vec![SocketAddr::new(ip, config.remote_port)]
    } else {
        timeout(
            Duration::from_secs(10),
            lookup_host((host, config.remote_port)),
        )
        .await
        .context("目标域名解析超时")?
        .context("无法解析目标主机")?
        .collect::<Vec<_>>()
    };
    ensure!(!destinations.is_empty(), "未找到目标主机");
    destinations.sort_by_key(SocketAddr::is_ipv6);
    let local = destinations.iter().any(is_local);
    let udp = config.protocol == Protocol::Udp;
    ensure!(
        udp || !local || config.remote_port != state.listen_port,
        "目标不能指向主代理"
    );
    let bind = (Ipv4Addr::LOCALHOST, config.local_port);
    let register = |port| -> anyhow::Result<_> {
        let route = local
            .then(|| Route::reserve(routes, udp, port, config.remote_port))
            .transpose()?;
        stats.port.store(port, Ordering::Relaxed);
        Ok(route)
    };

    if udp {
        let socket = UdpSocket::bind(bind)
            .await
            .context("无法监听本地 UDP 端口")?;
        let _route = register(socket.local_addr()?.port())?;
        return forward::udp(socket, destinations[0], state, config, stats).await;
    }

    let tls = if config.protocol == Protocol::Https {
        let ca = state.ca.as_ref().context("HTTPS 反向代理需要 TcpShow CA")?;
        Some(local_tls(ca)?)
    } else {
        None
    };
    let listener = TcpListener::bind(bind)
        .await
        .context("无法监听本地 TCP 端口")?;
    let _route = register(listener.local_addr()?.port())?;
    let destinations: Arc<[SocketAddr]> = destinations.into();
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {}
            accepted = listener.accept(), if clients.len() < MAX_CLIENTS => {
                let (stream, peer) = accepted?;
                // An upgraded connection can outlive the HTTP service future.
                if stats.connections.load(Ordering::Relaxed) >= MAX_CLIENTS as u64 {
                    stats.fail("本地连接数量已达上限");
                    continue;
                }
                let mut state = state.clone();
                state.source = crate::process::Source::new(peer, stream.local_addr()?);
                let config = config.clone();
                let stats = stats.clone();
                let tls = tls.clone();
                let traffic = Traffic::new(stats.clone());
                let stream = forward::Meter::new(stream, traffic, shutdown.clone());
                let destinations = destinations.clone();
                let shutdown = shutdown.clone();
                clients.spawn(async move {
                    let result = if config.protocol.reverse() {
                        reverse(stream, tls, state, config.target).await
                    } else {
                        forward::tcp(stream, &destinations, peer, state, &config).await
                    };
                    if let Err(err) = result {
                        if !*shutdown.borrow() {
                            stats.fail(err);
                        }
                    }
                });
            }
        }
    }
}

// Issue only the two local names, regardless of the SNI supplied by clients.
#[derive(Debug)]
struct LocalKeys {
    ip: Arc<rustls::sign::CertifiedKey>,
    localhost: Arc<rustls::sign::CertifiedKey>,
}

impl rustls::server::ResolvesServerCert for LocalKeys {
    fn resolve(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        match hello.server_name() {
            None => Some(self.ip.clone()),
            Some(name) if name.eq_ignore_ascii_case("localhost") => Some(self.localhost.clone()),
            _ => None,
        }
    }
}

fn local_tls(ca: &Ca) -> anyhow::Result<TlsAcceptor> {
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(LocalKeys {
            ip: ca.certified("127.0.0.1")?,
            localhost: ca.certified("localhost")?,
        }));
    Ok(server::acceptor(config))
}

async fn reverse(
    stream: forward::Meter,
    tls: Option<TlsAcceptor>,
    state: State,
    target: Uri,
) -> anyhow::Result<()> {
    if let Some(tls) = tls {
        let stream = timeout(Duration::from_secs(15), tls.accept(stream))
            .await
            .context("TLS 握手超时")?
            .context("TLS 握手失败")?;
        let protocol = server::negotiated(&stream);
        http(stream, protocol, state, target).await
    } else {
        http(stream, server::Protocol::Plain, state, target).await
    }
}

async fn http<S>(
    stream: S,
    protocol: server::Protocol,
    state: State,
    target: Uri,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |mut req: Request<Incoming>| {
        let state = state.clone();
        let target = target.clone();
        async move {
            let result = match retarget(&mut req, &target) {
                Ok(()) => {
                    state
                        .forward(req, target.scheme_str() == Some("https"))
                        .await
                }
                Err((status, message)) => text_response(status, message),
            };
            Ok::<_, std::convert::Infallible>(result)
        }
    });
    server::serve(stream, protocol, service)
        .await
        .map_err(anyhow::Error::from_boxed)
}

fn retarget<B>(req: &mut Request<B>, target: &Uri) -> Result<(), (StatusCode, &'static str)> {
    if req.method() == Method::CONNECT || !req.uri().path().starts_with('/') {
        return Err((StatusCode::BAD_REQUEST, "反向代理仅接受目标站点的请求路径"));
    }
    // A mapping or a DNS change after startup could redirect a request back
    // into this proxy. Via survives ordinary HTTP forwarding and WS upgrades.
    const VIA1: &str = "1.1 tcpshow.local";
    const VIA2: &str = "2 tcpshow.local";
    if req.headers().get_all(header::VIA).iter().any(|entry| {
        entry.to_str().is_ok_and(|v| {
            v.split(',')
                .any(|s| s.trim().eq_ignore_ascii_case(VIA1) || s.trim().eq_ignore_ascii_case(VIA2))
        })
    }) {
        return Err((StatusCode::LOOP_DETECTED, "反向代理检测到转发循环"));
    }
    let mut parts = target.clone().into_parts();
    parts.path_and_query = req.uri().path_and_query().cloned();
    *req.uri_mut() =
        Uri::from_parts(parts).map_err(|_| (StatusCode::BAD_REQUEST, "请求路径无效"))?;
    let authority = target.authority().unwrap().as_str();
    let host =
        HeaderValue::from_str(authority).map_err(|_| (StatusCode::BAD_REQUEST, "目标主机无效"))?;
    req.headers_mut().insert(header::HOST, host);
    let via = if req.version() == http::Version::HTTP_2 {
        VIA2
    } else {
        VIA1
    };
    req.headers_mut()
        .append(header::VIA, HeaderValue::from_static(via));
    Ok(())
}
