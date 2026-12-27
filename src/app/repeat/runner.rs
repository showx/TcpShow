use std::collections::HashSet;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use http::{HeaderName, HeaderValue, Method};
use http_body_util::BodyExt;
use reqwest::{Request, Url};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::proxy::{is_hop, RepeatClient};
use crate::rules::rewrite::valid_url;
use crate::store::{decode_for_display, CaptureMeta, Session, Store, DISPLAY_CAP};

pub(super) const MAX_COUNT: usize = 100;
pub(super) const MAX_CONCURRENCY: usize = 4;
pub(super) const MIN_MS: u64 = 100;
pub(super) const MAX_MS: u64 = 60_000;

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub count: usize,
    pub concurrency: usize,
    pub interval_ms: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            count: 5,
            concurrency: 1,
            interval_ms: 500,
        }
    }
}

impl Options {
    pub fn bounded(self) -> Self {
        let count = self.count.clamp(1, MAX_COUNT);
        Self {
            count,
            concurrency: self.concurrency.clamp(1, count.min(MAX_CONCURRENCY)),
            interval_ms: self.interval_ms.clamp(MIN_MS, MAX_MS),
        }
    }
}

pub(super) struct Target {
    pub source: u64,
    pub request: Request,
    pub rpc_changes: Option<usize>,
}

impl Target {
    pub fn new(session: &Session) -> Result<Self, String> {
        if session.is_grpc() {
            return Err("请使用「编辑并重发 RPC」核对消息。".into());
        }
        Self::checked(session)
    }

    pub fn rpc(session: &Session) -> Result<Self, String> {
        let mut result = Self::checked(session)?;
        let headers = result.request.headers_mut();
        if crate::grpc::is_grpc(headers) {
            headers.insert(http::header::TE, HeaderValue::from_static("trailers"));
            *result.request.version_mut() = http::Version::HTTP_2;
        } else if !crate::grpc::is_web(headers) {
            return Err("请求缺少有效的 RPC 类型".into());
        } else if session
            .capture
            .grpc
            .as_ref()
            .is_some_and(|g| g.web_http_decoded)
        {
            // HAR stores the already decoded HTTP entity.
            headers.remove(http::header::CONTENT_ENCODING);
        }
        for name in ["grpc-encoding", "content-encoding"] {
            if crate::store::header_value(&session.req_headers, name).is_some()
                && !result.request.headers().contains_key(name)
                && !(name == "content-encoding"
                    && session
                        .capture
                        .grpc
                        .as_ref()
                        .is_some_and(|g| g.web_http_decoded))
            {
                return Err(format!("无法保留 {name}，停止重发"));
            }
        }
        result.rpc_changes = Some(0);
        Ok(result)
    }

    pub fn edited(&self, bytes: Vec<u8>, changed: usize) -> Result<Self, String> {
        let mut request = self.request.try_clone().ok_or("无法重用请求正文")?;
        *request.body_mut() = Some(bytes.into());
        for name in ["content-md5", "digest", "content-digest", "repr-digest"] {
            request.headers_mut().remove(name);
        }
        Ok(Self {
            request,
            source: self.source,
            rpc_changes: Some(changed),
        })
    }

