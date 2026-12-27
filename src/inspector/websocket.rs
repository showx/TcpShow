#[cfg(test)]
mod message_tests;
mod messages;

use egui::{Color32, Label, RichText, ScrollArea, Sense, TextEdit, Ui};
use egui_extras::{Column, TableBuilder};

use super::{Body, Tab, View, MUTED, PAGE_BYTES, TEAL};
use crate::store::{format_bytes, WebSocketFrame, WebSocketLog};
use crate::ws_edit::{Broker, EDIT_LIMIT};

#[derive(Default)]
pub(super) struct Viewer {
    session: Option<u64>,
    outbound: Option<bool>,
    search: String,
    selected: Option<u64>,
    reveal: bool,
    follow: bool,
    merged: bool,
    cached: Option<u64>,
    messages: Vec<messages::Message>,
    body: Body,
    pub request: View,
    pub response: View,
}

impl Viewer {
    pub(super) fn bind(&mut self, session: Option<u64>) -> bool {
        if self.session == session {
            return false;
        }
        *self = Self {
            session,
            follow: true,
            request: View::Headers,
            response: View::Headers,
            ..Default::default()
        };
        true
    }

    pub(super) fn show(&mut self, ui: &mut Ui, log: &WebSocketLog, broker: Option<&Broker>) {
        // A capture opened from disk can have the same numeric session id as
        // a running socket. Only the live store supplies a broker.
        let live = broker.zip(self.session).and_then(|(broker, session)| {
            let mut flags = broker.controls(session)?;
            ui.horizontal_wrapped(|ui| {
                ui.strong("断点").on_hover_text(
                    "在录制期间暂停该方向的下一条及后续消息。最多 64 KiB 或 256 个分片，超限直接放行。",
                );
                for (outbound, label) in [(true, "暂停发送"), (false, "暂停接收")] {
                    let enabled = &mut flags[outbound as usize];
                    if ui.checkbox(enabled, label).changed() {
                        broker.set_enabled(session, outbound, *enabled);
                    }
                }
                if ui.small_button("新建消息…").clicked() {
                    broker.compose(session, true, 1, String::new());
                }
            });
            Some((broker, session))
        });
        let old_mode = self.merged;
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.merged, false, "帧");
            ui.selectable_value(&mut self.merged, true, "合并消息")
                .on_hover_text("按发送和接收分别合并分片。Ping、Pong 和 Close 请在帧视图查看。");
            ui.separator();
            ui.selectable_value(&mut self.outbound, None, "全部");
            ui.selectable_value(&mut self.outbound, Some(true), "发送");
            ui.selectable_value(&mut self.outbound, Some(false), "接收");
            ui.checkbox(&mut self.follow, "跟随最新");
        });
        if self.merged && self.cached != Some(log.total) {
            self.messages = messages::collect(log);
            self.cached = Some(log.total);
        }
        if self.merged && !old_mode {
            if let Some(message) = self
                .selected
                .and_then(|id| self.messages.iter().find(|m| m.numbers.contains(&id)))
            {
                self.selected = Some(message.first());
            }
        }
        self.reveal |= old_mode != self.merged;
        let base = log.total.saturating_sub(log.frames.len() as u64);
        ui.horizontal_wrapped(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.search)
                    .desired_width(132.0)
                    .hint_text(if self.merged {
                        "搜索合并内容"
                    } else {
                        "搜索帧内容"
                    })
                    .char_limit(128),
            );
            ui.weak(if self.merged {
                format!(
                    "{} 条消息 · 保留 {} / {} 帧",
                    self.messages.len(),
                    log.frames.len(),
                    log.total
                )
            } else if base == 0 {
                format!("已保留 {} 帧", log.frames.len())
            } else {
                format!("仅保留最近 {} 帧", log.frames.len())
            });
        });
        let matches = |f: &WebSocketFrame| {
            self.outbound.is_none_or(|out| f.outbound == out) && f.preview.contains(&self.search)
        };
        let rows: Vec<_> = if self.merged {
            self.messages
                .iter()
                .filter(|m| matches(&m.frame))
                .map(|m| (m.first(), &m.frame, Some(m)))
                .collect()
        } else {
            log.frames
                .iter()
                .enumerate()
                .filter(|(_, f)| matches(f))
                .map(|(i, f)| (base + i as u64 + 1, f, None))
                .collect()
        };
        if rows.is_empty() {
            ui.weak(if log.total == 0 {
                "尚未录制到帧"
            } else if self.merged {
                "没有匹配的数据消息，控制帧可在「帧」中查看。"
            } else {
                "没有匹配的帧"
            });
            return;
        }
        let previous = self.selected;
        if self.follow || !rows.iter().any(|(n, _, _)| Some(*n) == self.selected) {
            self.selected = rows.last().map(|&(n, _, _)| n);
        }
        let copy = if self.merged {
            "复制消息预览"
        } else {
            "复制帧预览"
        };
        let height = (ui.available_height() * 0.49 - 24.0).max(44.0);
        let wide = ui.available_width() >= 420.0;
        let selectable = ui.style().interaction.selectable_labels;
        ui.style_mut().interaction.selectable_labels = false;
        let mut table = TableBuilder::new(ui)
            .id_salt(("ws-frames", self.session, wide, self.merged))
            .column(Column::exact(66.0))
            .column(Column::exact(38.0))
            .column(Column::exact(56.0));
        if wide {
            table = table.column(Column::exact(62.0));
        }
        if std::mem::take(&mut self.reveal) && !self.follow {
            if let Some(index) = rows.iter().position(|(n, _, _)| Some(*n) == self.selected) {
                table = table.scroll_to_row(index, Some(egui::Align::Center));
            }
        }
        table
            .column(Column::remainder().clip(true))
            .striped(true)
            .sense(Sense::click())
            .stick_to_bottom(self.follow)
            .min_scrolled_height(height)
            .max_scroll_height(height)
            .header(22.0, |mut row| {
                for name in ["时间 (s)", "方向", "类型"] {
                    row.col(|ui| {
                        ui.strong(name);
                    });
                }
                if wide {
                    row.col(|ui| {
                        ui.strong("大小");
                    });
                }
                row.col(|ui| {
                    ui.strong("预览");
                });
            })
            .body(|body| {
                body.rows(24.0, rows.len(), |mut row| {
                    let (number, frame, message) = rows[row.index()];
                    row.set_selected(self.selected == Some(number));
                    row.col(|ui| {
                        ui.add(
                            Label::new(
                                RichText::new(format!("{:.3}", frame.elapsed_ms as f64 / 1000.0))
                                    .monospace(),
                            )
                            .truncate(),
                        );
                    });
                    row.col(|ui| {
                        if frame.outbound {
                            ui.colored_label(TEAL, "发送");
                        } else {
                            ui.colored_label(Color32::from_rgb(108, 182, 255), "接收");
                        }
                    });
                    row.col(|ui| {
                        ui.label(kind(frame));
                    });
                    if wide {
                        row.col(|ui| {
                            ui.add(Label::new(format_bytes(frame.len)).truncate());
                        });
                    }
                    row.col(|ui| {
                        let end = frame.preview.floor_char_boundary(160);
                        let preview = frame.preview[..end].replace(['\r', '\n', '\t'], " ");
                        let prefix = match (frame.injected, frame.modified, frame.compressed) {
                            (true, _, _) => "[新发] ",
                            (_, true, true) => "[已改 · 压缩] ",
                            (_, true, _) => "[已改] ",
                            (_, _, true) => "[压缩] ",
                            _ => "",
                        };
                        let state = match message {
                            Some(m) if m.warning.is_some() => "[部分] ",
                            Some(_) if !frame.fin => "[未完] ",
                            Some(m) if m.numbers.len() > 1 => "[合并] ",
                            _ => "",
                        };
                        ui.add(
                            Label::new(
                                RichText::new(format!("{state}{prefix}{preview}")).monospace(),
                            )
                            .truncate(),
                        );
                    });
                    if row.response().clicked() {
                        self.selected = Some(number);
                        self.follow = false;
                    }
                    row.response().context_menu(|ui| {
                        if replay(ui, live, frame) {
                            ui.close_menu();
                        }
                        if ui.button(copy).clicked() {
                            ui.ctx().copy_text(frame.preview.to_string());
                            ui.close_menu();
                        }
                    });
                });
            });
        ui.style_mut().interaction.selectable_labels = selectable;
        ui.separator();
        if let Some(&(n, frame, message)) = rows.iter().find(|(n, _, _)| self.selected == Some(*n))
        {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("#{n} · {}", kind(frame)));
                if let Some(m) = message {
                    ui.colored_label(
                        MUTED,
                        format!(
                            "{} 帧 · 载荷 {} B · 预览 {} B",
                            m.numbers.len(),
                            frame.len,
                            m.decoded
                        ),
                    )
                    .on_hover_text(format!("所含帧  {:?}", m.numbers));
                    if ui.small_button("定位首帧").clicked() {
                        self.merged = false;
                        self.follow = false;
                        self.reveal = true;
                        self.search.clear();
                    }
                } else {
                    ui.colored_label(
                        MUTED,
                        format!("{} B · FIN {}", frame.len, u8::from(frame.fin)),
                    );
                }
                if frame.compressed {
                    ui.weak("已解压").on_hover_text("大小按线上帧载荷计算。");
                }
                if frame.modified {
                    ui.colored_label(TEAL, "已修改");
                }
                if frame.injected {
                    ui.colored_label(TEAL, "手动发送");
                }
                if frame.hex {
                    ui.weak("HEX");
                }
                replay(ui, live, frame);
                if ui.small_button(copy).clicked() {
                    ui.ctx().copy_text(frame.preview.to_string());
                }
            });
            if let Some(m) = message {
                if let Some(text) = m.warning {
                    ui.colored_label(Color32::LIGHT_YELLOW, text);
                } else if !frame.fin {
                    ui.weak(if live.is_some() {
                        "未收到结束帧，等待后续分片…"
                    } else {
                        "缺少结束帧，消息不完整。"
                    });
                } else if m.decoded > EDIT_LIMIT {
                    ui.weak("超过 64 KiB，无法直接编辑重发。");
                }
                if frame.preview.len() > PAGE_BYTES {
                    self.body
                        .show(ui, (n, Tab::Frames, m.last()), &frame.preview, false);
                    return;
                }
            } else if frame.truncated {
                ui.weak("仅保留部分内容，不能从该预览重发。");
            }
            let mut scroll = ScrollArea::vertical().id_salt(("ws-preview", self.session));
            if previous != self.selected || self.merged != old_mode {
                scroll = scroll.vertical_scroll_offset(0.0);
            }
            scroll.show(ui, |ui| {
                if frame.preview.is_empty() {
                    ui.weak("空载荷");
                } else {
                    ui.add(
                        Label::new(RichText::new(frame.preview.as_ref()).monospace())
                            .wrap()
                            .selectable(true),
                    );
                }
            });
        }
    }
}

