use super::*;
use std::net::Ipv6Addr;
use tokio::net::TcpSocket;

fn enable() -> Config {
    Config::new("0", None, None)
        .unwrap()
        .options(true, None, None)
        .unwrap()
}

async fn bind5(local: SocketAddr, expected: SocketAddr) -> TcpStream {
    let mut client = TcpStream::connect(local).await.unwrap();
    let mut request = vec![5, 1, 0, 5, 2, 0];
    handshake::append_address(&mut request, expected);
    client.write_all(&request).await.unwrap();
    assert_eq!(client.read_u16().await.unwrap(), 0x0500);
    client
}

async fn reply(client: &mut TcpStream, expected: u8) -> SocketAddr {
    let mut header = [0; 4];
    client.read_exact(&mut header).await.unwrap();
    assert_eq!(&header[..3], &[5, expected, 0]);
    let ip = match header[3] {
        1 => IpAddr::V4(Ipv4Addr::from(client.read_u32().await.unwrap())),
        4 => IpAddr::V6(Ipv6Addr::from(client.read_u128().await.unwrap())),
        _ => panic!("invalid return address"),
    };
    SocketAddr::new(ip, client.read_u16().await.unwrap())
}

#[tokio::test]
async fn authenticated_bind_checks_domain_and_port_and_only_meters_payload() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        override_loopback(&store);
        let cfg = Config::new("0", Some("1-65535"), None)
            .unwrap()
            .options(true, None, Some(("u", "p")))
            .unwrap();
        let (listener, local, waiting) = start_with_pending(&proxy, cfg).await;
        let server = TcpSocket::new_v4().unwrap();
        server.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let expected = server.local_addr().unwrap();
        let mut request = b"\x05\x01\x02\x01\x01u\x01p\x05\x02\0\x03\x08app.test".to_vec();
        request.extend(expected.port().to_be_bytes());
        request.extend(b"hello");
        let mut client = TcpStream::connect(local).await.unwrap();
        client.write_all(&request).await.unwrap();
        assert_eq!(client.read_u32().await.unwrap(), 0x05020100);
        let bound = reply(&mut client, 0).await;
        assert_eq!(bound.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(bound.port(), local.port());
        assert_ne!(bound.port(), 0);
        assert_eq!(waiting.rows(), [(bound, expected)]);
        let mut remote = server.connect(bound).await.unwrap();
        assert_eq!(reply(&mut client, 0).await, expected);
        assert!(waiting.rows().is_empty());
        assert!(TcpStream::connect(bound).await.is_err());
        client.shutdown().await.unwrap();
        let mut data = Vec::new();
        remote.read_to_end(&mut data).await.unwrap();
        assert_eq!(&data, b"hello");
        remote.write_all(b"ok").await.unwrap();
        remote.shutdown().await.unwrap();
        data.clear();
        client.read_to_end(&mut data).await.unwrap();
        assert_eq!(&data, b"ok");
        wait(|| store.inspect(1, |s| s.duration.is_some()) == Some(true)).await;
        let item = store.inspect(1, Clone::clone).unwrap();
        assert!(item.capture.tools.contains("SOCKS5 BIND"));
        assert_eq!(item.host, format!("app.test:{}", expected.port()));
        assert_eq!((item.req_size, item.resp_size), (5, 2));
        assert_eq!((listener.status().sent, listener.status().received), (5, 2));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn disabled_bind_and_unexpected_peers_are_rejected_without_data() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        let (_disabled, disabled) = start(&proxy, Config::new("0", None, None).unwrap()).await;
        let mut c = TcpStream::connect(disabled).await.unwrap();
        c.write_all(&[5, 1, 0, 5, 2, 0, 1]).await.unwrap();
        assert_eq!(c.read_u16().await.unwrap(), 0x0500);
        reply(&mut c, 7).await;
        let (listener, local) = start(&proxy, enable()).await;
        let mut external = bind5(local, "192.0.2.1:0".parse().unwrap()).await;
        reply(&mut external, 2).await;
        let mut control = bind5(local, (Ipv4Addr::LOCALHOST, 1).into()).await;
        let bound = reply(&mut control, 0).await;
        let mut remote = TcpStream::connect(bound).await.unwrap();
        assert_eq!(reply(&mut control, 2).await, remote.local_addr().unwrap());
        assert!(remote.read_u8().await.is_err());
        assert!(control.read_u8().await.is_err());
        wait(|| listener.status().connections == 0).await;
        assert_eq!(store.len(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn bind_ipv6_wildcard_and_pending_listener_cleanup() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        store.set_recording(false);
        let (listener, local, waiting) = start_with_pending(&proxy, enable()).await;
        let mut client = bind5(local, (Ipv6Addr::UNSPECIFIED, 0).into()).await;
        let bound = reply(&mut client, 0).await;
        assert_eq!(bound.ip(), Ipv6Addr::LOCALHOST);
        let mut remote = TcpStream::connect(bound).await.unwrap();
        assert_eq!(reply(&mut client, 0).await, remote.local_addr().unwrap());
        remote.write_all(b"one").await.unwrap();
        let mut bytes = [0; 3];
        client.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"one");
        drop(remote);
        drop(client);
        let mut pending = bind5(local, (Ipv4Addr::UNSPECIFIED, 0).into()).await;
        let pending_addr = reply(&mut pending, 0).await;
        drop(pending);
        wait(|| listener.status().connections == 0).await;
        assert!(waiting.rows().is_empty());
        assert!(TcpStream::connect(pending_addr).await.is_err());
        let mut pending = bind5(local, (Ipv4Addr::UNSPECIFIED, 0).into()).await;
        let pending_addr = reply(&mut pending, 0).await;
        listener.stop();
        wait(|| listener.status().stopped).await;
        assert!(waiting.rows().is_empty());
        assert!(TcpStream::connect(pending_addr).await.is_err());
        assert!(pending.read_u8().await.is_err());
        assert_eq!(store.len(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn bind4_and_4a_return_tcp_addresses_twice() {
    timeout(Duration::from_secs(8), async {
        let (proxy, store, _dir) = start_proxy().await;
        override_loopback(&store);
        let (_listener, local) = start(&proxy, enable()).await;
        for dns in [false, true] {
            let mut req = vec![4, 2, 0, 0];
            req.extend(if dns { [0, 0, 0, 1] } else { [127, 0, 0, 1] });
            req.extend(b"user\0");
            if dns {
                req.extend(b"app.test\0");
            }
            let mut client = TcpStream::connect(local).await.unwrap();
            client.write_all(&req).await.unwrap();
            assert_eq!(client.read_u16().await.unwrap(), 90);
            let port = client.read_u16().await.unwrap();
            assert_eq!(client.read_u32().await.unwrap(), 0x7f000001);
            let mut remote = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            assert_eq!(client.read_u16().await.unwrap(), 90);
            assert_eq!(
                client.read_u16().await.unwrap(),
                remote.local_addr().unwrap().port()
            );
            assert_eq!(client.read_u32().await.unwrap(), 0x7f000001);
            client.write_all(b"z").await.unwrap();
            assert_eq!(remote.read_u8().await.unwrap(), b'z');
        }
        assert_eq!(store.filtered("scheme:tcp").len(), 2);
    })
    .await
    .unwrap();
}
