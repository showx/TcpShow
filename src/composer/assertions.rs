use std::time::Duration;

use egui::{ComboBox, RichText, ScrollArea, TextEdit, Ui};
use http::{HeaderName, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ACCENT;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Status,
    Elapsed,
    HeaderExists,
    HeaderContains,
    BodyContains,
    JsonExists,
    JsonEquals,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Status => "状态码等于",
            Self::Elapsed => "耗时不超过 (ms)",
            Self::HeaderExists => "响应头存在",
            Self::HeaderContains => "响应头包含",
            Self::BodyContains => "正文包含",
            Self::JsonExists => "JSON 路径存在",
            Self::JsonEquals => "JSON 路径等于",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assertion {
    pub(super) enabled: bool,
    kind: Kind,
    field: String,
    expected: String,
}

impl Assertion {
    pub(super) fn expects_status(&self) -> bool {
        self.enabled && self.kind == Kind::Status
    }

    fn new(kind: Kind) -> Self {
        let expected = match kind {
            Kind::Status => "200",
            Kind::Elapsed => "1000",
            _ => "",
        };
        Self {
            enabled: true,
            kind,
            field: String::new(),
            expected: expected.into(),
        }
    }

    pub(super) fn validate(&self) -> Result<(), &'static str> {
        match self.kind {
            Kind::Status => {
                StatusCode::from_bytes(self.expected.trim().as_bytes())
                    .map_err(|_| "请填写三位 HTTP 状态码。")?;
            }
            Kind::Elapsed => {
                self.expected
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| "耗时上限应为非负整数毫秒。")?;
            }
            Kind::HeaderExists | Kind::HeaderContains => {
                HeaderName::from_bytes(self.field.trim().as_bytes())
                    .map_err(|_| "请填写有效的响应头名称。")?;
            }
            Kind::JsonExists | Kind::JsonEquals => {
                pointer(self.field.trim())?;
            }
            Kind::BodyContains => (),
        }
        if self.expected.is_empty()
            && matches!(
                self.kind,
                Kind::BodyContains | Kind::HeaderContains | Kind::JsonEquals
            )
        {
            return Err("请填写预期值。");
        }
        Ok(())
    }

    fn edit(&mut self, ui: &mut Ui, i: usize) -> bool {
        let mut remove = false;
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.enabled, format!("{}", i + 1));
            ComboBox::from_id_salt("assertion_kind")
                .width(164.0)
                .selected_text(self.kind.name())
                .show_ui(ui, |ui| {
                    for kind in [
                        Kind::Status,
                        Kind::Elapsed,
                        Kind::HeaderExists,
                        Kind::HeaderContains,
                        Kind::BodyContains,
                        Kind::JsonExists,
                        Kind::JsonEquals,
                    ] {
                        if ui
                            .selectable_label(self.kind == kind, kind.name())
                            .clicked()
                            && self.kind != kind
                        {
                            *self = Self {
                                enabled: self.enabled,
                                ..Self::new(kind)
                            };
                        }
                    }
                });
            remove = ui.small_button("移除").clicked();
        });
        ui.horizontal(|ui| {
            let two = matches!(self.kind, Kind::HeaderContains | Kind::JsonEquals);
            let width = if two {
                (ui.available_width() - ui.spacing().item_spacing.x) / 2.0
            } else {
                ui.available_width()
            };
            let mut field = |s: &mut String, hint| {
                ui.add_sized([width, 23.0], TextEdit::singleline(s).hint_text(hint));
            };
            match self.kind {
                Kind::HeaderContains | Kind::HeaderExists => field(&mut self.field, "响应头名"),
                Kind::JsonEquals | Kind::JsonExists => field(&mut self.field, "$.items[0].id"),
                _ => (),
            }
            match self.kind {
                Kind::HeaderExists | Kind::JsonExists => (),
                Kind::JsonEquals => field(&mut self.expected, "JSON 值或文本"),
                _ => field(&mut self.expected, "预期值"),
            }
        });
        if self.enabled {
            if let Err(err) = self.validate() {
                ui.colored_label(ui.visuals().error_fg_color, err);
            }
        }
        remove
    }
}

pub(super) fn editor(ui: &mut Ui, checks: &mut Vec<Assertion>) {
    ui.horizontal(|ui| {
        if ui.button("添加断言").clicked() {
            checks.push(Assertion::new(Kind::Status));
        }
        ui.weak("随请求一起保存在接口集合中");
    });
    let mut remove = None;
    ScrollArea::vertical()
        .id_salt("assertion_rows")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (i, check) in checks.iter_mut().enumerate() {
                ui.push_id(i, |ui| {
                    if check.edit(ui, i) {
                        remove = Some(i);
                    }
                    ui.separator();
                });
            }
            ui.small("勾选的断言会在发送后执行。正文匹配使用解码后、格式化前的文本。");
            ui.small("JSON 路径支持 $.items[0].id 或 /items/0/id。用双引号区分字符串和数字。");
        });
    if let Some(i) = remove {
        checks.remove(i);
    }
}

