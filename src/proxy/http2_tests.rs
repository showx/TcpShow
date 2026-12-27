//! Real HTTP/2 peers over a single loopback socket on each side of the proxy.
//! An origin accepting only one socket makes multiplexing failures observable.
use super::*;
use hyper::client::conn::http2;
use std::convert::Infallible;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

const LIMIT: Duration = Duration::from_secs(10);
const HTTP_2: http::Version = http::Version::HTTP_2;
const MESSAGE: &[u8] = b"\x00\x00\x00\x00\x02\x08\x01";

async fn client<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: S,
) -> http2::SendRequest<OutBody> {
    let (client, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(io))
        .await
        .unwrap();
    tokio::spawn(conn);
    client
}

struct Messages(mpsc::Receiver<Frame<Bytes>>);

impl HttpBody for Messages {
    type Data = Bytes;
    type Error = DynErr;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.0.poll_recv(cx).map(|v| v.map(Ok))
    }
}

fn messages() -> (mpsc::Sender<Frame<Bytes>>, OutBody) {
    let (tx, rx) = mpsc::channel(4);
    (tx, Messages(rx).boxed())
}

fn rpc(target: &str, body: OutBody) -> Request<OutBody> {
    Request::post(target)
        .version(HTTP_2)
        .header(header::CONTENT_TYPE, "application/grpc+proto")
        .header(header::TE, "trailers")
        .header(header::COOKIE, "a=b")
        .body(body)
        .unwrap()
}

async fn echo(req: Request<Incoming>) -> Result<Response<OutBody>, Infallible> {
    assert_eq!(req.version(), HTTP_2);
    assert_eq!(req.headers()[header::TE], "trailers");
    assert_eq!(
        req.headers()[header::HOST],
        req.uri().authority().unwrap().as_str()
    );
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, "application/grpc+proto")
        .header(
            "x-saw-cookie",
            req.headers().contains_key(header::COOKIE).to_string(),
        )
        .header(header::SET_COOKIE, "s=1");
    if let Some(v) = req.headers().get("x-edit") {
        response = response.header("x-edit", v);
    }
    if req.uri().path() == "/service/Denied" {
        return Ok(response
            .header("grpc-status", "7")
            .header("grpc-message", "denied%20by%20origin")
            .body(empty_body())
            .unwrap());
    }
    let (writer, stream) = messages();
    if req.uri().path() == "/service/Wait" {
        tokio::spawn(async move {
            let _ = writer.send(Frame::data(Bytes::from_static(MESSAGE))).await;
            writer.closed().await;
        });
        return Ok(response.body(stream).unwrap());
    }
    let mut body = req.into_body();
    tokio::spawn(async move {
        let mut trailers = HeaderMap::new();
        while let Some(Ok(frame)) = body.frame().await {
            if frame.is_trailers() {
                trailers = frame.into_trailers().unwrap();
                break;
            }
            if writer.send(frame).await.is_err() {
                return;
            }
        }
        trailers.insert("grpc-status", HeaderValue::from_static("0"));
        trailers.insert(header::SET_COOKIE, HeaderValue::from_static("t=2"));
        let _ = writer.send(Frame::trailers(trailers)).await;
    });
    Ok(response.body(stream).unwrap())
}

async fn origin(acceptor: Option<TlsAcceptor>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let io = listener.accept().await.unwrap().0;
        if let Some(tls) = acceptor {
            let io = tls.accept(io).await.unwrap();
            assert_eq!(io.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
            let _ = server::serve(io, server::Protocol::Http2, service_fn(echo)).await;
        } else {
            let _ = server::serve(io, server::Protocol::Http2, service_fn(echo)).await;
        }
    });
    addr.to_string()
}

