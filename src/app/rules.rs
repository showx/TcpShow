use std::io::Read;

use egui::{Align, Button, ComboBox, Context, Label, Layout, RichText, ScrollArea, TextEdit, Ui};
use http::Uri;

use super::{ACCENT, AMBER, BORDER, MUTED, RED, SURFACE};
use crate::rules::{
    location::Location,
    rewrite::{Mode, Rewrite, Target},
    Action, Config, Group, Kind, Rule, Runtime, MAX_FILE,
};

// Only Apply publishes changes to the proxy. A rule opened from a session has
// an exact location and never copies the query, headers or body into its draft.
#[derive(Default)]
pub(super) struct RulesPanel {
    draft: Option<Config>,
    tab: Kind,
    selected: [usize; Kind::COUNT],
    op: usize,
    error: Option<String>,
    raise: bool,
}

impl RulesPanel {
    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn open(&mut self, runtime: &Runtime, tab: Kind, uri: Option<&Uri>) {
        self.tab = tab;
        self.raise = true;
        self.op = 0;
        self.error = None;
        let config = self
            .draft
            .get_or_insert_with(|| (*runtime.snapshot()).clone());
        let group = config.group_mut(tab);
        if let Some(uri) = uri {
            let loc = Location::from_uri(uri);
            let index = group
                .rules
                .iter()
                .position(|rule| rule.locations.contains(&loc));
            if let Some(index) = index.filter(|_| tab == Kind::Breakpoint) {
                self.selected[tab as usize] = index;
                group.rules[index].enabled = true;
            } else {
                group.rules.push(Rule::new(tab, Some(uri)));
                self.selected[tab as usize] = group.rules.len() - 1;
            }
            group.enabled = true;
        }
    }

    pub(super) fn button(&mut self, ui: &mut Ui, runtime: &Runtime) {
        let config = runtime.snapshot();
        let active = Kind::ALL.into_iter().filter(|&t| config.active(t)).count();
        let label = if active > 0 {
            RichText::new(format!("● 代理规则 · {active}")).color(AMBER)
        } else {
            RichText::new("代理规则")
        };
        ui.menu_button(label, |ui| {
            for kind in Kind::ALL {
                let title = if config.active(kind) {
                    format!("● {}…", kind.label())
                } else {
                    format!("{}…", kind.label())
                };
                if ui.button(title).clicked() {
                    self.open(runtime, kind, None);
                    ui.close_menu();
                }
            }
            ui.separator();
            if ui
                .add_enabled(active > 0, Button::new("停用所有代理规则"))
                .clicked()
            {
                let result = runtime.disable_all();
                if let Some(draft) = &mut self.draft {
                    draft.disable();
                }
                if let Err(error) = result {
                    self.open(runtime, self.tab, None);
                    self.error = Some(error);
                }
                ui.close_menu();
            }
        });
    }

    pub(super) fn show(&mut self, ctx: &Context, runtime: &Runtime) -> bool {
        let Some(config) = &mut self.draft else {
            return false;
        };
        let mut keep = true;
        let mut applied = false;
        let mut cancelled = false;
        let screen = ctx.screen_rect();
        let size = egui::vec2(854.0, 520.0).min(screen.size() - egui::vec2(56.0, 104.0));
        let window = egui::Window::new("代理规则")
            .open(&mut keep)
            .collapsible(false)
            .resizable(true)
            .default_size(size)
            .min_size([730.0, 380.0])
            .default_pos(screen.center() - size * 0.5);
        let win = window.show(ctx, |ui| {
            tabs(
                ui,
                runtime,
                config,
                &mut self.tab,
                &mut self.selected,
                &mut self.op,
                &mut self.error,
            );
            let selected = &mut self.selected[self.tab as usize];
            rule_settings(
                ui,
                config,
                self.tab,
                selected,
                &mut self.op,
                self.error.is_some(),
            );
            ui.separator();
            if let Some(err) = &self.error {
                ui.add(Label::new(RichText::new(err).color(RED)).truncate())
                    .on_hover_text(err);
            }
            ui.horizontal(|ui| {
                if runtime.autosaves() {
                    ui.weak("应用时以明文自动保存到本机，重启恢复启用状态。暂停录制仍执行规则。")
                        .on_hover_text("规则以明文保存在 TcpShow/proxy-rules.json 中，可能包含本机路径或敏感字段。");
                } else {
                    ui.colored_label(AMBER, "本次运行无法自动保存，请手动导出需要保留的规则。");
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            Button::new(RichText::new("应用规则").strong().color(SURFACE))
                                .fill(ACCENT),
                        )
                        .clicked()
                    {
                        match runtime.install(config.clone()) {
                            Ok(()) => applied = true,
                            Err(err) => self.error = Some(err),
                        }
                    }
                    cancelled = ui.button("取消").clicked();
                });
            });
        });
        if let Some(win) = win {
            if std::mem::take(&mut self.raise) {
                ctx.move_to_top(win.response.layer_id);
            }
        }
        if applied || cancelled || !keep {
            self.draft = None;
        }
        applied
    }
}

