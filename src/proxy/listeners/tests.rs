//! End-to-end tests with disposable loopback peers and a private test CA.
use super::super::tests::{spawn_origin, start_proxy, test_acceptor};
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::sleep;

fn config(protocol: Protocol, addr: SocketAddr) -> Config {
    Config::new(
        protocol,
        "0",
        &addr.ip().to_string(),
        &addr.port().to_string(),
    )
    .unwrap()
}

async fn wait(mut done: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !done() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

async fn start(proxy: &ProxyHandle, config: &Config) -> (Active, SocketAddr) {
    let active = proxy.listeners.start(config);
    wait(|| active.status().port != 0 || active.status().stopped).await;
    let status = active.status();
    assert!(!status.stopped, "{:?}", status.error);
    assert!(active.listening());
    (active, (Ipv4Addr::LOCALHOST, status.port).into())
}

async fn headers(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        assert!(buf.len() < 8192);
        buf.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8(buf).unwrap()
}

#[test]
fn validates_host_and_ports_and_rejects_tunnels() {
    for host in [
        "",
        "http://localhost",
        "localhost:80",
        "user@host",
        "a/b",
        "a?b",
    ] {
        assert!(Config::new(Protocol::Http, "0", host, "80").is_err());
    }
    assert!(Config::new(Protocol::Tcp, "65536", "localhost", "12").is_err());
    assert!(Config::new(Protocol::Udp, "1", "::1", "0").is_err());
    let config = Config::new(Protocol::Https, "0", "::1", "443").unwrap();
    assert_eq!(config.target.to_string(), "https://[::1]/");
    let mut req = Request::connect("localhost:80").body(()).unwrap();
    assert_eq!(
        retarget(&mut req, &config.target).unwrap_err().0,
        StatusCode::BAD_REQUEST
    );
    let mut req = Request::get("/ok").body(()).unwrap();
    retarget(&mut req, &config.target).unwrap();
    assert_eq!(
        retarget(&mut req, &config.target).unwrap_err().0,
        StatusCode::LOOP_DETECTED
    );
}

#[tokio::test]
async fn reverse_pins_authority_and_preserves_encoded_path_body_and_query() {
    timeout(Duration::from_secs(8), async {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = origin.local_addr().unwrap();
        let (proxy, store, _dir) = start_proxy().await;
        let (listener, local) = start(&proxy, &config(Protocol::Http, addr)).await;
        let mut client = TcpStream::connect(local).await.unwrap();
        client.write_all(b"POST http://wrong.invalid/a%2Fb?x=1&x=%26 HTTP/1.1\r\nHost: bad.invalid\r\nContent-Length: 3\r\nConnection: close\r\n\r\nraw").await.unwrap();
        let mut remote = origin.accept().await.unwrap().0;
        let request = headers(&mut remote).await;
        assert!(request.starts_with("POST /a%2Fb?x=1&x=%26 HTTP/1.1"), "{request}");
        assert!(request.to_lowercase().contains(&format!("host: {addr}\r\n")));
        let mut body = [0;3];
        remote.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"raw");
        remote.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nyes").await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.ends_with("yes"));
        wait(|| store.inspect(1, |s| s.duration.is_some()) == Some(true)).await;
        let detail = store.detail(1).unwrap();
        assert_eq!(detail.url, format!("http://{addr}/a%2Fb?x=1&x=%26"));
        assert_eq!(detail.req_body_full, "raw");
        assert_eq!(detail.resp_body_full, "yes");
        assert_eq!(listener.status().received, response.len() as u64);
    }).await.unwrap();
}

