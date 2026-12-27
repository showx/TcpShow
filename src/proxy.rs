#[cfg(test)]
mod breakpoint_tests;
#[cfg(test)]
mod dns_tests;
#[cfg(test)]
mod http2_tests;
mod intercept;
pub(crate) mod listeners;
pub(crate) mod mirror;
mod rpc_pause;
mod server;
pub(crate) mod socks;
mod streaming;
mod timing;
pub use listeners::Listeners;
pub(crate) use timing::RepeatClient;
#[cfg(test)]
mod policy_tests;
#[cfg(test)]
mod rule_tests;
mod tools;
mod websocket;
#[cfg(test)]
mod ws_edit_tests;
pub use tools::{Effects, NetworkTools};
use tools::{Paced, UploadDelay};

use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use bytes::Bytes;
use http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body as HttpBody, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::upgrade::Upgraded;
use hyper::{Request, Response};
use hyper_rustls::{ConfigBuilderExt, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::ClientConfig;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;

use crate::ca::{install_crypto, Ca};
use crate::guide;
use crate::phone::{Connection as PhoneConnection, Event as PhoneEvent, Peers, PhonePeer};
use crate::store::{decode_for_display, CaptureMeta, Session, Store, DISPLAY_CAP};

const BUFFER_CAP: usize = 8 * 1024 * 1024;

type DynErr = Box<dyn std::error::Error + Send + Sync>;
type OutBody = http_body_util::combinators::BoxBody<Bytes, DynErr>;
type Connector = hyper_rustls::HttpsConnector<timing::Tcp>;
type HttpClient = Client<Connector, OutBody>;

pub struct ProxyHandle {
    pub(crate) listeners: Listeners,
    pub(crate) socks: socks::Socks,
    addr: String,
    shutdown: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
    running: Arc<AtomicBool>,
    peers: Arc<Peers>,
}

impl ProxyHandle {
    pub fn start(
        addr: &str,
        ca: Option<Arc<Ca>>,
        store: Arc<Store>,
        tools: watch::Receiver<NetworkTools>,
        rules: crate::rules::Runtime,
    ) -> anyhow::Result<Self> {
        install_crypto();
        let tls = ClientConfig::builder()
            .with_native_roots()
            .context("无法读取系统信任的上游证书")?
            .with_no_client_auth();
        Self::start_with_tls(addr, ca, store, tls, tools, rules)
    }

    fn start_with_tls(
        addr: &str,
        ca: Option<Arc<Ca>>,
        store: Arc<Store>,
        tls: ClientConfig,
        tools: watch::Receiver<NetworkTools>,
        rules: crate::rules::Runtime,
    ) -> anyhow::Result<Self> {
        let (listeners, listener_runner) = Listeners::new();
        let (socks, socks_runner) = socks::Socks::new();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (shutdown, shutdown_rx) = watch::channel(false);
        let running = Arc::new(AtomicBool::new(false));
        let running_thread = Arc::clone(&running);
        let peers = Arc::new(Peers::default());
        let listener_peers = Arc::clone(&peers);
        let addr = addr.to_string();
        let thread = std::thread::Builder::new()
            .name("tcpshow-proxy".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(err)));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let listener = match TcpListener::bind(&addr).await {
                        Ok(listener) => listener,
                        Err(err) => {
                            let _ = ready_tx.send(Err(err.into()));
                            return;
                        }
                    };
                    let bound = match listener.local_addr() {
                        Ok(addr) => addr.to_string(),
                        Err(err) => {
                            let _ = ready_tx.send(Err(err.into()));
                            return;
                        }
                    };
                    running_thread.store(true, Ordering::Relaxed);
                    let _ = ready_tx.send(Ok(bound));
                    let listen_port = listener.local_addr().map(|addr| addr.port()).unwrap_or(0);
                    let state = State {
                        source: Default::default(),
                        dns: store.dns.clone(),
                        clients: Clients::new(tls),
                        socks_label: None,
                        ca,
                        store,
                        listen_port,
                        peers: listener_peers,
                        tools,
                        rules,
                    };
                    tokio::spawn(listener_runner.run(state.clone()));
                    tokio::spawn(socks_runner.run(state.clone()));
                    if let Err(err) = serve(listener, state, shutdown_rx).await {
                        eprintln!("TcpShow: 代理退出: {err}");
                    }
                    running_thread.store(false, Ordering::Relaxed);
                });
            })
            .context("无法启动代理线程")?;
        let bound = ready_rx.recv().context("代理线程没有返回监听地址")??;
        Ok(Self {
            addr: bound,
            listeners,
            socks,
            shutdown,
            thread: Some(thread),
            running,
            peers,
        })
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    pub fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn phone_peers_for(&self, local_ip: Ipv4Addr) -> Vec<PhonePeer> {
        self.peers.for_interface(local_ip)
    }

    pub fn reset_phone_peers(&self) {
        self.peers.reset();
    }

    pub fn stop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.running.store(false, Ordering::Relaxed);
        self.reset_phone_peers();
    }
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone)]
struct State {
    source: crate::process::Source,
    dns: crate::dns::Overrides,
    clients: Clients,
    socks_label: Option<&'static str>,
    rules: crate::rules::Runtime,
    ca: Option<Arc<Ca>>,
    store: Arc<Store>,
    listen_port: u16,
    peers: Arc<Peers>,
    tools: watch::Receiver<NetworkTools>,
}

async fn serve(
    listener: TcpListener,
    state: State,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(_) => continue,
                };
                let remote = stream.local_addr().ok()
                    .and_then(|local| state.peers.connection(peer.ip(), local.ip()));
                tokio::spawn(serve_connection(stream, state.clone(), remote));
            }
        }
    }
    Ok(())
}

async fn serve_connection(
    stream: tokio::net::TcpStream,
    mut state: State,
    peer: Option<PhoneConnection>,
) {
    if let (Ok(remote), Ok(local)) = (stream.peer_addr(), stream.local_addr()) {
        state.source = crate::process::Source::new(remote, local);
    }
    let service = service_fn(move |req| {
        let state = state.clone();
        async move { Ok::<_, std::convert::Infallible>(state.handle(req, peer).await) }
    });
    if let Err(err) = server::serve(stream, server::Protocol::Plain, service).await {
        let text = err.to_string();
        if !text.contains("connection closed") && !text.contains("reset") {
            eprintln!("TcpShow: 连接结束: {text}");
        }
    }
}

impl State {
    async fn handle(
        &self,
        req: Request<Incoming>,
        peer: Option<PhoneConnection>,
    ) -> Response<OutBody> {
        if req.method() != Method::CONNECT {
            if let Some(page) =
                guide::classify(req.method(), req.uri(), req.headers(), self.listen_port)
            {
                let seen = guide::seen_host(req.uri(), req.headers());
                let der = self.ca.as_ref().map(|ca| ca.cert_der().to_vec());
                let pem = self.ca.as_ref().and_then(|ca| ca.cert_pem());
                let doc = guide::render(
                    page,
                    &seen,
                    self.listen_port,
                    der.as_deref(),
                    pem.as_deref(),
                );
                if *req.method() == Method::GET && doc.status == 200 {
                    match page {
                        guide::Page::Home => self.peers.record(peer, PhoneEvent::Guide),
                        guide::Page::Cert | guide::Page::Pem | guide::Page::Profile => {
                            self.peers.record(peer, PhoneEvent::Certificate);
                        }
                        _ => {}
                    }
                }
                return document_response(doc);
            }
        }
        if req.method() == Method::CONNECT {
            return self.handle_connect(req, peer);
        }
        let explicit = matches!(req.uri().scheme_str(), Some("http" | "https"))
            && req.uri().authority().is_some();
        if explicit {
            self.peers.record(peer, PhoneEvent::Proxy);
        }
        if is_check_request(req.uri(), req.headers()) {
            if !explicit || req.uri().scheme_str() != Some("http") {
                return text_response(
                    StatusCode::BAD_REQUEST,
                    "请通过 Wi-Fi HTTP 代理打开测试地址",
                );
            }
            return check_response(req.method(), req.uri(), false);
        }
        self.forward(req, false).await
    }

