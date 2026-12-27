//! Session tabs keep view state local. File tabs are immutable, and viewing a
//! file does not redirect new captures away from the last selected live tab.
use super::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MAX_TABS: usize = 24;
const FILE_BUDGET: usize = 384 * 1024 * 1024;

#[derive(Default)]
struct View {
    filter: String,
    selected: Option<u64>,
    follow: bool,
    mode: ListMode,
    structure: structure::Structure,
    inspector: Inspector,
}

struct Tab {
    id: u64,
    name: String,
    file: Option<(PathBuf, Arc<Store>)>,
    view: View,
}

impl Tab {
    fn live(id: u64, name: String) -> Self {
        Self {
            id,
            name,
            file: None,
            view: View {
                follow: true,
                ..Default::default()
            },
        }
    }
    fn count(&self, live: &HashMap<u64, usize>) -> usize {
        self.file.as_ref().map_or_else(
            || live.get(&self.id).copied().unwrap_or(0),
            |(_, s)| s.len(),
        )
    }
}

enum Edit {
    Rename(u64, String),
    Remove(u64, bool),
}

pub(super) struct Tabs {
    items: Vec<Tab>,
    current: usize,
    live: u64,
    next: u64,
    generation: u64,
    counts: HashMap<u64, usize>,
    edit: Option<Edit>,
    reveal: bool,
}

impl Default for Tabs {
    fn default() -> Self {
        Self {
            items: vec![Tab::live(0, "会话 1".into())],
            current: 0,
            live: 0,
            next: 1,
            generation: 0,
            counts: Default::default(),
            edit: None,
            reveal: false,
        }
    }
}

impl Tabs {
    fn active(&self) -> &Tab {
        &self.items[self.current]
    }
    pub fn is_live(&self) -> bool {
        self.active().file.is_none()
    }
    pub fn editing(&self) -> bool {
        self.edit.is_some()
    }
    pub fn id(&self) -> u64 {
        self.active().id
    }

    pub fn source(&self) -> compare::Source {
        let tab = self.active();
        compare::Source {
            tab: tab.id,
            name: tab.name.clone(),
            path: tab.file.as_ref().map(|(p, _)| p.clone()),
        }
    }

    fn unique_name(&self, base: &str) -> String {
        let mut name = base.to_owned();
        let mut i = 1;
        while self.items.iter().any(|t| t.name == name) {
            i += 1;
            name = format!("{base} ({i})");
        }
        name
    }

    fn file_bytes(&self) -> usize {
        self.items
            .iter()
            .filter_map(|t| t.file.as_ref())
            .map(|(_, s)| s.archive_bytes())
            .sum()
    }

    fn count_live(&self) -> usize {
        self.items.iter().filter(|t| t.file.is_none()).count()
    }

    fn add_file(&mut self, path: PathBuf, store: Arc<Store>) -> Result<usize, String> {
        if self.items.len() == MAX_TABS || self.file_bytes() + store.archive_bytes() > FILE_BUDGET {
            return Err("标签或文件缓存已满，请先关闭部分文件".into());
        }
        let name = self.unique_name(&file_name(&path));
        self.items.push(Tab {
            id: self.next,
            name,
            file: Some((path, store)),
            view: View::default(),
        });
        self.next += 1;
        Ok(self.items.len() - 1)
    }

    fn add_live(&mut self) -> Option<usize> {
        if self.items.len() == MAX_TABS {
            return None;
        }
        let name = self.unique_name(&format!("会话 {}", self.next + 1));
        self.items.push(Tab::live(self.next, name));
        self.next += 1;
        Some(self.items.len() - 1)
    }

    fn switch(&mut self, index: usize, current: View, store: &Store) -> View {
        self.items[self.current].view = current;
        self.current = index;
        if self.is_live() {
            self.live = self.id();
            store.select_tab(self.live);
        }
        self.reveal = true;
        std::mem::take(&mut self.items[index].view)
    }

