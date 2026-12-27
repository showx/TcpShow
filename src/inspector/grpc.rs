use base64::{engine::general_purpose::STANDARD, Engine};
use egui::{Color32, Label, RichText, ScrollArea, Ui};

use super::{Body, Tab, View, MUTED, TEAL};
use crate::grpc::{descriptors, status_name, Exchange, Index, Preview};

#[derive(Default)]
pub(super) struct Viewer {
    session: Option<u64>,
    indexes: [Index; 2],
    section: Option<usize>,
    selected: [usize; 2],
    follow: bool,
    raw: bool,
    numbered: bool,
    cache: Option<(u64, Preview)>,
    pub(super) request: View,
    pub(super) response: View,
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

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        exchange: &Exchange,
        body: &mut Body,
        action: &mut Option<super::InspectorAction>,
    ) {
        let Some(id) = self.session else { return };
        for (index, stream) in self.indexes.iter_mut().zip(&exchange.streams) {
            index.update(&stream.data);
        }
        ui.horizontal_wrapped(|ui| {
            ui.strong("grpc-status");
            if let Some(code) = exchange.status {
                let color = if code == 0 { TEAL } else { Color32::LIGHT_RED };
                ui.colored_label(color, format!("{code}  {}", status_name(code)));
            } else if exchange.invalid_status {
                ui.colored_label(Color32::LIGHT_RED, "状态码无效");
            } else if exchange.streams[1].done {
                ui.colored_label(Color32::LIGHT_RED, "未收到状态码");
            } else {
                ui.weak("等待响应尾部");
            }
            descriptors::menu(ui);
            if ui
                .small_button("设置断点…")
                .on_hover_text("按此地址暂停后续录制中的 RPC 请求或响应消息")
                .clicked()
            {
                *action = Some(super::InspectorAction::RpcBreakpoint);
            }
            let request = &exchange.streams[0];
            let complete = request.done
                && !request.truncated
                && request.warning.is_none()
                && self.indexes[0].len() != 0
                && self.indexes[0].partial(&request.data).is_none();
            if ui
                .add_enabled(complete, egui::Button::new("编辑并重发 RPC…"))
                .on_hover_text("编辑请求消息，核对后按原顺序发起新的调用")
                .on_disabled_hover_text("需完整保留请求流和消息头")
                .clicked()
            {
                *action = Some(super::InspectorAction::ReplayRpc(self.selected[0]));
            }
        });
        if exchange.edited != [0, 0] {
            ui.colored_label(
                TEAL,
                format!(
                    "断点已修改 · 请求 {} 条 · 响应 {} 条",
                    exchange.edited[0], exchange.edited[1]
                ),
            );
        }
        if !exchange.message.is_empty() {
            let msg = &exchange.message;
            let end = msg.floor_char_boundary(1024);
            ui.add(Label::new(&msg[..end]).truncate().selectable(true))
                .on_hover_text(&msg[..end]);
        }

        // Until the user chooses a direction, prefer the first response
        // as soon as it arrives. Selections remain stable as a stream grows.
        let mut section = self
            .section
            .unwrap_or_else(|| usize::from(!exchange.streams[1].data.is_empty()));
        let mut reveal = false;
        ui.horizontal_wrapped(|ui| {
            let trailers = exchange
                .streams
                .iter()
                .map(|s| s.trailers.len())
                .sum::<usize>();
            for (i, label) in [
                format!("请求 · {}", self.indexes[0].len()),
                format!("响应 · {}", self.indexes[1].len()),
                format!("尾部 · {trailers}"),
            ]
            .into_iter()
            .enumerate()
            {
                if ui.selectable_value(&mut section, i, label).clicked() {
                    self.section = Some(i);
                }
            }
            if section != 2 {
                reveal = ui.checkbox(&mut self.follow, "跟随最新").changed();
            }
        });
        ui.separator();
        if section == 2 {
            trailers(ui, id, exchange);
            return;
        }

        let stream = &exchange.streams[section];
        let index = &self.indexes[section];
        let count = index.len();
        if let Some(warning) = stream.warning {
            ui.colored_label(Color32::LIGHT_RED, warning);
        }
        if stream.truncated {
            ui.colored_label(MUTED, "仅保留部分数据，消息计数只包含完整的消息。");
        }
        if let Some(partial) = index.partial(&stream.data) {
            let (color, state) = if stream.done || stream.truncated {
                (Color32::LIGHT_RED, "不完整")
            } else {
                (MUTED, "接收中")
            };
            ui.colored_label(color, format!("#{} {state} · {partial}", count + 1));
        } else if count == 0 {
            ui.weak(if stream.done {
                "没有消息"
            } else {
                "等待消息"
            });
        }
        if count == 0 {
            return;
        }

        let selected = &mut self.selected[section];
        *selected = (*selected).min(count - 1);
        if self.follow {
            reveal |= *selected != count - 1;
            *selected = count - 1;
        }
        if count > 1 {
            let height = ui.spacing().interact_size.y;
            let rows = (ui.available_height() / (height * 4.0))
                .clamp(1.0, 5.0)
                .floor();
            let pitch = height + ui.spacing().item_spacing.y;
            let mut area = ScrollArea::vertical()
                .id_salt(("grpc-list", id, section))
                .max_height(rows * pitch)
                .auto_shrink([false, true]);
            if self.follow && reveal {
                area = area.vertical_scroll_offset((count as f32 - rows).max(0.0) * pitch);
            }
            area.show_rows(ui, height, count, |ui, range| {
                for n in range {
                    let msg = index.message(&stream.data, n);
                    let name = stream.compression(msg.flag);
                    let encoding = &name[..name.floor_char_boundary(24)];
                    let label = format!("#{}    {} B    {encoding}", n + 1, msg.payload.len());
                    if ui
                        .selectable_value(selected, n, RichText::new(label).monospace())
                        .clicked()
                    {
                        self.follow = false;
                    }
                }
            });
            ui.separator();
        }

        let n = *selected;
        let message = index.message(&stream.data, n);
        let compression = stream.compression(message.flag);
        let descriptors = descriptors::Current::get(ui.ctx());
        let schema = descriptors.resolve(&exchange.path, section == 1);
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("#{} · {} B", n + 1, message.payload.len()))
                .on_hover_text("消息载荷长度，不含 Base64 外层和 5 字节消息头。");
            if let Some(transport) = stream.transport_label() {
                ui.colored_label(MUTED, transport);
            }
            ui.colored_label(MUTED, &compression[..compression.floor_char_boundary(32)]);
            ui.selectable_value(&mut self.raw, false, "解析");
            ui.selectable_value(&mut self.raw, true, "原始 HEX");
            if !self.raw && stream.protobuf() && schema.is_some() {
                ui.checkbox(&mut self.numbered, "字段编号");
            }
        });
        if stream.protobuf() && descriptors.active() && !self.raw {
            if let Some(ty) = &schema {
                ui.add(Label::new(ty.full_name()).truncate())
                    .on_hover_text(ty.full_name());
            } else {
                ui.weak("未匹配服务方法，按字段编号显示。");
            }
        }
        // A complete envelope occupies at least 5 B in a 2 MiB prefix.
        // Include the pool generation in the preview and body search keys.
        let key = descriptors.revision << 24
            | (n as u64) << 3
            | (section as u64) << 2
            | u64::from(self.numbered) << 1
            | u64::from(self.raw);
        if self.cache.as_ref().is_none_or(|(old, _)| *old != key) {
            let preview = if self.raw {
                Preview {
                    kind: "HEX",
                    text: crate::store::hex_dump(message.payload),
                    warning: None,
                }
            } else if schema.is_some() && !self.numbered {
                stream.decode_with(&message, schema)
            } else {
                stream.decode(&message)
            };
            self.cache = Some((key, preview));
        }
        let preview = &self.cache.as_ref().unwrap().1;
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(TEAL, preview.kind);
            ui.checkbox(&mut body.wrap, "换行");
            if ui.small_button("复制预览").clicked() {
                ui.ctx().copy_text(preview.text.clone());
            }
            if ui
                .small_button("复制 Base64")
                .on_hover_text("复制消息载荷的 Base64，不含 5 字节消息头。")
                .clicked()
            {
                ui.ctx().copy_text(STANDARD.encode(message.payload));
            }
        });
        if let Some(warning) = &preview.warning {
            ui.colored_label(Color32::LIGHT_RED, warning);
        } else if preview.kind == "Protobuf" {
            ui.weak("按字段编号显示，字符串和子消息为推测。");
        }
        body.show(ui, (id, Tab::Grpc, key), &preview.text, false);
    }
}

