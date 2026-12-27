//! Local validation with line-linked diagnostics. No captured source or URL is
//! submitted to a remote service.
mod feed;
mod nu;
use super::{parameters::headers, payload, Detail};
use egui::{Color32, RichText, ScrollArea, Ui};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use xml::common::Position;
use xml::reader::{ParserConfig2, XmlEvent};

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Kind {
    #[default]
    Auto,
    Html,
    Css,
    Svg,
    Feed,
    Json,
    Xml,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Html => "HTML",
            Self::Css => "CSS",
            Self::Svg => "SVG",
            Self::Json => "JSON",
            Self::Xml => "XML",
            Self::Feed => "Feed",
        }
    }
    fn detect(head: &str, text: &str) -> Self {
        let mime = headers(head, "content-type")
            .next()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match mime.as_str() {
            "text/html" | "application/xhtml+xml" => return Self::Html,
            "text/css" => return Self::Css,
            "image/svg+xml" => return Self::Svg,
            "application/rss+xml" | "application/atom+xml" => return Self::Feed,
            _ if mime.contains("json") => return Self::Json,
            _ => {}
        }
        let start = text.trim_start();
        let head = start[..start.floor_char_boundary(2048.min(start.len()))].to_ascii_lowercase();
        let mut prefix = head.as_str();
        loop {
            let end = if prefix.starts_with("<?xml") {
                "?>"
            } else if prefix.starts_with("<!--") {
                "-->"
            } else {
                break;
            };
            let Some((_, tail)) = prefix.split_once(end) else {
                break;
            };
            prefix = tail.trim_start();
        }
        let tag = prefix
            .trim_start_matches('<')
            .split(|c: char| c.is_whitespace() || matches!(c, '>' | '/'))
            .next()
            .unwrap_or("");
        if prefix.starts_with('<') {
            match tag {
                "html" | "head" | "body" => return Self::Html,
                "svg" => return Self::Svg,
                "rss" | "feed" | "atom:feed" => return Self::Feed,
                _ => {}
            }
            if prefix.starts_with("<!doctype html") {
                return Self::Html;
            }
        }
        if mime.ends_with("xml") || head.starts_with("<?xml") {
            Self::Xml
        } else if start.starts_with(['{', '[']) {
            Self::Json
        } else if prefix.starts_with("@charset ")
            || prefix.starts_with("@import ")
            || prefix.starts_with("@media ")
        {
            Self::Css
        } else {
            Self::Auto
        }
    }
}
#[derive(Debug, PartialEq, Eq, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Error,
    Warning,
}
#[derive(Debug, serde::Serialize)]
struct Issue {
    line: usize,
    column: usize,
    message: String,
    severity: Severity,
}
impl Issue {
    fn error(line: usize, column: usize, message: impl Into<String>) -> Self {
        Self {
            line: line.max(1),
            column: column.max(1),
            message: message.into(),
            severity: Severity::Error,
        }
    }
    fn warning(line: usize, column: usize, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            ..Self::error(line, column, message)
        }
    }
    fn label(&self) -> &'static str {
        if self.severity == Severity::Error {
            "错误"
        } else {
            "警告"
        }
    }
    fn color(&self) -> Color32 {
        if self.severity == Severity::Error {
            Color32::LIGHT_RED
        } else {
            Color32::from_rgb(250, 188, 100)
        }
    }
    fn description(&self) -> String {
        format!(
            "{} · 第 {} 行 · 第 {} 列  {}",
            self.label(),
            self.line,
            self.column,
            self.message
        )
    }
}
fn check(text: &str, kind: Kind) -> Result<(), Issue> {
    match kind {
        Kind::Json => serde_json::from_str::<serde_json::Value>(text)
            .map(|_| ())
            .map_err(|e| Issue::error(e.line(), e.column(), e.to_string())),
        Kind::Xml => {
            // Reject DTDs before parsing, even if the parser could resolve a subset.
            if let Some(i) = feed::doctype(text) {
                let before = &text[..i];
                return Err(Issue::error(
                    before.matches('\n').count() + 1,
                    before.rsplit('\n').next().unwrap_or("").chars().count() + 1,
                    "为避免实体展开，不校验含 DOCTYPE 的文档",
                ));
            }
            let parser = ParserConfig2::new()
                .override_encoding(Some(xml::Encoding::Utf8))
                .allow_multiple_root_elements(false)
                .max_entity_expansion_depth(1)
                .max_entity_expansion_length(4096)
                .max_name_length(8192)
                .max_attributes(2048)
                .create_reader(text.as_bytes());
            let mut depth = 0;
            for result in parser {
                let event = result.map_err(|e| {
                    let p = e.position();
                    Issue::error(p.row as usize + 1, p.column as usize + 1, e.msg())
                })?;
                match event {
                    XmlEvent::StartElement { .. } => {
                        depth += 1;
                        if depth > 256 {
                            return Err(Issue::error(1, 1, "超过 256 层，停止解析"));
                        }
                    }
                    XmlEvent::EndElement { .. } => depth -= 1,
                    _ => {}
                }
            }
            Ok(())
        }
        _ => unreachable!(),
    }
}

