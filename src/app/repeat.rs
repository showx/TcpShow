mod rpc;
mod runner;

#[cfg(test)]
mod tests;

use std::sync::{mpsc::TryRecvError, Arc};
use std::time::Duration;

use egui::{Button, Context, DragValue, Label, ProgressBar, RichText, Ui};
use egui_extras::{Column, TableBuilder};

use super::{method_color, ACCENT, AMBER, BLUE, GREEN, MUTED, RED, SURFACE};
use crate::inspector::ValidationKind;
use crate::store::{format_bytes, format_duration, Session, Store};
use runner::{Event, Options, Outcome, Target, Worker, MAX_CONCURRENCY, MAX_COUNT, MAX_MS, MIN_MS};

#[derive(Default)]
pub(super) struct Repeat {
    target: Option<Arc<Target>>,
    rpc: Option<rpc::Editor>,
    revalidate: Option<ValidationKind>,
    advanced: bool,
    hidden: bool,
    options: Options,
    confirmed: bool,
    worker: Option<Worker>,
    planned: usize,
    rows: Vec<Row>,
    stopped: bool,
    error: Option<String>,
}

struct Row {
    id: Option<u64>,
    outcome: Option<Outcome>,
}

impl Repeat {
    pub(super) fn open_rpc(
        &mut self,
        session: &Session,
        current: crate::grpc::descriptors::Current,
        n: usize,
    ) -> Result<(), String> {
        self.poll();
        if self.running() {
            return Err("请先等待当前发送完成或取消".into());
        }
        *self = Self {
            rpc: Some(rpc::Editor::new(session, current, n)?),
            options: Options {
                count: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        Ok(())
    }

    pub(super) fn open(&mut self, session: &Session, advanced: bool) -> Result<(), String> {
        self.poll();
        if self.running() {
            return Err("已有重复请求正在执行，请先取消或等待结束。".into());
        }
        *self = Self {
            target: Some(Arc::new(Target::new(session)?)),
            advanced,
            ..Default::default()
        };
        if !advanced {
            self.options.count = 1;
        }
        Ok(())
    }

    pub(super) fn open_validation(
        &mut self,
        session: &Session,
        kind: ValidationKind,
    ) -> Result<(), String> {
        self.open(session, false)?;
        self.revalidate = Some(kind);
        Ok(())
    }

    pub(super) fn take_validation(&mut self) -> Option<ValidationKind> {
        self.revalidate.take()
    }

    fn completed_validation(&self) -> Option<u64> {
        self.revalidate?;
        if self.running() || self.stopped || self.error.is_some() || self.planned != 1 {
            return None;
        }
        let row = self.rows.first()?;
        let result = row.outcome.as_ref()?;
        if result.cancelled || result.error.is_some() {
            return None;
        }
        row.id
    }

    pub(super) fn is_open(&self) -> bool {
        (self.target.is_some() || self.rpc.is_some()) && !self.hidden
    }

    pub(super) fn has_hidden_results(&self) -> bool {
        self.hidden && self.target.is_some()
    }

    pub(super) fn reopen(&mut self) {
        self.hidden = false;
    }

    pub(super) fn running(&self) -> bool {
        self.worker.is_some()
    }

    pub(super) fn cancel(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.stop.take();
            self.stopped = true;
        }
    }

    fn start(&mut self, store: &Arc<Store>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if self.running()
            || (self.revalidate.is_some() && !store.recording())
            || (!target.request.method().is_safe() && !self.confirmed)
        {
            return;
        }
        self.stopped = false;
        self.error = None;
        self.rows.clear();
        let options = self.options.bounded();
        self.planned = options.count;
        match Worker::start(target, options, store.clone()) {
            Ok(worker) => self.worker = Some(worker),
            Err(e) => self.error = Some(e),
        }
    }

    fn poll(&mut self) {
        while let Some(worker) = &self.worker {
            match worker.events.try_recv() {
                Ok(Event::Started(id)) => self.rows.push(Row { id, outcome: None }),
                Ok(Event::Finished(index, outcome)) => self.rows[index].outcome = Some(outcome),
                Ok(Event::End(result)) => {
                    self.error = result.err();
                    self.worker = None;
                    self.confirmed = false;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("重复请求任务意外中断。".into());
                    self.worker = None;
                    self.confirmed = false;
                }
            }
        }
    }

    pub(super) fn show(&mut self, ctx: &Context, store: &Arc<Store>) -> Option<u64> {
        self.poll();
        if self.running() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.hidden {
            return None;
        }
        if let Some(id) = self.completed_validation() {
            self.hidden = true;
            return Some(id);
        }
        if let Some(editor) = self.rpc.as_mut().filter(|r| !r.reviewing) {
            let mut open = true;
            if let Some(target) = editor.show(ctx, &mut open) {
                self.target = Some(target);
                self.confirmed = false;
                self.planned = 0;
                self.error = None;
            }
            if !open {
                *self = Self::default();
            }
            return None;
        }
        let target = self.target.clone()?;
        let mut open = true;
        let mut locate = None;
        let title = if self.revalidate.is_some() {
            "重发并校验"
        } else if self.rpc.is_some() {
            "核对并重发 RPC"
        } else if self.advanced {
            "高级重复请求"
        } else {
            "重复请求"
        };
        let size = egui::vec2(720.0, 440.0);
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .min_size([610.0, 385.0])
            .default_size(size)
            .default_pos(ctx.screen_rect().center() - size * 0.5 - egui::vec2(7.0, 26.0))
            .show(ctx, |ui| {
                ui.set_min_size(ui.available_size());
                let method = target.request.method();
                let url = target.request.url().as_str();
                ui.horizontal(|ui| {
                    ui.weak(format!("来源 #{}", target.source));
                    ui.colored_label(method_color(method.as_str()), RichText::new(method.as_str()).strong());
                    ui.add(Label::new(RichText::new(url).monospace()).truncate()).on_hover_text(url);
                });
                ui.label("仅向已获授权的目标发送。直连并验证 HTTPS，每次超时 30 秒，不跟随重定向，不重试。");
                ui.weak(format!("正文 {}。已移除 Authorization、Cookie 和常见密钥头，其他字段仍可能包含敏感信息。", format_bytes(target.body().len() as u64)));
                ui.separator();
                let running = self.running();
                if self.revalidate.is_some() {
                    if store.recording() {
                        ui.weak("确认后只发送一次，完成后自动定位新响应并校验。");
                    } else {
                        ui.colored_label(AMBER, "请先恢复录制，以便校验新响应。");
                    }
                }
                if let Some(changed) = target.rpc_changes {
                    ui.horizontal(|ui| {
                        ui.strong(format!("修改 {changed} 条消息 · 发送整次调用"));
                        if ui.add_enabled(!running, Button::new("返回编辑")).clicked() {
                            if let Some(editor) = &mut self.rpc { editor.reviewing = false; }
                            self.target = None;
                            self.confirmed = false;
                        }
                    });
                }
                ui.add_enabled_ui(!running, |ui| {
                    if self.advanced {
                        self.settings(ui);
                    }
                    if !method.is_safe() {
                        ui.checkbox(&mut self.confirmed, RichText::new("此操作可能修改服务器数据，我已确认可重复执行").color(AMBER));
                    }
                });
                ui.horizontal(|ui| {
                    if running {
                        if ui.add_enabled(!self.stopped, Button::new(if self.stopped { "正在取消…" } else { "取消发送" })).clicked() {
                            self.cancel();
                        }
                        ui.weak("关闭窗口也会取消，已发出的操作无法撤回。");
                    } else {
                        let label = format!("开始发送 · {} 次", self.options.count);
                        let start = Button::new(RichText::new(label).strong().color(SURFACE)).fill(ACCENT);
                        let ready = (method.is_safe() || self.confirmed) && (self.revalidate.is_none() || store.recording());
                        if ui.add_enabled(ready, start).clicked() {
                            self.start(store);
                            ctx.request_repaint();
                        }
                    }
                    if !store.recording() {
                        ui.colored_label(AMBER, "录制已暂停，新请求不写入会话列表");
                    } else if !running {
                        ui.weak("点击会话编号定位，可从「工具」返回结果");
                    }
                });
                if let Some(error) = &self.error {
                    ui.colored_label(RED, error);
                }
                ui.separator();
                if self.planned == 0 {
                    ui.strong("保留的请求头");
                    if target.request.headers().is_empty() {
                        ui.weak("无额外请求头。Host 和正文长度由客户端设置。");
                    } else {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for (name, value) in target.request.headers() {
                                let value = String::from_utf8_lossy(value.as_bytes());
                                let text = format!("{name}: {value}");
                                ui.add(Label::new(RichText::new(&text).monospace()).truncate())
                                    .on_hover_text(text);
                            }
                        });
                    }
                } else {
                    self.summary(ui);
                    locate = self.table(ui, store);
                }
            });
        if !open {
            self.cancel();
            self.target = None;
            self.rpc = None;
            self.revalidate = None;
        } else if locate.is_some() {
            // Reveal the selected session without discarding the report.
            self.hidden = true;
        }
        locate
    }

    fn settings(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let options = &mut self.options;
            ui.label("总次数");
            ui.add(DragValue::new(&mut options.count).range(1..=MAX_COUNT))
                .on_hover_text(format!("1 至 {MAX_COUNT} 次"));
            ui.label("并发上限");
            ui.add(
                DragValue::new(&mut options.concurrency)
                    .range(1..=options.count.min(MAX_CONCURRENCY)),
            )
            .on_hover_text(format!("同时最多 {MAX_CONCURRENCY} 个请求"));
            ui.label("发送间隔");
            ui.add(
                DragValue::new(&mut options.interval_ms)
                    .speed(10.0)
                    .range(MIN_MS..=MAX_MS)
                    .suffix(" ms"),
            )
            .on_hover_text(format!(
                "相邻请求开始时间的最小间隔，{MIN_MS} 至 {MAX_MS} 毫秒"
            ));
            *options = options.bounded();
        });
    }

    fn summary(&self, ui: &mut Ui) {
        let mut success = 0;
        let mut cancelled = 0;
        let mut errors = 0;
        let mut times = Vec::new();
        for result in self.rows.iter().filter_map(|r| r.outcome.as_ref()) {
            if result.cancelled {
                cancelled += 1;
            } else if result.error.is_some() {
                errors += 1;
            } else {
                if (200..300).contains(&result.status)
                    && (self.rpc.is_none() || result.grpc_status == Some(0))
                {
                    success += 1;
                }
                times.push(result.elapsed);
            }
        }
        let done = times.len() + cancelled + errors;
        let state = if self.running() {
            format!(
                "进行中 {} · 等待 {}",
                self.rows.len() - done,
                self.planned - self.rows.len()
            )
        } else if self.error.is_some() {
            "任务中断".into()
        } else if self.stopped {
            format!("已停止 · 未发送 {}", self.planned - self.rows.len())
        } else {
            "已完成".into()
        };
        ui.add(
            ProgressBar::new(done as f32 / self.planned as f32)
                .text(format!("{done} / {}     {state}", self.planned)),
        );
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                GREEN,
                format!(
                    "{}  {success}",
                    if self.rpc.is_some() {
                        "RPC 成功"
                    } else {
                        "2xx"
                    }
                ),
            );
            ui.colored_label(AMBER, format!("其他状态  {}", times.len() - success));
            ui.colored_label(RED, format!("传输失败  {errors}"));
            ui.colored_label(MUTED, format!("已取消  {cancelled}"));
            if !times.is_empty() {
                ui.separator();
                let avg = times.iter().sum::<Duration>() / times.len() as u32;
                ui.label(format!(
                    "平均 {}   最快 {}   最慢 {}",
                    format_duration(Some(avg)),
                    format_duration(times.iter().min().copied()),
                    format_duration(times.iter().max().copied())
                ))
                .on_hover_text("仅统计完整接收的响应，包含非 2xx 状态");
            }
        });
    }

    fn table(&self, ui: &mut Ui, store: &Store) -> Option<u64> {
        let mut locate = None;
        TableBuilder::new(ui)
            .striped(true)
            .auto_shrink([false, false])
            .column(Column::exact(40.0))
            .column(Column::exact(82.0))
            .column(Column::exact(75.0))
            .column(Column::exact(80.0))
            .column(Column::exact(92.0))
            .column(Column::remainder().clip(true))
            .header(23.0, |mut row| {
                for label in ["序号", "实时会话", "状态", "耗时", "接收大小", "说明"]
                {
                    row.col(|ui| {
                        ui.strong(label);
                    });
                }
            })
            .body(|body| {
                body.rows(24.0, self.rows.len(), |mut row| {
                    let i = row.index();
                    let entry = &self.rows[i];
                    row.col(|ui| {
                        ui.label((i + 1).to_string());
                    });
                    row.col(|ui| {
                        if let Some(id) = entry.id {
                            if store.inspect(id, |_| ()).is_none() {
                                ui.weak("已移除");
                            } else if ui.link(format!("#{id}")).clicked() {
                                locate = Some(id);
                            }
                        } else {
                            ui.weak("未录制");
                        }
                    });
                    let Some(result) = &entry.outcome else {
                        row.col(|ui| {
                            ui.weak(if self.running() {
                                "进行中"
                            } else {
                                "中断"
                            });
                        });
                        return;
                    };
                    row.col(|ui| {
                        let color = match result.status {
                            200..=299 => GREEN,
                            300..=399 => BLUE,
                            400..=499 => AMBER,
                            _ => RED,
                        };
                        if result.cancelled {
                            ui.weak("已取消");
                        } else if result.status == 0 {
                            ui.colored_label(RED, "失败");
                        } else {
                            ui.colored_label(color, result.status.to_string());
                        }
                    });
                    row.col(|ui| {
                        ui.label(format_duration(Some(result.elapsed)));
                    });
                    row.col(|ui| {
                        ui.label(format_bytes(result.size));
                    });
                    row.col(|ui| {
                        if let Some(err) = &result.error {
                            ui.add(Label::new(RichText::new(err).color(RED)).truncate())
                                .on_hover_text(err);
                        } else if self.rpc.is_some() {
                            if let Some(code) = result.grpc_status {
                                ui.colored_label(
                                    if code == 0 { GREEN } else { RED },
                                    format!("gRPC {code} · {}", crate::grpc::status_name(code)),
                                );
                            } else {
                                ui.colored_label(AMBER, "未收到有效的 grpc-status");
                            }
                        } else if let Ok(status) = http::StatusCode::from_u16(result.status) {
                            ui.add(Label::new(status.canonical_reason().unwrap_or("")).truncate());
                        }
                    });
                });
            });
        locate
    }
}
