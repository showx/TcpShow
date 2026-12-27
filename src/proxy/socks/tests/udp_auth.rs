use super::*;
use tokio::net::UdpSocket;

const NAME: &str = "本机测试";
const PASS: &str = "仅作测试";

fn options(login: bool) -> Config {
    Config::new("0", None, None)
        .unwrap()
        .options(false, Some("0"), login.then_some((NAME, PASS)))
        .unwrap()
}

fn credentials(name: &str, pass: &str) -> Vec<u8> {
    let mut data = vec![1, name.len() as u8];
    data.extend_from_slice(name.as_bytes());
    data.push(pass.len() as u8);
    data.extend_from_slice(pass.as_bytes());
    data
}

async fn login(local: SocketAddr, name: &str, pass: &str, status: u8) -> TcpStream {
    let mut client = TcpStream::connect(local).await.unwrap();
    client.write_all(&[5, 2, 0, 2]).await.unwrap();
    let mut response = [0; 2];
    client.read_exact(&mut response).await.unwrap();
    assert_eq!(response, [5, 2]);
    client.write_all(&credentials(name, pass)).await.unwrap();
    client.read_exact(&mut response).await.unwrap();
    assert_eq!(response, [1, status]);
    client
}

fn packet(addr: SocketAddr, body: &[u8]) -> Vec<u8> {
    let mut buf = vec![0, 0, 0];
    handshake::append_address(&mut buf, addr);
    buf.extend_from_slice(body);
    buf
}

fn domain(port: u16, body: &[u8]) -> Vec<u8> {
    let mut buf = b"\0\0\0\x03\x08app.test".to_vec();
    buf.extend(port.to_be_bytes());
    buf.extend_from_slice(body);
    buf
}

async fn associate(client: &mut TcpStream, peer: SocketAddr, code: u8) -> SocketAddr {
    let mut bytes = vec![5, 3, 0];
    handshake::append_address(&mut bytes, peer);
    client.write_all(&bytes).await.unwrap();
    let mut response = [0; 10];
    client.read_exact(&mut response).await.unwrap();
    assert_eq!(&response[..4], &[5, code, 0, 1]);
    let port = u16::from_be_bytes([response[8], response[9]]);
    if code == 0 {
        assert_eq!(&response[4..8], &[127, 0, 0, 1]);
        assert_ne!(port, 0);
    }
    (Ipv4Addr::LOCALHOST, port).into()
}

async fn receive(socket: &UdpSocket) -> (Vec<u8>, SocketAddr) {
    let mut buf = vec![0; 65536];
    let (n, peer) = socket.recv_from(&mut buf).await.unwrap();
    buf.truncate(n);
    (buf, peer)
}

