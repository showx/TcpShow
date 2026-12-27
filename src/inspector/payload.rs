//! HTTP entity views work on saved octets, never on formatted JSON or a hex string.
use super::{parameters::headers, Body, Detail, Tab, View, MUTED, TEAL};
use crate::grpc::{descriptors, Preview};
use egui::{ScrollArea, Ui};
use std::borrow::Cow;
use std::fmt::Write;

fn declared_type(head: &str) -> Option<&str> {
    headers(head, "content-type")
        .next()?
        .split(';')
        .skip(1)
        .find_map(|field| {
            let (name, value) = field.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("messageType")
                .then(|| value.trim().trim_matches('"').trim_start_matches('.'))
        })
        .filter(|name| !name.is_empty())
}

pub(super) fn decode<'a>(
    head: &str,
    raw: &'a [u8],
    har: bool,
) -> Result<Cow<'a, [u8]>, &'static str> {
    let mut data = Cow::Borrowed(raw);
    if har {
        return Ok(data);
    }
    let encodings = headers(head, "content-encoding")
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("identity"))
        .take(5)
        .collect::<Vec<_>>();
    if encodings.len() > 4 {
        return Err("压缩层数过多");
    }
    for encoding in encodings.into_iter().rev() {
        let bytes = crate::store::decode_one(encoding, &data)
            .ok_or("无法解压正文，可能不完整或编码不受支持")?;
        if bytes.len() > crate::store::DISPLAY_CAP {
            return Err("解压后超过 2 MiB，无法完整解析");
        }
        data = Cow::Owned(bytes);
    }
    Ok(data)
}

fn hex_row(offset: usize, bytes: &[u8]) -> String {
    let mut text = format!("{offset:08X}  ");
    for i in 0..16 {
        if let Some(b) = bytes.get(i) {
            let _ = write!(text, "{b:02X} ");
        } else {
            text.push_str("   ");
        }
        if i == 7 {
            text.push(' ');
        }
    }
    text.push(' ');
    text.extend(bytes.iter().map(|&b| {
        if b.is_ascii_graphic() || b == 32 {
            char::from(b)
        } else {
            '.'
        }
    }));
    text
}

#[derive(Default)]
pub(super) struct Viewer {
    viewed: [Option<u64>; 2],
    key: Option<(u64, u64, Tab, u64)>,
    choices: [String; 2],
    session: Option<u64>,
    content: Option<Preview>,
    body: Body,
}

impl Viewer {
    // Only pick a default once headers arrive. Subsequent repaints and schema
    // reloads must respect a user's choice of body, headers or another viewer.
    pub(super) fn offer_protobuf(
        &mut self,
        id: u64,
        tab: Tab,
        head: &str,
        view: &mut View,
    ) -> bool {
        let Some(value) = headers(head, "content-type").next() else {
            return false;
        };
        let mime = value
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let declared = matches!(
            mime.as_str(),
            "application/x-protobuf"
                | "application/x-google-protobuf"
                | "application/protobuf"
                | "application/vnd.google.protobuf"
        ) || mime.ends_with("+protobuf");
        let seen = &mut self.viewed[(tab == Tab::Response) as usize];
        if seen.replace(id) != Some(id) && matches!(view, View::Body | View::Protobuf | View::Amf) {
            *view = if declared {
                View::Protobuf
            } else if super::amf::supports(head) {
                View::Amf
            } else {
                View::Body
            };
        }
        declared || mime == "application/octet-stream"
    }

