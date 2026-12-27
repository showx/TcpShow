mod multipart;
use egui::{Color32, Label, RichText, TextEdit, Ui};
use egui_extras::{Column, TableBuilder};

use super::{Tab, View, MUTED, TEAL};
use crate::store::{Detail, DISPLAY_CAP};

const MAX_FIELDS: usize = 4096;
const CELL_BYTES: usize = 512;

#[derive(Default)]
pub(super) struct Fields {
    source: Option<(u64, u64, Tab, View)>,
    list: List,
    search: String,
    visible: Vec<usize>,
}

#[derive(Default)]
struct List {
    rows: Vec<Field>,
    note: String,
}

struct Field {
    source: &'static str,
    name: String,
    value: Option<String>,
    attributes: String,
}

impl Fields {
    pub(super) fn show(&mut self, ui: &mut Ui, detail: &Detail, tab: Tab, view: View) {
        let source = (detail.id, detail.updated, tab, view);
        let changed = self.source != Some(source);
        let params = view == View::Parameters;
        let response = tab == Tab::Response;
        if changed {
            if self
                .source
                .is_some_and(|(_, _, t, v)| (t, v) != (tab, view))
            {
                self.search.clear();
            }
            self.list = if params {
                let mut fields = List::parameters(
                    &detail.url,
                    &detail.req_head,
                    &detail.req_body_full,
                    detail.req_truncated,
                );
                multipart::append(&mut fields, &detail.req_head, &detail.raw_request);
                fields
            } else if response {
                List::cookies(&detail.resp_head, true)
            } else {
                List::cookies(&detail.req_head, false)
            };
            self.source = Some(source);
        }
        if !self.list.note.is_empty() {
            ui.colored_label(Color32::LIGHT_YELLOW, &self.list.note);
        }
        if self.list.rows.is_empty() {
            ui.weak(if params {
                "没有 URL 查询参数或表单字段"
            } else if response {
                "没有 Set-Cookie 响应头"
            } else {
                "没有 Cookie 请求头"
            });
            return;
        }
        ui.horizontal_wrapped(|ui| {
            let edit = ui.add(
                TextEdit::singleline(&mut self.search)
                    .hint_text("筛选名称")
                    .desired_width(106.0)
                    .char_limit(128),
            );
            if changed || edit.changed() {
                let needle = self.search.to_ascii_lowercase();
                self.visible.clear();
                self.visible
                    .extend(self.list.rows.iter().enumerate().filter_map(|(i, field)| {
                        (needle.is_empty() || field.name.to_ascii_lowercase().contains(&needle))
                            .then_some(i)
                    }));
            }
            ui.weak(format!(
                "{} / {} 项",
                self.visible.len(),
                self.list.rows.len()
            ));
            ui.weak("右键复制完整值");
        });
        let width = ui.available_width();
        let mut table = TableBuilder::new(ui)
            .id_salt(("inspector-fields", detail.id, tab, view))
            .striped(true)
            .auto_shrink([false, false])
            .min_scrolled_height(36.0);
        if params {
            table = table.column(Column::exact(38.0));
        }
        table = table
            .column(Column::exact((width * 0.30).clamp(78.0, 240.0)))
            .column(Column::remainder().clip(true));
        if response {
            table = table.column(Column::remainder().clip(true));
        }
        table
            .header(23.0, |mut row| {
                if params {
                    row.col(|ui| {
                        ui.strong("来源");
                    });
                }
                row.col(|ui| {
                    ui.strong("名称");
                });
                row.col(|ui| {
                    ui.strong("值");
                });
                if response {
                    row.col(|ui| {
                        ui.strong("属性");
                    });
                }
            })
            .body(|body| {
                body.rows(24.0, self.visible.len(), |mut row| {
                    let field = &self.list.rows[self.visible[row.index()]];
                    if params {
                        row.col(|ui| {
                            ui.colored_label(MUTED, field.source);
                        });
                    }
                    row.col(|ui| cell(ui, &field.name, TEAL));
                    row.col(|ui| {
                        if let Some(value) = &field.value {
                            cell(ui, value, ui.visuals().text_color());
                        } else {
                            ui.weak("无等号");
                        }
                    });
                    if response {
                        row.col(|ui| cell(ui, &field.attributes, MUTED));
                    }
                });
            });
    }
}

fn cell(ui: &mut Ui, value: &str, color: Color32) {
    // Limit both layout and the automatic hover tooltip, but copy the full value.
    let end = value.floor_char_boundary(CELL_BYTES);
    let mut text = String::new();
    for c in value[..end].chars() {
        if c.is_control() {
            text.extend(c.escape_default());
        } else {
            text.push(c);
        }
    }
    if end < value.len() {
        text.push('…');
    }
    if text.is_empty() {
        text.push_str("（空）");
    }
    ui.add(
        Label::new(RichText::new(text).monospace().color(color))
            .truncate()
            .selectable(true),
    )
    .context_menu(|ui| {
        if ui.button("复制完整值").clicked() {
            ui.ctx().copy_text(value.to_owned());
            ui.close_menu();
        }
    });
}