fn replay(ui: &mut Ui, live: Option<(&Broker, u64)>, frame: &WebSocketFrame) -> bool {
    let Some((broker, session)) = live else {
        return false;
    };
    if !matches!(frame.opcode, 1 | 2)
        || !frame.fin
        || frame.truncated
        || frame.hex != (frame.opcode == 2)
        || frame.preview.len()
            > if frame.hex {
                EDIT_LIMIT * 3
            } else {
                EDIT_LIMIT
            }
    {
        return false;
    }
    if ui
        .small_button("编辑并重发…")
        .on_hover_text("以这条完整消息为草稿，向当前连接发送新消息。")
        .clicked()
    {
        broker.compose(
            session,
            frame.outbound,
            frame.opcode,
            frame.preview.to_string(),
        );
        return true;
    }
    false
}

fn kind(frame: &WebSocketFrame) -> &'static str {
    match frame.opcode {
        0 => "续帧",
        1 => "文本",
        2 => "二进制",
        8 => "Close",
        9 => "Ping",
        10 => "Pong",
        _ => "保留",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{vec2, CentralPanel, Context, Pos2, RawInput, Rect};

    #[test]
    fn resend_requires_a_live_session_and_a_complete_data_frame() {
        let broker = Broker::default();
        let (guard, _tx, _rx) = broker.register(7, "ws://here/".into());
        let mut view = Viewer::default();
        view.bind(Some(7));
        let ctx = Context::default();
        let mut log = WebSocketLog::default();
        log.push(WebSocketFrame {
            elapsed_ms: 0,
            outbound: true,
            opcode: 1,
            fin: true,
            len: 10,
            hex: false,
            compressed: true,
            modified: true,
            injected: false,
            truncated: false,
            data_sequence: None,
            preview: "plain".into(),
        });
        let mut render = |log: &WebSocketLog, live: bool| {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(330.0, 420.0))),
                ..Default::default()
            };
            let shapes = ctx
                .run(input, |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        let width = ui.available_width();
                        view.show(ui, log, live.then_some(&broker));
                        assert!(ui.min_size().x <= width + 1.0);
                    });
                })
                .shapes;
            let has = |label: &str| {
                shapes.iter().any(|s| {
                matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().starts_with(label))
            })
            };
            (has("暂停发送"), has("编辑并重发"), has("已修改"))
        };
        assert_eq!(render(&log, false), (false, false, true));
        assert_eq!(render(&log, true), (true, true, true));
        for (opcode, fin, truncated) in [
            (1, false, false),
            (0, true, false),
            (1, true, true),
            (9, true, false),
        ] {
            let frame = &mut log.frames[0];
            frame.opcode = opcode;
            frame.fin = fin;
            frame.truncated = truncated;
            assert_eq!(render(&log, true), (true, false, true));
        }
        log.frames[0].opcode = 1;
        drop(guard);
        assert_eq!(render(&log, true), (false, false, true));
    }

    #[test]
    fn follows_filtered_frames_and_preserves_manual_selection() {
        let mut view = Viewer::default();
        assert!(view.bind(Some(7)));
        let ctx = Context::default();
        let mut log = WebSocketLog::default();
        let push = |log: &mut WebSocketLog, outbound, text: &'static str| {
            log.push(WebSocketFrame {
                elapsed_ms: log.total,
                outbound,
                opcode: 1,
                fin: true,
                len: text.len() as u64,
                hex: false,
                compressed: false,
                modified: false,
                injected: false,
                truncated: false,
                data_sequence: None,
                preview: text.into(),
            });
        };
        let render = |view: &mut Viewer, log: &WebSocketLog| {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(330.0, 310.0))),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    let width = ui.available_width();
                    view.show(ui, log, None);
                    assert!(ui.min_size().x <= width + 1.0);
                });
            });
        };
        push(&mut log, true, "one");
        push(&mut log, false, "two");
        render(&mut view, &log);
        assert_eq!(view.selected, Some(2));
        view.outbound = Some(true);
        render(&mut view, &log);
        assert_eq!(view.selected, Some(1));
        view.follow = false;
        push(&mut log, true, "three");
        render(&mut view, &log);
        assert_eq!(view.selected, Some(1));
        view.search = "ree".into();
        render(&mut view, &log);
        assert_eq!(view.selected, Some(3));
        assert!(!view.bind(Some(7)));
        assert!(view.bind(None));
        assert!(view.search.is_empty());
    }
}
