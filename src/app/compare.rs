use std::collections::BTreeMap;
use std::time::Duration;

use egui::{Color32, Label, RichText, Ui};
use egui_extras::{Column, TableBuilder};

use super::{ACCENT, AMBER, MUTED, RED};
use crate::store::{Session, DISPLAY_CAP};

#[derive(Clone)]
pub(super) struct Source {
    pub tab: u64,
    pub name: String,
    pub path: Option<std::path::PathBuf>,
}

impl Source {
    fn description(&self) -> String {
        self.path.as_ref().map_or_else(
            || format!("实时会话 · {}", self.name),
            |p| p.display().to_string(),
        )
    }
}

#[derive(Clone, Copy)]
pub(super) struct Base {
    pub id: u64,
    pub other_tab: bool,
}

impl Base {
    pub fn same_request(self, id: u64) -> bool {
        !self.other_tab && self.id == id
    }
}

#[derive(Default)]
pub(super) struct Compare {
    baseline: Option<(Source, Session)>,
    result: Option<Comparison>,
    open: bool,
}

struct Comparison {
    ids: [u64; 2],
    sources: [Source; 2],
    pages: Vec<Page>,
    tab: usize,
    changes_only: bool,
}

impl Compare {
    pub(super) fn baseline(&self, tab: u64) -> Option<Base> {
        self.baseline.as_ref().map(|(source, s)| Base {
            id: s.id,
            other_tab: source.tab != tab,
        })
    }

    pub(super) fn baseline_caption(&self) -> Option<String> {
        self.baseline.as_ref().map(|(source, s)| {
            format!("基准 · {}  #{}  {} {}", source.name, s.id, s.method, s.host)
        })
    }

    pub(super) fn matching_filter(&self) -> Option<String> {
        let (_, s) = self.baseline.as_ref()?;
        let path = s.path.split('?').next().unwrap_or("/");
        Some(format!(
            "method:{} pathis:{}",
            s.method,
            serde_json::to_string(path).ok()?
        ))
    }

    pub(super) fn set_baseline(&mut self, source: Source, session: Session) {
        self.clear();
        self.baseline = Some((source, session));
    }

    pub(super) fn compare(&mut self, source: Source, other: Session) {
        let Some((origin, base)) = &self.baseline else {
            return;
        };
        let mut pages = vec![
            overview(base, &other),
            fields("查询参数", [query(&base.url), query(&other.url)]),
            fields(
                "请求头",
                [headers(&base.req_headers), headers(&other.req_headers)],
            ),
            body(
                "请求正文",
                &base.req_display,
                &other.req_display,
                base.req_truncated || other.req_truncated,
            ),
            fields(
                "响应头",
                [headers(&base.resp_headers), headers(&other.resp_headers)],
            ),
            body(
                "响应正文",
                &base.resp_display,
                &other.resp_display,
                base.resp_truncated
                    || other.resp_truncated
                    || !base.capture.response_size_known
                    || !other.capture.response_size_known,
            ),
        ];
        if base.is_grpc() || other.is_grpc() {
            let trailers = |s: &Session| {
                s.capture
                    .grpc
                    .as_deref()
                    .map(|g| g.trailers.clone())
                    .unwrap_or_default()
            };
            pages.push(fields(
                "响应尾部",
                [headers(&trailers(base)), headers(&trailers(&other))],
            ));
        }
        self.result = Some(Comparison {
            ids: [base.id, other.id],
            sources: [origin.clone(), source],
            pages,
            tab: 0,
            changes_only: true,
        });
        self.open = true;
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn has_result(&self) -> bool {
        self.result.is_some()
    }

    pub(super) fn reopen(&mut self) {
        self.open = self.has_result();
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) {
        let Some(result) = &mut self.result else {
            return;
        };
        if !self.open {
            return;
        }
        let screen = ctx.screen_rect();
        let size = egui::vec2(920.0, 520.0).min(screen.size() - egui::vec2(64.0, 116.0));
        egui::Window::new("会话比较")
            .open(&mut self.open)
            .collapsible(false)
            .default_pos(screen.center() - size * 0.5 - egui::vec2(7.0, 26.0))
            .default_size(size)
            .min_size([610.0, 310.0])
            .show(ctx, |ui| {
                // Keep the window stable when switching to an empty page.
                ui.set_min_size(ui.available_size());
                ui.horizontal_wrapped(|ui| {
                    for (i, page) in result.pages.iter().enumerate() {
                        let n = page.changes.len();
                        let label = if n == 0 {
                            page.title.to_owned()
                        } else {
                            format!("{} · {n}", page.title)
                        };
                        ui.selectable_value(&mut result.tab, i, label);
                    }
                });
                let page = &result.pages[result.tab];
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut result.changes_only, "只看差异");
                    ui.weak(format!(
                        "共 {} 项，{} 项不同",
                        page.rows.len(),
                        page.changes.len()
                    ));
                    ui.separator();
                    ui.weak("按选取时的快照比较，右键复制完整值");
                });
                if !page.note.is_empty() {
                    ui.colored_label(AMBER, &page.note);
                }
                page.table(ui, result.ids, &result.sources, result.changes_only);
            });
    }
}