    pub fn show(&mut self, ui: &mut Ui, d: &Detail, tab: Tab, view: View) {
        let response = tab == Tab::Response;
        let (data, head, truncated, har) = if response {
            let Some(raw) = &d.raw_response else {
                ui.weak(if d.finished {
                    "没有可用的响应字节。旧会话可能只含文本预览。"
                } else {
                    "等待响应接收完成…"
                });
                return;
            };
            (&raw.bytes, &d.resp_head, d.resp_truncated, raw.har_decoded)
        } else {
            (&d.raw_request, &d.req_head, d.req_truncated, false)
        };
        if data.is_empty() {
            ui.weak("暂无正文");
            return;
        }
        if truncated {
            ui.colored_label(
                egui::Color32::LIGHT_YELLOW,
                "仅保留部分正文，以下内容可能不完整。",
            );
        }
        if view == View::Hex {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("{} 字节", data.len()));
                if har {
                    ui.weak("HAR 中的内容字节");
                } else if let Some(encoding) = headers(head, "content-encoding").next() {
                    ui.weak(format!("保留编码 · {encoding}"));
                }
                if ui.small_button("复制 Base64").clicked() {
                    use base64::{engine::general_purpose::STANDARD, Engine};
                    ui.ctx().copy_text(STANDARD.encode(data));
                }
            });
            ScrollArea::both()
                .id_salt(("hex", d.id, tab))
                .auto_shrink([false, false])
                .show_rows(
                    ui,
                    ui.text_style_height(&egui::TextStyle::Monospace),
                    data.len().div_ceil(16),
                    |ui, range| {
                        for row in range {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(hex_row(
                                        row * 16,
                                        &data[row * 16..data.len().min(row * 16 + 16)],
                                    ))
                                    .monospace(),
                                )
                                .extend()
                                .selectable(true),
                            );
                        }
                    },
                );
            return;
        }
        let schemas = descriptors::Current::get(ui.ctx());
        if self.session != Some(d.id) {
            self.session = Some(d.id);
            self.choices = Default::default();
        }
        let declared = declared_type(head);
        let choice = &mut self.choices[response as usize];
        let before = choice.clone();
        ui.horizontal_wrapped(|ui| {
            descriptors::menu(ui);
            if schemas.active() {
                egui::ComboBox::from_id_salt(("message_type", tab))
                    .width(ui.available_width().clamp(135., 310.))
                    .truncate()
                    .selected_text(if choice.is_empty() {
                        "自动匹配"
                    } else {
                        choice.as_str()
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(choice, String::new(), "自动匹配");
                        for name in schemas.message_names() {
                            ui.selectable_value(choice, name.clone(), name);
                        }
                    });
            }
        });
        let name = if choice.is_empty() {
            declared
        } else {
            Some(choice.as_str())
        };
        let schema = name.and_then(|n| schemas.message(n));
        if let Some(s) = &schema {
            ui.colored_label(TEAL, s.full_name());
        } else if let Some(n) = name {
            ui.colored_label(MUTED, format!("未匹配 {n}，可导入定义或手动选择类型。"));
        } else {
            ui.weak("未指定 messageType，按字段编号显示。导入定义后可选择消息类型。");
        }
        let key = (d.id, d.updated, tab, schemas.revision);
        if self.key != Some(key) || before != *choice {
            self.key = Some(key);
            self.body.source = None;
            self.content = Some(match decode(head, data, har) {
                Ok(data) => crate::grpc::preview_protobuf(&data, schema),
                Err(error) => Preview {
                    kind: "Protobuf",
                    text: String::new(),
                    warning: Some(error.into()),
                },
            });
        }
        if let Some(p) = &self.content {
            ui.horizontal_wrapped(|ui| {
                ui.strong(p.kind);
                if !p.text.is_empty() && ui.small_button("复制解析结果").clicked() {
                    ui.ctx().copy_text(p.text.clone());
                }
            });
            if let Some(w) = &p.warning {
                ui.weak(w);
            }
            if !p.text.is_empty() {
                self.body
                    .show(ui, (d.id, tab, d.updated), &p.text, truncated);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn http_protobuf_uses_media_type_and_never_downloads_descriptors() {
        let head="HTTP/1.1 200 OK\nContent-Type: application/x-google-protobuf; desc=https://example.test/d; messageType=\".sample.Item\"\r\n\r\n";
        let mut viewer = Viewer::default();
        let mut view = View::Body;
        assert!(viewer.offer_protobuf(1, Tab::Response, head, &mut view));
        assert!(view == View::Protobuf);
        assert_eq!(declared_type(head), Some("sample.Item"));
        assert!(!viewer.offer_protobuf(
            1,
            Tab::Request,
            "POST / HTTP/1.1\ncontent-type: application/grpc+proto",
            &mut view
        ));
        assert!(crate::grpc::preview_protobuf(&[8, 42], None)
            .text
            .contains("42"));
        assert!(hex_row(16, &[0, 0x41]).ends_with(".A"));
    }
    #[test]
    fn protobuf_defaults_are_per_direction_and_do_not_override_manual_choices() {
        let mut viewer = Viewer::default();
        let mut view = View::Body;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/test+protobuf\r\n";
        assert!(!viewer.offer_protobuf(1, Tab::Response, "", &mut view));
        assert!(viewer.offer_protobuf(1, Tab::Response, head, &mut view));
        assert!(view == View::Protobuf);
        view = View::Body;
        viewer.offer_protobuf(1, Tab::Response, head, &mut view);
        assert!(view == View::Body);
        viewer.offer_protobuf(1, Tab::Request, head, &mut view);
        assert!(view == View::Protobuf);
        assert!(viewer.offer_protobuf(
            2,
            Tab::Request,
            "POST / HTTP/1.1\nContent-Type: application/octet-stream",
            &mut view
        ));
        assert!(view == View::Body);
        view = View::Validate;
        viewer.offer_protobuf(2, Tab::Response, head, &mut view);
        assert!(view == View::Validate);
    }
    #[test]
    fn raw_har_bytes_are_not_decoded_twice() {
        let head = "HTTP/1.1 200 OK\nContent-Encoding: gzip\n";
        assert!(decode(head, b"plain", false).is_err());
        assert_eq!(decode(head, b"plain", true).unwrap().as_ref(), b"plain");
    }
}
