//! Exercise the actual bound SOCKS port, using disposable localhost peers.
use super::super::tests::{spawn_origin, start_proxy, test_acceptor};
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::sleep;

async fn wait(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready() {
            sleep(Duration::from_millis(8)).await;
        }
    })
    .await
    .unwrap()
}

async fn start(proxy: &ProxyHandle, cfg: Config) -> (Active, SocketAddr) {
    let (listener, addr, _) = start_with_pending(proxy, cfg).await;
    (listener, addr)
}

async fn start_with_pending(
    proxy: &ProxyHandle,
    cfg: Config,
) -> (Active, SocketAddr, PendingBinds) {
    let (listener, pending) = proxy.socks.start(cfg);
    wait(|| listener.listening() || listener.status().stopped).await;
    assert!(listener.listening(), "{:?}", listener.status().error);
    let addr = (Ipv4Addr::LOCALHOST, listener.status().port).into();
    (listener, addr, pending)
}

async fn v5(local: SocketAddr, host: &str, port: u16, code: u8) -> TcpStream {
    let mut client = TcpStream::connect(local).await.unwrap();
    let mut req = vec![5, 2, 2, 0, 5, 1, 0];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            req.push(1);
            req.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            req.push(4);
            req.extend(ip.octets());
        }
        Err(_) => {
            req.push(3);
            req.push(host.len() as u8);
            req.extend(host.as_bytes());
        }
    }
    req.extend(port.to_be_bytes());
    client.write_all(&req).await.unwrap();
    let mut head = [0; 6];
    client.read_exact(&mut head).await.unwrap();
    assert_eq!(&head[..5], &[5, 0, 5, code, 0]);
    let mut tail = vec![0; if head[5] == 4 { 18 } else { 6 }];
    client.read_exact(&mut tail).await.unwrap();
    if code == 0 {
        assert_ne!(&tail[tail.len() - 2..], &[0, 0]);
    }
    client
}

fn override_loopback(store: &Store) {
    use crate::dns::{Entry, Table};
    let mut entry = Entry::new("app.test");
    entry.ip = "127.0.0.1".into();
    store.dns.replace(Table::compile(&[entry]).unwrap());
}

#[test]
fn distinct_ranges_and_listener_validation() {
    let cfg = Config::new("0", Some("80，8080 - 8089"), Some("443, 8443")).unwrap();
    for (port, want) in [
        (80, Protocol::Http),
        (8089, Protocol::Http),
        (443, Protocol::Https),
        (8443, Protocol::Https),
        (8079, Protocol::Tcp),
        (8090, Protocol::Tcp),
    ] {
        assert!(cfg.protocol(port) == want);
    }
    for bad in ["", "0", "80-", "9-3", "80,,90", "65536"] {
        assert!(Config::new("1080", Some(bad), None).is_err());
    }
    assert!(Config::new("65536", None, None).is_err());
    assert!(Config::new("1080", Some("80-90"), Some("90-100")).is_err());
    assert!(Config::new("0", None, None).unwrap().protocol(443) == Protocol::Tcp);
}

