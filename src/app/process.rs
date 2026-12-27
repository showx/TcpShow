use crate::process::Settings;
use crate::rules::location::Location;
use std::sync::atomic::Ordering;

#[derive(Default)]
pub(super) struct ProcessPanel {
    pub open: bool,
    location: Location,
    error: Option<String>,
}

impl ProcessPanel {
    pub fn edit(&mut self, settings: &Settings, uri: Option<&http::Uri>) {
        self.location = uri
            .map(Location::from_uri)
            .or_else(|| settings.scope.read().clone())
            .unwrap_or_else(|| Location {
                host: "*".into(),
                ..Default::default()
            });
        self.error = None;
        self.open = true;
    }

    pub fn show(&mut self, ctx: &egui::Context, settings: &Settings) {
        let mut close = false;
        egui::Window::new("进程关联")
            .open(&mut self.open)
            .collapsible(false)
            .default_width(435.0)
            .show(ctx, |ui| {
                let current = settings.scope.read().clone();
                if let Some(scope) = &current {
                    ui.colored_label(super::ACCENT, format!("已启用  ·  {scope}"));
                } else {
                    ui.weak("未启用");
                }
                ui.label(
                    "录制本机请求时查找客户端名称和 PID。首次查询可能稍慢，手机请求无法关联。",
                );
                ui.separator();
                egui::Grid::new("process_scope")
                    .num_columns(2)
                    .spacing([18., 6.])
                    .show(ui, |ui| {
                        let loc = &mut self.location;
                        for (name, value, hint) in [
                            ("协议", &mut loc.scheme, "HTTP、HTTPS 或 *"),
                            ("主机", &mut loc.host, "*.example.com"),
                            ("端口", &mut loc.port, "全部端口"),
                            ("路径", &mut loc.path, "全部路径"),
                        ] {
                            ui.label(name);
                            ui.add(
                                egui::TextEdit::singleline(value)
                                    .desired_width(320.0)
                                    .hint_text(hint),
                            );
                            ui.end_row();
                        }
                    });
                ui.weak("主机填 * 可匹配全部。TCP 转发只匹配主机和端口，请将协议和路径留空。");
                ui.weak(format!(
                    "本次运行已识别 {} 个连接，未识别 {} 个。可用 process:curl 或 pid:123 筛选。",
                    settings.found.load(Ordering::Relaxed),
                    settings.missed.load(Ordering::Relaxed)
                ));
                ui.weak("本机会话文件会保留进程信息，脱敏 HAR 会省略。");
                if let Some(error) = &self.error {
                    ui.colored_label(super::RED, error);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("应用并启用").clicked() {
                        match self.location.validate() {
                            Ok(()) => {
                                *settings.scope.write() = Some(self.location.clone());
                                close = true;
                            }
                            Err(error) => self.error = Some(error),
                        }
                    }
                    if ui
                        .add_enabled(current.is_some(), egui::Button::new("停用关联"))
                        .clicked()
                    {
                        *settings.scope.write() = None;
                        close = true;
                    }
                    close |= ui.button("取消").clicked();
                });
            });
        self.open &= !close;
    }
}