    fn handle_connect(
        &self,
        req: Request<Incoming>,
        peer: Option<PhoneConnection>,
    ) -> Response<OutBody> {
        let authority = req.uri().authority().filter(|authority| {
            req.uri().scheme().is_none()
                && !authority.host().is_empty()
                && !authority.as_str().contains('@')
                && authority.port_u16().is_some_and(|port| port != 0)
        });
        let Some(authority) = authority else {
            return text_response(StatusCode::BAD_REQUEST, "CONNECT 需要有效的目标主机和端口");
        };
        let authority = authority.clone();
        self.peers.record(peer, PhoneEvent::Proxy);
        let started = Instant::now();
        let capture = CaptureMeta::new(req.version());
        let state = self.clone();
        tokio::spawn(async move {
            match hyper::upgrade::on(req).await {
                Ok(upgraded) => {
                    state
                        .mitm(upgraded, authority, peer, started, capture)
                        .await
                }
                Err(err) => state.fail_connect(
                    authority.as_str(),
                    format!("连接升级失败: {err}"),
                    started,
                    capture,
                ),
            }
        });
        Response::builder()
            .status(StatusCode::OK)
            .body(empty_body())
            .unwrap()
    }

    async fn mitm(
        &self,
        upgraded: Upgraded,
        authority: http::uri::Authority,
        peer: Option<PhoneConnection>,
        started: Instant,
        capture: CaptureMeta,
    ) {
        use tokio::io::AsyncBufReadExt;
        let hostport = authority.as_str();
        let Some(mut stream) = self.tls_or_websocket(upgraded, hostport).await else {
            return;
        };
        // Insecure gRPC clients can send the h2c preface through CONNECT.
        // The HTTP/2 driver validates the whole preface before any routing.
        if matches!(stream.fill_buf().await, Ok([b'P', ..])) {
            self.tunnel(stream, server::Protocol::Http2, authority, peer, false)
                .await;
            return;
        }
        let host = host_only(hostport);
        let Some(ca) = self.ca.clone() else {
            self.fail_connect(hostport, "证书未生成".into(), started, capture);
            return;
        };
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(HostResolver { ca, host }));
        let acceptor = server::acceptor(config);
        let tls = match acceptor.accept(stream).await {
            Ok(tls) => tls,
            Err(err) => {
                self.peers
                    .record(peer, PhoneEvent::TlsFailed(&err.to_string()));
                self.fail_connect(hostport, format!("TLS 握手失败: {err}"), started, capture);
                return;
            }
        };
        let protocol = server::negotiated(&tls);
        self.tunnel(tls, protocol, authority, peer, true).await;
    }

    async fn tunnel<I>(
        &self,
        stream: I,
        protocol: server::Protocol,
        authority: http::uri::Authority,
        peer: Option<PhoneConnection>,
        secure: bool,
    ) where
        I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let state = self.clone();
        let check_tunnel = is_check_host(authority.host());
        let service = service_fn(move |mut req: Request<Incoming>| {
            let state = state.clone();
            let authority = authority.clone();
            async move {
                if secure {
                    state.peers.record(peer, PhoneEvent::Https);
                }
                if !check_tunnel && is_check_request(req.uri(), req.headers()) {
                    return Ok(text_response(
                        StatusCode::MISDIRECTED_REQUEST,
                        "测试地址与 CONNECT 隧道目标不一致",
                    ));
                }
                if let Err(status) = server::tunnel_uri(&mut req, &authority, secure) {
                    return Ok(text_response(status, "请求与 CONNECT 隧道目标不一致"));
                }
                if check_tunnel {
                    return Ok(check_response(req.method(), req.uri(), secure));
                }
                Ok::<_, std::convert::Infallible>(state.forward(req, secure).await)
            }
        });
        let _ = server::serve(stream, protocol, service).await;
    }

    fn fail_connect(&self, hostport: &str, error: String, started: Instant, capture: CaptureMeta) {
        let host = host_only(hostport);
        if is_check_host(&host) {
            return;
        }
        if !format!("https://{hostport}/")
            .parse()
            .is_ok_and(|uri| self.rules.snapshot().should_record(&uri))
        {
            return;
        }
        let _ = self.store.begin(Session {
            id: 0,
            updated: 0,
            capture,
            scheme: "https".into(),
            method: "CONNECT".into(),
            host: host.clone(),
            path: "/".into(),
            url: format!("https://{hostport}/"),
            status: 0,
            content_type: String::new(),
            req_headers: Vec::new(),
            resp_headers: Vec::new(),
            req_body: Vec::new(),
            req_display: String::new(),
            resp_display: String::new(),
            req_truncated: false,
            resp_truncated: false,
            req_size: 0,
            resp_size: 0,
            duration: Some(started.elapsed()),
            error,
        });
    }

    // Check the original URL before a request body, rewrite or upgrade can reach
    // the destination. A recording exclusion never bypasses an active block.
    async fn block(&self, req: &Request<Incoming>, uri: &Uri, record: bool) -> Response<OutBody> {
        let message = "TcpShow 已根据拦截列表阻止本次请求";
        let response = text_response(StatusCode::FORBIDDEN, message);
        if record && self.store.recording() {
            let mut capture = CaptureMeta::new(req.version());
            self.source.associate(&self.store, uri, &mut capture).await;
            capture.tools = "拦截列表".into();
            let duration = capture.process_lookup.unwrap_or_default();
            capture.request_ready_after = duration;
            capture.response_headers_after = Some(duration);
            capture.response_size_known = true;
            let size = req.body().size_hint().exact();
            capture.request_size_known = size.is_some();
            let _ = self.store.begin(Session {
                id: 0,
                updated: 0,
                capture,
                scheme: uri.scheme_str().unwrap_or("http").into(),
                method: req.method().to_string(),
                host: display_host(uri),
                path: path_of(uri),
                url: uri.to_string(),
                status: 403,
                content_type: "text/plain".into(),
                req_headers: pretty_headers(req.headers()),
                resp_headers: pretty_headers(response.headers()),
                req_body: Vec::new(),
                req_display: String::new(),
                resp_display: message.into(),
                req_truncated: size != Some(0),
                resp_truncated: false,
                req_size: size.unwrap_or(0),
                resp_size: message.len() as u64,
                duration: Some(duration),
                error: String::new(),
            });
        }
        response
    }

    async fn forward(&self, mut req: Request<Incoming>, mitm: bool) -> Response<OutBody> {
        if websocket::is_upgrade(&req) {
            return self.websocket(req, mitm).await;
        }
        let started = Instant::now();
        let mut capture = CaptureMeta::new(req.version());
        let uri = match absolute_uri(req.uri(), req.headers(), mitm) {
            Ok(uri) => uri,
            Err(err) => return text_response(StatusCode::BAD_REQUEST, &err),
        };
        let h2 = req.version() == http::Version::HTTP_2;
        if h2 {
            if let Err(err) = server::normalize(req.headers_mut(), &uri) {
                return text_response(StatusCode::BAD_REQUEST, err);
            }
        }
        let config = self.rules.snapshot();
        let record = config.should_record(&uri);
        if config.blocked(&uri) {
            return self.block(&req, &uri, record).await;
        }
        let (parts, body) = req.into_parts();
        let downstream_head = parts.method == Method::HEAD;
        let effects = self.tools.borrow().matching(&uri);
        // An ordinary Map Local response has no upstream reader to drive
        // the upload observer. Keep the existing bounded request preview.
        let stream_h2 = h2
            && !body.is_end_stream()
            && !matches!(parts.method, Method::GET | Method::HEAD)
            && config
                .matches(crate::rules::Kind::Local, &uri)
                .next()
                .is_none();
        let mut flow = intercept::Flow::new(self, uri.clone(), effects, config);
        if let Some(label) = self.socks_label {
            flow.notes.push(label.into());
        }
        let native_rpc = crate::grpc::is_grpc(&parts.headers);
        let grpc = native_rpc || crate::grpc::is_web(&parts.headers);
        let rpc_route = if grpc && record && self.store.recording() {
            self.store.rpc_breaks.route(&flow.original)
        } else {
            None
        };
        if grpc {
            capture.grpc = Some(Box::default());
            if rpc_route.is_some() {
                flow.notes.push("RPC 消息断点".into());
            } else if flow.needs_body(false) || flow.needs_body(true) {
                flow.notes.push("gRPC 流式转发 · HTTP 断点正文只读".into());
            }
        }
        // A bidirectional RPC may wait for the first response before sending
        // message two. Never pre-read a native gRPC body, even at a breakpoint.
        let mut loaded = if grpc || (stream_h2 && !flow.needs_body(false)) {
            Loaded::Streaming(body)
        } else {
            match read_limited(body, BUFFER_CAP).await {
                Ok(loaded) => loaded,
                Err(err) => {
                    return text_response(StatusCode::BAD_REQUEST, &format!("读取请求失败: {err}"))
                }
            }
        };
        let original_body = flow.request_body(&loaded, &parts.headers);
        let mut msg = crate::breakpoints::Message {
            method: parts.method,
            uri,
            status: None,
            headers: parts.headers,
            body: original_body.clone(),
        };
        let mut route = flow.route(&mut msg).await;
        let dns = self.dns.snapshot();
        if let Ok(intercept::Route::Direct(target)) = &route {
            if let Some(note) = dns.note(target) {
                flow.notes.push(note);
                if intercept::resolved_loopback(target, self.listen_port, &dns) {
                    route = Err("自定义 DNS 目标指向 TcpShow 主代理".into());
                }
            }
        }
        if original_body != msg.body {
            if let Some(new) = msg.body {
                intercept::changed_body(&mut msg.headers, new.len());
                loaded = Loaded::Full(new);
            }
        }
        let method = msg.method;
        let uri = msg.uri;
        effects.request(&method, &mut msg.headers);
        if route.is_err() {
            flow.notes.push("映射失败".into());
        }
        capture.tools = flow.notes.join(" · ");
        let streaming = matches!(&loaded, Loaded::Streaming(_));
        let (req_size, size_known) = loaded.size();
        let (req_bytes, req_forward, req_truncated) = split_loaded(loaded);
        capture.request_size_known = if streaming {
            req_forward.is_end_stream()
        } else {
            size_known
        };
        let req_truncated = req_truncated
            || (streaming
                && !capture.request_size_known
                && !matches!(route, Ok(intercept::Route::Direct(_))));
        let req_headers = with_host(
            pretty_headers(&msg.headers),
            host_header(&uri, &msg.headers),
        );
        let path = path_of(&uri);
        let host = display_host(&uri);
        let scheme = uri
            .scheme_str()
            .unwrap_or(if mitm { "https" } else { "http" })
            .to_string();
        let req_display = if record && self.store.recording() {
            decode_for_display(&req_headers, &req_bytes)
        } else {
            String::new()
        };
        if record && self.store.recording() {
            self.source
                .associate(&self.store, &flow.original, &mut capture)
                .await;
        }
        capture.request_ready_after = started.elapsed();
        let session_id = if record {
            self.store.begin(Session {
                id: 0,
                updated: 0,
                capture,
                scheme: scheme.clone(),
                method: method.to_string(),
                host,
                path,
                url: uri.to_string(),
                status: 0,
                content_type: String::new(),
                req_headers,
                resp_headers: Vec::new(),
                req_body: req_bytes,
                req_display,
                resp_display: String::new(),
                req_truncated,
                resp_truncated: false,
                req_size: if streaming { 0 } else { req_size },
                resp_size: 0,
                duration: None,
                error: String::new(),
            })
        } else {
            None
        };

        let mut pending = PendingRequest {
            store: &self.store,
            id: session_id,
            started,
        };
        if effects.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(effects.delay_ms.into())).await;
        }
        let mut response = match route {
            Ok(intercept::Route::Direct(target)) => {
                let mut headers = cleaned_headers(&msg.headers);
                apply_length(&mut headers, &method, size_known.then_some(req_size));
                if h2 && (native_rpc || msg.headers.contains_key(header::TE)) {
                    headers.insert(header::TE, HeaderValue::from_static("trailers"));
                }
                let (req_forward, upload) = if streaming {
                    let req_forward = match session_id
                        .and_then(|id| rpc_route.as_ref()?.lane(id, false, &headers))
                    {
                        Some(lane) => rpc_pause::wrap(req_forward, &mut headers, &self.store, lane),
                        None => req_forward,
                    };
                    streaming::upload(
                        req_forward,
                        &self.store,
                        session_id,
                        effects,
                        !intercept::same_origin(&flow.original, &target),
                    )
                } else {
                    let delay = UploadDelay::default();
                    let body = if effects.upload_kib > 0 {
                        Paced::new(req_forward, effects.upload_kib, Some(delay.clone())).boxed()
                    } else {
                        req_forward
                    };
                    (body, streaming::Deadline::Buffered(delay))
                };
                let mut upstream = Request::new(req_forward);
                let native = native_rpc && h2;
                let require_alpn = native && target.scheme_str() == Some("https");
                let cleartext_rpc = native && target.scheme_str() == Some("http");
                let client = self.clients.select(dns, false, cleartext_rpc);
                if native {
                    // Never silently downgrade an RPC to a transport that
                    // cannot carry its trailers and duplex message stream.
                    *upstream.version_mut() = http::Version::HTTP_2;
                }
                *upstream.method_mut() = method.clone();
                *upstream.uri_mut() = target;
                *upstream.headers_mut() = headers;
                let response = tokio::select! {
                    result = timing::send_upstream(&self.store, &client, upstream, session_id, started) => match result {
                        Ok(response) => response,
                        Err(err) => {
                            let message = if require_alpn && err.connect_info().is_some_and(|info| !info.is_negotiated_h2()) {
                                "上游未协商 HTTP/2，无法转发原生 gRPC 请求".to_owned()
                            } else {
                                friendly_error(&format!("{:#}", anyhow::Error::new(err)))
                            };
                            pending.fail(&message);
                            return text_response(StatusCode::BAD_GATEWAY, &message);
                        }
                    },
                    _ = upload.timeout(Duration::from_secs(45)) => {
                        let message = "等待上游响应超时";
                        pending.fail(message);
                        return text_response(StatusCode::GATEWAY_TIMEOUT, message);
                    }
                };
                response.map(|b| b.map_err(|e| Box::new(e) as DynErr).boxed())
            }
            Ok(intercept::Route::Local(local)) => local,
            Err(err) => {
                pending.fail(&err);
                return text_response(StatusCode::BAD_GATEWAY, &err);
            }
        };
        let headers_after = started.elapsed();
        if !flow.aborted {
            response = match flow
                .response(response, &method, &uri, downstream_head)
                .await
            {
                Ok(res) => res,
                Err(err) => {
                    pending.fail(&err);
                    return text_response(StatusCode::BAD_GATEWAY, &err);
                }
            };
        }
        effects.response(response.headers_mut());
        if !downstream_head && !flow.aborted {
            if let Some(lane) =
                session_id.and_then(|id| rpc_route.as_ref()?.lane(id, true, response.headers()))
            {
                let (mut parts, body) = response.into_parts();
                let body = rpc_pause::wrap(body, &mut parts.headers, &self.store, lane);
                response = Response::from_parts(parts, body);
            }
            response = self.store.mirror.wrap(&flow.original, &method, response);
        }
        self.observe_response(
            response,
            pending.id.take(),
            started,
            effects,
            headers_after,
            Some(&flow.notes),
        )
    }

    fn observe_response(
        &self,
        response: Response<OutBody>,
        session_id: Option<u64>,
        started: Instant,
        effects: Effects,
        response_headers_after: Duration,
        notes: Option<&[String]>,
    ) -> Response<OutBody> {
        let status = response.status();
        let (resp_parts, resp_body) = response.into_parts();
        let resp_body = Paced::response(resp_body, effects);
        let headers = cleaned_headers(&resp_parts.headers);
        let body = if let Some(id) = session_id {
            let capture_headers = pretty_headers(&resp_parts.headers);
            let content_type = resp_parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let live_text = content_type
                .split(';')
                .next()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"));
            let mut grpc = crate::grpc::is_grpc(&resp_parts.headers)
                || crate::grpc::is_web(&resp_parts.headers);
            self.store.finish(id, |session| {
                grpc |= session.capture.grpc.is_some();
                if grpc {
                    session.capture.grpc.get_or_insert_with(Box::default);
                }
                session.capture.response_version = Some(resp_parts.version);
                session
                    .capture
                    .response_headers_after
                    .get_or_insert(response_headers_after);
                if let Some(notes) = notes {
                    session.capture.tools = notes.join(" · ");
                }
                session.status = status.as_u16();
                session.content_type = content_type;
                session.resp_headers = capture_headers.clone();
            });
            ObservedResponse {
                body: resp_body,
                store: Arc::clone(&self.store),
                id: Some(id),
                started,
                headers: capture_headers,
                prefix: Vec::new(),
                received: 0,
                first_data: None,
                live_text,
                grpc,
                trailers: Vec::new(),
                preview_at: None,
                previewed: 0,
            }
            .boxed()
        } else {
            resp_body.boxed()
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        response
    }
}

