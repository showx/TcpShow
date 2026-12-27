use super::{ACCENT, AMBER, GREEN, RED, SURFACE};
use crate::proxy::listeners::{Active, Config, Protocol};
use crate::proxy::Listeners;
use crate::store::format_bytes;
use egui::{Align, Button, Context, Grid, Label, Layout, RichText, ScrollArea, TextEdit, Ui};

struct Entry {
    config: Config,
    active: Option<Active>,
}

struct Draft {
    protocol: Protocol,
    local: String,
    host: String,
    remote: String,
}

impl Draft {
    fn new(reverse: bool, url: Option<&str>) -> Self {
        let uri = url.and_then(|s| s.parse::<http::Uri>().ok());
        let scheme = uri.as_ref().and_then(http::Uri::scheme_str);
        let tls = matches!(scheme, Some("https" | "wss"));
        let protocol = match (reverse, tls, scheme) {
            (true, true, _) => Protocol::Https,
            (true, _, _) => Protocol::Http,
            (false, _, Some("udp")) => Protocol::Udp,
            _ => Protocol::Tcp,
        };
        Self {
            protocol,
            local: "0".into(),
            host: uri
                .as_ref()
                .and_then(http::Uri::host)
                .unwrap_or_default()
                .into(),
            remote: uri
                .as_ref()
                .and_then(http::Uri::port_u16)
                .map(|port| port.to_string())
                .unwrap_or_else(|| {
                    if tls {
                        "443"
                    } else if uri.is_some() || reverse {
                        "80"
                    } else {
                        ""
                    }
                    .into()
                }),
        }
    }

    fn fields(&mut self, ui: &mut Ui) {
        let reverse = self.protocol.reverse();
        let options = if reverse {
            [Protocol::Http, Protocol::Https]
        } else {
            [Protocol::Tcp, Protocol::Udp]
        };
        Grid::new("listener_fields")
            .spacing([14.0, 7.0])
            .show(ui, |ui| {
                ui.label("协议");
                ui.horizontal(|ui| {
                    for protocol in options {
                        if ui
                            .selectable_value(&mut self.protocol, protocol, protocol.name())
                            .changed()
                        {
                            match (protocol, self.remote.trim()) {
                                (Protocol::Https, "80" | "") => self.remote = "443".into(),
                                (Protocol::Http, "443" | "") => self.remote = "80".into(),
                                _ => {}
                            }
                        }
                    }
                    if self.protocol == Protocol::Https {
                        ui.weak("本地与上游均使用 HTTPS，客户端需信任 TcpShow CA。");
                    }
                });
                ui.end_row();
                ui.label("本地端口");
                ui.horizontal(|ui| {
                    ui.monospace("127.0.0.1");
                    ui.add(
                        TextEdit::singleline(&mut self.local)
                            .desired_width(64.0)
                            .char_limit(5),
                    );
                    ui.weak("填 0 自动分配端口");
                });
                ui.end_row();
                ui.label("目标主机");
                ui.horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut self.host)
                            .hint_text("域名或 IP 地址")
                            .desired_width(280.0)
                            .char_limit(255),
                    );
                    ui.label("端口");
                    ui.add(
                        TextEdit::singleline(&mut self.remote)
                            .desired_width(64.0)
                            .char_limit(5),
                    );
                });
                ui.end_row();
            });
    }
}

#[derive(Default)]
pub(super) struct ListenerPanel {
    draft: Option<Draft>,
    editing: Option<usize>,
    entries: Vec<Entry>,
    raise: bool,
}

impl ListenerPanel {
    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn active(&self, reverse: bool) -> bool {
        self.entries.iter().any(|entry| {
            entry.config.protocol.reverse() == reverse
                && entry.active.as_ref().is_some_and(Active::listening)
        })
    }

    pub(super) fn open(&mut self, reverse: bool, target: Option<&str>) {
        self.draft = Some(Draft::new(reverse, target));
        self.editing = None;
        self.raise = true;
    }

