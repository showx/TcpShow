use super::*;
use crate::proxy::tests::{client_for, start_proxy};
use crate::store::{Store, WebSocketLog};
use flate2::{Compress, Compression, FlushCompress};
use tokio::net::{TcpListener, TcpStream};

async fn frame(src: &mut (impl AsyncRead + Unpin), outbound: bool) -> (u8, Vec<u8>) {
    let first = src.read_u8().await.unwrap();
    let h = Header::read(first, src, outbound).await.unwrap();
    assert!(h.len < 128 * 1024);
    let mut data = vec![0; h.len as usize];
    src.read_exact(&mut data).await.unwrap();
    for (i, b) in data.iter_mut().enumerate() {
        *b ^= h.mask[i % 4];
    }
    (first, data)
}

async fn connect(proxy: &str) -> (reqwest::Upgraded, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/ws", listener.local_addr().unwrap());
    let client = tokio::spawn(
        client_for(proxy)
            .get(url)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header(
                "sec-websocket-extensions",
                "permessage-deflate; client_max_window_bits",
            )
            .send(),
    );
    let (mut server, _) = listener.accept().await.unwrap();
    let mut req = Vec::new();
    while !req.ends_with(b"\r\n\r\n") {
        req.push(server.read_u8().await.unwrap());
    }
    assert!(String::from_utf8(req)
        .unwrap()
        .contains("permessage-deflate; client_max_window_bits"));
    server.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\nSec-WebSocket-Extensions: permessage-deflate; server_no_context_takeover\r\n\r\n").await.unwrap();
    let response = client.await.unwrap().unwrap();
    assert_eq!(
        response.headers()["sec-websocket-extensions"],
        "permessage-deflate; server_no_context_takeover"
    );
    (response.upgrade().await.unwrap(), server)
}

fn compress(stream: &mut Compress, plain: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(plain.len() + 2048);
    stream
        .compress_vec(plain, &mut bytes, FlushCompress::Sync)
        .unwrap();
    assert!(bytes.ends_with(&[0, 0, 255, 255]));
    bytes.truncate(bytes.len() - 4);
    bytes
}

fn decode(data: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let wire = [data, &[0, 0, 255, 255, 1, 0, 0, 255, 255]].concat();
    let mut decoded = vec![];
    flate2::read::DeflateDecoder::new(wire.as_slice())
        .read_to_end(&mut decoded)
        .unwrap();
    decoded
}

