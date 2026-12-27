//! Optional, incremental archiving of the live capture. Closing the window does
//! not stop the timer. Neither the chosen destination nor the timer is persisted.
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context as _, Result};
use egui::{Button, Context, DragValue, Label, RichText};
use time::OffsetDateTime;

use super::{ACCENT, AMBER, RED, SURFACE};
use crate::store::Store;

struct Timer {
    since: OffsetDateTime,
    due: Instant,
}

#[derive(Default)]
struct Batch {
    saved: HashSet<u64>,
    path: Option<PathBuf>,
    count: usize,
    skipped: usize,
}

pub(super) struct AutoSave {
    visible: bool,
    raise: bool,
    directory: Option<PathBuf>,
    minutes: u16,
    align: bool,
    timer: Option<Timer>,
    job: Option<mpsc::Receiver<Result<Batch>>>,
    saved: Arc<HashSet<u64>>,
    last_file: Option<PathBuf>,
    report: String,
    error: Option<String>,
}

impl Default for AutoSave {
    fn default() -> Self {
        Self {
            visible: false,
            raise: false,
            directory: None,
            minutes: 15,
            align: false,
            timer: None,
            job: None,
            saved: Default::default(),
            last_file: None,
            report: String::new(),
            error: None,
        }
    }
}

impl AutoSave {
    pub(super) fn open(&mut self) {
        self.visible = true;
        self.raise = true;
    }

    pub(super) fn is_open(&self) -> bool {
        self.visible
    }

    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub(super) fn active(&self) -> bool {
        self.timer.is_some()
    }

    fn period(&self) -> Duration {
        Duration::from_secs(u64::from(self.minutes.clamp(1, 1440)) * 60)
    }

    fn start(&mut self) {
        if self.directory.is_none() || self.busy() {
            return;
        }
        let since = OffsetDateTime::now_utc();
        let delay = first_delay(since, self.period(), self.align);
        self.timer = Some(Timer {
            since,
            due: Instant::now() + delay,
        });
        self.error = None;
    }

    fn stop_with_error(&mut self, error: impl std::fmt::Display) {
        self.timer = None;
        self.error = Some(format!("归档失败，定时归档已停止。{error}"));
        self.open();
    }

    fn launch(&mut self, store: &Arc<Store>, ctx: &Context) {
        let Some(directory) = self.directory.clone().filter(|_| !self.busy()) else {
            return;
        };
        let since = self.timer.as_ref().map(|t| t.since);
        let done = Arc::clone(&self.saved);
        let live = Arc::clone(store);
        let repaint = ctx.clone();
        let (tx, rx) = mpsc::channel();
        let result = std::thread::Builder::new()
            .name("TcpShow-archive".into())
            .spawn(move || {
                let _ = tx.send(archive(
                    &live,
                    &directory,
                    since,
                    &done,
                    OffsetDateTime::now_utc(),
                ));
                repaint.request_repaint();
            });
        match result {
            Ok(_) => {
                self.error = None;
                self.job = Some(rx);
            }
            Err(e) => self.stop_with_error(e),
        }
    }

    fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        let result = match job.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("后台任务意外中断。")),
        };
        self.job = None;
        match result {
            Ok(batch) => {
                self.saved = Arc::new(batch.saved);
                self.report = if let Some(path) = batch.path {
                    self.last_file = Some(path);
                    format!("已归档 {} 条", batch.count)
                } else {
                    "没有新的已完成会话。".into()
                };
                if batch.skipped != 0 {
                    self.report
                        .push_str(&format!("，另有 {} 条已移出缓存", batch.skipped));
                }
            }
            Err(error) => self.stop_with_error(format!("{error:#}")),
        }
    }

    pub(super) fn show(&mut self, ctx: &Context, store: &Arc<Store>) {
        self.poll();
        let now = Instant::now();
        if !self.busy() {
            let period = self.period();
            if let Some(timer) = &mut self.timer {
                if timer.due <= now {
                    // If the app was suspended, run one catch-up pass only.
                    let elapsed = now.duration_since(timer.due);
                    let drift = elapsed.as_nanos() % period.as_nanos();
                    timer.due = now + (period - Duration::from_nanos(drift as u64));
                    self.launch(store, ctx);
                }
            }
        }
        if self.busy() {
            ctx.request_repaint_after(Duration::from_millis(200));
        } else if let Some(timer) = &self.timer {
            ctx.request_repaint_after(timer.due.saturating_duration_since(now));
        }
        if !self.visible {
            return;
        }
        let mut keep = true;
        let window = egui::Window::new("定时归档")
            .open(&mut keep)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                self.content(ui, store, ctx, now);
            });
        self.visible = keep;
        if let Some(window) = window {
            if std::mem::take(&mut self.raise) {
                ctx.move_to_top(window.response.layer_id);
            }
        }
    }

    fn settings(&mut self, ui: &mut egui::Ui) {
        ui.add_enabled_ui(!self.busy() && !self.active(), |ui| {
            ui.horizontal(|ui| {
                if ui.button("选择目录…").clicked() {
                    let dialog = rfd::FileDialog::new().set_title("选择会话归档目录");
                    if let Some(path) = dialog.pick_folder() {
                        self.directory = Some(path);
                        self.error = None;
                    }
                }
                if let Some(path) = &self.directory {
                    let text = path.display().to_string();
                    ui.add(Label::new(&text).truncate()).on_hover_text(text);
                } else {
                    ui.weak("请选择保存 .tcpshow 文件的目录");
                }
            });
            ui.horizontal(|ui| {
                ui.label("每隔");
                ui.add(
                    DragValue::new(&mut self.minutes)
                        .range(1..=1440)
                        .suffix(" 分钟"),
                );
                for n in [5, 15, 30, 60] {
                    ui.selectable_value(&mut self.minutes, n, format!("{n} 分钟"));
                }
            });
            ui.checkbox(&mut self.align, "首轮对齐 UTC 时间的间隔倍数")
                .on_hover_text("例如间隔为 15 分钟，10:10 开启后首次在 10:15 归档。");
        });
    }

    fn content(&mut self, ui: &mut egui::Ui, store: &Arc<Store>, ctx: &Context, now: Instant) {
        ui.set_width(496.0);
        ui.horizontal(|ui| {
            if let Some(timer) = &self.timer {
                let remaining = timer.due.saturating_duration_since(now).as_secs();
                ui.colored_label(
                    ACCENT,
                    format!(
                        "● 已开启 · 下次归档 {:02}:{:02}",
                        remaining / 60,
                        remaining % 60
                    ),
                );
            } else {
                ui.strong("定时归档已关闭");
            }
            if self.busy() {
                ui.spinner();
                ui.label("正在归档…");
            }
        });
        ui.weak("只归档实时会话，忽略当前筛选。保留列表，已归档的记录不重复写入。");
        ui.separator();
        self.settings(ui);
        ui.weak("开启后只归档新完成的会话。停用时点「立即归档」可保存缓存中尚未归档的已完成会话。");
        ui.weak("关闭此窗口不会停止定时器，重启应用后默认关闭。文件名使用 UTC 时间。");
        ui.colored_label(
            AMBER,
            "文件未加密，可能包含 Cookie、认证头和消息正文。请妥善保管。",
        );
        if let Some(error) = &self.error {
            ui.colored_label(RED, error);
        } else if !self.report.is_empty() {
            ui.label(&self.report);
        }
        if let Some(path) = &self.last_file {
            let text = path.display().to_string();
            ui.horizontal(|ui| {
                ui.weak("上次归档");
                ui.add(Label::new(&text).truncate()).on_hover_text(text);
            });
        }
        ui.separator();
        ui.horizontal(|ui| {
            let ready = self.directory.is_some() && !self.busy();
            if self.active() {
                if ui.button("停止定时归档").clicked() {
                    self.timer = None;
                }
            } else {
                let button =
                    Button::new(RichText::new("开启定时归档").strong().color(SURFACE)).fill(ACCENT);
                if ui.add_enabled(ready, button).clicked() {
                    self.start();
                }
            }
            if ui.add_enabled(ready, Button::new("立即归档")).clicked() {
                self.launch(store, ctx);
            }
        });
    }
}

fn first_delay(now: OffsetDateTime, period: Duration, align: bool) -> Duration {
    if !align {
        return period;
    }
    let elapsed = now
        .unix_timestamp_nanos()
        .rem_euclid(period.as_nanos() as i128);
    period - Duration::from_nanos(elapsed as u64)
}

