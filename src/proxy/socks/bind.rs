//! One temporary loopback listener per BIND command. The first reply tells
//! the requesting client where to connect, the second identifies the peer.
use super::*;
use handshake::Version;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::net::Ipv6Addr;

const WAIT: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
pub(crate) struct PendingBinds(Arc<Mutex<BTreeMap<SocketAddr, SocketAddr>>>);

impl PendingBinds {
    pub fn rows(&self) -> Vec<(SocketAddr, SocketAddr)> {
        self.0
            .lock()
            .iter()
            .map(|(&local, &expected)| (local, expected))
            .collect()
    }
}

// Also clear the UI if a stop request cancels the task during either await.
struct Waiting {
    pending: PendingBinds,
    bound: SocketAddr,
}
impl Drop for Waiting {
    fn drop(&mut self) {
        self.pending.0.lock().remove(&self.bound);
    }
}

async fn prepare(state: &State, expected: &Destination) -> anyhow::Result<(TcpListener, IpAddr)> {
    let candidates = timeout(
        Duration::from_secs(10),
        destinations(state, &expected.host, expected.port),
    )
    .await
    .context("BIND 来源解析超时")?
    .context("BIND 来源解析失败")?;
    // Even a wildcard only accepts a loopback client. A domain is resolved
    // once, so DNS changes between the two replies cannot change the peer.
    let expected_ip = candidates
        .into_iter()
        .map(|addr| addr.ip().to_canonical())
        .find(|ip| {
            (ip.is_loopback() || ip.is_unspecified())
                && (ip.is_ipv4() || matches!(expected.version, Version::V5))
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "BIND 仅接受回环地址"))?;
    let local = match expected_ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    };
    let listener = TcpListener::bind((local, 0))
        .await
        .context("无法分配本机 BIND 端口")?;
    Ok((listener, expected_ip))
}

async fn accept(
    listener: TcpListener,
    client: &TcpStream,
) -> io::Result<Option<(TcpStream, SocketAddr)>> {
    let incoming = timeout(WAIT, listener.accept());
    tokio::pin!(incoming);
    let mut byte = [0u8];
    tokio::select! {
        biased;
        // Leave early application bytes in place for the traffic meter.
        count = client.peek(&mut byte) => {
            if count? == 0 {
                return Ok(None);
            }
            incoming.await
        }
        result = &mut incoming => result,
    }
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "BIND 等待回连超过 60 秒"))?
    .map(Some)
}

pub(super) async fn serve(
    mut client: TcpStream,
    mut state: State,
    expected: Destination,
    mut traffic: Traffic,
    stop: watch::Receiver<bool>,
    pending: PendingBinds,
) -> anyhow::Result<()> {
    let version = expected.version;
    state.dns = state.dns.detached();
    let (listener, ip) = match prepare(&state, &expected).await {
        Ok(ready) => ready,
        Err(e) => {
            let code = match e.downcast_ref::<io::Error>().map(io::Error::kind) {
                Some(io::ErrorKind::PermissionDenied) => Code::Forbidden,
                Some(io::ErrorKind::NotFound) => Code::Host,
                _ => Code::Failure,
            };
            version.reply(&mut client, code, None).await?;
            return Err(e);
        }
    };
    let bound = listener.local_addr()?;
    pending
        .0
        .lock()
        .insert(bound, SocketAddr::new(ip, expected.port));
    let waiting = Waiting { pending, bound };
    version
        .reply(&mut client, Code::Success, Some(bound))
        .await?;
    let accepted = accept(listener, &client).await;
    drop(waiting);
    let (incoming, peer) = match accepted {
        Ok(Some(pair)) => pair,
        Ok(None) => return Ok(()),
        Err(e) => {
            version.reply(&mut client, Code::Failure, None).await?;
            return Err(e.into());
        }
    };
    if !peer.ip().is_loopback()
        || (!ip.is_unspecified() && peer.ip() != ip)
        || (expected.port != 0 && peer.port() != expected.port)
    {
        version
            .reply(&mut client, Code::Forbidden, Some(peer))
            .await?;
        bail!("BIND 回连来源与请求不符");
    }
    version
        .reply(&mut client, Code::Success, Some(peer))
        .await?;
    let host = if ip.is_unspecified() {
        peer.ip().to_string()
    } else {
        expected.host
    };
    let route = Route::new(Protocol::Tcp, "0", &host, &peer.port().to_string())
        .map_err(anyhow::Error::msg)?;
    traffic
        .record(
            &state,
            &route,
            client.peer_addr()?,
            &format!("{} BIND · 监听 {bound} · 回连 {peer}", version.name()),
        )
        .await;
    Meter::new(client, traffic, stop).relay(incoming).await
}
