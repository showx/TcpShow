//! Exercise policy decisions at the proxy boundary, including real HTTP
//! upgrades. Every endpoint is bound to a disposable loopback listener.
use super::tests::{client_for, spawn_origin};
use super::*;
use crate::rules::{Action, Config, Rule, Runtime};

fn add(config: &mut Config, source: &str, action: Action) {
    let kind = action.kind();
    let mut rule = Rule::new(kind, Some(&source.parse().unwrap()));
    rule.locations[0].scheme.clear();
    rule.action = action;
    let group = config.group_mut(kind);
    group.enabled = true;
    group.rules.push(rule);
}

fn proxy(config: Config, ca: Option<Arc<Ca>>) -> (ProxyHandle, Arc<Store>, Runtime) {
    let runtime = Runtime::default();
    runtime.install(config).unwrap();
    let store = Arc::new(Store::new());
    let tools = NetworkTools {
        effects: Effects {
            no_cache: true,
            block_cookies: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let proxy = ProxyHandle::start(
        "127.0.0.1:0",
        ca,
        store.clone(),
        watch::channel(tools).1,
        runtime.clone(),
    )
    .unwrap();
    (proxy, store, runtime)
}

fn upgrade(client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
    client
        .get(url)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
}

#[tokio::test]
async fn blocking_precedes_connections_for_http_https_ws_and_wss_even_when_excluded() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = Config::default();
    add(
        &mut config,
        &format!("http://{addr}/blocked/*"),
        Action::Block,
    );
    add(
        &mut config,
        &format!("http://{addr}/blocked/private"),
        Action::Recording { include: false },
    );
    // An intercepted HTTP request would stall if breakpoints ran first.
    add(
        &mut config,
        &format!("http://{addr}/blocked/*"),
        Action::Stop {
            request: true,
            response: true,
        },
    );
    let dir = tempfile::tempdir().unwrap();
    let ca = Arc::new(Ca::load_or_create_in(dir.path()).unwrap());
    let (proxy, store, runtime) = proxy(config, Some(ca));
    let client = client_for(proxy.addr());
    for scheme in ["http", "https"] {
        for ws in [false, true] {
            for path in ["private", "public"] {
                let url = format!("{scheme}://{addr}/blocked/{path}?id=42");
                let request = if ws {
                    upgrade(&client, &url)
                } else {
                    client.get(&url)
                };
                let result = tokio::select! {
                    biased;
                    _ = listener.accept() => panic!("a blocked request opened an upstream connection"),
                    response = request.send() => response.unwrap(),
                };
                assert_eq!(result.status(), StatusCode::FORBIDDEN);
                assert!(result.text().await.unwrap().contains("拦截列表"));
                assert_eq!(runtime.breaks.len(), 0);
            }
        }
    }
    assert_eq!(store.len(), 4);
    let rows = store.filtered("tools:true status:403");
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| row.path == "/blocked/public?id=42"));
}

#[tokio::test]
async fn exclusions_and_inclusions_never_bypass_network_tools_or_rewrite() {
    use crate::rules::rewrite::Rewrite;
    let base = spawn_origin(None).await;
    let mut config = Config::default();
    add(
        &mut config,
        &format!("{base}/tools/included/*"),
        Action::Recording { include: true },
    );
    add(
        &mut config,
        &format!("{base}/tools/included/private"),
        Action::Recording { include: false },
    );
    let mut op = Rewrite::default();
    op.request = false;
    op.response = true;
    op.key = "x-test".into();
    op.value = "changed".into();
    add(
        &mut config,
        &format!("{base}/tools/*"),
        Action::Rewrite(vec![op]),
    );
    let (proxy, store, runtime) = proxy(config, None);
    let client = client_for(proxy.addr());
    for path in ["outside", "included/private", "included/public"] {
        let result = client
            .get(format!("{base}/tools/{path}"))
            .header(header::COOKIE, "test=1")
            .header(header::IF_NONE_MATCH, "test")
            .send()
            .await
            .unwrap();
        assert_eq!(result.headers()["x-test"], "changed");
        assert!(!result.headers().contains_key(header::SET_COOKIE));
        assert_eq!(result.text().await.unwrap(), "false false true");
    }
    assert_eq!(store.len(), 1);
    assert_eq!(store.filtered("")[0].path, "/tools/included/public");
    runtime.disable_all().unwrap();
    let result = client
        .get(format!("{base}/tools/outside"))
        .send()
        .await
        .unwrap();
    assert!(!result.headers().contains_key("x-test"));
    assert_eq!(result.text().await.unwrap(), "false false true");
    assert_eq!(store.len(), 2);
}

#[tokio::test]
async fn excluded_websocket_keeps_handshake_tools_and_forwards_without_a_session() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/private", listener.local_addr().unwrap());
    let mut config = Config::default();
    add(&mut config, &url, Action::Recording { include: false });
    let (proxy, store, _) = proxy(config, None);
    let origin = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(socket.read_u8().await.unwrap());
            assert!(headers.len() < 16384);
        }
        assert!(!String::from_utf8(headers)
            .unwrap()
            .to_ascii_lowercase()
            .contains("cookie:"));
        socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\nSet-Cookie: test=2\r\n\r\n\x81\x02ok").await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let response = upgrade(&client_for(proxy.addr()), &url)
        .header(header::COOKIE, "test=1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let mut socket = response.upgrade().await.unwrap();
    let mut frame = [0; 4];
    tokio::time::timeout(Duration::from_secs(3), socket.read_exact(&mut frame))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&frame, b"\x81\x02ok");
    origin.await.unwrap();
    assert_eq!(store.len(), 0);
}
