use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr};

use parking_lot::Mutex;

const MAX_PEERS: usize = 32;

#[derive(Clone, Debug)]
pub struct PhonePeer {
    local_ip: Ipv4Addr,
    pub ip: IpAddr,
    pub guide_seen: bool,
    pub cert_requested: bool,
    pub proxy_seen: bool,
    pub https_seen: bool,
    pub last_tls_error: Option<String>,
}

pub enum Event<'a> {
    Guide,
    Certificate,
    Proxy,
    Https,
    TlsFailed(&'a str),
}

#[derive(Clone, Copy)]
pub struct Connection {
    source: IpAddr,
    local_ip: Ipv4Addr,
    generation: u64,
}

#[derive(Default)]
struct Progress {
    generation: u64,
    devices: VecDeque<PhonePeer>,
}

#[derive(Default)]
pub struct Peers(Mutex<Progress>);

impl Peers {
    pub fn connection(&self, source: IpAddr, destination: IpAddr) -> Option<Connection> {
        let IpAddr::V4(local_ip) = destination.to_canonical() else {
            return None;
        };
        let generation = self.0.lock().generation;
        let source = remote_source(source, destination)?;
        Some(Connection {
            source,
            local_ip,
            generation,
        })
    }

    pub fn record(&self, connection: Option<Connection>, event: Event<'_>) {
        let Some(connection) = connection else { return };
        let mut progress = self.0.lock();
        if connection.generation != progress.generation {
            return;
        }
        let peers = &mut progress.devices;
        let mut peer = peers
            .iter()
            .position(|seen| seen.ip == connection.source && seen.local_ip == connection.local_ip)
            .and_then(|index| peers.remove(index))
            .unwrap_or(PhonePeer {
                local_ip: connection.local_ip,
                ip: connection.source,
                guide_seen: false,
                cert_requested: false,
                proxy_seen: false,
                https_seen: false,
                last_tls_error: None,
            });
        match event {
            Event::Guide => peer.guide_seen = true,
            Event::Certificate => peer.cert_requested = true,
            Event::Proxy => peer.proxy_seen = true,
            Event::Https => {
                peer.proxy_seen = true;
                peer.https_seen = true;
                peer.last_tls_error = None;
            }
            Event::TlsFailed(error) => {
                peer.proxy_seen = true;
                peer.last_tls_error = Some(error.chars().take(200).collect())
            }
        }
        peers.push_front(peer);
        peers.truncate(MAX_PEERS);
    }

    pub fn for_interface(&self, local_ip: Ipv4Addr) -> Vec<PhonePeer> {
        self.0
            .lock()
            .devices
            .iter()
            .filter(|peer| peer.local_ip == local_ip)
            .cloned()
            .collect()
    }

    pub fn reset(&self) {
        let mut progress = self.0.lock();
        progress.generation = progress.generation.wrapping_add(1);
        progress.devices.clear();
    }
}

// Source addresses come from the accepted socket, never from HTTP headers.
fn remote_source(source: IpAddr, destination: IpAddr) -> Option<IpAddr> {
    let ip = source.to_canonical();
    if ip.is_loopback() || ip.is_unspecified() || ip == destination.to_canonical() {
        return None;
    }
    let interfaces = if_addrs::get_if_addrs().ok()?;
    (!interfaces
        .iter()
        .any(|interface| interface.ip().to_canonical() == ip))
    .then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_all_local_interfaces_and_loopback_aliases() {
        let destination = "192.0.2.1".parse().unwrap();
        for source in ["127.0.0.2", "::ffff:127.0.0.1", "::1", "192.0.2.1"] {
            assert!(remote_source(source.parse().unwrap(), destination).is_none());
        }
        for interface in if_addrs::get_if_addrs().unwrap() {
            assert!(remote_source(interface.ip(), destination).is_none());
        }
    }

    #[test]
    fn separate_interfaces_and_ignore_connections_from_a_previous_generation() {
        let peers = Peers::default();
        let source = "192.0.2.10".parse().unwrap();
        let wifi: Ipv4Addr = "192.0.2.40".parse().unwrap();
        let ethernet: Ipv4Addr = "192.0.2.41".parse().unwrap();
        let first = peers.connection(source, wifi.into());
        let second = peers.connection(source, ethernet.into());
        peers.record(first, Event::Guide);
        peers.record(second, Event::Https);
        let seen = peers.for_interface(wifi);
        assert!(seen[0].guide_seen && !seen[0].https_seen);
        let seen = peers.for_interface(ethernet);
        assert!(seen[0].https_seen && !seen[0].guide_seen);

        peers.reset();
        peers.record(first, Event::TlsFailed("old handshake"));
        assert!(peers.for_interface(wifi).is_empty());
        let fresh = peers.connection(source, ethernet.into());
        peers.record(fresh, Event::Proxy);
        peers.record(second, Event::Https);
        let seen = peers.for_interface(ethernet);
        assert_eq!(seen.len(), 1);
        assert!(seen[0].proxy_seen && !seen[0].https_seen);
    }

    #[test]
    fn keeps_per_address_observations_bounded_and_recent() {
        let peers = Peers::default();
        let wifi: Ipv4Addr = "192.0.2.100".parse().unwrap();
        for suffix in 1..=MAX_PEERS + 2 {
            let ip = format!("192.0.2.{suffix}").parse().unwrap();
            peers.record(peers.connection(ip, wifi.into()), Event::Guide);
        }
        let ip = "192.0.2.3".parse().unwrap();
        peers.record(peers.connection(ip, wifi.into()), Event::Proxy);
        let seen = peers.for_interface(wifi);
        assert_eq!(seen.len(), MAX_PEERS);
        assert_eq!(seen[0].ip, ip);
        assert!(seen[0].guide_seen && seen[0].proxy_seen);
        assert!(seen[1..].iter().all(|p| p.guide_seen && !p.proxy_seen));
    }
}