#[tokio::test]
async fn reverse_applies_block_list_to_target_before_opening_socket() {
    use crate::rules::{Action, Kind, Rule};
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = config(Protocol::Http, origin.local_addr().unwrap());
    let mut rules = crate::rules::Config::default();
    let group = rules.group_mut(Kind::Block);
    group.enabled = true;
    let mut rule = Rule::new(Kind::Block, Some(&cfg.target));
    rule.action = Action::Block;
    group.rules.push(rule);
    let runtime = crate::rules::Runtime::default();
    runtime.install(rules).unwrap();
    let store = Arc::new(Store::new());
    let proxy = ProxyHandle::start(
        "127.0.0.1:0",
        None,
        store.clone(),
        watch::channel(NetworkTools::default()).1,
        runtime,
    )
    .unwrap();
    let (_listener, local) = start(&proxy, &cfg).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    tokio::select! {
        _ = origin.accept() => panic!("被拦截的请求不应连接上游"),
        res = client.get(format!("http://{local}/")).send() => {
            assert_eq!(res.unwrap().status(), StatusCode::FORBIDDEN);
            assert_eq!(store.len(),1);
        }
    }
}

#[tokio::test]
async fn reverse_https_verifies_both_the_local_ca_and_the_upstream() {
    let (acceptor, cert) = test_acceptor();
    let origin = spawn_origin(Some(acceptor)).await;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let tls = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let dir = tempfile::tempdir().unwrap();
    let ca = Arc::new(Ca::load_or_create_in(dir.path()).unwrap());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .add_root_certificate(reqwest::Certificate::from_der(ca.cert_der()).unwrap())
        .build()
        .unwrap();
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
    let cfg = config(
        Protocol::Https,
        origin.strip_prefix("https://").unwrap().parse().unwrap(),
    );
    let (_listener, local) = start(&proxy, &cfg).await;
    let response = client
        .get(format!("https://{local}/ping"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.version(), http::Version::HTTP_2);
    assert_eq!(response.text().await.unwrap(), "pong");
    assert_eq!(store.detail(1).unwrap().url, format!("{origin}/ping"));
    assert_eq!(
        store.inspect(1, |s| s.capture.response_version),
        Some(Some(http::Version::HTTP_11))
    );
}

#[tokio::test]
async fn websocket_upgrade_is_captured_and_stops_with_listener() {
    timeout(Duration::from_secs(8), async {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = config(Protocol::Http, origin.local_addr().unwrap());
        let (proxy, store, _dir) = start_proxy().await;
        let (active, local) = start(&proxy, &cfg).await;
        let mut client = TcpStream::connect(local).await.unwrap();
        client.write_all(b"GET /ws HTTP/1.1\r\nHost: client.invalid\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").await.unwrap();
        let mut remote = origin.accept().await.unwrap().0;
        assert!(headers(&mut remote).await.starts_with("GET /ws HTTP/1.1"));
        remote.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n").await.unwrap();
        assert!(headers(&mut client).await.starts_with("HTTP/1.1 101"));
        remote.write_all(b"\x81\x02ok").await.unwrap();
        let mut frame = [0;4];
        client.read_exact(&mut frame).await.unwrap();
        assert_eq!(&frame, b"\x81\x02ok");
        assert_eq!(store.detail(1).unwrap().websocket.unwrap().total,1);
        active.stop();
        wait(|| active.status().stopped && store.ws.controls(1).is_none()).await;
        assert!(client.read_u8().await.is_err());
    }).await.unwrap();
}

#[tokio::test]
async fn tcp_half_close_preserves_full_reply_and_limits_both_previews() {
    timeout(Duration::from_secs(8), async {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = config(Protocol::Tcp, origin.local_addr().unwrap());
        let (proxy, store, _dir) = start_proxy().await;
        let (active, local) = start(&proxy, &cfg).await;
        let mut client = TcpStream::connect(local).await.unwrap();
        let payload = vec![b'x'; 19876];
        client.write_all(&payload).await.unwrap();
        client.shutdown().await.unwrap();
        let mut remote = origin.accept().await.unwrap().0;
        let mut received = Vec::new();
        remote.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, payload);
        remote.write_all(&received).await.unwrap();
        remote.shutdown().await.unwrap();
        let mut echoed = Vec::new();
        client.read_to_end(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
        wait(|| store.inspect(1, |s| s.duration.is_some()) == Some(true)).await;
        let s = store.inspect(1, Session::clone).unwrap();
        assert_eq!(s.url, cfg.target.to_string());
        assert_eq!(s.method, "TCP");
        assert_eq!(s.req_size, payload.len() as u64);
        assert_eq!(s.resp_size, s.req_size);
        assert_eq!(s.req_body.len(), 4096);
        assert_eq!(s.resp_display.len(), 4096);
        assert!(s.req_truncated && s.resp_truncated && s.error.is_empty());
        assert_eq!(active.status().sent, s.req_size);
        assert_eq!(active.status().received, s.resp_size);
        let path = _dir.path().join("tcp.tcpshow");
        store.save_archive(&[s.id], &path).unwrap();
        let archived = Store::open_archive(&path).unwrap();
        let detail = archived.detail(s.id).unwrap();
        assert!(detail.stream && !detail.editable);
        assert_eq!(detail.resp_body_full, s.resp_display);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn udp_keeps_clients_separate_and_preserves_unsolicited_replies() {
    timeout(Duration::from_secs(8), async {
        let origin = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let cfg = config(Protocol::Udp, origin.local_addr().unwrap());
        let (proxy, store, _dir) = start_proxy().await;
        let (active, local) = start(&proxy, &cfg).await;
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut buf = [0; 16];
        a.send_to(b"a", local).await.unwrap();
        let (_, one) = origin.recv_from(&mut buf).await.unwrap();
        b.send_to(b"b", local).await.unwrap();
        let (_, two) = origin.recv_from(&mut buf).await.unwrap();
        assert_ne!(one, two);
        origin.send_to(b"two", two).await.unwrap();
        origin.send_to(b"one", one).await.unwrap();
        origin.send_to(b"push", one).await.unwrap();
        for (client, expected) in [(&a, "one"), (&a, "push"), (&b, "two")] {
            let (n, src) = client.recv_from(&mut buf).await.unwrap();
            assert_eq!(src, local);
            assert_eq!(&buf[..n], expected.as_bytes());
        }
        assert_eq!(active.status().connections, 2);
        wait(|| {
            store
                .detail(1)
                .is_some_and(|s| s.resp_body_full == "onepush")
        })
        .await;
        active.stop();
        wait(|| {
            active.status().stopped
                && active.status().connections == 0
                && store.filtered("").iter().all(|s| s.duration.is_some())
        })
        .await;
        assert_eq!(store.len(), 2);
        assert_eq!(store.detail(1).unwrap().resp_body_full, "onepush");
        assert_eq!(store.detail(2).unwrap().resp_body_full, "two");
        assert_eq!(active.status().received, 10);
        let _rebound = UdpSocket::bind(local).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_loops_bind_conflicts_and_releases_ports_on_proxy_shutdown() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = config(Protocol::Tcp, origin.local_addr().unwrap());
    let (mut proxy, store, _dir) = start_proxy().await;
    let (active, local) = start(&proxy, &cfg).await;
    let mut conflict = cfg.clone();
    conflict.local_port = local.port();
    let duplicate = proxy.listeners.start(&conflict);
    wait(|| duplicate.status().stopped).await;
    assert!(duplicate.status().error.unwrap().contains("监听"));
    let looped = proxy
        .listeners
        .start(&config(Protocol::Http, proxy.addr().parse().unwrap()));
    wait(|| looped.status().stopped).await;
    assert!(looped.status().error.unwrap().contains("主代理"));
    let routes = Routes::default();
    let _guard = Route::reserve(routes.clone(), true, 5000, 6000).unwrap();
    assert!(Route::reserve(routes.clone(), true, 6000, 5000).is_err());
    assert!(Route::reserve(routes, false, 6000, 6000).is_err());
    active.stop();
    assert!(!active.listening());
    wait(|| active.status().stopped).await;
    let (restarted, local) = start(&proxy, &conflict).await;
    store.set_recording(false);
    let mut client = TcpStream::connect(local).await.unwrap();
    let _remote = timeout(Duration::from_secs(5), origin.accept())
        .await
        .unwrap()
        .unwrap();
    proxy.stop();
    assert!(restarted.status().stopped);
    assert!(timeout(Duration::from_secs(5), client.read_u8())
        .await
        .unwrap()
        .is_err());
    assert_eq!(store.len(), 0);
    let _rebound = TcpListener::bind(local).await.unwrap();
}
