use super::*;
use crate::breakpoints::{Decision, Message};
use crate::rules::{mapping, rewrite::Target, Action, Config, Kind};
use std::collections::VecDeque;
use std::path::Path;

pub(super) struct Flow<'a> {
    state: &'a State,
    config: Arc<Config>,
    pub(super) original: Uri,
    pub notes: Vec<String>,
    pub aborted: bool,
}

pub(super) enum Route {
    Direct(Uri),
    Local(Response<OutBody>),
}

impl<'a> Flow<'a> {
    pub fn new(state: &'a State, original: Uri, effects: Effects, config: Arc<Config>) -> Self {
        let mut notes = Vec::new();
        if effects.active() {
            notes.push(effects.summary());
        }
        Self {
            state,
            config,
            original,
            notes,
            aborted: false,
        }
    }

    pub(super) fn needs_body(&self, response: bool) -> bool {
        self.config.stops(&self.original, response)
            || self
                .config
                .rewrites(&self.original, response)
                .any(|op| op.target == Target::Body)
    }

    // Select rules by the original location. Changing a URL never makes a
    // second set of mappings execute, and response rules still match.
    async fn edit(&mut self, msg: &mut Message) -> bool {
        let response = msg.status.is_some();
        let phase = if response { "响应" } else { "请求" };
        let mut count = 0;
        let mut skipped = None;
        for op in self.config.rewrites(&self.original, response) {
            match op.apply(msg) {
                Ok(true) => count += 1,
                Ok(false) => {}
                Err(err) => {
                    skipped = Some(err);
                }
            }
        }
        if count > 0 {
            self.notes.push(format!("Rewrite {phase} ×{count}"));
        }
        if let Some(err) = skipped {
            self.notes.push(format!("部分{phase}重写跳过（{err}）"));
        }
        if self.config.stops(&self.original, response)
            && self.state.rules.snapshot().stops(&self.original, response)
        {
            let decision = self.state.rules.breaks.pause(msg.clone()).await;
            let label = match decision {
                Decision::Execute(updated) => {
                    *msg = *updated;
                    "执行"
                }
                Decision::Cancel => "原样放行",
                Decision::Abort => {
                    self.aborted = true;
                    self.notes.push(format!("{phase}断点已终止"));
                    return false;
                }
            };
            self.notes.push(format!("{phase}断点 · {label}"));
        }
        true
    }

    pub fn request_body(&self, loaded: &Loaded<Incoming>, headers: &HeaderMap) -> Option<Bytes> {
        if self.needs_body(false) {
            if let Loaded::Full(bytes) = loaded {
                return editable(bytes, headers);
            }
        }
        None
    }

    pub async fn route(&mut self, msg: &mut Message) -> Result<Route, String> {
        if !self.edit(msg).await {
            return Ok(Route::Local(text_response(
                StatusCode::FORBIDDEN,
                "TcpShow 已在请求断点终止转发",
            )));
        }
        if let Some((Action::Local(path), loc)) =
            self.config.matches(Kind::Local, &self.original).next()
        {
            if let Some(res) = mapping::local(loc, Path::new(path), &msg.uri, &msg.method).await? {
                self.notes.push("Map Local".into());
                return Ok(Route::Local(res.map(full_body)));
            }
            self.notes.push("Map Local 未找到文件 · 回源".into());
        }
        let mut target = msg.uri.clone();
        if let Some((Action::Remote(to), loc)) =
            self.config.matches(Kind::Remote, &self.original).next()
        {
            target = mapping::remote(loc, to, &msg.uri)?;
            self.notes.push(format!("Map Remote → {to}"));
        }
        if target != self.original {
            if !crate::rules::rewrite::valid_url(&target)
                || loopback_target(&target, self.state.listen_port)
            {
                return Err("目标地址无效或指向 TcpShow 自身".into());
            }
            if !same_origin(&self.original, &target) {
                strip_credentials(&mut msg.headers);
                self.notes.push("跨源 · 已移除常见凭据头".into());
            }
            let authority = target.authority().ok_or("缺少目标主机")?;
            msg.headers.insert(
                header::HOST,
                HeaderValue::from_str(authority.as_str()).map_err(|_| "目标主机无效")?,
            );
        }
        Ok(Route::Direct(target))
    }

