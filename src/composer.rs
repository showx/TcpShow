mod assertions;
mod auth;
mod batch;
pub(crate) use batch::{Batch, BatchItem};
mod environment;
mod query;

pub use assertions::Assertion;

use std::time::{Duration, Instant};

use egui::{
    Align, Button, Color32, ComboBox, Context, Frame, Label, Layout, RichText, ScrollArea, Stroke,
    TextEdit, Ui,
};
use http::{HeaderName, HeaderValue, Method};
use reqwest::{Client, Request, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::proxy::is_hop;
use crate::store::{decode_for_display, format_bytes, format_duration, Session, DISPLAY_CAP};

const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub method: String,
    pub url: String,
    pub headers: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<Assertion>,
    #[serde(default, skip_serializing_if = "auth::Auth::is_none")]
    pub(crate) auth: auth::Auth,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            method: "GET".into(),
            url: String::new(),
            headers: String::new(),
            body: String::new(),
            assertions: Vec::new(),
            auth: auth::Auth::None,
        }
    }
}

fn managed_header(name: &str) -> bool {
    matches!(name, "host" | "content-length") || is_hop(name)
}

impl Draft {
    pub(crate) fn temporary_auth(&self) -> bool {
        self.auth.temporary()
    }

    pub fn from_session(session: &Session) -> Result<Self, String> {
        if session.is_grpc() {
            return Err("gRPC 消息不能作为普通 HTTP 请求发送。".into());
        }
        if session.is_stream() {
            return Err("端口转发没有可编辑的 HTTP 请求。".into());
        }
        if session.status == 101 {
            return Err("WebSocket 升级请求不能作为普通 HTTP 请求发送。".into());
        }
        if session.method == "CONNECT" {
            return Err("隧道连接没有可编辑的 HTTP 请求。".into());
        }
        if session.req_truncated || session.req_size != session.req_body.len() as u64 {
            return Err("这条请求的正文未完整保存，无法载入编辑器。".into());
        }
        if session.req_headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("content-encoding")
                && v.split(',')
                    .any(|e| !e.trim().eq_ignore_ascii_case("identity"))
        }) {
            return Err("此请求的正文使用了内容编码，当前编辑器只支持 UTF-8 明文。".into());
        }
        let body = std::str::from_utf8(&session.req_body)
            .ok()
            .filter(|s| {
                !s.bytes()
                    .any(|b| b.is_ascii_control() && !matches!(b, b'\r' | b'\n' | b'\t'))
            })
            .ok_or("此请求包含二进制正文，无法载入文本编辑器。")?;
        let connection_names = session
            .req_headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
            .flat_map(|(_, value)| value.split(',').map(str::trim))
            .collect::<Vec<_>>();
        let headers = session
            .req_headers
            .iter()
            .filter_map(|(name, value)| {
                let lower = name.to_ascii_lowercase();
                let credential = matches!(
                    lower.as_str(),
                    "authorization" | "cookie" | "x-api-key" | "api-key"
                );
                if managed_header(&lower)
                    || credential
                    || connection_names
                        .iter()
                        .any(|token| token.eq_ignore_ascii_case(name))
                {
                    return None;
                }
                Some(format!("{name}: {value}"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        // Capture data, including imported archives, must not gain access to
        // the selected environment merely by containing template syntax.
        let literal = |s: &str| s.replace("{{", "{{{{");
        Ok(Self {
            method: session.method.clone(),
            url: literal(&session.url),
            headers: literal(&headers),
            body: literal(body),
            assertions: Vec::new(),
            auth: auth::Auth::None,
        })
    }

    fn into_request(self) -> Result<Request, String> {
        let method =
            Method::from_bytes(self.method.trim().as_bytes()).map_err(|_| "HTTP 方法无效。")?;
        if method == Method::CONNECT {
            return Err("请求编辑器不支持 CONNECT 隧道。".into());
        }
        let url = Url::parse(self.url.trim()).map_err(|_| "请填写完整的 HTTP 或 HTTPS 地址。")?;
        if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
            return Err("请填写完整的 HTTP 或 HTTPS 地址。".into());
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("请在认证页配置身份凭据，再移除 URL 中的用户名和密码。".into());
        }
        let mut request = Request::new(method, url);
        for (index, line) in self.headers.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let line_no = index + 1;
            let (name, value) = line
                .split_once(':')
                .ok_or_else(|| format!("第 {line_no} 行请求头缺少冒号。"))?;
            let name = HeaderName::from_bytes(name.trim().as_bytes())
                .map_err(|_| format!("第 {line_no} 行请求头的名称无效。"))?;
            if managed_header(name.as_str()) {
                return Err(format!("第 {line_no} 行的请求头由客户端管理，请移除此行。"));
            }
            let value = HeaderValue::from_bytes(value.trim_matches([' ', '\t']).as_bytes())
                .map_err(|_| format!("第 {line_no} 行请求头的值无效。"))?;
            request
                .headers_mut()
                .try_append(name, value)
                .map_err(|_| "请求头数量过多。")?;
        }
        if !self.body.is_empty() {
            *request.body_mut() = Some(self.body.into());
        }
        Ok(request)
    }
}

