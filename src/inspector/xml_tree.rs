//! Local XML inspector.
use super::{parameters::headers, payload, Detail, Tab};
use crate::store::DISPLAY_CAP;
use anyhow::{bail, ensure, Context, Result};
use egui::{Color32, Label, RichText, ScrollArea, TextEdit, Ui};
use xml::{
    common::Position,
    namespace::Namespace,
    reader::{ParserConfig2, XmlEvent},
    Encoding,
};

const MAX_ROWS: usize = 8192;
const MAX_DEPTH: usize = 64;

pub(super) fn supports(head: &str, body: &str) -> bool {
    let mime = headers(head, "content-type")
        .next()
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(
        mime.as_str(),
        "text/html" | "application/xhtml+xml" | "text/css"
    ) {
        return false;
    }
    let sample = body[..body.floor_char_boundary(body.len().min(1024))]
        .trim_start_matches('\u{feff}')
        .trim_start();
    let declaration = sample
        .strip_prefix("<?xml")
        .is_some_and(|s| s.starts_with(char::is_whitespace));
    let mut prefix = sample;
    loop {
        let end = if prefix.starts_with("<?") {
            "?>"
        } else if prefix.starts_with("<!--") {
            "-->"
        } else {
            break;
        };
        let Some((_, rest)) = prefix.split_once(end) else {
            break;
        };
        prefix = rest.trim_start();
    }
    let xml = matches!(mime.as_str(), "application/xml" | "text/xml") || mime.ends_with("+xml");
    let Some(tag) = prefix.strip_prefix('<') else {
        return xml || declaration;
    };
    let tag = tag
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | '>'))
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(tag.as_str(), "html" | "body" | "head")
        || tag.ends_with(":html")
        || prefix
            .get(..14)
            .is_some_and(|s| s.eq_ignore_ascii_case("<!doctype html"))
    {
        return false;
    }
    xml || declaration
        || matches!(
            tag.as_str(),
            "feed" | "rss" | "svg" | "root" | "atom:feed" | "envelope"
        )
        || tag.ends_with(":envelope")
}
struct Node {
    depth: usize,
    line: u64,
    name: String,
    value: Option<String>,
}
impl Node {
    fn label(&self) -> String {
        let Some(value) = &self.value else {
            return format!("<{}>", self.name);
        };
        let end = value.floor_char_boundary(1024.min(value.len()));
        let suffix = if end == value.len() { "" } else { "…" };
        format!("{}  {:?}{suffix}", self.name, &value[..end])
    }
}

#[derive(Default)]
struct Tree {
    nodes: Vec<Node>,
    size: usize,
    source: String,
}
impl Tree {
    fn push(&mut self, depth: usize, line: u64, name: String, value: Option<String>) -> Result<()> {
        self.size += name.len() + value.as_ref().map_or(0, String::len);
        ensure!(
            self.nodes.len() < MAX_ROWS && self.size <= DISPLAY_CAP,
            "XML 树超过 8192 个节点或 2 MiB，切换到「正文」查看。"
        );
        self.nodes.push(Node {
            depth,
            line,
            name,
            value,
        });
        Ok(())
    }
    fn branch(&self, index: usize) -> bool {
        self.nodes
            .get(index + 1)
            .is_some_and(|next| next.depth > self.nodes[index].depth)
    }
    fn path(&self, index: usize) -> String {
        let mut parents = Vec::new();
        let mut depth = self.nodes[index].depth + 1;
        for node in self.nodes[..=index].iter().rev() {
            if node.depth < depth {
                parents.push(node.name.as_str());
                depth = node.depth;
                if depth == 0 {
                    break;
                }
            }
        }
        parents.reverse();
        format!("/{}", parents.join("/"))
    }
    fn visible(&self, folded: &[bool], query: &str) -> Vec<usize> {
        let mut out = Vec::new();
        if query.is_empty() {
            let mut cutoff = usize::MAX;
            for (i, node) in self.nodes.iter().enumerate() {
                if node.depth <= cutoff {
                    out.push(i);
                    cutoff = if folded[i] { node.depth } else { usize::MAX };
                }
            }
        } else {
            // Each matching descendant makes its ancestor chain visible.
            // The saved folded state is left alone until search is cleared.
            let mut parent = 0;
            let query = query.to_lowercase();
            for (i, node) in self.nodes.iter().enumerate().rev() {
                if node.depth < parent
                    || node.name.to_lowercase().contains(&query)
                    || node
                        .value
                        .as_ref()
                        .is_some_and(|v| v.to_lowercase().contains(&query))
                {
                    out.push(i);
                    parent = node.depth;
                }
            }
            out.reverse();
        }
        out
    }
}

