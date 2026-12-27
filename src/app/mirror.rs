//! Mirror configuration is deliberately local to this app run. Opening a
//! session-derived draft never activates or broadens the live configuration.
use std::path::PathBuf;
use std::time::Duration;

use egui::{Align, Button, ComboBox, Context, Label, Layout, RichText, ScrollArea, TextEdit, Ui};
use http::Uri;

use super::{ACCENT, AMBER, RED, SURFACE};
use crate::proxy::mirror::{Mirror, FOLDER, MAX_LOCATIONS};
use crate::rules::location::Location;
use crate::store::format_bytes;

#[derive(Default, Clone, PartialEq)]
struct Settings {
    directory: Option<PathBuf>,
    all: bool,
    locations: Vec<Location>,
}

#[derive(Default)]
pub(super) struct MirrorWindow {
    applied: Settings,
    draft: Option<Settings>,
    error: Option<String>,
    raise: bool,
}

impl MirrorWindow {
    pub(super) fn open(&mut self, uri: Option<&Uri>) {
        self.raise = true;
        self.error = None;
        let draft = self.draft.get_or_insert_with(|| self.applied.clone());
        if let Some(uri) = uri {
            if draft.all {
                draft.locations.clear();
            }
            draft.all = false;
            draft.locations.retain(|loc| loc != &Location::default());
            let location = Location::from_uri(uri);
            if let Some(index) = draft.locations.iter().position(|l| l == &location) {
                draft.locations.swap(0, index);
            } else if draft.locations.len() < MAX_LOCATIONS {
                draft.locations.insert(0, location);
            } else {
                self.error = Some(format!("最多可设置 {MAX_LOCATIONS} 个位置，未添加所选位置"));
            }
        }
        if draft.locations.is_empty() {
            draft.locations.push(Location::default());
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn show(&mut self, ctx: &Context, runtime: &Mirror) {
        let Some(draft) = &mut self.draft else { return };
        let report = runtime.report();
        let active = runtime.active();
        if active || report.pending > 0 {
            ctx.request_repaint_after(Duration::from_millis(400));
        }
        let mut keep = true;
        let mut cancel = false;
        let window = egui::Window::new("响应镜像")
            .open(&mut keep)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.set_width(530.0);
                ui.horizontal(|ui| {
                    if active {
                        ui.colored_label(ACCENT, "● 镜像已开启");
                    } else {
                        ui.strong("镜像已关闭");
                    }
                    ui.weak(format!(
                        "已保存 {} 个响应 · {}　写入中 {}　失败 {}",
                        report.saved,
                        format_bytes(report.bytes),
                        report.pending,
                        report.failed
                    ));
                });
                if let Some(file) = &report.last_file {
                    ui.horizontal(|ui| {
                        ui.weak("最新文件");
                        let path = file.display().to_string();
                        if ui.small_button("复制路径").clicked() {
                            ctx.copy_text(path.clone());
                        }
                        ui.add(Label::new(&path).truncate()).on_hover_text(path);
                    });
                }
                if let Some(error) = &report.error {
                    warning(ui, &format!("最近失败 · {error}"));
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("选择目录…").clicked() {
                        if let Some(directory) = rfd::FileDialog::new()
                            .set_title("选择响应镜像保存目录")
                            .pick_folder()
                        {
                            draft.directory = Some(directory);
                            self.error = None;
                        }
                    }
                    if let Some(directory) = &draft.directory {
                        let path = directory.join(FOLDER).display().to_string();
                        ui.add(Label::new(&path).truncate()).on_hover_text(path);
                    } else {
                        ui.weak(format!("将在所选目录内创建 {FOLDER} 专用文件夹"));
                    }
                });
                ui.weak("按主机、协议与路径保存。同一网址保留最新完整正文，查询串用摘要区分。");
                ui.separator();
                scope(ui, draft);
                ui.separator();
                ui.weak("暂停录制或关闭窗口后仍会镜像，停止时在途写入继续。重启应用后关闭。");
                ui.weak("单个响应最大 512 MiB，支持 gzip、deflate、br。跳过分段响应与事件流。");
                ui.colored_label(
                    AMBER,
                    "路径和正文可能含敏感信息。镜像文件未加密，请勿在专用文件夹存放其他文件。",
                );
                let invalid = (!draft.all)
                    .then(|| draft.locations.iter().find_map(|loc| loc.validate().err()))
                    .flatten();
                let pristine =
                    draft.locations.len() == 1 && draft.locations[0] == Location::default();
                if let Some(error) = self
                    .error
                    .as_ref()
                    .or(invalid.as_ref().filter(|_| !pristine))
                {
                    warning(ui, error);
                }
                ui.horizontal(|ui| {
                    if active && ui.button("停止镜像").clicked() {
                        runtime.disable();
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let title = if active {
                            "应用更改"
                        } else {
                            "开启镜像"
                        };
                        let button =
                            Button::new(RichText::new(title).strong().color(SURFACE)).fill(ACCENT);
                        let ready = draft.directory.is_some()
                            && invalid.is_none()
                            && (!active || *draft != self.applied);
                        if ui.add_enabled(ready, button).clicked() {
                            let all = [Location {
                                host: "*".into(),
                                ..Default::default()
                            }];
                            let locations = if draft.all {
                                &all[..]
                            } else {
                                &draft.locations
                            };
                            if let Some(directory) = &draft.directory {
                                match runtime.enable(directory, locations) {
                                    Ok(()) => {
                                        self.applied = draft.clone();
                                        self.error = None;
                                    }
                                    Err(error) => self.error = Some(format!("{error:#}")),
                                }
                            }
                        }
                        cancel = ui
                            .button(if active && *draft == self.applied {
                                "关闭"
                            } else {
                                "取消"
                            })
                            .clicked();
                    });
                });
            });
        if let Some(window) = window {
            if std::mem::take(&mut self.raise) {
                ctx.move_to_top(window.response.layer_id);
            }
        }
        if cancel || !keep {
            self.draft = None;
        }
    }
}

