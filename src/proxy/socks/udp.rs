//! One local relay socket per SOCKS5 control connection. A connected socket
//! per destination restricts replies to a peer the client has contacted.
use super::*;
use handshake::{append_address, Version};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::net::Ipv6Addr;
use tokio::io::AsyncReadExt;
use tokio::net::UdpSocket;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

const PER_CLIENT: usize = 16;
const IDLE: Duration = Duration::from_secs(60);
const MAX_DATAGRAM: usize = 65507;
// Largest reply header is RSV + FRAG + ATYP + IPv6 + port.
pub(super) const MAX_FRAGMENT: usize = MAX_DATAGRAM - 22;
const REASSEMBLY: Duration = Duration::from_secs(5);
type Target = (String, u16);

#[derive(Clone)]
pub(super) struct Limits {
    // Avoid unbounded sockets, DNS work and packet buffers across associations.
    destinations: Arc<Semaphore>,
    series: Arc<Semaphore>,
    relays: Arc<Mutex<HashSet<u16>>>,
}

impl Limits {
    pub(super) fn new() -> Self {
        Self {
            destinations: Arc::new(Semaphore::new(MAX_CLIENTS)),
            series: Arc::new(Semaphore::new(MAX_CLIENTS)),
            relays: Default::default(),
        }
    }
}

struct Registration(Limits, u16);
impl Drop for Registration {
    fn drop(&mut self) {
        self.0.relays.lock().remove(&self.1);
    }
}

// Parse before fixing a wildcard association to the first sender's UDP port.
fn parse(data: &[u8]) -> Option<(Target, u8, &[u8])> {
    let [0, 0, frag, atyp, rest @ ..] = data else {
        return None;
    };
    let (host, rest) = match atyp {
        1 => {
            let (ip, rest) = rest.split_first_chunk::<4>()?;
            (Ipv4Addr::from(*ip).to_string(), rest)
        }
        4 => {
            let (ip, rest) = rest.split_first_chunk::<16>()?;
            (Ipv6Addr::from(*ip).to_string(), rest)
        }
        3 => {
            let (n, rest) = rest.split_first()?;
            let (name, rest) = rest.split_at_checked(*n as usize)?;
            (
                handshake::domain(name.to_vec()).ok()?.to_ascii_lowercase(),
                rest,
            )
        }
        _ => return None,
    };
    let (port, payload) = rest.split_first_chunk::<2>()?;
    let port = u16::from_be_bytes(*port);
    (port != 0).then_some(((host, port), *frag, payload))
}