struct Row {
    name: String,
    values: [Option<String>; 2],
}

struct Page {
    title: &'static str,
    column: &'static str,
    note: String,
    rows: Vec<Row>,
    changes: Vec<usize>,
}

impl Page {
    fn new(title: &'static str, column: &'static str) -> Self {
        Self {
            title,
            column,
            note: String::new(),
            rows: Vec::new(),
            changes: Vec::new(),
        }
    }

    fn push(&mut self, name: impl Into<String>, values: [Option<String>; 2]) {
        if values[0] != values[1] {
            self.changes.push(self.rows.len());
        }
        self.rows.push(Row {
            name: name.into(),
            values,
        });
    }

    fn table(&self, ui: &mut Ui, [a, b]: [u64; 2], sources: &[Source; 2], changes_only: bool) {
        let len = if changes_only {
            self.changes.len()
        } else {
            self.rows.len()
        };
        let colors = [RED, ACCENT];
        let width = (ui.available_width() * 0.22).clamp(126.0, 220.0);
        TableBuilder::new(ui)
            .id_salt((
                "compare",
                sources[0].tab,
                sources[1].tab,
                a,
                b,
                self.title,
                changes_only,
            ))
            .column(Column::exact(width))
            .columns(Column::remainder().clip(true), 2)
            .striped(true)
            .auto_shrink([false, len == 0])
            .header(25.0, |mut row| {
                row.col(|ui| {
                    ui.strong(self.column);
                });
                for (i, (label, id)) in [("基准", a), ("对照", b)].into_iter().enumerate() {
                    row.col(|ui| {
                        let text = format!("{label}  #{id}  ·  {}", sources[i].name);
                        ui.add(
                            Label::new(RichText::new(text).color(colors[i]).strong()).truncate(),
                        )
                        .on_hover_text(sources[i].description());
                    });
                }
            })
            .body(|body| {
                body.rows(22.0, len, |mut row| {
                    let i = if changes_only {
                        self.changes[row.index()]
                    } else {
                        row.index()
                    };
                    let Row { name, values } = &self.rows[i];
                    row.col(|ui| cell(ui, Some(name), None, MUTED));
                    for (side, color) in colors.into_iter().enumerate() {
                        row.col(|ui| {
                            let color = if values[0] == values[1] {
                                ui.visuals().text_color()
                            } else {
                                color
                            };
                            cell(
                                ui,
                                values[side].as_deref(),
                                values[1 - side].as_deref(),
                                color,
                            );
                        });
                    }
                });
            });
        if len == 0 {
            ui.weak(if self.rows.is_empty() {
                "两条会话均无此项"
            } else {
                "当前内容无差异，取消「只看差异」可查看全部。"
            });
        }
    }
}

fn cell(ui: &mut Ui, value: Option<&str>, peer: Option<&str>, color: Color32) {
    let Some(value) = value else {
        ui.weak("—");
        return;
    };
    let text = if value.is_empty() {
        RichText::new("（空值）").italics()
    } else {
        RichText::new(preview(value, peer)).monospace()
    };
    ui.add(Label::new(text.color(color)).truncate().selectable(true))
        .context_menu(|ui| {
            if ui.button("复制完整值").clicked() {
                ui.ctx().copy_text(value.to_owned());
                ui.close_menu();
            }
        });
}

