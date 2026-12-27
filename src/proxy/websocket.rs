//! HTTP/1.1 WebSocket upgrades and bidirectional frame inspection.
mod deflate;
mod relay;
use super::*;
use crate::store::{WebSocketFrame, WS_FRAME_CAP};
use tokio::io::{AsyncBufReadExt, BufReader};
#[cfg(test)]
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

fn token(headers: &HeaderMap, key: HeaderName, expected: &str) -> bool {
    headers.get_all(key).iter().any(|v| {
        v.to_str().is_ok_and(|s| {
            s.split(',')
                .any(|item| item.trim().eq_ignore_ascii_case(expected))
        })
    })
}

pub(super) fn is_upgrade(request: &Request<Incoming>) -> bool {
    token(request.headers(), header::UPGRADE, "websocket")
        && token(request.headers(), header::CONNECTION, "upgrade")
}

fn upgrade_headers(original: &HeaderMap) -> HeaderMap {
    let mut headers = cleaned_headers(original);
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::SEC_WEBSOCKET_EXTENSIONS);
    headers
}

fn http_uri(uri: Uri) -> Result<Uri, &'static str> {
    let scheme = match uri.scheme_str() {
        Some("http" | "https") => return Ok(uri),
        Some("ws") => http::uri::Scheme::HTTP,
        Some("wss") => http::uri::Scheme::HTTPS,
        _ => return Err("WebSocket 目标协议无效"),
    };
    let mut parts = uri.into_parts();
    parts.scheme = Some(scheme);
    Uri::from_parts(parts).map_err(|_| "WebSocket 目标地址无效")
}

impl State {
    // Some clients use CONNECT even for ws://. Look ahead without consuming
    // any part of the TLS ClientHello or of the plaintext Upgrade request.
    pub(super) async fn tls_or_websocket(
        &self,
        upgraded: Upgraded,
        hostport: &str,
    ) -> Option<BufReader<TokioIo<Upgraded>>> {
        let mut stream = BufReader::with_capacity(1, TokioIo::new(upgraded));
        if !matches!(stream.fill_buf().await, Ok([b'G', ..])) {
            return Some(stream);
        }
        let service = service_fn(|mut req: Request<Incoming>| {
            let state = self.clone();
            async move {
                // Pin both the request URI and Host to the CONNECT authority.
                let uri = Uri::builder()
                    .scheme("http")
                    .authority(hostport)
                    .path_and_query(path_of(req.uri()))
                    .build();
                let mut response = match uri {
                    Ok(uri)
                        if is_upgrade(&req)
                            && !is_check_host(&host_only(hostport))
                            && !is_check_request(req.uri(), req.headers()) =>
                    {
                        *req.uri_mut() = uri;
                        req.headers_mut().remove(header::HOST);
                        state.websocket(req, false).await
                    }
                    _ => text_response(
                        StatusCode::BAD_REQUEST,
                        "CONNECT 后的明文请求仅支持 WebSocket 握手",
                    ),
                };
                if response.status() != StatusCode::SWITCHING_PROTOCOLS {
                    response
                        .headers_mut()
                        .insert(header::CONNECTION, HeaderValue::from_static("close"));
                }
                Ok::<_, std::convert::Infallible>(response)
            }
        });
        let _ = http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades()
            .await;
        None
    }

