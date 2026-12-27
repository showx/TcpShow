//! A separate, opt-in loopback SOCKS endpoint. An explicitly selected HTTP
//! port terminates at the existing HTTP proxy. All other CONNECT requests
//! open their own socket and report success only after that socket connects.
mod bind;
mod handshake;
#[cfg(test)]
mod tests;
mod udp;

use super::listeners::forward::{Meter, Traffic, MAX_CLIENTS};
use super::listeners::{is_local, Active, Config as Route, Protocol, Stats};
use super::*;
use anyhow::{bail, ensure, Context as _};
pub(crate) use bind::PendingBinds;
use handshake::{Code, Command, Destination};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use tokio::net::{lookup_host, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;

pub(crate) struct Config {
    port: u16,
    bind: bool,
    udp: Option<usize>,
    login: Option<handshake::Login>,
    http: Vec<RangeInclusive<u16>>,
    https: Vec<RangeInclusive<u16>>,
}

fn ports(input: &str) -> Result<Vec<RangeInclusive<u16>>, &'static str> {
    let positive = |v: &str| {
        v.trim()
            .parse::<u16>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or("端口应为 1 至 65535")
    };
    let mut list = Vec::new();
    for part in input.split([',', '，']) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let range = positive(first)?..=positive(last)?;
        if range.is_empty() {
            return Err("端口范围应从小到大");
        }
        if list.len() >= 128 {
            return Err("每组最多填写 128 个端口或范围");
        }
        list.push(range);
    }
    Ok(list)
}

impl Config {
    pub(crate) fn new(
        port: &str,
        http: Option<&str>,
        https: Option<&str>,
    ) -> Result<Self, &'static str> {
        let port = port.trim().parse().map_err(|_| "监听端口应为 0 至 65535")?;
        let http = http.map(ports).transpose()?.unwrap_or_default();
        let https = https.map(ports).transpose()?.unwrap_or_default();
        if http.iter().any(|a| {
            https
                .iter()
                .any(|b| a.start() <= b.end() && b.start() <= a.end())
        }) {
            return Err("HTTP 和 HTTPS 的目标端口不能重叠");
        }
        Ok(Self {
            port,
            http,
            https,
            bind: false,
            udp: None,
            login: None,
        })
    }

    pub(crate) fn options(
        mut self,
        bind: bool,
        udp_fragment_size: Option<&str>,
        credentials: Option<(&str, &str)>,
    ) -> Result<Self, &'static str> {
        self.login = credentials
            .map(|(user, password)| handshake::Login::new(user, password))
            .transpose()?;
        self.bind = bind;
        self.udp = udp_fragment_size
            .map(|v| {
                v.trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n <= udp::MAX_FRAGMENT)
                    .ok_or("回包分片大小应为 0 至 65485 字节")
            })
            .transpose()?;
        Ok(self)
    }

    fn protocol(&self, port: u16) -> Protocol {
        if self.http.iter().any(|r| r.contains(&port)) {
            Protocol::Http
        } else if self.https.iter().any(|r| r.contains(&port)) {
            Protocol::Https
        } else {
            Protocol::Tcp
        }
    }
}

pub(crate) struct Socks(mpsc::UnboundedSender<Start>);
pub(super) struct Runner(mpsc::UnboundedReceiver<Start>);

struct Start {
    config: Arc<Config>,
    stats: Arc<Stats>,
    stop: watch::Receiver<bool>,
    pending: PendingBinds,
}

impl Socks {
    pub(super) fn new() -> (Self, Runner) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self(tx), Runner(rx))
    }

    pub(crate) fn start(&self, config: Config) -> (Active, PendingBinds) {
        let (active, stats, stop) = Active::channel();
        let pending = PendingBinds::default();
        if self
            .0
            .send(Start {
                config: Arc::new(config),
                stats: stats.clone(),
                stop,
                pending: pending.clone(),
            })
            .is_err()
        {
            stats.fail("主代理已停止");
        }
        (active, pending)
    }
}

impl Runner {
    pub(super) async fn run(mut self, state: State) {
        while let Some(start) = self.0.recv().await {
            let state = state.clone();
            tokio::spawn(async move {
                let mut stop = start.stop.clone();
                tokio::select! {
                    biased;
                    _ = stop.changed() => {}
                    result = start.listen(state) => {
                        if let Err(e) = result {
                            start.stats.fail(e);
                        }
                    }
                }
            });
        }
    }
}

impl Start {
    async fn listen(&self, state: State) -> anyhow::Result<()> {
        ensure!(
            self.config.https.is_empty() || state.ca.is_some(),
            "解析 HTTPS 需要 TcpShow CA"
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, self.config.port))
            .await
            .context("无法监听本机 SOCKS 端口")?;
        let local = listener.local_addr()?;
        self.stats.port.store(local.port(), Ordering::Relaxed);
        let datagrams = udp::Limits::new();
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = clients.join_next(), if !clients.is_empty() => {}
                result = listener.accept(), if clients.len() < MAX_CLIENTS => {
                    let (stream, peer) = result?;
                    if !peer.ip().is_loopback() || self.stats.connections.load(Ordering::Relaxed) >= MAX_CLIENTS as u64 {
                        self.stats.fail("仅接受本机连接，同时最多 128 条");
                        continue;
                    }
                    let mut state = state.clone();
                    state.source = crate::process::Source::new(peer, local);
                    let config = self.config.clone();
                    let datagrams = datagrams.clone();
                    let pending = self.pending.clone();
                    let stats = self.stats.clone();
                    let stop = self.stop.clone();
                    let traffic = Traffic::new(stats.clone());
                    clients.spawn(async move {
                        if let Err(e) = handle(stream, state, config, traffic, stop.clone(), datagrams, pending).await {
                            if !*stop.borrow() {
                                stats.fail(e);
                            }
                        }
                    });
                }
            }
        }
    }
}

