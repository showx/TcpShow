use super::*;
use egui::{Align, Button, Color32, Context, Label, Layout, RichText, ScrollArea, TextEdit, Ui};
use std::fmt::Write;

const ACCENT: Color32 = Color32::from_rgb(0x71, 0xd9, 0xbc);
const RED: Color32 = Color32::from_rgb(0xf0, 0x71, 0x78);

fn contents(opcode: u8, bytes: &[u8]) -> String {
    if opcode == 1 {
        return String::from_utf8(bytes.to_vec()).expect("checked before enqueue");
    }
    let mut hex = String::with_capacity(bytes.len() * 3);
    for b in bytes {
        if !hex.is_empty() {
            hex.push(' ');
        }
        write!(hex, "{b:02x}").unwrap();
    }
    hex
}

fn parse(opcode: u8, text: &str) -> Result<Vec<u8>, String> {
    let oversized = "消息最多 64 KiB。";
    if opcode == 1 {
        return if text.len() <= EDIT_LIMIT {
            Ok(text.as_bytes().to_vec())
        } else {
            Err(oversized.into())
        };
    }
    // One extra character beyond the input budget is retained in the editor
    // so a long paste can be rejected rather than silently truncated.
    if text.len() > EDIT_LIMIT * 3 {
        return Err("十六进制输入过长，请移除多余空格或缩短内容。".into());
    }
    let mut bytes = Vec::new();
    let mut high = None;
    for byte in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let digit = (byte as char)
            .to_digit(16)
            .ok_or("请填写十六进制字节，例如 00 ff 42。")? as u8;
        if let Some(n) = high.take() {
            if bytes.len() == EDIT_LIMIT {
                return Err(oversized.into());
            }
            bytes.push(n * 16 + digit);
        } else {
            high = Some(digit);
        }
    }
    if high.is_some() {
        return Err("每个字节需要两位十六进制数字。".into());
    }
    Ok(bytes)
}

fn input(ui: &mut Ui, opcode: u8, text: &mut String, height: f32) -> bool {
    let binary = opcode == 2;
    ScrollArea::vertical()
        .max_height(height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add(
                TextEdit::multiline(text)
                    .font(egui::TextStyle::Monospace)
                    .desired_width(f32::INFINITY)
                    .char_limit(EDIT_LIMIT * if binary { 3 } else { 1 } + 1)
                    .min_size(egui::vec2(0., height - 10.))
                    .hint_text(if binary {
                        "十六进制字节，如 01 ab ff"
                    } else {
                        "UTF-8 文本"
                    }),
            )
            .changed()
        })
        .inner
}

fn location(ui: &mut Ui, id: u64, url: &str) {
    ui.add(Label::new(format!("会话 #{id} · {url}")).truncate())
        .on_hover_text(url);
}

fn direction(outbound: bool) -> &'static str {
    if outbound {
        "发往服务端"
    } else {
        "发往客户端"
    }
}

#[derive(Default)]
pub struct Editor {
    visible: bool,
    raise: bool,
    newest: u64,
    selected: Option<u64>,
    drafts: HashMap<u64, Draft>,
    send: Option<Manual>,
    next_draft: u64,
}

impl Editor {
    pub fn open(&mut self) {
        self.visible = true;
        self.raise = true;
    }

    pub fn is_open(&self) -> bool {
        self.visible || self.send.is_some()
    }