    pub(super) fn show(&mut self, ctx: &Context, listeners: Option<&Listeners>) {
        let Some(draft) = &mut self.draft else { return };
        let mut keep = true;
        let win = egui::Window::new("反向代理与端口转发")
            .id(egui::Id::new("listeners"))
            .open(&mut keep)
            .default_width(634.0)
            .min_width(560.0)
            .resizable([true, false])
            .collapsible(false)
            .show(ctx, |ui| {
                let mut reverse = draft.protocol.reverse();
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut reverse, true, "反向代理");
                    ui.selectable_value(&mut reverse, false, "端口转发");
                });
                if reverse != draft.protocol.reverse() {
                    *draft = Draft::new(reverse, None);
                    self.editing = None;
                }
                ui.weak(if reverse {
                    "用本地地址访问目标站点，保留路径和查询参数。按目标地址匹配抓包规则。"
                } else {
                    "按 TCP 连接或 UDP 来源记录，每个方向预览前 4 KB。UDP 闲置 60 秒后结束会话。"
                });
                ui.separator();
                draft.fields(ui);
                let valid = Config::new(draft.protocol, &draft.local, &draft.host, &draft.remote);
                ui.horizontal(|ui| {
                    if let Err(msg) = &valid {
                        if !draft.host.is_empty() {
                            ui.colored_label(AMBER, *msg);
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = match (self.editing, listeners) {
                            (None, Some(_)) => "添加并启动",
                            (None, None) => "添加",
                            (Some(_), Some(_)) => "更新并启动",
                            (Some(_), None) => "更新",
                        };
                        let button =
                            Button::new(RichText::new(label).strong().color(SURFACE)).fill(ACCENT);
                        if ui.add_enabled(valid.is_ok(), button).clicked() {
                            let config = valid.unwrap();
                            let active = listeners.map(|manager| manager.start(&config));
                            let entry = Entry { config, active };
                            if let Some(i) = self.editing.take() {
                                self.entries[i] = entry;
                            } else {
                                self.entries.push(entry);
                            }
                            *draft = Draft::new(reverse, None);
                        }
                        if self.editing.is_some() && ui.button("取消编辑").clicked() {
                            *draft = Draft::new(reverse, None);
                            self.editing = None;
                        }
                    });
                });
                ui.separator();
                ui.strong("本机监听");
                let mut remove = None;
                ScrollArea::vertical()
                    .max_height((ctx.screen_rect().height() * 0.38).max(100.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        let mut count = 0;
                        for (index, entry) in self.entries.iter_mut().enumerate() {
                            if entry.config.protocol.reverse() != reverse {
                                continue;
                            }
                            if count != 0 {
                                ui.separator();
                            }
                            count += 1;
                            ui.push_id(index, |ui| {
                                match row(ui, entry, listeners, self.editing == Some(index)) {
                                    Some(Action::Remove) => remove = Some(index),
                                    Some(Action::Edit) => {
                                        self.editing = Some(index);
                                        *draft = Draft::new(
                                            reverse,
                                            Some(&entry.config.target.to_string()),
                                        );
                                        draft.local = entry.config.local_port.to_string();
                                    }
                                    None => {}
                                }
                            });
                        }
                        if count == 0 {
                            ui.weak("尚未添加监听端口");
                        }
                    });
                if let Some(index) = remove {
                    self.entries.remove(index);
                    if let Some(i) = self.editing {
                        if index == i {
                            self.editing = None;
                            *draft = Draft::new(reverse, None);
                        } else if index < i {
                            self.editing = Some(i - 1);
                        }
                    }
                }
                ui.separator();
                if listeners.is_none() {
                    ui.colored_label(AMBER, "请先启动主代理，再启动所需的监听端口。");
                } else {
                    ui.weak("关闭窗口后继续运行。停止主代理会关闭所有监听，退出应用后清空配置。");
                }
            });
        if let Some(win) = win {
            if std::mem::take(&mut self.raise) {
                ctx.move_to_top(win.response.layer_id);
            }
        }
        if !keep {
            self.draft = None;
        }
    }
}

enum Action {
    Edit,
    Remove,
}

