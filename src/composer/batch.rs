//! A batch is an immutable snapshot of the selected collection. The next
//! request starts only after the current response and its checks have finished.
use super::*;
use crate::dns::Overrides;
#[cfg(test)]
mod tests;

pub(crate) type BatchItem = (String, Result<Draft, String>);

struct Case {
    label: String,
    draft: Result<Draft, String>,
    checked: bool,
    target: Result<String, String>,
    result: Option<Result<Reply, String>>,
}

impl Case {
    fn mutating(&self) -> bool {
        self.draft
            .as_ref()
            .is_ok_and(|d| !matches!(d.method.trim(), "GET" | "HEAD" | "OPTIONS"))
    }

    fn passed(&self) -> bool {
        let Some(Ok(reply)) = &self.result else {
            return false;
        };
        let explicit_status = self
            .draft
            .as_ref()
            .is_ok_and(|d| d.assertions.iter().any(Assertion::expects_status));
        reply.read_error.is_none()
            && !reply.truncated
            && (reply.status.is_success() || explicit_status)
            && reply.report.passed == reply.report.total
    }

    fn prepare(&self, env: &environment::Profiles, dns: &Overrides) -> Result<Prepared, String> {
        let plan = env.prepare(self.draft.as_ref().map_err(Clone::clone)?)?;
        if plan.request.url().as_str().len() > 16 * 1024 {
            return Err("批量运行的目标 URL 最多允许 16 KiB。".into());
        }
        Ok(plan.resolve(dns))
    }
}

#[derive(Default, PartialEq, Eq, Debug)]
enum Phase {
    #[default]
    Setup,
    Running,
    Finished,
    Cancelled,
    Failed,
}

#[derive(Default, PartialEq, Eq, Debug)]
struct Totals {
    checked: usize,
    completed: usize,
    passed: usize,
    assertions: usize,
    asserted: usize,
}

pub(crate) struct Batch {
    items: Vec<Case>,
    env: environment::Profiles,
    dns: Overrides,
    confirm: bool,
    stop_on_error: bool,
    interval_ms: u64,
    phase: Phase,
    current: usize,
    pending: Option<Pending>,
    next_at: Instant,
    selected: usize,
    tab: ResponseTab,
}

impl Batch {
    pub fn new(items: Vec<BatchItem>, composer: &Composer) -> Self {
        Self::snapshot(
            items,
            composer.environments.saved.clone(),
            composer.dns.detached(),
        )
    }

    fn snapshot(items: Vec<BatchItem>, env: environment::Profiles, dns: Overrides) -> Self {
        let mut batch = Self {
            items: items
                .into_iter()
                .map(|(label, draft)| Case {
                    label,
                    checked: true,
                    draft,
                    target: Ok(String::new()),
                    result: None,
                })
                .collect(),
            env,
            dns,
            confirm: false,
            stop_on_error: false,
            interval_ms: 0,
            phase: Phase::Setup,
            current: 0,
            pending: None,
            next_at: Instant::now(),
            selected: 0,
            tab: ResponseTab::Body,
        };
        batch.preflight();
        batch
    }

    fn preflight(&mut self) {
        self.confirm = false;
        for item in &mut self.items {
            item.target = item
                .prepare(&self.env, &self.dns)
                .map(|request| request.destination());
            item.result = None;
        }
    }

    fn totals(&self) -> Totals {
        let mut totals = Totals::default();
        for item in self.items.iter().filter(|i| i.checked) {
            totals.checked += 1;
            if let Some(outcome) = &item.result {
                totals.completed += 1;
                totals.passed += usize::from(item.passed());
                if let Ok(reply) = outcome {
                    totals.assertions += reply.report.total;
                    totals.asserted += reply.report.passed;
                }
            }
        }
        totals
    }

    fn needs_confirm(&self) -> bool {
        self.items.iter().any(|c| c.checked && c.mutating())
    }

    fn ready(&self) -> bool {
        self.phase == Phase::Setup
            && self.items.iter().any(|c| c.checked)
            && !self.items.iter().any(|c| c.checked && c.target.is_err())
            && (!self.needs_confirm() || self.confirm)
    }

    fn start(&mut self) {
        if !self.ready() {
            return;
        }
        self.phase = Phase::Running;
        self.current = self.items.iter().position(|c| c.checked).unwrap();
        self.selected = self.current;
        self.tab = ResponseTab::Body;
        self.next_at = Instant::now();
    }

    pub fn running(&self) -> bool {
        self.phase == Phase::Running
    }

    pub fn stop(&mut self) {
        if self.running() {
            self.pending = None;
            self.phase = Phase::Cancelled;
        }
    }

