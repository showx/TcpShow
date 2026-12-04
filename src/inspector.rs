use egui::text::{CCursor, LayoutJob};
use egui::{Align, Color32, FontId, Label, RichText, ScrollArea, TextEdit, TextFormat, Ui};

use crate::store::Detail;

const PAGE_BYTES: usize = 4 * 1024;
const TEAL: Color32 = Color32::from_rgb(95, 218, 193);
const MUTED: Color32 = Color32::from_rgb(157, 177, 192);

pub enum InspectorAction {
    EditRequest,
    CopyCurl,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum Tab {
    Request,
    #[default]
    Response,
    Timing,
}

pub struct Inspector {
    tab: Tab,
    headers: bool,
    wrap: bool,
    source: Option<(u64, Tab, u64)>,
    page: usize,
    pages: Vec<usize>,
    query: String,
    hits: Vec<u32>,
    hit: usize,
    jump: bool,
}

impl Default for Inspector {
    fn default() -> Self {
        Self {
            tab: Tab::Response,
            headers: false,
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
    pub fn show(&mut self, ui: &mut Ui, detail: &Detail) -> Option<InspectorAction> {
        let mut action = None;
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
            if ui.small_button("编辑并发送…").clicked() {
                action = Some(InspectorAction::EditRequest);
            }
            ui.menu_button("复制", |ui| {
                if ui.button("URL").clicked() {
                    ui.ctx().copy_text(detail.url.clone());
                    ui.close_menu();
                }
                if ui.button("cURL").clicked() {
                    action = Some(InspectorAction::CopyCurl);
                    ui.close_menu();
                }
            });
        });
        ui.add(
            Label::new(RichText::new(&detail.url).monospace().strong())
                .truncate()
                .selectable(true),
        )
        .on_hover_text(&detail.url);
        ui.colored_label(MUTED, &detail.meta);
        if !detail.error.is_empty() {
            ui.colored_label(Color32::LIGHT_RED, &detail.error);
        }
        ui.separator();
        ui.horizontal(|ui| {
            for (tab, label) in [
                (Tab::Response, "响应"),
                (Tab::Request, "请求"),
                (Tab::Timing, "耗时"),
            ] {
                ui.selectable_value(&mut self.tab, tab, label);
            }
        });
        if self.tab == Tab::Timing {
            ui.add_space(6.0);
            for line in detail.timing.lines() {
                ui.label(line);
            }
            return action;
        }

        let (body, head, clipped) = if self.tab == Tab::Response {
            (
                &detail.resp_body_full,
                &detail.resp_head,
                detail.resp_truncated,
            )
        } else {
            (
                &detail.req_body_full,
                &detail.req_head,
                detail.req_truncated,
            )
        };
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.headers, false, "正文");
            ui.selectable_value(&mut self.headers, true, "消息头");
            if !self.headers {
                ui.checkbox(&mut self.wrap, "换行");
            }
            let (label, value) = if self.headers {
                ("复制消息头", head)
            } else {
                ("复制正文", body)
            };
            if ui
                .add_enabled(!value.is_empty(), egui::Button::new(label).small())
                .clicked()
            {
                ui.ctx().copy_text(value.clone());
            }
        });
        ui.separator();
        if self.headers {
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
            self.body(ui, detail.id, detail.updated, body, clipped);
        }
        action
    }

    fn body(&mut self, ui: &mut Ui, id: u64, revision: u64, body: &str, clipped: bool) {
        let source = (id, self.tab, revision);
        let new_source = self.source != Some(source);
        let new_session = self
            .source
            .is_none_or(|(old_id, tab, _)| (old_id, tab) != (id, self.tab));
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
        let area = if self.wrap {
            ScrollArea::vertical()
        } else {
            ScrollArea::both()
        };
        area.id_salt(("body-view", id, self.tab, self.page))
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
        let mut inspector = Inspector {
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