    pub fn show(&mut self, ctx: &Context, broker: &Broker) {
        let (items, compose) = {
            let mut state = broker.0.lock();
            let items: Vec<_> = state.waiting.iter().map(|w| w.msg.clone()).collect();
            (items, state.compose.take())
        };
        let raise_send = compose.is_some();
        if let Some(draft) = compose {
            if self.send.as_ref().is_none_or(|s| s.receipt.is_none()) {
                self.next_draft += 1;
                self.send = Some(Manual {
                    id: self.next_draft,
                    draft,
                    receipt: None,
                    result: None,
                });
            }
        }
        if let Some(send) = &mut self.send {
            if !send.show(ctx, broker, raise_send) {
                self.send = None;
            }
        }
        let Some(newest) = items.last() else {
            self.visible = false;
            self.selected = None;
            self.drafts.clear();
            return;
        };
        if newest.id > self.newest {
            self.newest = newest.id;
            self.open();
        }
        self.drafts
            .retain(|id, _| items.iter().any(|item| item.id == *id));
        let mut selected = items
            .iter()
            .position(|m| Some(m.id) == self.selected)
            .unwrap_or(0);
        if !self.visible {
            return;
        }
        let screen = ctx.screen_rect();
        let size = egui::vec2(810., 430.).min(screen.size() - egui::vec2(64., 110.));
        let mut visible = true;
        let window = egui::Window::new("WebSocket · 等待处理")
            .open(&mut visible)
            .collapsible(false)
            .min_size([630., 330.])
            .default_size(size)
            .default_pos(screen.center() - size * 0.5 - egui::vec2(10., 25.))
            .show(ctx, |ui| {
                ui.set_min_size(ui.available_size());
                ui.horizontal(|ui| {
                    ui.strong(format!("等待 {} 条", items.len()));
                    ui.weak("120 秒后自动放行。关闭窗口只收起列表。");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("全部原样放行").clicked() {
                            for m in &items {
                                broker.resolve(m.id, Decision::Pass);
                            }
                        }
                    });
                });
                ui.separator();
                ui.horizontal_top(|ui| {
                    let width = (ui.available_width() * 0.29).clamp(185., 260.);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, ui.available_height()),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(width);
                            ScrollArea::vertical()
                                .id_salt("ws-wait")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for (i, item) in items.iter().enumerate() {
                                        let left = item
                                            .deadline
                                            .saturating_duration_since(Instant::now())
                                            .as_secs_f32()
                                            .ceil();
                                        let label = format!(
                                            "#{} · {}\n{} B · {left} s",
                                            item.session,
                                            direction(item.outbound),
                                            item.payload.len()
                                        );
                                        let button = Button::new(label)
                                            .selected(selected == i)
                                            .min_size(egui::vec2(width, 50.));
                                        if ui.add(button).on_hover_text(item.url.as_ref()).clicked()
                                        {
                                            selected = i;
                                        }
                                    }
                                });
                        },
                    );
                    ui.separator();
                    let item = &items[selected];
                    self.selected = Some(item.id);
                    ui.vertical(|ui| {
                        let draft = self
                            .drafts
                            .entry(item.id)
                            .or_insert_with(|| Draft::new(item));
                        ui.push_id(item.id, |ui| {
                            if let Some(decision) = draft.show(ui, item) {
                                broker.resolve(item.id, decision);
                            }
                        });
                    });
                });
            });
        self.visible = visible;
        if let Some(response) = window {
            if std::mem::take(&mut self.raise) {
                ctx.move_to_top(response.response.layer_id);
            }
        }
    }
}

struct Draft {
    body: String,
    error: Option<String>,
}

impl Draft {
    fn new(item: &Message) -> Self {
        Self {
            body: contents(item.opcode, &item.payload),
            error: None,
        }
    }

    fn show(&mut self, ui: &mut Ui, item: &Message) -> Option<Decision> {
        location(ui, item.session, &item.url);
        ui.horizontal_wrapped(|ui| {
            ui.strong(direction(item.outbound));
            ui.label(if item.opcode == 1 {
                "文本 · UTF-8"
            } else {
                "二进制 · HEX"
            });
            if item.compressed {
                ui.weak("已解压");
            }
            if ui.small_button("还原修改").clicked() {
                *self = Self::new(item);
            }
        });
        let height = (ui.available_height() - 86.).max(60.);
        if input(ui, item.opcode, &mut self.body, height) {
            self.error = None;
        }
        if let Some(error) = &self.error {
            ui.colored_label(RED, error);
        } else {
            ui.weak("最多 64 KiB。丢弃仅跳过这条消息。");
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(RichText::new("执行修改").strong().color(ACCENT))
                .clicked()
            {
                match parse(item.opcode, &self.body) {
                    Ok(bytes) => return Some(Decision::Replace(bytes)),
                    Err(error) => self.error = Some(error),
                }
            }
            if ui.button("原样放行").clicked() {
                return Some(Decision::Pass);
            }
            if ui.button(RichText::new("丢弃").color(RED)).clicked() {
                return Some(Decision::Drop);
            }
            None
        })
        .inner
    }
}

struct Manual {
    id: u64,
    draft: Compose,
    receipt: Option<Receipt>,
    result: Option<Result<(), String>>,
}