    fn finish_item(&mut self, mut result: Result<Reply, String>) {
        if let Ok(reply) = &mut result {
            // Each response is checked at the editor's full capture limit.
            // Retain a smaller, UTF-8 safe preview for multi-request results.
            for text in [&mut reply.body, &mut reply.headers] {
                text.truncate(text.floor_char_boundary(32 * 1024));
                text.shrink_to_fit();
            }
            reply.preview_end = reply.body.len();
        }
        let item = &mut self.items[self.current];
        item.result = Some(result);
        let passed = item.passed();
        if self.selected == self.current {
            self.tab = if item
                .result
                .as_ref()
                .is_some_and(|r| r.as_ref().is_ok_and(|reply| reply.report.total > 0))
            {
                ResponseTab::Assertions
            } else {
                ResponseTab::Body
            };
        }
        let next = (self.current + 1..self.items.len()).find(|&i| self.items[i].checked);
        if let Some(index) = next {
            if !passed && self.stop_on_error {
                self.phase = Phase::Failed;
                return;
            }
            self.current = index;
            self.next_at = Instant::now() + Duration::from_millis(self.interval_ms);
        } else {
            self.phase = Phase::Finished;
        }
    }

    fn tick(&mut self, ctx: &Context) {
        if !self.running() {
            return;
        }
        if let Some(rx) = &mut self.pending {
            let result = match rx.try_recv() {
                Ok(done) => done,
                Err(oneshot::error::TryRecvError::Empty) => return,
                Err(oneshot::error::TryRecvError::Closed) => Err("请求任务意外结束。".into()),
            };
            self.pending = None;
            self.finish_item(result);
            ctx.request_repaint();
            return;
        }
        let wait = self.next_at.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            ctx.request_repaint_after(wait);
            return;
        }
        let plan = self.items[self.current].prepare(&self.env, &self.dns);
        match plan.and_then(|request| dispatch(request, ctx)) {
            Ok(rx) => self.pending = Some(rx),
            Err(error) => self.finish_item(Err(error)),
        }
        ctx.request_repaint();
    }

    fn setup(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label("环境");
            if self.env.selector(ui) {
                self.preflight();
            }
            ui.separator();
            ui.checkbox(&mut self.stop_on_error, "失败即停止");
            ui.label("间隔");
            ui.add(
                egui::DragValue::new(&mut self.interval_ms)
                    .range(0..=60_000)
                    .suffix(" ms"),
            );
        });
        ui.weak("按列表顺序直连目标，每项超时 30 秒，不跟随重定向。运行时使用此处选择的环境，编辑器保持原设置。");
        let mut all = self.items.iter().all(|i| i.checked);
        ui.horizontal(|ui| {
            if ui.checkbox(&mut all, "全选").changed() {
                for case in &mut self.items {
                    case.checked = all;
                }
                self.confirm = false;
            }
            ui.weak("接口  /  请求目标");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.weak("认证  ·  断言数  ·  顺序");
            });
        });
        ui.separator();
        let mut swap = None;
        let len = self.items.len();
        ScrollArea::vertical()
            .id_salt("collection_pick")
            .max_height(250.)
            .auto_shrink([false, false])
            .show_rows(ui, 25., len, |ui, rows| {
                for i in rows {
                    let item = &mut self.items[i];
                    ui.push_id(i, |ui| {
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut item.checked, "").changed() {
                                self.confirm = false;
                            }
                            ui.add_sized([175., 24.], Label::new(&item.label).truncate())
                                .on_hover_text(&item.label);
                            let (text, color) = match &item.target {
                                Ok(url) => (url, ui.visuals().text_color()),
                                Err(error) => (error, ui.visuals().error_fg_color),
                            };
                            ui.add_sized(
                                [(ui.available_width() - 222.).max(100.), 24.],
                                Label::new(RichText::new(text).color(color)).truncate(),
                            )
                            .on_hover_text(text);
                            let info = item.draft.as_ref().map_or(String::new(), |draft| {
                                format!(
                                    "{}  ·  {}",
                                    draft.auth.label(),
                                    draft.assertions.iter().filter(|a| a.enabled).count()
                                )
                            });
                            ui.add_sized([95., 24.], Label::new(info).truncate());
                            if ui
                                .add_enabled(i > 0, Button::new("↑"))
                                .on_hover_text("上移")
                                .clicked()
                            {
                                swap = Some((i, i - 1));
                            }
                            if ui
                                .add_enabled(i + 1 < len, Button::new("↓"))
                                .on_hover_text("下移")
                                .clicked()
                            {
                                swap = Some((i, i + 1));
                            }
                        });
                    });
                }
            });
        if let Some((i, j)) = swap {
            self.items.swap(i, j);
            self.confirm = false;
        }
        ui.separator();
        if self.items.iter().any(|c| c.checked && c.target.is_err()) {
            ui.colored_label(
                ui.visuals().error_fg_color,
                "请修正或取消勾选标红的接口。将鼠标悬停在错误上可查看原因。",
            );
        }
        if self.needs_confirm() {
            ui.checkbox(&mut self.confirm, "已核对目标，确认发送可能修改数据的请求");
        }
        ui.horizontal(|ui| {
            let total = self.totals().checked;
            if ui
                .add_enabled(
                    self.ready(),
                    Button::new(format!("开始运行  ·  {total} 项")),
                )
                .clicked()
            {
                self.start();
            }
            ui.weak("默认要求 2xx，配置状态码断言后以该断言为准。");
        });
    }

    fn results(&mut self, ui: &mut Ui) {
        let totals = self.totals();
        let heading = match self.phase {
            Phase::Setup => return,
            Phase::Running => "运行中",
            Phase::Cancelled => "已停止",
            Phase::Failed => "遇到失败，已停止",
            Phase::Finished => "已完成",
        };
        ui.horizontal(|ui| {
            ui.strong(heading);
            ui.label(format!(
                "{} / {} 项    通过 {}    失败 {}    未完成 {}    断言 {}/{}",
                totals.completed,
                totals.checked,
                totals.passed,
                totals.completed - totals.passed,
                totals.checked - totals.completed,
                totals.asserted,
                totals.assertions
            ));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.running() {
                    if ui.button("停止运行").clicked() {
                        self.stop();
                    }
                } else if ui.button("重新配置").clicked() {
                    self.phase = Phase::Setup;
                    self.preflight();
                }
            });
        });
        ui.add(egui::ProgressBar::new(
            totals.completed as f32 / totals.checked as f32,
        ));
        ui.weak(format!("{}   ·   逐项查看断言和响应，正文和响应头分别保留前 32 KiB。停止发送无法撤回已到达服务端的操作。",self.env.name()));
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(340., 330.),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(340.);
                    ScrollArea::vertical()
                        .id_salt("batch_status")
                        .max_height(330.)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for (i, item) in self
                                .items
                                .iter()
                                .enumerate()
                                .filter(|(_, item)| item.checked)
                            {
                                let (status, color) = match &item.result {
                                    Some(Ok(reply)) => {
                                        let passed = item.passed();
                                        (
                                            format!(
                                                "{}   {}   {}   断言 {}/{}",
                                                if passed { "通过" } else { "失败" },
                                                reply.status.as_u16(),
                                                format_duration(Some(reply.elapsed)),
                                                reply.report.passed,
                                                reply.report.total
                                            ),
                                            if passed {
                                                ACCENT
                                            } else {
                                                ui.visuals().error_fg_color
                                            },
                                        )
                                    }
                                    Some(Err(_)) => {
                                        ("发送失败".into(), ui.visuals().error_fg_color)
                                    }
                                    None if !self.running() => {
                                        ("未完成".into(), ui.visuals().weak_text_color())
                                    }
                                    None if self.current == i && self.pending.is_some() => {
                                        ("发送中…".into(), ACCENT)
                                    }
                                    _ => ("等待".into(), ui.visuals().weak_text_color()),
                                };
                                let short = match item.label.char_indices().nth(18) {
                                    Some((limit, _)) => format!("{}…", &item.label[..limit]),
                                    None => item.label.clone(),
                                };
                                let label = format!("{short}\n{status}");
                                if ui
                                    .add_sized(
                                        [ui.available_width(), 46.],
                                        Button::new(RichText::new(&label).color(color))
                                            .selected(self.selected == i)
                                            .wrap(),
                                    )
                                    .on_hover_text(&item.label)
                                    .clicked()
                                {
                                    self.selected = i;
                                    self.tab = match &item.result {
                                        Some(Ok(r)) if r.report.total > 0 => {
                                            ResponseTab::Assertions
                                        }
                                        _ => ResponseTab::Body,
                                    };
                                }
                            }
                        });
                },
            );
            ui.separator();
            let item = &self.items[self.selected];
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 330.),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_max_height(330.);
                    ui.push_id(("batch_detail", self.selected), |ui| {
                        ui.add(Label::new(RichText::new(&item.label).strong()).truncate())
                            .on_hover_text(&item.label);
                        ui.separator();
                        match &item.result {
                            Some(Ok(reply)) => reply.show(ui, &mut self.tab),
                            Some(Err(error)) => {
                                ui.colored_label(ui.visuals().error_fg_color, error);
                            }
                            None => {
                                if let Ok(target) = &item.target {
                                    ui.add(Label::new(target).truncate()).on_hover_text(target);
                                }
                            }
                        }
                    });
                },
            );
        });
    }

    /// Returns true when the user goes back to the collection browser.
    pub fn show(&mut self, ui: &mut Ui) -> bool {
        let mut back = false;
        ui.horizontal(|ui| {
            ui.heading("批量运行");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                back = ui
                    .add_enabled(!self.running(), Button::new("返回集合"))
                    .clicked();
            });
        });
        ui.separator();
        if self.phase == Phase::Setup {
            self.setup(ui);
        } else {
            self.results(ui);
        }
        self.tick(ui.ctx());
        back
    }
}