fn tabs(
    ui: &mut Ui,
    runtime: &Runtime,
    config: &mut Config,
    tab: &mut Kind,
    selected: &mut [usize; Kind::COUNT],
    op: &mut usize,
    error: &mut Option<String>,
) {
    ui.horizontal_wrapped(|ui| {
        for kind in Kind::ALL {
            let n = config.group(kind).rules.len();
            let text = if n == 0 {
                kind.label().to_owned()
            } else {
                format!("{} · {n}", kind.label())
            };
            let color = if config.active(kind) {
                ACCENT
            } else {
                ui.visuals().text_color()
            };
            if ui
                .selectable_value(tab, kind, RichText::new(text).color(color))
                .changed()
            {
                *op = 0;
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.menu_button("配置文件", |ui| {
                ui.set_max_width(250.0);
                ui.weak("导出的 JSON 为明文，可能包含敏感字段。");
                if ui.button("导出全部规则…").clicked() {
                    *error = export(runtime, config).err();
                    ui.close_menu();
                }
                ui.separator();
                ui.weak("导入会替换草稿，导入的规则默认停用。");
                if ui.button("导入规则…").clicked() {
                    match import() {
                        Ok(Some(replacement)) => {
                            *config = replacement;
                            *selected = [0; Kind::COUNT];
                            *op = 0;
                            *error = None;
                        }
                        Ok(None) => {}
                        Err(err) => *error = Some(err),
                    }
                    ui.close_menu();
                }
            });
        });
    });
}

fn rule_settings(
    ui: &mut Ui,
    config: &mut Config,
    kind: Kind,
    selected: &mut usize,
    op: &mut usize,
    has_error: bool,
) {
    ui.separator();

    let group = config.group_mut(kind);
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut group.enabled, format!("启用 {}", kind.label()));
        ui.separator();
        ui.weak(match kind {
            Kind::Breakpoint => "命中后弹出待处理队列，可执行修改、放行或终止。",
            Kind::Local => "用本机文件代替上游响应。文件不存在时回源。",
            Kind::Remote => "将请求转发到另一台服务器，客户端地址保持不变。",
            Kind::Rewrite => "匹配任一位置后，按顺序执行已勾选的操作。",
            Kind::Block => "匹配的位置将收到 403 响应，请求不会转发给上游。",
            Kind::Recording => "仅控制会话录制。排除优先于包含，不会拦截请求。",
        });
    });
    ui.separator();
    let height = (ui.available_height() - if has_error { 85.0 } else { 56.0 }).max(210.0);

    ui.horizontal_top(|ui| {
        ui.set_height(height);
        ui.allocate_ui_with_layout(
            egui::vec2(210.0, height),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(210.0);
                if list(ui, group, kind, selected, height) {
                    *op = 0;
                }
            },
        );
        ui.separator();
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), height),
            Layout::top_down(Align::Min),
            |ui| {
                let available = ui.available_width();
                ui.set_width(available);
                ScrollArea::vertical()
                    .id_salt(("edit-rule", kind as usize, *selected))
                    .auto_shrink([false, false])
                    .max_height(height)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if let Some(rule) = group.rules.get_mut(*selected) {
                            ui.push_id((kind as usize, *selected), |ui| editor(ui, rule, op));
                        } else {
                            ui.add_space(36.0);
                            ui.vertical_centered(|ui| {
                                ui.heading(format!("还没有 {} 规则", kind.label()));
                                ui.weak("点击左侧「添加」，或右键会话、结构树中的主机来创建。");
                            });
                        }
                    });
            },
        );
    });
}

