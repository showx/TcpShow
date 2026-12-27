mod archive;
mod tabs;
mod timing;
pub use timing::NetworkTiming;

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_SESSIONS: usize = 10_000;
const SESSION_BUDGET: usize = 128 * 1024 * 1024;
pub const DISPLAY_CAP: usize = 2 * 1024 * 1024;

pub const WS_FRAME_CAP: usize = 4096;
const WS_COUNT: usize = 512;
// Also leave space for JSON escaping when saved in the session metadata.
const WS_PREVIEWS: usize = 192 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocketFrame {
    pub elapsed_ms: u64,
    pub outbound: bool,
    pub opcode: u8,
    pub fin: bool,
    pub len: u64,
    pub hex: bool,
    #[serde(default)]
    pub compressed: bool,
    #[serde(default)]
    pub modified: bool,
    #[serde(default)]
    pub injected: bool,
    #[serde(default)]
    pub truncated: bool,
    // Counts data frames in this direction even while recording is paused.
    // Needed only on fragmented messages. Older archives lack the index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_sequence: Option<u64>,
    pub preview: Arc<str>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocketLog {
    pub total: u64,
    pub sent: u64,
    pub received: u64,
    pub frames: VecDeque<WebSocketFrame>,
    #[serde(skip)]
    preview_bytes: usize,
}

impl WebSocketLog {
    pub fn push(&mut self, frame: WebSocketFrame) {
        while self.frames.len() >= WS_COUNT
            || self.preview_bytes + frame.preview.len() > WS_PREVIEWS
        {
            let Some(old) = self.frames.pop_front() else {
                return;
            };
            self.preview_bytes -= old.preview.len();
        }
        self.preview_bytes += frame.preview.len();
        self.total = self.total.saturating_add(1);
        if frame.outbound {
            self.sent = self.sent.saturating_add(frame.len);
        } else {
            self.received = self.received.saturating_add(frame.len);
        }
        self.frames.push_back(frame);
    }

    fn heap_bytes(&self) -> usize {
        allocation_cost(size_of::<Self>())
            + allocation_cost(self.frames.capacity() * size_of::<WebSocketFrame>())
            + self.preview_bytes
            + self.frames.len() * (32 + 2 * size_of::<usize>())
    }
}

// A missing block is distinct from an empty body on older recordings.
// HAR content.text is already decoded, even if Content-Encoding remains.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawResponse {
    pub har_decoded: bool,
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "archive::Capture", into = "archive::Capture")]
pub struct CaptureMeta {
    pub notes: String,
    pub raw_response: Option<RawResponse>,
    pub(crate) tab: u64,
    pub process_lookup: Option<Duration>,
    pub process: Option<crate::process::ClientProcess>,
    pub network: Option<NetworkTiming>,
    pub started_at: time::OffsetDateTime,
    pub request_version: http::Version,
    pub response_version: Option<http::Version>,
    pub request_ready_after: Duration,
    pub response_headers_after: Option<Duration>,
    pub request_size_known: bool,
    pub response_size_known: bool,
    pub tools: String,
    pub websocket: Option<Box<WebSocketLog>>,
    pub grpc: Option<Box<crate::grpc::Capture>>,
}