struct Prepared {
    request: Request,
    title: String,
    assertions: Vec<Assertion>,
    mask: environment::Mask,
    resolved: Option<std::net::IpAddr>,
}

impl Prepared {
    fn resolve(mut self, dns: &crate::dns::Overrides) -> Self {
        self.resolved = self
            .request
            .url()
            .domain()
            .and_then(|host| dns.resolve(host));
        self
    }
    fn destination(&self) -> String {
        match self.resolved {
            Some(ip) => format!("{}   ·   DNS → {ip}", self.title),
            None => self.title.clone(),
        }
    }
}

struct Reply {
    title: String,
    status: http::StatusCode,
    version: http::Version,
    elapsed: Duration,
    size: usize,
    truncated: bool,
    read_error: Option<String>,
    headers: String,
    body: String,
    preview_end: usize,
    report: assertions::Report,
}

async fn send(plan: Prepared) -> Result<Reply, String> {
    let title = plan.destination();
    let Prepared {
        request,
        assertions,
        mask,
        resolved,
        ..
    } = plan;
    let mut client = Client::builder();
    if let (Some(ip), Some(host)) = (resolved, request.url().domain()) {
        client = client.resolve(host, (ip, 0).into());
    }
    let client = client
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败：{e}"))?;
    let started = Instant::now();
    let mut response = client.execute(request).await.map_err(|e| {
        let err = anyhow::Error::new(e.without_url());
        mask.apply(format!("发送失败：{err:#}"))
    })?;
    let status = response.status();
    let version = response.version();
    let headers: Vec<_> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let header_text = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut data = Vec::new();
    let mut truncated = false;
    let mut read_error = None;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = DISPLAY_CAP - data.len();
                data.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if chunk.len() > remaining {
                    truncated = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                read_error = Some(mask.apply(format!(
                    "响应正文接收中断：{:#}",
                    anyhow::Error::new(e.without_url())
                )));
                break;
            }
        }
    }
    let elapsed = started.elapsed();
    let size = data.len();
    let complete = !truncated && read_error.is_none();
    // Validate original decoded text, never the pretty-printed or hex preview.
    let encodings = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
        .flat_map(|(_, value)| value.split(',').map(str::trim))
        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("identity"));
    for encoding in encodings.rev() {
        if data.is_empty() {
            break;
        }
        let Some(decoded) = crate::store::decode_one(encoding, &data) else {
            if complete {
                read_error = Some("响应正文无法解码。".into());
            }
            break;
        };
        data = decoded;
        if data.len() > DISPLAY_CAP {
            truncated = true;
            data.truncate(DISPLAY_CAP);
            break;
        }
    }
    let text = if truncated {
        Err("正文已截断，无法验证完整内容")
    } else if read_error.is_some() {
        Err("正文接收或解码失败")
    } else {
        std::str::from_utf8(&data)
            .ok()
            .filter(|s| !s.contains('\0'))
            .ok_or("正文不是 UTF-8 文本")
    };
    let mut report = assertions::Report::evaluate(
        &assertions,
        assertions::Received {
            status,
            headers: &headers,
            elapsed: complete.then_some(elapsed),
            body: text,
        },
    );
    report.redact(&mask);
    let display_headers: Vec<_> = headers
        .into_iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("content-type"))
        .collect();
    let body = mask.apply(decode_for_display(&display_headers, &data));
    let preview_end = body
        .char_indices()
        .nth(50_000)
        .map_or(body.len(), |(index, _)| index);
    Ok(Reply {
        title,
        status,
        version,
        elapsed,
        size,
        headers: mask.apply(header_text),
        body,
        preview_end,
        truncated,
        read_error,
        report,
    })
}

