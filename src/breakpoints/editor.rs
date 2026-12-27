use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align, Button, Color32, Context, Label, Layout, RichText, ScrollArea, TextEdit, TextStyle, Ui,
};
use http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use tokio::time::Instant;

use super::{Breakpoints, Decision, Item, Message, TIMEOUT};

const ACCENT: Color32 = Color32::from_rgb(0x71, 0xd9, 0xbc);
const RED: Color32 = Color32::from_rgb(0xf0, 0x71, 0x78);
const EDIT_LIMIT: usize = 64 * 1024;
const PREVIEW: usize = 4096;

#[derive(Default)]
pub struct Editor {
    visible: bool,
    raise: bool,
    newest: u64,
    selected: Option<u64>,
    drafts: HashMap<u64, Draft>,
}

impl Editor {
    pub fn is_open(&self) -> bool {
        self.visible
    }

    pub fn open(&mut self) {
        self.visible = true;
        self.raise = true;
    }

    pub fn show(&mut self, ctx: &Context, broker: &Breakpoints) {
        let items = broker.items();
        if let Some(last) = items.last() {
            if last.id > self.newest {
                self.newest = last.id;
                self.open();
            }
        } else if self.selected.is_some() {
            self.visible = false;
        }
        let waiting = |id: u64| items.iter().any(|item| item.id == id);
        self.drafts.retain(|id, _| waiting(*id));
        self.selected = self
            .selected
            .filter(|&id| waiting(id))
            .or_else(|| items.first().map(|item| item.id));
        if !self.visible {
            return;
        }
        let screen = ctx.screen_rect();
        let size = egui::vec2(900.0, 510.0).min(screen.size() - egui::vec2(64.0, 110.0));
        let mut opened = true;
        let response = egui::Window::new("断点 · 等待处理")
            .open(&mut opened)
            .collapsible(false)
            .default_pos(screen.center() - size * 0.5 - egui::vec2(7.0, 26.0))
            .default_size(size)
            .min_size([700.0, 360.0])
            .show(ctx, |ui| {
                ui.set_min_size(ui.available_size());
                if items.is_empty() {
                    ui.weak("没有等待处理的请求或响应。命中断点后，此窗口会自动打开。");
                    return;
                }
                ui.horizontal(|ui| {
                    ui.strong(format!("等待 {} 条", items.len()));
                    ui.weak(format!(
                        "命中 {} 秒后原样放行。关闭窗口仅收起列表。",
                        TIMEOUT.as_secs()
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("全部原样放行").clicked() {
                            broker.resume_all();
                        }
                    });
                });
                ui.separator();
                ui.horizontal_top(|ui| {
                    let width = (ui.available_width() * 0.29).clamp(200.0, 300.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, ui.available_height()),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(width);
                            self.queue(ui, &items);
                        },
                    );
                    ui.separator();
                    ui.vertical(|ui| {
                        let Some(item) = items.iter().find(|x| Some(x.id) == self.selected) else {
                            return;
                        };
                        let draft = self
                            .drafts
                            .entry(item.id)
                            .or_insert_with(|| Draft::new(&item.message));
                        // Isolate cursor state and undo history between interceptions.
                        ui.push_id(item.id, |ui| {
                            if let Some(result) = draft.show(ui, &item.message) {
                                broker.resolve(item.id, result);
                            }
                        });
                    });
                });
            });
        self.visible = opened;
        if let Some(window) = response {
            if std::mem::take(&mut self.raise) {
                ctx.move_to_top(window.response.layer_id);
            }
        }
    }

    fn queue(&mut self, ui: &mut Ui, items: &[Arc<Item>]) {
        ScrollArea::vertical()
            .id_salt("breakpoint_queue")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for item in items {
                    let msg = &item.message;
                    let left = item
                        .deadline
                        .saturating_duration_since(Instant::now())
                        .as_secs_f32()
                        .ceil() as u64;
                    let stage = msg.status.map_or_else(
                        || format!("请求 · {}", msg.method),
                        |s| format!("响应 · {}", s.as_u16()),
                    );
                    let url = msg.uri.to_string();
                    let selected = Some(item.id) == self.selected;
                    let mut label = LayoutJob::default();
                    label.wrap.max_rows = 2;
                    label.wrap.break_anywhere = true;
                    let font = TextStyle::Body.resolve(ui.style());
                    label.append(
                        &format!("#{}  {stage}", item.id),
                        0.0,
                        TextFormat::simple(font, ui.visuals().strong_text_color()),
                    );
                    label.append(
                        &format!("  {left} s\n"),
                        2.0,
                        TextFormat::simple(
                            TextStyle::Small.resolve(ui.style()),
                            if left <= 15 { RED } else { ACCENT },
                        ),
                    );
                    label.append(
                        &url[..url.floor_char_boundary(512)],
                        0.0,
                        TextFormat::simple(
                            TextStyle::Small.resolve(ui.style()),
                            ui.visuals().text_color(),
                        ),
                    );
                    let button = Button::new(label)
                        .wrap()
                        .corner_radius(5)
                        .selected(selected)
                        .min_size(egui::vec2(ui.available_width(), 56.0));
                    if ui.add(button).clicked() {
                        self.selected = Some(item.id);
                    }
                }
            });
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Headers,
    Body,
    Original,
}