fn row(
    ui: &mut Ui,
    entry: &mut Entry,
    listeners: Option<&Listeners>,
    editing: bool,
) -> Option<Action> {
    let status = entry.active.as_ref().map(Active::status);
    let stopped = status.as_ref().is_none_or(|s| s.stopped);
    let stopping = !stopped && status.as_ref().is_some_and(|s| s.stopping);
    let port = status.as_ref().map_or(0, |s| s.port);
    let ready = port != 0 && !stopped && !stopping;
    let local = if entry.config.local_port == 0 && !ready {
        "自动分配".into()
    } else {
        entry
            .config
            .local_address(if ready { port } else { entry.config.local_port })
    };
    let mut action = None;
    ui.horizontal(|ui| {
        if stopped {
            ui.weak(if editing { "编辑中" } else { "已停止" });
        } else if stopping {
            ui.colored_label(AMBER, "停止中");
        } else if ready {
            ui.colored_label(GREEN, "运行中");
        } else {
            ui.colored_label(AMBER, "启动中");
        }
        ui.strong(entry.config.protocol.name());
        ui.monospace(&local);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button("删除").clicked() {
                action = Some(Action::Remove);
            }
            if ui
                .add_enabled(stopped && !editing, Button::new("编辑"))
                .on_disabled_hover_text("停止监听后可编辑")
                .clicked()
            {
                action = Some(Action::Edit);
            }
            if stopped {
                if ui
                    .add_enabled(!editing && listeners.is_some(), Button::new("启动"))
                    .clicked()
                {
                    entry.active = listeners.map(|manager| manager.start(&entry.config));
                }
            } else if ui.add_enabled(!stopping, Button::new("停止")).clicked() {
                entry.active.as_ref().unwrap().stop();
            }
            if ui.add_enabled(ready, Button::new("复制地址")).clicked() {
                ui.ctx().copy_text(local);
            }
        });
    });
    let destination = format!(
        "目标  {}:{}",
        entry.config.target.host().unwrap(),
        entry.config.remote_port
    );
    ui.horizontal(|ui| {
        if let Some(s) = &status {
            ui.weak(format!(
                "{} 个连接    发送 {}    接收 {}",
                s.connections,
                format_bytes(s.sent),
                format_bytes(s.received)
            ));
        }
        ui.add(Label::new(&destination).truncate())
            .on_hover_text(&destination);
    });
    if let Some(error) = status.and_then(|s| s.error) {
        let message = format!("最近错误  {error}");
        ui.add(Label::new(RichText::new(&message).color(RED)).truncate())
            .on_hover_text(&message);
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect};

    #[test]
    fn session_prefill_uses_only_the_origin_and_row_controls_fit_small_windows() {
        let ctx = Context::default();
        super::super::install_fonts(&ctx);
        super::super::apply_style(&ctx);
        let mut panel = ListenerPanel::default();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(960., 600.));
        let cases = [
            (
                true,
                "https://api.example.test/private?key=secret",
                "api.example.test",
                "443",
                Protocol::Https,
            ),
            (false, "udp://[::1]:7777/", "[::1]", "7777", Protocol::Udp),
        ];
        for (reverse, url, host, port, protocol) in cases {
            panel.open(reverse, Some(url));
            let draft = panel.draft.as_ref().unwrap();
            assert_eq!(draft.host, host);
            assert_eq!(draft.remote, port);
            assert!(draft.protocol == protocol);
            let mut click = |label: &str| {
                let mut frame = |events| {
                    let input = RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    };
                    ctx.run(input, |ctx| panel.show(ctx, None))
                };
                for _ in 0..5 {
                    frame(Vec::new());
                }
                let rect = frame(Vec::new())
                    .shapes
                    .into_iter()
                    .find_map(|shape| match shape.shape {
                        egui::Shape::Text(t) if t.galley.text() == label => {
                            Some(Rect::from_min_size(t.pos, t.galley.size()))
                        }
                        _ => None,
                    })
                    .unwrap();
                assert!(
                    screen.contains_rect(rect),
                    "{label} outside window: {rect:?}"
                );
                let pos = rect.center();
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
            };
            click("添加");
            click("编辑");
            click("更新");
            click("删除");
            assert!(panel.entries.is_empty());
        }
    }
}