// Convert dotted keys and array indexes to RFC 6901. JSON Pointer itself
// supports literal dots, brackets, slashes and empty keys.
fn pointer(path: &str) -> Result<String, &'static str> {
    const INVALID: &str = "请输入 $.items[0].id 或 /items/0/id 形式的路径。";
    if path.starts_with('/') {
        if path.split('~').skip(1).any(|s| !s.starts_with(['0', '1'])) {
            return Err(INVALID);
        }
        return Ok(path.into());
    }
    let mut rest = path.strip_prefix('$').ok_or(INVALID)?;
    let mut pointer = String::new();
    while !rest.is_empty() {
        pointer.push('/');
        if let Some(tail) = rest.strip_prefix('.') {
            let end = tail.find(['.', '[', ']']).unwrap_or(tail.len());
            let key = &tail[..end];
            if key.is_empty() || key.contains('*') {
                return Err(INVALID);
            }
            pointer.push_str(&key.replace('~', "~0").replace('/', "~1"));
            rest = &tail[end..];
        } else if let Some(tail) = rest.strip_prefix('[') {
            let (index, next) = tail.split_once(']').ok_or(INVALID)?;
            if !index.bytes().all(|b| b.is_ascii_digit())
                || index.parse::<usize>().is_err()
                || (index.len() > 1 && index.starts_with('0'))
            {
                return Err(INVALID);
            }
            pointer.push_str(index);
            rest = next;
        } else {
            return Err(INVALID);
        }
    }
    Ok(pointer)
}

pub(super) struct Received<'a> {
    pub status: StatusCode,
    pub elapsed: Option<Duration>,
    pub headers: &'a [(String, String)],
    pub body: Result<&'a str, &'static str>,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail(String),
    Skipped(&'static str),
}

fn json_verdict(check: &Assertion, root: Option<&Value>) -> Verdict {
    let Some(root) = root else {
        return Verdict::Fail("响应正文不是有效的 JSON".into());
    };
    let Some(actual) = pointer(check.field.trim())
        .ok()
        .and_then(|ptr| root.pointer(&ptr))
    else {
        return Verdict::Fail("路径不存在".into());
    };
    if check.kind == Kind::JsonExists {
        return Verdict::Pass;
    }
    let expected = serde_json::from_str::<Value>(&check.expected)
        .unwrap_or_else(|_| Value::String(check.expected.clone()));
    if actual == &expected {
        Verdict::Pass
    } else {
        Verdict::Fail("该路径的值与预期不符".into())
    }
}

#[derive(Default)]
pub(super) struct Report {
    pub passed: usize,
    pub total: usize,
    rows: Vec<(String, Verdict)>,
}

impl Report {
    pub(super) fn redact(&mut self, mask: &super::environment::Mask) {
        for (name, _) in &mut self.rows {
            *name = mask.apply(std::mem::take(name));
        }
    }

