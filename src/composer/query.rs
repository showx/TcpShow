use egui::{Button, RichText, ScrollArea, TextEdit, Ui};
use reqwest::Url;

#[derive(Default)]
pub(super) struct QueryEditor {
    source: Option<String>,
    parts: Option<Parts>,
}

struct Parts {
    base: String,
    fragment: String,
    rows: Vec<Row>,
}

struct Row {
    key: String,
    value: String,
    wire_key: String,
    wire_value: Option<String>,
}

// Editing a component encodes its literal text. Keep placeholders readable
// until the selected environment supplies their values at send time.
fn encode_component(mut input: &str) -> String {
    let mut output = String::new();
    while let Some((text, tail)) = input.split_once("{{") {
        output.extend(form_urlencoded::byte_serialize(text.as_bytes()));
        output.push_str("{{");
        let Some((key, rest)) = tail.split_once("}}") else {
            input = tail;
            break;
        };
        output.push_str(key.trim());
        output.push_str("}}");
        input = rest;
    }
    output.extend(form_urlencoded::byte_serialize(input.as_bytes()));
    output
}

impl Row {
    fn parse(segment: &str) -> Self {
        let (wire_key, wire_value) = match segment.split_once('=') {
            Some((key, value)) => (key, Some(value.to_owned())),
            None => (segment, None),
        };
        let (key, value) = form_urlencoded::parse(segment.as_bytes())
            .next()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .unwrap_or_default();
        Self {
            key,
            value,
            wire_key: wire_key.into(),
            wire_value,
        }
    }

    fn encode_key(&mut self) {
        self.wire_key = encode_component(&self.key);
    }

    fn encode_value(&mut self) {
        self.wire_value = Some(encode_component(&self.value));
    }
}

impl Parts {
    fn parse(input: &str) -> Option<Self> {
        if input.chars().any(|ch| ch.is_ascii_control() || ch == '\\') || input.trim() != input {
            return None;
        }
        if !input.starts_with("{{") {
            let (scheme, rest) = input.split_once("://")?;
            if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                || rest.starts_with(['/', '?', '#'])
            {
                return None;
            }
            if !input.contains("{{") {
                Url::parse(input).ok()?.host()?;
            }
        }
        let (before_fragment, fragment) =
            input.find('#').map_or((input, ""), |at| input.split_at(at));
        let (base, query) = before_fragment
            .split_once('?')
            .unwrap_or((before_fragment, ""));
        let rows = if query.is_empty() {
            Vec::new()
        } else {
            query.split('&').map(Row::parse).collect()
        };
        Some(Self {
            base: base.into(),
            fragment: fragment.into(),
            rows,
        })
    }

    fn to_url(&self) -> String {
        let mut url = self.base.clone();
        for (i, row) in self.rows.iter().enumerate() {
            url.push(if i == 0 { '?' } else { '&' });
            url.push_str(&row.wire_key);
            if let Some(value) = &row.wire_value {
                url.push('=');
                url.push_str(value);
            }
        }
        url.push_str(&self.fragment);
        url
    }
}

impl QueryEditor {
    pub(super) fn show(&mut self, ui: &mut Ui, url: &mut String) {
        if self.source.as_deref() != Some(url.as_str()) {
            self.parts = Parts::parse(url);
            self.source = Some(url.clone());
        }
        let Some(parts) = &mut self.parts else {
            ui.weak("输入完整的 HTTP 或 HTTPS 地址后可编辑参数。");
            return;
        };
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.weak(format!("{} 个参数", parts.rows.len()));
            if ui.small_button("添加参数").clicked() {
                parts.rows.push(Row::parse("="));
                changed = true;
            }
        });
        ui.add_space(4.0);
        let mut removed = None;
        ScrollArea::vertical()
            .id_salt("request_query_rows")
            .auto_shrink([false, false])
            .show_rows(
                ui,
                ui.spacing().interact_size.y + 5.0,
                parts.rows.len(),
                |ui, range| {
                    for i in range {
                        let row = &mut parts.rows[i];
                        ui.push_id(i, |ui| {
                            ui.horizontal(|ui| {
                                let width = ((ui.available_width()
                                    - 34.0
                                    - 2.0 * ui.spacing().item_spacing.x)
                                    / 2.0)
                                    .max(16.0);
                                if ui
                                    .add_sized(
                                        [width, 24.0],
                                        TextEdit::singleline(&mut row.key).hint_text("参数名"),
                                    )
                                    .changed()
                                {
                                    row.encode_key();
                                    changed = true;
                                }
                                if ui
                                    .add_sized(
                                        [width, 24.0],
                                        TextEdit::singleline(&mut row.value).hint_text("值"),
                                    )
                                    .changed()
                                {
                                    row.encode_value();
                                    changed = true;
                                }
                                if ui
                                    .add(Button::new(RichText::new("×").size(17.0)).frame(false))
                                    .on_hover_text("移除参数")
                                    .clicked()
                                {
                                    removed = Some(i);
                                }
                            })
                        });
                    }
                },
            );
        if let Some(i) = removed {
            parts.rows.remove(i);
            changed = true;
        }
        if changed {
            *url = parts.to_url();
            self.source = Some(url.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parameters_are_not_encoded_until_send() {
        let mut parts = Parts::parse("{{baseUrl}}/search?q={{term}}&a=%2F").unwrap();
        parts.rows[0].key = "foo {{key}}".into();
        parts.rows[0].value = "a+b & {{ term }}!".into();
        parts.rows[0].encode_key();
        parts.rows[0].encode_value();
        assert_eq!(
            parts.to_url(),
            "{{baseUrl}}/search?foo+{{key}}=a%2Bb+%26+{{term}}%21&a=%2F"
        );
        assert!(Parts::parse("https://{{host}}:{{port}}/?a={{b}}").is_some());
    }

    #[test]
    fn changing_one_component_preserves_other_wire_bytes() {
        let input = "HTTPS://ExAmple.test:443/a%2fb?tag=a%20b&tag=a+b&flag&raw=%FF&&escaped%2fkey=a%3Db#f?x";
        let mut parts = Parts::parse(input).unwrap();
        assert_eq!(parts.to_url(), input);
        assert_eq!(parts.rows[0].value, "a b");
        assert_eq!(parts.rows[1].value, "a b");
        parts.rows[1].value = "一 + &=/".into();
        parts.rows[1].encode_value();
        assert_eq!(parts.to_url(), "HTTPS://ExAmple.test:443/a%2fb?tag=a%20b&tag=%E4%B8%80+%2B+%26%3D%2F&flag&raw=%FF&&escaped%2fkey=a%3Db#f?x");
        parts.rows[5].key = "a & b".into();
        parts.rows[5].encode_key();
        assert!(parts.to_url().ends_with("&a+%26+b=a%3Db#f?x"));
        parts.rows.clear();
        assert_eq!(parts.to_url(), "HTTPS://ExAmple.test:443/a%2fb#f?x");
    }

    #[test]
    fn incomplete_urls_do_not_become_editable() {
        for input in [
            "",
            "/relative?a=b",
            "http://?a=b",
            "http:localhost?a=b",
            "http:///path?a=b",
            "file:///tmp/x",
            "https://bad port/x",
            "https://a.test:invalid?q",
        ] {
            assert!(Parts::parse(input).is_none(), "{input}");
        }
    }
}