fn trailers(ui: &mut Ui, id: u64, exchange: &Exchange) {
    ScrollArea::vertical()
        .id_salt(("grpc-trailers", id))
        .show(ui, |ui| {
            for (name, stream) in ["响应尾部", "请求尾部"]
                .into_iter()
                .zip(exchange.streams.iter().rev())
            {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(name);
                    if !stream.trailers.is_empty() && ui.small_button("复制").clicked() {
                        let mut text = String::new();
                        for (key, value) in &stream.trailers {
                            text.push_str(&format!("{key}: {value}\n"));
                        }
                        ui.ctx().copy_text(text);
                    }
                });
                if stream.trailers.is_empty() {
                    ui.weak("无独立尾部");
                }
                for (key, value) in &stream.trailers {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(key).monospace().color(TEAL));
                        ui.add(Label::new(value).wrap().selectable(true));
                    });
                }
                ui.separator();
            }
            ui.weak("仅返回消息头时，可在「响应」的「消息头」中查看 grpc-status。");
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspector::Inspector;
    use crate::store::{tests::sample, Store};
    use egui::{vec2, CentralPanel, Context, Pos2, RawInput, Rect};

    #[test]
    fn grpc_inspector_follows_until_selection_and_preserves_manual_selection() {
        let store = Store::new();
        let mut rpc = sample("POST", "rpc.test", "/", "https://rpc.test/");
        rpc.capture.grpc = Some(Box::default());
        rpc.req_body = vec![0, 0, 0, 0, 2, 8, 7];
        let id = store.begin(rpc).unwrap();
        let ctx = Context::default();
        let render = |inspector: &mut Inspector| {
            let detail = store.detail(id).unwrap();
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(334.0, 590.0))),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    let width = ui.available_width();
                    inspector.show(ui, &detail, None);
                    assert!(ui.min_size().x <= width + 1.0);
                });
            });
        };
        let mut inspector = Inspector::default();
        render(&mut inspector);
        assert!(inspector.tab == Tab::Grpc);
        let preview = |inspector: &Inspector| inspector.grpc.cache.as_ref().unwrap().1.text.clone();
        assert!(preview(&inspector).contains("varint  7"));
        let append = |n| {
            store.finish(id, |s| {
                s.capture
                    .grpc
                    .as_mut()
                    .unwrap()
                    .response
                    .extend_from_slice(&[0, 0, 0, 0, 2, 8, n]);
            });
        };
        for n in 1..=20 {
            append(n);
        }
        render(&mut inspector);
        assert!(preview(&inspector).contains("varint  20"));
        inspector.grpc.follow = false;
        inspector.grpc.selected[1] = 11;
        render(&mut inspector);
        append(21);
        render(&mut inspector);
        assert!(preview(&inspector).contains("varint  12"));
        inspector.grpc.raw = true;
        render(&mut inspector);
        assert!(preview(&inspector).contains("08 0c"));
        inspector.grpc.section = Some(2);
        render(&mut inspector);
        assert!(inspector.grpc.bind(None));
        assert!(inspector.grpc.cache.is_none());
        assert!(inspector.grpc.follow);
    }
}
