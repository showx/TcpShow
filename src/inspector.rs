mod amf;
mod grpc;
mod header_fields;
mod parameters;
mod payload;
mod split;
mod validate;
mod websocket;
mod xml_tree;
pub(crate) use validate::{validate_file, Kind as ValidationKind};

use egui::text::{CCursor, LayoutJob};
use egui::{Align, Color32, FontId, Label, RichText, ScrollArea, TextEdit, TextFormat, Ui};

use crate::store::Detail;

const PAGE_BYTES: usize = 4 * 1024;
const TEAL: Color32 = Color32::from_rgb(95, 218, 193);
const MUTED: Color32 = Color32::from_rgb(157, 177, 192);

pub enum InspectorAction {
    Revalidate(ValidationKind),
    RpcBreakpoint,
    ReplayRpc(usize),
    Note(String),
    EditRequest,
    CopyCurl,
    SaveBody(bool),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum Tab {
    Request,
    #[default]
    Response,
    Timing,
    Split,
    Frames,
    Grpc,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum View {
    #[default]
    Body,
    Headers,
    HeaderFields,
    XmlTree,
    Parameters,
    Cookies,
    Protobuf,
    Amf,
    Hex,
    Validate,
}

#[derive(Default)]
pub struct Inspector {
    amf: amf::Viewer,
    split: split::Viewer,
    note: Option<(u64, String)>,
    tab: Tab,
    request_view: View,
    response_view: View,
    fields: parameters::Fields,
    header_fields: header_fields::Viewer,
    xml_tree: xml_tree::Viewer,
    frames: websocket::Viewer,
    grpc: grpc::Viewer,
    body: Body,
    payload: payload::Viewer,
    validation: validate::Viewer,
}

struct Body {
    wrap: bool,
    source: Option<(u64, Tab, u64)>,
    page: usize,
    pages: Vec<usize>,
    query: String,
    hits: Vec<u32>,
    hit: usize,
    jump: bool,
}

impl Default for Body {
    fn default() -> Self {
        Self {
            wrap: true,
            source: None,
            page: 0,
            pages: vec![0],
            query: String::new(),
            hits: Vec::new(),
            hit: 0,
            jump: false,
        }
    }
}

impl Inspector {
    pub fn suspend(&mut self) {
        self.validation.cancel_pending();
    }

    pub fn validate_response(&mut self) {
        self.validate_as(ValidationKind::Auto);
    }

    pub fn validate_as(&mut self, kind: ValidationKind) {
        self.validation.reset(kind);
        self.tab = Tab::Response;
        self.response_view = View::Validate;
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        detail: &Detail,
        broker: Option<&crate::ws_edit::Broker>,
    ) -> Option<InspectorAction> {
        let mut action = None;
        let ws = detail.websocket.as_deref();
        if self.frames.bind(ws.map(|_| detail.id)) {
            if ws.is_some() {
                self.tab = Tab::Frames;
            } else if self.tab == Tab::Frames {
                self.tab = Tab::Response;
            }
        }
        let grpc = detail.grpc.as_deref();
        if self.grpc.bind(grpc.map(|_| detail.id)) {
            if grpc.is_some() {
                self.tab = Tab::Grpc;
            } else if self.tab == Tab::Grpc {
                self.tab = Tab::Response;
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("#{}", detail.id))
                    .monospace()
                    .color(MUTED),
            );
            ui.label(
                RichText::new(detail.title.split(' ').next().unwrap_or(""))
                    .strong()
                    .color(TEAL),
            );
            if detail.editable && ui.small_button("编辑并发送…").clicked() {
                action = Some(InspectorAction::EditRequest);
            }
            ui.menu_button("复制", |ui| {
                if ui.button("URL").clicked() {
                    ui.ctx().copy_text(detail.url.clone());
                    ui.close_menu();
                }
                if detail.editable && ui.button("cURL").clicked() {
                    action = Some(InspectorAction::CopyCurl);
                    ui.close_menu();
                }
            });
            if ui
                .small_button(if detail.notes.is_empty() {
                    "添加备注…"
                } else {
                    "编辑备注…"
                })
                .clicked()
            {
                self.note = Some((detail.id, detail.notes.clone()));
            }
        });
        if let Some((id, text)) = &mut self.note {
            if *id != detail.id {
                self.note = None;
            } else {
                ScrollArea::vertical()
                    .id_salt(("session_note", detail.id))
                    .max_height(88.0)
                    .show(ui, |ui| {
                        ui.add(
                            TextEdit::multiline(text)
                                .desired_rows(2)
                                .char_limit(4096)
                                .desired_width(f32::INFINITY),
                        );
                    });
                let close = ui
                    .horizontal_wrapped(|ui| {
                        if ui.small_button("应用").clicked() {
                            action = Some(InspectorAction::Note(text.trim().to_owned()));
                            return true;
                        }
                        let cancel = ui.small_button("取消").clicked();
                        ui.weak("保存为新会话文件可保留备注");
                        cancel
                    })
                    .inner;
                if close {
                    self.note = None;
                }
            }
        } else if !detail.notes.is_empty() {
            ui.add(
                Label::new(RichText::new(format!("备注  {}", detail.notes)).color(TEAL))
                    .truncate()
                    .selectable(true),
            )
            .on_hover_text(&detail.notes);
        }
        ui.add(
            Label::new(RichText::new(&detail.url).monospace().strong())
                .truncate()
                .selectable(true),
        )
        .on_hover_text(&detail.url);
        ui.colored_label(MUTED, &detail.meta);
        if let Some(p) = &detail.process {
            ui.colored_label(TEAL, format!("客户端  {}  ·  PID {}", p.name, p.pid));
        }
        if !detail.tools.is_empty() {
            ui.colored_label(TEAL, &detail.tools);
        }
        if !detail.error.is_empty() {
            ui.colored_label(Color32::LIGHT_RED, &detail.error);
        }
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            if grpc.is_some() {
                ui.selectable_value(&mut self.tab, Tab::Grpc, "gRPC 消息");
            }
            if let Some(log) = ws {
                ui.selectable_value(
                    &mut self.tab,
                    Tab::Frames,
                    format!("WebSocket · {} 帧", log.total),
                );
            }
            for (tab, label) in [
                (Tab::Response, if detail.stream { "接收" } else { "响应" }),
                (Tab::Request, if detail.stream { "发送" } else { "请求" }),
                (Tab::Split, "同屏"),
                (Tab::Timing, "耗时"),
            ] {
                ui.selectable_value(&mut self.tab, tab, label);
            }
        });
        if self.tab != Tab::Response || ws.is_some() || grpc.is_some() || detail.stream {
            self.validation.cancel_pending();
        }
        if let (Tab::Frames, Some(log)) = (self.tab, ws) {
            self.frames.show(ui, log, broker);
            return action;
        }
        if let (Tab::Grpc, Some(exchange)) = (self.tab, grpc) {
            self.grpc.show(ui, exchange, &mut self.body, &mut action);
            return action;
        }
        if self.tab == Tab::Split {
            self.split.show(ui, detail);
            return action;
        }
        if self.tab == Tab::Timing {
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .id_salt("network_timing")
                .show(ui, |ui| {
                    for line in detail.timing.lines() {
                        ui.label(line);
                    }
                });
            return action;
        }

        let (view, body, head, clipped) = if self.tab == Tab::Response {
            (
                if ws.is_some() {
                    &mut self.frames.response
                } else if grpc.is_some() {
                    &mut self.grpc.response
                } else {
                    &mut self.response_view
                },
                &detail.resp_body_full,
                &detail.resp_head,
                detail.resp_truncated,
            )
        } else {
            (
                if ws.is_some() {
                    &mut self.frames.request
                } else if grpc.is_some() {
                    &mut self.grpc.request
                } else {
                    &mut self.request_view
                },
                &detail.req_body_full,
                &detail.req_head,
                detail.req_truncated,
            )
        };
        let ordinary = !detail.stream && ws.is_none() && grpc.is_none();
        let xml = ordinary && xml_tree::supports(head, body);
        let structured = !detail.stream && header_fields::supports(head);
        let protobuf = ordinary && self.payload.offer_protobuf(detail.id, self.tab, head, view);
        let amf = ordinary
            && (amf::supports(head)
                || parameters::headers(head, "content-type").any(|s| {
                    s.split(';')
                        .next()
                        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/octet-stream"))
                }));
        if (*view == View::Protobuf && !protobuf)
            || (*view == View::XmlTree && !xml)
            || (*view == View::HeaderFields && !structured)
            || (*view == View::Amf && !amf)
            || (*view == View::Validate && (!ordinary || self.tab != Tab::Response))
            || (*view == View::Hex && !ordinary)
        {
            *view = View::Body;
        }
        ui.horizontal_wrapped(|ui| {
            if ws.is_none() {
                ui.selectable_value(view, View::Body, "正文");
            }
            if detail.stream {
                *view = View::Body;
            } else {
                ui.selectable_value(view, View::Headers, "消息头");
                if structured {
                    ui.selectable_value(view, View::HeaderFields, "解析头部")
                        .on_hover_text("查看认证方案和 JSON 格式的消息头");
                }
                if self.tab == Tab::Request {
                    ui.selectable_value(view, View::Parameters, "参数");
                }
                ui.selectable_value(view, View::Cookies, "Cookie");
            }
            if xml {
                ui.selectable_value(view, View::XmlTree, "XML 树");
            }
            if protobuf {
                ui.selectable_value(view, View::Protobuf, "Protobuf");
            }
            if amf {
                ui.selectable_value(view, View::Amf, "AMF");
            }
            if ordinary {
                ui.selectable_value(view, View::Hex, "原始 HEX");
                if self.tab == Tab::Response {
                    ui.selectable_value(view, View::Validate, "校验");
                }
            }
            if ws.is_none()
                && !detail.stream
                && ui
                    .small_button("保存正文…")
                    .on_hover_text("保存此方向捕获的字节，保留原有压缩。截断时仅保存已捕获部分。")
                    .clicked()
            {
                action = Some(InspectorAction::SaveBody(self.tab == Tab::Response));
            }
            let (label, value) = match view {
                View::Body => {
                    ui.checkbox(&mut self.body.wrap, "换行");
                    ("复制正文", body)
                }
                View::Headers => ("复制消息头", head),
                _ => return,
            };
            if ui
                .add_enabled(!value.is_empty(), egui::Button::new(label).small())
                .clicked()
            {
                ui.ctx().copy_text(value.clone());
            }
        });
        ui.separator();
        if *view != View::Validate {
            self.validation.cancel_pending();
        }
        if *view == View::Validate {
            if let Some(kind) = self.validation.show(ui, detail) {
                action = Some(InspectorAction::Revalidate(kind));
            }
        } else if *view == View::HeaderFields {
            self.header_fields.show(ui, head);
        } else if *view == View::XmlTree {
            self.xml_tree.show(ui, detail, self.tab);
        } else if *view == View::Amf {
            self.amf.show(ui, detail, self.tab);
        } else if matches!(view, View::Hex | View::Protobuf) {
            self.payload.show(ui, detail, self.tab, *view);
        } else if matches!(view, View::Parameters | View::Cookies) {
            self.fields.show(ui, detail, self.tab, *view);
        } else if *view == View::Headers {
            ScrollArea::vertical()
                .id_salt(("header-view", detail.id, self.tab))
                .show(ui, |ui| {
                    let mut lines = head.lines();
                    if let Some(start) = lines.next() {
                        ui.monospace(start);
                        ui.add_space(6.0);
                        for line in lines.take_while(|l| !l.is_empty()) {
                            if let Some((name, value)) = line.split_once(':') {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new(name).color(TEAL).monospace());
                                    ui.add(Label::new(value.trim_start()).wrap().selectable(true));
                                });
                                ui.separator();
                            }
                        }
                    } else {
                        ui.weak("暂无消息头");
                    }
                });
        } else if body.is_empty() {
            ui.weak("暂无正文");
        } else {
            self.body
                .show(ui, (detail.id, self.tab, detail.updated), body, clipped);
        }
        action
    }
}