fn list(ui: &mut Ui, group: &mut Group, kind: Kind, index: &mut usize, height: f32) -> bool {
    *index = (*index).min(group.rules.len().saturating_sub(1));
    let mut changed = false;
    ui.horizontal(|ui| {
        if ui.button("＋ 添加").clicked() {
            group.rules.push(Rule::new(kind, None));
            group.enabled = true;
            *index = group.rules.len() - 1;
            changed = true;
        }
        if ui
            .add_enabled(!group.rules.is_empty(), Button::new("复制"))
            .clicked()
        {
            let copy = group.rules[*index].clone();
            group.rules.insert(*index + 1, copy);
            *index += 1;
            changed = true;
        }
        if ui
            .add_enabled(!group.rules.is_empty(), Button::new("移除"))
            .clicked()
        {
            group.rules.remove(*index);
            *index = (*index).min(group.rules.len().saturating_sub(1));
            changed = true;
        }
    });
    egui::Frame::new()
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .inner_margin(5)
        .corner_radius(6)
        .show(ui, |ui| {
            ui.set_width(198.0);
            ScrollArea::vertical()
                .id_salt(("rules", kind as usize))
                .auto_shrink([false, false])
                .max_height((height - 88.0).max(100.0))
                .show(ui, |ui| {
                    for (i, rule) in group.rules.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut rule.enabled, "");
                            let label = rule.label();
                            let row = ui.add(Button::new(label).selected(*index == i).truncate());
                            if row.clicked() {
                                *index = i;
                                changed = true;
                            }
                            row.on_hover_text(
                                rule.locations
                                    .iter()
                                    .map(Location::to_string)
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                            );
                        });
                    }
                });
        });
    ui.horizontal(|ui| {
        if ui
            .add_enabled(*index > 0, Button::new("上移").small())
            .clicked()
        {
            group.rules.swap(*index, *index - 1);
            *index -= 1;
        }
        if ui
            .add_enabled(*index + 1 < group.rules.len(), Button::new("下移").small())
            .clicked()
        {
            group.rules.swap(*index, *index + 1);
            *index += 1;
        }
        ui.weak(format!("{} 条", group.rules.len()));
    });
    changed
}