// Own the unfinished session until the streaming observer or WebSocket relay
// takes over. Cancelling a listener drops in-flight service futures.
struct PendingRequest<'a> {
    store: &'a Store,
    id: Option<u64>,
    started: Instant,
}

impl PendingRequest<'_> {
    fn fail(&mut self, message: &str) {
        let Some(id) = self.id.take() else { return };
        let duration = self.started.elapsed();
        self.store.finish(id, |session| {
            session.error = message.to_owned();
            session.duration = Some(duration);
        });
    }
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.fail("请求中断，客户端已断开或代理已停止");
    }
}

// Observe bytes as the downstream connection requests them. Waiting for a full
// body here would stall long-lived responses such as server-sent events.
struct ObservedResponse {
    body: Paced<OutBody>,
    store: Arc<Store>,
    id: Option<u64>,
    started: Instant,
    headers: Vec<(String, String)>,
    prefix: Vec<u8>,
    received: u64,
    first_data: Option<Duration>,
    live_text: bool,
    grpc: bool,
    trailers: Vec<(String, String)>,
    preview_at: Option<Instant>,
    previewed: usize,
}

impl ObservedResponse {
    fn observe(&mut self, data: &[u8]) {
        if !data.is_empty() && self.first_data.is_none() {
            self.first_data = Some(self.started.elapsed());
        }
        let keep = data
            .len()
            .min((DISPLAY_CAP as u64).saturating_sub(self.received) as usize);
        self.received += data.len() as u64;
        let update_due = self
            .preview_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
        if self.grpc {
            // A message can span several DATA frames, then remain idle until
            // the next client message. Publish each retained fragment promptly.
            if keep != 0 || update_due {
                if let Some(id) = self.id {
                    self.store.finish(id, |s| {
                        if let Some(grpc) = &mut s.capture.grpc {
                            grpc.response.extend_from_slice(&data[..keep]);
                        }
                        s.resp_size = self.received;
                        s.resp_truncated = self.received > DISPLAY_CAP as u64;
                    });
                }
                self.preview_at = Some(Instant::now());
            }
            return;
        }
        self.prefix.extend_from_slice(&data[..keep]);

        if self.live_text && update_due {
            // Bound the cost of an open-ended SSE stream's live text preview.
            const LIVE_CAP: usize = 64 * 1024;
            let text_end = self.prefix.len().min(LIVE_CAP);
            let preview = if self.previewed != text_end {
                self.previewed = text_end;
                Some(decode_for_display(&self.headers, &self.prefix[..text_end]))
            } else {
                None
            };
            if let Some(id) = self.id {
                self.store.finish(id, |s| {
                    s.resp_size = self.received;
                    s.resp_truncated = self.received > LIVE_CAP as u64;
                    if let Some(preview) = preview {
                        s.resp_display = preview;
                    }
                });
            }
            self.preview_at = Some(Instant::now());
        }
    }

