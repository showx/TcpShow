use std::fs;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context as _, Result};
mod catalog;
use catalog::{group_label, Catalog, Entry};
use egui::{Align, Button, Context, Id, Layout, Modal, ScrollArea, TextEdit, Ui};
use tempfile::NamedTempFile;

use crate::composer::{Batch, Composer, Draft};

fn directory() -> anyhow::Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("无法定位配置目录")?
        .join("TcpShow")
        .join("requests"))
}

fn entry_path(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    if name.trim().is_empty()
        || name.starts_with('.')
        || name.len() > 240
        || name.contains(['/', '\\', ':'])
        || name.chars().any(char::is_control)
    {
        bail!("请使用简短的名称，避开路径分隔符和开头的点号。");
    }
    Ok(dir.join(format!("{name}.json")))
}

fn list(dir: &Path) -> anyhow::Result<Vec<String>> {
    let files = match fs::read_dir(dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut names = Vec::new();
    for entry in files {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file() && path.extension().is_some_and(|ext| ext == "json") {
            if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                names.push(name.to_owned());
            }
        }
    }
    names.sort();
    Ok(names)
}

fn save(dir: &Path, name: &str, draft: &Draft, replace: bool) -> anyhow::Result<()> {
    let target = entry_path(dir, name)?;
    fs::create_dir_all(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut tmp, draft)?;
    tmp.as_file().sync_all()?;
    if replace {
        tmp.persist(target)?;
    } else if let Err(err) = tmp.persist_noclobber(target) {
        if err.error.kind() == io::ErrorKind::AlreadyExists {
            bail!("该分组已有同名接口。请换个名称，或打开原接口后更新。");
        }
        return Err(err.into());
    }
    Ok(())
}

fn load(dir: &Path, name: &str) -> anyhow::Result<Draft> {
    let path = entry_path(dir, name)?;
    ensure!(path.symlink_metadata()?.is_file(), "只支持普通请求文件");
    let file = fs::File::open(path)?;
    Ok(serde_json::from_reader(BufReader::new(file))?)
}

#[derive(Clone, Copy, PartialEq)]
enum Dialog {
    Browse,
    Runner,
    Save,
    Move,
    Group,
    Delete,
}

#[derive(Default)]
pub struct Library {
    batch: Option<Batch>,
    dialog: Option<Dialog>,
    current: Option<Entry>,
    edit: Option<Entry>,
    destination: Entry,
    catalog: Catalog,
    selected: Option<String>,
    search: String,
    group_name: String,
    old_group: Option<String>,
    return_to_save: bool,
    error: String,
}

impl Library {
    pub fn is_open(&self) -> bool {
        self.dialog.is_some()
    }
    pub fn detach(&mut self) {
        self.current = None;
    }
    pub fn open_runner(&mut self) {
        self.browse();
        if self.error.is_empty() {
            self.dialog = Some(Dialog::Runner);
        }
    }