impl Manual {
    fn show(&mut self, ctx: &Context, broker: &Broker, raise: bool) -> bool {
        use tokio::sync::oneshot::error::TryRecvError;
        if let Some(rx) = &mut self.receipt {
            self.result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Closed) => Some(Err("连接已断开，无法确认是否送达。".into())),
                Err(TryRecvError::Empty) => None,
            };
            if self.result.is_some() {
                self.receipt = None;
            }
        }
        let mut open = true;
        let mut close = false;
        let draft = &mut self.draft;
        let pending = self.receipt.is_some();
        let connected = broker.controls(draft.session).is_some();
        let window = egui::Window::new("WebSocket · 编辑并发送")
            .open(&mut open)
            .collapsible(false)
            .default_size([640., 390.])
            .min_size([510., 290.])
            .show(ctx, |ui| {
                ui.set_min_size(ui.available_size());
                location(ui, draft.session, &draft.url);
                ui.add_enabled_ui(!pending, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for outbound in [true, false] {
                            if ui
                                .selectable_value(
                                    &mut draft.outbound,
                                    outbound,
                                    direction(outbound),
                                )
                                .changed()
                            {
                                self.result = None;
                            }
                        }
                        ui.separator();
                        for (opcode, label) in [(1, "文本"), (2, "二进制 HEX")] {
                            if ui
                                .selectable_value(&mut draft.opcode, opcode, label)
                                .changed()
                            {
                                self.result = None;
                            }
                        }
                    });
                    let height = (ui.available_height() - 86.).max(60.);
                    // Do not share undo history across sessions or repeated sends.
                    ui.push_id(("ws-compose", self.id), |ui| {
                        if input(ui, draft.opcode, &mut draft.contents, height) {
                            self.result = None;
                        }
                    });
                });
                if let Some(result) = &self.result {
                    match result {
                        Ok(()) => ui.colored_label(
                            ACCENT,
                            format!("已写入连接 · {}", direction(draft.outbound)),
                        ),
                        Err(error) => ui
                            .add(Label::new(RichText::new(error).color(RED)).truncate())
                            .on_hover_text(error),
                    };
                } else if pending {
                    ui.weak("等待写入连接。关闭窗口不会撤回已提交的消息。");
                } else if !connected {
                    ui.colored_label(RED, "连接已断开或记录已清除。");
                } else {
                    ui.weak("发送一条新消息，保留原始记录。最多 64 KiB。");
                }
                ui.horizontal(|ui| {
                    let send = Button::new(
                        RichText::new(direction(draft.outbound))
                            .color(ACCENT)
                            .strong(),
                    );
                    if ui.add_enabled(!pending && connected, send).clicked() {
                        match parse(draft.opcode, &draft.contents).and_then(|payload| {
                            broker.inject(draft.session, draft.outbound, draft.opcode, payload)
                        }) {
                            Ok(receipt) => {
                                self.receipt = Some(receipt);
                                self.result = None;
                            }
                            Err(err) => self.result = Some(Err(err)),
                        }
                    }
                    close = ui.button("关闭").clicked();
                });
            });
        if let Some(window) = window {
            if raise {
                ctx.move_to_top(window.response.layer_id);
            }
        }
        open && !close
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect};

    #[test]
    fn text_and_hex_round_trip_on_byte_boundaries() {
        for (opcode, data) in [
            (1, "测试".as_bytes().to_vec()),
            (2, vec![0xab; EDIT_LIMIT]),
            (2, vec![]),
        ] {
            assert_eq!(parse(opcode, &contents(opcode, &data)).unwrap(), data);
        }
        assert_eq!(parse(2, "aB 00\n34").unwrap(), [171, 0, 52]);
        for invalid in ["0", "0z", "12🙂", &"ff".repeat(EDIT_LIMIT + 1)] {
            assert!(parse(2, invalid).is_err());
        }
        assert!(parse(1, &"你".repeat(EDIT_LIMIT / 3 + 1)).is_err());
    }

    #[tokio::test]
    async fn editor_switches_drafts_and_manual_send_waits_for_a_write_receipt() {
        let broker = Broker::default();
        let (_a, mut server, _) = broker.register(21, "wss://here/".into());
        let (_b, _, _) = broker.register(22, "ws://there/".into());
        broker.set_enabled(21, true, true);
        broker.set_enabled(22, false, true);
        let first = super::super::tests::enqueue(&broker, 21, true).await;
        let second = super::super::tests::enqueue(&broker, 22, false).await;
        let ctx = Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(960., 600.));
        let mut time = 0.;
        let mut frame = |editor: &mut Editor, events| {
            time += 0.1;
            ctx.run(
                RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| editor.show(ctx, &broker),
            )
        };
        let mut editor = Editor::default();
        let mut click = |editor: &mut Editor, prefix: &str| {
            for _ in 0..4 {
                frame(editor, vec![]);
            }
            let pos = frame(editor, vec![])
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(t) if t.galley.text().starts_with(prefix) => {
                        Some(t.pos + t.galley.size() * 0.5)
                    }
                    _ => None,
                })
                .max_by(|a, b| a.y.total_cmp(&b.y))
                .unwrap();
            assert!(screen.contains(pos));
            for pressed in [false, true, false] {
                frame(
                    editor,
                    vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton {
                            pos,
                            button: PointerButton::Primary,
                            pressed,
                            modifiers: Modifiers::NONE,
                        },
                    ],
                );
            }
            frame(editor, vec![]);
        };
        click(&mut editor, "#21");
        let id = editor.selected.unwrap();
        editor.drafts.get_mut(&id).unwrap().body = "改写".into();
        click(&mut editor, "#22");
        assert_ne!(editor.selected, Some(id));
        click(&mut editor, "丢弃");
        assert_eq!(broker.len(), 1);
        assert_eq!(second.await.unwrap(), Decision::Drop);
        click(&mut editor, "执行修改");
        assert_eq!(broker.len(), 0);
        assert_eq!(
            first.await.unwrap(),
            Decision::Replace("改写".as_bytes().to_vec())
        );
        assert!(!editor.is_open());

        broker.compose(21, true, 2, "ff 22".into());
        click(&mut editor, "发往服务端");
        let message = server.try_recv().unwrap();
        assert_eq!(message.opcode, 2);
        assert_eq!(message.payload, [0xff, 0x22]);
        assert!(editor.send.as_ref().unwrap().receipt.is_some());
        message.reply.send(Ok(())).unwrap();
        frame(&mut editor, vec![]);
        assert_eq!(editor.send.as_ref().unwrap().result, Some(Ok(())));
    }
}