    fn finish(&mut self, error: Option<String>) {
        let Some(id) = self.id.take() else { return };
        let duration = self.started.elapsed();
        if self.grpc {
            let Some(prefix) = self
                .store
                .inspect(id, |s| {
                    s.capture.grpc.as_ref().map(|grpc| grpc.response.clone())
                })
                .flatten()
            else {
                return;
            };
            self.prefix = prefix;
            // gRPC-Web carries the final headers inside the last data frame.
            // Decode only the retained prefix and never change forwarded bytes.
            if error.is_none() && self.received == self.prefix.len() as u64 {
                let mut fields = crate::grpc::web_trailers(&self.headers, &self.prefix);
                fields.append(&mut self.trailers);
                self.trailers = fields;
            }
        }
        let display = decode_for_display(&self.headers, &self.prefix);
        self.store.finish(id, |s| {
            s.resp_display = display;
            if let Some(net) = &mut s.capture.network {
                net.first_data_after = self.first_data;
            }
            s.resp_size = self.received;
            s.resp_truncated = self.received > self.prefix.len() as u64;
            if let Some(grpc) = &mut s.capture.grpc {
                grpc.trailers = std::mem::take(&mut self.trailers);
            } else if !self.prefix.is_empty() && s.capture.websocket.is_none() {
                s.capture.raw_response = Some(crate::store::RawResponse {
                    bytes: std::mem::take(&mut self.prefix),
                    har_decoded: false,
                });
            }
            s.resp_truncated |= error.is_some();
            s.capture.response_size_known = error.is_none();
            s.duration = Some(duration);
            if let Some(error) = error {
                s.error = error;
            }
        });
    }
}

impl HttpBody for ObservedResponse {
    type Data = Bytes;
    type Error = DynErr;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = std::task::ready!(Pin::new(&mut self.body).poll_frame(cx));
        match &frame {
            Some(Ok(frame)) => {
                if let Some(bytes) = frame.data_ref() {
                    self.observe(bytes);
                }
                if self.grpc {
                    if let Some(fields) = frame.trailers_ref() {
                        self.trailers = pretty_headers(fields);
                    }
                }
                if frame.is_trailers() || self.body.is_end_stream() {
                    self.finish(None);
                }
            }
            Some(Err(err)) => self.finish(Some(format!("读取响应失败: {err}"))),
            None => self.finish(None),
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

impl Drop for ObservedResponse {
    fn drop(&mut self) {
        // Hyper may skip polling an empty body, or stop after the known last frame.
        let completed = self.body.is_end_stream();
        self.finish((!completed).then(|| "响应流在传输完成前关闭".into()));
    }
}

struct HostResolver {
    ca: Arc<Ca>,
    host: String,
}

impl std::fmt::Debug for HostResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostResolver")
            .field("host", &self.host)
            .finish()
    }
}