type Pending = oneshot::Receiver<Result<Reply, String>>;

// Dropping the receiver cancels an in-flight request in both the editor and the collection runner.
fn dispatch(request: Prepared, ctx: &Context) -> Result<Pending, String> {
    let (mut tx, rx) = oneshot::channel();
    let ctx = ctx.clone();
    let worker = std::thread::Builder::new()
        .name("tcpshow-request".into())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = tx.closed() => None,
                        result = send(request) => Some(result),
                    }
                }),
                Err(e) => Some(Err(format!("启动请求失败：{e}"))),
            };
            if let Some(result) = result {
                let _ = tx.send(result);
                ctx.request_repaint();
            }
        });
    worker
        .map(|_| rx)
        .map_err(|e| format!("启动请求失败 · {e}"))
}

pub enum ComposerAction {
    New,
    Save,
    Library,
}

const SURFACE: Color32 = Color32::from_rgb(0x17, 0x1e, 0x28);
const BORDER: Color32 = Color32::from_rgb(0x35, 0x40, 0x4e);
const ACCENT: Color32 = Color32::from_rgb(0x71, 0xd9, 0xbc);

#[derive(Clone, Copy, Default, Hash, PartialEq, Eq)]
enum RequestTab {
    #[default]
    Params,
    Auth,
    Headers,
    Body,
    Assertions,
    Preview,
}

#[derive(Clone, Copy, Default, Hash, PartialEq, Eq)]
enum ResponseTab {
    #[default]
    Body,
    Headers,
    Assertions,
}

#[derive(Default)]
pub struct Composer {
    pub(crate) dns: crate::dns::Overrides,
    reveal: bool,
    pub open: bool,
    pub draft: Draft,
    request_tab: RequestTab,
    query: query::QueryEditor,
    environments: environment::Environments,
    narrow_response: bool,
    response_tab: ResponseTab,
    pending: Option<Pending>,
    result: Option<Result<Reply, String>>,
}

impl Composer {
    pub fn manage_environments(&mut self) {
        self.open = true;
        self.environments.open();
    }

    pub fn load(&mut self, draft: Draft) {
        self.reveal = false;
        self.pending = None;
        self.result = None;
        self.request_tab = if draft.body.is_empty() {
            RequestTab::Params
        } else {
            RequestTab::Body
        };
        self.narrow_response = false;
        self.response_tab = ResponseTab::Body;
        self.draft = draft;
        self.open = true;
    }

    fn start(&mut self, ctx: &Context) {
        let request = match self.environments.prepare(&self.draft) {
            Ok(request) => request,
            Err(message) => {
                self.result = Some(Err(message));
                return;
            }
        };
        match dispatch(request.resolve(&self.dns), ctx) {
            Ok(rx) => {
                self.pending = Some(rx);
                self.result = None;
                self.response_tab = ResponseTab::Body;
            }
            Err(e) => self.result = Some(Err(e)),
        }
    }

    fn poll(&mut self) {
        if let Some(rx) = &mut self.pending {
            match rx.try_recv() {
                Ok(result) => {
                    if result
                        .as_ref()
                        .is_ok_and(|r| r.report.passed < r.report.total)
                    {
                        self.response_tab = ResponseTab::Assertions;
                    }
                    self.result = Some(result);
                    self.pending = None;
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.result = Some(Err("请求任务意外结束。".into()));
                    self.pending = None;
                }
            }
        }
    }