// Keep long header values and URLs cheap to render, centering on the first change.
fn preview(value: &str, peer: Option<&str>) -> String {
    let shared = peer
        .filter(|&p| p != value)
        .map(|p| {
            p.bytes()
                .zip(value.bytes())
                .take_while(|(a, b)| a == b)
                .count()
        })
        .unwrap_or(0);
    let start = if shared > 24 {
        value.floor_char_boundary(shared - 12)
    } else {
        0
    };
    let end = value.floor_char_boundary(value.len().min(start + 1024));
    let mut out = if start > 0 {
        "…".to_owned()
    } else {
        String::new()
    };
    for c in value[start..end].chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    if end != value.len() {
        out.push('…');
    }
    out
}

fn overview(a: &Session, b: &Session) -> Page {
    fn metrics(s: &Session) -> [(&'static str, String); 21] {
        let meta = &s.capture;
        let bytes = |size, known| {
            if known {
                format!("{size} B")
            } else {
                "未知".to_owned()
            }
        };
        let time = |d: Duration| format!("{:.2} ms", d.as_secs_f64() * 1000.0);
        let headers = meta.response_headers_after;
        let net = meta.network.unwrap_or_default();
        [
            ("方法", s.method.clone()),
            ("URL", s.url.clone()),
            ("状态", s.status_text()),
            (
                "gRPC 状态",
                s.grpc_status().map(|v| v.to_string()).unwrap_or_default(),
            ),
            ("代理工具", meta.tools.clone()),
            (
                "客户端进程",
                meta.process
                    .as_ref()
                    .map(|p| format!("{} (PID {})", p.name, p.pid))
                    .unwrap_or_default(),
            ),
            (
                "上游地址",
                net.remote.map(|v| v.to_string()).unwrap_or_default(),
            ),
            (
                "连接方式",
                net.reused
                    .map(|reuse| if reuse { "复用" } else { "新建" })
                    .unwrap_or_default()
                    .to_owned(),
            ),
            ("DNS 解析", net.dns.map(time).unwrap_or_default()),
            ("TCP 建连", net.tcp.map(time).unwrap_or_default()),
            ("TLS 握手", net.tls.map(time).unwrap_or_default()),
            ("请求发送", net.send.map(time).unwrap_or_default()),
            (
                "请求协议",
                if s.is_stream() {
                    s.method.clone()
                } else {
                    format!("{:?}", meta.request_version)
                },
            ),
            (
                "响应协议",
                meta.response_version
                    .map(|v| format!("{v:?}"))
                    .unwrap_or_default(),
            ),
            ("请求大小", bytes(s.req_size, meta.request_size_known)),
            ("响应大小", bytes(s.resp_size, meta.response_size_known)),
            ("总耗时", s.duration.map_or_else(|| "进行中".into(), time)),
            ("请求准备", time(meta.request_ready_after)),
            (
                "等待响应头",
                headers
                    .map(|h| time(net.parts(h.saturating_sub(meta.request_ready_after))[5]))
                    .unwrap_or_default(),
            ),
            (
                "响应传输",
                s.duration
                    .zip(headers)
                    .map(|(d, h)| time(d.saturating_sub(h)))
                    .unwrap_or_default(),
            ),
            ("错误", s.error.clone()),
        ]
    }
    let mut page = Page::new("概览", "指标");
    for ((name, left), (_, right)) in metrics(a).into_iter().zip(metrics(b)) {
        page.push(name, [Some(left), Some(right)]);
    }
    page
}

fn headers(pairs: &[(String, String)]) -> impl Iterator<Item = (String, String)> + '_ {
    pairs
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
}

fn query(url: &str) -> impl Iterator<Item = (String, String)> + '_ {
    let query = url.split_once('?').map_or("", |(_, tail)| tail);
    form_urlencoded::parse(query.as_bytes()).into_owned()
}

// HTTP header names are case-insensitive. Query keys are case-sensitive.
// Pair repetitions in wire order instead of overwriting e.g. Set-Cookie.
fn fields(title: &'static str, sides: [impl Iterator<Item = (String, String)>; 2]) -> Page {
    let mut map = BTreeMap::<String, [Vec<String>; 2]>::new();
    for (side, pairs) in sides.into_iter().enumerate() {
        for (key, value) in pairs {
            map.entry(key).or_default()[side].push(value);
        }
    }
    let mut page = Page::new(title, "字段");
    for (key, values) in map {
        let n = values[0].len().max(values[1].len());
        let mut iters = values.map(Vec::into_iter);
        for i in 1..=n {
            let label = if n > 1 {
                format!("{key} [{i}]")
            } else {
                key.clone()
            };
            page.push(label, [iters[0].next(), iters[1].next()]);
        }
    }
    page
}