impl rustls::server::ResolvesServerCert for HostResolver {
    fn resolve(
        &self,
        client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        self.ca.resolve(client_hello, &self.host)
    }
}

// A pool keyed only by origin could keep sending new requests to the old
// IP even after a DNS change. Swap all protocols together. Active streams
// retain their previous client and the matching immutable resolver.
#[derive(Clone)]
struct Clients {
    tls: Arc<ClientConfig>,
    pools: Arc<parking_lot::Mutex<Option<Pools>>>,
}

struct Pools {
    dns: Arc<crate::dns::Table>,
    normal: HttpClient,
    websocket: HttpClient,
    h2c: HttpClient,
}

impl Clients {
    fn new(tls: ClientConfig) -> Self {
        Self {
            tls: Arc::new(tls),
            pools: Default::default(),
        }
    }
    fn select(&self, dns: Arc<crate::dns::Table>, ws: bool, h2c: bool) -> HttpClient {
        let mut guard = self.pools.lock();
        if let Some(pools) = guard.as_ref() {
            if !Arc::ptr_eq(&pools.dns, &dns) {
                *guard = None;
            }
        }
        let pools = guard.get_or_insert_with(|| Pools {
            normal: build_client((*self.tls).clone(), true, dns.clone()),
            websocket: build_client((*self.tls).clone(), false, dns.clone()),
            h2c: build_h2c_client((*self.tls).clone(), dns.clone()),
            dns,
        });
        if ws {
            &pools.websocket
        } else if h2c {
            &pools.h2c
        } else {
            &pools.normal
        }
        .clone()
    }
}

fn connector(config: ClientConfig, allow_h2: bool, dns: Arc<crate::dns::Table>) -> Connector {
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(config)
        .https_or_http()
        .enable_http1();
    if allow_h2 {
        connector.enable_http2().wrap_connector(timing::Tcp(dns))
    } else {
        connector.wrap_connector(timing::Tcp(dns))
    }
}

fn build_client(config: ClientConfig, allow_h2: bool, dns: Arc<crate::dns::Table>) -> HttpClient {
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(60))
        .build(connector(config, allow_h2, dns))
}

// Cleartext gRPC needs prior knowledge. Do not contaminate the regular pool
// for HTTP/1.1 services on the same host or send a preface after ALPN fallback.
fn build_h2c_client(config: ClientConfig, dns: Arc<crate::dns::Table>) -> HttpClient {
    Client::builder(TokioExecutor::new())
        .http2_only(true)
        .pool_idle_timeout(Duration::from_secs(60))
        .build(connector(config, true, dns))
}

enum Loaded<B> {
    Full(Bytes),
    Streaming(B),
    Partial { head: Bytes, rest: B },
}

impl<B: HttpBody> Loaded<B> {
    // Without a declared length the buffered prefix is a lower bound while streaming.
    fn size(&self) -> (u64, bool) {
        match self {
            Self::Full(bytes) => (bytes.len() as u64, true),
            Self::Streaming(body) => body.size_hint().exact().map_or((0, false), |n| (n, true)),
            Self::Partial { head, rest } => {
                let prefix = head.len() as u64;
                match rest.size_hint().exact() {
                    Some(remaining) => (prefix.saturating_add(remaining), true),
                    None => (prefix, false),
                }
            }
        }
    }
}

async fn read_limited<B>(mut body: B, limit: usize) -> Result<Loaded<B>, String>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|err| err.to_string())?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        buf.extend_from_slice(&data);
        if buf.len() > limit {
            return Ok(Loaded::Partial {
                head: Bytes::from(buf),
                rest: body,
            });
        }
    }
    Ok(Loaded::Full(Bytes::from(buf)))
}

fn split_loaded<B>(loaded: Loaded<B>) -> (Vec<u8>, OutBody, bool)
where
    B: hyper::body::Body<Data = Bytes> + Unpin + Send + Sync + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    match loaded {
        Loaded::Streaming(body) => (
            Vec::new(),
            body.map_err(|err| Box::new(err) as DynErr).boxed(),
            false,
        ),
        Loaded::Full(bytes) => {
            let truncated = bytes.len() > DISPLAY_CAP;
            let stored = if truncated {
                bytes.slice(..DISPLAY_CAP).to_vec()
            } else {
                bytes.to_vec()
            };
            (stored, full_body(bytes), truncated)
        }
        Loaded::Partial { head, rest } => {
            let stored = if head.len() > DISPLAY_CAP {
                head.slice(..DISPLAY_CAP).to_vec()
            } else {
                head.to_vec()
            };
            let body = Prefixed {
                prefix: Some(head),
                rest,
            }
            .map_err(|err| Box::new(err) as DynErr)
            .boxed();
            (stored, body, true)
        }
    }
}

struct Prefixed<B> {
    prefix: Option<Bytes>,
    rest: B,
}

impl<B> hyper::body::Body for Prefixed<B>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        if let Some(prefix) = this.prefix.take() {
            if !prefix.is_empty() {
                return Poll::Ready(Some(Ok(Frame::data(prefix))));
            }
        }
        Pin::new(&mut this.rest).poll_frame(cx)
    }
}

fn full_body(bytes: Bytes) -> OutBody {
    Full::new(bytes)
        .map_err(|err| -> DynErr { match err {} })
        .boxed()
}

fn empty_body() -> OutBody {
    full_body(Bytes::new())
}

fn is_check_host(host: &str) -> bool {
    host.trim_end_matches('.')
        .eq_ignore_ascii_case("check.tcpshow.test")
}

fn is_check_request(uri: &Uri, headers: &HeaderMap) -> bool {
    if let Some(host) = uri.host() {
        return is_check_host(host);
    }
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<http::uri::Authority>().ok())
        .is_some_and(|authority| is_check_host(authority.host()))
}

fn check_response(method: &Method, uri: &Uri, https: bool) -> Response<OutBody> {
    if uri.path() != "/" {
        return text_response(StatusCode::NOT_FOUND, "测试页面不存在");
    }
    if *method != Method::GET && *method != Method::HEAD {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "请使用浏览器打开测试页面");
    }
    document_response(guide::check_document(https))
}

fn document_response(doc: guide::Document) -> Response<OutBody> {
    let mut builder = Response::builder()
        .status(doc.status)
        .header(header::CONTENT_TYPE, doc.content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_LENGTH, doc.body.len());
    if let Some(filename) = doc.filename {
        builder = builder.header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        );
    }
    builder.body(full_body(Bytes::from(doc.body))).unwrap()
}

fn text_response(status: StatusCode, message: &str) -> Response<OutBody> {
    let body = format!("{message}\n");
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_LENGTH, body.len())
        .body(full_body(Bytes::from(body)))
        .unwrap()
}

fn absolute_uri(uri: &Uri, headers: &HeaderMap, mitm: bool) -> Result<Uri, String> {
    if uri.scheme().is_some() && uri.authority().is_some() {
        return Ok(uri.clone());
    }
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "请求缺少 Host".to_string())?;
    let path = uri
        .path_and_query()
        .map(|item| item.as_str())
        .unwrap_or("/");
    let scheme = if mitm { "https" } else { "http" };
    format!("{scheme}://{host}{path}")
        .parse()
        .map_err(|err| format!("请求地址无效: {err}"))
}

fn path_of(uri: &Uri) -> String {
    match uri.path_and_query() {
        Some(path) if !path.as_str().is_empty() => {
            let text = path.as_str();
            if text.starts_with('/') {
                text.to_string()
            } else {
                format!("/{text}")
            }
        }
        _ => "/".into(),
    }
}