struct Partial {
    _permit: OwnedSemaphorePermit,
    expires: Instant,
    next: u8,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Fragments(HashMap<Target, Partial>);

impl Fragments {
    // RFC 1928 has no message identifier. A gap, duplicate, restart, or a
    // standalone datagram invalidates the earlier sequence for this target.
    // The overall deadline cannot be extended by a slow sender.
    fn accept(
        &mut self,
        limits: &Limits,
        target: &Target,
        frag: u8,
        payload: &[u8],
        now: Instant,
    ) -> Result<Option<Vec<u8>>, ()> {
        let previous = self.0.remove(target);
        if frag == 0 {
            return Ok(Some(payload.to_vec()));
        }
        let last = frag & 128 != 0;
        let index = frag & 127;
        if index == 0 || (index == 127 && !last) {
            return Err(());
        }
        let mut series = if index == 1 {
            drop(previous);
            if self.0.len() >= PER_CLIENT {
                return Err(());
            }
            Partial {
                _permit: limits.series.clone().try_acquire_owned().map_err(|_| ())?,
                expires: now + REASSEMBLY,
                next: 1,
                bytes: Vec::new(),
            }
        } else {
            previous.ok_or(())?
        };
        if series.expires <= now
            || index != series.next
            || series.bytes.len() + payload.len() > MAX_DATAGRAM
        {
            return Err(());
        }
        series.bytes.extend_from_slice(payload);
        if last {
            return Ok(Some(series.bytes));
        }
        series.next += 1;
        self.0.insert(target.clone(), series);
        Ok(None)
    }
}

struct Relay {
    socket: UdpSocket,
    fragment_size: usize,
    // Prevent fragments of replies from different destinations interleaving.
    writing: tokio::sync::Mutex<()>,
}

impl Relay {
    async fn reply(&self, data: &[u8], header: usize, peer: SocketAddr) -> io::Result<bool> {
        let body = &data[header..];
        let chunk = self.fragment_size;
        let _guard = self.writing.lock().await;
        if chunk == 0 || body.len() <= chunk {
            if data.len() > MAX_DATAGRAM {
                return Ok(false);
            }
            self.socket.send_to(data, peer).await?;
        } else {
            let count = body.len().div_ceil(chunk);
            if count > 127 {
                return Ok(false);
            }
            let mut packet = Vec::with_capacity(header + chunk);
            packet.extend_from_slice(&data[..header]);
            for (i, part) in body.chunks(chunk).enumerate() {
                packet[2] = (i + 1) as u8 | if i + 1 == count { 128 } else { 0 };
                packet.truncate(header);
                packet.extend_from_slice(part);
                self.socket.send_to(&packet, peer).await?;
            }
        }
        Ok(true)
    }
}

pub(super) async fn associate(
    mut control: TcpStream,
    state: State,
    requested: Destination,
    traffic: Traffic,
    limits: Limits,
    fragment_size: usize,
) -> anyhow::Result<()> {
    // The ASSOCIATE destination is the expected endpoint of the local
    // client, not the destination of its packets. Never use it for replies.
    let ip = control.peer_addr()?.ip();
    let valid = requested.host.parse::<IpAddr>().map_or_else(
        |_| {
            requested
                .host
                .trim_end_matches('.')
                .eq_ignore_ascii_case("localhost")
        },
        |addr| addr.is_unspecified() || addr.to_canonical() == ip,
    );
    if !valid {
        Version::V5
            .reply(&mut control, Code::Forbidden, None)
            .await?;
        bail!("UDP 来源必须与 SOCKS5 控制连接一致");
    }
    let relay = match UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await {
        Ok(s) => s,
        Err(e) => {
            Version::V5.reply(&mut control, Code::Failure, None).await?;
            return Err(e.into());
        }
    };
    let bound = relay.local_addr()?;
    let relay = Arc::new(Relay {
        socket: relay,
        fragment_size,
        writing: Default::default(),
    });
    limits.relays.lock().insert(bound.port());
    let _registration = Registration(limits.clone(), bound.port());
    Version::V5
        .reply(&mut control, Code::Success, Some(bound))
        .await?;

    let mut source_port = requested.port;
    let mut tasks = JoinSet::new();
    let mut targets = HashMap::<Target, mpsc::Sender<Vec<u8>>>::new();
    let mut fragments = Fragments::default();
    let mut data = vec![0; 65536];
    loop {
        let deadline = fragments.0.values().map(|s| s.expires).min();
        let (n, peer) = tokio::select! {
            biased;
            // EOF, reset or unexpected control bytes all end this association.
            _ = control.read_u8() => {
                tasks.shutdown().await;
                return Ok(());
            }
            _ = tasks.join_next(), if !tasks.is_empty() => {
                targets.retain(|_, tx| !tx.is_closed());
                continue;
            }
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                let now = Instant::now();
                fragments.0.retain(|_, series| series.expires > now);
                continue;
            }
            packet = relay.socket.recv_from(&mut data) => packet?,
        };
        if peer.ip() != ip || (source_port != 0 && source_port != peer.port()) {
            continue;
        }
        let Some((key, frag, payload)) = parse(&data[..n]) else {
            continue;
        };
        let Ok(payload) = fragments.accept(&limits, &key, frag, payload, Instant::now()) else {
            continue;
        };
        source_port = peer.port();
        let Some(payload) = payload else { continue };
        if targets.get(&key).is_none_or(mpsc::Sender::is_closed) {
            if tasks.len() >= PER_CLIENT {
                traffic.stats.fail("单个 UDP 关联最多同时使用 16 个目标");
                continue;
            }
            let Ok(permit) = limits.destinations.clone().try_acquire_owned() else {
                traffic.stats.fail("SOCKS5 UDP 目标数量已达上限");
                continue;
            };
            let Ok(route) = Route::new(Protocol::Udp, "0", &key.0, &key.1.to_string()) else {
                continue;
            };
            let (tx, rx) = mpsc::channel(4);
            targets.insert(key.clone(), tx);
            let mut state = state.clone();
            state.dns = state.dns.detached();
            let mut flow = traffic.udp_destination();
            let relay = relay.clone();
            let limits = limits.clone();
            tasks.spawn(async move {
                let _permit = permit;
                flow.record(&state, &route, peer, "SOCKS5 UDP").await;
                let result = async {
                    let socket = connect(&state, &route, peer, &limits).await?;
                    forward(&relay, peer, socket, rx, &mut flow).await
                }
                .await;
                if let Err(e) = result {
                    flow.stats.fail(&e);
                    flow.fail(&e);
                }
            });
        }
        if targets[&key].try_send(payload).is_err() {
            traffic.stats.fail("SOCKS5 UDP 转发繁忙，已丢弃数据报");
        }
    }
}

