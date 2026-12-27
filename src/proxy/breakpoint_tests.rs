use super::tests::{client_for, spawn_origin};
use super::*;
use crate::breakpoints::{Decision, Message};
use crate::rules::{Action, Config, Kind, Rule, Runtime};

struct Fixture {
    _proxy: ProxyHandle,
    client: reqwest::Client,
    store: Arc<Store>,
    runtime: Runtime,
}

impl Fixture {
    fn new(url: &str, request: bool, response: bool) -> Self {
        let runtime = Runtime::default();
        let mut config = Config::default();
        let group = config.group_mut(Kind::Breakpoint);
        group.enabled = true;
        let mut rule = Rule::new(Kind::Breakpoint, Some(&url.parse().unwrap()));
        rule.action = Action::Stop { request, response };
        group.rules.push(rule);
        runtime.install(config).unwrap();
        let store = Arc::new(Store::new());
        let proxy = ProxyHandle::start(
            "127.0.0.1:0",
            None,
            store.clone(),
            watch::channel(NetworkTools::default()).1,
            runtime.clone(),
        )
        .unwrap();
        Self {
            client: client_for(proxy.addr()),
            _proxy: proxy,
            store,
            runtime,
        }
    }

    async fn pending(&self) -> (u64, Message) {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let Some(pending) = self.runtime.breaks.next_pending() {
                    return pending;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("没有收到预期的断点")
    }
}

#[tokio::test]
async fn request_edit_reaches_origin_and_response_edit_reaches_client() {
    let origin = spawn_origin(None).await;
    let original = format!("{origin}/before");
    let fixture = Fixture::new(&original, true, true);
    let client = tokio::spawn(fixture.client.post(&original).body("initial").send());

    let (id, mut req) = fixture.pending().await;
    assert!(!client.is_finished());
    assert_eq!(req.status, None);
    assert_eq!(req.body.as_deref(), Some(b"initial".as_slice()));
    req.uri = format!("{origin}/echo?debug=1").parse().unwrap();
    req.method = Method::PATCH;
    req.headers
        .insert("x-modified", HeaderValue::from_static("yes"));
    req.body = Some(Bytes::from_static(b"custom request"));
    fixture
        .runtime
        .breaks
        .resolve(id, Decision::Execute(Box::new(req)));

    // Only /echo returns the actual request body. Matching the response still
    // uses the original location, even though the request URL has changed.
    let (id, mut resp) = fixture.pending().await;
    assert!(!client.is_finished());
    assert_eq!(resp.status, Some(StatusCode::OK));
    assert_eq!(resp.body.as_deref(), Some(b"custom request".as_slice()));
    resp.status = Some(StatusCode::CREATED);
    resp.headers
        .insert("x-added", HeaderValue::from_static("yes"));
    resp.body = Some(Bytes::from_static(b"new"));
    fixture
        .runtime
        .breaks
        .resolve(id, Decision::Execute(Box::new(resp)));

    let result = client.await.unwrap().unwrap();
    assert_eq!(result.status(), StatusCode::CREATED);
    assert_eq!(result.headers()["x-added"], "yes");
    assert_eq!(result.headers()[header::CONTENT_LENGTH], "3");
    assert_eq!(result.text().await.unwrap(), "new");
    let detail = fixture.store.detail(1).unwrap();
    assert!(detail.req_head.contains("PATCH /echo?debug=1"));
    assert!(detail.req_head.contains("X-Modified: yes"));
    assert!(detail.resp_head.contains("X-Added: yes"));
    assert_eq!(detail.req_body_full, "custom request");
    assert_eq!(fixture.runtime.breaks.len(), 0);
}

#[tokio::test]
async fn abort_request_skips_both_the_network_and_response_breakpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/never", listener.local_addr().unwrap());
    let fixture = Fixture::new(&url, true, true);
    let client = tokio::spawn(fixture.client.get(url).send());
    let (id, _) = fixture.pending().await;
    fixture.runtime.breaks.resolve(id, Decision::Abort);
    let result = client.await.unwrap().unwrap();
    assert_eq!(result.status(), StatusCode::FORBIDDEN);
    assert!(result.text().await.unwrap().contains("请求断点"));
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
    assert_eq!(fixture.runtime.breaks.len(), 0);
}

#[tokio::test]
async fn abort_response_suppresses_the_upstream_payload() {
    let url = format!("{}/echo", spawn_origin(None).await);
    let fixture = Fixture::new(&url, false, true);
    let client = tokio::spawn(fixture.client.post(url).body("upstream").send());
    let (id, msg) = fixture.pending().await;
    assert_eq!(msg.status, Some(StatusCode::OK));
    assert_eq!(msg.body.unwrap(), "upstream");
    fixture.runtime.breaks.resolve(id, Decision::Abort);
    let result = client.await.unwrap().unwrap();
    assert_eq!(result.status(), StatusCode::FORBIDDEN);
    let body = result.text().await.unwrap();
    assert!(body.contains("响应断点") && !body.contains("upstream"));
}

#[tokio::test]
async fn cancel_preserves_binary_bodies_even_while_recording_is_paused() {
    let url = format!("{}/echo", spawn_origin(None).await);
    let fixture = Fixture::new(&url, true, true);
    fixture.store.set_recording(false);
    let bytes = Bytes::from_static(b"bin\x00\xff");
    let client = tokio::spawn(fixture.client.post(url).body(bytes.clone()).send());
    for status in [None, Some(StatusCode::OK)] {
        let (id, msg) = fixture.pending().await;
        assert_eq!(msg.status, status);
        assert!(msg.body.is_none());
        fixture.runtime.breaks.resolve(id, Decision::Cancel);
    }
    let result = client.await.unwrap().unwrap();
    assert_eq!(result.bytes().await.unwrap(), bytes);
    assert_eq!(fixture.store.len(), 0);
}

#[tokio::test]
async fn disabling_releases_a_request_without_intercepting_its_response() {
    let url = format!("{}/echo", spawn_origin(None).await);
    let fixture = Fixture::new(&url, true, true);
    let client = tokio::spawn(fixture.client.post(&url).body("first").send());
    let (_, msg) = fixture.pending().await;
    assert_eq!(msg.status, None);
    fixture.runtime.install(Config::default()).unwrap();
    assert_eq!(
        client.await.unwrap().unwrap().text().await.unwrap(),
        "first"
    );
    let result = fixture.client.post(url).body("next").send().await.unwrap();
    assert_eq!(result.text().await.unwrap(), "next");
    assert_eq!(fixture.runtime.breaks.len(), 0);
}