    fn refresh_counts(&mut self, store: &Store) {
        let generation = store.generation();
        if generation != self.generation {
            self.counts = store.tab_counts();
            self.generation = generation;
        }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .replace(['\n', '\r'], " ")
}

pub(super) struct Opened {
    files: Vec<(PathBuf, Arc<Store>)>,
    errors: Vec<String>,
}

fn read_files(paths: Vec<PathBuf>, slots: usize, mut remaining: usize) -> Opened {
    let mut files = Vec::new();
    let mut errors = Vec::new();
    for (n, path) in paths.iter().enumerate() {
        if files.len() >= slots || remaining == 0 {
            errors.push(format!(
                "已达标签或文件缓存上限，另有 {} 个文件未打开。",
                paths.len() - n
            ));
            break;
        }
        let result = crate::charles::open(path);
        match result {
            Ok(store) if store.archive_bytes() <= remaining => {
                remaining -= store.archive_bytes();
                files.push((path.clone(), Arc::new(store)));
            }
            Ok(_) => errors.push(format!("{} · 超出文件缓存上限", file_name(path))),
            Err(err) => errors.push(format!("{} · {err}", file_name(path))),
        }
    }
    Opened { files, errors }
}

impl TcpShowApp {
    pub(super) fn viewed_store(&self) -> &Arc<Store> {
        self.tabs
            .active()
            .file
            .as_ref()
            .map_or(&self.store, |(_, s)| s)
    }

    pub(super) fn tab_size(&self) -> usize {
        self.tabs.active().count(&self.tabs.counts)
    }

    pub(super) fn switch_tab(&mut self, index: usize) {
        if index == self.tabs.current || index >= self.tabs.items.len() {
            return;
        }
        self.inspector.suspend();
        let current = View {
            filter: std::mem::take(&mut self.filter),
            selected: self.selected,
            follow: self.follow,
            mode: self.mode,
            structure: std::mem::take(&mut self.structure),
            inspector: std::mem::take(&mut self.inspector),
        };
        let view = self.tabs.switch(index, current, &self.store);
        self.filter = view.filter;
        self.selected = view.selected;
        self.follow = view.follow;
        self.mode = view.mode;
        self.inspector = view.inspector;
        self.structure = view.structure;
        self.detail = None;
        self.seen_gen = 0;
        self.scroll_selected = !self.follow;
        self.sync_view();
    }

    pub(super) fn show_live(&mut self) {
        self.show_live_session(self.tabs.live);
    }

    pub(super) fn show_live_session(&mut self, tab: u64) {
        if let Some(index) = self.tabs.items.iter().position(|t| t.id == tab) {
            self.switch_tab(index);
        }
    }

    pub(super) fn new_capture(&mut self) {
        if let Some(index) = self.tabs.add_live() {
            self.switch_tab(index);
        } else {
            self.toast("标签已满，请先关闭部分标签");
        }
    }

    pub(super) fn open_archive(&mut self) {
        if self.file_task.is_some() {
            return;
        }
        let slots = MAX_TABS - self.tabs.items.len();
        if slots == 0 {
            self.toast("标签已满，请先关闭部分标签");
            return;
        }
        let Some(paths) = rfd::FileDialog::new()
            .set_title("打开一个或多个会话文件")
            .add_filter(
                "全部会话",
                &[
                    "tcpshow", "har", "chlz", "chls", "chlsj", "chlsx", "trace", "xml",
                ],
            )
            .add_filter(
                "Charles 会话",
                &["chlz", "chls", "chlsj", "chlsx", "trace", "xml"],
            )
            .add_filter("TcpShow 或 HAR", &["tcpshow", "har"])
            .pick_files()
        else {
            return;
        };
        let remaining = FILE_BUDGET.saturating_sub(self.tabs.file_bytes());
        self.run_file("打开会话", move || {
            Ok(FileResult::Opened(read_files(paths, slots, remaining)))
        });
    }

    pub(super) fn finish_open(&mut self, mut result: Opened) {
        let mut selected = None;
        for (path, store) in result.files {
            match self.tabs.add_file(path, store) {
                Ok(i) => {
                    selected.get_or_insert(i);
                }
                Err(message) => {
                    result.errors.push(message);
                    break;
                }
            }
        }
        if let Some(i) = selected {
            self.switch_tab(i);
            self.composer.open = false;
            self.connection.open = false;
        }
        if !result.errors.is_empty() {
            self.popup = Some(Popup {
                title: "有文件未能打开".into(),
                body: result
                    .errors
                    .into_iter()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join("\n"),
            });
        }
    }