    pub(super) async fn websocket(
        &self,
        mut req: Request<Incoming>,
        mitm: bool,
    ) -> Response<OutBody> {
        let started = Instant::now();
        if req.method() != Method::GET
            || req.version() != http::Version::HTTP_11
            || !req.body().is_end_stream()
            || !req.headers().contains_key(header::SEC_WEBSOCKET_KEY)
            || !req.headers().contains_key(header::SEC_WEBSOCKET_VERSION)
        {
            return text_response(
                StatusCode::BAD_REQUEST,
                "WebSocket 握手需要不带正文的 HTTP/1.1 GET、Sec-WebSocket-Key 和版本号",
            );
        }
        let uri = match absolute_uri(req.uri(), req.headers(), mitm)
            .and_then(|uri| http_uri(uri).map_err(str::to_owned))
        {
            Ok(uri) => uri,
            Err(err) => return text_response(StatusCode::BAD_REQUEST, &err),
        };
        let config = self.rules.snapshot();
        let record = config.should_record(&uri);
        if config.blocked(&uri) {
            return self.block(&req, &uri, record).await;
        }
        let url = uri.to_string();
        let client_upgrade = hyper::upgrade::on(&mut req);
        let mut headers = upgrade_headers(req.headers());
        let offer = deflate::offer(req.headers(), &mut headers);
        let effects = Effects {
            upload_kib: 0,
            download_kib: 0,
            ..self.tools.borrow().matching(&uri)
        };
        effects.request(&Method::GET, &mut headers);
        let mut capture = CaptureMeta::new(req.version());
        let dns = self.dns.snapshot();
        if intercept::resolved_loopback(&uri, self.listen_port, &dns) {
            return text_response(
                StatusCode::BAD_GATEWAY,
                "自定义 DNS 目标指向 TcpShow 主代理",
            );
        }
        let client = self.clients.select(dns.clone(), true, false);
        capture.tools = [
            Some(effects.summary()),
            self.socks_label.map(str::to_owned),
            dns.note(&uri),
        ]
        .into_iter()
        .flatten()
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        if record && self.store.recording() {
            self.source.associate(&self.store, &uri, &mut capture).await;
        }
        capture.request_ready_after = started.elapsed();
        let id = if record {
            self.store.begin(Session {
                id: 0,
                updated: 0,
                capture,
                scheme: uri.scheme_str().unwrap_or("http").into(),
                method: "GET".into(),
                host: display_host(&uri),
                path: path_of(&uri),
                url: uri.to_string(),
                status: 0,
                content_type: "websocket".into(),
                req_headers: with_host(pretty_headers(&headers), host_header(&uri, &headers)),
                resp_headers: Vec::new(),
                req_body: Vec::new(),
                req_display: String::new(),
                resp_display: String::new(),
                req_truncated: false,
                resp_truncated: false,
                req_size: 0,
                resp_size: 0,
                duration: None,
                error: String::new(),
            })
        } else {
            None
        };
        let mut pending = PendingRequest {
            store: &self.store,
            id,
            started,
        };
        let mut upstream = Request::new(empty_body());
        *upstream.uri_mut() = uri;
        *upstream.headers_mut() = headers;
        if effects.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(effects.delay_ms.into())).await;
        }
        let mut response = match tokio::time::timeout(
            Duration::from_secs(45),
            timing::send_upstream(&self.store, &client, upstream, id, started),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => {
                let message = friendly_error(&format!("{:#}", anyhow::Error::new(err)));
                pending.fail(&message);
                return text_response(StatusCode::BAD_GATEWAY, &message);
            }
            Err(_) => {
                let message = "等待 WebSocket 握手超时";
                pending.fail(message);
                return text_response(StatusCode::GATEWAY_TIMEOUT, message);
            }
        };
        effects.response(response.headers_mut());
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            // The origin may refuse the upgrade with a regular HTTP response.
            let response = response.map(|body| body.map_err(|e| Box::new(e) as DynErr).boxed());
            return self.observe_response(
                response,
                pending.id.take(),
                started,
                effects,
                started.elapsed(),
                None,
            );
        }
        if !token(response.headers(), header::UPGRADE, "websocket")
            || !token(response.headers(), header::CONNECTION, "upgrade")
            || !response
                .headers()
                .contains_key(header::SEC_WEBSOCKET_ACCEPT)
        {
            let message = "上游未返回有效的 WebSocket 握手";
            pending.fail(message);
            return text_response(StatusCode::BAD_GATEWAY, message);
        }
        let mut headers = upgrade_headers(response.headers());
        let compression = match offer.accept(response.headers(), &mut headers) {
            Ok(settings) => settings,
            Err(err) => {
                pending.fail(&err.to_string());
                return text_response(StatusCode::BAD_GATEWAY, &err.to_string());
            }
        };
        let edits = id.map(|id| self.store.ws.register(id, url));
        if let Some(id) = id {
            self.store.finish(id, |s| {
                s.status = 101;
                s.capture.response_version = Some(response.version());
                s.capture
                    .response_headers_after
                    .get_or_insert(started.elapsed());
                s.capture.websocket = Some(Box::default());
                s.resp_headers = pretty_headers(&headers);
            });
        }
        let server_upgrade = hyper::upgrade::on(response);
        let mut capture = pending.id.take().map(|id| Capture {
            store: Arc::clone(&self.store),
            id,
            started,
            error: Some("代理已停止，WebSocket 连接中断".into()),
        });
        tokio::spawn(async move {
            let result = async {
                let (client, server) = tokio::try_join!(client_upgrade, server_upgrade)?;
                let (client, server) = (TokioIo::new(client), TokioIo::new(server));
                if let (Some(active), Some((_registration, to_server, to_client))) =
                    (capture.as_ref(), edits)
                {
                    tunnel(client, server, active, compression, to_server, to_client).await?;
                } else {
                    let (mut client, mut server) = (client, server);
                    tokio::io::copy_bidirectional(&mut client, &mut server).await?;
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Some(active) = &mut capture {
                active.error = result.err().map(|err| format!("WebSocket 连接中断：{err}"));
            }
        });
        let mut response = Response::new(empty_body());
        *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        *response.headers_mut() = headers;
        response
    }
}

