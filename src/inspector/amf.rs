//! Read-only Flash Remoting and AMF value inspector.
mod decoder;
#[cfg(test)]
mod tests;

use super::{parameters::headers, payload, Detail, Tab, TEAL};
use decoder::Tree;
use egui::{Color32, Label, RichText, ScrollArea, TextEdit, Ui};

#[derive(Clone, Copy, Default, Hash, Eq, PartialEq)]
enum Mode {
    #[default]
    Auto,
    Packet,
    Amf0,
    Amf3,
}

fn media_type(head: &str) -> Option<Mode> {
    let mime = headers(head, "content-type")
        .next()?
        .split(';')
        .next()?
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "application/x-amf" | "application/amf" | "application/x-amf-packet" => Some(Mode::Auto),
        "application/x-amf0" | "application/amf0" => Some(Mode::Amf0),
        "application/x-amf3" | "application/amf3" => Some(Mode::Amf3),
        _ if mime.ends_with("+amf") => Some(Mode::Auto),
        _ => None,
    }
}

pub(super) fn supports(head: &str) -> bool {
    media_type(head).is_some()
}

#[derive(Default)]
pub(super) struct Viewer {
    key: Option<(u64, u64, Tab, Mode)>,
    mode: [Mode; 2],
    query: String,
    content: Option<Result<Tree, String>>,
    folded: Vec<bool>,
    visible: Vec<usize>,
}

impl Viewer {
    pub(super) fn show(&mut self, ui: &mut Ui, detail: &Detail, tab: Tab) {
        let response = tab == Tab::Response;
        let (head, bytes, incomplete, decoded) = if response {
            let Some(data) = &detail.raw_response else {
                ui.weak(if detail.finished {
                    "没有可解析的响应字节。"
                } else {
                    "等待响应接收完成…"
                });
                return;
            };
            (
                &detail.resp_head,
                &data.bytes,
                detail.resp_truncated,
                data.har_decoded,
            )
        } else {
            (
                &detail.req_head,
                &detail.raw_request,
                detail.req_truncated,
                false,
            )
        };
        if bytes.is_empty() {
            ui.weak("暂无正文");
            return;
        }
        if incomplete {
            ui.colored_label(Color32::LIGHT_YELLOW, "正文已截断，仅能检查已捕获的部分。");
        }
        if self.key.is_some_and(|(id, _, _, _)| id != detail.id) {
            self.mode = Default::default();
            self.query.clear();
        }
        let mode = &mut self.mode[response as usize];
        ui.horizontal_wrapped(|ui| {
            for (kind, label) in [
                (Mode::Auto, "自动"),
                (Mode::Packet, "封包"),
                (Mode::Amf0, "AMF0"),
                (Mode::Amf3, "AMF3"),
            ] {
                ui.selectable_value(mode, kind, label);
            }
        });
        let key = (detail.id, detail.updated, tab, *mode);
        let mut changed = self.key != Some(key);
        if changed {
            self.key = Some(key);
            self.content = Some(
                payload::decode(head, bytes, decoded)
                    .map_err(str::to_owned)
                    .and_then(|data| decoder::parse(&data, *mode, media_type(head))),
            );
        }
        let tree = match &self.content {
            Some(Ok(tree)) => tree,
            Some(Err(e)) => {
                ui.colored_label(Color32::LIGHT_RED, e);
                ui.weak("可手动指定编码或切换到「原始 HEX」查看字节。");
                return;
            }
            None => return,
        };
        if changed {
            self.folded = vec![false; tree.rows.len()];
        }
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(TEAL, &tree.title);
            if ui.small_button("复制解析结果").clicked() {
                ui.ctx().copy_text(tree.text());
            }
        });
        if tree.shortened {
            ui.weak("长文本和字节数组已缩略。完整数据可用「保存正文」导出。");
        }
        ui.horizontal_wrapped(|ui| {
            changed |= ui
                .add(
                    TextEdit::singleline(&mut self.query)
                        .desired_width(155.)
                        .char_limit(128)
                        .hint_text("查找名称、类型或值"),
                )
                .changed();
            if self.query.is_empty() {
                for (fold, title) in [(false, "展开全部"), (true, "折叠全部")] {
                    if ui.small_button(title).clicked() {
                        self.folded.fill(fold);
                        changed = true;
                    }
                }
            } else if ui.small_button("清除").clicked() {
                self.query.clear();
                changed = true;
            }
        });
        if changed {
            self.visible = visible_rows(tree, &self.folded, &self.query);
        }
        if self.visible.is_empty() {
            ui.weak("没有匹配的字段");
            return;
        }
        let mut list = ScrollArea::both()
            .id_salt(("amf_tree", key))
            .auto_shrink([false, false]);
        if changed {
            list = list.vertical_scroll_offset(0.);
        }
        let height = ui
            .spacing()
            .interact_size
            .y
            .max(ui.text_style_height(&egui::TextStyle::Monospace));
        let mut toggled = false;
        list.show_rows(ui, height, self.visible.len(), |ui, range| {
            for ix in range {
                let n = self.visible[ix];
                let row = &tree.rows[n];
                let branch = tree
                    .rows
                    .get(n + 1)
                    .is_some_and(|next| next.depth > row.depth);
                ui.horizontal(|ui| {
                    ui.set_height(height);
                    ui.add_space(row.depth as f32 * 15.);
                    if branch && self.query.is_empty() {
                        let title = if self.folded[n] { "+" } else { "−" };
                        if ui
                            .add_sized([18., height], egui::Button::new(title).frame(false))
                            .clicked()
                        {
                            self.folded[n] = !self.folded[n];
                            toggled = true;
                        }
                    } else {
                        ui.add_space(18.);
                    }
                    let mut label = RichText::new(&row.text).monospace();
                    if branch {
                        label = label.color(TEAL);
                    }
                    ui.add(Label::new(label).extend().selectable(true))
                        .context_menu(|ui| {
                            if ui.button("复制此行").clicked() {
                                ui.ctx().copy_text(row.text.clone());
                                ui.close_menu();
                            }
                        });
                });
            }
        });
        if toggled {
            self.visible = visible_rows(tree, &self.folded, &self.query);
            ui.ctx().request_repaint();
        }
    }
}

// A search temporarily reveals a matching field and its ancestors without
// changing the user's collapsed branches.
fn visible_rows(tree: &Tree, folded: &[bool], query: &str) -> Vec<usize> {
    let mut result = Vec::new();
    if query.is_empty() {
        let mut until = usize::MAX;
        for (i, row) in tree.rows.iter().enumerate() {
            if row.depth <= until {
                result.push(i);
                until = if folded[i] { row.depth } else { usize::MAX };
            }
        }
    } else {
        let query = query.to_lowercase();
        let mut parent = 0;
        for (i, row) in tree.rows.iter().enumerate().rev() {
            if row.depth < parent || row.text.to_lowercase().contains(&query) {
                result.push(i);
                parent = row.depth;
            }
        }
        result.reverse();
    }
    result
}
