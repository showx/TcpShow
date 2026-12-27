use super::*;
use crate::{
    app::repeat::Repeat,
    store::{tests::sample, Store},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Request, Response, Version};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::{convert::Infallible, time::Duration};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};

fn session(host: &str, mime: &str, bytes: Vec<u8>) -> Session {
    let mut session = sample(
        "POST",
        host,
        "/demo.Echo/Run",
        &format!("http://{host}/demo.Echo/Run"),
    );
    session.id = 82;
    session.req_headers = vec![
        ("Content-Type".into(), mime.into()),
        ("Authorization".into(), "discard".into()),
        ("Cookie".into(), "discard".into()),
        ("Content-MD5".into(), "old".into()),
    ];
    session.capture.grpc = Some(Box::default());
    session.req_size = bytes.len() as u64;
    session.req_body = bytes;
    session
}

#[test]
fn invalid_and_incomplete_requests_stay_local() {
    let mut source = session(
        "test.invalid",
        "application/grpc+proto",
        vec![0, 0, 0, 0, 2, 8, 1],
    );
    assert!(Target::new(&source).is_err());
    let rejects = |session: &Session| assert!(Editor::new(session, Current::default(), 0).is_err());
    source.req_truncated = true;
    rejects(&source);
    source.req_truncated = false;
    source.capture.request_size_known = false;
    rejects(&source);
    source.capture.request_size_known = true;
    source
        .capture
        .grpc
        .as_mut()
        .unwrap()
        .request_trailers
        .push(("k".into(), "v".into()));
    rejects(&source);
    source.capture.grpc = None;
    for frame in [
        &[0, 0, 0, 0, 4, 8, 1][..],
        &[1, 0, 0, 0, 0],
        &[2, 0, 0, 0, 0],
        &[0, 0, 0],
        &[],
    ] {
        rejects(&session("test.invalid", "application/grpc", frame.to_vec()));
    }
    rejects(&session(
        "test.invalid",
        "application/grpc-web-text",
        b"###".to_vec(),
    ));
}

#[test]
fn web_post_body_remains_byte_exact_until_edit() {
    let source = session(
        "test.invalid",
        "application/grpc-web-text",
        b"AA==\nAAAAAggB".to_vec(),
    );
    let mut editor = Editor::new(&source, Current::default(), 0).unwrap();
    assert_eq!(editor.prepare().unwrap().body(), source.req_body);
    editor.draft.as_mut().unwrap().text = "0".into();
    assert!(editor.prepare().is_none());
    editor.draft.as_mut().unwrap().text = "08 96 01".into();
    let target = editor.prepare().unwrap();
    assert_eq!(
        STANDARD.decode(target.body()).unwrap(),
        [0, 0, 0, 0, 3, 8, 150, 1]
    );
    assert_eq!(target.rpc_changes, Some(1));
    editor.draft.as_mut().unwrap().text = "08 01".into();
    assert_eq!(editor.prepare().unwrap().body(), source.req_body);
}

#[test]
fn imported_web_entity_does_not_reapply_content_encoding() {
    let mut source = session(
        "test.invalid",
        "application/grpc-web",
        vec![0, 0, 0, 0, 2, 8, 1],
    );
    source
        .req_headers
        .push(("content-encoding".into(), "gzip".into()));
    source.capture.grpc.as_mut().unwrap().web_http_decoded = true;
    let mut editor = Editor::new(&source, Current::default(), 0).unwrap();
    let target = editor.prepare().unwrap();
    assert_eq!(target.body(), source.req_body);
    assert!(!target.request.headers().contains_key("content-encoding"));
}

#[tokio::test]
async fn native_replay_uses_h2c_and_keeps_response_trailers_and_recording() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let source = session(
        &host,
        "application/grpc+proto",
        vec![0, 0, 0, 0, 2, 8, 1, 0, 0, 0, 0, 2, 8, 2],
    );
    let store = Arc::new(Store::new());
    let mut repeat = Repeat::default();
    repeat.open_rpc(&source, Current::default(), 1).unwrap();
    let editor = repeat.rpc.as_mut().unwrap();
    let draft = editor.draft.as_mut().unwrap();
    assert_eq!(draft.text, "08 02");
    draft.text = "08 96 01".into();
    repeat.target = editor.prepare();
    repeat.start(&store);
    assert!(!repeat.running());
    let release = Arc::new(tokio::sync::Notify::new());
    let event = release.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(
                TokioIo::new(stream),
                service_fn(move |req: Request<Incoming>| {
                    let event = event.clone();
                    async move {
                        assert_eq!(req.version(), Version::HTTP_2);
                        assert_eq!(req.uri().path(), "/demo.Echo/Run");
                        assert_eq!(req.headers()["te"], "trailers");
                        for key in ["authorization", "cookie", "content-md5"] {
                            assert!(!req.headers().contains_key(key));
                        }
                        let data = req.into_body().collect().await.unwrap().to_bytes();
                        assert_eq!(
                            data.as_ref(),
                            [0, 0, 0, 0, 2, 8, 1, 0, 0, 0, 0, 3, 8, 150, 1]
                        );
                        let mut fields = HeaderMap::new();
                        fields.insert("grpc-status", HeaderValue::from_static("7"));
                        fields.insert("grpc-message", HeaderValue::from_static("access%20denied"));
                        let body = Full::new(data).with_trailers(async move {
                            event.notified().await;
                            Some(Ok(fields))
                        });
                        Ok::<_, Infallible>(
                            Response::builder()
                                .header("content-type", "application/grpc+proto")
                                .body(body)
                                .unwrap(),
                        )
                    }
                }),
            )
            .await;
    });
    repeat.confirmed = true;
    repeat.start(&store);
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(rpc) = store.detail(1).and_then(|d| d.grpc) {
                if rpc.streams[1].data.len() == 15 {
                    assert!(!rpc.streams[1].done);
                    assert!(rpc.status.is_none());
                    break;
                }
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    release.notify_one();
    let id = wait(&mut repeat, 7).await;
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    let rpc = store.detail(id).unwrap().grpc.unwrap();
    assert_eq!(rpc.status, Some(7));
    assert_eq!(rpc.message, "access denied");
    assert_eq!(rpc.streams[1].data, rpc.streams[0].data);
    assert_eq!(rpc.streams[0].data.len(), 15);
    assert_eq!(source.req_body.len(), 14);
    assert!(store
        .inspect(id, |s| s.capture.tools.contains("RPC 重发")
            && s.has_error())
        .unwrap());
}