fn editor(ui: &mut Ui, rule: &mut Rule, op: &mut usize) {
    ui.horizontal(|ui| {
        ui.label("名称");
        ui.add(
            TextEdit::singleline(&mut rule.name)
                .hint_text("可选，默认显示主机和路径")
                .char_limit(80)
                .desired_width(f32::INFINITY),
        );
    });
    let can_add = matches!(
        rule.action,
        Action::Rewrite(_) | Action::Block | Action::Recording { .. }
    );
    ui.horizontal(|ui| {
        ui.strong("匹配位置");
        if can_add && ui.small_button("添加位置").clicked() {
            rule.locations.push(Location::default());
        }
        ui.weak("主机和路径支持 *，忽略查询参数");
    });
    let mut remove = None;
    let multiple = rule.locations.len() > 1;
    for (i, loc) in rule.locations.iter_mut().enumerate() {
        ui.push_id(("location", i), |ui| {
            ui.horizontal(|ui| {
                ComboBox::from_id_salt("scheme")
                    .width(82.0)
                    .selected_text(if loc.scheme.is_empty() {
                        "任意协议"
                    } else {
                        &loc.scheme
                    })
                    .show_ui(ui, |ui| {
                        for (key, text) in [("", "任意协议"), ("http", "http"), ("https", "https")]
                        {
                            ui.selectable_value(&mut loc.scheme, key.to_owned(), text);
                        }
                    });
                let w = ui.available_width() - if multiple { 110.0 } else { 82.0 };
                ui.add(
                    TextEdit::singleline(&mut loc.host)
                        .hint_text("主机，如 *.example.test")
                        .char_limit(300)
                        .desired_width(w.max(90.0)),
                );
                ui.add(
                    TextEdit::singleline(&mut loc.port)
                        .hint_text("端口")
                        .char_limit(5)
                        .desired_width(50.0),
                );
                if multiple && ui.small_button("×").clicked() {
                    remove = Some(i);
                }
            });
            ui.add(
                TextEdit::singleline(&mut loc.path)
                    .hint_text("路径，如 /api/*，留空匹配所有路径")
                    .char_limit(2048)
                    .desired_width(f32::INFINITY),
            );
        });
    }
    if let Some(i) = remove {
        rule.locations.remove(i);
    }
    ui.separator();
    match &mut rule.action {
        Action::Stop { request, response } => {
            ui.strong("暂停阶段");
            ui.horizontal(|ui| {
                ui.checkbox(request, "发送请求前");
                ui.checkbox(response, "返回响应前");
            });
            ui.weak("每条最多等待 120 秒，超时按原样放行。停用全部断点会放行队列。");
        }
        Action::Local(path) => {
            ui.strong("映射到本机");
            ui.add(
                TextEdit::singleline(path)
                    .desired_width(f32::INFINITY)
                    .hint_text("本地文件或目录的绝对路径"),
            );
            ui.horizontal(|ui| {
                if ui.button("选择文件…").clicked() {
                    if let Some(file) = rfd::FileDialog::new().pick_file() {
                        *path = file.display().to_string();
                    }
                }
                if ui.button("选择目录…").clicked() {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        *path = dir.display().to_string();
                    }
                }
            });
            ui.weak("目录映射会保留匹配前缀后的相对路径。单个文件上限 16 MiB。");
            ui.colored_label(
                AMBER,
                "连接到代理的设备也能访问匹配的文件。只选择专用测试目录。",
            );
        }
        Action::Remote(to) => {
            ui.strong("映射到远程地址");
            ui.add(
                TextEdit::singleline(to)
                    .desired_width(f32::INFINITY)
                    .hint_text("https://dev.example.test/v2/")
                    .char_limit(4096),
            );
            ui.weak("只填协议和主机会保留原路径。映射目录时请在目标路径末尾加 /。");
            ui.colored_label(
                AMBER,
                "跨源会移除 Cookie、Authorization 等常见凭据头，仍会转发查询参数和正文。",
            );
        }
        Action::Rewrite(ops) => rewrite(ui, ops, op),
        Action::Block => {
            ui.strong("阻止转发");
            ui.weak("匹配此规则的任一位置时，代理会向客户端返回 HTTP 403。");
            ui.colored_label(AMBER, "请检查主机和路径范围，避免拦截无关流量。");
        }
        Action::Recording { include } => {
            ui.strong("录制方式");
            ui.horizontal(|ui| {
                ui.radio_value(include, true, "包含这些位置");
                ui.radio_value(include, false, "排除这些位置");
            });
            ui.weak("启用包含规则后，只录制符合任一包含规则的位置。");
            ui.weak("排除规则始终优先。仅启用排除规则时，其他位置照常录制。");
        }
    }
}