#[tokio::test]
async fn tcp_records_only_payload_and_preserves_half_close_and_dns() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        override_loopback(&store);
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = origin.local_addr().unwrap().port();
        let (listener, local) = start(&proxy, Config::new("0", None, None).unwrap()).await;
        let mut client = v5(local, "app.test", port, 0).await;
        let mut server = origin.accept().await.unwrap().0;
        let data = vec![0x55; 5001];
        client.write_all(&data).await.unwrap();
        client.shutdown().await.unwrap();
        let mut got = Vec::new();
        server.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, data);
        server.write_all(b"reply").await.unwrap();
        server.shutdown().await.unwrap();
        got.clear();
        client.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"reply");
        wait(|| {
            listener.status().connections == 0
                && store.inspect(1, |s| s.duration.is_some()) == Some(true)
        })
        .await;
        let status = listener.status();
        assert_eq!((status.sent, status.received), (5001, 5));
        let item = store.inspect(1, Clone::clone).unwrap();
        assert!(item.is_stream() && item.req_truncated);
        assert_eq!(item.req_body.len(), 4096);
        assert_eq!(item.host, format!("app.test:{port}"));
        assert_eq!(item.resp_display, "reply");
        assert!(item.capture.tools.contains("SOCKS5"));
        assert!(item.capture.tools.contains("app.test → 127.0.0.1"));
        assert!(item.error.is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn socks4_and_4a_keep_pipelined_data_and_discard_user_fields() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        override_loopback(&store);
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = origin.local_addr().unwrap().port();
        let (_listener, local) = start(&proxy, Config::new("0", None, None).unwrap()).await;
        for dns in [false, true] {
            let mut client = TcpStream::connect(local).await.unwrap();
            let mut req = vec![4, 1];
            req.extend(port.to_be_bytes());
            req.extend(if dns { [0, 0, 0, 1] } else { [127, 0, 0, 1] });
            req.extend(b"user\0");
            if dns {
                req.extend(b"app.test\0");
            }
            req.extend(b"payload");
            client.write_all(&req).await.unwrap();
            let mut ack = [0; 8];
            client.read_exact(&mut ack).await.unwrap();
            assert_eq!(&ack[..2], &[0, 90]);
            let mut server = origin.accept().await.unwrap().0;
            let mut data = [0; 7];
            server.read_exact(&mut data).await.unwrap();
            assert_eq!(&data, b"payload");
            let id = if dns { 2 } else { 1 };
            let record = store.inspect(id, Clone::clone).unwrap();
            assert_eq!(record.req_body, b"payload");
            assert!(record
                .capture
                .tools
                .contains(if dns { "SOCKS4a" } else { "SOCKS4" }));
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn malformed_requests_unsupported_commands_and_loops_fail_closed() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        override_loopback(&store);
        let (_listener, local) = start(&proxy, Config::new("0", None, None).unwrap()).await;
        for (request, reply) in [
            (vec![5, 1, 2], vec![5, 255]),
            (
                vec![5, 1, 0, 5, 3, 0, 1],
                vec![5, 0, 5, 7, 0, 1, 0, 0, 0, 0, 0, 0],
            ),
            (
                vec![5, 1, 0, 5, 1, 0, 8],
                vec![5, 0, 5, 8, 0, 1, 0, 0, 0, 0, 0, 0],
            ),
            (vec![4, 2], vec![0, 91, 0, 0, 0, 0, 0, 0]),
        ] {
            let mut client = TcpStream::connect(local).await.unwrap();
            client.write_all(&request).await.unwrap();
            let mut received = vec![];
            client.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, reply);
        }
        assert_eq!(store.len(), 0);
        v5(local, "app.test", local.port(), 2).await;
        v5(
            local,
            "127.0.0.1",
            proxy.addr().parse::<SocketAddr>().unwrap().port(),
            2,
        )
        .await;
        v5(local, "::1", local.port(), 2).await;
        v5(local, "127.0.0.1", 0, 2).await;
        wait(|| store.filtered("error:true").len() == 3).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stopping_releases_port_and_terminates_active_connections() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        store.set_recording(false);
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (listener, local) = start(&proxy, Config::new("0", None, None).unwrap()).await;
        let mut client = v5(local, "127.0.0.1", origin.local_addr().unwrap().port(), 0).await;
        let mut server = origin.accept().await.unwrap().0;
        client.write_all(b"a").await.unwrap();
        assert_eq!(server.read_u8().await.unwrap(), b'a');
        assert_eq!(store.len(), 0);
        listener.stop();
        wait(|| listener.status().stopped).await;
        assert!(client.read_u8().await.is_err());
        assert!(server.read_u8().await.is_err());
        assert!(TcpStream::connect(local).await.is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn http_capture_uses_original_domain_and_records_decoded_request() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        override_loopback(&store);
        let origin = spawn_origin(None).await;
        let port = origin.parse::<Uri>().unwrap().port_u16().unwrap();
        let (_listener, local) = start(
            &proxy,
            Config::new("0", Some(&port.to_string()), None).unwrap(),
        )
        .await;
        let mut client = v5(local, "app.test", port, 0).await;
        client
            .write_all(
                format!(
                    "GET /ping?ok=1 HTTP/1.1\r\nHost: app.test:{port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.ends_with("pong"), "{reply}");
        let record = store.inspect(1, Clone::clone).unwrap();
        assert_eq!(record.status, 200);
        assert_eq!(record.url, format!("http://app.test:{port}/ping?ok=1"));
        assert!(record.capture.tools.contains("SOCKS5"));
        assert_eq!(record.resp_display, "pong");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn https_capture_validates_local_and_upstream_certificates() {
    timeout(Duration::from_secs(8), async {
        let (acceptor, cert) = test_acceptor();
        let origin = spawn_origin(Some(acceptor)).await;
        let port = origin.parse::<Uri>().unwrap().port_u16().unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let dir = tempfile::tempdir().unwrap();
        let ca = Arc::new(Ca::load_or_create_in(dir.path()).unwrap());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.cert_der().to_vec().into()).unwrap();
        let client_tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let store = Arc::new(Store::new());
        let proxy = ProxyHandle::start_with_tls(
            "127.0.0.1:0",
            Some(ca),
            store.clone(),
            tls,
            watch::channel(NetworkTools::default()).1,
            Default::default(),
        )
        .unwrap();
        let (_listener, local) = start(
            &proxy,
            Config::new("0", None, Some(&port.to_string())).unwrap(),
        )
        .await;
        let client = v5(local, "127.0.0.1", port, 0).await;
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(client_tls))
            .connect("127.0.0.1".try_into().unwrap(), client)
            .await
            .unwrap();
        tls.write_all(
            format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut reply = String::new();
        tls.read_to_string(&mut reply).await.unwrap();
        assert!(reply.ends_with("pong"), "{reply}");
        let record = store.inspect(1, Clone::clone).unwrap();
        assert_eq!(record.status, 200);
        assert_eq!(record.url, format!("{origin}/ping"));
        assert_eq!(record.resp_display, "pong");
    })
    .await
    .unwrap();
}

mod binding;
mod udp_auth;