// Skip literals that can contain markup-looking text. DTDs are rejected
// before any XML reader processes them, including external identifiers.
fn no_dtd(mut text: &str) -> Result<()> {
    while let Some((_, after)) = text.split_once('<') {
        let end = if after.starts_with("!--") {
            "-->"
        } else if after.starts_with("![CDATA[") {
            "]]>"
        } else if after.starts_with('?') {
            "?>"
        } else if after.starts_with("!DOCTYPE") || after.starts_with("!ENTITY") {
            bail!("含 DTD 或实体声明的 XML 不进行树解析。")
        } else {
            text = after;
            continue;
        };
        text = after
            .split_once(end)
            .context("XML 声明、注释或 CDATA 不完整")?
            .1;
    }
    Ok(())
}

fn parse(data: &[u8]) -> Result<Tree> {
    ensure!(data.len() <= DISPLAY_CAP, "XML 正文超过 2 MiB");
    let text = std::str::from_utf8(data)
        .context("XML 树只支持 UTF-8 文本")?
        .trim_start_matches('\u{feff}');
    ensure!(!text.trim().is_empty(), "暂无 XML 正文");
    no_dtd(text)?;
    let mut parser = ParserConfig2::new()
        .override_encoding(Some(Encoding::Utf8))
        .ignore_comments(false)
        .allow_multiple_root_elements(false)
        .max_entity_expansion_depth(1)
        .max_entity_expansion_length(4096)
        .max_name_length(1024)
        .max_attributes(128)
        .max_attribute_length(64 * 1024)
        .max_data_length(DISPLAY_CAP)
        .create_reader(text.as_bytes());
    let mut tree = Tree::default();
    let mut scopes: Vec<(Namespace, bool)> = Vec::new();
    let mut namespace_bytes = 0;
    loop {
        let event = parser.next().map_err(|e| {
            let p = e.position();
            anyhow::anyhow!("第 {} 行 · 第 {} 列  {}", p.row + 1, p.column + 1, e.msg())
        })?;
        let line = parser.position().row + 1;
        let depth = scopes.len();
        let mut preserve = scopes.last().is_some_and(|(_, keep)| *keep);
        match event {
            XmlEvent::StartDocument { .. } => {}
            XmlEvent::EndDocument => break,
            XmlEvent::StartElement {
                name,
                attributes,
                namespace,
            } => {
                ensure!(depth < MAX_DEPTH, "XML 超过 {MAX_DEPTH} 层，停止解析。");
                tree.push(depth, line, name.borrow().to_repr(), None)?;
                // xml-rs provides all in-scope declarations. Only show those
                // introduced or rebound here, and limit cumulative copying.
                ensure!(namespace.0.len() <= 128, "XML 命名空间过多");
                for (prefix, uri) in &namespace {
                    namespace_bytes += prefix.len() + uri.len();
                    ensure!(namespace_bytes <= 16 * 1024 * 1024, "XML 命名空间引用过多");
                    let previous = scopes
                        .last()
                        .and_then(|(outer, _)| outer.get(prefix))
                        .unwrap_or("");
                    if matches!(prefix, "xml" | "xmlns") || uri == previous {
                        continue;
                    }
                    let name = if prefix.is_empty() {
                        "@xmlns".into()
                    } else {
                        format!("@xmlns:{prefix}")
                    };
                    tree.push(depth + 1, line, name, Some(uri.into()))?;
                }
                for a in attributes {
                    let name = a.name.borrow().to_repr();
                    if name == "xml:space" {
                        preserve = a.value == "preserve";
                    }
                    tree.push(depth + 1, line, format!("@{name}"), Some(a.value))?;
                }
                scopes.push((namespace, preserve));
            }
            XmlEvent::EndElement { .. } => {
                scopes.pop().context("XML 元素不匹配")?;
            }
            XmlEvent::Characters(s) => tree.push(depth, line, "文本".into(), Some(s))?,
            XmlEvent::Whitespace(s)
                if preserve || (depth > 0 && !s.contains(['\r', '\n', '\t'])) =>
            {
                tree.push(depth, line, "空白".into(), Some(s))?
            }
            XmlEvent::Whitespace(_) => {}
            XmlEvent::CData(s) => tree.push(depth, line, "CDATA".into(), Some(s))?,
            XmlEvent::Comment(s) => tree.push(depth, line, "注释".into(), Some(s))?,
            XmlEvent::ProcessingInstruction { name, data } => tree.push(
                depth,
                line,
                format!("?{name}"),
                Some(data.unwrap_or_default()),
            )?,
        }
    }
    tree.source = text.to_owned();
    Ok(tree)
}