pub(super) fn headers<'a>(head: &'a str, wanted: &'static str) -> impl Iterator<Item = &'a str> {
    head.lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(move |line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(wanted).then(|| value.trim())
        })
}

impl List {
    fn parameters(url: &str, head: &str, body: &str, truncated: bool) -> Self {
        let mut list = Self::default();
        let url = url.split('#').next().unwrap_or_default();
        if let Some((_, query)) = url.split_once('?') {
            list.add_encoded("URL", query);
        }
        if headers(head, "content-type").any(|value| {
            value.split(';').next().is_some_and(|mime| {
                mime.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            })
        }) {
            if body.starts_with("[binary]\n") {
                list.note.push_str("表单仅有二进制预览，无法解析。");
            } else {
                list.add_encoded("表单", body);
                if truncated || body.len() >= DISPLAY_CAP {
                    list.note.push_str(&format!(
                        "仅解析已保留的 {} 字节表单预览，末项可能不完整。",
                        body.len()
                    ));
                }
            }
        }
        list
    }

    fn add_encoded(&mut self, source: &'static str, input: &str) {
        for (i, segment) in input.split('&').filter(|s| !s.is_empty()).enumerate() {
            if i == MAX_FIELDS {
                self.note
                    .push_str(&format!("{source} 仅显示前 {MAX_FIELDS} 项。"));
                break;
            }
            let Some((name, value)) = form_urlencoded::parse(segment.as_bytes()).next() else {
                continue;
            };
            self.rows.push(Field {
                source,
                name: name.into_owned(),
                value: segment.contains('=').then(|| value.into_owned()),
                attributes: String::new(),
            });
        }
    }

    fn cookies(head: &str, response: bool) -> Self {
        let mut list = Self::default();
        let name = if response { "set-cookie" } else { "cookie" };
        for value in headers(head, name) {
            // Set-Cookie is one cookie per header. Its Expires attribute may contain commas.
            let (pairs, attributes) = if response {
                value.split_once(';').unwrap_or((value, ""))
            } else {
                (value, "")
            };
            for pair in pairs.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if list.rows.len() == MAX_FIELDS {
                    list.note = format!("Cookie 仅显示前 {MAX_FIELDS} 项。");
                    return list;
                }
                let (name, value) = pair
                    .split_once('=')
                    .map_or((pair, None), |(k, v)| (k.trim(), Some(v.trim().to_owned())));
                list.rows.push(Field {
                    source: "Cookie",
                    name: name.to_owned(),
                    value,
                    attributes: attributes.trim().to_owned(),
                });
            }
        }
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORM: &str =
        "POST / HTTP/1.1\ncOnTent-Type: Application/X-WWW-Form-Urlencoded; charset=UTF-8\n";

    #[test]
    fn query_and_form_decode_once_preserving_repetitions_flags_and_empty_values() {
        let list = List::parameters(
            "https://a/?q=a+b&q=%2B&flag&x=#?ignored",
            FORM,
            "q=%E4%B8%AD%26%3D&=1&k=%2520",
            true,
        );
        let rows: Vec<_> = list
            .rows
            .iter()
            .map(|r| (r.source, r.name.as_str(), r.value.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("URL", "q", Some("a b")),
                ("URL", "q", Some("+")),
                ("URL", "flag", None),
                ("URL", "x", Some("")),
                ("表单", "q", Some("中&=")),
                ("表单", "", Some("1")),
                ("表单", "k", Some("%20")),
            ]
        );
        assert!(list.note.contains("末项"));
    }

    #[test]
    fn form_limit_is_independent_of_url_and_does_not_parse_unrelated_bodies() {
        let body = "k=1&".repeat(MAX_FIELDS + 1);
        let list = List::parameters("/?a=1", FORM, &body, false);
        assert_eq!(list.rows.len(), MAX_FIELDS + 1);
        assert!(list.note.contains("表单"));
        assert!(List::parameters("/", "POST / HTTP/1.1\n", &body, false)
            .rows
            .is_empty());
        assert!(List::parameters("/", FORM, "[binary]\n00", false)
            .rows
            .is_empty());
    }

    #[test]
    fn cookie_values_are_not_form_decoded_and_attributes_keep_dates() {
        let req = List::cookies(
            "GET / HTTP/1.1\nCookie: a=x+y%20==; a=\ncookie: b=3\n",
            false,
        );
        assert_eq!(req.rows.len(), 3);
        assert_eq!(req.rows[0].value.as_deref(), Some("x+y%20=="));
        assert_eq!(req.rows[1].value.as_deref(), Some(""));
        let resp = List::cookies("HTTP/2.0 200\nSet-Cookie: sid=123; Expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly\nset-cookie: sid=456; Secure\n\nSet-Cookie: ignored\n", true);
        assert_eq!(resp.rows.len(), 2);
        assert_eq!(
            resp.rows[0].attributes,
            "Expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly"
        );
        assert_eq!(resp.rows[1].attributes, "Secure");
    }
}