fn warning(ui: &mut Ui, message: &str) {
    ui.add(Label::new(RichText::new(message).color(RED)).truncate())
        .on_hover_text(message);
}

fn scope(ui: &mut Ui, draft: &mut Settings) {
    ui.horizontal(|ui| {
        ui.strong("镜像范围");
        ui.selectable_value(&mut draft.all, false, "指定位置");
        ui.selectable_value(&mut draft.all, true, "全部位置");
        if !draft.all
            && ui
                .add_enabled(
                    draft.locations.len() < MAX_LOCATIONS,
                    Button::new("添加位置").small(),
                )
                .clicked()
        {
            draft.locations.insert(0, Location::default());
        }
    });
    if draft.all {
        ui.colored_label(
            AMBER,
            "将保存所有经代理转发的 HTTP(S) 响应，包括已连接设备的流量。",
        );
        return;
    }
    ui.weak("主机与路径支持 *。路径留空匹配全部路径，匹配时忽略查询参数。");
    let multiple = draft.locations.len() > 1;
    let mut remove = None;
    ScrollArea::vertical().max_height(138.0).show(ui, |ui| {
        for (index, location) in draft.locations.iter_mut().enumerate() {
            ui.push_id(index, |ui| {
                ui.horizontal(|ui| {
                    ComboBox::from_id_salt("protocol")
                        .width(88.0)
                        .selected_text(if location.scheme.is_empty() {
                            "任意协议"
                        } else {
                            &location.scheme
                        })
                        .show_ui(ui, |ui| {
                            for (key, label) in
                                [("", "任意协议"), ("http", "http"), ("https", "https")]
                            {
                                ui.selectable_value(&mut location.scheme, key.to_owned(), label);
                            }
                        });
                    let width = ui.available_width() - if multiple { 116.0 } else { 82.0 };
                    ui.add(
                        TextEdit::singleline(&mut location.host)
                            .char_limit(300)
                            .hint_text("主机，如 *.example.com")
                            .desired_width(width),
                    );
                    ui.add(
                        TextEdit::singleline(&mut location.port)
                            .char_limit(5)
                            .hint_text("端口")
                            .desired_width(56.0),
                    );
                    if multiple && ui.small_button("×").on_hover_text("移除此位置").clicked()
                    {
                        remove = Some(index);
                    }
                });
                ui.add(
                    TextEdit::singleline(&mut location.path)
                        .char_limit(2048)
                        .hint_text("路径，如 /assets/*")
                        .desired_width(f32::INFINITY),
                );
            });
        }
    });
    if let Some(index) = remove {
        draft.locations.remove(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_a_session_prefills_only_a_draft_and_drops_the_query() {
        let mut window = MirrorWindow::default();
        let runtime = Mirror::default();
        let uri = "https://example.test:8443/api/data?token=secret"
            .parse()
            .unwrap();
        window.open(Some(&uri));
        window.open(Some(&uri));
        let draft = window.draft.as_ref().unwrap();
        assert_eq!(draft.locations.len(), 1);
        assert_eq!(
            draft.locations[0].to_string(),
            "https://example.test:8443/api/data"
        );
        assert!(!draft.all);
        assert!(draft.directory.is_none());
        let ctx = Context::default();
        let _ = ctx.run(Default::default(), |ctx| window.show(ctx, &runtime));
        assert!(window.is_open());
        assert!(!runtime.active());
    }
}