    pub(super) fn evaluate(checks: &[Assertion], reply: Received<'_>) -> Self {
        let mut report = Self::default();
        let mut json = None;
        for (i, check) in checks.iter().enumerate().filter(|(_, a)| a.enabled) {
            let field = check.field.trim();
            let expected = &check.expected;
            let name = format!("{} · {} {field} {expected}", i + 1, check.kind.name());
            let mut header_values = reply
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(field));
            let verdict = match check.kind {
                Kind::Status => {
                    if reply.status.as_str() == expected.trim() {
                        Verdict::Pass
                    } else {
                        Verdict::Fail(format!("实际为 {}", reply.status))
                    }
                }
                Kind::Elapsed => match reply.elapsed {
                    Some(t) if t <= Duration::from_millis(expected.trim().parse().unwrap_or(0)) => {
                        Verdict::Pass
                    }
                    Some(t) => Verdict::Fail(format!("实际为 {:.2} ms", t.as_secs_f64() * 1000.0)),
                    None => Verdict::Skipped("响应未接收完整，无法确定总耗时"),
                },
                Kind::HeaderExists if header_values.next().is_some() => Verdict::Pass,
                Kind::HeaderExists => Verdict::Fail("响应头不存在".into()),
                Kind::HeaderContains
                    if header_values.any(|(_, value)| value.contains(expected)) =>
                {
                    Verdict::Pass
                }
                Kind::HeaderContains => Verdict::Fail("没有匹配的响应头".into()),
                _ => match reply.body {
                    Err(reason) => Verdict::Skipped(reason),
                    Ok(text) if check.kind == Kind::BodyContains => {
                        if text.contains(expected) {
                            Verdict::Pass
                        } else {
                            Verdict::Fail("正文中找不到预期文本".into())
                        }
                    }
                    Ok(text) => {
                        let json =
                            json.get_or_insert_with(|| serde_json::from_str::<Value>(text).ok());
                        json_verdict(check, json.as_ref())
                    }
                },
            };
            report.passed += usize::from(verdict == Verdict::Pass);
            report.total += 1;
            report.rows.push((name, verdict));
        }
        report
    }

    pub(super) fn show(&self, ui: &mut Ui) {
        ScrollArea::vertical()
            .id_salt("assertion_results")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (name, verdict) in &self.rows {
                    let (color, label) = match verdict {
                        Verdict::Pass => (ACCENT, "通过"),
                        Verdict::Fail(_) => (ui.visuals().error_fg_color, "失败"),
                        Verdict::Skipped(_) => (ui.visuals().warn_fg_color, "未执行"),
                    };
                    ui.label(RichText::new(format!("{label}  {name}")).color(color));
                    match verdict {
                        Verdict::Fail(reason) => {
                            ui.label(reason);
                        }
                        Verdict::Skipped(reason) => {
                            ui.label(*reason);
                        }
                        Verdict::Pass => (),
                    }
                    ui.separator();
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(kind: Kind, field: &str, expected: &str) -> Assertion {
        Assertion {
            enabled: true,
            kind,
            field: field.into(),
            expected: expected.into(),
        }
    }

    #[test]
    fn validates_enabled_rules_and_reads_existing_collection_format() {
        use crate::composer::Draft;
        let mut draft: Draft = serde_json::from_str(
            r#"{"method":"GET","url":"https://example.test","headers":"","body":""}"#,
        )
        .unwrap();
        assert!(draft.assertions.is_empty());
        for invalid in [
            check(Kind::Status, "", "OK"),
            check(Kind::Elapsed, "", "-1"),
            check(Kind::HeaderExists, "bad name", ""),
            check(Kind::BodyContains, "", ""),
            check(Kind::JsonEquals, "$.a[*]", "null"),
            check(Kind::JsonExists, "/~2", ""),
            check(Kind::JsonExists, "$[01]", ""),
        ] {
            assert!(invalid.validate().is_err());
        }
        draft
            .assertions
            .push(check(Kind::JsonExists, "$.items[0].id", ""));
        let data = serde_json::to_string(&draft).unwrap();
        assert_eq!(serde_json::from_str::<Draft>(&data).unwrap(), draft);
    }

    #[test]
    fn matches_typed_json_header_lists_and_exact_deadlines() {
        let mut disabled = Assertion::new(Kind::Status);
        disabled.enabled = false;
        let checks = [
            disabled,
            check(Kind::Status, "", "201"),
            check(Kind::Elapsed, "", "10"),
            check(Kind::HeaderExists, "X-TEST", ""),
            check(Kind::HeaderContains, "x-test", "two"),
            check(Kind::BodyContains, "", "items"),
            check(Kind::JsonExists, "$.items[0].a/b~", ""),
            check(Kind::JsonEquals, "/items/0/a~1b~0", "null"),
            check(Kind::JsonEquals, "$.items[0].id", r#""12""#),
            check(Kind::JsonEquals, "$.items[0].id", "12"),
            check(Kind::JsonExists, "$.items[1]", ""),
            check(Kind::Elapsed, "", "9"),
        ];
        let reply = Received {
            status: StatusCode::CREATED,
            elapsed: Some(Duration::from_millis(10)),
            headers: &[
                ("X-Test".into(), "one".into()),
                ("x-test".into(), "two".into()),
            ],
            body: Ok(r#"{"items":[{"id":"12","a/b~":null}]}"#),
        };
        let report = Report::evaluate(&checks, reply);
        assert_eq!((report.passed, report.total), (8, 11));
        assert!(report.rows[8..]
            .iter()
            .all(|(_, v)| matches!(v, Verdict::Fail(_))));
    }

    #[test]
    fn incomplete_replies_skip_content_and_total_time_but_still_check_status() {
        let checks = [
            check(Kind::Status, "", "200"),
            check(Kind::Elapsed, "", "1000"),
            check(Kind::BodyContains, "", "prefix"),
            check(Kind::JsonExists, "$", ""),
        ];
        let report = Report::evaluate(
            &checks,
            Received {
                status: StatusCode::OK,
                elapsed: None,
                headers: &[],
                body: Err("正文已截断"),
            },
        );
        assert_eq!((report.passed, report.total), (1, 4));
        assert!(report.rows[1..]
            .iter()
            .all(|(_, v)| matches!(v, Verdict::Skipped(_))));
    }
}
