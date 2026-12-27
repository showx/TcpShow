use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Duration;

/// Disjoint costs between request preparation and receiving upstream headers.
/// first_data_after is a milestone relative to session start, never a cost.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkTiming {
    pub remote: Option<SocketAddr>,
    pub reused: Option<bool>,
    pub before: Duration,
    pub dns: Option<Duration>,
    pub tcp: Option<Duration>,
    pub tls: Option<Duration>,
    pub send: Option<Duration>,
    pub first_data_after: Option<Duration>,
}

impl NetworkTiming {
    pub fn setup(self) -> Duration {
        self.dns
            .unwrap_or_default()
            .saturating_add(self.tcp.unwrap_or_default())
            .saturating_add(self.tls.unwrap_or_default())
    }

    // Keep sums consistent even for rounded, partial, or inconsistent imported timings.
    pub fn parts(self, mut available: Duration) -> [Duration; 6] {
        let mut take = |amount: Duration| {
            let duration = amount.min(available);
            available -= duration;
            duration
        };
        [
            take(self.before),
            take(self.dns.unwrap_or_default()),
            take(self.tcp.unwrap_or_default()),
            take(self.tls.unwrap_or_default()),
            take(self.send.unwrap_or_default()),
            available,
        ]
    }
}

pub(super) fn description(session: &super::Session, net: NetworkTiming) -> String {
    use std::fmt::Write;
    let meta = &session.capture;
    let mut text = String::new();
    let elapsed = |d: Duration| format!("{:.2} ms", d.as_secs_f64() * 1000.0);
    let ready = meta.request_ready_after;
    let headers = meta
        .response_headers_after
        .or(session.duration)
        .unwrap_or(ready);
    let [before, dns, tcp, tls, send, wait] = net.parts(headers.saturating_sub(ready));
    if let Some(remote) = net.remote {
        let _ = write!(text, "\n上游地址  {remote}");
    }
    if let Some(reused) = net.reused {
        let label = if reused {
            "复用已有连接"
        } else {
            "新建连接"
        };
        let _ = write!(text, "\n连接方式  {label}");
    }
    for (name, duration, show) in [
        ("请求准备", ready, !ready.is_zero() || net.reused.is_some()),
        ("转发前等待", before, before >= Duration::from_micros(10)),
        ("DNS 解析", dns, net.dns.is_some()),
        ("TCP 建连", tcp, net.tcp.is_some()),
        ("TLS 握手", tls, net.tls.is_some()),
        ("请求发送", send, net.send.is_some()),
        ("等待响应头", wait, meta.response_headers_after.is_some()),
    ] {
        if show {
            let _ = write!(text, "\n{name}  {}", elapsed(duration));
        }
    }
    if meta.response_headers_after.is_some() {
        let transfer = if meta.websocket.is_some() {
            "WebSocket 连接"
        } else {
            "响应传输"
        };
        let duration = session.duration.map_or_else(
            || "传输中".into(),
            |end| elapsed(end.saturating_sub(headers)),
        );
        let _ = write!(
            text,
            "\n{transfer}  {duration}\n\n收到响应头  +{}",
            elapsed(headers)
        );
        if let Some(first) = net.first_data_after {
            let _ = write!(text, "\n交付首段正文  +{}", elapsed(first));
        }
    } else {
        text.push_str("\n未收到响应头");
    }
    if let Some(end) = session.duration {
        let _ = write!(text, "\n总耗时  {}", elapsed(end));
    }
    if net.reused.is_some() {
        text.push_str("\n\n按代理观察点计时。发送截止到正文交给 HTTP 客户端，响应传输包含响应规则处理和限速。");
    }
    text
}