struct Report {
    kind: Kind,
    issues: Vec<Issue>,
    source: String,
    starts: Vec<u32>,
}
impl Report {
    fn run(source: String, kind: Kind, cancel: &AtomicBool) -> Result<Self, String> {
        let issues = match kind {
            Kind::Html | Kind::Css | Kind::Svg => {
                nu::check(&source, kind, cancel).map_err(|e| e.to_string())?
            }
            Kind::Feed => feed::check(&source),
            Kind::Json | Kind::Xml => check(&source, kind).err().into_iter().collect(),
            Kind::Auto => return Err("未识别响应格式，请手动选择。".into()),
        };
        let mut starts = vec![0];
        starts.extend(source.match_indices('\n').map(|(i, _)| i as u32 + 1));
        Ok(Self {
            kind,
            issues,
            source,
            starts,
        })
    }
    fn summary(&self) -> String {
        let errors = self
            .issues
            .iter()
            .filter(|e| e.severity == Severity::Error)
            .count();
        let warnings = self.issues.len() - errors;
        let suffix = if self.issues.len() >= 100 {
            " · 仅列前 100 项"
        } else {
            ""
        };
        let check = match self.kind {
            Kind::Feed => "RSS / Atom 常用规则",
            Kind::Json | Kind::Xml => "语法",
            _ => "Nu Html Checker",
        };
        format!(
            "{} · {check} · {errors} 个错误 · {warnings} 个警告{suffix}",
            self.kind.name()
        )
    }
    fn copy(&self) -> String {
        std::iter::once(self.summary())
            .chain(self.issues.iter().map(Issue::description))
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn line(&self, i: usize) -> &str {
        let end = self
            .starts
            .get(i + 1)
            .map_or(self.source.len(), |n| *n as usize);
        self.source[self.starts[i] as usize..end].trim_end_matches(['\r', '\n'])
    }
}

fn response(d: &Detail) -> Result<crate::store::RawResponse, String> {
    if !d.finished {
        return Err("等待响应接收完成…".into());
    }
    if d.resp_truncated || !d.error.is_empty() {
        return Err("响应未完整保留，无法校验。".into());
    }
    d.raw_response
        .clone()
        .ok_or_else(|| "没有可校验的响应字节。旧会话可能只含格式化预览。".into())
}

fn validate(
    head: &str,
    bytes: &[u8],
    decoded: bool,
    choice: Kind,
    cancel: &AtomicBool,
) -> Result<Report, String> {
    let bytes = payload::decode(head, bytes, decoded)?;
    if bytes.len() > crate::store::DISPLAY_CAP {
        return Err("正文超过 2 MiB，无法完整校验。".into());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| "只支持 UTF-8 文本。")?
        .trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Err("响应正文为空。".into());
    }
    let kind = if choice == Kind::Auto {
        Kind::detect(head, text)
    } else {
        choice
    };
    if kind == Kind::Auto {
        return Err("未识别响应格式，可手动选择 HTML、CSS、SVG、Feed、JSON 或 XML。".into());
    }
    let source = text.replace("\r\n", "\n").replace('\r', "\n");
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消校验".into());
    }
    Report::run(source, kind, cancel)
}

