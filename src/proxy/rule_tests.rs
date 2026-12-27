//! End-to-end checks across a real loopback client, proxy and HTTP origin.
use std::convert::Infallible;
use std::io::Write;

use super::tests::{client_for, spawn_origin};
use super::*;
use crate::rules::rewrite::{Mode, Rewrite, Target};
use crate::rules::{Action, Config, Rule, Runtime};

fn rule(source: &str, action: Action) -> Rule {
    let mut rule = Rule::new(action.kind(), Some(&source.parse().unwrap()));
    rule.action = action;
    rule
}

fn proxy(rules: impl IntoIterator<Item = Rule>) -> (ProxyHandle, reqwest::Client, Arc<Store>) {
    let runtime = Runtime::default();
    let mut config = Config::default();
    for rule in rules {
        let group = config.group_mut(rule.action.kind());
        group.enabled = true;
        group.rules.push(rule);
    }
    runtime.install(config).unwrap();
    let store = Arc::new(Store::new());
    let proxy = ProxyHandle::start(
        "127.0.0.1:0",
        None,
        store.clone(),
        watch::channel(NetworkTools::default()).1,
        runtime,
    )
    .unwrap();
    let client = client_for(proxy.addr());
    (proxy, client, store)
}

fn set(response: bool, target: Target, key: &str, value: &str) -> Rewrite {
    let mut op = Rewrite::default();
    op.target = target;
    op.request = !response;
    op.response = response;
    op.key = key.into();
    op.value = value.into();
    op
}

fn replace_body(response: bool, find: &str, replacement: &str) -> Rewrite {
    let mut op = set(response, Target::Body, "", replacement);
    op.mode = Mode::Replace;
    op.find = find.into();
    op
}

// Return the request that reached the destination, independently of what was
// recorded for the original client-facing location.
async fn origin(
    reply: Response<Full<Bytes>>,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<Request<Bytes>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let service = service_fn(move |req: Request<Incoming>| {
            let tx = tx.clone();
            let response = reply.clone();
            async move {
                let (head, body) = req.into_parts();
                let bytes = body.collect().await.unwrap().to_bytes();
                let _ = tx.send(Request::from_parts(head, bytes));
                Ok::<_, Infallible>(response)
            }
        });
        while let Ok((stream, _)) = listener.accept().await {
            let handler = service.clone();
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), handler)
                    .await;
            });
        }
    });
    (url, rx)
}

#[tokio::test]
async fn local_file_respects_head_ignores_query_and_falls_back_if_removed() {
    let url = format!("{}/ping", spawn_origin(None).await);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("local.json");
    let body = r#"{"local":true}"#;
    std::fs::write(&file, body).unwrap();
    let (_proxy, client, store) = proxy([rule(&url, Action::Local(file.to_str().unwrap().into()))]);
    let get = client.get(format!("{url}?v=1")).send().await.unwrap();
    assert_eq!(get.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(get.text().await.unwrap(), body);
    assert!(store.detail(1).unwrap().tools.contains("Map Local"));

    let head = client.head(&url).send().await.unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(
        head.headers()[header::CONTENT_LENGTH],
        body.len().to_string()
    );
    assert!(head.bytes().await.unwrap().is_empty());

    std::fs::remove_file(file).unwrap();
    let miss = client.get(&url).send().await.unwrap();
    assert_eq!(miss.text().await.unwrap(), "pong");
    assert!(store.detail(3).unwrap().tools.contains("回源"));
}

#[tokio::test]
async fn remote_mapping_and_rewrites_apply_in_both_directions_without_leaking_credentials() {
    let original = spawn_origin(None).await;
    let reply = Response::builder()
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Full::new(Bytes::from_static(b"origin reply")))
        .unwrap();
    let (destination, mut received) = origin(reply).await;
    let scope = format!("{original}/api/*");
    let remote = rule(&scope, Action::Remote(format!("{destination}/v2/")));
    let rewrite = rule(
        &scope,
        Action::Rewrite(vec![
            set(false, Target::Header, "x-request-check", "yes"),
            set(false, Target::Query, "extra", "A+B"),
            replace_body(false, "client", "to-server"),
            set(true, Target::Header, "x-reply-check", "yes"),
            set(true, Target::Status, "", "201"),
            replace_body(true, "origin", "edited"),
        ]),
    );
    let (_proxy, client, store) = proxy([remote, rewrite]);
    let result = client
        .post(format!("{original}/api/sub/name?tag=a%2Fb&tag=b&flag"))
        .header(header::COOKIE, "test=value")
        .header(header::AUTHORIZATION, "test")
        .header(header::REFERER, format!("{original}/form"))
        .header("x-api-key", "test")
        .body("client message")
        .send()
        .await
        .unwrap();

    assert_eq!(result.status(), StatusCode::CREATED);
    assert_eq!(result.headers()["x-reply-check"], "yes");
    assert_eq!(result.text().await.unwrap(), "edited reply");
    let request = received.try_recv().unwrap();
    assert_eq!(request.method(), Method::POST);
    assert_eq!(
        request.uri().to_string(),
        "/v2/sub/name?tag=a%2Fb&tag=b&flag&extra=A%2BB"
    );
    assert_eq!(
        request.headers()[header::HOST],
        destination.strip_prefix("http://").unwrap()
    );
    for key in ["cookie", "authorization", "referer", "x-api-key"] {
        assert!(!request.headers().contains_key(key), "{key}");
    }
    assert_eq!(request.headers()["x-request-check"], "yes");
    assert_eq!(request.body(), "to-server message");
    let captured = store.detail(1).unwrap();
    assert_eq!(captured.req_body_full, "to-server message");
    assert_eq!(captured.resp_body_full, "edited reply");
    assert!(captured.tools.contains("Map Remote") && captured.tools.contains("Rewrite"));
}