struct Draft {
    method: String,
    uri: String,
    status: String,
    headers: String,
    initial_headers: Option<String>,
    locked_names: HashSet<HeaderName>,
    body: Option<String>,
    original: String,
    tab: Tab,
    error: Option<String>,
}

fn locked(name: &HeaderName, extra: &HashSet<HeaderName>) -> bool {
    matches!(
        name.as_str(),
        "host" | "content-length" | "content-encoding" | "accept-encoding" | "content-range"
    ) || crate::proxy::is_hop(name.as_str())
        || extra.contains(name)
}

fn text_body(msg: &Message) -> Option<&str> {
    std::str::from_utf8(msg.body.as_deref()?)
        .ok()
        .filter(|s| !s.contains('\0'))
}

impl Draft {
    fn new(msg: &Message) -> Self {
        let mut locked_names: HashSet<_> = msg
            .headers
            .get_all(header::CONNECTION)
            .iter()
            .flat_map(|value| value.as_bytes().split(|&c| c == b','))
            .filter_map(|v| HeaderName::from_bytes(v.trim_ascii()).ok())
            .collect();
        // A lossy display string cannot be round-tripped as an HTTP field.
        for (key, value) in &msg.headers {
            if std::str::from_utf8(value.as_bytes()).is_err() {
                locked_names.insert(key.clone());
            }
        }
        let uri = msg.uri.to_string();
        let mut original = format!("{} {uri}\n", msg.method);
        if let Some(status) = msg.status {
            original.push_str(&format!("响应 {status}\n"));
        }
        let mut headers = String::new();
        for (key, value) in &msg.headers {
            let line = format!("{key}: {}\n", String::from_utf8_lossy(value.as_bytes()));
            original.push_str(&line);
            if !locked(key, &locked_names) {
                headers.push_str(&line);
            }
        }
        let initial_headers = if headers.len() > EDIT_LIMIT {
            headers.truncate(headers.floor_char_boundary(PREVIEW));
            headers.shrink_to_fit();
            None
        } else {
            Some(headers.clone())
        };
        let text = text_body(msg);
        if let Some(text) = text {
            original.push('\n');
            original.push_str(&text[..text.floor_char_boundary(EDIT_LIMIT + 1)]);
        }
        if original.len() > EDIT_LIMIT {
            original.truncate(original.floor_char_boundary(EDIT_LIMIT));
            original.push_str("\n… 预览仅显示前 64 KiB");
            original.shrink_to_fit();
        }
        Self {
            method: msg.method.to_string(),
            uri,
            status: msg
                .status
                .map(|s| s.as_str().to_string())
                .unwrap_or_default(),
            headers,
            initial_headers,
            locked_names,
            body: text.filter(|s| s.len() <= EDIT_LIMIT).map(str::to_owned),
            original,
            tab: Tab::Headers,
            error: None,
        }
    }

