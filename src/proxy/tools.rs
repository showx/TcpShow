//! Per-request settings. In-flight streams keep the profile they started with.
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::{header, HeaderMap, HeaderValue, Method, Uri};
use http_body::{Body, Frame, SizeHint};
use tokio::time::{Instant, Sleep};

#[derive(Clone, Default, PartialEq)]
pub struct NetworkTools {
    pub host: String,
    pub path: String,
    pub effects: Effects,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Effects {
    pub no_cache: bool,
    pub block_cookies: bool,
    pub delay_ms: u32,
    pub upload_kib: u32,
    pub download_kib: u32,
}

impl NetworkTools {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.host.is_empty() {
            let Ok(authority) = self.host.parse::<http::uri::Authority>() else {
                return Err("请填写单个主机名，可带端口，例如 api.example.com:8080");
            };
            if authority.host().is_empty()
                || authority.as_str().contains(['@', '*'])
                || (authority.host() != self.host && authority.port_u16().unwrap_or(0) == 0)
            {
                return Err("请检查主机名和端口，不支持通配符、协议、路径或账号");
            }
        }
        if !self.path.is_empty()
            && (!self.path.starts_with('/')
                || self.path.contains(['?', '#'])
                || self.path.chars().any(char::is_whitespace))
        {
            return Err("路径前缀应以 / 开头，请去掉查询参数、空格和片段");
        }
        Ok(())
    }

    pub(super) fn matching(&self, uri: &Uri) -> Effects {
        if !self.host.is_empty() {
            let Ok(target) = self.host.parse::<http::uri::Authority>() else {
                return Effects::default();
            };
            let port = uri
                .port_u16()
                .unwrap_or(if uri.scheme_str() == Some("https") {
                    443
                } else {
                    80
                });
            if !uri
                .host()
                .is_some_and(|h| h.eq_ignore_ascii_case(target.host()))
                || target.port_u16().is_some_and(|p| p != port)
            {
                return Effects::default();
            }
        }
        if uri.path().starts_with(&self.path) {
            self.effects
        } else {
            Effects::default()
        }
    }
}

impl Effects {
    pub fn active(self) -> bool {
        self != Self::default()
    }

    pub fn summary(self) -> String {
        let mut labels = Vec::new();
        if self.delay_ms > 0 {
            labels.push(format!("延迟 {} ms", self.delay_ms));
        }
        if self.upload_kib > 0 {
            labels.push(format!("上传 {} KiB/s", self.upload_kib));
        }
        if self.download_kib > 0 {
            labels.push(format!("下载 {} KiB/s", self.download_kib));
        }
        if self.no_cache {
            labels.push("禁用缓存".into());
        }
        if self.block_cookies {
            labels.push("拦截 Cookie".into());
        }
        labels.join(" · ")
    }

    pub(super) fn request(self, method: &Method, headers: &mut HeaderMap) {
        if self.block_cookies {
            headers.remove(header::COOKIE);
        }
        if self.no_cache {
            // On writes these are preconditions protecting resources from overwrites.
            if method == Method::GET || method == Method::HEAD {
                headers.remove(header::IF_MODIFIED_SINCE);
                headers.remove(header::IF_NONE_MATCH);
            }
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        }
    }

    pub(super) fn response(self, headers: &mut HeaderMap) {
        if self.block_cookies {
            headers.remove(header::SET_COOKIE);
        }
        if self.no_cache {
            headers.remove(header::ETAG);
            headers.remove(header::LAST_MODIFIED);
            headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store, no-cache"),
            );
        }
    }
}

// Only exclude time deliberately spent pacing uploads from the upstream timeout.
// An untrusted Content-Length must not be able to postpone a timeout by itself.
#[derive(Default, Clone)]
pub(super) struct UploadDelay(Arc<AtomicU64>);

impl UploadDelay {
    pub(super) async fn timeout(self, limit: Duration) {
        let start = Instant::now();
        let mut deadline = start + limit;
        loop {
            tokio::time::sleep_until(deadline).await;
            let planned = Duration::from_nanos(self.0.load(Ordering::Relaxed));
            deadline = start + limit + planned;
            if deadline <= Instant::now() {
                return;
            }
        }
    }
}

/// Keep at most one upstream data frame, splitting even large pre-buffered
/// uploads into small pieces. Backpressure, errors and trailers are preserved.
pub(super) struct Paced<B> {
    body: B,
    bytes_per_sec: usize,
    pending: Bytes,
    timer: Option<Pin<Box<Sleep>>>,
    piece: usize,
    upload: Option<UploadDelay>,
    response: Option<Effects>,
}

