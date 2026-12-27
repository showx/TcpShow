//! Edit a copy of the request, then use the normal repeat confirmation and report.
use super::{Target, AMBER, RED};
use crate::grpc::{
    descriptors::Current,
    replay::{Draft, Messages, Mode, INPUT_CAP},
};
use crate::store::Session;
use egui::{Button, Context, DragValue, Label, RichText, ScrollArea, TextEdit, Ui};
use std::sync::Arc;

pub(super) struct Editor {
    original: Arc<Target>,
    messages: Messages,
    selected: usize,
    draft: Option<Draft>,
    reset_input: bool,
    warning: Option<String>,
    error: Option<String>,
    pub reviewing: bool,
}

impl Editor {
    pub fn new(session: &Session, schemas: Current, selected: usize) -> Result<Self, String> {
        let original = Arc::new(Target::rpc(session)?);
        let schema = schemas.resolve(&session.path, false);
        let messages = Messages::new(session, schema).map_err(|e| e.to_string())?;
        let mut editor = Self {
            original,
            messages,
            selected,
            draft: None,
            reset_input: true,
            warning: None,
            error: None,
            reviewing: false,
        };
        editor.load(selected, false);
        Ok(editor)
    }

    fn load(&mut self, n: usize, hex: bool) {
        self.selected = n.min(self.messages.len() - 1);
        self.error = None;
        self.warning = None;
        self.reset_input = true;
        self.draft = match self.messages.draft(self.selected, hex) {
            Ok(draft) => Some(draft),
            Err(reason) => {
                self.warning = Some(reason.to_string());
                self.messages.draft(self.selected, true).ok()
            }
        };
    }

    fn apply(&mut self) -> bool {
        self.error = None;
        if let Some(draft) = &mut self.draft {
            if let Err(e) = self.messages.apply(self.selected, draft) {
                self.error = Some(format!("{e:#}"));
                return false;
            }
        }
        true
    }

    fn prepare(&mut self) -> Option<Arc<Target>> {
        if !self.apply() {
            return None;
        }
        let target = self
            .messages
            .body()
            .map_err(|e| e.to_string())
            .and_then(|body| match body {
                Some(bytes) => self
                    .original
                    .edited(bytes, self.messages.changed())
                    .map(Arc::new),
                None => Ok(self.original.clone()),
            });
        match target {
            Ok(target) => {
                self.reviewing = true;
                Some(target)
            }
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }

    pub fn show(&mut self, ctx: &Context, open: &mut bool) -> Option<Arc<Target>> {
        let mut next = None;
        let size = egui::vec2(670., 490.);
        egui::Window::new("编辑并重发 RPC")
            .open(open)
            .collapsible(false)
            .min_size([470., 355.])
            .default_size(size)
            .default_pos(ctx.screen_rect().center() - size * 0.5 - egui::vec2(7., 26.))
            .show(ctx, |ui| {
                ui.set_min_size(ui.available_size());
                ui.horizontal(|ui| {
                    ui.weak(format!("来源 #{}", self.original.source));
                    ui.strong(self.messages.transport());
                    let url = self.original.request.url().as_str();
                    ui.add(Label::new(RichText::new(url).monospace()).truncate())
                        .on_hover_text(url);
                });
                ui.weak("按顺序重发全部请求消息，保留原压缩。切换消息时暂存修改，原会话保持不变。");
                ui.separator();
                self.controls(ui);
                if let Some(warning) = &self.warning {
                    ui.colored_label(AMBER, warning);
                }
                if let Some(error) = &self.error {
                    ui.add(Label::new(RichText::new(error).color(RED)).truncate())
                        .on_hover_text(error);
                }
                let height = (ui.available_height() - 49.).max(82.);
                let id = egui::Id::new("rpc_request_editor");
                if self.reset_input {
                    egui::text_edit::TextEditState::default().store(ctx, id);
                    self.reset_input = false;
                }
                let area = ScrollArea::vertical()
                    .id_salt("rpc_edit_body")
                    .max_height(height)
                    .auto_shrink([false, false]);
                if let Some(draft) = &mut self.draft {
                    area.show(ui, |ui| {
                        let edit = TextEdit::multiline(&mut draft.text)
                            .id(id)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY)
                            .min_size(egui::vec2(0., height - 10.))
                            .char_limit(INPUT_CAP + 1);
                        if ui.add(edit).changed() {
                            self.error = None;
                        }
                    });
                } else {
                    ui.add_space(height);
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if ui.button("下一步 · 核对请求…").clicked() {
                        next = self.prepare();
                    }
                    if self.messages.changed() != 0 || self.draft.as_ref().is_some_and(Draft::dirty)
                    {
                        if ui.button("全部还原").clicked() {
                            self.messages.reset_all();
                            self.load(self.selected, false);
                        }
                    } else {
                        ui.weak("未修改，按原始正文字节重发");
                    }
                    ui.weak("单条最多编辑 64 KiB");
                });
            });
        next
    }

    fn controls(&mut self, ui: &mut Ui) {
        let mut number = self.selected + 1;
        let count = self.messages.len();
        ui.horizontal_wrapped(|ui| {
            ui.label("请求消息");
            if ui.add_enabled(number > 1, Button::new("上一条")).clicked() {
                number -= 1;
            }
            ui.add(DragValue::new(&mut number).range(1..=count).prefix("#"));
            ui.label(format!("/ {count}"));
            if ui
                .add_enabled(number < count, Button::new("下一条"))
                .clicked()
            {
                number += 1;
            }
            if number != self.selected + 1 && self.apply() {
                self.load(number - 1, false);
            }
            ui.separator();
            if let Some(draft) = &self.draft {
                let mode = draft.mode;
                ui.strong(match mode {
                    Mode::Json => "JSON",
                    Mode::Hex => "HEX",
                    Mode::Protobuf => "Protobuf 文本",
                });
                if self.messages.has_text_mode()
                    && ui
                        .small_button(if mode == Mode::Hex {
                            "切到文本"
                        } else {
                            "切到 HEX"
                        })
                        .clicked()
                    && self.apply()
                {
                    self.load(self.selected, mode != Mode::Hex);
                }
            }
            ui.weak(self.messages.compression(self.selected));
            if ui.small_button("还原此条").clicked() {
                self.messages.reset(self.selected);
                self.load(self.selected, false);
            }
        });
        if let Some(name) = self.messages.schema_name() {
            ui.add(Label::new(name).truncate()).on_hover_text(name);
        } else if self.draft.as_ref().is_some_and(|d| d.mode == Mode::Hex) {
            ui.weak("编辑解压后的十六进制字节，不含消息头。先导入对应的 .proto 可按字段编辑。");
        }
    }
}

#[cfg(test)]
mod tests;