#[tokio::test]
async fn same_origin_mapping_preserves_cookie() {
    let base = spawn_origin(None).await;
    let source = format!("{base}/from");
    let remote = rule(&source, Action::Remote(format!("{base}/tools/echo")));
    let (_proxy, client, _) = proxy([remote]);
    let result = client
        .get(source)
        .header(header::COOKIE, "test=value")
        .send()
        .await
        .unwrap();
    assert_eq!(result.text().await.unwrap(), "true false false");
}

#[tokio::test]
async fn compressed_rewrite_changes_framing_only_when_the_body_changed() {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(b"hello old").unwrap();
    let encoded = Bytes::from(encoder.finish().unwrap());
    let reply = Response::builder()
        .header(header::CONTENT_TYPE, "text/plain")
        .header(header::CONTENT_ENCODING, "gzip")
        .header(header::ETAG, "\"original\"")
        .body(Full::new(encoded.clone()))
        .unwrap();
    let (base, _) = origin(reply).await;
    let rewrite = |path, find| {
        rule(
            &format!("{base}/{path}"),
            Action::Rewrite(vec![replace_body(true, find, "new value")]),
        )
    };
    let (_proxy, client, store) = proxy([rewrite("keep", "absent"), rewrite("change", "old")]);

    let unchanged = client.get(format!("{base}/keep")).send().await.unwrap();
    assert_eq!(unchanged.headers()[header::CONTENT_ENCODING], "gzip");
    assert_eq!(unchanged.headers()[header::ETAG], "\"original\"");
    assert_eq!(unchanged.bytes().await.unwrap(), encoded);
    assert_eq!(store.detail(1).unwrap().resp_body_full, "hello old");

    let changed = client.get(format!("{base}/change")).send().await.unwrap();
    assert!(!changed.headers().contains_key(header::CONTENT_ENCODING));
    assert!(!changed.headers().contains_key(header::ETAG));
    assert_eq!(changed.headers()[header::CONTENT_LENGTH], "15");
    assert_eq!(changed.text().await.unwrap(), "hello new value");
    assert_eq!(store.detail(2).unwrap().resp_body_full, "hello new value");
}

#[tokio::test]
async fn event_stream_skips_body_rules_but_applies_headers_without_waiting_for_eof() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/events", listener.local_addr().unwrap());
    let (release, gate) = tokio::sync::oneshot::channel();
    let origin = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut lines = BufReader::new(&mut stream).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.is_empty() {
                break;
            }
        }
        stream
            .write_all(
                concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: text/event-stream; charset=utf-8\r\n",
                    "Transfer-Encoding: chunked\r\n\r\n",
                    "9\r\ndata: 1\n\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        gate.await.unwrap();
        stream
            .write_all(b"9\r\ndata: 2\n\n\r\n0\r\n\r\n")
            .await
            .unwrap();
    });
    let rewrite = rule(
        &url,
        Action::Rewrite(vec![
            set(true, Target::Header, "x-modified", "yes"),
            replace_body(true, "data", "changed"),
        ]),
    );
    let (_proxy, client, store) = proxy([rewrite]);
    let mut response = tokio::time::timeout(Duration::from_secs(1), client.get(&url).send())
        .await
        .expect("SSE should skip response buffering")
        .unwrap();
    assert_eq!(response.headers()["x-modified"], "yes");
    assert_eq!(response.chunk().await.unwrap().unwrap(), "data: 1\n\n");
    release.send(()).unwrap();
    assert_eq!(response.bytes().await.unwrap(), "data: 2\n\n");
    origin.await.unwrap();
    assert_eq!(
        store.detail(1).unwrap().resp_body_full,
        "data: 1\n\ndata: 2\n\n"
    );
}
