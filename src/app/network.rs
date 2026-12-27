use egui::{Button, Color32, Context, DragValue, Grid, Id, Modal, RichText, TextEdit, Ui};
use tokio::sync::watch;

use crate::proxy::{Effects, NetworkTools};

use super::{ACCENT, AMBER};

pub(super) struct NetworkPanel {
    applied: watch::Sender<NetworkTools>,
    draft: Option<NetworkTools>,
}

impl Default for NetworkPanel {
    fn default() -> Self {
        Self {
            applied: watch::Sender::new(NetworkTools::default()),
            draft: None,
        }
    }
}

impl NetworkPanel {
    pub(super) fn subscribe(&self) -> watch::Receiver<NetworkTools> {
        self.applied.subscribe()
    }

    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn open(&mut self, host: Option<&str>) {
        let mut draft = self.applied.borrow().clone();
        if let Some(host) = host {
            draft.host = host.to_owned();
            draft.path.clear();
        }
        self.draft = Some(draft);
    }

    pub(super) fn button(&mut self, ui: &mut Ui) {
        let effects = self.applied.borrow().effects;
        let label = if effects.active() {
            RichText::new("● 网络工具已启用").color(AMBER)
        } else {
            RichText::new("网络工具")
        };
        if ui
            .button(label)
            .on_hover_text(if effects.active() {
                effects.summary()
            } else {
                "模拟弱网、禁用缓存或拦截 Cookie".into()
            })
            .clicked()
        {
            self.open(None);
        }
    }

    pub(super) fn show(&mut self, ctx: &Context) -> Option<&'static str> {
        let draft = self.draft.as_mut()?;
        let mut change = None;
        let mut cancel = false;
        let modal = Modal::new(Id::new("network_tools")).show(ctx, |ui| {
            ui.set_width(510.0);
            ui.heading("网络工具");
            ui.weak("仅影响通过代理的新请求。暂停录制时也生效，重启应用后关闭。");
            ui.separator();
            ui.strong("生效范围");
            Grid::new("tool_scope").num_columns(2).show(ui, |ui| {
                ui.label("主机");
                ui.add(
                    TextEdit::singleline(&mut draft.host)
                        .desired_width(406.0)
                        .hint_text("留空匹配所有主机，可填写 api.example.com:8080")
                        .char_limit(300),
                );
                ui.end_row();
                ui.label("路径前缀");
                ui.add(
                    TextEdit::singleline(&mut draft.path)
                        .desired_width(406.0)
                        .hint_text("所有路径，或填写 /api/")
                        .char_limit(2048),
                );
                ui.end_row();
            });
            ui.separator();
            ui.strong("弱网模拟");
            let effects = &mut draft.effects;
            ui.horizontal(|ui| {
                for (name, ms, up, down) in [
                    ("不限速", 0, 0, 0),
                    ("慢速 3G", 400, 32, 64),
                    ("快速 3G", 150, 96, 192),
                    ("4G", 50, 512, 2048),
                ] {
                    let profile = Effects {
                        delay_ms: ms,
                        upload_kib: up,
                        download_kib: down,
                        ..*effects
                    };
                    if ui.selectable_label(*effects == profile, name).clicked() {
                        *effects = profile;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("延迟");
                ui.add(
                    DragValue::new(&mut effects.delay_ms)
                        .range(0..=30000)
                        .suffix(" ms"),
                );
                ui.label("上传");
                ui.add(
                    DragValue::new(&mut effects.upload_kib)
                        .range(0..=102400)
                        .suffix(" KiB/s"),
                );
                ui.label("下载");
                ui.add(
                    DragValue::new(&mut effects.download_kib)
                        .range(0..=102400)
                        .suffix(" KiB/s"),
                );
            });
            ui.weak("每个请求在转发前延迟一次，正文独立限速。0 表示不限制。");
            ui.separator();
            ui.checkbox(&mut effects.no_cache, "禁用缓存")
                .on_hover_text("移除 GET / HEAD 的缓存校验条件，并要求客户端不保存响应");
            ui.checkbox(&mut effects.block_cookies, "拦截 Cookie")
                .on_hover_text("移除请求 Cookie 和响应 Set-Cookie，会影响登录状态");
            let active = effects.active();
            let valid = draft.validate();
            if let Err(err) = valid {
                ui.colored_label(AMBER, err);
            } else if active && draft.host.is_empty() && draft.path.is_empty() {
                ui.colored_label(AMBER, "将影响所有经此代理转发的流量，包括连接的手机。");
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        self.applied.borrow().effects.active(),
                        Button::new("关闭网络工具"),
                    )
                    .clicked()
                {
                    change = Some(NetworkTools::default());
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let button = Button::new(
                        RichText::new("应用设置")
                            .strong()
                            .color(Color32::from_rgb(14, 37, 34)),
                    )
                    .fill(ACCENT);
                    if ui.add_enabled(valid.is_ok(), button).clicked() {
                        change = Some(draft.clone());
                    }
                    cancel = ui.button("取消").clicked();
                });
            });
        });
        if let Some(settings) = change {
            let active = settings.effects.active();
            self.applied.send_replace(settings);
            self.draft = None;
            return Some(if active {
                "网络工具已应用于新请求"
            } else {
                "网络工具已关闭"
            });
        }
        if cancel || modal.should_close() {
            self.draft = None;
        }
        None
    }
}