fn display_host(uri: &Uri) -> String {
    let Some(authority) = uri.authority() else {
        return String::new();
    };
    let scheme = uri.scheme_str().unwrap_or("http");
    let host = authority.host();
    match authority.port_u16() {
        Some(80) if scheme == "http" => host.to_string(),
        Some(443) if scheme == "https" => host.to_string(),
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

fn host_header<'a>(uri: &'a Uri, headers: &'a HeaderMap) -> &'a str {
    if let Some(value) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    {
        return value;
    }
    uri.authority()
        .map(|authority| authority.as_str())
        .unwrap_or("")
}

fn with_host(mut headers: Vec<(String, String)>, host: &str) -> Vec<(String, String)> {
    if host.is_empty()
        || headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        return headers;
    }
    headers.insert(0, ("Host".into(), host.to_string()));
    headers
}

fn pretty_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| (pretty_name(name.as_str()), value_string(value)))
        .collect()
}

fn pretty_name(name: &str) -> String {
    name.split('-')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

fn value_string(value: &HeaderValue) -> String {
    value
        .to_str()
        .map(str::to_string)
        .unwrap_or_else(|_| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

fn cleaned_headers(src: &HeaderMap) -> HeaderMap {
    let extra = connection_names(src);
    let mut dst = HeaderMap::new();
    for (name, value) in src.iter() {
        if is_hop(name.as_str()) || extra.iter().any(|item| item == name) {
            continue;
        }
        dst.append(name.clone(), value.clone());
    }
    dst
}

fn connection_names(headers: &HeaderMap) -> Vec<HeaderName> {
    let Some(value) = headers
        .get(header::CONNECTION)
        .and_then(|value| value.to_str().ok())
    else {
        return Vec::new();
    };
    value
        .split(',')
        .filter_map(|item| HeaderName::from_bytes(item.trim().as_bytes()).ok())
        .collect()
}

pub(crate) fn is_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn apply_length(headers: &mut HeaderMap, method: &Method, length: Option<u64>) {
    headers.remove(header::TRANSFER_ENCODING);
    if length.unwrap_or(0) == 0 && (*method == Method::GET || *method == Method::HEAD) {
        headers.remove(header::CONTENT_LENGTH);
        return;
    }
    if let Some(length) = length {
        if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            headers.insert(header::CONTENT_LENGTH, value);
        }
    }
}

fn host_only(hostport: &str) -> String {
    if let Some(rest) = hostport.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host.to_string();
        }
    }
    if let Some((host, port)) = hostport.rsplit_once(':') {
        if !host.is_empty() && !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
            return host.to_string();
        }
    }
    hostport.to_string()
}