    pub fn panel(&mut self, ui: &mut Ui) -> Option<ComposerAction> {
        self.poll();
        let mut action = None;
        ui.horizontal(|ui| {
            ui.heading("HTTP 请求");
            ui.separator();
            self.environments.toolbar(ui);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("接口集合").clicked() {
                    action = Some(ComposerAction::Library);
                }
                if ui.button("保存到集合").clicked() {
                    action = Some(ComposerAction::Save);
                }
                if ui.button("新建").clicked() {
                    action = Some(ComposerAction::New);
                }
            });
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ComboBox::from_id_salt("composer_method")
                .selected_text(
                    RichText::new(&self.draft.method)
                        .monospace()
                        .strong()
                        .color(ACCENT),
                )
                .width(90.0)
                .show_ui(ui, |ui| {
                    for &method in METHODS {
                        if ui
                            .selectable_label(self.draft.method == method, method)
                            .clicked()
                        {
                            self.draft.method = method.into();
                        }
                    }
                });
            let send_width = 78.0;
            let url_width =
                (ui.available_width() - send_width - ui.spacing().item_spacing.x).max(40.0);
            ui.add_sized(
                [url_width, 32.0],
                TextEdit::singleline(&mut self.draft.url)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("https://example.com/api 或 {{baseUrl}}/api"),
            );
            if self.pending.is_some() {
                if ui
                    .add_sized([send_width, 32.0], Button::new("取消"))
                    .clicked()
                {
                    self.pending = None;
                    self.result = Some(Err("已停止等待此次响应。".into()));
                }
            } else if ui
                .add_sized(
                    [send_width, 32.0],
                    Button::new(RichText::new("发送").strong().color(SURFACE)).fill(ACCENT),
                )
                .on_hover_text("直连目标，超时 30 秒，显示首次响应。")
                .clicked()
            {
                self.start(ui.ctx());
                self.narrow_response = true;
            }
        });
        ui.add_space(10.0);
        if ui.available_width() >= 760.0 {
            ui.columns(2, |columns| {
                pane(&mut columns[0], |ui| self.request_pane(ui));
                pane(&mut columns[1], |ui| self.response_pane(ui));
            });
        } else {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.narrow_response, false, "请求");
                ui.selectable_value(&mut self.narrow_response, true, "响应");
            });
            pane(ui, |ui| {
                if self.narrow_response {
                    self.response_pane(ui);
                } else {
                    self.request_pane(ui);
                }
            });
        }
        self.environments.dialog(ui.ctx());
        action
    }

    fn request_pane(&mut self, ui: &mut Ui) {
        ui.heading("请求");
        ui.horizontal_wrapped(|ui| {
            for (tab, title) in [
                (RequestTab::Params, "查询参数"),
                (RequestTab::Auth, "认证"),
                (RequestTab::Headers, "请求头"),
                (RequestTab::Body, "正文"),
                (RequestTab::Assertions, "断言"),
                (RequestTab::Preview, "预览"),
            ] {
                ui.selectable_value(&mut self.request_tab, tab, title);
            }
        });
        ui.separator();
        let (field, hint) = match self.request_tab {
            RequestTab::Params => return self.query.show(ui, &mut self.draft.url),
            RequestTab::Auth => {
                ScrollArea::vertical()
                    .id_salt("request_auth")
                    .show(ui, |ui| self.draft.auth.edit(ui, &mut self.reveal));
                return;
            }
            RequestTab::Assertions => return assertions::editor(ui, &mut self.draft.assertions),
            RequestTab::Preview => {
                match self.environments.preview(&self.draft, &self.dns) {
                    Ok(preview) => {
                        ui.small("发送前预览 · 认证页凭据和秘密变量已隐藏。");
                        let mut text = preview.as_str();
                        if let Some((end, _)) = preview.char_indices().nth(50_000) {
                            text = &preview[..end];
                            ui.weak("仅预览前 50,000 个字符。");
                        }
                        ScrollArea::vertical()
                            .id_salt("compose_preview")
                            .show(ui, |ui| {
                                ui.add(
                                    TextEdit::multiline(&mut text)
                                        .code_editor()
                                        .desired_width(f32::INFINITY)
                                        .frame(false),
                                );
                            });
                    }
                    Err(err) => {
                        ui.colored_label(ui.visuals().error_fg_color, err);
                    }
                }
                return;
            }
            RequestTab::Headers => (&mut self.draft.headers, "Content-Type: application/json"),
            RequestTab::Body => (&mut self.draft.body, "输入 JSON 或 UTF-8 文本"),
        };
        ScrollArea::vertical()
            .id_salt(("compose_input", self.request_tab))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(
                    TextEdit::multiline(field)
                        .id_salt(("compose_text", self.request_tab))
                        .code_editor()
                        .desired_rows(9)
                        .desired_width(f32::INFINITY)
                        .hint_text(hint),
                );
            });
    }

    fn response_pane(&mut self, ui: &mut Ui) {
        ui.heading("响应");
        if self.pending.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("正在等待响应…");
            });
            return;
        }
        match &self.result {
            Some(Ok(reply)) => reply.show(ui, &mut self.response_tab),
            Some(Err(message)) => {
                ui.separator();
                ui.colored_label(ui.visuals().error_fg_color, message);
            }
            None => {
                ui.separator();
                ui.add_space(8.0);
                ui.weak("发送请求后可在这里查看响应。");
            }
        }
    }
}