fn rewrite(ui: &mut Ui, ops: &mut Vec<Rewrite>, index: &mut usize) {
    *index = (*index).min(ops.len().saturating_sub(1));
    ui.horizontal_wrapped(|ui| {
        ui.strong("重写操作");
        ComboBox::from_id_salt("ops")
            .width(150.0)
            .selected_text(ops.get(*index).map_or("选择操作".to_owned(), |op| {
                format!(
                    "{}. {} · {}",
                    *index + 1,
                    op.target.label(),
                    op.mode.label()
                )
            }))
            .show_ui(ui, |ui| {
                for (i, op) in ops.iter().enumerate() {
                    ui.selectable_value(
                        index,
                        i,
                        format!(
                            "{}. {} · {}{}",
                            i + 1,
                            op.target.label(),
                            op.mode.label(),
                            if op.enabled { "" } else { "（停用）" }
                        ),
                    );
                }
            });
        if ui.small_button("添加").clicked() {
            ops.push(Rewrite::default());
            *index = ops.len() - 1;
        }
        if ui
            .add_enabled(*index > 0, Button::new("上移").small())
            .clicked()
        {
            ops.swap(*index, *index - 1);
            *index -= 1;
        }
        if ui
            .add_enabled(*index + 1 < ops.len(), Button::new("下移").small())
            .clicked()
        {
            ops.swap(*index, *index + 1);
            *index += 1;
        }
        if ui
            .add_enabled(ops.len() > 1, Button::new("移除").small())
            .clicked()
        {
            ops.remove(*index);
            *index = (*index).min(ops.len() - 1);
        }
    });
    let Some(op) = ops.get_mut(*index) else {
        return;
    };
    ui.push_id(("op", *index), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut op.enabled, "启用");
            let prev = op.target;
            ComboBox::from_id_salt("target")
                .width(100.0)
                .selected_text(op.target.label())
                .show_ui(ui, |ui| {
                    for kind in Target::ALL {
                        ui.selectable_value(&mut op.target, kind, kind.label());
                    }
                });
            if prev != op.target {
                if !op.target.named() {
                    op.mode = if op.target == Target::Status {
                        Mode::Set
                    } else {
                        Mode::Replace
                    };
                }
                if op.target == Target::Status {
                    op.response = true;
                    op.request = false;
                }
                if matches!(op.target, Target::Path | Target::Url | Target::Query) {
                    op.request = true;
                    op.response = false;
                }
            }
            ComboBox::from_id_salt("mode")
                .width(90.0)
                .selected_text(op.mode.label())
                .show_ui(ui, |ui| {
                    for mode in [Mode::Set, Mode::Replace, Mode::Add, Mode::Remove] {
                        if op.target.named() || matches!(mode, Mode::Set | Mode::Replace) {
                            ui.selectable_value(&mut op.mode, mode, mode.label());
                        }
                    }
                });
            if matches!(op.target, Target::Header | Target::Body) {
                ui.checkbox(&mut op.request, "请求");
                ui.checkbox(&mut op.response, "响应");
            }
        });
        if op.target.named() {
            ui.add(
                TextEdit::singleline(&mut op.key)
                    .desired_width(f32::INFINITY)
                    .hint_text(if op.target == Target::Query {
                        "参数名，如 page"
                    } else {
                        "消息头名称，如 X-Debug"
                    })
                    .char_limit(512),
            );
        }
        if op.mode == Mode::Replace {
            ui.add(
                TextEdit::singleline(&mut op.find)
                    .desired_width(f32::INFINITY)
                    .hint_text("查找内容")
                    .char_limit(2048),
            );
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut op.regex, "正则表达式");
                ui.checkbox(&mut op.all, "全部替换");
                if op.regex {
                    ui.weak("可用 $1、$2 引用捕获组");
                }
            });
        }
        if op.mode != Mode::Remove {
            let field = if op.target == Target::Body {
                TextEdit::multiline(&mut op.value).desired_rows(3)
            } else {
                TextEdit::singleline(&mut op.value)
            };
            ui.add(
                field
                    .char_limit(65536)
                    .desired_width(f32::INFINITY)
                    .hint_text(if op.target == Target::Status {
                        "新状态码，如 200"
                    } else {
                        "新值或替换文本"
                    }),
            );
        }
        if op.target == Target::Body {
            ui.colored_label(MUTED, "仅处理 2 MiB 内可解码的 UTF-8 正文，跳过实时流。");
        }
    });
}

fn import() -> Result<Option<Config>, String> {
    let Some(path) = rfd::FileDialog::new()
        .add_filter("TcpShow 代理规则", &["json"])
        .pick_file()
    else {
        return Ok(None);
    };
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_FILE + 1).read_to_end(&mut data))
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > MAX_FILE {
        return Err("规则文件超过 2 MiB".into());
    }
    Config::imported(&data).map(Some)
}