    pub(super) fn cycle_tab(&mut self, backwards: bool) {
        let n = self.tabs.items.len();
        self.switch_tab((self.tabs.current + if backwards { n - 1 } else { 1 }) % n);
    }

    pub(super) fn close_current_tab(&mut self) {
        self.request_close(self.tabs.current);
    }

    fn request_close(&mut self, index: usize) {
        if self.tabs.items[index].file.is_some() {
            self.remove_tab(index);
        } else if self.tabs.count_live() <= 1 {
            self.toast("至少保留一个实时会话");
        } else if self.file_task.is_some() || self.autosave.busy() {
            self.toast("请等待文件操作完成");
        } else {
            self.tabs.edit = Some(Edit::Remove(self.tabs.items[index].id, false));
        }
    }

    fn remove_tab(&mut self, index: usize) {
        let id = self.tabs.items[index].id;
        if self.tabs.items[index].file.is_none() {
            let Some(other) = self
                .tabs
                .items
                .iter()
                .position(|t| t.file.is_none() && t.id != id)
            else {
                return;
            };
            if self.tabs.current == index {
                self.switch_tab(other);
            }
            if self.tabs.live == id {
                self.tabs.live = self.tabs.items[other].id;
                self.store.select_tab(self.tabs.live);
            }
            self.store.clear_tab(id);
        } else if self.tabs.current == index {
            let adjacent = if index + 1 < self.tabs.items.len() {
                index + 1
            } else {
                index - 1
            };
            self.switch_tab(adjacent);
        }
        self.tabs.items.remove(index);
        if self.tabs.current > index {
            self.tabs.current -= 1;
        }
        self.tabs.reveal = true;
    }

    pub(super) fn confirm_clear(&mut self) {
        if self.tabs.is_live() {
            self.tabs.edit = Some(Edit::Remove(self.tabs.id(), true));
        }
    }

    pub(super) fn clear_current(&self) {
        if self.tabs.count_live() == 1 {
            self.store.clear();
        } else {
            self.store.clear_tab(self.tabs.id());
        }
    }