impl<B> Paced<B> {
    pub(super) fn new(body: B, kib: u32, upload: Option<UploadDelay>) -> Self {
        Self {
            body,
            bytes_per_sec: kib as usize * 1024,
            pending: Bytes::new(),
            timer: None,
            piece: 0,
            upload,
            response: None,
        }
    }

    pub(super) fn response(body: B, effects: Effects) -> Self {
        let mut paced = Self::new(body, effects.download_kib, None);
        paced.response = Some(effects);
        paced
    }
}

impl<B: Body<Data = Bytes> + Unpin> Body for Paced<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        if this.pending.is_empty() {
            let mut frame = std::task::ready!(Pin::new(&mut this.body).poll_frame(cx));
            if let (Some(effects), Some(Ok(frame))) = (this.response, &mut frame) {
                if let Some(trailers) = frame.trailers_mut() {
                    super::streaming::filter_trailers(trailers, effects, false);
                }
            }
            if this.bytes_per_sec == 0 {
                return Poll::Ready(frame);
            }
            match frame {
                Some(Ok(frame)) if frame.data_ref().is_some_and(|b| !b.is_empty()) => {
                    this.pending = frame.into_data().unwrap();
                }
                other => return Poll::Ready(other),
            }
        }
        if this.piece == 0 {
            // Aim for a visible update every 20 ms, up to 64 KiB per write.
            this.piece = this
                .pending
                .len()
                .min((this.bytes_per_sec / 50).clamp(1, 65536));
            let delay = Duration::from_secs_f64(this.piece as f64 / this.bytes_per_sec as f64);
            if let Some(upload) = &this.upload {
                upload
                    .0
                    .fetch_add(delay.as_nanos() as u64, Ordering::Relaxed);
            }
            let now = Instant::now();
            match &mut this.timer {
                Some(timer) => {
                    // Account for timer resolution, not time spent waiting on the network.
                    let last = timer.deadline().max(now - Duration::from_millis(2));
                    timer.as_mut().reset(last + delay);
                }
                None => this.timer = Some(Box::pin(tokio::time::sleep_until(now + delay))),
            }
        }
        std::task::ready!(this.timer.as_mut().unwrap().as_mut().poll(cx));
        let data = this.pending.split_to(std::mem::take(&mut this.piece));
        Poll::Ready(Some(Ok(Frame::data(data))))
    }

    fn is_end_stream(&self) -> bool {
        self.pending.is_empty() && self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let mut hint = self.body.size_hint();
        let extra = self.pending.len() as u64;
        if let Some(upper) = hint.upper() {
            hint.set_upper(upper.saturating_add(extra));
        }
        hint.set_lower(hint.lower().saturating_add(extra));
        hint
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, Full};

    #[test]
    fn scope_is_exact_with_optional_port_and_path() {
        let mut rules = NetworkTools {
            host: "API.test:443".into(),
            path: "/v1/".into(),
            ..Default::default()
        };
        rules.effects.no_cache = true;
        assert!(rules.validate().is_ok());
        let applies = |url: &str| rules.matching(&url.parse().unwrap()).active();
        assert!(applies("https://api.test/v1/a?q=x"));
        assert!(!applies("https://myapi.test/v1/"));
        assert!(!applies("https://api.test/v10/"));
        assert!(!applies("http://api.test/v1/"));
        for host in [
            "invalid:99999",
            "api.test:",
            "a@b",
            "https://abc",
            "abc/q",
            "*.test",
        ] {
            rules.host = host.into();
            assert!(rules.validate().is_err(), "{host}");
        }
        rules.host = "[::1]:8080".into();
        assert!(rules.validate().is_ok());
        assert!(rules
            .matching(&"http://[::1]:8080/v1/".parse().unwrap())
            .active());
    }

    #[test]
    fn keeps_write_preconditions() {
        let effects = Effects {
            no_cache: true,
            ..Default::default()
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        effects.request(&Method::PUT, &mut headers);
        assert_eq!(headers[header::IF_NONE_MATCH], "*");
        effects.request(&Method::GET, &mut headers);
        assert!(!headers.contains_key(header::IF_NONE_MATCH));
    }

    #[tokio::test]
    async fn pacing_preserves_length_and_payload() {
        let bytes = Bytes::from(vec![8; 1024]);
        let mut body = Paced::new(Full::new(bytes.clone()), 10, None);
        let start = Instant::now();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert!(!body.is_end_stream());
        assert_eq!(
            body.size_hint().exact().unwrap() as usize,
            bytes.len() - first.len()
        );
        let rest = body.collect().await.unwrap().to_bytes();
        assert_eq!(rest, bytes.slice(first.len()..));
        assert!(start.elapsed() >= Duration::from_millis(95));
    }
}
