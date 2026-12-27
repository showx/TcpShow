use super::*;
use crate::store::CaptureMeta;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

const TIMEOUT: Duration = Duration::from_secs(5);

fn source(url: String) -> Session {
    let target = reqwest::Url::parse(&url).unwrap();
    Session {
        id: 42,
        updated: 1,
        capture: CaptureMeta::new(http::Version::HTTP_11),
        method: "GET".into(),
        scheme: target.scheme().into(),
        host: target.authority().into(),
        path: "/data?a=1&a=2".into(),
        url,
        status: 200,
        content_type: String::new(),
        req_headers: vec![],
        resp_headers: vec![],
        req_body: vec![],
        req_display: String::new(),
        resp_display: String::new(),
        req_truncated: false,
        resp_truncated: false,
        req_size: 0,
        resp_size: 0,
        duration: Some(Duration::from_secs(1)),
        error: String::new(),
    }
}

async fn endpoint() -> (TcpListener, Session) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let session = source(format!(
        "http://{}/data?a=1&a=2",
        listener.local_addr().unwrap()
    ));
    (listener, session)
}

async fn accept(listener: &TcpListener) -> (BufReader<TcpStream>, String) {
    timeout(TIMEOUT, async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
        }
        (stream, headers)
    })
    .await
    .unwrap()
}