async fn connect(
    state: &State,
    route: &Route,
    peer: SocketAddr,
    limits: &Limits,
) -> anyhow::Result<UdpSocket> {
    let host = route.target.host().unwrap().trim_matches(['[', ']']);
    let destinations = timeout(
        Duration::from_secs(10),
        destinations(state, host, route.remote_port),
    )
    .await
    .context("UDP 目标解析超时")??;
    let ip = destinations[0].ip().to_canonical();
    let dest = SocketAddr::new(ip, route.remote_port);
    ensure!(
        !ip.is_unspecified()
            && !ip.is_multicast()
            && !matches!(ip,IpAddr::V4(v) if v.is_broadcast()),
        "UDP 目标必须是单播地址"
    );
    ensure!(
        dest != peer && !(limits.relays.lock().contains(&dest.port()) && is_local(&dest)),
        "目标不能指向 SOCKS5 UDP 中继端口"
    );
    let bind = if dest.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).await?;
    socket.connect(dest).await.context("无法建立 UDP 转发")?;
    Ok(socket)
}

async fn forward(
    relay: &Relay,
    peer: SocketAddr,
    socket: UdpSocket,
    mut rx: mpsc::Receiver<Vec<u8>>,
    traffic: &mut Traffic,
) -> anyhow::Result<()> {
    let mut data = Vec::with_capacity(65536 + 22);
    data.extend([0, 0, 0]);
    append_address(&mut data, socket.peer_addr()?);
    let header = data.len();
    data.resize(header + 65536, 0);
    let mut contacted = false;
    loop {
        tokio::select! {
            packet = rx.recv() => {
                let Some(packet) = packet else { return Ok(()) };
                socket.send(&packet).await.context("UDP 发送失败")?;
                contacted = true;
                traffic.observe(true, &packet);
            }
            packet = socket.recv(&mut data[header..]), if contacted => {
                let size = header + packet.context("UDP 接收失败")?;
                if !relay.reply(&data[..size], header, peer).await.context("UDP 回传失败")? {
                    traffic.stats.fail("UDP 回包过大或分片超过 127 片，已丢弃");
                    continue;
                }
                traffic.observe(false,&data[header..size]);
            }
            _ = tokio::time::sleep(IDLE) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassembly_requires_a_complete_in_order_sequence_with_a_fixed_deadline() {
        let limits = Limits::new();
        let mut fragments = Fragments::default();
        let target = ("app.test".into(), 53);
        let start = Instant::now();
        let mut send = |frag, data: &[u8], ms| {
            fragments.accept(
                &limits,
                &target,
                frag,
                data,
                start + Duration::from_millis(ms),
            )
        };
        assert!(send(0x80, b"invalid", 0).is_err());
        assert!(send(0x82, b"orphan", 0).is_err());
        assert_eq!(send(1, b"first", 0), Ok(None));
        assert_eq!(send(2, b"second", 4999), Ok(None));
        assert!(send(0x83, b"late", 5000).is_err());
        assert_eq!(send(1, b"abc", 5000), Ok(None));
        assert!(send(0x83, b"gap", 5000).is_err());
        assert!(send(0x82, b"after gap", 5000).is_err());
        assert_eq!(send(1, b"abc", 5000), Ok(None));
        assert_eq!(send(2, b"def", 5000), Ok(None));
        assert_eq!(send(1, b"new ", 5001), Ok(None));
        assert_eq!(send(0x82, b"data", 5002), Ok(Some(b"new data".to_vec())));
        assert_eq!(send(1, b"abc", 5003), Ok(None));
        assert_eq!(send(0, b"single", 5004), Ok(Some(b"single".to_vec())));
        assert!(send(0x82, b"old", 5005).is_err());
        assert_eq!(send(0x81, b"", 5006), Ok(Some(vec![])));
        assert_eq!(send(1, &vec![0; MAX_DATAGRAM - 1], 5007), Ok(None));
        assert!(send(0x82, b"xx", 5007).is_err());
        for i in 1..127 {
            assert_eq!(send(i, b"x", 5008), Ok(None));
        }
        assert_eq!(send(0xff, b"x", 5009), Ok(Some(vec![b'x'; 127])));
        assert_eq!(limits.series.available_permits(), MAX_CLIENTS);
    }

    #[test]
    fn reassembly_queues_are_bounded_and_cancelled_with_association() {
        let limits = Limits::new();
        let mut fragments = Fragments::default();
        let now = Instant::now();
        for i in 0..PER_CLIENT {
            let target = ("app.test".into(), 50 + i as u16);
            assert_eq!(fragments.accept(&limits, &target, 1, b"a", now), Ok(None));
        }
        let extra = ("app.test".into(), 8080);
        assert!(fragments.accept(&limits, &extra, 1, b"b", now).is_err());
        assert_eq!(limits.series.available_permits(), MAX_CLIENTS - PER_CLIENT);
        let first = ("app.test".into(), 50);
        assert_eq!(
            fragments.accept(&limits, &first, 0x82, b"c", now),
            Ok(Some(b"ac".to_vec()))
        );
        assert_eq!(fragments.accept(&limits, &extra, 1, b"b", now), Ok(None));
        drop(fragments);
        assert_eq!(limits.series.available_permits(), MAX_CLIENTS);
    }
}