async fn destinations(state: &State, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let mut addresses: Vec<_> = if let Some(ip) = host
        .parse::<IpAddr>()
        .ok()
        .or_else(|| state.dns.resolve(host))
    {
        vec![SocketAddr::new(ip, port)]
    } else {
        lookup_host((host, port)).await?.collect()
    };
    if addresses.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "没有可用的目标地址",
        ));
    }
    addresses.sort_by_key(SocketAddr::is_ipv6);
    Ok(addresses)
}

async fn dial(
    state: &State,
    target: &Destination,
    local_port: u16,
    raw: bool,
) -> io::Result<Option<TcpStream>> {
    // Keep HTTP resolution in the proxy (Map Local, filtering, and DNS
    // overrides), except when a self-loop needs to be ruled out first.
    if !raw && target.port != local_port && target.port != state.listen_port {
        return Ok(None);
    }
    let port = target.port;
    let addresses = destinations(state, &target.host, port).await?;
    if (port == local_port || port == state.listen_port) && addresses.iter().any(is_local) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "目标不能指向本机代理",
        ));
    }
    if raw {
        Ok(Some(TcpStream::connect(&addresses[..]).await?))
    } else {
        Ok(None)
    }
}

async fn handle(
    mut socket: TcpStream,
    mut state: State,
    config: Arc<Config>,
    mut traffic: Traffic,
    stop: watch::Receiver<bool>,
    datagrams: udp::Limits,
    pending: PendingBinds,
) -> anyhow::Result<()> {
    let local = socket.local_addr()?;
    let peer = socket.peer_addr()?;
    let target = timeout(
        Duration::from_secs(10),
        handshake::negotiate(&mut socket, &config),
    )
    .await
    .context("SOCKS 握手超时")??;
    match target.command {
        Command::Bind => return bind::serve(socket, state, target, traffic, stop, pending).await,
        Command::Associate(size) => {
            return udp::associate(socket, state, target, traffic, datagrams, size).await;
        }
        Command::Connect => {}
    }
    let label = target.version.name();
    let protocol = config.protocol(target.port);
    let raw = protocol == Protocol::Tcp;
    let route = match Route::new(protocol, "0", &target.host, &target.port.to_string()) {
        Ok(route) => route,
        Err(reason) => {
            target
                .version
                .reply(&mut socket, Code::Address, None)
                .await?;
            bail!(reason);
        }
    };
    if raw {
        state.dns = state.dns.detached();
        traffic.record(&state, &route, peer, label).await;
    }
    let result = timeout(
        Duration::from_secs(15),
        dial(&state, &target, local.port(), raw),
    )
    .await
    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
    let upstream = match result {
        Ok(connection) => connection,
        Err(e) => {
            let code = match e.kind() {
                io::ErrorKind::ConnectionRefused => Code::Refused,
                io::ErrorKind::PermissionDenied => Code::Forbidden,
                io::ErrorKind::NetworkUnreachable => Code::Network,
                _ => Code::Host,
            };
            let e = anyhow::Error::from(e).context(format!("{label} 连接目标失败"));
            traffic.fail(&e);
            target.version.reply(&mut socket, code, None).await?;
            return Err(e);
        }
    };
    let bound = upstream
        .as_ref()
        .map(TcpStream::local_addr)
        .transpose()?
        .unwrap_or(local);
    target
        .version
        .reply(&mut socket, Code::Success, Some(bound))
        .await?;
    let client = Meter::new(socket, traffic, stop);
    if let Some(upstream) = upstream {
        return client.relay(upstream).await;
    }

    state.socks_label = Some(label);
    let authority = route.target.authority().unwrap().clone();
    if protocol == Protocol::Http {
        state
            .tunnel(client, server::Protocol::Plain, authority, None, false)
            .await;
    } else {
        let ca = state.ca.clone().context("解析 HTTPS 需要 TcpShow CA")?;
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(HostResolver {
                ca,
                host: target.host,
            }));
        let acceptor = server::acceptor(config);
        let start = Instant::now();
        let tls = match timeout(Duration::from_secs(15), acceptor.accept(client))
            .await
            .context("SOCKS TLS 握手超时")
            .and_then(|result| result.context("SOCKS TLS 握手失败"))
        {
            Ok(tls) => tls,
            Err(e) => {
                state.fail_connect(
                    authority.as_str(),
                    format!("{label} · {e:#}"),
                    start,
                    CaptureMeta::new(http::Version::HTTP_11),
                );
                return Err(e);
            }
        };
        let protocol = server::negotiated(&tls);
        state.tunnel(tls, protocol, authority, None, true).await;
    }
    Ok(())
}