fn export(runtime: &Runtime, config: &Config) -> Result<(), String> {
    let Some(path) = rfd::FileDialog::new()
        .set_file_name("TcpShow-rules.json")
        .add_filter("TcpShow 代理规则", &["json"])
        .save_file()
    else {
        return Ok(());
    };
    runtime.export(config, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_rules_start_inactive_and_invalid_edits_keep_the_old_config() {
        let runtime = Runtime::default();
        let uri = "https://api.example.test/items".parse().unwrap();
        let mut config = Config::default();
        let group = config.group_mut(Kind::Remote);
        group.enabled = true;
        let mut rule = Rule::new(Kind::Remote, Some(&uri));
        rule.action = Action::Remote("https://dev.example.test".into());
        group.rules.push(rule);
        runtime.install(config.clone()).unwrap();
        let mut draft = Config::imported(&serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(!draft.active(Kind::Remote));
        assert_eq!(draft.group(Kind::Remote).rules.len(), 1);
        draft.group_mut(Kind::Remote).rules[0].action = Action::Remote("invalid".into());
        assert!(runtime.install(draft).is_err());
        let active = runtime.snapshot();
        assert!(active.active(Kind::Remote));
        assert!(
            matches!(active.matches(Kind::Remote, &uri).next(), Some((Action::Remote(to), _)) if to == "https://dev.example.test")
        );
    }

    #[test]
    fn session_rule_drafts_fit_the_smallest_window_and_apply_on_click() {
        use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect};
        let ctx = Context::default();
        super::super::install_fonts(&ctx);
        super::super::apply_style(&ctx);
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("proxy-rules.json");
        let (runtime, warning) = Runtime::load(path.clone());
        assert!(warning.is_none());
        let mut panel = RulesPanel::default();
        let uri = "https://api.example.test/items?private=1".parse().unwrap();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(960.0, 600.0));
        for kind in Kind::ALL {
            panel.open(&runtime, kind, Some(&uri));
            let group = panel.draft.as_mut().unwrap().group_mut(kind);
            assert!(group.enabled);
            let rule = group.rules.first_mut().unwrap();
            assert_eq!(
                rule.locations[0].to_string(),
                "https://api.example.test:443/items"
            );
            match &mut rule.action {
                Action::Local(path) => *path = std::env::temp_dir().display().to_string(),
                Action::Remote(to) => *to = "https://dev.example.test".into(),
                Action::Rewrite(ops) => ops[0].key = "x-test".into(),
                _ => {}
            }
            assert!(!runtime.snapshot().active(kind));
            let mut frame = |events| {
                let input = RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                };
                ctx.run(input, |ctx| {
                    panel.show(ctx, &runtime);
                })
            };
            let mut previous = None;
            for i in 0..10 {
                let shapes = frame(Vec::new()).shapes;
                if i < 4 {
                    continue;
                }
                let settings = shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t) if t.galley.text() == "配置文件" => {
                            Some(Rect::from_min_size(t.pos, t.galley.size()))
                        }
                        _ => None,
                    })
                    .unwrap();
                assert!(
                    screen.contains_rect(settings),
                    "{kind:?} menu outside screen: {settings:?}"
                );
                let rect = shapes
                    .into_iter()
                    .find_map(|s| match s.shape {
                        egui::Shape::Text(t) if t.galley.text() == "应用规则" => {
                            Some(Rect::from_min_size(t.pos, t.galley.size()))
                        }
                        _ => None,
                    })
                    .unwrap();
                assert!(
                    screen.contains_rect(rect),
                    "{kind:?} footer outside screen: {rect:?}"
                );
                if let Some(old) = previous {
                    assert_eq!(old, rect, "{kind:?} window resized without interaction");
                }
                previous = Some(rect);
            }
            let pos = previous.unwrap().center();
            for pressed in [false, true, false] {
                frame(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ]);
            }
            assert!(!panel.is_open(), "{kind:?}");
            assert!(runtime.snapshot().active(kind));
            let (reopened, warning) = Runtime::load(path.clone());
            assert!(warning.is_none());
            assert!(reopened.snapshot().active(kind));
        }
    }
}