fn friendly_error(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("certificate") {
        format!("上游 TLS 证书验证失败: {err}")
    } else if lower.contains("timed out") || lower.contains("timeout") {
        format!("连接上游超时: {err}")
    } else if lower.contains("connection refused") {
        format!("上游拒绝连接: {err}")
    } else if lower.contains("dns")
        || lower.contains("failed to lookup")
        || lower.contains("nodename")
    {
        format!("域名解析失败: {err}")
    } else {
        err.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ca::Ca;
    use http_body_util::Full;
    use hyper::service::service_fn;
    use std::convert::Infallible;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    #[tokio::test]
    async fn captures_http_and_post_body() {
        let upstream = spawn_origin(None).await;
        let (proxy, store, _dir) = start_proxy().await;
        let client = client_for(proxy.addr());
        let response = client
            .post(format!("{upstream}/hello?key=private-query"))
            .header("x-client-secret", "private-header")
            .body("hi private-body")
            .send()
            .await
            .unwrap();
        let text = response.text().await.unwrap();
        assert!(text.contains("ok"));
        wait_done(&store).await;
        let detail = store.detail(1).unwrap();
        assert!(detail.title.contains("POST"));
        assert!(detail.title.contains("/hello"));
        assert!(detail.req_body_full.contains("hi"));
        assert!(detail.resp_body_full.contains("\"ok\""));
        assert!(detail.meta.contains("200"));
        let mut export = Vec::new();
        assert_eq!(crate::har::write(&store, &[1], &mut export).unwrap(), 1);
        let raw = std::str::from_utf8(&export).unwrap();
        assert!(!raw.contains("private-"));
        let har: serde_json::Value = serde_json::from_slice(&export).unwrap();
        let entry = &har["log"]["entries"][0];
        assert_eq!(har["log"]["version"], "1.2");
        assert_eq!(entry["request"]["url"], format!("{upstream}/hello"));
        assert_eq!(entry["request"]["bodySize"], 15);
        assert_eq!(entry["request"]["httpVersion"], "HTTP/1.1");
        assert_eq!(entry["response"]["httpVersion"], "HTTP/1.1");
        assert_eq!(entry["response"]["bodySize"], text.len());
        assert_eq!(entry["response"]["content"]["mimeType"], "application/json");
        assert!(entry["response"]["content"].get("text").is_none());
        assert_eq!(entry["_captureState"], "complete");
        assert!(entry["time"].as_f64().unwrap() > 0.0);
        assert!(entry["startedDateTime"].as_str().unwrap().ends_with('Z'));
    }

    #[tokio::test]
    async fn scoped_tools_apply_in_both_directions_even_when_paused() {
        let upstream = spawn_origin(None).await;
        let origin = upstream.parse::<Uri>().unwrap();
        let (tx, rx) = watch::channel(NetworkTools::default());
        let store = Arc::new(Store::new());
        let proxy =
            ProxyHandle::start("127.0.0.1:0", None, store.clone(), rx, Default::default()).unwrap();
        let client = client_for(proxy.addr());
        let send = |path: &str| {
            client
                .get(format!("{upstream}/{path}"))
                .header(header::COOKIE, "a=b")
                .header(header::IF_NONE_MATCH, "etag")
                .send()
        };
        let effects = Effects {
            no_cache: true,
            block_cookies: true,
            ..Default::default()
        };
        tx.send_replace(NetworkTools {
            host: origin.authority().unwrap().to_string(),
            path: "/tools/scoped".into(),
            effects,
        });
        let filtered = send("tools/scoped").await.unwrap();
        assert_eq!(
            filtered.headers()[header::CACHE_CONTROL],
            "no-store, no-cache"
        );
        assert!(!filtered.headers().contains_key(header::ETAG));
        assert!(!filtered.headers().contains_key(header::SET_COOKIE));
        assert_eq!(filtered.text().await.unwrap(), "false false true");
        wait_done(&store).await;
        let detail = store.detail(1).unwrap();
        assert!(!detail.req_head.contains("a=b"));
        assert!(!detail.resp_head.contains("Set-Cookie"));
        assert_eq!(detail.tools, effects.summary());

        let unfiltered = send("tools/other").await.unwrap();
        assert_eq!(
            unfiltered
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .count(),
            2
        );
        assert_eq!(unfiltered.text().await.unwrap(), "true true false");
        store.set_recording(false);
        assert_eq!(
            send("tools/scoped").await.unwrap().text().await.unwrap(),
            "false false true"
        );
        tx.send_replace(NetworkTools::default());
        assert_eq!(
            send("tools/scoped").await.unwrap().text().await.unwrap(),
            "true true false"
        );
        assert_eq!(store.len(), 2);
    }

    #[tokio::test]
    async fn delay_and_both_rate_limits_are_visible_in_capture_and_client() {
        let upstream = spawn_origin(None).await;
        let store = Arc::new(Store::new());
        let settings = NetworkTools {
            effects: Effects {
                delay_ms: 60,
                upload_kib: 16,
                download_kib: 16,
                ..Default::default()
            },
            ..Default::default()
        };
        let proxy = ProxyHandle::start(
            "127.0.0.1:0",
            None,
            store.clone(),
            watch::channel(settings).1,
            Default::default(),
        )
        .unwrap();
        let client = client_for(proxy.addr());
        let payload = vec![42; 2048];
        let start = Instant::now();
        let response = client
            .post(format!("{upstream}/echo"))
            .body(payload.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.bytes().await.unwrap(), payload);
        // 60 ms + 125 ms upload + 125 ms download, with a small clock tolerance.
        assert!(start.elapsed() >= Duration::from_millis(300));
        wait_done(&store).await;
        store
            .inspect(1, |s| {
                assert_eq!(s.resp_size, payload.len() as u64);
                assert_eq!(s.req_body, payload);
                assert_eq!(s.resp_display, "*".repeat(2048));
                assert!(s.duration.unwrap() >= Duration::from_millis(300));
                let timing = s.capture.network.unwrap();
                assert!(timing.before >= Duration::from_millis(50));
                assert!(timing.send.unwrap() >= Duration::from_millis(115));
                let first = timing.first_data_after.unwrap();
                assert!(first >= s.capture.response_headers_after.unwrap());
                assert!(first <= s.duration.unwrap());
                assert!(s.error.is_empty());
            })
            .unwrap();
    }

    #[tokio::test]
    async fn listener_stop_marks_inflight_request_as_interrupted() {
        use listeners::{Config, Protocol};
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (proxy, store, _dir) = start_proxy().await;
        let config = Config::new(
            Protocol::Http,
            "0",
            "127.0.0.1",
            &origin.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
        let listener = proxy.listeners.start(&config);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !listener.listening() {
                assert!(!listener.status().stopped);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let url = format!("http://127.0.0.1:{}/waiting", listener.status().port);
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let pending = tokio::spawn(client.get(url).send());
            let (_upstream, _) = origin.accept().await.unwrap();
            listener.stop();
            wait_done(&store).await;
            assert_eq!(store.filtered("error:true").len(), 1);
            assert!(pending.await.unwrap().is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pooled_connection_skips_dns_and_connect_on_second_request() {
        let target = spawn_origin(None).await.replace("127.0.0.1", "localhost");
        let (proxy, store, _dir) = start_proxy().await;
        let client = client_for(proxy.addr());
        for _ in 0..2 {
            let res = client.get(format!("{target}/ping")).send().await.unwrap();
            assert_eq!(res.text().await.unwrap(), "pong");
        }
        let rows = store.filtered("");
        assert_eq!(rows.len(), 2);
        let first = rows[0].network.unwrap();
        let next = rows[1].network.unwrap();
        assert_eq!(first.reused, Some(false));
        assert!(first.dns.is_some());
        assert!(first.tcp.is_some());
        assert!(first.tls.is_none());
        assert_eq!(next.reused, Some(true));
        assert!(next.dns.is_none() && next.tcp.is_none() && next.tls.is_none());
        assert_eq!(next.remote.unwrap(), first.remote.unwrap());
        assert!(store.detail(2).unwrap().timing.contains("复用已有连接"));
    }

    #[tokio::test]
    async fn captures_https() {
        let (acceptor, cert) = test_acceptor();
        let upstream = spawn_origin(Some(acceptor)).await;
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let dir = tempfile::tempdir().unwrap();
        let ca = Arc::new(Ca::load_or_create_in(dir.path()).unwrap());
        let store = Arc::new(Store::new());
        let proxy = ProxyHandle::start_with_tls(
            "127.0.0.1:0",
            Some(ca),
            store.clone(),
            tls,
            watch::channel(NetworkTools::default()).1,
            Default::default(),
        )
        .unwrap();
        let client = client_for(proxy.addr());
        let response = client.get(format!("{upstream}/ping")).send().await.unwrap();
        assert_eq!(response.version(), http::Version::HTTP_2);
        let text = response.text().await.unwrap();
        assert_eq!(text, "pong");
        wait_done(&store).await;
        let detail = store.detail(1).unwrap();
        assert!(detail.title.starts_with("GET https://"));
        let network = store.inspect(1, |s| s.capture.network.unwrap()).unwrap();
        assert!(network.tls.unwrap() > Duration::ZERO);
        assert!(network.tcp.unwrap() > Duration::ZERO);
        assert!(network.dns.is_none());
        assert_eq!(network.reused, Some(false));
        assert!(detail.timing.contains("TLS 握手"));
        assert!(detail.resp_body_full.contains("pong"));
        assert!(detail.meta.contains("200"));
        store
            .inspect(1, |s| {
                assert_eq!(s.capture.request_version, http::Version::HTTP_2);
                assert_eq!(s.capture.response_version, Some(http::Version::HTTP_11));
            })
            .unwrap();
        let legacy = reqwest::Client::builder()
            .http1_only()
            .proxy(reqwest::Proxy::all(format!("http://{}", proxy.addr())).unwrap())
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = legacy.get(format!("{upstream}/ping")).send().await.unwrap();
        assert_eq!(response.version(), http::Version::HTTP_11);
        assert_eq!(response.text().await.unwrap(), "pong");
        assert_eq!(
            store.inspect(2, |s| s.capture.request_version),
            Some(http::Version::HTTP_11)
        );
        let response = client
            .post(format!("{upstream}/service/Call"))
            .header(header::CONTENT_TYPE, "application/grpc")
            .body(vec![0; 5])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.text().await.unwrap().contains("未协商 HTTP/2"));
        assert!(store.detail(3).unwrap().error.contains("gRPC"));
    }

    #[tokio::test]
    async fn forwards_first_event_before_origin_finishes_then_records_full_size() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/events", listener.local_addr().unwrap());
        let (release, gate) = tokio::sync::oneshot::channel();
        let tail = vec![b'x'; DISPLAY_CAP + 5];
        let total = 9 + tail.len();
        let origin = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n9\r\ndata: 1\n\n\r\n").await.unwrap();
            gate.await.unwrap();
            socket
                .write_all(format!("{:x}\r\n", tail.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(&tail).await.unwrap();
            socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
        });
        let (proxy, store, _dir) = start_proxy().await;
        let mut response = client_for(proxy.addr()).get(url).send().await.unwrap();
        assert_eq!(response.chunk().await.unwrap().unwrap(), "data: 1\n\n");
        assert_eq!(
            store.inspect(1, |s| (s.duration.is_none(), s.resp_display.clone())),
            Some((true, "data: 1\n\n".to_owned()))
        );
        release.send(()).unwrap();
        let tail = response.bytes().await.unwrap();
        assert_eq!(tail.len() + 9, total);
        assert!(tail.iter().all(|b| *b == b'x'));
        origin.await.unwrap();
        wait_done(&store).await;
        assert_eq!(
            store.inspect(1, |s| s.body_bytes(true).unwrap().len()),
            Some(DISPLAY_CAP)
        );
        assert_eq!(
            store.inspect(1, |s| (
                s.resp_size,
                s.resp_truncated,
                s.resp_display.len(),
                s.error.clone()
            )),
            Some((total as u64, true, DISPLAY_CAP, String::new()))
        );
    }

    #[tokio::test]
    async fn rejects_untrusted_https_origin_and_records_reason() {
        let (acceptor, _) = test_acceptor();
        let upstream = spawn_origin(Some(acceptor)).await;
        let (proxy, store, _dir) = start_proxy().await;
        let response = client_for(proxy.addr()).get(upstream).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(store.detail(1).unwrap().error.contains("证书验证失败"));
    }

    #[tokio::test]
    async fn serves_phone_install_page_without_recording_it() {
        let (proxy, store, _dir) = start_proxy().await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap();
        let html = client
            .get(format!("http://{}/", proxy.addr()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(html.contains("iPhone"));
        assert!(html.contains("Android"));
        let cert = client
            .get(format!("http://{}/cert.crt", proxy.addr()))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(cert.first().copied(), Some(0x30));
        let profile = client
            .get(format!("http://{}/ios", proxy.addr()))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(profile.contains("com.apple.security.root"));
        assert_eq!(store.len(), 0);
    }

    #[tokio::test]
    async fn phone_onboarding_uses_observed_requests_and_offline_checks() {
        let dir = tempfile::tempdir().unwrap();
        let ca = Arc::new(Ca::load_or_create_in(dir.path()).unwrap());
        let store = Arc::new(Store::new());
        let peers = Arc::new(Peers::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tls = ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let state = State {
            source: Default::default(),
            dns: store.dns.clone(),
            clients: Clients::new(tls),
            socks_label: None,
            ca: Some(ca.clone()),
            store: store.clone(),
            listen_port: addr.port(),
            peers: peers.clone(),
            tools: watch::channel(NetworkTools::default()).1,
            rules: Default::default(),
        };
        // The requests, CONNECT tunnel, and TLS handshake use sockets. Supply the
        // remote identity at the accept boundary without changing a network interface.
        let mobile = "192.0.2.88".parse().unwrap();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let local_ip = socket.local_addr().unwrap().ip();
                let peer = state.peers.connection(mobile, local_ip);
                tokio::spawn(serve_connection(socket, state.clone(), peer));
            }
        });
        let direct = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{addr}");
        // Fetching a PAC file is not evidence the browser applied that configuration.
        let _ = direct.get(format!("{url}/proxy.pac")).send().await.unwrap();
        assert_eq!(
            direct
                .get(&url)
                .header("Host", "check.tcpshow.test")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(direct
            .head(format!("{url}/cert.crt"))
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
        assert_eq!(
            direct
                .get(format!("{url}/unknown"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        // An origin-form request can be forwarded by the compatibility path,
        // but its Host header alone does not show that a Wi-Fi proxy is active.
        let upstream = spawn_origin(None).await;
        let origin = upstream.parse::<Uri>().unwrap();
        let ordinary = direct
            .get(format!("{url}/ping"))
            .header("Host", origin.authority().unwrap().as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(ordinary.text().await.unwrap(), "pong");
        store.clear();
        assert!(peers.for_interface(Ipv4Addr::LOCALHOST).is_empty());

        direct
            .get(&url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let seen = || {
            peers
                .for_interface(Ipv4Addr::LOCALHOST)
                .into_iter()
                .find(|p| p.ip == mobile)
                .unwrap()
        };
        assert!(seen().guide_seen && !seen().cert_requested && !seen().proxy_seen);
        direct
            .get(format!("{url}/ios"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert!(seen().cert_requested && !seen().proxy_seen);

        let proxied = || {
            reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(&url).unwrap())
                .tls_built_in_root_certs(false)
                .timeout(Duration::from_secs(3))
        };
        let untrusted = proxied().build().unwrap();
        let http = "http://check.tcpshow.test/";
        let https = "https://check.tcpshow.test/";
        let verified = untrusted
            .get(http)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(
            verified.bytes().await.unwrap(),
            guide::check_document(false).body
        );
        assert!(seen().proxy_seen && !seen().https_seen);
        assert!(untrusted.get(https).send().await.is_err());
        tokio::time::timeout(Duration::from_secs(2), async {
            while seen().last_tls_error.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!seen().https_seen);
        let trusted = proxied()
            .add_root_certificate(reqwest::Certificate::from_der(ca.cert_der()).unwrap())
            .build()
            .unwrap();
        let verified = trusted
            .get(https)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(
            verified.bytes().await.unwrap(),
            guide::check_document(true).body
        );
        assert!(seen().https_seen && seen().last_tls_error.is_none());
        assert_eq!(store.len(), 0);

        // Reuse the very same TCP connection across the reset. Only a newly
        // accepted connection can contribute observations to the next network.
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(connection);
        let guide_request = || {
            Request::get("/")
                .header(header::HOST, addr.to_string())
                .body(empty_body())
                .unwrap()
        };
        sender
            .send_request(guide_request())
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap();
        peers.reset();
        sender
            .send_request(guide_request())
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap();
        assert!(peers.for_interface(Ipv4Addr::LOCALHOST).is_empty());
        let new_connection = reqwest::Client::builder().no_proxy().build().unwrap();
        new_connection
            .get(&url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert!(seen().guide_seen && !seen().https_seen && !seen().proxy_seen);
        task.abort();
    }

    #[tokio::test]
    async fn local_proxy_self_checks_do_not_create_phone_peers() {
        let (mut proxy, store, _dir) = start_proxy().await;
        let client = client_for(proxy.addr());
        for url in ["http://check.tcpshow.test/", "https://check.tcpshow.test/"] {
            let response = client
                .get(url)
                .header("X-Forwarded-For", "192.0.2.90")
                .send()
                .await
                .unwrap();
            assert!(response.status().is_success());
        }
        assert!(proxy.phone_peers_for(Ipv4Addr::LOCALHOST).is_empty());
        assert_eq!(store.len(), 0);
        let device = proxy
            .peers
            .connection("192.0.2.91".parse().unwrap(), Ipv4Addr::LOCALHOST.into());
        proxy.peers.record(device, PhoneEvent::Guide);
        proxy.stop();
        assert!(proxy.phone_peers_for(Ipv4Addr::LOCALHOST).is_empty());
    }

    pub(super) async fn start_proxy() -> (ProxyHandle, Arc<Store>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let ca = Arc::new(Ca::load_or_create_in(dir.path()).unwrap());
        let store = Arc::new(Store::new());
        let proxy = ProxyHandle::start(
            "127.0.0.1:0",
            Some(ca),
            Arc::clone(&store),
            watch::channel(NetworkTools::default()).1,
            Default::default(),
        )
        .unwrap();
        (proxy, store, dir)
    }

    pub(super) fn client_for(addr: &str) -> reqwest::Client {
        reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{addr}")).unwrap())
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap()
    }

    async fn wait_done(store: &Store) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if store.inspect(1, |s| s.duration.is_some()) == Some(true) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("会话没有完成: {}", store.len());
    }

    pub(super) async fn spawn_origin(tls: Option<TlsAcceptor>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        if let Some(acceptor) = tls {
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let Ok(stream) = acceptor.accept(stream).await else {
                            return;
                        };
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service_fn(origin_service))
                            .await;
                    });
                }
            });
            format!("https://127.0.0.1:{port}")
        } else {
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service_fn(origin_service))
                            .await;
                    });
                }
            });
            format!("http://127.0.0.1:{port}")
        }
    }

    async fn origin_service(req: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
        let path = req.uri().path().to_string();
        if path.starts_with("/tools/") {
            let headers = req.headers();
            let echo = format!(
                "{} {} {}",
                headers.contains_key(header::COOKIE),
                headers.contains_key(header::IF_NONE_MATCH),
                headers
                    .get(header::CACHE_CONTROL)
                    .is_some_and(|v| v == "no-cache")
            );
            return Ok(Response::builder()
                .header(header::SET_COOKIE, "a=1")
                .header(header::SET_COOKIE, "b=2")
                .header(header::ETAG, "etag")
                .body(Full::new(Bytes::from(echo)))
                .unwrap());
        }
        let bytes = req.into_body().collect().await.unwrap().to_bytes();
        let (content_type, body) = if path == "/echo" {
            ("text/plain", bytes)
        } else if path.contains("ping") {
            ("text/plain", Bytes::from_static(b"pong"))
        } else {
            ("application/json", Bytes::from_static(br#"{"ok":true}"#))
        };
        Ok(Response::builder()
            .header(header::CONTENT_TYPE, content_type)
            .body(Full::new(body))
            .unwrap())
    }

    pub(super) fn test_acceptor() -> (TlsAcceptor, rustls::pki_types::CertificateDer<'static>) {
        install_crypto();
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec!["127.0.0.1".into()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        let cert = cert.der().clone();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
        );
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        (TlsAcceptor::from(Arc::new(config)), cert)
    }
}
