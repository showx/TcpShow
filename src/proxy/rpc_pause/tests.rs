use super::*;
use crate::grpc::pause::{Broker, Item, Rule};
use crate::rules::location::Location;
use std::convert::Infallible;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

const ONE: &[u8] = b"\0\0\0\0\x02\x08\x01";
const TWO: &[u8] = b"\0\0\0\0\x03\x08\x96\x01";
const END: &[u8] = b"\x80\0\0\0\x10grpc-status: 0\r\n";
fn route(broker: &Broker, url: &str) {
    broker.configure(Some(Rule {
        location: Location::from_uri(&url.parse().unwrap()),
        directions: [true, true],
    }));
}
async fn next(broker: &Broker) -> Arc<Item> {
    loop {
        if let Some(item) = broker.queue().first() {
            return item.clone();
        }
        sleep(Duration::from_millis(4)).await;
    }
}

#[tokio::test]
async fn rpc_pause_web_binary_and_text_modify_both_directions_preserve_real_trailer() {
    timeout(Duration::from_secs(12), async {
        let (proxy, store, _dir) = super::super::tests::start_proxy().await;
        for (index, text) in [false, true].into_iter().enumerate() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let url = format!("http://{addr}/echo.Call/Go");
            route(&store.rpc_breaks, &url);
            let mime = if text {
                "application/grpc-web-text+proto"
            } else {
                "application/grpc-web+proto"
            };
            let origin = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(move |request: Request<Incoming>| async move {
                            assert!(!request.headers().contains_key("content-length"));
                            let body = request.collect().await.unwrap().to_bytes();
                            let expected = if text {
                                STANDARD.encode(TWO).into_bytes()
                            } else {
                                TWO.to_vec()
                            };
                            assert_eq!(body, expected);
                            let reply = [TWO, END].concat();
                            let payload = if text {
                                STANDARD.encode(reply).into_bytes()
                            } else {
                                reply
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .header("content-type", mime)
                                    .header("content-length", payload.len().to_string())
                                    .header("etag", "old")
                                    .body(Full::new(Bytes::from(payload)))
                                    .unwrap(),
                            )
                        }),
                    )
                    .await;
            });
            let io = TcpStream::connect(proxy.addr()).await.unwrap();
            let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
                .await
                .unwrap();
            tokio::spawn(connection);
            let payload = if text {
                [STANDARD.encode(&ONE[..1]), STANDARD.encode(&ONE[1..])]
                    .concat()
                    .into_bytes()
            } else {
                ONE.to_vec()
            };
            let request = Request::post(url)
                .header("host", addr.to_string())
                .header("content-type", mime)
                .header("content-length", payload.len().to_string())
                .body(full_body(payload.into()))
                .unwrap();
            let pending = tokio::spawn(async move {
                let response = sender.send_request(request).await.unwrap();
                assert!(!response.headers().contains_key("etag"));
                assert!(!response.headers().contains_key("content-length"));
                response.collect().await.unwrap().to_bytes()
            });
            let req = next(&store.rpc_breaks).await;
            assert!(!req.response);
            assert_eq!(req.stream.data, ONE);
            store.rpc_breaks.decide(req.serial, Some(TWO.to_vec()));
            let resp = next(&store.rpc_breaks).await;
            assert!(resp.response);
            assert_eq!(resp.stream.data, TWO);
            store.rpc_breaks.decide(resp.serial, Some(ONE.to_vec()));
            let raw = pending.await.unwrap();
            let headers = vec![("content-type".into(), mime.into())];
            assert_eq!(
                crate::grpc::web_trailers(&headers, &raw),
                [("grpc-status".into(), "0".into())]
            );
            if !text {
                assert_eq!(raw, [ONE, END].concat());
            }
            let exchange = store.detail(index as u64 + 1).unwrap().grpc.unwrap();
            assert_eq!(exchange.streams[0].data, TWO);
            assert_eq!(exchange.streams[1].data, ONE);
            assert_eq!(exchange.status, Some(0));
            assert_eq!(exchange.edited, [1, 1]);
            origin.abort();
        }
    })
    .await
    .unwrap();
}

#[test]
fn rpc_pause_web_text_byte_fragmentation_preserves_raw_when_unedited() {
    let mut wire = Wire {
        text: true,
        ..Default::default()
    };
    let plain = [ONE, ONE, TWO, ONE, END].concat();
    let raw = [STANDARD.encode(&plain[..1]), STANDARD.encode(&plain[1..])].join(" \r\n");
    let mut out = Vec::new();
    let mut count = 0;
    let mut bypass = false;
    for &b in raw.as_bytes() {
        if bypass {
            out.push(b);
            continue;
        }
        let mut fragment = Bytes::copy_from_slice(&[b]);
        match wire.feed(&mut fragment, false) {
            Step::Bypass => {
                out.extend(&wire.raw);
                out.extend(fragment);
                bypass = true;
            }
            Step::More => {}
            Step::Complete(len) => {
                out.extend(wire.finish(len, None));
                count += 1;
            }
        }
    }
    assert_eq!(count, 4);
    assert_eq!(out, raw.as_bytes());
}

#[tokio::test]
async fn rpc_pause_invalid_oversized_truncated_and_http_compressed_streams_do_not_wait() {
    let store = Arc::new(Store::new());
    let uri: Uri = "https://x.test/demo/Method".parse().unwrap();
    let s = crate::store::tests::sample("POST", "x.test", "/demo/Method", &uri.to_string());
    let id = store.begin(s).unwrap();
    assert!(store.rpc_breaks.route(&uri).is_none());
    route(&store.rpc_breaks, &uri.to_string());
    assert!(store
        .rpc_breaks
        .route(&"https://x.test/other".parse().unwrap())
        .is_none());
    let selected = store.rpc_breaks.route(&uri).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("application/grpc"));
    headers.insert("content-encoding", HeaderValue::from_static("br"));
    assert!(selected.lane(id, false, &headers).is_none());
    headers.remove("content-encoding");
    for data in [
        vec![0, 0, 0, 0, 2, 1],
        vec![0, 0, 3, 0, 0],
        vec![2, 0, 0, 0, 1, 0],
        vec![1, 0, 0, 0, 2, 0, 1],
    ] {
        let lane = selected.lane(id, false, &headers).unwrap();
        let body = wrap(full_body(data.clone().into()), &mut headers, &store, lane);
        let out = timeout(Duration::from_secs(2), body.collect())
            .await
            .unwrap()
            .unwrap()
            .to_bytes();
        assert_eq!(out, data);
    }
    assert_eq!(store.rpc_breaks.waiting(), 0);
}