// Bound the number of diff tokens even for a 2 MiB stream of empty lines.
const MAX_LINES: usize = 16_384;
const BLOCK_BYTES: usize = 512;

fn chunks(mut text: &str, blocks: bool) -> Vec<&str> {
    if !blocks {
        return text.split_inclusive('\n').collect();
    }
    let mut out = Vec::new();
    while !text.is_empty() {
        let (chunk, tail) = text.split_at(text.floor_char_boundary(BLOCK_BYTES));
        out.push(chunk);
        text = tail;
    }
    out
}

fn body(title: &'static str, a: &str, b: &str, partial: bool) -> Page {
    let blocks = [a, b].iter().any(|s| {
        s.split_inclusive('\n')
            .enumerate()
            .any(|(n, row)| n >= MAX_LINES || row.len() > BLOCK_BYTES)
    });
    let mut page = Page::new(
        title,
        if blocks {
            "块 · 左 / 右"
        } else {
            "行 · 左 / 右"
        },
    );
    if partial || a.len().max(b.len()) >= DISPLAY_CAP {
        page.note.push_str("正文可能不完整，仅比较已保留的预览。");
    }
    if [a, b].iter().any(|s| s.starts_with("[binary]\n")) {
        page.note
            .push_str("二进制仅比较十六进制预览（最多 1 KiB）。");
    }
    if blocks {
        page.note.push_str("长文本按最多 512 字节分块对齐。");
    }
    let left = chunks(a, blocks);
    let right = chunks(b, blocks);
    let diff = similar::TextDiff::configure()
        .timeout(Duration::from_millis(40))
        .diff_slices(&left, &right);
    for op in diff.ops() {
        let mut old = op.old_range();
        let mut new = op.new_range();
        let number = |n: Option<usize>| n.map_or_else(|| "—".to_owned(), |i| (i + 1).to_string());
        while old.len() + new.len() > 0 {
            let (i, j) = (old.next(), new.next());
            page.push(
                format!("{} / {}", number(i), number(j)),
                [
                    i.map(|i| left[i].to_owned()),
                    j.map(|j| right[j].to_owned()),
                ],
            );
        }
    }
    page
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_repeated_headers_by_occurrence_and_preserves_empty_values() {
        let a = [
            ("Set-Cookie".into(), "a".into()),
            ("set-cookie".into(), "".into()),
        ];
        let b = [("SET-COOKIE".into(), "a".into())];
        let page = fields("响应头", [headers(&a), headers(&b)]);
        assert_eq!(page.changes, [1]);
        assert_eq!(page.rows[1].name, "set-cookie [2]");
        assert_eq!(page.rows[1].values, [Some(String::new()), None]);
    }

    #[test]
    fn compares_decoded_query_names_and_values_case_sensitively() {
        let page = fields(
            "查询参数",
            [
                query("https://a/?tag=a%20b&tag=3&Tag=4"),
                query("https://b/?Tag=4&tag=a+b&tag=5"),
            ],
        );
        assert_eq!(page.changes, [2]);
        assert_eq!(page.rows[2].name, "tag [2]");
    }

    #[test]
    fn insertion_does_not_shift_following_body_lines() {
        let page = body("正文", "a\nb\nc", "a\n新\nb\nc", false);
        assert_eq!(page.changes, [1]);
        assert_eq!(page.rows[1].values, [None, Some("新\n".into())]);
        assert_eq!(page.rows[2].name, "2 / 3");
        assert_eq!(body("正文", "a", "a\n", false).changes, [0]);
    }

    #[test]
    fn bounds_adversarial_text_and_preserves_last_unicode_change() {
        let a = format!("{}{}好", "\n".repeat(MAX_LINES + 1), "多".repeat(900));
        let b = format!("{}吗", a);
        let page = body("正文", &a, &b, true);
        assert!(page.rows.len() < 50);
        assert!(page.note.contains("预览"));
        assert!(page.note.contains("分块"));
        assert_eq!(page.changes, [page.rows.len() - 1]);
        assert!(preview(&b, Some(&a)).ends_with('吗'));
        assert_eq!(chunks(&b, true).concat(), b);
        assert!(body("正文", "[binary]\n00", "", false)
            .note
            .contains("二进制"));
    }
}