impl CaptureMeta {
    pub fn new(request_version: http::Version) -> Self {
        Self {
            notes: String::new(),
            tab: 0,
            raw_response: None,
            process_lookup: None,
            process: None,
            network: None,
            started_at: time::OffsetDateTime::now_utc(),
            request_version,
            response_version: None,
            request_ready_after: Duration::ZERO,
            response_headers_after: None,
            request_size_known: true,
            response_size_known: false,
            tools: String::new(),
            websocket: None,
            grpc: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub id: u64,
    pub updated: u64,
    pub capture: CaptureMeta,
    pub scheme: String,
    pub method: String,
    pub host: String,
    pub path: String,
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub req_headers: Vec<(String, String)>,
    pub resp_headers: Vec<(String, String)>,
    // The archive stores these three blocks separately to avoid JSON expansion.
    #[serde(skip)]
    pub req_body: Vec<u8>,
    #[serde(skip)]
    pub req_display: String,
    #[serde(skip)]
    pub resp_display: String,
    pub req_truncated: bool,
    pub resp_truncated: bool,
    pub req_size: u64,
    pub resp_size: u64,
    pub duration: Option<Duration>,
    pub error: String,
}

impl Session {
    pub(crate) fn body_bytes(&self, response: bool) -> Option<&[u8]> {
        let data = if response {
            self.capture
                .raw_response
                .as_ref()
                .map(|r| r.bytes.as_slice())
                .or_else(|| self.capture.grpc.as_ref().map(|g| g.response.as_slice()))?
        } else {
            self.req_body.as_slice()
        };
        (!data.is_empty()).then_some(data)
    }

    fn heap_bytes(&self) -> usize {
        let strings = [
            &self.capture.notes,
            &self.capture.tools,
            &self.scheme,
            &self.method,
            &self.host,
            &self.path,
            &self.url,
            &self.content_type,
            &self.req_display,
            &self.resp_display,
            &self.error,
        ];
        let strings_size: usize = strings.iter().map(|s| allocation_cost(s.capacity())).sum();
        let header_bytes = |headers: &Vec<(String, String)>| {
            allocation_cost(headers.capacity() * size_of::<(String, String)>())
                + headers
                    .iter()
                    .map(|(name, value)| {
                        allocation_cost(name.capacity()) + allocation_cost(value.capacity())
                    })
                    .sum::<usize>()
        };
        strings_size
            + self
                .capture
                .raw_response
                .as_ref()
                .map_or(0, |r| allocation_cost(r.bytes.capacity()))
            + self
                .capture
                .process
                .as_ref()
                .map_or(0, |p| allocation_cost(p.name.capacity()))
            + self
                .capture
                .websocket
                .as_deref()
                .map_or(0, WebSocketLog::heap_bytes)
            + self.capture.grpc.as_deref().map_or(0, |grpc| {
                allocation_cost(size_of::<crate::grpc::Capture>())
                    + allocation_cost(grpc.response.capacity())
                    + header_bytes(&grpc.request_trailers)
                    + header_bytes(&grpc.trailers)
            })
            + header_bytes(&self.req_headers)
            + header_bytes(&self.resp_headers)
            + allocation_cost(self.req_body.capacity())
    }

    pub fn status_text(&self) -> String {
        if !self.error.is_empty() && self.status == 0 {
            return "ERR".to_string();
        }
        if self.is_stream() && self.duration.is_some() {
            return "已结束".into();
        }
        if self.status == 0 {
            return "...".to_string();
        }
        self.status.to_string()
    }

    pub fn is_stream(&self) -> bool {
        matches!(self.scheme.as_str(), "tcp" | "udp")
    }

    pub fn is_grpc(&self) -> bool {
        self.capture.grpc.is_some() || self.has_type(crate::grpc::is_rpc_content_type)
    }

    pub fn is_grpc_web(&self) -> bool {
        self.has_type(crate::grpc::is_web_content_type)
    }

    fn has_type(&self, matches: fn(&str) -> bool) -> bool {
        matches(&self.content_type)
            || header_value(&self.req_headers, "content-type").is_some_and(matches)
            || header_value(&self.resp_headers, "content-type").is_some_and(matches)
    }

    pub fn grpc_status(&self) -> Option<u32> {
        let status = crate::grpc::status(self)?;
        self.is_grpc().then_some(status)
    }

    pub fn has_error(&self) -> bool {
        !self.error.is_empty() || self.grpc_status().is_some_and(|code| code != 0)
    }

    pub fn request_raw(&self) -> String {
        if self.is_stream() {
            return String::new();
        }
        let mut out = format!(
            "{} {} {:?}\n",
            self.method, self.path, self.capture.request_version
        );
        for (name, value) in &self.req_headers {
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push('\n');
        }
        out
    }

    pub fn response_raw(&self) -> String {
        if !self.error.is_empty() && self.status == 0 {
            return format!("Error: {}", self.error);
        }
        let Some(version) = self.capture.response_version else {
            return String::new();
        };
        let mut out = format!("{version:?} {}\n", self.status);
        for (name, value) in &self.resp_headers {
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push('\n');
        }
        if !self.error.is_empty() {
            out.push('\n');
            out.push_str(&self.error);
            out.push('\n');
        }
        out
    }

    pub fn curl(&self) -> Result<String, String> {
        if self.is_grpc() {
            return Err("gRPC 会话不支持复制为普通 HTTP 命令。".into());
        }
        if self.is_stream() {
            return Err("端口转发没有可复制的 HTTP 请求。".into());
        }
        if self.status == 101 {
            return Err("WebSocket 会话不支持复制为普通 HTTP 命令。".into());
        }
        if self.method == "CONNECT" {
            return Err("这条隧道记录没有可复制的 HTTP 请求。".into());
        }
        if self.req_truncated {
            return Err("请求正文未完整保存，无法生成完整的 cURL。".into());
        }
        let body = std::str::from_utf8(&self.req_body)
            .ok()
            .filter(|text| !text.contains('\0'))
            .ok_or("请求包含二进制正文，无法复制为文本命令。")?;
        let mut out = String::new();
        // curl treats a leading @ as a file reference in --data-binary.
        if body.starts_with('@') {
            out.push_str(&format!("printf '%s' '{}' | ", escape_quote(body)));
        }
        out.push_str("curl --globoff --proto '=http,https'");
        if self.method == "HEAD" && body.is_empty() {
            out.push_str(" --head");
        } else {
            out.push_str(&format!(" -X '{}'", escape_quote(&self.method)));
        }
        out.push_str(&format!(" --url '{}'", escape_quote(&self.url)));
        let connection_headers = self
            .req_headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
            .flat_map(|(_, value)| value.split(',').map(str::trim))
            .collect::<Vec<_>>();
        for (name, value) in &self.req_headers {
            let lower = name.to_ascii_lowercase();
            if matches!(lower.as_str(), "host" | "content-length")
                || crate::proxy::is_hop(&lower)
                || connection_headers
                    .iter()
                    .any(|token| token.eq_ignore_ascii_case(name))
            {
                continue;
            }
            out.push_str(" \\\n  -H '");
            out.push_str(&escape_quote(name));
            if value.is_empty() {
                out.push(';');
            } else {
                out.push_str(": ");
                out.push_str(&escape_quote(value));
            }
            out.push('\'');
        }
        if body.starts_with('@') {
            out.push_str(" \\\n  --data-binary @-");
        } else if !body.is_empty() {
            out.push_str(&format!(" \\\n  --data-binary '{}'", escape_quote(body)));
        }
        Ok(out)
    }
}

#[derive(Clone)]
pub struct Summary {
    pub grpc: bool,
    pub grpc_status: Option<u32>,
    pub request_version: http::Version,
    pub process: Option<crate::process::ClientProcess>,
    pub network: Option<NetworkTiming>,
    pub started_at: time::OffsetDateTime,
    pub request_ready_after: Duration,
    pub response_headers_after: Option<Duration>,
    pub id: u64,
    pub updated: u64,
    pub scheme: String,
    pub method: String,
    pub status: u16,
    pub has_error: bool,
    pub host: String,
    pub path: String,
    pub content_type: String,
    pub resp_size: u64,
    pub duration: Option<Duration>,
}

#[derive(Clone)]
pub struct Detail {
    pub notes: String,
    pub raw_request: Vec<u8>,
    pub raw_response: Option<RawResponse>,
    pub finished: bool,
    pub grpc: Option<Box<crate::grpc::Exchange>>,
    pub stream: bool,
    pub editable: bool,
    pub process: Option<crate::process::ClientProcess>,
    pub id: u64,
    pub updated: u64,
    pub tools: String,
    pub websocket: Option<Box<WebSocketLog>>,
    pub title: String,
    pub meta: String,
    pub timing: String,
    pub url: String,
    pub req_head: String,
    pub resp_head: String,
    pub req_body_full: String,
    pub resp_body_full: String,
    pub req_truncated: bool,
    pub resp_truncated: bool,
    pub error: String,
}

struct Inner {
    tab: u64,
    sessions: VecDeque<Session>,
    heap_bytes: usize,
    budget: usize,
    next_id: u64,
    revision: u64,
    recording: bool,
}

// Charge reserved capacity and an allowance for alignment / allocator overhead.
fn allocation_cost(capacity: usize) -> usize {
    if capacity == 0 {
        0
    } else {
        capacity + 32
    }
}

fn slot_cost(count: usize) -> usize {
    allocation_cost(count * size_of::<Session>())
}

impl Inner {
    fn enforce_budget(&mut self) {
        while self.sessions.len() > MAX_SESSIONS
            || self.heap_bytes + slot_cost(self.sessions.len()) > self.budget
        {
            if let Some(removed) = self.sessions.pop_front() {
                self.heap_bytes -= removed.heap_bytes();
            } else {
                break;
            }
        }
        if self.heap_bytes + slot_cost(self.sessions.capacity()) > self.budget {
            self.sessions.shrink_to_fit();
        }
    }
}

pub struct Store {
    pub(crate) mirror: crate::proxy::mirror::Mirror,
    pub(crate) dns: crate::dns::Overrides,
    pub(crate) processes: crate::process::Settings,
    pub(crate) ws: crate::ws_edit::Broker,
    pub(crate) rpc_breaks: crate::grpc::pause::Broker,
    inner: Mutex<Inner>,
    generation: AtomicU64,
}

impl Store {
    pub fn new() -> Self {
        Self::with_budget(SESSION_BUDGET)
    }

    fn with_budget(budget: usize) -> Self {
        Self {
            mirror: Default::default(),
            dns: Default::default(),
            processes: Default::default(),
            ws: Default::default(),
            rpc_breaks: Default::default(),
            inner: Mutex::new(Inner {
                tab: 0,
                sessions: VecDeque::new(),
                heap_bytes: 0,
                budget,
                next_id: 1,
                revision: 1,
                recording: true,
            }),
            generation: AtomicU64::new(1),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn recording(&self) -> bool {
        self.inner.lock().recording
    }

    pub fn set_recording(&self, recording: bool) {
        self.inner.lock().recording = recording;
        self.bump();
    }

    pub fn len(&self) -> usize {
        self.inner.lock().sessions.len()
    }

    pub fn begin(&self, mut session: Session) -> Option<u64> {
        let mut inner = self.inner.lock();
        if !inner.recording {
            return None;
        }
        let heap = session.heap_bytes();
        if heap + slot_cost(1) > inner.budget {
            return None;
        }
        let id = inner.next_id;
        inner.next_id += 1;
        session.id = id;
        session.capture.tab = inner.tab;
        session.updated = inner.revision;
        inner.revision += 1;
        inner.heap_bytes += heap;
        inner.sessions.push_back(session);
        inner.enforce_budget();
        drop(inner);
        self.bump();
        Some(id)
    }

    pub fn finish(&self, id: u64, edit: impl FnOnce(&mut Session)) {
        let mut inner = self.inner.lock();
        let Ok(index) = inner.sessions.binary_search_by_key(&id, |s| s.id) else {
            return;
        };
        let revision = inner.revision;
        inner.revision = revision + 1;
        let session = &mut inner.sessions[index];
        let old_heap = session.heap_bytes();
        edit(session);
        session.updated = revision;
        let new_heap = session.heap_bytes();
        inner.heap_bytes -= old_heap;
        if new_heap + slot_cost(1) > inner.budget {
            inner.sessions.remove(index);
        } else {
            inner.heap_bytes += new_heap;
            inner.enforce_budget();
        }
        drop(inner);
        self.bump();
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock();
        self.ws.clear();
        self.rpc_breaks.release(|_| true);
        inner.sessions = VecDeque::new();
        inner.heap_bytes = 0;
        drop(inner);
        self.bump();
    }

    pub fn filtered(&self, query: &str) -> Vec<Summary> {
        let Ok(query) = crate::filter::Query::parse(query) else {
            return Vec::new();
        };
        let inner = self.inner.lock();
        inner
            .sessions
            .iter()
            .filter(|session| query.matches(session))
            .map(summary_of)
            .collect()
    }

    pub fn detail(&self, id: u64) -> Option<Detail> {
        let mut detail = self.inspect(id, detail_of)?;
        // Decoding Base64 and HTTP content encoding can be expensive. Never
        // stall active connections while inspecting a gRPC-Web stream.
        if let Some(rpc) = &mut detail.grpc {
            rpc.unpack_web();
        }
        Some(detail)
    }

    pub(crate) fn inspect<R>(&self, id: u64, read: impl FnOnce(&Session) -> R) -> Option<R> {
        let inner = self.inner.lock();
        let index = inner.sessions.binary_search_by_key(&id, |s| s.id).ok()?;
        Some(read(&inner.sessions[index]))
    }

    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

fn summary_of(session: &Session) -> Summary {
    let grpc_status = session.grpc_status();
    Summary {
        grpc: session.is_grpc(),
        grpc_status,
        request_version: session.capture.request_version,
        process: session.capture.process.clone(),
        network: session.capture.network,
        started_at: session.capture.started_at,
        request_ready_after: session.capture.request_ready_after,
        response_headers_after: session.capture.response_headers_after,
        id: session.id,
        updated: session.updated,
        scheme: session.scheme.clone(),
        method: session.method.clone(),
        status: session.status,
        has_error: !session.error.is_empty() || grpc_status.is_some_and(|code| code != 0),
        host: session.host.clone(),
        path: session.path.clone(),
        content_type: if session.is_grpc_web() {
            "grpc-web".into()
        } else {
            short_type(&session.content_type)
        },
        resp_size: session
            .capture
            .websocket
            .as_ref()
            .map_or(session.resp_size, |ws| ws.received),
        duration: session.duration,
    }
}

fn detail_of(session: &Session) -> Detail {
    let grpc = session.is_grpc();
    // Frame payloads aren't HTTP bodies. Keep the handshake's HTTP sizes at
    // zero (e.g. for HAR) and show the retained capture's byte counts here.
    let (sent, received, protocol) = match &session.capture.websocket {
        Some(ws) => (
            format!("发送 {}", format_bytes(ws.sent)),
            format!("接收 {}", format_bytes(ws.received)),
            if session.scheme == "https" {
                "WSS"
            } else {
                "WS"
            },
        ),
        None if session.is_stream() => (
            format!("发送 {}", format_bytes(session.req_size)),
            format!("接收 {}", format_bytes(session.resp_size)),
            session.method.as_str(),
        ),
        None => (
            format!("请求 {}", format_bytes(session.req_size)),
            format!("响应 {}", format_bytes(session.resp_size)),
            if session.scheme == "https" {
                "HTTPS"
            } else {
                "HTTP"
            },
        ),
    };
    let mut meta = format!(
        "{}  ·  {sent}  ·  {received}  ·  {}  ·  {protocol}",
        session.status_text(),
        session
            .duration
            .map_or_else(|| "进行中".into(), |d| format_duration(Some(d))),
    );
    if !session.is_stream() {
        let version = session.capture.request_version;
        if session.is_grpc_web() {
            meta.push_str("  ·  gRPC-Web");
        } else if grpc {
            meta.push_str("  ·  gRPC");
        }
        meta.push_str(&format!("  ·  {version:?}"));
        if let Some(upstream) = session.capture.response_version.filter(|v| *v != version) {
            meta.push_str(&format!(" → {upstream:?}"));
        }
    }
    Detail {
        notes: session.capture.notes.clone(),
        raw_request: if grpc || session.is_stream() {
            Vec::new()
        } else {
            session.req_body.clone()
        },
        raw_response: session.capture.raw_response.clone(),
        finished: session.duration.is_some(),
        grpc: grpc.then(|| Box::new(crate::grpc::Exchange::new(session))),
        stream: session.is_stream(),
        editable: !session.is_stream()
            && !grpc
            && session.status != 101
            && session.method != "CONNECT"
            && session.content_type != "websocket",
        process: session.capture.process.clone(),
        id: session.id,
        updated: session.updated,
        tools: session.capture.tools.clone(),
        websocket: session.capture.websocket.clone(),
        title: format!("{} {}", session.method, session.url),
        meta,
        timing: timing_of(session),
        url: session.url.clone(),
        req_head: session.request_raw(),
        resp_head: session.response_raw(),
        req_body_full: session.req_display.clone(),
        resp_body_full: session.resp_display.clone(),
        req_truncated: session.req_truncated,
        resp_truncated: session.resp_truncated,
        error: session.error.clone(),
    }
}

fn timing_of(session: &Session) -> String {
    let meta = &session.capture;
    let start = meta
        .started_at
        .to_offset(time::UtcOffset::UTC)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| meta.started_at.to_string());
    let mut text = format!("开始时间（UTC）  {start}");
    let elapsed = |d: Duration| format!("{:.2} ms", d.as_secs_f64() * 1000.0);
    if session.method == "CONNECT" {
        let duration = session.duration.map_or_else(|| "未记录".into(), elapsed);
        text.push_str(&format!("\nCONNECT 建连至失败  {duration}"));
        return text;
    }
    if let Some(lookup) = meta.process_lookup {
        let scope = if session.is_stream() {
            "已计入连接时长"
        } else {
            "已计入请求准备"
        };
        text.push_str(&format!("\n进程查询  {}（{scope}）", elapsed(lookup)));
    }
    if session.is_stream() {
        let first = meta
            .response_headers_after
            .map_or_else(|| "尚未收到".into(), elapsed);
        let total = session.duration.map_or_else(|| "进行中".into(), elapsed);
        return format!("{text}\n首次收到数据  {first}\n连接时长  {total}");
    }
    if let Some(net) = meta.network {
        text.push_str(&timing::description(session, net));
        return text;
    }
    let ready = meta.request_ready_after;
    let (wait, receive) = match meta.response_headers_after {
        Some(headers) => {
            let receive = match session.duration {
                Some(end) if !session.error.is_empty() => {
                    format!("{}（传输中断）", elapsed(end.saturating_sub(headers)))
                }
                Some(end) => elapsed(end.saturating_sub(headers)),
                None => "传输中".into(),
            };
            (elapsed(headers.saturating_sub(ready)), receive)
        }
        None => {
            let wait = match session.duration {
                Some(end) => format!("{}（未收到响应头）", elapsed(end.saturating_sub(ready))),
                None if !session.error.is_empty() => "未收到响应头".into(),
                None => "等待中".into(),
            };
            (wait, "尚未开始".into())
        }
    };
    let transfer = if meta.websocket.is_some() {
        "WebSocket 连接"
    } else {
        "响应传输"
    };
    text.push_str(&format!(
        "\n请求准备  {}\n等待上游响应头  {wait}\n{transfer}  {receive}",
        elapsed(ready)
    ));
    text
}

pub fn format_bytes(n: u64) -> String {
    if n < 1024 {
        return format!("{n} B");
    }
    if n < 1024 * 1024 {
        return format!("{:.1} KB", n as f64 / 1024.0);
    }
    format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
}

pub fn format_duration(duration: Option<Duration>) -> String {
    let Some(duration) = duration else {
        return String::new();
    };
    if !duration.is_zero() && duration.as_millis() == 0 {
        "<1 ms".into()
    } else if duration.as_secs() == 0 {
        format!("{} ms", duration.as_millis())
    } else {
        format!("{:.1} s", duration.as_secs_f64())
    }
}

pub fn decode_for_display(headers: &[(String, String)], body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    let encoding = header_value(headers, "content-encoding");
    let decoded = decode_encodings(encoding, body);
    let mut content_type = header_value(headers, "content-type")
        .unwrap_or("")
        .to_string();
    if let Some((left, _)) = content_type.split_once(';') {
        content_type = left.trim().to_string();
    }
    let show_json = content_type.to_ascii_lowercase().contains("json") || looks_json(&decoded);
    if show_json {
        if let Ok(value) = serde_json::from_slice::<Value>(trim_ascii(&decoded)) {
            if let Some(text) = pretty_json(&value) {
                return text;
            }
        }
    }
    if std::str::from_utf8(&decoded).is_ok() && !decoded.contains(&0) {
        return String::from_utf8_lossy(&decoded).into_owned();
    }
    hex_dump(&decoded)
}

// Deeply nested compact JSON can expand far beyond the capture limit when
// indented. If that happens, keep the original complete text for inspection.
pub(crate) fn pretty_json(value: &Value) -> Option<String> {
    let mut pretty = PrettyBuffer(Vec::new());
    serde_json::to_writer_pretty(&mut pretty, value).ok()?;
    String::from_utf8(pretty.0).ok()
}

struct PrettyBuffer(Vec<u8>);

impl Write for PrettyBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > DISPLAY_CAP - self.0.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "JSON 超出显示上限",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn decode_encodings(encoding: Option<&str>, body: &[u8]) -> Vec<u8> {
    let Some(encoding) = encoding else {
        return body.to_vec();
    };
    let parts: Vec<&str> = encoding
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty() && !part.eq_ignore_ascii_case("identity"))
        .collect();
    let mut data = body.to_vec();
    for part in parts.into_iter().rev() {
        if let Some(next) = decode_one(part, &data) {
            data = next;
        }
    }
    if data.len() > DISPLAY_CAP {
        data.truncate(DISPLAY_CAP);
    }
    data
}

pub(crate) fn decode_one(encoding: &str, data: &[u8]) -> Option<Vec<u8>> {
    match encoding.to_ascii_lowercase().as_str() {
        "gzip" | "x-gzip" => read_limited(GzDecoder::new(data)),
        "deflate" => {
            read_limited(DeflateDecoder::new(data)).or_else(|| read_limited(ZlibDecoder::new(data)))
        }
        "br" => read_limited(brotli::Decompressor::new(data, 4096)),
        _ => None,
    }
}

fn read_limited(reader: impl Read) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    reader
        .take(DISPLAY_CAP as u64 + 1)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

fn looks_json(body: &[u8]) -> bool {
    let body = trim_ascii(body);
    body.len() > 1
        && ((body[0] == b'{' && body[body.len() - 1] == b'}')
            || (body[0] == b'[' && body[body.len() - 1] == b']'))
}

fn trim_ascii(body: &[u8]) -> &[u8] {
    let start = body
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(body.len());
    let end = body
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(start);
    &body[start..end]
}

pub(crate) fn hex_dump(data: &[u8]) -> String {
    let shown = data.len().min(1024);
    let mut out = String::from("[binary]\n");
    for (row, chunk) in data[..shown].chunks(16).enumerate() {
        out.push_str(&format!("{:08x}  ", row * 16));
        for (index, byte) in chunk.iter().enumerate() {
            if index == 8 {
                out.push(' ');
            }
            out.push_str(&format!("{byte:02x} "));
        }
        let pad = 16 - chunk.len();
        for index in 0..pad {
            if chunk.len() + index == 8 {
                out.push(' ');
            }
            out.push_str("   ");
        }
        out.push(' ');
        for byte in chunk {
            out.push(if (32..127).contains(byte) {
                *byte as char
            } else {
                '.'
            });
        }
        out.push('\n');
    }
    if data.len() > shown {
        out.push_str(&format!("\n… 还有 {} 字节未显示\n", data.len() - shown));
    }
    out
}

fn short_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn escape_quote(value: &str) -> String {
    value.replace('\'', "'\\''")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn grpc_status_prefers_trailers_and_handles_trailers_only() {
        let mut rpc = sample("POST", "rpc.test", "/svc/Call", "https://rpc.test/svc/Call");
        rpc.capture.request_version = http::Version::HTTP_2;
        rpc.req_headers = vec![("Content-Type".into(), "application/grpc+proto".into())];
        rpc.resp_headers = vec![
            ("grpc-status".into(), "7".into()),
            ("grpc-message".into(), "%E6%8B%92%E7%BB%9D%20a+b".into()),
        ];
        rpc.status = 200;
        assert!(rpc.curl().is_err());
        let detail = detail_of(&rpc);
        assert!(!detail.editable);
        let grpc = detail.grpc.unwrap();
        assert_eq!(grpc.status, Some(7));
        assert_eq!(grpc.message, "拒绝 a+b");
        let store = Store::new();
        let id = store.begin(rpc).unwrap();
        let filtered = store.filtered("error:true grpc:true grpcstatus:7");
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].grpc && filtered[0].has_error);
        assert_eq!(filtered[0].grpc_status, Some(7));
        store.finish(id, |s| {
            s.capture.grpc = Some(Box::new(crate::grpc::Capture {
                trailers: vec![("Grpc-Status".into(), "0".into())],
                ..Default::default()
            }));
        });
        assert_eq!(store.filtered("grpcstatus:0 error:false")[0].id, id);
        store.finish(id, |s| {
            s.capture.grpc.as_mut().unwrap().trailers[0].1 = "+0".into()
        });
        assert!(store.filtered("grpcstatus:0").is_empty());
        assert!(store.detail(id).unwrap().grpc.unwrap().invalid_status);
    }

    #[test]
    fn grpc_response_and_trailer_capacity_count_toward_the_session_budget() {
        let store = Store::with_budget(8192);
        for reserve_response in [false, true] {
            let mut rpc = sample("POST", "rpc.test", "/", "http://rpc.test/");
            rpc.capture.grpc = Some(Box::default());
            let id = store.begin(rpc).unwrap();
            store.finish(id, |s| {
                let grpc = s.capture.grpc.as_mut().unwrap();
                if reserve_response {
                    grpc.response.reserve(8192);
                } else {
                    grpc.request_trailers
                        .push(("x".into(), String::with_capacity(8192)));
                }
            });
            assert!(store.detail(id).is_none());
        }
    }

    #[test]
    fn pretty_prints_json() {
        let headers = vec![("Content-Type".into(), "application/json".into())];
        let text = decode_for_display(&headers, br#"{"a":1}"#);
        assert!(text.contains("\"a\""));
        assert!(text.contains('\n'));
    }

    #[test]
    fn large_indented_json_falls_back_to_the_original_text() {
        let json = format!(
            "{}0{}{}",
            "[".repeat(32),
            ",0".repeat(40_000),
            "]".repeat(32)
        );
        assert!(json.len() < DISPLAY_CAP);
        assert_eq!(decode_for_display(&[], json.as_bytes()), json);
    }

    #[test]
    fn decodes_gzip_json() {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(br#"{"a":1}"#).unwrap();
        let gzip = encoder.finish().unwrap();
        let headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Content-Encoding".into(), "gzip".into()),
        ];
        let text = decode_for_display(&headers, &gzip);
        assert!(text.contains("\"a\""), "{text}");
    }

    #[test]
    fn filters_and_pauses() {
        let store = Store::new();
        store
            .begin(sample(
                "GET",
                "example.com",
                "/hello",
                "http://example.com/hello",
            ))
            .unwrap();
        store
            .begin(sample("POST", "api.test", "/v1", "http://api.test/v1"))
            .unwrap();
        assert_eq!(store.filtered("example").len(), 1);
        assert_eq!(store.filtered("POST").len(), 1);
        store.set_recording(false);
        assert!(store.begin(sample("GET", "x", "/", "http://x/")).is_none());
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn detail_timing_reflects_observed_stages_and_connect_failures() {
        let mut s = sample("GET", "api.test", "/", "https://api.test/");
        s.capture.started_at = time::OffsetDateTime::UNIX_EPOCH;
        s.capture.request_ready_after = Duration::from_millis(5);
        let pending = detail_of(&s).timing;
        assert!(pending.contains("1970-01-01T00:00:00Z"));
        assert!(pending.contains("等待上游响应头  等待中"));
        s.capture.response_headers_after = Some(Duration::from_millis(19));
        assert!(detail_of(&s).timing.contains("响应传输  传输中"));
        s.duration = Some(Duration::from_millis(42));
        let finished = detail_of(&s).timing;
        assert!(
            finished.contains("请求准备  5.00 ms\n等待上游响应头  14.00 ms\n响应传输  23.00 ms")
        );
        s.error = "连接中断".into();
        assert!(detail_of(&s).timing.contains("23.00 ms（传输中断）"));
        s.capture.response_headers_after = None;
        assert!(detail_of(&s).timing.contains("37.00 ms（未收到响应头）"));
        s.method = "CONNECT".into();
        let failed = detail_of(&s).timing;
        assert!(failed.contains("CONNECT 建连至失败  42.00 ms"));
        assert!(!failed.contains("等待上游响应头"));
    }

    #[test]
    fn retained_capacity_is_bounded_on_insert_update_and_clear() {
        let request = || sample("GET", "a", "/", "http://a/");
        let base = request().heap_bytes() + size_of::<Session>();
        let store = Store::with_budget(3 * base + 2_600);
        let first = store.begin(request()).unwrap();
        let second = store.begin(request()).unwrap();
        let third = store.begin(request()).unwrap();
        // Merely reserving capacity consumes memory, even for an empty response.
        store.finish(third, |s| {
            s.resp_display = String::with_capacity(2_600 + base / 2)
        });
        assert!(store.inspect(first, |_| ()).is_none());
        assert!(store.inspect(second, |_| ()).is_some());
        assert!(store.inspect(third, |_| ()).is_some());
        let check = || {
            let inner = store.inner.lock();
            assert_eq!(
                inner.heap_bytes,
                inner
                    .sessions
                    .iter()
                    .map(Session::heap_bytes)
                    .sum::<usize>()
            );
            assert!(inner.heap_bytes + slot_cost(inner.sessions.capacity()) <= inner.budget);
        };
        check();

        let mut too_large = request();
        too_large
            .req_headers
            .push(("X".into(), String::with_capacity(20_000)));
        assert!(store.begin(too_large).is_none());
        assert_eq!(store.len(), 2);
        store.finish(second, |s| s.req_body = Vec::with_capacity(20_000));
        assert!(store.inspect(second, |_| ()).is_none());
        assert!(store.inspect(third, |_| ()).is_some());
        check();
        // A late update for an evicted ID cannot revive it.
        store.finish(first, |_| panic!("已淘汰会话仍被更新"));
        store.clear();
        check();
        assert_eq!(store.inner.lock().sessions.capacity(), 0);
        let large_request = || {
            let mut s = request();
            s.req_body = Vec::with_capacity(2_000);
            s
        };
        let one = store.begin(large_request()).unwrap();
        let two = store.begin(large_request()).unwrap();
        assert!(store.inspect(one, |_| ()).is_none());
        assert!(store.inspect(two, |_| ()).is_some());
        check();
    }

    #[test]
    fn filters_on_applied_network_tools_and_completed_duration() {
        let store = Store::new();
        let mut request = sample("GET", "x", "/", "http://x/");
        request.capture.tools = "延迟 500 ms".into();
        let id = store.begin(request).unwrap();
        store.begin(sample("GET", "y", "/", "http://y/")).unwrap();
        assert_eq!(store.filtered("tools:true").len(), 1);
        assert!(store.filtered("minms:0").is_empty());
        store.finish(id, |s| s.duration = Some(Duration::from_millis(500)));
        assert_eq!(store.filtered("tools:TRUE minms:500")[0].id, id);
        assert_eq!(store.filtered("-tools:true").len(), 1);
        assert!(store.filtered("minms:501").is_empty());
        assert!(store.filtered("-minms:-1").is_empty());
        assert!(store.filtered("-tools:yes").is_empty());
        assert_eq!(format_duration(Some(Duration::from_micros(1))), "<1 ms");
    }

    #[test]
    fn combines_fields_keywords_and_exclusions() {
        let store = Store::new();
        let mut request = sample(
            "GET",
            "Api.Test:8000",
            "/items",
            "https://Api.Test:8000/items",
        );
        request.scheme = "https".into();
        request.status = 404;
        request.content_type = "application/json; charset=utf-8".into();
        let recorded = store.begin(request).unwrap();
        let mut failed = sample("POST", "img.test", "/图片", "http://img.test/图片");
        failed.error = "上游连接失败".into();
        let failed_id = store.begin(failed).unwrap();
        let ids = |query| {
            store
                .filtered(query)
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };

        assert_eq!(
            ids("method:get STATUS:4XX host:api path:ITEM type:json scheme:https error:false"),
            [recorded]
        );
        assert_eq!(ids("items status:404 -type:image -host:img"), [recorded]);
        assert_eq!(ids(r#"type:"json; charset=UTF-8""#), [recorded]);
        assert_eq!(ids("https://api.test:8000/items"), [recorded]);
        assert_eq!(ids("api.test:8000"), [recorded]);
        assert_eq!(ids("图片 error:TRUE -status:4xx"), [failed_id]);
        assert_eq!(ids("err -api"), [failed_id]);
        assert_eq!(ids(""), [recorded, failed_id]);
        for query in [
            "method:GE",
            "scheme:http -图片",
            "status:200",
            "-error:typo",
            "status:4",
            "host:",
            "\"open",
        ] {
            assert!(ids(query).is_empty(), "{query}");
        }
    }

    #[test]
    fn curl_escapes_quotes() {
        let mut session = sample("POST", "example.com", "/a", "http://example.com/a");
        session.req_headers = vec![("X-Name".into(), "a'b".into())];
        session.req_body = b"n'ame".to_vec();
        let curl = session.curl().unwrap();
        assert!(curl.contains("-X 'POST' --url 'http://example.com/a'"));
        assert!(!curl.contains(" -k"));
        assert!(curl.contains("-H 'X-Name: a'\\''b'"));
        assert!(curl.contains("--data-binary 'n'\\''ame'"));
    }

    #[test]
    fn curl_preserves_literal_at_body_and_refuses_incomplete_body() {
        let mut session = sample("GET", "test", "/", "http://test/");
        session.req_body = b"@literal".to_vec();
        let command = session.curl().unwrap();
        assert!(command.starts_with("printf '%s' '@literal' | curl"));
        assert!(command.contains("--data-binary @-"));
        session.req_truncated = true;
        assert!(session.curl().is_err());
        session.req_truncated = false;
        session.req_body = vec![0];
        assert!(session.curl().is_err());
    }

    #[test]
    fn har_redacts_sensitive_fields_and_distinguishes_unknown_sizes() {
        let store = Store::new();
        let skipped = store
            .begin(sample("GET", "other.test", "/", "http://other.test/"))
            .unwrap();
        let mut request = sample(
            "POST",
            "[::1]:8080",
            "/a?k=hidden-query",
            "http://user:hidden-password@[::1]:8080/a?k=hidden-query",
        );
        request.req_headers = vec![
            ("Cookie".into(), "key=hidden-cookie".into()),
            ("Authorization".into(), "Bearer hidden-token".into()),
            (
                "Content-Type".into(),
                "multipart/form-data; boundary=hidden-boundary".into(),
            ),
        ];
        request.capture.request_size_known = false;
        request.req_size = 123;
        let pending = store.begin(request).unwrap();
        let mut failed = sample("GET", "failed.test", "/", "http://failed.test/");
        failed.error = "hidden-error".into();
        let failed = store.begin(failed).unwrap();
        let mut export = Vec::new();
        assert_eq!(
            crate::har::write(&store, &[pending, 99, failed], &mut export).unwrap(),
            2
        );
        let raw = std::str::from_utf8(&export).unwrap();
        assert!(!raw.contains("hidden-"));
        assert!(!raw.contains("other.test"));
        let har: Value = serde_json::from_slice(&export).unwrap();
        let entries = har["log"]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["_captureState"], "pending");
        assert_eq!(entries[0]["request"]["bodySize"], -1);
        assert_eq!(entries[0]["request"]["url"], "http://[::1]:8080/a");
        assert_eq!(
            entries[0]["request"]["headers"][2]["value"],
            "multipart/form-data"
        );
        assert_eq!(entries[1]["_captureState"], "failed");
        assert_eq!(entries[1]["response"]["bodySize"], -1);
        store.clear();
        export.clear();
        assert_eq!(
            crate::har::write(&store, &[skipped], &mut export).unwrap(),
            0
        );
        let har: Value = serde_json::from_slice(&export).unwrap();
        assert_eq!(har["log"]["entries"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn network_and_process_roundtrip_while_har_omits_client_identity_and_raw_streams() {
        let live = Store::new();
        let mut s = sample(
            "POST",
            "example.test",
            "/items",
            "https://example.test/items",
        );
        s.scheme = "https".into();
        s.status = 200;
        s.capture.response_version = Some(http::Version::HTTP_2);
        s.capture.started_at = time::OffsetDateTime::UNIX_EPOCH;
        s.capture.process = Some(crate::process::ClientProcess {
            name: "Private Browser".into(),
            pid: 12591,
        });
        let ms = Duration::from_millis;
        let network = NetworkTiming {
            remote: Some("127.0.0.1:4343".parse().unwrap()),
            reused: Some(false),
            before: ms(9),
            dns: Some(ms(2)),
            tcp: Some(ms(5)),
            tls: Some(ms(7)),
            send: Some(ms(4)),
            first_data_after: Some(ms(49)),
        };
        s.capture.network = Some(network);
        s.capture.request_ready_after = ms(3);
        s.capture.response_headers_after = Some(ms(45));
        s.duration = Some(ms(63));
        let id = live.begin(s).unwrap();
        let mut stream = sample("UDP", "localhost:8080", "/", "udp://localhost:8080/");
        stream.scheme = "udp".into();
        stream.duration = Some(ms(12));
        let raw_id = live.begin(stream).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scoped.tcpshow");
        assert_eq!(live.save_archive(&[id, raw_id], &path).unwrap(), 2);
        let loaded = Store::open_archive(&path).unwrap();
        assert_eq!(
            loaded.filtered("process:browser pid:12591")[0].network,
            Some(network)
        );
        assert_eq!(loaded.filtered("-process:*")[0].scheme, "udp");
        assert!(loaded.filtered("pid:1259").is_empty());
        let stream = loaded.detail(raw_id).unwrap();
        assert!(stream.stream && !stream.editable && stream.meta.contains("UDP"));
        assert!(!stream.req_head.contains("HTTP"));
        assert!(loaded.inspect(raw_id, |s| s.curl().is_err()).unwrap());

        let mut buf = Vec::new();
        assert_eq!(
            crate::har::write(&loaded, &[id, raw_id], &mut buf).unwrap(),
            1
        );
        let raw = std::str::from_utf8(&buf).unwrap();
        for forbidden in ["12591", "Private Browser", "127.0.0.1", "UDP"] {
            assert!(!raw.contains(forbidden));
        }
        let har: Value = serde_json::from_slice(&buf).unwrap();
        let entry = &har["log"]["entries"][0];
        let timings = &entry["timings"];
        assert_eq!(entry["time"], 63.);
        assert_eq!(timings["blocked"], 12.);
        assert_eq!(timings["dns"], 2.);
        assert_eq!(timings["connect"], 12.);
        assert_eq!(timings["ssl"], 7.);
        assert_eq!(timings["send"], 4.);
        assert_eq!(timings["wait"], 15.);
        assert_eq!(timings["receive"], 18.);
        let har = dir.path().join("shared.har");
        std::fs::write(&har, &buf).unwrap();
        let imported = crate::har::read(&har).unwrap();
        let net = imported.filtered("")[0].network.unwrap();
        assert_eq!(net.tcp, Some(ms(5)));
        assert_eq!(net.tls, Some(ms(7)));
        assert_eq!(net.setup(), ms(14));
        assert!(imported
            .detail(1)
            .unwrap()
            .timing
            .contains("等待响应头  15.00 ms"));
    }

    pub(crate) fn sample(method: &str, host: &str, path: &str, url: &str) -> Session {
        Session {
            id: 0,
            updated: 0,
            capture: CaptureMeta::new(http::Version::HTTP_11),
            scheme: "http".into(),
            method: method.into(),
            host: host.into(),
            path: path.into(),
            url: url.into(),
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
            duration: None,
            error: String::new(),
        }
    }
}
