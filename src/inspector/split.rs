use super::{Body, Detail, Tab, Ui, TEAL};

#[derive(Default)]
pub(super) struct Viewer {
    request: Side,
    response: Side,
}

#[derive(Default)]
struct Side {
    headers: bool,
    body: Body,
}

impl Viewer {
    pub(super) fn show(&mut self, ui: &mut Ui, detail: &Detail) {
        let height = ui.available_height().max(120.0);
        let first = (height * 0.48).max(65.0);
        egui::TopBottomPanel::top("split-request")
            .default_height(first)
            .height_range(60.0..=(height - 60.0).max(65.0))
            .resizable(true)
            .show_inside(ui, |ui| self.request.show(ui, detail, Tab::Request));
        ui.push_id("split-response", |ui| {
            self.response.show(ui, detail, Tab::Response)
        });
    }
}
impl Side {
    fn show(&mut self, ui: &mut Ui, d: &Detail, tab: Tab) {
        let (name, headers, body, clipped) = if tab == Tab::Request {
            (
                if d.stream { "发送" } else { "请求" },
                &d.req_head,
                &d.req_body_full,
                d.req_truncated,
            )
        } else {
            (
                if d.stream { "接收" } else { "响应" },
                &d.resp_head,
                &d.resp_body_full,
                d.resp_truncated,
            )
        };
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(TEAL, name);
            if !d.stream {
                ui.selectable_value(&mut self.headers, false, "正文");
                ui.selectable_value(&mut self.headers, true, "消息头");
            }
            ui.checkbox(&mut self.body.wrap, "换行");
            let text = if self.headers && !d.stream {
                headers
            } else {
                body
            };
            if ui
                .add_enabled(!text.is_empty(), egui::Button::new("复制").small())
                .clicked()
            {
                ui.ctx().copy_text(text.clone());
            }
        });
        if self.headers && !d.stream {
            egui::ScrollArea::both()
                .id_salt(("split-headers", d.id, tab))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(headers).monospace())
                            .selectable(true)
                            .wrap_mode(if self.body.wrap {
                                egui::TextWrapMode::Wrap
                            } else {
                                egui::TextWrapMode::Extend
                            }),
                    );
                });
        } else if body.is_empty() {
            ui.weak("暂无正文");
        } else {
            self.body.show(ui, (d.id, tab, d.updated), body, clipped);
        }
    }
}