    fn build(&self, msg: &Message) -> Result<Message, String> {
        let mut out = msg.clone();
        if msg.status.is_some() {
            let status = StatusCode::from_bytes(self.status.trim().as_bytes())
                .ok()
                .filter(|s| (200..=599).contains(&s.as_u16()))
                .ok_or("请填写 200 至 599 之间的状态码。")?;
            out.status = Some(status);
        } else {
            let method =
                Method::from_bytes(self.method.trim().as_bytes()).map_err(|_| "请求方法无效。")?;
            if method.as_str().eq_ignore_ascii_case("CONNECT") {
                return Err("断点不支持将请求改为 CONNECT 隧道。".into());
            }
            let url = self.uri.trim();
            let uri: Uri = url
                .parse()
                .map_err(|_| "请输入完整的 HTTP 或 HTTPS 地址。")?;
            if url.contains('#') || !crate::rules::rewrite::valid_url(&uri) {
                return Err("请检查地址的协议、主机和端口，移除账号和片段。".into());
            }
            out.method = method;
            out.uri = uri;
        }
        // Preserve all original header bytes when only the URI/body changed.
        if self
            .initial_headers
            .as_ref()
            .is_some_and(|original| original != &self.headers)
        {
            out.headers = self.parse_headers(&msg.headers)?;
        }
        if let Some(text) = self
            .body
            .as_ref()
            .filter(|text| text.as_bytes() != msg.body.as_deref().unwrap_or_default())
        {
            if text.len() > EDIT_LIMIT || text.contains('\0') {
                return Err("正文应为不超过 64 KiB 的纯文本。".into());
            }
            out.body = Some(Bytes::copy_from_slice(text.as_bytes()));
        }
        Ok(out)
    }

    fn parse_headers(&self, source: &HeaderMap) -> Result<HeaderMap, String> {
        if self.headers.len() > EDIT_LIMIT {
            return Err("可编辑的消息头不能超过 64 KiB。".into());
        }
        let mut result = source.clone();
        for key in source.keys() {
            if !locked(key, &self.locked_names) {
                result.remove(key);
            }
        }
        for (index, line) in self.headers.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let n = index + 1;
            let (name, value) = line
                .split_once(':')
                .ok_or_else(|| format!("第 {n} 行消息头缺少冒号。"))?;
            let key = HeaderName::from_bytes(name.trim().as_bytes())
                .map_err(|_| format!("第 {n} 行消息头名称无效。"))?;
            if locked(&key, &self.locked_names) {
                return Err(format!("第 {n} 行的 {key} 不可编辑，请移除此行。"));
            }
            let value = HeaderValue::from_bytes(value.trim_matches([' ', '\t']).as_bytes())
                .map_err(|_| format!("第 {n} 行消息头的值无效。"))?;
            result
                .try_append(key, value)
                .map_err(|_| "消息头数量过多。")?;
        }
        Ok(result)
    }

    fn show(&mut self, ui: &mut Ui, msg: &Message) -> Option<Decision> {
        ui.horizontal(|ui| {
            if msg.status.is_some() {
                ui.label("响应状态");
                ui.add(
                    TextEdit::singleline(&mut self.status)
                        .desired_width(50.0)
                        .char_limit(3),
                );
                ui.add(Label::new(format!("{} {}", msg.method, msg.uri)).truncate());
            } else {
                ui.add(
                    TextEdit::singleline(&mut self.method)
                        .desired_width(76.0)
                        .char_limit(64)
                        .hint_text("方法"),
                );
                ui.add(
                    TextEdit::singleline(&mut self.uri)
                        .desired_width(f32::INFINITY)
                        .char_limit(65535)
                        .hint_text("完整 URL"),
                );
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Headers, "消息头");
            ui.selectable_value(&mut self.tab, Tab::Body, "正文");
            ui.selectable_value(&mut self.tab, Tab::Original, "查看原始内容");
            if ui.small_button("还原修改").clicked() {
                let tab = self.tab;
                *self = Self::new(msg);
                self.tab = tab;
            }
        });
        ui.separator();
        let height = (ui.available_height() - 92.0).max(90.0);
        ScrollArea::vertical()
            .id_salt(self.tab)
            .max_height(height)
            .auto_shrink([false, false])
            .show(ui, |ui| match self.tab {
                Tab::Headers if self.initial_headers.is_none() => {
                    ui.weak("消息头超过 64 KiB，仅预览前 4 KiB。执行时保留原值。");
                    ui.monospace(&self.headers);
                }
                Tab::Headers => {
                    ui.weak("每行一项。Host、长度、编码和连接头由代理管理。");
                    edit(ui, &mut self.headers, height);
                }
                Tab::Body => {
                    if let Some(text) = &mut self.body {
                        ui.weak(format!("UTF-8 · {} 字节，最多 64 KiB", text.len()));
                        edit(ui, text, height);
                    } else if let Some(text) = text_body(msg) {
                        ui.weak("正文超过 64 KiB，仅预览前 4 KiB。执行时保留原值。");
                        ui.monospace(&text[..text.floor_char_boundary(PREVIEW)]);
                    } else {
                        ui.weak("此正文不可编辑。流式、二进制或无法解码的内容将按原样转发。");
                    }
                }
                Tab::Original => {
                    ui.weak("进入断点时的消息头和已解码正文预览");
                    ui.monospace(&self.original);
                }
            });
        ui.separator();
        if let Some(error) = &self.error {
            ui.add(Label::new(RichText::new(error).color(RED)).truncate());
        } else if msg.status.is_some() && matches!(self.status.as_str(), "204" | "205" | "304") {
            ui.weak("此状态码的响应不会发送正文。");
        } else {
            ui.weak("执行会应用修改。取消会放弃修改并原样放行。");
        }
        ui.horizontal(|ui| {
            let execute = Button::new(
                RichText::new("执行修改")
                    .strong()
                    .color(Color32::from_rgb(14, 37, 34)),
            )
            .fill(ACCENT);
            if ui.add(execute).clicked() {
                match self.build(msg) {
                    Ok(edited) => return Some(Decision::Execute(Box::new(edited))),
                    Err(error) => self.error = Some(error),
                }
            }
            if ui.button("取消修改并放行").clicked() {
                return Some(Decision::Cancel);
            }
            if ui
                .button(RichText::new("终止").color(RED))
                .on_hover_text("阻止本次转发，向客户端返回错误")
                .clicked()
            {
                return Some(Decision::Abort);
            }
            None
        })
        .inner
    }
}