async fn decide(store: &Store, expected: &[u8], decision: Decision) {
    loop {
        if let Some((id, body)) = store.ws.next_pending() {
            assert_eq!(body, expected);
            store.ws.resolve(id, decision);
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }
}

#[tokio::test]
async fn compressed_edits_keep_later_history_in_sync() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (proxy, store, dir) = start_proxy().await;
        let (mut client, mut server) = connect(proxy.addr()).await;
        let mut stream = Compress::new(Compression::best(), false);
        let text = "客户端与服务端重复使用的内容-123456789".repeat(200);
        let bytes = compress(&mut stream, text.as_bytes());
        // A control frame may pass while the data fragments wait for FIN.
        store.ws.set_enabled(1, true, true);
        client
            .write_all(&encode(0x41, &bytes[..3], true).unwrap())
            .await
            .unwrap();
        client
            .write_all(&encode(0x89, b"a", true).unwrap())
            .await
            .unwrap();
        assert_eq!(frame(&mut server, true).await, (0x89, b"a".to_vec()));
        client
            .write_all(&encode(0x80, &bytes[3..], true).unwrap())
            .await
            .unwrap();
        decide(
            &store,
            text.as_bytes(),
            Decision::Replace(b"edited".to_vec()),
        )
        .await;
        let (bits, raw) = frame(&mut server, true).await;
        assert_eq!(bits, 0xc1);
        assert_eq!(decode(&raw), b"edited");
        let next = compress(&mut stream, text.as_bytes());
        assert!(next.len() < bytes.len());
        client
            .write_all(&encode(0xc1, &next, true).unwrap())
            .await
            .unwrap();
        decide(&store, text.as_bytes(), Decision::Drop).await;
        store.ws.set_enabled(1, true, false);
        let last = compress(&mut stream, text.as_bytes());
        client
            .write_all(&encode(0xc1, &last, true).unwrap())
            .await
            .unwrap();
        let mut received = Vec::new();
        loop {
            let (bits, raw) = frame(&mut server, true).await;
            assert_eq!(bits & 0x4f, if received.is_empty() { 0x41 } else { 0 });
            received.extend_from_slice(&raw);
            if bits & 128 != 0 {
                break;
            }
        }
        assert_eq!(decode(&received), text.as_bytes());
        let mut data = vec![0; 24000];
        getrandom::fill(&mut data).unwrap();
        let raw = compress(&mut stream, &data);
        let mut framed = encode(0x42, &raw[..1000], true).unwrap();
        framed.extend(encode(0x80, &raw[1000..], true).unwrap());
        client.write_all(&framed).await.unwrap();
        let mut joined = Vec::new();
        loop {
            let (bits, raw) = frame(&mut server, true).await;
            assert_eq!(bits & 0x4f, if joined.is_empty() { 0x42 } else { 0 });
            joined.extend_from_slice(&raw);
            if bits & 128 != 0 {
                break;
            }
        }
        assert_eq!(decode(&joined), data);
        // Independent server compression can keep forwarding the original wire data.
        store.ws.set_enabled(1, false, true);
        let raw = compress(
            &mut Compress::new(Compression::fast(), false),
            &[0xfe, 0xfd],
        );
        server
            .write_all(&encode(0xc2, &raw, false).unwrap())
            .await
            .unwrap();
        decide(&store, &[0xfe, 0xfd], Decision::Replace(vec![0, 1, 2])).await;
        let (bits, edited) = frame(&mut client, false).await;
        assert_eq!(bits, 0xc2);
        assert_eq!(decode(&edited), [0, 1, 2]);
        store.ws.set_enabled(1, false, false);
        server
            .write_all(&encode(0xc2, &raw, false).unwrap())
            .await
            .unwrap();
        assert_eq!(frame(&mut client, false).await, (0xc2, raw));
        let file = dir.path().join("edited.tcpshow");
        store.save_archive(&[1], &file).unwrap();
        let log = Store::open_archive(&file)
            .unwrap()
            .detail(1)
            .unwrap()
            .websocket
            .unwrap();
        assert!(log
            .frames
            .iter()
            .any(|f| f.compressed && f.modified && f.preview.as_ref() == "edited"));
        assert!(log
            .frames
            .iter()
            .any(|f| f.modified && f.hex && f.preview.as_ref() == "00 01 02"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn bounded_frames_keep_next_boundary_and_respect_pause() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (proxy, store, _) = start_proxy().await;
        let (mut client, mut server) = connect(proxy.addr()).await;
        store.ws.set_enabled(1, true, true);
        let large = vec![b'x'; 70000];
        let wire = encode(0x81, &large, true).unwrap();
        for chunk in wire.chunks(1337) {
            client.write_all(chunk).await.unwrap();
        }
        assert_eq!(frame(&mut server, true).await, (0x81, large));
        store.ws.set_enabled(1, true, false);
        for (bits, payload) in [
            (0x01, "第一".as_bytes()),
            (0x89, &[]),
            (0x80, "段".as_bytes()),
            (0x82, &[0x5a; 130]),
        ] {
            for b in encode(bits, payload, true).unwrap() {
                client.write_u8(b).await.unwrap();
            }
            assert_eq!(frame(&mut server, true).await, (bits, payload.to_vec()));
        }
        store.set_recording(false);
        let mut stream = Compress::new(Compression::default(), false);
        let plain = b"dictionary history from a message outside the capture";
        let raw = compress(&mut stream, plain);
        client
            .write_all(&encode(0xc1, &raw, true).unwrap())
            .await
            .unwrap();
        assert_eq!(frame(&mut server, true).await, (0xc1, raw));
        store.set_recording(true);
        let raw = compress(&mut stream, plain);
        client
            .write_all(&encode(0xc1, &raw, true).unwrap())
            .await
            .unwrap();
        assert_eq!(frame(&mut server, true).await, (0xc1, raw));
        let chinese = "文".repeat(2000);
        client
            .write_all(&encode(0x81, chinese.as_bytes(), true).unwrap())
            .await
            .unwrap();
        assert_eq!(frame(&mut server, true).await.1, chinese.as_bytes());
        let log = loop {
            let log = store.detail(1).unwrap().websocket.unwrap();
            if log.total >= 7 {
                break log;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        };
        assert_eq!(log.total, 7);
        assert_eq!(log.frames[0].len, 70000);
        assert!(log.frames[0].truncated);
        assert_eq!(log.frames[0].preview.len(), 4096);
        assert_eq!(log.frames[1].preview.as_ref(), "第一");
        assert!(!log.frames[1].fin);
        assert_eq!(log.frames[2].len, 0);
        assert_eq!(log.frames[3].preview.as_ref(), "段");
        assert_eq!(log.frames[4].preview.as_ref(), "5a ".repeat(130).trim_end());
        assert_eq!(log.frames[5].preview.as_bytes(), plain);
        assert_eq!(log.frames[6].preview.as_ref(), "文".repeat(4096 / 3));
        let mut copy = WebSocketLog::default();
        for _ in 0..600 {
            copy.push(log.frames[2].clone());
        }
        assert_eq!(copy.frames.len(), 512);
        for _ in 0..64 {
            copy.push(log.frames[0].clone());
        }
        assert_eq!(copy.frames.len(), 48);
        assert_eq!(copy.total, 664);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invalid_or_huge_announced_sizes_never_allocate_a_payload() {
    let huge = Header::read(
        0x82,
        &mut &[127, 127, 255, 255, 255, 255, 255, 255, 255][..],
        false,
    )
    .await
    .unwrap();
    assert_eq!(huge.len, i64::MAX as u64);
    for (bad, second) in [(0x89, 126), (0x09, 0), (0xc0, 1), (0x81, 128)] {
        assert!(Header::read(bad, &mut &[second][..], false).await.is_err());
    }
}

#[tokio::test]
async fn fragment_sequence_tracks_pauses_and_compressed_context_after_reopen() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (proxy, store, dir) = start_proxy().await;
        let (mut client, mut server) = connect(proxy.addr()).await;
        let mut stream = Compress::new(Compression::best(), false);
        let text = b"common prefix and a repeated dictionary".repeat(15);
        let seed = compress(&mut stream, &text);
        let payload = compress(&mut stream, &text);
        assert!(payload.len() < seed.len());
        let cut = payload.len() / 2;
        for (enabled, bits, data) in [
            (false, 0xc1, seed.as_slice()),
            (true, 0x41, &payload[..cut]),
            (true, 0x89, b"ping".as_slice()),
            (true, 0x80, &payload[cut..]),
            (true, 0x01, b"start"),
            (false, 0x00, b"omitted"),
            (true, 0x80, b"end"),
        ] {
            store.set_recording(enabled);
            client
                .write_all(&encode(bits, data, true).unwrap())
                .await
                .unwrap();
            assert_eq!(frame(&mut server, true).await, (bits, data.to_vec()));
            // A control frame after the data frame acts as a forwarding barrier.
            client
                .write_all(&encode(0x8a, b"", true).unwrap())
                .await
                .unwrap();
            assert_eq!(frame(&mut server, true).await, (0x8a, vec![]));
        }
        let path = dir.path().join("fragments.tcpshow");
        store.save_archive(&[1], &path).unwrap();
        let disk = Store::open_archive(&path).unwrap();
        for view in [store.as_ref(), &disk] {
            let log = view.detail(1).unwrap().websocket.unwrap();
            let data: Vec<_> = log.frames.iter().filter(|f| f.opcode <= 2).collect();
            assert_eq!(data.len(), 4);
            assert_eq!(
                data.iter().map(|f| f.data_sequence).collect::<Vec<_>>(),
                [Some(2), Some(3), Some(4), Some(6)]
            );
            assert!(data[0].compressed && data[1].compressed);
            assert_eq!(
                [data[0].preview.as_bytes(), data[1].preview.as_bytes()].concat(),
                text
            );
        }
    })
    .await
    .unwrap();
}
