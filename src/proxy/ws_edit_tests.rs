//! Use real client and origin sockets. These helpers intentionally do not
//! reuse the proxy's frame encoder/decoder to verify masking and wire lengths.
use super::{tests::start_proxy, ProxyHandle, Store};
use crate::ws_edit::{Decision, EDIT_LIMIT};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

struct Endpoint {
    stream: TcpStream,
    client: bool,
}

impl Endpoint {
    async fn headers(&mut self) -> String {
        let mut data = Vec::new();
        while !data.ends_with(b"\r\n\r\n") {
            assert!(data.len() < 8192);
            data.push(self.stream.read_u8().await.unwrap());
        }
        String::from_utf8(data).unwrap()
    }

    async fn send(&mut self, first: u8, payload: &[u8]) {
        let mut frame = vec![first];
        let flag = if self.client { 128 } else { 0 };
        match payload.len() {
            n @ 0..=125 => frame.push(flag | n as u8),
            n @ 126..=65535 => {
                frame.push(flag | 126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                frame.push(flag | 127);
                frame.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        if self.client {
            let key = [5, 7, 11, 13];
            frame.extend_from_slice(&key);
            frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
        } else {
            frame.extend_from_slice(payload);
        }
        self.stream.write_all(&frame).await.unwrap();
    }

    async fn expect(&mut self, first: u8, payload: &[u8]) {
        assert_eq!(self.stream.read_u8().await.unwrap(), first);
        let head = self.stream.read_u8().await.unwrap();
        assert_eq!(head & 128 != 0, !self.client, "incorrect mask bit");
        let size = match head & 127 {
            126 => u64::from(self.stream.read_u16().await.unwrap()),
            127 => self.stream.read_u64().await.unwrap(),
            n => u64::from(n),
        };
        assert_eq!(size, payload.len() as u64);
        let mut key = [0; 4];
        if !self.client {
            self.stream.read_exact(&mut key).await.unwrap();
        }
        let mut bytes = vec![0; payload.len()];
        self.stream.read_exact(&mut bytes).await.unwrap();
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte ^= key[i % 4];
        }
        assert_eq!(bytes, payload);
    }
}

async fn connect() -> (ProxyHandle, Arc<Store>, Endpoint, Endpoint) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (proxy, store, _dir) = start_proxy().await;
    let mut client = Endpoint {
        stream: TcpStream::connect(proxy.addr()).await.unwrap(),
        client: true,
    };
    let request = format!("GET ws://{addr}/edit HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n");
    client.stream.write_all(request.as_bytes()).await.unwrap();
    let mut origin = Endpoint {
        stream: listener.accept().await.unwrap().0,
        client: false,
    };
    assert!(origin.headers().await.starts_with("GET /edit HTTP/1.1"));
    origin.stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n").await.unwrap();
    assert!(client.headers().await.starts_with("HTTP/1.1 101"));
    assert_eq!(store.ws.controls(1), Some([false, false]));
    (proxy, store, client, origin)
}

async fn paused(store: &Store, expected: &[u8]) -> u64 {
    loop {
        if let Some((id, bytes)) = store.ws.next_pending() {
            assert_eq!(bytes, expected);
            return id;
        }
        sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn edited_and_injected_messages_reach_both_peers_and_round_trip_through_archive() {
    timeout(Duration::from_secs(8), async {
        let (_proxy, store, mut client, mut origin) = connect().await;
        store.ws.set_enabled(1, true, true);
        store.ws.set_enabled(1, false, true);

        // A Chinese character straddles the two fragments. Editing is on a
        // complete UTF-8 message, never only the retained preview.
        let original = "原始消息".as_bytes();
        client.send(0x01, &original[..2]).await;
        client.send(0x80, &original[2..]).await;
        let id = paused(&store, original).await;
        // The reverse direction and control traffic still work while paused.
        origin.send(0x89, b"ping").await;
        client.expect(0x89, b"ping").await;
        let modified = "新值".repeat(25);
        store
            .ws
            .resolve(id, Decision::Replace(modified.as_bytes().to_vec()));
        origin.expect(0x81, modified.as_bytes()).await;

        origin.send(0x82, &[0xff, 0]).await;
        let id = paused(&store, &[0xff, 0]).await;
        store.ws.resolve(id, Decision::Replace(vec![0, 1, 0xfe]));
        client.expect(0x82, &[0, 1, 0xfe]).await;

        // Injected frames must bypass the active breakpoint on their leg.
        let to_server = store.ws.inject(1, true, 2, vec![0xfa, 0xfb]).unwrap();
        to_server.await.unwrap().unwrap();
        origin.expect(0x82, &[0xfa, 0xfb]).await;
        let to_client = store.ws.inject(1, false, 1, b"manual".to_vec()).unwrap();
        to_client.await.unwrap().unwrap();
        client.expect(0x81, b"manual").await;
        assert_eq!(store.ws.len(), 0);

        // Closing frames bypass breakpoints and release the live editor.
        client.send(0x88, &[3, 232]).await;
        origin.expect(0x88, &[3, 232]).await;
        origin.send(0x88, &[3, 232]).await;
        client.expect(0x88, &[3, 232]).await;
        origin.stream.shutdown().await.unwrap();
        client.stream.shutdown().await.unwrap();
        while store.ws.controls(1).is_some() || store.inspect(1, |s| s.duration.is_none()).unwrap()
        {
            sleep(Duration::from_millis(2)).await;
        }
        assert!(store.ws.inject(1, true, 1, vec![]).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ws-edits.tcpshow");
        assert_eq!(store.save_archive(&[1], &path).unwrap(), 1);
        let archive = Store::open_archive(&path).unwrap();
        assert!(archive.ws.controls(1).is_none());
        let detail = archive.detail(1).unwrap();
        assert!(detail.error.is_empty(), "{}", detail.error);
        let log = detail.websocket.unwrap();
        assert_eq!(log.total, 7);
        let edits: Vec<_> = log
            .frames
            .iter()
            .filter(|f| f.modified || f.injected)
            .map(|f| {
                assert!(f.fin && !f.truncated && !f.compressed);
                assert_ne!(f.modified, f.injected);
                (f.outbound, f.injected, f.opcode, f.preview.as_ref())
            })
            .collect();
        assert_eq!(
            edits,
            vec![
                (true, false, 1, modified.as_str()),
                (false, false, 2, "00 01 fe"),
                (true, true, 2, "fa fb"),
                (false, true, 1, "manual")
            ]
        );
    })
    .await
    .expect("waiting for WS edit, injection or shutdown");
}

#[tokio::test]
async fn dropping_data_does_not_drop_the_tunnel_and_clear_releases_inflight_data() {
    timeout(Duration::from_secs(8), async {
        let (_proxy, store, mut client, mut origin) = connect().await;
        store.ws.set_enabled(1, true, true);
        client.send(0x81, b"discard").await;
        store
            .ws
            .resolve(paused(&store, b"discard").await, Decision::Drop);
        client.send(0x01, b"keep").await;
        client.send(0x80, b" both").await;
        store
            .ws
            .resolve(paused(&store, b"keep both").await, Decision::Pass);
        // The dropped frame must not precede the unmodified fragments.
        origin.expect(0x01, b"keep").await;
        origin.expect(0x80, b" both").await;
        let large = vec![0xff; EDIT_LIMIT + 1];
        client.send(0x82, &large).await;
        origin.expect(0x82, &large).await;
        client.send(0x81, b"pending").await;
        paused(&store, b"pending").await;
        let frames = store.detail(1).unwrap().websocket.unwrap().frames;
        assert_eq!(frames.len(), 3);
        assert!(frames[2].truncated && frames[2].hex);
        store.clear();
        origin.expect(0x81, b"pending").await;
        assert_eq!(store.ws.len(), 0);
        assert!(store.ws.controls(1).is_none());
        client.send(0x81, b"still connected").await;
        origin.expect(0x81, b"still connected").await;
        origin.send(0x81, b"reply").await;
        client.expect(0x81, b"reply").await;
        assert_eq!(store.len(), 0);
    })
    .await
    .expect("pending data was not released in place");
}

#[tokio::test]
async fn injection_cannot_split_a_fragmented_data_message() {
    timeout(Duration::from_secs(8), async {
        let (_proxy, store, mut client, mut origin) = connect().await;
        origin.send(0x01, b"first").await;
        client.expect(0x01, b"first").await;
        let receipt = store.ws.inject(1, false, 1, b"after".to_vec()).unwrap();
        origin.send(0x80, b"second").await;
        client.expect(0x80, b"second").await;
        client.expect(0x81, b"after").await;
        receipt.await.unwrap().unwrap();
    })
    .await
    .expect("injection was not flushed after the last fragment");
}

#[tokio::test]
async fn pausing_capture_bypasses_edits_and_stopping_proxy_cancels_the_pending_editor() {
    timeout(Duration::from_secs(8), async {
        let (mut proxy, store, mut client, mut origin) = connect().await;
        store.ws.set_enabled(1, false, true);
        store.set_recording(false);
        origin.send(0x81, b"unrecorded").await;
        client.expect(0x81, b"unrecorded").await;
        store.set_recording(true);
        origin.send(0x81, b"paused").await;
        paused(&store, b"paused").await;
        assert_eq!(store.detail(1).unwrap().websocket.unwrap().total, 0);
        proxy.stop();
        assert_eq!(store.ws.len(), 0);
        assert!(store.ws.controls(1).is_none());
        assert!(store.ws.inject(1, false, 1, vec![]).is_err());
    })
    .await
    .expect("proxy must stop without waiting for the editor deadline");
}