fn edit(ui: &mut Ui, text: &mut String, height: f32) {
    ui.add(
        TextEdit::multiline(text)
            .font(egui::TextStyle::Monospace)
            .char_limit(EDIT_LIMIT + 1)
            .desired_width(f32::INFINITY)
            .min_size(egui::vec2(0.0, (height - 44.0).max(40.0))),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> Message {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("a.test"));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("3"));
        headers.insert(header::CONNECTION, HeaderValue::from_static("x-protected"));
        headers.insert("x-protected", HeaderValue::from_static("read-only"));
        headers.insert("x-opaque", HeaderValue::from_bytes(&[0xff]).unwrap());
        headers.append("x-part", HeaderValue::from_static("one  "));
        headers.append("x-part", HeaderValue::from_static("two"));
        Message {
            method: Method::POST,
            uri: "https://a.test/v1?q=1".parse().unwrap(),
            status: None,
            headers,
            body: Some(Bytes::from_static(b"old")),
        }
    }

    #[tokio::test]
    async fn queue_clicks_keep_the_first_draft_when_handling_a_new_response() {
        use crate::breakpoints::tests::enqueue;
        use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect};

        let broker = Breakpoints::default();
        let ctx = Context::default();
        let mut editor = Editor::default();
        let mut time = 0.0;
        let mut frame = |editor: &mut Editor, click: Option<(Pos2, bool)>| {
            time += 0.1;
            let mut input = RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(960.0, 600.0))),
                ..Default::default()
            };
            if let Some((pos, pressed)) = click {
                input.events.push(Event::PointerMoved(pos));
                input.events.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            ctx.run(input, |ctx| editor.show(ctx, &broker))
        };
        let first = enqueue(&broker, message()).await;
        for _ in 0..3 {
            frame(&mut editor, None);
        }
        assert!(editor.is_open());
        editor.drafts.get_mut(&1).unwrap().method = "DELETE".into();
        let mut response = message();
        response.status = Some(StatusCode::OK);
        let second = enqueue(&broker, response).await;

        // Find buttons by their painted labels to exercise hit testing and
        // layout without opening native windows or hard-coding coordinates.
        let mut click = |editor: &mut Editor, label: &str| {
            let pos = frame(editor, None)
                .shapes
                .into_iter()
                .find_map(|s| match s.shape {
                    egui::Shape::Text(t) if t.galley.text().starts_with(label) => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .unwrap();
            for pressed in [false, true, false] {
                frame(editor, Some((pos, pressed)));
            }
            frame(editor, None);
        };
        click(&mut editor, "#2");
        assert_eq!(editor.selected, Some(2));
        click(&mut editor, "终止");
        assert_eq!(broker.len(), 1);
        assert!(matches!(second.await.unwrap(), Decision::Abort));
        assert_eq!(editor.selected, Some(1));
        click(&mut editor, "执行修改");
        assert_eq!(broker.len(), 0);
        assert!(!editor.is_open());
        assert!(matches!(first.await.unwrap(), Decision::Execute(m) if m.method == Method::DELETE));
    }

    #[test]
    fn applies_request_edits_without_losing_duplicate_or_opaque_fields() {
        let msg = message();
        let mut draft = Draft::new(&msg);
        assert_eq!(draft.build(&msg).unwrap().headers, msg.headers);
        draft.method = "PATCH".into();
        draft.uri = "https://[::1]:8443/api?tag=x&tag=y".into();
        draft.body = Some("新的正文".into());
        draft.headers.push_str("x-part: three\nx-debug: enabled");
        let updated = draft.build(&msg).unwrap();
        assert_eq!(updated.method, Method::PATCH);
        assert_eq!(updated.uri.to_string(), draft.uri);
        assert_eq!(updated.body.unwrap(), "新的正文");
        assert_eq!(updated.headers.get_all("x-part").iter().count(), 3);
        assert_eq!(updated.headers["x-debug"], "enabled");
        assert_eq!(updated.headers["x-opaque"].as_bytes(), &[0xff]);
        assert_eq!(updated.headers["x-protected"], "read-only");
        assert_eq!(msg.body.unwrap(), "old");
    }

    #[test]
    fn rejects_invalid_locations_and_managed_headers() {
        let msg = message();
        for url in [
            "/relative",
            "https://a.test:abc",
            "https://a.test:0",
            "http://user@a.test/",
            "https://a.test#anchor",
            "file://a.test/",
        ] {
            let mut draft = Draft::new(&msg);
            draft.uri = url.into();
            assert!(draft.build(&msg).is_err(), "{url}");
        }
        for line in [
            "bad header",
            "x: foo\rjunk",
            "Host: other",
            "content-length: 1",
            "Transfer-Encoding: chunked",
            "Content-Encoding: gzip",
            "Accept-Encoding: gzip",
            "Content-Range: bytes 0-1/2",
            "X-Protected: 1",
            "X-Opaque: 2",
        ] {
            let mut draft = Draft::new(&msg);
            draft.headers.push_str(line);
            assert!(draft.build(&msg).is_err(), "{line}");
        }
        let mut draft = Draft::new(&msg);
        draft.method = "CONNECT".into();
        assert!(draft.build(&msg).is_err());
    }

    #[test]
    fn response_can_change_status_but_keeps_read_only_body() {
        let mut msg = message();
        msg.status = Some(StatusCode::OK);
        for body in [None, Some(Bytes::from(vec![b'a'; EDIT_LIMIT + 1]))] {
            msg.body = body;
            let mut draft = Draft::new(&msg);
            assert!(draft.body.is_none());
            draft.status = "101".into();
            assert!(draft.build(&msg).is_err());
            draft.status = "403".into();
            let edited = draft.build(&msg).unwrap();
            assert_eq!(edited.status, Some(StatusCode::FORBIDDEN));
            assert_eq!(edited.body, msg.body);
        }
    }
}
