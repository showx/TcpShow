//! Resolve only the *client* end of an accepted local TCP socket. Cache per
//! connection, never by port alone (ports can be reused across connections).
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use http::Uri;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::{OnceCell, Semaphore};

use crate::rules::location::Location;
use crate::store::Store;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientProcess {
    pub pid: u32,
    pub name: String,
}

#[derive(Default)]
pub struct Settings {
    pub scope: RwLock<Option<Location>>,
    pub found: AtomicU64,
    pub missed: AtomicU64,
}

impl Settings {
    pub fn active(&self) -> bool {
        self.scope.read().is_some()
    }

    fn matches(&self, uri: &Uri) -> bool {
        self.scope.read().as_ref().is_some_and(|scope| {
            if uri.scheme_str() == Some("tcp") {
                // Raw TCP has neither an HTTP protocol nor a request path.
                matches!(scope.scheme.as_str(), "" | "*")
                    && matches!(scope.path.as_str(), "" | "*" | "/*")
                    && uri.authority().is_some_and(|a| {
                        Uri::builder()
                            .scheme("http")
                            .authority(a.clone())
                            .path_and_query("/")
                            .build()
                            .is_ok_and(|alias| scope.matches(&alias))
                    })
            } else {
                scope.matches(uri)
            }
        })
    }
}

#[derive(Clone, Default)]
pub struct Source {
    endpoints: Option<(SocketAddr, SocketAddr)>,
    cached: Arc<OnceCell<Option<ClientProcess>>>,
}

impl Source {
    pub fn new(peer: SocketAddr, local: SocketAddr) -> Self {
        Self {
            endpoints: Some((peer, local)),
            ..Default::default()
        }
    }

    pub async fn associate(
        &self,
        store: &Store,
        uri: &Uri,
        capture: &mut crate::store::CaptureMeta,
    ) {
        let fresh = self.cached.get().is_none();
        let began = std::time::Instant::now();
        capture.process = self.identify(store, uri).await;
        if fresh && self.cached.get().is_some() {
            capture.process_lookup = Some(began.elapsed());
        }
    }

    async fn identify(&self, store: &Store, uri: &Uri) -> Option<ClientProcess> {
        let (peer, local) = self.endpoints?;
        let settings = &store.processes;
        if !settings.matches(uri) {
            return None;
        }
        self.cached
            .get_or_init(|| async {
                if !peer.ip().is_loopback()
                    && peer.ip() != local.ip()
                    && !if_addrs::get_if_addrs()
                        .is_ok_and(|addrs| addrs.iter().any(|a| a.ip() == peer.ip()))
                {
                    return None;
                }
                let found = lookup(peer, local).await;
                let counter = if found.is_some() {
                    &settings.found
                } else {
                    &settings.missed
                };
                counter.fetch_add(1, Ordering::Relaxed);
                found
            })
            .await
            .clone()
    }
}

async fn lookup(peer: SocketAddr, local: SocketAddr) -> Option<ClientProcess> {
    // A slow or unavailable lsof must not hold up the proxy indefinitely.
    static SLOTS: Semaphore = Semaphore::const_new(4);
    tokio::time::timeout(Duration::from_millis(750), async {
        let _permit = SLOTS.acquire().await.ok()?;
        let executable = if cfg!(target_os = "macos") {
            "/usr/sbin/lsof"
        } else {
            "/usr/bin/lsof"
        };
        let output = tokio::process::Command::new(executable)
            .args([
                "-nP",
                "+c",
                "0",
                &format!("-iTCP:{}", peer.port()),
                "-sTCP:ESTABLISHED",
                "-Fpcn",
            ])
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        parse(&String::from_utf8_lossy(&output.stdout), peer, local)
    })
    .await
    .ok()
    .flatten()
}

fn parse(report: &str, peer: SocketAddr, local: SocketAddr) -> Option<ClientProcess> {
    let mut pid = None;
    let mut name = None;
    let pair = format!("n{peer}->{local}");
    for line in report.lines() {
        if let Some(id) = line.strip_prefix('p') {
            pid = id.parse::<u32>().ok().filter(|&n| n > 0);
            name = None;
        } else if let Some(cmd) = line.strip_prefix('c') {
            name = (!cmd.is_empty()).then_some(cmd);
        } else if line == pair {
            return Some(ClientProcess {
                pid: pid?,
                name: name?.chars().take(256).collect(),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_the_outgoing_socket_and_correct_target() {
        let report = "p10\ncProxy\nn127.0.0.1:8888->127.0.0.1:5000\np11\ncOther\nn127.0.0.1:5000->127.0.0.1:9999\np12\ncExample Browser\nn127.0.0.1:5000->127.0.0.1:8888";
        let client = parse(
            report,
            "127.0.0.1:5000".parse().unwrap(),
            "127.0.0.1:8888".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(client.pid, 12);
        assert_eq!(client.name, "Example Browser");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn local_connection_is_opt_in_scoped_and_cached() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let socket = tokio::net::TcpStream::connect(local).await.unwrap();
        let (accepted, peer) = listener.accept().await.unwrap();
        let store = Store::new();
        let source = Source::new(peer, local);
        let uri = "https://example.test/api".parse().unwrap();
        assert!(source.identify(&store, &uri).await.is_none());
        *store.processes.scope.write() = Some(Location::from_uri(&uri));
        assert!(source
            .identify(&store, &"https://example.test/no".parse().unwrap())
            .await
            .is_none());
        let mut meta = crate::store::CaptureMeta::new(http::Version::HTTP_11);
        source.associate(&store, &uri, &mut meta).await;
        let found = meta.process.unwrap();
        assert!(meta.process_lookup.unwrap() > Duration::ZERO);
        assert_eq!(found.pid, std::process::id());
        drop((accepted, socket));
        assert_eq!(source.identify(&store, &uri).await, Some(found));
        assert_eq!(store.processes.found.load(Ordering::Relaxed), 1);
        *store.processes.scope.write() = None;
        assert!(source.identify(&store, &uri).await.is_none());
    }
}