    pub async fn response(
        &mut self,
        mut response: Response<OutBody>,
        method: &Method,
        uri: &Uri,
        downstream_head: bool,
    ) -> Result<Response<OutBody>, String> {
        if !self.config.stops(&self.original, true)
            && self.config.rewrites(&self.original, true).next().is_none()
            && downstream_head == (*method == Method::HEAD)
        {
            return Ok(response);
        }
        let mut preview = None;
        let status = response.status();
        if self.needs_body(true)
            && !downstream_head
            && method != Method::HEAD
            && !no_body(status)
            && can_buffer(&response)
        {
            (response, preview) = buffer(response).await?;
        }
        let (mut parts, mut body) = response.into_parts();
        let mut msg = Message {
            method: method.clone(),
            uri: uri.clone(),
            status: Some(status),
            headers: parts.headers,
            body: preview.clone(),
        };
        if !self.edit(&mut msg).await {
            return Ok(text_response(
                StatusCode::FORBIDDEN,
                "TcpShow 已在响应断点终止转发",
            ));
        }
        parts.status = msg.status.unwrap_or(status);
        parts.headers = msg.headers;
        if downstream_head || no_body(parts.status) {
            body = empty_body();
            if parts.status == StatusCode::NO_CONTENT
                || parts.status == StatusCode::RESET_CONTENT
                || parts.status == StatusCode::NOT_MODIFIED && parts.status != status
            {
                parts.headers.remove(header::CONTENT_LENGTH);
            }
        } else if method == Method::HEAD || no_body(status) {
            body = empty_body();
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        } else if msg.body != preview {
            if let Some(new) = msg.body {
                changed_body(&mut parts.headers, new.len());
                body = full_body(new);
            }
        }
        Ok(Response::from_parts(parts, body))
    }
}

fn no_body(status: StatusCode) -> bool {
    status.is_informational()
        || matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
}

fn port(uri: &Uri) -> u16 {
    uri.port_u16()
        .unwrap_or(if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        })
}

pub(super) fn strip_credentials(headers: &mut HeaderMap) {
    for key in [
        "cookie",
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "api-key",
        "x-auth-token",
        "referer",
    ] {
        headers.remove(key);
    }
}

pub(super) fn same_origin(a: &Uri, b: &Uri) -> bool {
    a.scheme() == b.scheme()
        && a.host()
            .unwrap_or_default()
            .eq_ignore_ascii_case(b.host().unwrap_or_default())
        && port(a) == port(b)
}

pub(super) fn resolved_loopback(uri: &Uri, listener: u16, dns: &crate::dns::Table) -> bool {
    port(uri) == listener
        && uri
            .host()
            .and_then(|host| dns.resolve(host))
            .is_some_and(|ip| listeners::is_local(&std::net::SocketAddr::new(ip, listener)))
}

fn loopback_target(uri: &Uri, listener: u16) -> bool {
    if port(uri) != listener {
        return false;
    }
    let host = uri
        .host()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|addr| {
            addr.is_loopback()
                || addr.is_unspecified()
                || matches!(addr,std::net::IpAddr::V4(ip) if crate::lan::ipv4_addrs().contains(&ip))
        })
}