#[tokio::test]
async fn prior_knowledge_rebuilds_host_and_joins_cookie_fields_for_h1() {
    timeout(LIMIT, async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (proxy, store, _dir) = tests::start_proxy().await;
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = origin.local_addr().unwrap();
        let service = tokio::spawn(async move {
            let mut io = origin.accept().await.unwrap().0;
            let mut lines = BufReader::new(&mut io).lines();
            let mut fields = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
                fields.push(line.to_ascii_lowercase());
            }
            io.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
            fields
        });
        let mut client = client(TcpStream::connect(proxy.addr()).await.unwrap()).await;
        let request = Request::get(format!("http://{addr}/hello%2F?a=%26"))
            .version(HTTP_2)
            .header(header::HOST, "wrong.example")
            .header(header::COOKIE, "a=1")
            .header(header::COOKIE, "b=2")
            .body(empty_body())
            .unwrap();
        let response = client.send_request(request).await.unwrap();
        assert_eq!(response.version(), HTTP_2);
        assert_eq!(response.collect().await.unwrap().to_bytes(), "ok");
        let fields = service.await.unwrap();
        assert!(fields.contains(&format!("host: {addr}")));
        assert!(fields.contains(&"cookie: a=1; b=2".to_owned()));
        assert_eq!(fields[0], "get /hello%2f?a=%26 http/1.1");
        let row = store.inspect(1, Session::clone).unwrap();
        assert_eq!(row.capture.request_version, HTTP_2);
        assert_eq!(row.capture.response_version, Some(http::Version::HTTP_11));
        assert_eq!(row.url, format!("http://{addr}/hello%2F?a=%26"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reverse_bidi_rpc_and_concurrent_trailers_only_share_one_connection() {
    timeout(LIMIT, async {
        let addr = origin(None).await;
        let store = Arc::new(Store::new());
        let effects = Effects {
            block_cookies: true,
            upload_kib: 32,
            download_kib: 32,
            ..Default::default()
        };
        let tools = NetworkTools {
            effects,
            ..Default::default()
        };
        let proxy = ProxyHandle::start(
            "127.0.0.1:0",
            None,
            store.clone(),
            watch::channel(tools).1,
            Default::default(),
        )
        .unwrap();
        let config = listeners::Config::new(
            listeners::Protocol::Http,
            "0",
            "127.0.0.1",
            addr.split_once(':').unwrap().1,
        )
        .unwrap();
        let active = proxy.listeners.start(&config);
        while !active.listening() {
            sleep(Duration::from_millis(5)).await;
        }
        let local = format!("127.0.0.1:{}", active.status().port);
        let mut client = client(TcpStream::connect(&local).await.unwrap()).await;
        let (tx, body) = messages();
        tx.send(Frame::data(Bytes::from_static(&MESSAGE[..3])))
            .await
            .unwrap();
        let mut response = client
            .send_request(rpc(&format!("http://{local}/service/Chat"), body))
            .await
            .unwrap();
        assert_eq!(response.headers()["x-saw-cookie"], "false");
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let first = response
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert_eq!(first, &MESSAGE[..3]);
        // An envelope split in the middle of its length prefix must update
        // the live inspector even when both fragments arrive within 500 ms.
        tx.send(Frame::data(Bytes::from_static(&MESSAGE[3..])))
            .await
            .unwrap();
        assert_eq!(
            response
                .frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap(),
            &MESSAGE[3..]
        );
        let live = store.inspect(1, Session::clone).unwrap();
        assert_eq!(live.req_body, MESSAGE);
        assert_eq!(live.capture.grpc.unwrap().response, MESSAGE);
        assert!(!live.capture.request_size_known && live.duration.is_none());

        // The first stream is still waiting for the second client message.
        let denied = client
            .send_request(rpc(&format!("http://{local}/service/Denied"), empty_body()))
            .await
            .unwrap();
        assert_eq!(denied.headers()["grpc-status"], "7");
        assert!(denied.collect().await.unwrap().to_bytes().is_empty());
        let second = store.inspect(2, Session::clone).unwrap();
        assert_eq!(second.grpc_status(), Some(7));
        assert_eq!(second.capture.network.unwrap().reused, Some(true));
        assert_eq!(active.status().connections, 1);

        tx.send(Frame::data(Bytes::from_static(MESSAGE)))
            .await
            .unwrap();
        let mut trailers = HeaderMap::new();
        trailers.append("x-meta-bin", HeaderValue::from_static("AQI="));
        trailers.append("x-meta-bin", HeaderValue::from_static("AwQ="));
        trailers.insert(header::COOKIE, HeaderValue::from_static("blocked=1"));
        tx.send(Frame::trailers(trailers)).await.unwrap();
        drop(tx);
        let tail = response.collect().await.unwrap();
        let fields = tail.trailers().unwrap();
        assert_eq!(fields["grpc-status"], "0");
        assert_eq!(fields.get_all("x-meta-bin").iter().count(), 2);
        assert!(!fields.contains_key(header::COOKIE) && !fields.contains_key(header::SET_COOKIE));
        assert_eq!(tail.to_bytes(), MESSAGE);
        let row = store.inspect(1, Session::clone).unwrap();
        assert!(row.duration.is_some() && row.error.is_empty());
        assert!(row.capture.request_size_known && row.capture.response_size_known);
        assert_eq!(row.url, format!("http://{addr}/service/Chat"));
        assert_eq!(row.capture.response_version, Some(HTTP_2));
        assert_eq!(row.req_body, MESSAGE.repeat(2));
        assert_eq!(row.grpc_status(), Some(0));
        let grpc = row.capture.grpc.unwrap();
        assert_eq!(grpc.request_trailers.len(), 2);
        assert_eq!(grpc.trailers.len(), 3);
        assert_eq!(grpc.response, row.req_body);
        store.set_recording(false);
        let denied = client
            .send_request(rpc(&format!("http://{local}/service/Denied"), empty_body()))
            .await
            .unwrap();
        assert_eq!(denied.headers()["x-saw-cookie"], "false");
        assert_eq!(store.len(), 2);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn h2_connect_tls_alpn_preserves_large_half_closed_upload_and_caps_only_preview() {
    timeout(LIMIT, async {
        let (acceptor, cert) = tests::test_acceptor();
        let target = origin(Some(server::acceptor((**acceptor.config()).clone()))).await;
        let dir = tempfile::tempdir().unwrap();
        let ca = Arc::new(Ca::load_or_create_in(dir.path()).unwrap());
        let store = Arc::new(Store::new());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let upstream = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let proxy = ProxyHandle::start_with_tls(
            "127.0.0.1:0",
            Some(ca.clone()),
            store.clone(),
            upstream,
            watch::channel(NetworkTools::default()).1,
            Default::default(),
        )
        .unwrap();
        let mut outer = client(TcpStream::connect(proxy.addr()).await.unwrap()).await;
        let request = Request::connect(&target)
            .version(HTTP_2)
            .body(empty_body())
            .unwrap();
        let connected = outer.send_request(request).await.unwrap();
        assert_eq!(connected.status(), StatusCode::OK);
        let tunnel = hyper::upgrade::on(connected).await.unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.cert_der().to_vec().into()).unwrap();
        let mut config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect("127.0.0.1".try_into().unwrap(), TokioIo::new(tunnel))
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        let mut client = client(tls).await;
        let wrong = client
            .send_request(rpc("https://other.invalid/service/Ping", empty_body()))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(store.len(), 0);

        let mut data = vec![0];
        data.extend_from_slice(&(DISPLAY_CAP as u32).to_be_bytes());
        data.resize(DISPLAY_CAP + 5, 123);
        let payload = Bytes::from(data);
        let req = rpc(
            &format!("https://{target}/service/Large"),
            full_body(payload.clone()),
        );
        let res = client
            .send_request(req)
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        assert_eq!(res.trailers().unwrap()["grpc-status"], "0");
        assert_eq!(res.to_bytes(), payload);
        let row = store.inspect(1, Session::clone).unwrap();
        assert_eq!(row.capture.request_version, HTTP_2);
        assert_eq!(row.capture.response_version, Some(HTTP_2));
        assert!(row.req_truncated && row.resp_truncated);
        assert_eq!(row.req_size as usize, payload.len());
        assert_eq!(row.resp_size, row.req_size);
        assert_eq!(row.req_body, payload[..DISPLAY_CAP]);
        assert_eq!(row.capture.grpc.unwrap().response, row.req_body);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelling_one_stream_inside_h2c_connect_leaves_other_rpcs_usable() {
    timeout(LIMIT, async {
        let addr = origin(None).await;
        let (proxy, store, _dir) = tests::start_proxy().await;
        let socket = TcpStream::connect(proxy.addr()).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
            .await
            .unwrap();
        tokio::spawn(conn.with_upgrades());
        let connect = Request::connect(&addr)
            .header(header::HOST, &addr)
            .body(empty_body())
            .unwrap();
        let tunnel = hyper::upgrade::on(sender.send_request(connect).await.unwrap())
            .await
            .unwrap();
        let mut client = client(TokioIo::new(tunnel)).await;
        let mut stalled = client
            .send_request(rpc(&format!("http://{addr}/service/Wait"), empty_body()))
            .await
            .unwrap();
        assert_eq!(
            stalled.frame().await.unwrap().unwrap().into_data().unwrap(),
            MESSAGE
        );
        drop(stalled);
        while store.inspect(1, |s| s.duration.is_none()) == Some(true) {
            sleep(Duration::from_millis(5)).await;
        }
        let row = store.inspect(1, Session::clone).unwrap();
        assert!(row.resp_truncated && !row.capture.response_size_known && !row.error.is_empty());
        assert_eq!(row.capture.grpc.unwrap().response, MESSAGE);
        let other = client
            .send_request(rpc(&format!("http://{addr}/service/Denied"), empty_body()))
            .await
            .unwrap();
        assert_eq!(other.headers()["grpc-status"], "7");
        assert_eq!(store.inspect(2, |s| s.grpc_status()), Some(Some(7)));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn grpc_breakpoints_edit_metadata_before_any_data_and_skip_body_rewrites() {
    use crate::breakpoints::Decision;
    use crate::rules::{
        rewrite::{Rewrite, Target},
        Action, Config, Kind, Rule, Runtime,
    };
    timeout(LIMIT, async {
        let addr = origin(None).await;
        let url = format!("http://{addr}/service/Chat");
        let uri = url.parse().unwrap();
        let runtime = Runtime::default();
        let mut config = Config::default();
        let group = config.group_mut(Kind::Breakpoint);
        group.enabled = true;
        group.rules.push(Rule::new(Kind::Breakpoint, Some(&uri)));
        let mut rewrite = Rewrite::default();
        rewrite.target = Target::Body;
        rewrite.response = true;
        rewrite.value = "must not change the gRPC payload".into();
        let mut rule = Rule::new(Kind::Rewrite, Some(&uri));
        rule.action = Action::Rewrite(vec![rewrite]);
        let group = config.group_mut(Kind::Rewrite);
        group.enabled = true;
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
        let mut client = client(TcpStream::connect(proxy.addr()).await.unwrap()).await;
        let (tx, body) = messages();
        let pending = tokio::spawn(client.send_request(rpc(&url, body)));
        for (phase, key) in [(None, "x-edit"), (Some(StatusCode::OK), "x-result")] {
            let (id, mut edit) = loop {
                if let Some(entry) = runtime.breaks.next_pending() {
                    break entry;
                }
                sleep(Duration::from_millis(5)).await;
            };
            assert_eq!(edit.status, phase);
            assert!(edit.body.is_none());
            edit.headers.insert(key, HeaderValue::from_static("edited"));
            runtime
                .breaks
                .resolve(id, Decision::Execute(Box::new(edit)));
        }
        let res = pending.await.unwrap().unwrap();
        assert_eq!(res.headers()["x-edit"], "edited");
        assert_eq!(res.headers()["x-result"], "edited");
        tx.send(Frame::data(Bytes::from_static(MESSAGE)))
            .await
            .unwrap();
        drop(tx);
        let body = res.collect().await.unwrap();
        assert_eq!(body.trailers().unwrap()["grpc-status"], "0");
        assert_eq!(body.to_bytes(), MESSAGE);
        let row = store.inspect(1, Session::clone).unwrap();
        assert!(row.capture.tools.contains("正文只读"));
        assert!(
            row.capture.tools.contains("请求重写跳过")
                && row.capture.tools.contains("响应重写跳过")
        );
        assert_eq!(row.req_body, MESSAGE);
        assert_eq!(row.capture.grpc.unwrap().response, MESSAGE);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rpc_pause_bidirectional_streaming_respects_other_h2_calls_and_trailers() {
    timeout(LIMIT, async {
        let (proxy, store, _dir) = tests::start_proxy().await;
        let addr = origin(None).await;
        let url = format!("http://{addr}/service/Chat");
        store.rpc_breaks.configure(Some(crate::grpc::pause::Rule {
            location: crate::rules::location::Location::from_uri(&url.parse().unwrap()),
            directions: [true, true],
        }));
        let mut client = client(TcpStream::connect(proxy.addr()).await.unwrap()).await;
        let (tx, body) = messages();
        let mut response = client.send_request(rpc(&url, body)).await.unwrap();
        for part in [&MESSAGE[..3], &MESSAGE[3..]] {
            tx.send(Frame::data(Bytes::from_static(part)))
                .await
                .unwrap();
        }
        let queued = || async {
            loop {
                if let Some(item) = store.rpc_breaks.queue().first() {
                    break item.clone();
                }
                sleep(Duration::from_millis(5)).await;
            }
        };
        let item = queued().await;
        assert!(!item.response);
        assert_eq!(item.stream.data, MESSAGE);
        // A pending DATA frame on this stream must not freeze multiplexing.
        let denied = client
            .send_request(rpc(&format!("http://{addr}/service/Denied"), empty_body()))
            .await
            .unwrap();
        assert_eq!(denied.headers()["grpc-status"], "7");
        let changed = vec![0, 0, 0, 0, 3, 8, 0x96, 1];
        assert!(store.rpc_breaks.decide(item.serial, Some(changed.clone())));
        let echoed = queued().await;
        assert!(echoed.response);
        assert_eq!(echoed.stream.data, changed);
        let inbound = vec![0, 0, 0, 0, 2, 8, 17];
        assert!(store
            .rpc_breaks
            .decide(echoed.serial, Some(inbound.clone())));
        assert_eq!(
            response
                .frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap(),
            inbound
        );
        tx.send(Frame::data(Bytes::from_static(MESSAGE)))
            .await
            .unwrap();
        let mut trailers = HeaderMap::new();
        trailers.insert("x-meta-bin", HeaderValue::from_static("AQI="));
        tx.send(Frame::trailers(trailers)).await.unwrap();
        drop(tx);
        let pending = queued().await;
        assert!(!pending.response);
        store.rpc_breaks.configure(None);
        let tail = response.collect().await.unwrap();
        assert_eq!(tail.trailers().unwrap()["x-meta-bin"], "AQI=");
        assert_eq!(tail.trailers().unwrap()["grpc-status"], "0");
        assert_eq!(tail.to_bytes(), MESSAGE);
        let rpc = store.detail(1).unwrap().grpc.unwrap();
        assert_eq!(rpc.edited, [1, 1]);
        assert_eq!(rpc.streams[0].data, [changed.as_slice(), MESSAGE].concat());
        assert_eq!(rpc.streams[1].data, [inbound.as_slice(), MESSAGE].concat());
        assert_eq!(store.rpc_breaks.waiting(), 0);
    })
    .await
    .unwrap();
}