impl Body {
    fn show(&mut self, ui: &mut Ui, source: (u64, Tab, u64), body: &str, clipped: bool) {
        let (id, tab, _) = source;
        let new_source = self.source != Some(source);
        let new_session = self
            .source
            .is_none_or(|(old_id, old_tab, _)| (old_id, old_tab) != (id, tab))
            || (tab == Tab::Grpc && new_source);
        if new_source {
            self.pages = page_starts(body);
            self.page = if new_session {
                0
            } else {
                self.page.min(self.pages.len() - 1)
            };
            self.source = Some(source);
        }
        ui.horizontal_wrapped(|ui| {
            let response = ui.add(
                TextEdit::singleline(&mut self.query)
                    .hint_text("查找正文")
                    .desired_width(118.0)
                    .char_limit(256),
            );
            if new_source || response.changed() {
                self.refresh_hits(body, new_session || response.changed());
            }
            if !self.query.is_empty() {
                let count = self.hits.len();
                if count == 0 {
                    ui.weak("无匹配");
                } else {
                    ui.label(format!("{} / {count}", self.hit + 1));
                    let enter =
                        response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let previous = ui.small_button("上一处").clicked()
                        || (enter && ui.input(|i| i.modifiers.shift));
                    let next = ui.small_button("下一处").clicked() || enter;
                    if previous || next {
                        self.hit = if previous {
                            (self.hit + count - 1) % count
                        } else {
                            (self.hit + 1) % count
                        };
                        self.goto_hit();
                        if enter {
                            response.request_focus();
                        }
                    }
                }
            }
        });
        if clipped {
            ui.colored_label(MUTED, "仅保留了部分正文，查找范围为已保留的预览。");
        }
        if body.starts_with("[binary]\n") {
            ui.weak("二进制正文 · 查找范围为十六进制预览（最多 1 KiB）");
        } else if !clipped && body.len() >= crate::store::DISPLAY_CAP {
            ui.weak("文本预览上限为 2 MiB，查找覆盖所有预览页。");
        }
        if self.pages.len() > 1 {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(self.page > 0, egui::Button::new("上一页").small())
                    .clicked()
                {
                    self.page -= 1;
                    self.jump = false;
                }
                ui.label(format!("第 {} / {} 页", self.page + 1, self.pages.len()));
                if ui
                    .add_enabled(
                        self.page + 1 < self.pages.len(),
                        egui::Button::new("下一页").small(),
                    )
                    .clicked()
                {
                    self.page += 1;
                    self.jump = false;
                }
            });
        }
        let start = self.pages[self.page];
        let end = self.pages.get(self.page + 1).copied().unwrap_or(body.len());
        let active = self.hits.get(self.hit).map(|v| *v as usize);
        let match_range = active.and_then(|offset| {
            let left = start.max(offset);
            let right = end.min(offset + self.query.len());
            (left < right).then_some(left..right)
        });
        let width = ui.available_width().max(60.0);
        let mut area = if self.wrap {
            ScrollArea::vertical()
        } else {
            ScrollArea::both()
        };
        if tab == Tab::Grpc && new_source {
            area = area.vertical_scroll_offset(0.0);
        }
        area.id_salt(("body-view", id, tab, self.page))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let normal = TextFormat {
                    font_id: FontId::monospace(13.0),
                    color: ui.visuals().text_color(),
                    ..Default::default()
                };
                let mut job = LayoutJob::default();
                job.wrap.max_width = if self.wrap {
                    (width - 16.0).max(48.0)
                } else {
                    f32::INFINITY
                };
                job.wrap.break_anywhere = self.wrap;
                if let Some(r) = &match_range {
                    job.append(&body[start..r.start], 0.0, normal.clone());
                    job.append(
                        &body[r.clone()],
                        0.0,
                        TextFormat {
                            color: Color32::BLACK,
                            background: TEAL,
                            ..normal.clone()
                        },
                    );
                    job.append(&body[r.end..end], 0.0, normal);
                } else {
                    job.append(&body[start..end], 0.0, normal);
                }
                let galley = ui.fonts(|f| f.layout_job(job));
                let response = ui.add(Label::new(galley.clone()).selectable(true));
                if self.jump {
                    if let Some(r) = match_range {
                        let cursor = CCursor::new(body[start..r.start].chars().count());
                        let rect = galley
                            .pos_from_ccursor(cursor)
                            .translate(response.rect.min.to_vec2());
                        ui.scroll_to_rect(rect, Some(Align::Center));
                    }
                    self.jump = false;
                }
            });
    }

    fn refresh_hits(&mut self, body: &str, reset: bool) {
        self.hits.clear();
        if !self.query.is_empty() {
            self.hits.extend(
                body.match_indices(self.query.as_str())
                    .map(|(offset, _)| offset as u32),
            );
        }
        self.hit = if reset {
            0
        } else {
            self.hit.min(self.hits.len().saturating_sub(1))
        };
        if reset && !self.hits.is_empty() {
            self.goto_hit();
        }
    }

    fn goto_hit(&mut self) {
        let offset = self.hits[self.hit] as usize;
        self.page = self.pages.partition_point(|&p| p <= offset) - 1;
        self.jump = true;
    }
}