async fn wait(repeat: &mut Repeat) {
    timeout(TIMEOUT, async {
        while repeat.running() {
            repeat.poll();
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(repeat.error.is_none(), "{:?}", repeat.error);
}

#[test]
fn rejects_incomplete_payloads_upgrades_tunnels_and_embedded_credentials() {
    let session = source("http://localhost/data".into());
    assert!(Target::new(&session).is_ok());
    for method in ["CONNECT", "tcp", "UDP", "WS"] {
        assert!(Target::new(&Session {
            method: method.into(),
            ..session.clone()
        })
        .is_err());
    }
    let mut unknown = session.clone();
    unknown.capture.request_size_known = false;
    assert!(Target::new(&unknown).is_err());
    for invalid in [
        Session {
            req_truncated: true,
            ..session.clone()
        },
        Session {
            req_size: 5,
            ..session.clone()
        },
        Session {
            status: 101,
            ..session.clone()
        },
        Session {
            scheme: "udp".into(),
            ..session.clone()
        },
        Session {
            req_headers: vec![("Upgrade".into(), "websocket".into())],
            ..session.clone()
        },
        Session {
            url: "http://alice:pw@localhost/data".into(),
            ..session.clone()
        },
        Session {
            url: "file:///etc/hosts".into(),
            ..session.clone()
        },
        Session {
            url: "http://localhost/data/../different".into(),
            ..session.clone()
        },
        Session {
            req_headers: vec![("x-test".into(), "a\r\nX: b".into())],
            ..session
        },
    ] {
        assert!(Target::new(&invalid).is_err());
    }
    let options = Options {
        count: usize::MAX,
        concurrency: usize::MAX,
        interval_ms: 0,
    }
    .bounded();
    assert_eq!(
        (options.count, options.concurrency, options.interval_ms),
        (MAX_COUNT, MAX_CONCURRENCY, MIN_MS)
    );
}

#[tokio::test]
async fn ordinary_requires_confirmation_replays_bytes_and_never_follows_redirects() {
    let (listener, mut session) = endpoint().await;
    session.method = "POST".into();
    session.req_body = vec![0, 255, 65];
    session.req_size = 3;
    session.req_display = "[binary]".into();
    session.req_headers = [
        ("Host", "invalid.example"),
        ("Content-Length", "3"),
        ("COOKIE", "secret"),
        ("Authorization", "secret"),
        ("X-API-Key", "secret"),
        ("Proxy-Authorization", "secret"),
        ("Connection", "x-internal"),
        ("X-Internal", "secret"),
        ("X-Multi", "first"),
        ("X-Multi", "second"),
    ]
    .map(|(k, v)| (k.into(), v.into()))
    .into();
    let store = Arc::new(Store::new());
    let mut repeat = Repeat::default();
    repeat.open(&session, false).unwrap();
    assert!(!repeat.running());
    repeat.start(&store);
    assert!(!repeat.running());
    repeat.confirmed = true;
    repeat.start(&store);
    assert!(repeat.open(&session, true).is_err());
    let (mut stream, headers) = accept(&listener).await;
    assert!(headers.starts_with("POST /data?a=1&a=2 HTTP/1.1\r\n"));
    let lower = headers.to_ascii_lowercase();
    assert!(!lower.contains("secret"));
    assert!(lower.contains(&format!("host: {}\r\n", session.host)));
    for expected in ["x-multi: first", "x-multi: second", "content-length: 3"] {
        assert!(lower.contains(expected));
    }
    let mut body = [0; 3];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(body.as_slice(), session.req_body);
    stream.get_mut().write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /elsewhere\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok").await.unwrap();
    wait(&mut repeat).await;
    assert_eq!(repeat.rows.len(), 1);
    let result = repeat.rows[0].outcome.as_ref().unwrap();
    assert_eq!((result.status, result.size), (307, 2));
    assert!(result.error.is_none());
    let id = repeat.rows[0].id.unwrap();
    store
        .inspect(id, |s| {
            assert_eq!(s.req_body, session.req_body);
            assert_eq!(s.resp_display, "ok");
            assert_eq!(s.path, session.path);
            assert!(s.capture.response_size_known && s.duration.is_some());
            assert!(s.capture.tools.contains("来源 #42"));
            let net = s.capture.network.unwrap();
            assert!(net.tcp.is_some() && net.send.is_some());
            assert_eq!(net.reused, Some(false));
            assert!(net.first_data_after.is_some());
            assert!(!s.request_raw().contains("secret"));
        })
        .unwrap();
}

#[tokio::test]
async fn respects_concurrency_interval_recording_and_round_order() {
    let (listener, session) = endpoint().await;
    let store = Arc::new(Store::new());
    let mut repeat = Repeat::default();
    repeat.open(&session, true).unwrap();
    repeat.options = Options {
        count: 3,
        concurrency: 2,
        interval_ms: 200,
    };
    repeat.start(&store);
    let (mut first, _) = accept(&listener).await;
    assert!(timeout(Duration::from_millis(70), listener.accept())
        .await
        .is_err());
    let (mut second, _) = accept(&listener).await;
    assert!(timeout(Duration::from_millis(300), listener.accept())
        .await
        .is_err());
    assert_eq!(store.len(), 2);
    store.set_recording(false);
    second
        .get_mut()
        .write_all(b"HTTP/1.1 503 Busy\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    let (mut third, _) = accept(&listener).await;
    third
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 1\r\n\r\na")
        .await
        .unwrap();
    first
        .get_mut()
        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    wait(&mut repeat).await;
    let statuses: Vec<_> = repeat
        .rows
        .iter()
        .map(|row| row.outcome.as_ref().unwrap().status)
        .collect();
    assert_eq!(statuses, [204, 503, 200]);
    assert_eq!(repeat.rows[2].id, None);
    assert_eq!(store.len(), 2);
    assert!(store.filtered("").iter().all(|s| s.duration.is_some()));
}

#[tokio::test]
async fn cancellation_finishes_the_active_capture_and_skips_the_queue() {
    let (listener, session) = endpoint().await;
    let store = Arc::new(Store::new());
    let mut repeat = Repeat::default();
    repeat.open(&session, true).unwrap();
    repeat.start(&store);
    let (mut first, _) = accept(&listener).await;
    first
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\na")
        .await
        .unwrap();
    timeout(TIMEOUT, async {
        while store.filtered("status:200").is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    repeat.cancel();
    wait(&mut repeat).await;
    assert_eq!(repeat.rows.len(), 1);
    assert!(repeat.rows[0].outcome.as_ref().unwrap().cancelled);
    store
        .inspect(repeat.rows[0].id.unwrap(), |s| {
            assert!(s.duration.is_some());
            assert!(!s.capture.response_size_known);
            assert!(s.resp_truncated);
            assert_eq!(s.error, "已取消");
        })
        .unwrap();
    assert_eq!(store.len(), 1);
    let mut byte = [0];
    assert_eq!(
        timeout(TIMEOUT, first.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn keeps_a_bounded_preview_and_marks_incomplete_responses() {
    let (listener, session) = endpoint().await;
    let store = Arc::new(Store::new());
    let mut repeat = Repeat::default();
    repeat.open(&session, true).unwrap();
    repeat.options.count = 2;
    repeat.options.interval_ms = MIN_MS;
    repeat.start(&store);
    let (mut first, _) = accept(&listener).await;
    let size = crate::store::DISPLAY_CAP + 64;
    first
        .get_mut()
        .write_all(
            format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {size}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    first.get_mut().write_all(&vec![b'a'; size]).await.unwrap();
    let (mut second, _) = accept(&listener).await;
    second
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\n\r\nshort")
        .await
        .unwrap();
    second.get_mut().shutdown().await.unwrap();
    wait(&mut repeat).await;
    assert_eq!(repeat.rows.len(), 2);
    let rows = store.filtered("");
    assert_eq!(rows[0].resp_size, size as u64);
    assert!(!rows[0].has_error);
    assert!(rows[1].has_error);
    assert_eq!(rows[1].status, 200);
    assert_eq!(rows[1].resp_size, 5);
    let first = store.detail(rows[0].id).unwrap();
    assert_eq!(first.resp_body_full.len(), crate::store::DISPLAY_CAP);
    assert!(first.resp_truncated);
    let second = store.detail(rows[1].id).unwrap();
    assert_eq!(second.resp_body_full, "short");
    assert!(second.resp_truncated);
    assert!(repeat.rows[1].outcome.as_ref().unwrap().error.is_some());
}

#[tokio::test]
async fn advanced_records_only_one_connection_cost_on_a_shared_socket() {
    let (listener, session) = endpoint().await;
    let store = Arc::new(Store::new());
    let mut repeat = Repeat::default();
    repeat.open(&session, true).unwrap();
    repeat.options = Options {
        count: 2,
        concurrency: 1,
        interval_ms: 100,
    };
    repeat.start(&store);
    let (mut stream, _) = accept(&listener).await;
    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    stream.get_mut().write_all(reply).await.unwrap();
    timeout(TIMEOUT, async {
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
        }
        assert!(headers.starts_with("GET /data?a=1&a=2 HTTP/1.1"));
    })
    .await
    .unwrap();
    stream.get_mut().write_all(reply).await.unwrap();
    wait(&mut repeat).await;
    let rows = store.filtered("");
    assert_eq!(rows.len(), 2);
    let first = rows[0].network.unwrap();
    let second = rows[1].network.unwrap();
    assert_eq!(first.reused, Some(false));
    assert!(first.tcp.is_some());
    assert_eq!(second.reused, Some(true));
    assert_eq!(second.setup(), Duration::ZERO);
    assert_eq!(first.remote, second.remote);
    assert!(second.first_data_after.is_some());
}

#[tokio::test]
async fn revalidate_replays_once_and_selects_only_the_new_recorded_response() {
    let (listener, session) = endpoint().await;
    let store = Arc::new(Store::new());
    let mut repeat = Repeat::default();
    repeat
        .open_validation(&session, ValidationKind::Css)
        .unwrap();
    assert!(!repeat.running());
    store.set_recording(false);
    repeat.start(&store);
    assert!(!repeat.running());
    store.set_recording(true);
    repeat.start(&store);
    let (mut stream, headers) = accept(&listener).await;
    assert!(headers.starts_with("GET /data?a=1&a=2 HTTP/1.1"));
    stream.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nConnection: close\r\nContent-Length: 3\r\n\r\np{}").await.unwrap();
    wait(&mut repeat).await;
    let id = repeat.completed_validation().unwrap();
    assert_ne!(id, session.id);
    assert_eq!(repeat.rows.len(), 1);
    assert_eq!(
        store.inspect(id, |s| s.resp_display.clone()).as_deref(),
        Some("p{}")
    );
    assert_eq!(repeat.take_validation(), Some(ValidationKind::Css));
    assert_eq!(repeat.completed_validation(), None);
}