/// The CLI uses exactly the same parser, normalization, size limits and checker
/// as the response pane. Keep captured source out of the serialized report.
pub(crate) fn validate_file(
    path: &std::path::Path,
    mut output: impl std::io::Write,
) -> anyhow::Result<()> {
    use anyhow::{ensure, Context};
    use std::io::Read;
    let ext = path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let kind = match ext.as_str() {
        "html" | "htm" => Kind::Html,
        "css" => Kind::Css,
        "svg" => Kind::Svg,
        "rss" | "atom" => Kind::Feed,
        "json" => Kind::Json,
        "xml" => Kind::Xml,
        _ => anyhow::bail!("支持 .html、.htm、.css、.svg、.rss、.atom、.json 和 .xml 文件"),
    };
    ensure!(path.is_file(), "请选择本地常规文件");
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .context("无法打开校验文件")?
        .take(crate::store::DISPLAY_CAP as u64 + 1)
        .read_to_end(&mut bytes)?;
    let report =
        validate("", &bytes, true, kind, &AtomicBool::new(false)).map_err(anyhow::Error::msg)?;
    let errors = report
        .issues
        .iter()
        .filter(|e| e.severity == Severity::Error)
        .count();
    let count = report.issues.len();
    let data = serde_json::json!({
        "format":kind.name(),"errors":errors,"warnings":count-errors,"limit":100,"issues":report.issues
    });
    serde_json::to_writer(&mut output, &data)?;
    writeln!(output)?;
    ensure!(errors == 0, "{}", report.summary());
    Ok(())
}

struct Pending {
    rx: mpsc::Receiver<Result<Report, String>>,
    cancel: Arc<AtomicBool>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
#[derive(Default)]
pub(super) struct Viewer {
    choice: Kind,
    key: Option<(u64, u64, Kind)>,
    pending: Option<Pending>,
    result: Option<Result<Report, String>>,
    selected: usize,
    errors_only: bool,
}

impl Viewer {
    pub(super) fn reset(&mut self, choice: Kind) {
        *self = Self {
            choice,
            ..Default::default()
        };
    }
    pub(super) fn cancel_pending(&mut self) {
        // Retain the row key so a new selection resets a manual format.
        // Returning to this row restarts only work which was in flight.
        self.pending = None;
    }
    fn start(&mut self, ctx: &egui::Context, d: &Detail) -> Result<(), String> {
        let raw = response(d)?;
        let head = d.resp_head.clone();
        let choice = self.choice;
        let cancel = Arc::new(AtomicBool::new(false));
        let task = cancel.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("response-validation".into())
            .spawn(move || {
                let report = validate(&head, &raw.bytes, raw.har_decoded, choice, &task);
                let _ = tx.send(report);
                ctx.request_repaint();
            })
            .map_err(|_| "无法启动校验任务")?;
        self.pending = Some(Pending { rx, cancel });
        Ok(())
    }
    pub(super) fn show(&mut self, ui: &mut Ui, d: &Detail) -> Option<Kind> {
        if self.key.is_some_and(|k| k.0 != d.id) {
            self.reset(Kind::Auto);
        }
        ui.horizontal_wrapped(|ui| {
            for kind in [
                Kind::Auto,
                Kind::Html,
                Kind::Css,
                Kind::Svg,
                Kind::Feed,
                Kind::Json,
                Kind::Xml,
            ] {
                ui.selectable_value(&mut self.choice, kind, kind.name());
            }
        });
        let key = (d.id, d.updated, self.choice);
        let mut resend = None;
        ui.horizontal_wrapped(|ui| {
            if ui
                .small_button("重新校验")
                .on_hover_text("重新检查当前响应，不发送请求")
                .clicked()
            {
                self.key = None;
            }
            if ui
                .add_enabled(
                    d.editable && d.finished,
                    egui::Button::new("重发并校验…").small(),
                )
                .on_hover_text("核对请求，发送一次并校验新响应")
                .clicked()
            {
                resend = Some(self.choice);
            }
            ui.weak("仅在本机校验");
        });
        if self.key != Some(key) || (self.pending.is_none() && self.result.is_none()) {
            self.pending = None;
            self.result = None;
            self.key = Some(key);
            self.errors_only = false;
            self.selected = 0;
            if let Err(error) = self.start(ui.ctx(), d) {
                self.result = Some(Err(error));
            }
        }
        let mut jump = false;
        if let Some(task) = &self.pending {
            match task.rx.try_recv() {
                Ok(result) => {
                    self.pending = None;
                    self.result = Some(result);
                    jump = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.result = Some(Err("校验任务中断".into()));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("正在检查…");
                        if ui.small_button("取消").clicked() {
                            self.pending = None;
                            self.result = Some(Err("已取消校验".into()));
                        }
                    });
                    return resend;
                }
            }
        }
        let report = match &self.result {
            Some(Ok(report)) => report,
            Some(Err(message)) => {
                ui.weak(message);
                return resend;
            }
            None => return resend,
        };
        show_report(
            ui,
            d.id,
            report,
            &mut self.selected,
            &mut self.errors_only,
            jump,
        );
        resend
    }
}