fn pane(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(6)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            content(ui);
        });
}

impl Reply {
    fn show(&self, ui: &mut Ui, tab: &mut ResponseTab) {
        ui.horizontal_wrapped(|ui| {
            let color = if self.status.is_success() {
                ACCENT
            } else {
                ui.visuals().text_color()
            };
            ui.label(
                RichText::new(self.status.to_string())
                    .monospace()
                    .strong()
                    .color(color),
            );
            ui.separator();
            ui.weak(format!("{:?}", self.version));
            ui.label(format_duration(Some(self.elapsed)));
            let size = format_bytes(self.size as u64);
            ui.label(if self.truncated {
                format!("已保留 {size}（已截断）")
            } else {
                size
            });
        });
        ui.add(Label::new(RichText::new(&self.title).small().weak()).truncate())
            .on_hover_text(&self.title);
        if let Some(message) = &self.read_error {
            ui.colored_label(ui.visuals().error_fg_color, message);
        }
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(tab, ResponseTab::Body, "正文");
            ui.selectable_value(tab, ResponseTab::Headers, "响应头");
            if self.report.total > 0 {
                let color = if self.report.passed == self.report.total {
                    ACCENT
                } else {
                    ui.visuals().warn_fg_color
                };
                let label = format!("断言 {}/{}", self.report.passed, self.report.total);
                ui.selectable_value(
                    tab,
                    ResponseTab::Assertions,
                    RichText::new(label).color(color),
                );
            }
            if *tab != ResponseTab::Assertions && ui.small_button("复制").clicked() {
                ui.ctx().copy_text(if *tab == ResponseTab::Headers {
                    self.headers.clone()
                } else {
                    self.body.clone()
                });
            }
        });
        ui.separator();
        if *tab == ResponseTab::Assertions {
            return self.report.show(ui);
        }
        let show_headers = *tab == ResponseTab::Headers;
        let mut text = if show_headers {
            self.headers.as_str()
        } else {
            &self.body[..self.preview_end]
        };
        if text.is_empty() {
            ui.weak(if show_headers {
                "无响应头"
            } else {
                "无响应正文"
            });
            return;
        }
        if !show_headers && self.preview_end < self.body.len() {
            ui.weak("显示前 50,000 个字符，可复制已保留的内容。");
        }
        ScrollArea::vertical()
            .id_salt(("compose_output", show_headers))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(
                    TextEdit::multiline(&mut text)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY)
                        .desired_rows(3)
                        .frame(false),
                );
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    fn draft(url: &str) -> Draft {
        Draft {
            url: url.into(),
            ..Draft::default()
        }
    }

    #[test]
    fn validates_urls_and_header_lines_before_sending() {
        assert!(draft("/relative").into_request().is_err());
        assert!(draft("file:///tmp/output").into_request().is_err());
        let mut input = draft("https://example.test/items");
        input.headers = "accept: */*\r\nmissing colon".into();
        assert!(input
            .clone()
            .into_request()
            .unwrap_err()
            .contains("第 2 行"));
        input.headers = "Content-Length: 999".into();
        assert!(input.into_request().is_err());
    }

    #[test]
    fn captured_text_preserves_original_body_and_drops_connection_and_identity_headers() {
        let mut session = Session {
            id: 3,
            updated: 0,
            capture: crate::store::CaptureMeta::new(http::Version::HTTP_11),
            scheme: "http".into(),
            method: "PUT".into(),
            host: "localhost".into(),
            path: "/x".into(),
            url: "http://localhost/x".into(),
            status: 200,
            content_type: String::new(),
            req_headers: [
                ("Content-Type", "application/json"),
                ("Connection", "X-Temp"),
                ("x-temp", "session-specific"),
                ("Content-Length", "2"),
                ("Cookie", "session=sample"),
                ("Authorization", "sample"),
                ("X-Api-Key", "sample"),
                ("X-Multi", "one"),
                ("X-Multi", "two"),
            ]
            .map(|(k, v)| (k.into(), v.into()))
            .into(),
            resp_headers: vec![],
            req_body: b"{}".to_vec(),
            req_display: "{ }".into(),
            resp_display: String::new(),
            req_truncated: false,
            resp_truncated: false,
            req_size: 2,
            resp_size: 0,
            duration: None,
            error: String::new(),
        };
        let input = Draft::from_session(&session).unwrap();
        assert_eq!(input.method, "PUT");
        assert_eq!(input.body, "{}");
        assert_eq!(
            input.headers,
            "Content-Type: application/json\nX-Multi: one\nX-Multi: two"
        );
        session.req_body = b"{{token}}".to_vec();
        session.req_size = session.req_body.len() as u64;
        let captured = Draft::from_session(&session).unwrap();
        let plan = environment::plain(&captured);
        assert_eq!(
            plan.request.body().unwrap().as_bytes().unwrap(),
            b"{{token}}"
        );
        session.content_type = "application/grpc".into();
        assert!(Draft::from_session(&session).is_err());
        session.content_type.clear();
        session.req_size = 2;
        session.req_truncated = true;
        assert!(Draft::from_session(&session).is_err());
        session.req_truncated = false;
        session.req_body = vec![0, 2];
        assert!(Draft::from_session(&session).is_err());
        session.req_body = vec![0xff, 0xff];
        assert!(Draft::from_session(&session).is_err());
    }

    #[tokio::test]
    async fn sends_body_and_repeated_headers_and_displays_redirect() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/items?q=2", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut header = String::new();
            while !header.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut header).await.unwrap(), 0);
            }
            assert!(header.starts_with("POST /items?q=2 HTTP/1.1\r\n"));
            assert!(header.to_ascii_lowercase().contains("x-item: one\r\n"));
            assert!(header.to_ascii_lowercase().contains("x-item: two:more\r\n"));
            let mut body = [0; 5];
            stream.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"hello");
            stream.get_mut().write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /elsewhere\r\nContent-Type: application/json\r\nContent-Length: 7\r\n\r\n{\"a\":1}").await.unwrap();
        });
        let input = Draft {
            url,
            method: "POST".into(),
            headers: "X-Item: one\nX-Item: two:more".into(),
            body: "hello".into(),
            assertions: Vec::new(),
            auth: auth::Auth::None,
        };
        let reply = send(environment::plain(&input)).await.unwrap();
        assert_eq!(reply.status, 307);
        assert!(reply.headers.contains("location: /elsewhere"));
        assert!(reply.body.contains("\"a\": 1"));
        assert!(!reply.truncated);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn large_response_has_a_bounded_preview() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/large", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut head).await.unwrap(), 0);
            }
            let size = DISPLAY_CAP + 1;
            stream
                .get_mut()
                .write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            stream.get_mut().write_all(&vec![b'a'; size]).await.unwrap();
        });
        let reply = send(environment::plain(&draft(&url))).await.unwrap();
        assert_eq!(reply.size, DISPLAY_CAP);
        assert_eq!(reply.body.len(), DISPLAY_CAP);
        assert_eq!(reply.preview_end, 50_000);
        assert!(reply.truncated);
        server.await.unwrap();
    }
}