// The proxy runtime is dropped on restart. Finalize even if Tokio cancels
// the upgrade task while the socket is still active.
struct Capture {
    store: Arc<Store>,
    id: u64,
    started: Instant,
    error: Option<String>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.store.finish(self.id, |s| {
            s.duration = Some(self.started.elapsed());
            s.capture.response_size_known = self.error.is_none();
            if let Some(err) = self.error.take() {
                s.error = err;
            }
        });
    }
}

async fn tunnel(
    client: TokioIo<Upgraded>,
    server: TokioIo<Upgraded>,
    capture: &Capture,
    compression: Option<deflate::Negotiated>,
    to_server: relay::Inbox,
    to_client: relay::Inbox,
) -> std::io::Result<()> {
    let (cr, cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let closing = AtomicBool::new(false);
    let send = relay::relay(cr, sw, capture, true, compression, to_server, &closing);
    let receive = relay::relay(sr, cw, capture, false, compression, to_client, &closing);
    tokio::pin!(send, receive);
    // Allow a final Close reply after EOF but don't indefinitely retain a
    // connection if the other endpoint ignores the half close.
    let grace = Duration::from_secs(3);
    let partial = tokio::select! {
        result = &mut send => {
            let sent = result?;
            tokio::time::timeout(grace, receive).await?? || sent
        }
        result = &mut receive => {
            let received = result?;
            tokio::time::timeout(grace, send).await?? || received
        }
    };
    // Report a truncated frame only after the other direction has drained.
    if partial {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn preview(bytes: &[u8], opcode: u8, text: bool, truncated: bool) -> (Arc<str>, bool) {
    use std::fmt::Write;
    if opcode == 8 && bytes.len() >= 2 {
        let code = u16::from_be_bytes([bytes[0], bytes[1]]);
        if let Ok(reason) = std::str::from_utf8(&bytes[2..]) {
            return (format!("{code} {reason}").trim_end().into(), false);
        }
    } else if text || matches!(opcode, 9 | 10) {
        match std::str::from_utf8(bytes) {
            Ok(message) => return (message.into(), false),
            Err(err) if truncated && err.error_len().is_none() => {
                // The preview boundary can fall in a multibyte character.
                let prefix = std::str::from_utf8(&bytes[..err.valid_up_to()]).unwrap();
                return (prefix.into(), false);
            }
            Err(_) => {}
        }
    }
    let mut hex = String::with_capacity(bytes.len() * 3);
    for b in bytes {
        if !hex.is_empty() {
            hex.push(' ');
        }
        write!(hex, "{b:02x}").unwrap();
    }
    (hex.into(), true)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{start_proxy, test_acceptor};
    use super::*;

    fn masked(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [2, 4, 6, 8];
        let mut bytes = vec![kind];
        match payload.len() {
            0..=125 => bytes.push(0x80 | payload.len() as u8),
            126..=65535 => {
                bytes.push(0xfe);
                bytes.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            _ => {
                bytes.push(0xff);
                bytes.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            }
        }
        bytes.extend_from_slice(&mask);
        bytes.extend(payload.iter().enumerate().map(|(i, b)| *b ^ mask[i % 4]));
        bytes
    }

    fn handshake(client: &reqwest::Client, uri: &str) -> reqwest::RequestBuilder {
        client
            .get(uri)
            .header(header::CONNECTION, "keep-alive, Upgrade")
            .header(header::UPGRADE, "WebSocket")
            .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_EXTENSIONS, "permessage-deflate")
            .header(header::SEC_WEBSOCKET_PROTOCOL, "chat")
            .header(header::COOKIE, "example=client")
    }

    async fn headers(stream: &mut (impl AsyncRead + Unpin)) -> String {
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(stream.read_u8().await.unwrap());
            assert!(bytes.len() < 16384);
        }
        String::from_utf8(bytes).unwrap().to_ascii_lowercase()
    }

    async fn origin(mut stream: impl AsyncRead + AsyncWrite + Unpin) {
        let req = headers(&mut stream).await;
        assert!(req.starts_with("get /chat?id=2 http/1.1"), "{req}");
        assert!(req.contains("sec-websocket-protocol: chat"));
        assert!(req.contains("sec-websocket-extensions: permessage-deflate"));
        assert!(!req.contains("cookie"));
        // Combine the upgrade and first frame in one write to test read-ahead.
        stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\nSec-WebSocket-Protocol: chat\r\nSet-Cookie: a=b\r\n\r\n\x81\x02hi").await.unwrap();
        for text in ["ok", "not recorded", "again"] {
            let expected = masked(0x81, text.as_bytes());
            let mut actual = vec![0; expected.len()];
            stream.read_exact(&mut actual).await.unwrap();
            assert_eq!(actual, expected);
            stream.write_all(b"\x82\x02\x00\xff").await.unwrap();
        }
        let mut close = [0; 8];
        stream.read_exact(&mut close).await.unwrap();
        assert_eq!(close.as_slice(), masked(0x88, &[3, 232]));
        stream.write_all(b"\x88\x02\x03\xe8").await.unwrap();
        stream.shutdown().await.unwrap();
    }

    async fn verify_tunnel(tls: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (acceptor, cert) = test_acceptor();
        let origin = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if tls {
                origin(acceptor.accept(stream).await.unwrap()).await;
            } else {
                origin(stream).await;
            }
        });
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let client_tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let dir = tempfile::tempdir().unwrap();
        let ca = Arc::new(Ca::load_or_create_in(dir.path()).unwrap());
        let store = Arc::new(Store::new());
        let mut tools = NetworkTools::default();
        tools.effects.block_cookies = true;
        let proxy = ProxyHandle::start_with_tls(
            "127.0.0.1:0",
            Some(ca.clone()),
            store.clone(),
            client_tls,
            watch::channel(tools).1,
            Default::default(),
        )
        .unwrap();
        let client = reqwest::Client::builder()
            .http1_only()
            .proxy(reqwest::Proxy::all(format!("http://{}", proxy.addr())).unwrap())
            .tls_built_in_root_certs(false)
            .add_root_certificate(reqwest::Certificate::from_der(ca.cert_der()).unwrap())
            .build()
            .unwrap();
        let scheme = if tls { "https" } else { "http" };
        let response = handshake(&client, &format!("{scheme}://{addr}/chat?id=2"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(response.headers()[header::SEC_WEBSOCKET_PROTOCOL], "chat");
        let mut stream = response.upgrade().await.unwrap();
        let mut buf = [0; 4];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"\x81\x02hi");
        for (i, text) in ["ok", "not recorded", "again"].iter().enumerate() {
            store.set_recording(i != 1);
            stream
                .write_all(&masked(0x81, text.as_bytes()))
                .await
                .unwrap();
            stream.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"\x82\x02\x00\xff");
        }
        let detail = store.detail(1).unwrap();
        let log = detail.websocket.unwrap();
        assert_eq!(log.total, 5);
        assert_eq!(log.frames[0].preview.as_ref(), "hi");
        assert!(log.frames[1].outbound);
        assert_eq!(log.frames[1].preview.as_ref(), "ok");
        assert!(!log.frames[2].outbound);
        assert_eq!(log.frames[2].preview.as_ref(), "00 ff");
        assert_eq!(log.frames[3].preview.as_ref(), "again");
        assert_eq!(store.filtered("type:websocket status:101").len(), 1);
        assert!(detail.tools.contains("Cookie"));
        stream.write_all(&masked(0x88, &[3, 232])).await.unwrap();
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"\x88\x02\x03\xe8");
        stream.shutdown().await.unwrap();
        origin.await.unwrap();
        while store.inspect(1, |s| s.duration.is_none()).unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let path = dir.path().join("ws.tcpshow");
        store.save_archive(&[1], &path).unwrap();
        let loaded = Store::open_archive(&path).unwrap().detail(1).unwrap();
        assert!(loaded.error.is_empty(), "{}", loaded.error);
        let log = loaded.websocket.unwrap();
        assert_eq!(log.total, 7);
        assert_eq!(log.frames[6].preview.as_ref(), "1000");
    }

    #[tokio::test]
    async fn captures_live_frames_and_saves_snapshots_for_ws_and_wss() {
        for tls in [false, true] {
            tokio::time::timeout(Duration::from_secs(10), verify_tunnel(tls))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn plaintext_connect_accepts_only_websocket_upgrades_to_the_tunnel_host() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let origin = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let req = headers(&mut stream).await;
                assert!(req.starts_with("get /chat http/1.1"));
                assert!(req.contains(&format!("host: {addr}\r\n")));
                stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n\x88\x02\x03\xe8").await.unwrap();
                let mut close = [0; 8];
                stream.read_exact(&mut close).await.unwrap();
                assert_eq!(close.as_slice(), masked(0x88, &[3, 232]));
            });
            let (proxy, store, _dir) = start_proxy().await;
            let connect = format!("CONNECT {addr} HTTP/1.1\r\nHost: {addr}\r\n\r\n");
            for upgrade in [false, true] {
                let mut client = tokio::net::TcpStream::connect(proxy.addr()).await.unwrap();
                client.write_all(connect.as_bytes()).await.unwrap();
                assert!(headers(&mut client).await.starts_with("http/1.1 200"));
                if !upgrade {
                    client.write_all(b"GET / HTTP/1.1\r\nHost: ignored.invalid\r\n\r\n").await.unwrap();
                    assert!(headers(&mut client).await.starts_with("http/1.1 400"));
                    assert_eq!(store.len(), 0);
                    continue;
                }
                client.write_all(b"GET /chat HTTP/1.1\r\nHost: ignored.invalid\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").await.unwrap();
                let response = headers(&mut client).await;
                assert!(response.starts_with("http/1.1 101"));
                assert!(response.contains("connection: upgrade\r\n"), "{response}");
                let mut close = [0; 4];
                client.read_exact(&mut close).await.unwrap();
                assert_eq!(&close, b"\x88\x02\x03\xe8");
                client.write_all(&masked(0x88, &[3, 232])).await.unwrap();
                client.shutdown().await.unwrap();
            }
            origin.await.unwrap();
            let detail = store.detail(1).unwrap();
            assert_eq!(detail.url, format!("http://{addr}/chat"));
            assert_eq!(detail.websocket.unwrap().total, 2);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stopping_proxy_marks_a_live_ws_session_complete() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (mut proxy, store, _dir) = start_proxy().await;
            let mut client = tokio::net::TcpStream::connect(proxy.addr()).await.unwrap();
            let get = format!("GET ws://{addr}/events HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n");
            client.write_all(get.as_bytes()).await.unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            assert!(headers(&mut stream).await.starts_with("get /events http/1.1"));
            stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n").await.unwrap();
            assert!(headers(&mut client).await.starts_with("http/1.1 101"));
            proxy.stop();
            let stopped = store.inspect(1, |s| s.duration.is_some() && s.error.contains("代理已停止"));
            assert_eq!(stopped, Some(true));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rejected_upgrade_remains_an_http_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}/chat", listener.local_addr().unwrap());
        let origin = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            headers(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 6\r\n\r\ndenied")
                .await
                .unwrap();
        });
        let (proxy, store, _dir) = start_proxy().await;
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{}", proxy.addr())).unwrap())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = handshake(&client, &uri).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.text().await.unwrap(), "denied");
        origin.await.unwrap();
        let detail = store.detail(1).unwrap();
        assert!(detail.websocket.is_none());
        assert_eq!(detail.resp_body_full, "denied");
    }
}