fn archive(
    store: &Store,
    directory: &Path,
    since: Option<OffsetDateTime>,
    previous: &HashSet<u64>,
    timestamp: OffsetDateTime,
) -> Result<Batch> {
    ensure!(directory.is_dir(), "所选归档目录不存在或无法访问。");
    let mut batch = Batch::default();
    let mut ids = Vec::new();
    // A lower ID (e.g. a WebSocket) can finish after many higher IDs. Retain
    // the exact saved IDs that are still in the cache, never just the maximum.
    for session in store.filtered("") {
        if previous.contains(&session.id) {
            batch.saved.insert(session.id);
            continue;
        }
        let Some(duration) = session.duration else {
            continue;
        };
        if let Some(start) = since {
            let completed = session.started_at.unix_timestamp_nanos() + duration.as_nanos() as i128;
            if completed < start.unix_timestamp_nanos() {
                continue;
            }
        }
        ids.push(session.id);
        batch.saved.insert(session.id);
    }
    if ids.is_empty() {
        return Ok(batch);
    }

    // The archive writer atomically replaces its target. Give it a private
    // temporary name, then publish without ever replacing a user's file.
    let mut staging = tempfile::NamedTempFile::new_in(directory)
        .context("无法在所选目录创建临时文件")?
        .into_temp_path();
    batch.count = store.save_archive(&ids, &staging)?;
    batch.skipped = ids.len() - batch.count;
    let (year, month, day) = timestamp.to_calendar_date();
    let (h, m, s) = timestamp.to_hms();
    let base = format!(
        "TcpShow-{year:04}{:02}{day:02}-{h:02}{m:02}{s:02}Z",
        month as u8
    );
    for n in 0..1000 {
        let filename = if n == 0 {
            format!("{base}.tcpshow")
        } else {
            format!("{base}-{n:03}.tcpshow")
        };
        let path = directory.join(filename);
        match staging.persist_noclobber(&path) {
            Ok(()) => {
                batch.path = Some(path);
                return Ok(batch);
            }
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => staging = e.path,
            Err(e) => return Err(e.error).context("无法保存归档文件"),
        }
    }
    anyhow::bail!("归档目录中的同名文件过多。")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{CaptureMeta, Session};
    use std::fs;

    fn record(store: &Store, started_at: OffsetDateTime, elapsed: Option<u64>) -> u64 {
        let mut capture = CaptureMeta::new(http::Version::HTTP_11);
        capture.started_at = started_at;
        store
            .begin(Session {
                id: 0,
                updated: 0,
                capture,
                scheme: "http".into(),
                method: "GET".into(),
                host: "localhost".into(),
                path: "/".into(),
                url: "http://localhost/".into(),
                status: 200,
                content_type: String::new(),
                req_headers: vec![],
                resp_headers: vec![],
                req_body: vec![],
                req_display: String::new(),
                resp_display: String::new(),
                req_truncated: false,
                resp_truncated: false,
                req_size: 0,
                resp_size: 0,
                duration: elapsed.map(Duration::from_secs),
                error: String::new(),
            })
            .unwrap()
    }

    #[test]
    fn initial_interval_can_align_to_the_next_quarter_hour() {
        let interval = Duration::from_secs(15 * 60);
        let t = OffsetDateTime::UNIX_EPOCH + Duration::from_secs(10 * 60);
        assert_eq!(first_delay(t, interval, true), Duration::from_secs(5 * 60));
        assert_eq!(first_delay(t, interval, false), interval);
        assert_eq!(
            first_delay(OffsetDateTime::UNIX_EPOCH, interval, true),
            interval
        );
    }

    #[test]
    fn late_completions_are_included_once_without_overwriting_or_clearing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let dir = directory.path();
        let t = OffsetDateTime::UNIX_EPOCH;
        let other = dir.join("TcpShow-19700101-000000Z.tcpshow");
        fs::write(&other, b"existing")?;
        let store = Store::new();
        let older = record(&store, t - Duration::from_secs(10), Some(1));
        let late = record(&store, t - Duration::from_secs(1), None);
        let first = record(&store, t, Some(1));
        let save = |previous: &HashSet<u64>| archive(&store, dir, Some(t), previous, t);
        let batch = save(&HashSet::new())?;
        assert_eq!(batch.count, 1);
        let saved = Store::open_archive(batch.path.as_ref().unwrap())?;
        assert!(saved.detail(first).is_some());
        assert!(save(&batch.saved)?.path.is_none());
        store.finish(late, |s| s.duration = Some(Duration::from_secs(2)));
        let second = save(&batch.saved)?;
        assert_ne!(second.path, batch.path);
        assert_eq!(second.count, 1);
        assert!(Store::open_archive(second.path.as_ref().unwrap())?
            .detail(late)
            .is_some());
        assert!(save(&second.saved)?.path.is_none());
        let manual = archive(&store, dir, None, &second.saved, t)?;
        assert_eq!(manual.count, 1);
        assert!(Store::open_archive(manual.path.as_ref().unwrap())?
            .detail(older)
            .is_some());
        assert_eq!(store.len(), 3);
        assert_eq!(fs::read(&other)?, b"existing");
        assert_eq!(fs::read_dir(dir)?.count(), 4);
        store.clear();
        assert!(save(&manual.saved)?.saved.is_empty());
        Ok(())
    }

    fn await_worker(tool: &mut AutoSave) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while tool.busy() {
            assert!(Instant::now() < deadline, "归档任务超时");
            std::thread::sleep(Duration::from_millis(5));
            tool.poll();
        }
    }

    #[test]
    fn hidden_timer_runs_in_background_and_stops_on_error() -> Result<()> {
        let ctx = Context::default();
        let store = Arc::new(Store::new());
        let mut tool = AutoSave::default();
        assert!(!tool.is_open() && !tool.active() && !tool.busy());
        tool.start();
        assert!(!tool.active());
        let directory = tempfile::tempdir()?;
        tool.directory = Some(directory.path().to_owned());
        tool.start();
        assert!(tool.active());
        let first = record(&store, OffsetDateTime::now_utc(), Some(1));
        let trigger = |tool: &mut AutoSave| {
            tool.timer.as_mut().unwrap().due = Instant::now();
            let _ = ctx.run(Default::default(), |ctx| tool.show(ctx, &store));
            assert!(tool.busy());
            await_worker(tool);
        };
        trigger(&mut tool);
        assert!(!tool.is_open() && tool.active());
        assert!(tool.saved.contains(&first));
        assert!(tool.last_file.as_ref().unwrap().is_file());
        let second = record(&store, OffsetDateTime::now_utc(), Some(1));
        directory.close()?;
        trigger(&mut tool);
        assert!(tool.is_open() && !tool.active());
        assert!(tool.error.is_some());
        assert!(!tool.saved.contains(&second));
        Ok(())
    }
}