    pub(super) fn session_tabs(&mut self, ui: &mut egui::Ui) {
        self.tabs.refresh_counts(&self.store);
        enum Action {
            Select(usize),
            Close(usize),
            Rename(usize),
            New,
            Open,
        }
        let mut action = None;
        let reveal = std::mem::take(&mut self.tabs.reveal);
        ui.horizontal(|ui| {
            if ui.button("＋").on_hover_text("新建实时会话  ⌘N").clicked() {
                action = Some(Action::New);
            }
            if ui
                .add_enabled(self.file_task.is_none(), Button::new("打开…"))
                .on_hover_text("打开一个或多个会话文件  ⌘O")
                .clicked()
            {
                action = Some(Action::Open);
            }
            ui.menu_button("全部标签", |ui| {
                egui::ScrollArea::vertical()
                    .max_height(320.)
                    .show(ui, |ui| {
                        for (i, t) in self.tabs.items.iter().enumerate() {
                            if ui
                                .selectable_label(self.tabs.current == i, &t.name)
                                .clicked()
                            {
                                action = Some(Action::Select(i));
                                ui.close_menu();
                            }
                        }
                    });
            });
            ui.separator();
            egui::ScrollArea::horizontal()
                .id_salt("session-tabs")
                .auto_shrink([false, true])
                .max_height(34.)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.;
                        for (i, t) in self.tabs.items.iter().enumerate() {
                            ui.push_id(t.id, |ui| {
                                let receiving = t.id == self.tabs.live;
                                let count = t.count(&self.tabs.counts);
                                let name = if t.name.chars().count() > 22 {
                                    format!("{}…", t.name.chars().take(21).collect::<String>())
                                } else {
                                    t.name.clone()
                                };
                                let caption = if receiving {
                                    format!("● {name}  {count}")
                                } else {
                                    format!("{name}  {count}")
                                };
                                let title = if receiving {
                                    RichText::new(caption).color(if self.recording {
                                        ACCENT
                                    } else {
                                        AMBER
                                    })
                                } else {
                                    RichText::new(caption)
                                };
                                let desc = match &t.file {
                                    Some((path, _)) => {
                                        format!("只读快照 · {}\n{}", t.name, path.display())
                                    }
                                    None if receiving => format!("{} · 新请求在此录制", t.name),
                                    None => format!("{} · 点击切换录制目标", t.name),
                                };
                                let select = ui
                                    .add(
                                        egui::Button::new(title)
                                            .selected(self.tabs.current == i)
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                    )
                                    .on_hover_text(desc);
                                if reveal && self.tabs.current == i {
                                    select.scroll_to_me(Some(Align::Center));
                                }
                                if select.double_clicked() {
                                    action = Some(Action::Rename(i));
                                } else if select.clicked() {
                                    action = Some(Action::Select(i));
                                }
                                let close = t.file.is_some() || self.tabs.count_live() > 1;
                                select.context_menu(|ui| {
                                    if ui.button("重命名标签…").clicked() {
                                        action = Some(Action::Rename(i));
                                        ui.close_menu();
                                    }
                                    if close && ui.button("关闭标签").clicked() {
                                        action = Some(Action::Close(i));
                                        ui.close_menu();
                                    }
                                });
                                if close
                                    && (ui.small_button("×").on_hover_text("关闭标签").clicked()
                                        || select.middle_clicked())
                                {
                                    action = Some(Action::Close(i));
                                }
                                ui.separator();
                            });
                        }
                    });
                });
        });
        match action {
            Some(Action::New) => self.new_capture(),
            Some(Action::Open) => self.open_archive(),
            Some(Action::Select(i)) => self.switch_tab(i),
            Some(Action::Close(i)) => self.request_close(i),
            Some(Action::Rename(i)) => {
                let t = &self.tabs.items[i];
                self.tabs.edit = Some(Edit::Rename(t.id, t.name.clone()));
            }
            None => {}
        }
        if !self.tabs.is_live() {
            ui.horizontal(|ui| {
                ui.weak("只读快照");
                if ui.small_button("返回实时会话").clicked() {
                    self.show_live();
                }
            });
        }
    }

    pub(super) fn tab_dialog(&mut self, ctx: &Context) {
        let Some(mut edit) = self.tabs.edit.take() else {
            return;
        };
        let id = match edit {
            Edit::Rename(id, _) | Edit::Remove(id, _) => id,
        };
        let Some(i) = self.tabs.items.iter().position(|t| t.id == id) else {
            return;
        };
        let tab = &self.tabs.items[i];
        let mut commit = false;
        let mut cancel = false;
        let modal = egui::Modal::new(Id::new("edit_session_tab")).show(ctx, |ui| {
            ui.set_width(360.);
            match &mut edit {
                Edit::Rename(_, name) => {
                    ui.heading("重命名标签");
                    let text = ui.add(
                        TextEdit::singleline(name)
                            .desired_width(f32::INFINITY)
                            .char_limit(80),
                    );
                    if !text.has_focus() {
                        text.request_focus();
                    }
                    let valid = !name.trim().is_empty()
                        && !self
                            .tabs
                            .items
                            .iter()
                            .any(|t| t.id != id && t.name == name.trim());
                    if !valid {
                        ui.colored_label(AMBER, "请输入不重复的标签名");
                    }
                    if tab.file.is_some() {
                        ui.weak("仅更改标签显示名称，磁盘文件保持原名。");
                    }
                    commit = valid && ctx.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        commit |= ui.add_enabled(valid, Button::new("保存名称")).clicked();
                        cancel = ui.button("取消").clicked();
                    });
                }
                Edit::Remove(_, clear) => {
                    let action = if *clear { "清空" } else { "关闭" };
                    ui.heading(format!("{action}「{}」？", tab.name));
                    ui.label("该标签内的录制记录将被移除。已保存的文件和其他标签不受影响。");
                    ui.weak("如需保留，请取消后使用 ⌘S 保存当前结果。");
                    ui.horizontal(|ui| {
                        commit = ui
                            .add_enabled(
                                self.file_task.is_none() && !self.autosave.busy(),
                                Button::new(format!("确认{action}")),
                            )
                            .clicked();
                        cancel = ui.button("取消").clicked();
                    });
                }
            }
        });
        if commit {
            match edit {
                Edit::Rename(_, name) => self.tabs.items[i].name = name.trim().into(),
                Edit::Remove(_, true) if self.tabs.current == i => self.clear_sessions(),
                Edit::Remove(_, true) => self.store.clear_tab(id),
                Edit::Remove(_, false) => self.remove_tab(i),
            }
        } else if !cancel && !modal.should_close() {
            self.tabs.edit = Some(edit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(path: &Path, status: u16) {
        let data = serde_json::json!({"log":{"version":"1.2","entries":[{
            "startedDateTime":"2026-01-03T01:02:03Z", "time":15,
            "request":{"method":"GET","url":"https://example.test/users?a=1","httpVersion":"HTTP/2.0","bodySize":0},
            "response":{"status":status,"httpVersion":"HTTP/2.0","bodySize":0,"content":{"size":0}}
        }]}});
        fs::write(path, data.to_string()).unwrap();
    }

    #[test]
    fn opening_multiple_files_keeps_the_last_live_destination_and_independent_view_state() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("few.har");
        fixture(&path, 200);
        let batch = read_files(
            vec![path.clone(), d.path().join("missing.har"), path.clone()],
            4,
            FILE_BUDGET,
        );
        assert_eq!(batch.errors.len(), 1);
        let live = Store::new();
        let mut tabs = Tabs::default();
        let index = tabs.add_live().unwrap();
        let second = tabs.switch(
            index,
            View {
                filter: "first".into(),
                selected: Some(7),
                ..View::default()
            },
            &live,
        );
        assert!(second.follow);
        assert_eq!(tabs.live, 1);
        for (p, s) in batch.files {
            tabs.add_file(p, s).unwrap();
        }
        assert_eq!(tabs.items[2].name, "few.har");
        assert_eq!(tabs.items[3].name, "few.har (2)");
        let file = tabs.switch(
            2,
            View {
                filter: "second".into(),
                ..View::default()
            },
            &live,
        );
        assert!(!file.follow);
        let first = tabs
            .active()
            .file
            .as_ref()
            .unwrap()
            .1
            .inspect(1, Clone::clone)
            .unwrap();
        assert_eq!(first.status, 200);
        let id = live.begin(first).unwrap();
        assert_eq!(live.inspect(id, |s| s.capture.tab), Some(1));
        let restored = tabs.switch(0, file, &live);
        assert_eq!(restored.filter, "first");
        assert_eq!(restored.selected, Some(7));
        assert_eq!(tabs.switch(1, restored, &live).filter, "second");
        assert!(read_files(vec![path], 1, 1).files.is_empty());
    }

    #[test]
    fn cross_file_comparison_separates_equal_request_ids_and_preserves_the_snapshot() {
        let d = tempfile::tempdir().unwrap();
        let mut tabs = Tabs::default();
        let mut cmp = compare::Compare::default();
        let live = Store::new();
        let mut view = View::default();
        for (name, status) in [("a.har", 200), ("b.har", 404)] {
            let path = d.path().join(name);
            fixture(&path, status);
            let store = Arc::new(crate::har::read(&path).unwrap());
            let index = tabs.add_file(path, store.clone()).unwrap();
            view = tabs.switch(index, view, &live);
            let snapshot = store.inspect(1, Clone::clone).unwrap();
            assert_eq!(store.filtered("version:2").len(), 1);
            if status == 200 {
                cmp.set_baseline(tabs.source(), snapshot);
                assert!(cmp.baseline(tabs.id()).unwrap().same_request(1));
            } else {
                assert!(!cmp.baseline(tabs.id()).unwrap().same_request(1));
                assert!(cmp.baseline_caption().unwrap().contains("a.har"));
                let filter = crate::filter::Query::parse(&cmp.matching_filter().unwrap()).unwrap();
                let mut candidate = snapshot.clone();
                for (path, matches) in [
                    ("/users?different=1", true),
                    ("/users/123", false),
                    ("/Users", false),
                    ("/other?next=/users", false),
                ] {
                    candidate.path = path.into();
                    assert_eq!(filter.matches(&candidate), matches);
                }
                cmp.compare(tabs.source(), snapshot);
                assert!(cmp.has_result());
            }
        }
        cmp.clear();
        assert!(!cmp.has_result());
    }
}
