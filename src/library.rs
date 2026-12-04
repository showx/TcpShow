use std::fs;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _};
use egui::{Context, Id, Modal};
use tempfile::NamedTempFile;

use crate::composer::{Composer, Draft};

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
        bail!("请输入简短的收藏名称，避开路径分隔符和开头的点号。");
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
            bail!("已有同名收藏。换个名称，或打开现有收藏后更新。");
        }
        return Err(err.into());
    }
    Ok(())
}

fn load(dir: &Path, name: &str) -> anyhow::Result<Draft> {
    let file = fs::File::open(entry_path(dir, name)?)?;
    Ok(serde_json::from_reader(BufReader::new(file))?)
}

#[derive(Clone, Copy)]
enum Dialog {
    Save,
    Browse,
}

#[derive(Default)]
pub struct Library {
    dialog: Option<Dialog>,
    current: Option<String>,
    name: String,
    names: Vec<String>,
    deleting: Option<String>,
    error: String,
}

impl Library {
    pub fn is_open(&self) -> bool {
        self.dialog.is_some()
    }

    pub fn detach(&mut self) {
        self.current = None;
    }

    pub fn browse(&mut self) {
        self.dialog = Some(Dialog::Browse);
        self.deleting = None;
        self.error.clear();
        self.refresh();
    }

    fn refresh(&mut self) {
        self.names.clear();
        match directory().and_then(|dir| list(&dir)) {
            Ok(names) => self.names = names,
            Err(err) => self.error = format!("无法读取请求收藏 · {err}"),
        }
    }

    pub fn prompt_save(&mut self) {
        self.dialog = Some(Dialog::Save);
        self.error.clear();
        self.name = self.current.clone().unwrap_or_default();
    }

    pub fn show(&mut self, ctx: &Context, composer: &mut Composer) -> Option<String> {
        let dialog = self.dialog?;
        let mut message = None;
        let response = Modal::new(Id::new("request_library")).show(ctx, |ui| {
            ui.set_width(390.0);
            match dialog {
                Dialog::Save => {
                    ui.heading("收藏请求");
                    ui.add_space(6.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.name)
                            .hint_text("收藏名称")
                            .desired_width(f32::INFINITY),
                    );
                    ui.small("请求头和正文会原样保存在本机，可能包含凭据。");
                    let name = self.name.trim();
                    let replace = self.current.as_deref() == Some(name);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !name.is_empty(),
                                egui::Button::new(if replace {
                                    "更新收藏"
                                } else {
                                    "保存收藏"
                                }),
                            )
                            .clicked()
                        {
                            match directory()
                                .and_then(|dir| save(&dir, name, &composer.draft, replace))
                            {
                                Ok(()) => {
                                    self.current = Some(name.to_owned());
                                    self.dialog = None;
                                    message = Some(format!("已保存「{name}」"));
                                }
                                Err(err) => self.error = err.to_string(),
                            }
                        }
                        if ui.button("取消").clicked() {
                            self.dialog = None;
                        }
                    });
                }
                Dialog::Browse => {
                    ui.horizontal(|ui| {
                        ui.heading("请求收藏");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("关闭").clicked() {
                                self.dialog = None;
                            }
                        });
                    });
                    ui.separator();
                    if self.names.is_empty() && self.error.is_empty() {
                        ui.label("暂无收藏。在请求编辑器中点「收藏」保存常用请求。");
                    }
                    let mut remove = None;
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .show(ui, |ui| {
                            for name in &self.names {
                                ui.push_id(name, |ui| {
                                    let size = egui::vec2(
                                        ui.available_width(),
                                        ui.spacing().interact_size.y,
                                    );
                                    ui.allocate_ui_with_layout(
                                        size,
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if self.deleting.as_deref() == Some(name) {
                                                if ui.small_button("确认删除").clicked() {
                                                    remove = Some(name.clone());
                                                }
                                                if ui.small_button("取消").clicked() {
                                                    self.deleting = None;
                                                }
                                            } else if ui.small_button("删除").clicked() {
                                                self.deleting = Some(name.clone());
                                            }
                                            let open = ui
                                                .with_layout(
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.add(
                                                            egui::Button::new(name)
                                                                .truncate()
                                                                .frame(false),
                                                        )
                                                        .on_hover_text(name)
                                                        .clicked()
                                                    },
                                                )
                                                .inner;
                                            if open {
                                                match directory().and_then(|dir| load(&dir, name)) {
                                                    Ok(draft) => {
                                                        composer.load(draft);
                                                        self.current = Some(name.clone());
                                                        self.dialog = None;
                                                    }
                                                    Err(err) => {
                                                        self.error =
                                                            format!("无法打开「{name}」 · {err}")
                                                    }
                                                }
                                            }
                                        },
                                    );
                                });
                            }
                        });
                    if let Some(name) = remove {
                        match directory()
                            .and_then(|dir| Ok(fs::remove_file(entry_path(&dir, &name)?)?))
                        {
                            Ok(()) => {
                                if self.current.as_ref() == Some(&name) {
                                    self.detach();
                                }
                                self.error.clear();
                                self.refresh();
                            }
                            Err(err) => self.error = format!("删除失败 · {err}"),
                        }
                        self.deleting = None;
                    }
                }
            }
            if !self.error.is_empty() {
                ui.colored_label(ui.visuals().error_fg_color, &self.error);
            }
        });
        if response.should_close() {
            self.dialog = None;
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