fn show_report(
    ui: &mut Ui,
    id: u64,
    r: &Report,
    selected: &mut usize,
    errors_only: &mut bool,
    mut jump: bool,
) {
    let mut cycle = 0;
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(
            if r.issues.is_empty() {
                super::TEAL
            } else {
                ui.visuals().text_color()
            },
            r.summary(),
        );
        if ui.small_button("复制报告").clicked() {
            ui.ctx().copy_text(r.copy());
        }
        if !r.issues.is_empty() {
            if ui.checkbox(errors_only, "仅错误").changed() {
                *selected = 0;
                jump = true;
            }
            if ui.small_button("上一项").clicked() {
                cycle = -1;
            }
            if ui.small_button("下一项").clicked() {
                cycle = 1;
            }
        }
    });
    let issues: Vec<_> = r
        .issues
        .iter()
        .filter(|e| !*errors_only || e.severity == Severity::Error)
        .collect();
    if !issues.is_empty() {
        if cycle != 0 {
            *selected = (*selected as isize + cycle).rem_euclid(issues.len() as isize) as usize;
            jump = true;
        }
        ScrollArea::vertical()
            .id_salt(("validation-list", id))
            .max_height((ui.available_height() * 0.36).clamp(48., 170.))
            .show(ui, |ui| {
                for (index, item) in issues.iter().enumerate() {
                    let response = ui.add(
                        egui::Button::new(RichText::new(item.description()).color(item.color()))
                            .selected(index == *selected)
                            .wrap(),
                    );
                    if response.clicked() {
                        *selected = index;
                        jump = true;
                    }
                    if jump && index == *selected {
                        response.scroll_to_me(Some(egui::Align::Center));
                    }
                }
            });
    } else if *errors_only {
        ui.weak("没有错误。取消「仅错误」可查看警告。");
    }
    ui.separator();
    let focus = issues.get(*selected).copied();
    let height = ui.text_style_height(&egui::TextStyle::Monospace);
    let mut area = ScrollArea::both().id_salt(("checked-source", id));
    if jump {
        let line = focus.map_or(1, |e| e.line).min(r.starts.len());
        area = area
            .vertical_scroll_offset(
                line.saturating_sub(3) as f32 * (height + ui.spacing().item_spacing.y),
            )
            .horizontal_scroll_offset(0.);
    }
    area.show_rows(ui, height, r.starts.len(), |ui, range| {
        for i in range {
            let current = focus.filter(|e| e.line == i + 1);
            let text = r.line(i);
            let col = current.map_or(1, |e| e.column);
            let slice = source_window(text, col);
            let mut line = RichText::new(format!("{:>5}  {slice}", i + 1)).monospace();
            if let Some(e) = current {
                line = line.color(e.color());
            }
            ui.add(egui::Label::new(line).extend().selectable(true));
        }
    });
}
fn source_window(text: &str, column: usize) -> String {
    let start = if column > 80 {
        text.char_indices().nth(column - 60).map_or_else(
            || text.floor_char_boundary(text.len().saturating_sub(256)),
            |(i, _)| i,
        )
    } else {
        0
    };
    let end = text.floor_char_boundary((start + 8192).min(text.len()));
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        &text[start..end],
        if end < text.len() { "…" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_json_and_xml_syntax_preserves_line_numbers() {
        assert!(check(r#"{"id":42}"#, Kind::Json).is_ok());
        assert_eq!(check("{\n\"id\":}", Kind::Json).unwrap_err().line, 2);
        assert!(check("<a>text &amp; <b/></a>", Kind::Xml).is_ok());
        assert_eq!(check("<a>\n</b>", Kind::Xml).unwrap_err().line, 2);
        assert!(check("<a/><b/>", Kind::Xml).is_err());
        let error = check("<?xml version=\"1.0\"?>\n  <!DOCTYPE a><a/>", Kind::Xml).unwrap_err();
        assert_eq!((error.line, error.column), (2, 3));
    }
    #[test]
    fn recognition_respects_mime_and_handles_xml_feeds() {
        for (mime, text, expected) in [
            ("Text/CSS; charset=utf-8", "p{}", Kind::Css),
            ("image/svg+xml", "<svg/>", Kind::Svg),
            ("text/html", "<p>Hello", Kind::Html),
            (
                "application/xml",
                "<?xml version='1.0'?>\n<rss version='2.0'/>",
                Kind::Feed,
            ),
            ("application/atom+xml", "<feed/>", Kind::Feed),
            ("text/plain", "<!--test--><!DOCTYPE html>", Kind::Html),
            ("application/json", "[]", Kind::Json),
            ("application/xml", "<data/>", Kind::Xml),
            ("application/octet-stream", "unknown", Kind::Auto),
        ] {
            assert_eq!(
                Kind::detect(&format!("HTTP/1.1 200 OK\ncontent-type: {mime}\n"), text),
                expected
            );
        }
    }
    #[test]
    fn long_minified_lines_are_centered_on_problem_column() {
        let source = format!("{}问题{}", "名".repeat(12000), ".".repeat(9000));
        let slice = source_window(&source, 12001);
        assert!(slice.contains("问题") && slice.starts_with('…') && slice.ends_with('…'));
    }
    #[test]
    fn captured_entity_uses_wire_bytes_and_respects_har_decoding() {
        use std::io::Write;
        let cancel = AtomicBool::new(false);
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\n";
        let raw = b"{\r\n\"a\":}";
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(raw).unwrap();
        let compressed = encoder.finish().unwrap();
        for (data, decoded) in [(&compressed[..], false), (&raw[..], true)] {
            let report = validate(head, data, decoded, Kind::Auto, &cancel).unwrap();
            assert_eq!(report.issues[0].line, 2);
            assert_eq!(report.line(1), "\"a\":}");
            assert!(report.copy().contains("1 个错误"));
        }
        assert!(validate(head, raw, false, Kind::Auto, &cancel).is_err());
        assert!(validate(head, &[0xff], true, Kind::Auto, &cancel).is_err());
        cancel.store(true, Ordering::Relaxed);
        assert!(validate(head, raw, true, Kind::Json, &cancel).is_err());
    }

    #[test]
    fn refuses_partial_responses_and_cancels_pending_work() {
        use crate::store::{tests::sample, RawResponse, Store};
        let store = Store::new();
        let id = store
            .begin(sample("GET", "example.test", "/", "http://example.test/"))
            .unwrap();
        let mut detail = store.detail(id).unwrap();
        assert!(response(&detail).is_err());
        detail.finished = true;
        assert!(response(&detail).is_err());
        detail.raw_response = Some(RawResponse {
            bytes: b"{}".to_vec(),
            har_decoded: false,
        });
        detail.resp_truncated = true;
        assert!(response(&detail).is_err());
        detail.resp_truncated = false;
        let mut viewer = Viewer::default();
        viewer.reset(Kind::Json);
        viewer.start(&egui::Context::default(), &detail).unwrap();
        let cancel = viewer.pending.as_ref().unwrap().cancel.clone();
        viewer.cancel_pending();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(viewer.pending.is_none());
    }
}