pub(super) fn changed_body(headers: &mut HeaderMap, len: usize) {
    for h in [
        "content-encoding",
        "content-md5",
        "content-digest",
        "repr-digest",
        "digest",
        "etag",
        "last-modified",
        "transfer-encoding",
        "trailer",
    ] {
        headers.remove(h);
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
}

fn can_buffer(res: &Response<OutBody>) -> bool {
    if crate::grpc::is_grpc(res.headers())
        || crate::grpc::is_web(res.headers())
        || res.status() == StatusCode::PARTIAL_CONTENT
        || res.headers().contains_key(header::CONTENT_RANGE)
        || res.body().size_hint().lower() > DISPLAY_CAP as u64
    {
        return false;
    }
    let mime = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|s| s.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    !matches!(
        mime.as_str(),
        "text/event-stream"
            | "application/octet-stream"
            | "application/x-ndjson"
            | "application/json-seq"
    ) && !mime.starts_with("audio/")
        && !mime.starts_with("video/")
        && !mime.starts_with("image/")
        && !mime.starts_with("multipart/")
}

fn editable(raw: &Bytes, headers: &HeaderMap) -> Option<Bytes> {
    if raw.len() > DISPLAY_CAP || headers.contains_key(header::CONTENT_RANGE) {
        return None;
    }
    let mut encodings = headers.get_all(header::CONTENT_ENCODING).iter();
    let bytes = if let Some(value) = encodings.next() {
        if encodings.next().is_some() {
            return None;
        }
        let encoding = value.to_str().ok()?.trim();
        if encoding.eq_ignore_ascii_case("identity") {
            raw.clone()
        } else {
            let decoded = crate::store::decode_one(encoding, raw)?;
            if decoded.len() > DISPLAY_CAP {
                return None;
            }
            Bytes::from(decoded)
        }
    } else {
        raw.clone()
    };
    std::str::from_utf8(&bytes).ok()?;
    if bytes
        .iter()
        .any(|b| b.is_ascii_control() && !matches!(b, b'\r' | b'\n' | b'\t'))
    {
        return None;
    }
    Some(bytes)
}

// Only a rule which needs the response body opts into buffering. Preserve the
// original frames (including trailers) on a size limit, timeout or no change.
async fn buffer(res: Response<OutBody>) -> Result<(Response<OutBody>, Option<Bytes>), String> {
    let (parts, mut body) = res.into_parts();
    let mut frames = VecDeque::new();
    let mut len = 0;
    let mut complete = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while let Ok(next) = tokio::time::timeout_at(deadline, body.frame()).await {
        let Some(frame) = next else {
            complete = true;
            break;
        };
        let frame = frame.map_err(|e| format!("读取响应失败 · {e}"))?;
        let size = frame.data_ref().map(Bytes::len);
        frames.push_back(frame);
        let Some(size) = size else { break };
        len += size;
        if len > DISPLAY_CAP || frames.len() > 2048 {
            break;
        }
    }
    let preview = if complete {
        let mut bytes = Vec::with_capacity(len);
        for frame in &frames {
            if let Some(data) = frame.data_ref() {
                bytes.extend_from_slice(data);
            }
        }
        editable(&Bytes::from(bytes), &parts.headers)
    } else {
        None
    };
    let body = Replay { frames, body }.boxed();
    Ok((Response::from_parts(parts, body), preview))
}

struct Replay {
    frames: VecDeque<Frame<Bytes>>,
    body: OutBody,
}

impl HttpBody for Replay {
    type Data = Bytes;
    type Error = DynErr;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if let Some(frame) = self.frames.pop_front() {
            return Poll::Ready(Some(Ok(frame)));
        }
        Pin::new(&mut self.body).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.frames.is_empty() && self.body.is_end_stream()
    }
    fn size_hint(&self) -> http_body::SizeHint {
        let pending = self
            .frames
            .iter()
            .filter_map(Frame::data_ref)
            .map(|b| b.len() as u64)
            .sum::<u64>();
        let mut hint = self.body.size_hint();
        if let Some(upper) = hint.upper() {
            hint.set_upper(upper.saturating_add(pending));
        }
        hint.set_lower(hint.lower().saturating_add(pending));
        hint
    }
}
