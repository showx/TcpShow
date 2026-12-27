use super::*;
use crate::composer::auth::Auth;
use crate::dns::{Entry, Table};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};

fn request(path: &str, status: u16) -> BatchItem {
    let draft = Draft {
        url: format!("{{{{base}}}}/{path}"),
        auth: Auth::Bearer {
            token: "{{token}}".into(),
        },
        assertions: serde_json::from_value(serde_json::json!([
            {"kind":"status","enabled":true,"field":"","expected":status.to_string()},
            {"kind":"body_contains","enabled":true,"field":"","expected":"ok"}
        ]))
        .unwrap(),
        ..Default::default()
    };
    (path.to_owned(), Ok(draft))
}

fn batch(port: u16, items: Vec<BatchItem>) -> Batch {
    let env = serde_json::from_value(serde_json::json!({
        "active":0,"profiles":[{"name":"本机", "variables":[
            {"name":"base","value":format!("http://suite.test:{port}")},
            {"name":"token","value":"test-token"}
        ]}]
    }))
    .unwrap();
    let dns = Overrides::default();
    let mut mapping = Entry::new("suite.test");
    mapping.ip = "127.0.0.1".into();
    dns.replace(Table::compile(&[mapping]).unwrap());
    let runner = Batch::snapshot(items, env, dns.detached());
    dns.replace(Table::default());
    runner
}

async fn run(batch: &mut Batch) {
    let ctx = Context::default();
    batch.start();
    timeout(Duration::from_secs(5), async {
        while batch.running() {
            batch.tick(&ctx);
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn mutating_or_unresolved_cases_cannot_run_without_review() {
    let mut post = request("create", 201);
    post.1.as_mut().unwrap().method = "POST".into();
    let mut batch = batch(8080, vec![post, ("x".into(), Err("invalid".into()))]);
    assert!(!batch.ready());
    batch.confirm = true;
    assert!(!batch.ready());
    batch.items[1].checked = false;
    batch.confirm = false;
    assert!(!batch.ready());
    batch.confirm = true;
    assert!(batch.ready());
    batch.preflight();
    assert!(!batch.confirm);
    batch.items[0].checked = false;
    assert!(!batch.ready());
}

#[tokio::test]
async fn sends_checked_requests_in_order_honors_dns_masks_echo_and_reports_assertions() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut runner = batch(
        port,
        vec![
            request("first", 404),
            request("skip", 200),
            request("second", 200),
        ],
    );
    runner.items[1].checked = false;
    runner.interval_ms = 10;
    assert!(runner.items[0]
        .target
        .as_ref()
        .unwrap()
        .contains("DNS → 127.0.0.1"));
    let server = tokio::spawn(async move {
        for path in ["first", "second"] {
            let (s, _) = listener.accept().await.unwrap();
            let mut s = BufReader::new(s);
            let mut header = String::new();
            while !header.ends_with("\r\n\r\n") {
                assert_ne!(s.read_line(&mut header).await.unwrap(), 0);
            }
            assert!(header.starts_with(&format!("GET /{path} ")));
            assert!(header.contains(&format!("host: suite.test:{port}")));
            assert!(header.contains("authorization: Bearer test-token\r\n"));
            s.get_mut().write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 13\r\nX-Echo: test-token\r\n\r\nok test-token").await.unwrap();
        }
    });
    run(&mut runner).await;
    assert_eq!(runner.phase, Phase::Finished);
    assert_eq!(
        runner.totals(),
        Totals {
            checked: 2,
            completed: 2,
            passed: 1,
            assertions: 4,
            asserted: 3
        }
    );
    for item in runner.items.iter().filter(|i| i.checked) {
        let result = item.result.as_ref().unwrap().as_ref().unwrap();
        assert!(!result.headers.contains("test-token"));
        assert!(!result.body.contains("test-token"));
    }
    assert!(runner.items[1].result.is_none());
    assert!(runner.items[0].passed());
    assert!(!runner.items[2].passed());
    server.await.unwrap();
}

#[tokio::test]
async fn stop_on_first_failure_leaves_remaining_requests_unsent() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut batch = batch(
        listener.local_addr().unwrap().port(),
        vec![request("x", 200), request("y", 200)],
    );
    batch.stop_on_error = true;
    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.readable().await.unwrap();
        s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
    });
    run(&mut batch).await;
    assert_eq!(batch.phase, Phase::Failed);
    assert_eq!(batch.totals().completed, 1);
    assert!(!batch.items[0].passed());
    assert!(batch.items[1].result.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn cancellation_closes_the_current_socket_and_stops_the_queue() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut runner = batch(
        listener.local_addr().unwrap().port(),
        vec![request("x", 200), request("y", 200)],
    );
    let ctx = Context::default();
    runner.start();
    runner.tick(&ctx);
    let (s, _) = timeout(Duration::from_secs(4), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut s = BufReader::new(s);
    let mut line = String::new();
    while !line.ends_with("\r\n\r\n") {
        assert_ne!(s.read_line(&mut line).await.unwrap(), 0);
    }
    runner.stop();
    runner.tick(&ctx);
    assert_eq!(runner.phase, Phase::Cancelled);
    assert_eq!(runner.totals().completed, 0);
    assert!(runner.pending.is_none());
    let mut buffer = Vec::new();
    assert_eq!(
        timeout(Duration::from_secs(2), s.read_to_end(&mut buffer))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

#[test]
fn setup_and_results_fit_the_smallest_supported_window() {
    let ctx = Context::default();
    let mut batch = batch(
        8080,
        (0..40)
            .map(|n| request(&format!("items-{n}"), 200))
            .collect(),
    );
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960., 600.));
    for phase in [Phase::Setup, Phase::Finished] {
        batch.phase = phase;
        let mut rect = window;
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(window),
                ..Default::default()
            };
            let _output = ctx.run(input, |ctx| {
                rect = egui::Modal::new(egui::Id::new("request_library"))
                    .show(ctx, |ui| {
                        ui.set_width(880.);
                        batch.show(ui);
                    })
                    .response
                    .rect;
            });
        }
        assert!(window.contains_rect(rect), "{:?} {rect:?}", batch.phase);
    }
}