async fn new_udp() -> UdpSocket {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

#[test]
fn lengths_count_utf8_bytes_and_match_login_limits() {
    let cfg = |u: &str, p: &str| {
        Config::new("0", None, None)
            .unwrap()
            .options(false, None, Some((u, p)))
            .is_ok()
    };
    assert!(!cfg("", PASS));
    assert!(!cfg(NAME, ""));
    assert!(cfg(&"中".repeat(85), &"a".repeat(255)));
    assert!(!cfg(&"中".repeat(86), PASS));
    assert!(!cfg(NAME, &"a".repeat(256)));
}

#[tokio::test]
async fn required_login_rejects_wrong_fields_and_anonymous_downgrade() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        let (listener, local) = start(&proxy, options(true)).await;
        for (request, expected) in [
            (vec![5, 1, 0], vec![5, 255]),
            (vec![4], vec![0, 91, 0, 0, 0, 0, 0, 0]),
            (vec![5, 1, 2, 2], vec![5, 2, 1, 1]),
        ] {
            let mut client = TcpStream::connect(local).await.unwrap();
            client.write_all(&request).await.unwrap();
            let mut buf = vec![];
            client.read_to_end(&mut buf).await.unwrap();
            assert_eq!(buf, expected);
        }
        for (user, pass) in [(NAME, "oops"), ("other", PASS), ("", PASS), (NAME, "")] {
            let mut client = login(local, user, pass, 1).await;
            assert!(client.read_u8().await.is_err());
        }
        wait(|| listener.status().connections == 0).await;
        let error = listener.status().error.unwrap();
        assert!(!error.contains(NAME) && !error.contains(PASS));
        assert_eq!(store.len(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn authenticated_connect_keeps_pipelined_body_outside_login() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        let (_listener, local) = start(&proxy, options(true)).await;
        let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut client = TcpStream::connect(local).await.unwrap();
        let mut bytes = vec![5, 2, 0, 2];
        bytes.extend(credentials(NAME, PASS));
        bytes.extend([5, 1, 0]);
        handshake::append_address(&mut bytes, origin.local_addr().unwrap());
        bytes.extend_from_slice(b"demo");
        client.write_all(&bytes).await.unwrap();
        let mut response = [0; 14];
        client.read_exact(&mut response).await.unwrap();
        assert_eq!(&response[..8], &[5, 2, 1, 0, 5, 0, 0, 1]);
        let mut peer = origin.accept().await.unwrap().0;
        let mut buf = [0; 4];
        peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"demo");
        let item = store.inspect(1, Clone::clone).unwrap();
        assert_eq!(item.req_body, b"demo");
        assert!(!item.capture.tools.contains(NAME));
        assert!(!item.capture.tools.contains(PASS));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn authenticated_udp_matches_dns_separates_targets_and_closes_with_control() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        override_loopback(&store);
        let (listener, local) = start(&proxy, options(true)).await;
        let mut control = login(local, NAME, PASS, 0).await;
        let relay = associate(&mut control, "0.0.0.0:0".parse().unwrap(), 0).await;
        let client = new_udp().await;
        let a = new_udp().await;
        let b = new_udp().await;
        let aa = a.local_addr().unwrap();
        let bb = b.local_addr().unwrap();
        let raw = vec![b'x'; 5000];
        client
            .send_to(&domain(aa.port(), &raw), relay)
            .await
            .unwrap();
        let (buf, from_a) = receive(&a).await;
        assert_eq!(buf, raw);
        client.send_to(&packet(bb, b"second"), relay).await.unwrap();
        let (buf, from_b) = receive(&b).await;
        assert_eq!(buf, b"second");
        assert_ne!(from_a, from_b);
        // Another UDP endpoint cannot inject a reply into the first flow.
        b.send_to(b"invalid", from_a).await.unwrap();
        b.send_to(b"reply-b", from_b).await.unwrap();
        assert_eq!(receive(&client).await, (packet(bb, b"reply-b"), relay));
        a.send_to(b"reply-a", from_a).await.unwrap();
        assert_eq!(receive(&client).await, (packet(aa, b"reply-a"), relay));
        let status = listener.status();
        assert_eq!(status.connections, 1);
        assert_eq!((status.sent, status.received), (5006, 14));
        drop(control);
        wait(|| listener.status().connections == 0).await;
        assert!(UdpSocket::bind(relay).await.is_ok());
        assert_eq!(store.filtered("scheme:udp").len(), 2);
        let first = store.inspect(1, Clone::clone).unwrap();
        assert!(first.capture.tools.contains("SOCKS5 UDP"));
        assert!(first.capture.tools.contains("app.test → 127.0.0.1"));
        assert!(first.duration.is_some() && first.req_truncated);
        assert_eq!(first.req_body.len(), 4096);
        assert_eq!(first.resp_display, "reply-a");
        assert_eq!(
            store.inspect(2, |s| s.resp_display.clone()).as_deref(),
            Some("reply-b")
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn udp_rejects_unrelated_sources_orphan_fragments_and_invalid_headers_and_stops() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        let (listener, local) = start(&proxy, options(false)).await;
        let hello = || async {
            let mut c = TcpStream::connect(local).await.unwrap();
            c.write_all(&[5, 1, 0]).await.unwrap();
            assert_eq!(c.read_u16().await.unwrap(), 0x0500);
            c
        };
        let mut bad = hello().await;
        associate(&mut bad, "192.0.2.1:10".parse().unwrap(), 2).await;
        let client = new_udp().await;
        let origin = new_udp().await;
        let destination = origin.local_addr().unwrap();
        let mut tcp = hello().await;
        let relay = associate(&mut tcp, client.local_addr().unwrap(), 0).await;
        let attacker = new_udp().await;
        let original = packet(destination, b"bad");
        attacker.send_to(&original, relay).await.unwrap();
        for index in 0..4 {
            let mut data = original.clone();
            data[index] = 0xff;
            client.send_to(&data, relay).await.unwrap();
        }
        for end in 0..10 {
            client.send_to(&original[..end], relay).await.unwrap();
        }
        client
            .send_to(&packet(destination, b"ok"), relay)
            .await
            .unwrap();
        assert_eq!(receive(&origin).await.0, b"ok");
        assert_eq!(store.len(), 1);
        listener.stop();
        wait(|| listener.status().stopped).await;
        assert!(tcp.read_u8().await.is_err());
        wait(|| std::net::UdpSocket::bind(relay).is_ok()).await;
        wait(|| store.inspect(1, |s| s.duration.is_some()) == Some(true)).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn udp_handles_ipv6_destinations_and_drops_unsolicited_datagrams() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        let (_listener, local) = start(&proxy, options(false)).await;
        store.set_recording(false);
        let mut control = TcpStream::connect(local).await.unwrap();
        control.write_all(&[5, 1, 0]).await.unwrap();
        assert_eq!(control.read_u16().await.unwrap(), 0x0500);
        let relay = associate(&mut control, "[::]:0".parse().unwrap(), 0).await;
        let origin = UdpSocket::bind("[::1]:0").await.unwrap();
        let target = origin.local_addr().unwrap();
        let client = new_udp().await;
        let wrong = new_udp().await;
        client.send_to(&packet(target, b"hi"), relay).await.unwrap();
        let (data, from) = receive(&origin).await;
        assert_eq!(data, b"hi");
        wrong
            .send_to(&packet(target, b"wrong"), relay)
            .await
            .unwrap();
        client
            .send_to(&packet(target, b"real"), relay)
            .await
            .unwrap();
        assert_eq!(receive(&origin).await.0, b"real");
        origin.send_to(b"v6", from).await.unwrap();
        assert_eq!(receive(&client).await, (packet(target, b"v6"), relay));
        assert_eq!(store.len(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn udp_self_loops_and_excess_targets_do_not_disrupt_existing_sessions() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        let (listener, local) = start(&proxy, options(false)).await;
        let mut control = TcpStream::connect(local).await.unwrap();
        control.write_all(&[5, 1, 0]).await.unwrap();
        assert_eq!(control.read_u16().await.unwrap(), 0x0500);
        let relay = associate(&mut control, "0.0.0.0:0".parse().unwrap(), 0).await;
        let client = new_udp().await;
        client
            .send_to(&packet(relay, b"loop"), relay)
            .await
            .unwrap();
        wait(|| store.inspect(1, |s| s.error.contains("中继端口")) == Some(true)).await;
        let mut targets = Vec::new();
        for _ in 0..16 {
            let target = new_udp().await;
            let address = target.local_addr().unwrap();
            client
                .send_to(&packet(address, b"hi"), relay)
                .await
                .unwrap();
            assert_eq!(receive(&target).await.0, b"hi");
            targets.push(target);
        }
        let extra = new_udp().await;
        client
            .send_to(&packet(extra.local_addr().unwrap(), b"full"), relay)
            .await
            .unwrap();
        wait(|| {
            listener
                .status()
                .error
                .is_some_and(|e| e.contains("16 个目标"))
        })
        .await;
        assert_eq!(store.len(), 17);
        client
            .send_to(&packet(targets[0].local_addr().unwrap(), b"active"), relay)
            .await
            .unwrap();
        assert_eq!(receive(&targets[0]).await.0, b"active");
    })
    .await
    .unwrap();
}

#[test]
fn reply_payload_size_keeps_room_for_ipv6_headers() {
    let valid = |size| {
        Config::new("0", None, None)
            .unwrap()
            .options(false, Some(size), None)
            .is_ok()
    };
    assert!(valid("0") && valid("1") && valid("1200") && valid("65485"));
    assert!(!valid("-1") && !valid("") && !valid("65486") && !valid("1k"));
}

#[tokio::test]
async fn udp_fragments_separate_hosts_preserve_auth_and_meter_complete_messages() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        override_loopback(&store);
        let cfg = Config::new("0", None, None)
            .unwrap()
            .options(false, Some("3"), Some((NAME, PASS)))
            .unwrap();
        let (listener, local) = start(&proxy, cfg).await;
        let mut control = login(local, NAME, PASS, 0).await;
        let relay = associate(&mut control, "0.0.0.0:0".parse().unwrap(), 0).await;
        let client = new_udp().await;
        let other = new_udp().await;
        let first = new_udp().await;
        let second = UdpSocket::bind("[::1]:0").await.unwrap();
        let a = first.local_addr().unwrap();
        let b = second.local_addr().unwrap();
        // An orphan final fragment cannot claim a wildcard association.
        let mut orphan = packet(b, b"unused");
        orphan[2] = 0x82;
        other.send_to(&orphan, relay).await.unwrap();
        for (source, mut buf, frag) in [
            (&client, domain(a.port(), b"abc"), 1),
            (&client, packet(b, b"def"), 1),
            (&other, packet(b, b"bad"), 0x82),
            (&client, domain(a.port(), b"-"), 2),
            (&client, packet(b, b"456"), 0x82),
            (&client, domain(a.port(), b"123"), 0x83),
        ] {
            buf[2] = frag;
            source.send_to(&buf, relay).await.unwrap();
        }
        let (data, from_a) = receive(&first).await;
        assert_eq!(data, b"abc-123");
        let (data, from_b) = receive(&second).await;
        assert_eq!(data, b"def456");
        first.send_to(b"ack", from_a).await.unwrap();
        assert_eq!(receive(&client).await, (packet(a, b"ack"), relay));
        second.send_to(b"0123456", from_b).await.unwrap();
        for (frag, body) in [(1, &b"012"[..]), (2, b"345"), (0x83, b"6")] {
            let mut expected = packet(b, body);
            expected[2] = frag;
            assert_eq!(receive(&client).await, (expected, relay));
        }
        first.send_to(&[0; 382], from_a).await.unwrap();
        wait(|| listener.status().error.is_some_and(|e| e.contains("127"))).await;
        first.send_to(b"ok", from_a).await.unwrap();
        assert_eq!(receive(&client).await, (packet(a, b"ok"), relay));
        drop(control);
        wait(|| listener.status().connections == 0).await;
        assert_eq!(
            (listener.status().sent, listener.status().received),
            (13, 12)
        );
        assert_eq!(store.len(), 2);
        let bodies: Vec<_> = store
            .filtered("scheme:udp")
            .into_iter()
            .map(|row| {
                store
                    .inspect(row.id, |s| (s.req_display.clone(), s.resp_display.clone()))
                    .unwrap()
            })
            .collect();
        assert!(bodies.contains(&("abc-123".into(), "ackok".into())));
        assert!(bodies.contains(&("def456".into(), "0123456".into())));
    })
    .await
    .unwrap();
}