    fn checked(session: &Session) -> Result<Self, String> {
        if !matches!(session.scheme.as_str(), "http" | "https")
            || ["CONNECT", "WS", "WSS", "TCP", "UDP"]
                .iter()
                .any(|m| session.method.eq_ignore_ascii_case(m))
            || session.status == 101
            || session.content_type.eq_ignore_ascii_case("websocket")
            || session.capture.websocket.is_some()
            || session
                .req_headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("upgrade"))
        {
            return Err("仅可重复普通 HTTP 或 HTTPS 请求，不支持隧道和协议升级。".into());
        }
        if !session.capture.request_size_known
            || session.req_truncated
            || session.req_size != session.req_body.len() as u64
            || session.req_body.len() > DISPLAY_CAP
        {
            return Err("请求正文长度未知或未完整保存，无法重复发送。".into());
        }
        let method =
            Method::from_bytes(session.method.as_bytes()).map_err(|_| "HTTP 方法无效。")?;
        let uri = session
            .url
            .parse::<http::Uri>()
            .map_err(|_| "请求地址无效。")?;
        let url = Url::parse(&session.url).map_err(|_| "请求地址无效。")?;
        if !valid_url(&uri)
            || url.scheme() != session.scheme
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err("需要完整的 HTTP 或 HTTPS 地址，不能包含用户名、密码或片段。".into());
        }
        // The URL parser can reinterpret numeric hosts and collapse dot segments.
        // Never silently send a captured request to a different destination.
        if !uri
            .host()
            .unwrap_or_default()
            .eq_ignore_ascii_case(url.host_str().unwrap_or_default())
            || uri.path() != url.path()
            || uri.query() != url.query()
        {
            return Err("原请求地址在解析后发生变化，请在请求编辑器里核对地址。".into());
        }
        let mut request = Request::new(method, url);
        let connection: HashSet<_> = session
            .req_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("connection"))
            .flat_map(|(_, v)| v.split(',').map(|name| name.trim().to_ascii_lowercase()))
            .collect();
        for (key, value) in &session.req_headers {
            let name = HeaderName::from_bytes(key.as_bytes()).map_err(|_| "请求头名称无效。")?;
            let lower = name.as_str();
            if is_hop(lower)
                || connection.contains(lower)
                || matches!(
                    lower,
                    "host"
                        | "content-length"
                        | "authorization"
                        | "cookie"
                        | "cookie2"
                        | "x-api-key"
                        | "api-key"
                        | "x-auth-token"
                        | "x-access-token"
                )
            {
                continue;
            }
            let value =
                HeaderValue::from_bytes(value.as_bytes()).map_err(|_| "请求头的值无效。")?;
            request
                .headers_mut()
                .try_append(name, value)
                .map_err(|_| "请求头数量过多。")?;
        }
        // Keep raw bytes, including binary and compressed payloads. Display text
        // is neither a lossless encoding nor necessarily the original body.
        if !session.req_body.is_empty() {
            *request.body_mut() = Some(session.req_body.clone().into());
        }
        Ok(Self {
            source: session.id,
            request,
            rpc_changes: None,
        })
    }

    pub fn body(&self) -> &[u8] {
        self.request
            .body()
            .and_then(reqwest::Body::as_bytes)
            .unwrap_or_default()
    }

    fn session(&self) -> Session {
        let url = self.request.url();
        let body = self.body();
        let mut headers = header_pairs(self.request.headers());
        headers.insert(0, ("Host".into(), url.authority().into()));
        if !body.is_empty() {
            headers.push(("Content-Length".into(), body.len().to_string()));
        }
        let mut capture = CaptureMeta::new(self.request.version());
        if self.rpc_changes.is_some() {
            capture.grpc = Some(Box::default());
        }
        Session {
            id: 0,
            updated: 0,
            capture,
            scheme: url.scheme().to_owned(),
            method: self.request.method().to_string(),
            host: url.authority().to_owned(),
            path: url
                .query()
                .map_or_else(|| url.path().to_owned(), |q| format!("{}?{q}", url.path())),
            url: url.to_string(),
            status: 0,
            content_type: String::new(),
            req_display: decode_for_display(&headers, body),
            req_headers: headers,
            resp_headers: Vec::new(),
            req_body: body.to_vec(),
            resp_display: String::new(),
            req_truncated: false,
            resp_truncated: false,
            req_size: body.len() as u64,
            resp_size: 0,
            duration: None,
            error: String::new(),
        }
    }
}

fn header_pairs(headers: &http::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| {
            (
                k.to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect()
}

pub(super) enum Event {
    Started(Option<u64>),
    Finished(usize, Outcome),
    End(Result<(), String>),
}

#[derive(Default)]
pub(super) struct Outcome {
    pub status: u16,
    pub grpc_status: Option<u32>,
    pub elapsed: Duration,
    pub size: u64,
    pub error: Option<String>,
    pub cancelled: bool,
}

pub(super) struct Worker {
    pub events: mpsc::Receiver<Event>,
    // Dropping the sender wakes both the scheduler and all active transfers.
    pub stop: Option<watch::Sender<()>>,
}

impl Worker {
    pub fn start(target: Arc<Target>, options: Options, store: Arc<Store>) -> Result<Self, String> {
        let (tx, events) = mpsc::channel();
        let (stop, cancel) = watch::channel(());
        std::thread::Builder::new()
            .name("tcpshow-repeat".into())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("启动重复请求失败：{e}"))
                    .and_then(|runtime| {
                        let result =
                            runtime.block_on(run(target, options, store, tx.clone(), cancel));
                        // A cancelled system DNS lookup may still be blocking.
                        runtime.shutdown_background();
                        result
                    });
                let _ = tx.send(Event::End(result));
            })
            .map_err(|e| format!("启动重复请求失败：{e}"))?;
        Ok(Self {
            events,
            stop: Some(stop),
        })
    }
}