// Split at a nearby line boundary when possible. One minified line still
// produces bounded pages, including when a multibyte character straddles the limit.
fn page_starts(text: &str) -> Vec<usize> {
    let mut pages = vec![0];
    let mut start = 0;
    while start + PAGE_BYTES < text.len() {
        let mut end = start + PAGE_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if let Some(nl) = text[start..end].rfind('\n') {
            end = start + nl + 1;
        }
        pages.push(end);
        start = end;
    }
    pages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_matches_beyond_200k_and_across_unicode_page_boundaries() {
        let text = format!(
            "{}中🙂{}中🙂",
            "a".repeat(PAGE_BYTES - 3),
            "b".repeat(220_000)
        );
        let pages = page_starts(&text);
        for &start in &pages {
            assert!(text.is_char_boundary(start));
        }
        let mut inspector = Body {
            pages,
            query: "中🙂".into(),
            ..Default::default()
        };
        inspector.refresh_hits(&text, true);
        assert_eq!(inspector.hits.len(), 2);
        assert_eq!(inspector.page, 0);
        inspector.hit = 1;
        inspector.goto_hit();
        assert_eq!(inspector.page, inspector.pages.len() - 1);
        assert!(inspector.hits[1] > 200_000);
        inspector.query.clear();
        inspector.refresh_hits(&text, true);
        assert!(inspector.hits.is_empty());
    }
}