#[tokio::test]
async fn web_json_replay_preserves_base64_and_extracts_final_status() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let mime = "application/grpc-web-text+json";
    let source = session(&host, mime, STANDARD.encode(b"\0\0\0\0\x02{}").into_bytes());
    let mut repeat = Repeat::default();
    let store = Arc::new(Store::new());
    repeat.open_rpc(&source, Current::default(), 0).unwrap();
    let editor = repeat.rpc.as_mut().unwrap();
    editor.draft.as_mut().unwrap().text = "{".into();
    assert!(editor.prepare().is_none());
    editor.draft.as_mut().unwrap().text = r#"{"x":2}"#.into();
    repeat.target = editor.prepare();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(
                TokioIo::new(stream),
                service_fn(move |req: Request<Incoming>| async move {
                    assert_eq!(req.headers()["content-type"], mime);
                    let bytes = req.into_body().collect().await.unwrap().to_bytes();
                    let decoded = STANDARD.decode(&bytes).unwrap();
                    assert_eq!(decoded, b"\0\0\0\0\x07{\"x\":2}");
                    let mut body = bytes.to_vec();
                    body.extend(
                        STANDARD
                            .encode(b"\x80\0\0\0\x10grpc-status: 0\r\n")
                            .as_bytes(),
                    );
                    Ok::<_, Infallible>(
                        Response::builder()
                            .header("content-type", mime)
                            .body(Full::new(Bytes::from(body)))
                            .unwrap(),
                    )
                }),
            )
            .await;
    });
    repeat.confirmed = true;
    repeat.start(&store);
    let id = wait(&mut repeat, 0).await;
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    let rpc = store.detail(id).unwrap().grpc.unwrap();
    assert_eq!(rpc.status, Some(0));
    assert_eq!(rpc.streams[1].data, b"\0\0\0\0\x07{\"x\":2}");
    assert_eq!(rpc.streams[1].data, rpc.streams[0].data);
}

async fn wait(repeat: &mut Repeat, status: u32) -> u64 {
    timeout(Duration::from_secs(7), async {
        while repeat.running() {
            repeat.poll();
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(repeat.error.is_none(), "{:?}", repeat.error);
    assert_eq!(repeat.rows.len(), 1);
    let result = repeat.rows[0].outcome.as_ref().unwrap();
    assert!(result.error.is_none(), "{:?}", result.error);
    assert_eq!(result.grpc_status, Some(status));
    repeat.rows[0].id.unwrap()
}

#[test]
fn editor_switches_messages_returns_from_review_and_never_sends_without_confirmation() {
    use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect};
    let source = session(
        "test.invalid",
        "application/grpc",
        vec![0, 0, 0, 0, 2, 8, 1, 0, 0, 0, 0, 2, 8, 2],
    );
    let store = Arc::new(Store::new());
    let mut repeat = Repeat::default();
    repeat.open_rpc(&source, Current::default(), 0).unwrap();
    repeat.rpc.as_mut().unwrap().draft.as_mut().unwrap().text = "08 03".into();
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(960., 600.));
    let mut time = 0.;
    let mut draw = |r: &mut Repeat, events| {
        time += 0.1;
        ctx.run(
            RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                r.show(ctx, &store);
            },
        )
    };
    let mut click = |r: &mut Repeat, prefix: &str| {
        for _ in 0..4 {
            draw(r, vec![]);
        }
        let pos = draw(r, vec![])
            .shapes
            .into_iter()
            .find_map(|s| match s.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with(prefix) => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {prefix}"));
        assert!(screen.contains(pos));
        for pressed in [false, true, false] {
            draw(
                r,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
        }
        draw(r, vec![]);
    };
    click(&mut repeat, "下一条");
    assert_eq!(repeat.rpc.as_ref().unwrap().selected, 1);
    assert_eq!(repeat.rpc.as_ref().unwrap().messages.changed(), 1);
    click(&mut repeat, "下一步");
    assert_eq!(repeat.target.as_ref().unwrap().body()[6], 3);
    click(&mut repeat, "开始发送");
    assert!(!repeat.running());
    assert_eq!(store.len(), 0);
    click(&mut repeat, "返回编辑");
    click(&mut repeat, "全部还原");
    click(&mut repeat, "下一步");
    assert_eq!(repeat.target.as_ref().unwrap().body(), source.req_body);
    assert!(!repeat.confirmed);
    assert!(!repeat.running());
}