async fn run(
    target: Arc<Target>,
    options: Options,
    store: Arc<Store>,
    tx: mpsc::Sender<Event>,
    mut cancel: watch::Receiver<()>,
) -> Result<(), String> {
    let options = options.bounded();
    let table = store.dns.snapshot();
    let h2c = target.request.version() == http::Version::HTTP_2
        && target.request.url().scheme() == "http";
    let client =
        RepeatClient::new(table.clone(), h2c).map_err(|e| format!("创建 HTTP 客户端失败：{e}"))?;
    let mut pending = JoinSet::new();
    let mut template = None;
    let mut next = tokio::time::Instant::now();
    for index in 0..options.count {
        if pending.len() == options.concurrency {
            if let Some(Err(e)) = pending.join_next().await {
                return Err(format!("请求任务中断：{e}"));
            }
        }
        tokio::select! {
            biased;
            _ = cancel.changed() => break,
            _ = tokio::time::sleep_until(next) => {}
        }
        let request = target.request.try_clone().ok_or("无法重用请求正文。")?;
        let id = if store.recording() {
            // Decode the request display once, even for compressed payloads.
            let mut session = template.get_or_insert_with(|| target.session()).clone();
            session.capture.started_at = time::OffsetDateTime::now_utc();
            session.capture.tools = if let Some(edits) = target.rpc_changes {
                format!("RPC 重发 · 来源 #{} · 修改 {edits} 条消息", target.source)
            } else {
                format!(
                    "重复请求 · 来源 #{} · {}/{}",
                    target.source,
                    index + 1,
                    options.count
                )
            };
            if let Some(ip) = request.url().host_str().and_then(|h| table.resolve(h)) {
                session
                    .capture
                    .tools
                    .push_str(&format!(" · 自定义 DNS → {ip}"));
            }
            store.begin(session)
        } else {
            None
        };
        let _ = tx.send(Event::Started(id));
        let (tx, store, client, cancel) =
            (tx.clone(), store.clone(), client.clone(), cancel.clone());
        pending.spawn(async move {
            let result = send(client, request, &store, id, cancel).await;
            let _ = tx.send(Event::Finished(index, result));
        });
        // A busy slot delays the next start. Never catch up by sending a burst.
        next = tokio::time::Instant::now() + Duration::from_millis(options.interval_ms);
    }
    while let Some(result) = pending.join_next().await {
        result.map_err(|e| format!("请求任务中断：{e}"))?;
    }
    Ok(())
}

async fn send(
    client: RepeatClient,
    request: Request,
    store: &Store,
    id: Option<u64>,
    mut cancel: watch::Receiver<()>,
) -> Outcome {
    let started = Instant::now();
    let mut row = Outcome::default();
    let mut headers = Vec::new();
    let mut preview = Vec::new();
    let mut first_data = None;
    let rpc = crate::grpc::is_grpc(request.headers()) || crate::grpc::is_web(request.headers());
    let mut trailers = Vec::new();
    let transfer = async {
        let mut response = client.execute(request, store, id, started).await?;
        row.status = response.status().as_u16();
        headers = header_pairs(response.headers());
        if let Some(id) = id {
            let elapsed = started.elapsed();
            let version = response.version();
            let content_type = response
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            store.finish(id, |s| {
                s.status = row.status;
                s.content_type = content_type;
                s.capture.request_version = version;
                s.capture.response_version = Some(version);
                s.capture.response_headers_after.get_or_insert(elapsed);
                s.resp_headers = headers.clone();
            });
        }
        while let Some(frame) = response.body_mut().frame().await {
            let chunk = match frame?.into_data() {
                Ok(data) => data,
                Err(frame) => {
                    if let Ok(fields) = frame.into_trailers() {
                        trailers = header_pairs(&fields);
                    }
                    continue;
                }
            };
            if !chunk.is_empty() {
                first_data.get_or_insert_with(|| started.elapsed());
            }
            row.size += chunk.len() as u64;
            if id.is_some() || rpc {
                let retained = &chunk[..chunk.len().min(DISPLAY_CAP - preview.len())];
                preview.extend_from_slice(retained);
                // A server-streaming response can remain open after one
                // message. Show each bounded fragment before the trailers.
                if let Some(id) = id.filter(|_| rpc && !retained.is_empty()) {
                    store.finish(id, |s| {
                        if let Some(grpc) = &mut s.capture.grpc {
                            grpc.response.extend_from_slice(retained);
                        }
                        s.resp_size = row.size;
                        s.resp_truncated = row.size > DISPLAY_CAP as u64;
                    });
                }
            }
        }
        anyhow::Ok(())
    };
    tokio::select! {
        biased;
        _ = cancel.changed() => {
            row.cancelled = true;
            row.error = Some("已取消".into());
        }
        _ = tokio::time::sleep(Duration::from_secs(30)) => {
            row.error = Some("重复请求超过 30 秒".into());
        }
        result = transfer => {
            if let Err(e) = result {
                row.error = Some(format!("{e:#}"));
            }
        }
    }
    row.elapsed = started.elapsed();
    if rpc {
        if row.error.is_none() && row.size == preview.len() as u64 {
            let mut fields = crate::grpc::web_trailers(&headers, &preview);
            fields.append(&mut trailers);
            trailers = fields;
        }
        row.grpc_status = crate::store::header_value(&trailers, "grpc-status")
            .or_else(|| crate::store::header_value(&headers, "grpc-status"))
            .and_then(crate::grpc::parse_status);
    }
    if let Some(id) = id {
        let display = decode_for_display(&headers, &preview);
        store.finish(id, |s| {
            s.duration = Some(row.elapsed);
            if let Some(net) = &mut s.capture.network {
                net.first_data_after = first_data;
            }
            s.resp_size = row.size;
            s.resp_display = display;
            s.resp_truncated =
                row.size > preview.len() as u64 || row.error.is_some() && row.status != 0;
            if let Some(grpc) = &mut s.capture.grpc {
                grpc.trailers = trailers;
            } else if !preview.is_empty() {
                s.capture.raw_response = Some(crate::store::RawResponse {
                    bytes: preview,
                    har_decoded: false,
                });
            }
            s.capture.response_size_known = row.error.is_none();
            s.error = row.error.clone().unwrap_or_default();
        });
    }
    row
}
