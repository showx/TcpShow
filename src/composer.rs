mod query;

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
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            method: "GET".into(),
            url: String::new(),
            headers: String::new(),
            body: String::new(),
        }
    }
}

fn managed_header(name: &str) -> bool {
    matches!(name, "host" | "content-length") || is_hop(name)
}

impl Draft {
    pub fn from_session(session: &Session) -> Result<Self, String> {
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
        Ok(Self {
            method: session.method.clone(),
            url: session.url.clone(),
            headers,
            body: body.into(),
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
            return Err("请将身份凭据填写到请求头，再移除 URL 中的用户名和密码。".into());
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
                return Err(format!(
                    "第 {line_no} 行的 {name} 由客户端管理，请移除此行。"
                ));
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

struct Reply {
    title: String,
    status: http::StatusCode,
    elapsed: Duration,
    size: usize,
    truncated: bool,
    read_error: Option<String>,
    headers: String,
    body: String,
    preview_end: usize,
}

async fn send(request: Request) -> Result<Reply, String> {
    let title = format!("{} {}", request.method(), request.url());
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败：{e}"))?;
    let started = Instant::now();
    let mut response = client.execute(request).await.map_err(|e| {
        let err = anyhow::Error::new(e.without_url());
        format!("发送失败：{err:#}")
    })?;
    let status = response.status();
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
                read_error = Some(format!(
                    "响应正文接收中断：{:#}",
                    anyhow::Error::new(e.without_url())
                ));
                break;
            }
        }
    }
    let elapsed = started.elapsed();
    let body = decode_for_display(&headers, &data);
    let preview_end = body
        .char_indices()
        .nth(50_000)
        .map_or(body.len(), |(index, _)| index);
    Ok(Reply {
        title,
        status,
        elapsed,
        size: data.len(),
        headers: header_text,
        body,
        preview_end,
        truncated,
        read_error,
    })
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
    Headers,
    Body,
}

#[derive(Default)]
pub struct Composer {
    pub open: bool,
    pub draft: Draft,
    request_tab: RequestTab,
    query: query::QueryEditor,
    narrow_response: bool,
    view_headers: bool,
    pending: Option<oneshot::Receiver<Result<Reply, String>>>,
    result: Option<Result<Reply, String>>,
}

impl Composer {
    pub fn load(&mut self, draft: Draft) {
        self.pending = None;
        self.result = None;
        self.request_tab = if draft.body.is_empty() {
            RequestTab::Params
        } else {
            RequestTab::Body
        };
        self.narrow_response = false;
        self.view_headers = false;
        self.draft = draft;
        self.open = true;
    }

    fn start(&mut self, ctx: &Context) {
        let request = match self.draft.clone().into_request() {
            Ok(request) => request,
            Err(message) => {
                self.result = Some(Err(message));
                return;
            }
        };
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
        match worker {
            Ok(_) => {
                self.pending = Some(rx);
                self.result = None;
                self.view_headers = false;
            }
            Err(e) => self.result = Some(Err(format!("启动请求失败：{e}"))),
        }
    }

    fn poll(&mut self) {
        if let Some(rx) = &mut self.pending {
            match rx.try_recv() {
                Ok(result) => {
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
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("打开收藏").clicked() {
                    action = Some(ComposerAction::Library);
                }
                if ui.button("保存到收藏").clicked() {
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
                    .hint_text("https://example.com/api"),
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
        action
    }

    fn request_pane(&mut self, ui: &mut Ui) {
        ui.heading("请求");
        ui.horizontal_wrapped(|ui| {
            for (tab, title) in [
                (RequestTab::Params, "查询参数"),
                (RequestTab::Headers, "请求头"),
                (RequestTab::Body, "正文"),
            ] {
                ui.selectable_value(&mut self.request_tab, tab, title);
            }
        });
        ui.separator();
        if matches!(self.request_tab, RequestTab::Params) {
            self.query.show(ui, &mut self.draft.url);
            return;
        }
        let (field, hint) = if matches!(self.request_tab, RequestTab::Headers) {
            (&mut self.draft.headers, "Content-Type: application/json")
        } else {
            (&mut self.draft.body, "输入 JSON 或 UTF-8 文本")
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
            Some(Ok(reply)) => reply.show(ui, &mut self.view_headers),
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
    fn show(&self, ui: &mut Ui, show_headers: &mut bool) {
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
            ui.selectable_value(show_headers, false, "正文");
            ui.selectable_value(show_headers, true, "响应头");
            if ui.small_button("复制").clicked() {
                ui.ctx().copy_text(if *show_headers {
                    self.headers.clone()
                } else {
                    self.body.clone()
                });
            }
        });
        ui.separator();
        let mut text = if *show_headers {
            self.headers.as_str()
        } else {
            &self.body[..self.preview_end]
        };
        if text.is_empty() {
            ui.weak(if *show_headers {
                "无响应头"
            } else {
                "无响应正文"
            });
            return;
        }
        if !*show_headers && self.preview_end < self.body.len() {
            ui.weak("显示前 50,000 个字符，可复制已保留的内容。");
        }
        ScrollArea::vertical()
            .id_salt(("compose_output", *show_headers))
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
        };
        let reply = send(input.into_request().unwrap()).await.unwrap();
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
        let reply = send(draft(&url).into_request().unwrap()).await.unwrap();
        assert_eq!(reply.size, DISPLAY_CAP);
        assert_eq!(reply.body.len(), DISPLAY_CAP);
        assert_eq!(reply.preview_end, 50_000);
        assert!(reply.truncated);
        server.await.unwrap();
    }
}