    pub fn browse(&mut self) {
        self.batch = None;
        self.dialog = Some(Dialog::Browse);
        self.error.clear();
        self.search.clear();
        self.selected = None;
        self.refresh();
    }
    fn refresh(&mut self) {
        match directory().and_then(|root| Catalog::read(&root)) {
            Ok(catalog) => {
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|g| !catalog.groups.contains(g))
                {
                    self.selected = None;
                }
                self.catalog = catalog;
            }
            Err(e) => {
                self.catalog = Default::default();
                self.error = format!("无法读取接口集合 · {e}");
            }
        }
    }
    pub fn prompt_save(&mut self) {
        self.dialog = Some(Dialog::Save);
        self.error.clear();
        self.refresh();
        self.destination = self.current.clone().unwrap_or_else(|| Entry {
            group: self.selected.clone().unwrap_or_default(),
            name: String::new(),
        });
    }

    fn group_editor(&mut self, group: Option<String>) {
        self.return_to_save = self.dialog == Some(Dialog::Save);
        self.old_group = group;
        self.group_name = self.old_group.clone().unwrap_or_default();
        self.dialog = Some(Dialog::Group);
        self.error.clear();
    }

    fn back(&mut self) {
        if let Some(batch) = &mut self.batch {
            if batch.running() {
                batch.stop();
                return;
            }
        }
        self.batch = None;
        self.error.clear();
        self.dialog = match self.dialog {
            Some(Dialog::Save | Dialog::Browse) | None => None,
            Some(Dialog::Group) if self.return_to_save => Some(Dialog::Save),
            _ => Some(Dialog::Browse),
        };
    }

    fn picker(&mut self, ui: &mut Ui) {
        egui::ComboBox::from_id_salt("destination")
            .width(240.)
            .selected_text(group_label(&self.destination.group))
            .show_ui(ui, |ui| {
                for group in &self.catalog.groups {
                    ui.selectable_value(
                        &mut self.destination.group,
                        group.clone(),
                        group_label(group),
                    );
                }
            });
    }

    fn group_dialog(&mut self, ui: &mut Ui) -> Result<()> {
        let rename = self.old_group.is_some();
        ui.heading(if rename {
            "重命名分组"
        } else {
            "新建分组"
        });
        ui.add(
            TextEdit::singleline(&mut self.group_name)
                .hint_text("例如 用户中心")
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| -> Result<()> {
            if ui
                .add_enabled(
                    !self.group_name.trim().is_empty(),
                    Button::new(if rename {
                        "保存名称"
                    } else {
                        "创建分组"
                    }),
                )
                .clicked()
            {
                let name = self.group_name.trim().to_owned();
                let root = directory()?;
                if let Some(old) = &self.old_group {
                    Catalog::rename(&root, old, &name)?;
                    if let Some(current) = self.current.as_mut().filter(|e| e.group == *old) {
                        current.group.clone_from(&name);
                    }
                } else {
                    Catalog::create(&root, &name)?;
                }
                if self.return_to_save {
                    self.destination.group.clone_from(&name);
                }
                self.selected = Some(name);
                self.search.clear();
                self.back();
                self.refresh();
            } else if ui.button("取消").clicked() {
                self.back();
            }
            Ok(())
        })
        .inner
    }

    fn entry_dialog(&mut self, ui: &mut Ui, composer: &Composer) -> Result<Option<String>> {
        let saving = self.dialog == Some(Dialog::Save);
        ui.heading(if saving {
            "保存到集合"
        } else {
            "移动或重命名接口"
        });
        ui.horizontal(|ui| {
            ui.label("分组");
            self.picker(ui);
            if saving && ui.small_button("新建分组…").clicked() {
                self.group_editor(None);
            }
        });
        ui.add(
            TextEdit::singleline(&mut self.destination.name)
                .hint_text("接口名称")
                .desired_width(f32::INFINITY),
        );
        if saving {
            ui.weak("保存请求模板、认证配置和断言。直接写在 URL、请求头、正文或断言中的凭据将明文保存。");
            if composer.draft.temporary_auth() {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "认证页直接输入的密码、令牌和密钥不会保存。需要重复使用时请改填 {{变量名}}。",
                );
            }
        }
        let mut target = self.destination.clone();
        target.name = target.name.trim().to_owned();
        let replace = self.current.as_ref() == Some(&target);
        let title = if !saving {
            "确认更改"
        } else if replace {
            "更新接口"
        } else {
            "保存接口"
        };
        ui.horizontal(|ui| -> Result<Option<String>> {
            if ui
                .add_enabled(!target.name.is_empty(), Button::new(title))
                .clicked()
            {
                let root = directory()?;
                if saving {
                    target.save(&root, &composer.draft, replace)?;
                    self.current = Some(target.clone());
                    self.dialog = None;
                    return Ok(Some(format!(
                        "已保存到 {} · {}",
                        group_label(&target.group),
                        target.name
                    )));
                }
                let original = self.edit.as_ref().context("未选中接口")?;
                original.move_to(&root, &target)?;
                if self.current.as_ref() == Some(original) {
                    self.current = Some(target.clone());
                }
                self.selected = Some(target.group);
                self.search.clear();
                self.back();
                self.refresh();
            } else if ui.button("取消").clicked() {
                self.back();
            }
            Ok(None)
        })
        .inner
    }

    fn delete_dialog(&mut self, ui: &mut Ui) -> Result<()> {
        let what = if let Some(e) = &self.edit {
            format!("接口「{} · {}」", group_label(&e.group), e.name)
        } else {
            format!("空分组「{}」", self.selected.as_deref().unwrap_or_default())
        };
        ui.heading(format!("删除{what}？"));
        ui.weak("本地文件将被移除，此操作无法撤销。");
        ui.horizontal(|ui| -> Result<()> {
            if ui.button("确认删除").clicked() {
                let root = directory()?;
                if let Some(entry) = &self.edit {
                    entry.remove(&root)?;
                    if self.current.as_ref() == Some(entry) {
                        self.detach();
                    }
                } else if let Some(group) = &self.selected {
                    Catalog::delete_empty(&root, group)?;
                    self.selected = None;
                }
                self.back();
                self.refresh();
            } else if ui.button("取消").clicked() {
                self.back();
            }
            Ok(())
        })
        .inner
    }

    fn visible(&self, query: &str) -> Vec<&Entry> {
        self.catalog
            .entries
            .iter()
            .filter(|e| {
                self.selected.as_ref().is_none_or(|g| *g == e.group)
                    && (query.is_empty()
                        || e.name.to_lowercase().contains(query)
                        || group_label(&e.group).to_lowercase().contains(query))
            })
            .collect()
    }

    fn batch_dialog(&mut self, ui: &mut Ui, composer: &Composer) -> Result<()> {
        if self.batch.is_none() {
            let query = self.search.trim().to_lowercase();
            let items = self.visible(&query);
            let cases = match catalog::read_batch(&directory()?, &items) {
                Ok(items) => items,
                Err(error) => {
                    self.back();
                    return Err(error);
                }
            };
            self.batch = Some(Batch::new(cases, composer));
        }
        if self.batch.as_mut().unwrap().show(ui) {
            self.back();
        }
        Ok(())
    }

    fn browser(&mut self, ui: &mut Ui, composer: &mut Composer) -> Result<()> {
        ui.horizontal(|ui| {
            ui.heading("接口集合");
            if ui
                .add_enabled(!self.catalog.entries.is_empty(), Button::new("批量运行…"))
                .on_hover_text("使用当前分组和搜索结果，可在发送前选择接口和顺序")
                .clicked()
            {
                self.error.clear();
                self.dialog = Some(Dialog::Runner);
            }
            if ui.button("新建分组…").clicked() {
                self.group_editor(None);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("关闭").clicked() {
                    self.dialog = None;
                }
                ui.add(
                    TextEdit::singleline(&mut self.search)
                        .hint_text("搜索接口名或分组")
                        .desired_width(220.),
                );
            });
        });
        ui.separator();
        let mut open = None;
        let mut edit = None;
        let mut delete = None;
        let query = self.search.trim().to_lowercase();
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(176., 325.),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(176.);
                    ScrollArea::vertical()
                        .id_salt("collections")
                        .max_height(325.)
                        .show(ui, |ui| {
                            ui.selectable_value(
                                &mut self.selected,
                                None,
                                format!("全部接口  {}", self.catalog.entries.len()),
                            );
                            for group in &self.catalog.groups {
                                let name = group_label(group);
                                if ui
                                    .add(
                                        Button::new(name)
                                            .selected(self.selected.as_ref() == Some(group))
                                            .truncate(),
                                    )
                                    .on_hover_text(name)
                                    .clicked()
                                {
                                    self.selected = Some(group.clone());
                                }
                            }
                        });
                },
            );
            ui.separator();
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    if let Some(group) = self.selected.clone().filter(|g| !g.is_empty()) {
                        if ui.small_button("重命名分组…").clicked() {
                            self.group_editor(Some(group.clone()));
                        }
                        let empty = !self.catalog.entries.iter().any(|e| e.group == group);
                        if ui
                            .add_enabled(empty, Button::new("删除空组…").small())
                            .on_disabled_hover_text("请先移出或删除组内接口")
                            .clicked()
                        {
                            self.edit = None;
                            self.dialog = Some(Dialog::Delete);
                        }
                    } else {
                        ui.weak("点击接口名称载入请求调试");
                    }
                });
                let entries = self.visible(&query);
                if entries.is_empty() {
                    ui.weak(if query.is_empty() {
                        "暂无接口。在请求调试页点击「保存到集合」。"
                    } else {
                        "未找到匹配的接口。"
                    });
                }
                ScrollArea::vertical()
                    .id_salt(("requests", &self.selected, &query))
                    .max_height(305.)
                    .show_rows(ui, 24., entries.len(), |ui, rows| {
                        for i in rows {
                            let entry = entries[i];
                            let title = if self.selected.is_none() {
                                format!("{}  /  {}", group_label(&entry.group), entry.name)
                            } else {
                                entry.name.clone()
                            };
                            ui.push_id(i, |ui| {
                                ui.horizontal(|ui| {
                                    let size =
                                        egui::vec2((ui.available_width() - 156.).max(80.), 24.);
                                    let r = ui.add_sized(
                                        size,
                                        Button::new(&title)
                                            .frame(false)
                                            .selected(self.current.as_ref() == Some(entry))
                                            .truncate(),
                                    );
                                    if r.on_hover_text(&title).clicked() {
                                        open = Some(entry.clone());
                                    }
                                    if ui.small_button("移动 / 改名…").clicked() {
                                        edit = Some(entry.clone());
                                    }
                                    if ui.small_button("删除…").clicked() {
                                        delete = Some(entry.clone());
                                    }
                                });
                            });
                        }
                    });
            });
        });
        if let Some(entry) = open {
            composer.load(entry.load(&directory()?)?);
            self.current = Some(entry);
            self.dialog = None;
        } else if let Some(entry) = edit {
            self.destination = entry.clone();
            self.edit = Some(entry);
            self.dialog = Some(Dialog::Move);
            self.error.clear();
        } else if let Some(entry) = delete {
            self.edit = Some(entry);
            self.dialog = Some(Dialog::Delete);
            self.error.clear();
        }
        Ok(())
    }

    pub fn show(&mut self, ctx: &Context, composer: &mut Composer) -> Option<String> {
        let dialog = self.dialog?;
        let mut message = None;
        let modal = Modal::new(Id::new("request_library")).show(ctx, |ui| {
            ui.set_width(match dialog {
                Dialog::Browse => 724.,
                Dialog::Runner => 880.,
                _ => 440.,
            });
            let result = match dialog {
                Dialog::Browse => self.browser(ui, composer),
                Dialog::Runner => self.batch_dialog(ui, composer),
                Dialog::Group => self.group_dialog(ui),
                Dialog::Delete => self.delete_dialog(ui),
                Dialog::Move | Dialog::Save => self.entry_dialog(ui, composer).map(|v| message = v),
            };
            if let Err(e) = result {
                self.error = format!("{e:#}");
            }
            if !self.error.is_empty() {
                ui.colored_label(ui.visuals().error_fg_color, &self.error);
            }
        });
        if modal.should_close() && self.dialog == Some(dialog) {
            self.back();
        }
        message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_loads_and_updates_named_requests_without_overwriting_others() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("requests");
        assert!(list(&dir).unwrap().is_empty());
        let mut draft = Draft {
            url: "https://example.test/a".into(),
            ..Draft::default()
        };
        save(&dir, "用户信息", &draft, false).unwrap();
        draft.url.push('b');
        assert!(save(&dir, "用户信息", &draft, false).is_err());
        assert_eq!(
            load(&dir, "用户信息").unwrap().url,
            "https://example.test/a"
        );
        save(&dir, "用户信息", &draft, true).unwrap();
        assert_eq!(list(&dir).unwrap(), ["用户信息"]);
        assert_eq!(load(&dir, "用户信息").unwrap(), draft);
        assert!(save(&dir, "../escape", &draft, false).is_err());
    }
}