fn read(detail: &Detail, tab: Tab) -> Result<Tree> {
    let (head, data, clipped, decoded) = if tab == Tab::Response {
        ensure!(detail.finished, "等待响应接收完成…");
        let raw = detail
            .raw_response
            .as_ref()
            .context("没有原始响应字节。旧会话可能只含文本预览。")?;
        (
            &detail.resp_head,
            &raw.bytes,
            detail.resp_truncated,
            raw.har_decoded,
        )
    } else {
        (
            &detail.req_head,
            &detail.raw_request,
            detail.req_truncated,
            false,
        )
    };
    ensure!(
        !clipped,
        "XML 正文已截断，无法构建完整的树。请在「正文」查看已保留部分。"
    );
    let bytes = payload::decode(head, data, decoded).map_err(anyhow::Error::msg)?;
    parse(&bytes)
}

#[derive(Default)]
pub(super) struct Viewer {
    key: Option<(u64, u64, Tab)>,
    content: Option<Result<Tree>>,
    folded: Vec<bool>,
    visible: Vec<usize>,
    query: String,
}

impl Viewer {
    pub(super) fn show(&mut self, ui: &mut Ui, detail: &Detail, tab: Tab) {
        let key = (detail.id, detail.updated, tab);
        let changed = self.key != Some(key);
        if changed {
            if self
                .key
                .is_none_or(|(id, _, side)| id != detail.id || side != tab)
            {
                self.query.clear();
            }
            self.key = Some(key);
            self.content = Some(read(detail, tab));
        }
        let tree = match &self.content {
            Some(Ok(t)) => t,
            Some(Err(e)) => {
                ui.weak(e.to_string());
                return;
            }
            None => return,
        };
        if changed {
            self.folded = vec![false; tree.nodes.len()];
        }
        let mut refresh = changed;
        ui.horizontal_wrapped(|ui| {
            refresh |= ui
                .add(
                    TextEdit::singleline(&mut self.query)
                        .hint_text("查找名称、属性或文本")
                        .desired_width(160.)
                        .char_limit(128),
                )
                .changed();
            if self.query.is_empty() {
                for (fold, title) in [(false, "展开全部"), (true, "折叠全部")] {
                    if ui.small_button(title).clicked() {
                        self.folded.fill(fold);
                        refresh = true;
                    }
                }
            } else if ui.small_button("清除").clicked() {
                self.query.clear();
                refresh = true;
            }
            if ui.small_button("复制 XML").clicked() {
                ui.ctx().copy_text(tree.source.clone());
            }
        });
        if refresh {
            self.visible = tree.visible(&self.folded, &self.query);
        }
        if self.visible.is_empty() {
            ui.weak("没有匹配的节点");
            return;
        }
        ui.weak(format!(
            "显示 {} / {} 个节点 · 右键复制路径或完整值",
            self.visible.len(),
            tree.nodes.len()
        ));
        let height = ui
            .spacing()
            .interact_size
            .y
            .max(ui.text_style_height(&egui::TextStyle::Monospace));
        let mut scroll = ScrollArea::both()
            .id_salt(("xml_tree", detail.id, tab))
            .auto_shrink([false, false]);
        if refresh {
            scroll = scroll
                .vertical_scroll_offset(0.)
                .horizontal_scroll_offset(0.);
        }
        let mut toggle = false;
        scroll.show_rows(ui, height, self.visible.len(), |ui, range| {
            for ix in range {
                let index = self.visible[ix];
                let node = &tree.nodes[index];
                ui.horizontal(|ui| {
                    ui.set_height(height);
                    ui.add(
                        Label::new(
                            RichText::new(format!("{:>4}", node.line))
                                .monospace()
                                .color(super::MUTED),
                        )
                        .extend(),
                    )
                    .on_hover_text("XML 原文行号");
                    ui.add_space(node.depth as f32 * 15.);
                    if tree.branch(index) && self.query.is_empty() {
                        let marker = if self.folded[index] { "+" } else { "−" };
                        if ui
                            .add_sized([18., height], egui::Button::new(marker).frame(false))
                            .clicked()
                        {
                            self.folded[index] = !self.folded[index];
                            toggle = true;
                        }
                    } else {
                        ui.add_space(18.);
                    }
                    let mut label = RichText::new(node.label()).monospace();
                    if node.value.is_none() {
                        label = label.color(super::TEAL);
                    } else if node.name.starts_with('@') {
                        label = label.color(Color32::from_rgb(120, 184, 255));
                    }
                    ui.add(Label::new(label).extend().selectable(true))
                        .context_menu(|ui| {
                            if ui.button("复制节点路径").clicked() {
                                ui.ctx().copy_text(tree.path(index));
                                ui.close_menu();
                            }
                            if let Some(value) = &node.value {
                                if ui.button("复制完整值").clicked() {
                                    ui.ctx().copy_text(value.clone());
                                    ui.close_menu();
                                }
                            } else if ui.button("复制元素名").clicked() {
                                ui.ctx().copy_text(node.name.clone());
                                ui.close_menu();
                            }
                        });
                });
            }
        });
        if toggle {
            self.visible = tree.visible(&self.folded, &self.query);
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{tests::sample, RawResponse, Store};
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    #[test]
    fn sniffs_xml_declarations_and_mime_without_intercepting_html() {
        for mime in [
            "application/xml",
            "text/xml; charset=UTF-8",
            "application/soap+xml",
            "image/svg+xml",
        ] {
            assert!(supports(
                &format!("HTTP/1.1 200 OK\nContent-Type: {mime}"),
                ""
            ));
        }
        for markup in [
            "<s:Envelope/>",
            "<!-- xml -->\n<rss/>",
            "\u{feff}<?xml version='1.0'?><a/>",
        ] {
            assert!(supports("", markup));
        }
        for markup in [
            "<html>",
            "<!DoCtYpE HTML>",
            "<!--a-->\n<HTML/>",
            "<?xml version='1.0'?><html xmlns='urn:x'/>",
            "<div>test</div>",
            "{\"html\":true}",
        ] {
            assert!(!supports("", markup));
        }
        assert!(!supports("HTTP/1.1 200\nContent-Type: text/html", "<svg/>"));
        assert!(!supports(
            "HTTP/1.1 200\nContent-Type: application/xhtml+xml",
            "<feed/>"
        ));
    }

    #[test]
    fn shows_only_changed_namespaces_and_preserves_mixed_content_order() {
        let text = r#"<?xml version="1.0"?>
<r xmlns="urn:1" xmlns:x="urn:2">
  <x:a x:id="name &amp; value">你好<![CDATA[<x/>]]>tail</x:a>
  <x:b xmlns:x="urn:3"><x:c /></x:b>
  <s xml:space="preserve">
  </s>
</r>"#;
        let tree = parse(text.as_bytes()).unwrap();
        let values = |name: &str| {
            tree.nodes
                .iter()
                .filter(|n| n.name == name)
                .filter_map(|n| n.value.as_deref())
                .collect::<Vec<_>>()
        };
        assert_eq!(values("@xmlns"), ["urn:1"]);
        assert_eq!(values("@xmlns:x"), ["urn:2", "urn:3"]);
        assert_eq!(values("@x:id"), ["name & value"]);
        assert_eq!(values("文本"), ["你好", "tail"]);
        assert_eq!(values("CDATA"), ["<x/>"]);
        assert_eq!(values("空白"), ["\n  "]);
        let i = tree.nodes.iter().position(|n| n.name == "@x:id").unwrap();
        assert_eq!(tree.path(i), "/r/x:a/@x:id");
        assert_eq!(tree.nodes[i].line, 3);
        let folded = vec![true; tree.nodes.len()];
        assert_eq!(tree.visible(&folded, ""), [0]);
        let matched = tree.visible(&folded, "VALUE");
        assert_eq!(matched.len(), 3);
        assert_eq!(matched[0], 0);
        assert_eq!(matched[2], i);
    }

    #[test]
    fn rejects_dtd_and_limits_without_confusing_comments_or_cdata() {
        for source in [
            "<!DOCTYPE r SYSTEM 'file:///missing'><r/>",
            "<!-- comment -->\n<!DOCTYPE r [<!ENTITY x 'a'>]><r>&x;</r>",
            "<r/> <s/>",
            "<r>",
            "<r><f:x/></r>",
        ] {
            assert!(parse(source.as_bytes()).is_err(), "{source}");
        }
        let literal = b"<r><!-- <!DOCTYPE a> --><![CDATA[<!DOCTYPE html>]]></r>";
        assert!(parse(literal).is_ok());
        let deep = format!("{}{}", "<x>".repeat(65), "</x>".repeat(65));
        assert!(parse(deep.as_bytes()).is_err());
        let large = format!("<r>{}</r>", "<x/>".repeat(MAX_ROWS));
        assert!(parse(large.as_bytes()).is_err());
        assert!(parse(&vec![b' '; DISPLAY_CAP + 1]).is_err());
    }

    #[test]
    fn compressed_request_and_decoded_response_render_in_separate_views() {
        let store = Store::new();
        let mut s = sample("POST", "local.test", "/xml", "http://local.test/xml");
        s.req_headers = vec![
            ("Content-Type".into(), "application/xml".into()),
            ("Content-Encoding".into(), "gzip".into()),
        ];
        s.resp_headers = s.req_headers.clone();
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(b"<request k='x'/>").unwrap();
        s.req_body = gzip.finish().unwrap();
        s.capture.raw_response = Some(RawResponse {
            har_decoded: true,
            bytes: b"<response/>".to_vec(),
        });
        s.duration = Some(std::time::Duration::ZERO);
        let id = store.begin(s).unwrap();
        let mut detail = store.detail(id).unwrap();
        let mut viewer = Viewer::default();
        let ctx = egui::Context::default();
        for (side, expected) in [(Tab::Request, "request"), (Tab::Response, "response")] {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| viewer.show(ui, &detail, side));
            });
            let t = viewer.content.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(t.nodes[0].name, expected);
        }
        detail.resp_truncated = true;
        assert!(read(&detail, Tab::Response).is_err());
    }
}
