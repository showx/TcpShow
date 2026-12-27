use super::{ACCENT, AMBER, GREEN, RED, SURFACE};
use crate::proxy::listeners::Active;
use crate::proxy::socks::{Config, PendingBinds, Socks};
use crate::store::format_bytes;
use egui::{Button, Context, Grid, Id, RichText, TextEdit};
use p256::elliptic_curve::zeroize::{Zeroize, Zeroizing};

pub(super) struct SocksPanel {
    open: bool,
    raise: bool,
    port: String,
    http: bool,
    http_ports: String,
    https: bool,
    https_ports: String,
    bind: bool,
    udp: bool,
    udp_fragment_size: String,
    require_login: bool,
    username: String,
    password: Zeroizing<String>,
    listener: Option<Active>,
    pending: PendingBinds,
}

impl Default for SocksPanel {
    fn default() -> Self {
        Self {
            open: false,
            raise: false,
            port: "1080".into(),
            http: true,
            http_ports: "80, 8080".into(),
            https: false,
            https_ports: "443, 8443".into(),
            bind: false,
            udp: false,
            udp_fragment_size: "0".into(),
            require_login: false,
            username: String::new(),
            password: Zeroizing::new(String::new()),
            listener: None,
            pending: PendingBinds::default(),
        }
    }
}

impl SocksPanel {
    pub(super) fn open(&mut self) {
        self.open = true;
        self.raise = true;
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn active(&self) -> bool {
        self.listener.as_ref().is_some_and(Active::listening)
    }

    pub(super) fn show(&mut self, ctx: &Context, proxy: Option<&Socks>) {
        if !self.open {
            return;
        }
        let status = self.listener.as_ref().map(Active::status);
        let stopped = status.as_ref().is_none_or(|s| s.stopped);
        let ready = self.active();
        let password_id = Id::new("socks5_login_password");
        let mut clear_password = false;
        let win = egui::Window::new("SOCKS 代理")
            .id(egui::Id::new("socks_settings"))
            .open(&mut self.open)
            .default_width(552.0)
            .default_height(565.0)
            .max_height((ctx.screen_rect().height() - 100.).max(180.))
            .vscroll(true)
            .min_width(480.0)
            .collapsible(false)
            .resizable([true, false])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if stopped {
                        ui.weak("未运行");
                    } else if ready {
                        let addr = format!("127.0.0.1:{}", status.as_ref().unwrap().port);
                        ui.colored_label(GREEN, "监听中");
                        ui.monospace(&addr);
                        if ui.button("复制地址").clicked() {
                            ctx.copy_text(addr.clone());
                        }
                        if ui.button("复制 SOCKS5h URL").clicked() {
                            ctx.copy_text(format!("socks5h://{addr}"));
                        }
                    } else {
                        ui.colored_label(
                            AMBER,
                            if status.as_ref().unwrap().stopping {
                                "停止中"
                            } else {
                                "启动中"
                            },
                        );
                    }
                });
                if let Some(status) = &status {
                    ui.weak(format!(
                        "{} 个连接    发送 {}    接收 {}",
                        status.connections,
                        format_bytes(status.sent),
                        format_bytes(status.received)
                    ));
                    if let Some(error) = &status.error {
                        ui.colored_label(RED, format!("最近错误  {error}"));
                    }
                }
                if ready && self.bind {
                    let rows = self.pending.rows();
                    if !rows.is_empty() {
                        ui.separator();
                        ui.strong(format!("等待 BIND 回连 · {}", rows.len()));
                        egui::ScrollArea::vertical()
                            .id_salt("socks_pending")
                            .max_height(100.0)
                            .show(ui, |ui| {
                                for (addr, expected) in rows {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.monospace(addr.to_string());
                                        if ui.small_button("复制回连地址").clicked() {
                                            ctx.copy_text(addr.to_string());
                                        }
                                        let source = if expected.ip().is_unspecified() {
                                            "本机".into()
                                        } else {
                                            expected.ip().to_string()
                                        };
                                        let port = if expected.port() == 0 {
                                            "任意端口".into()
                                        } else {
                                            format!("端口 {}", expected.port())
                                        };
                                        ui.weak(format!("来源 {source} · {port}"));
                                    });
                                }
                            });
                    }
                }
                ui.separator();
                ui.strong("本机监听");
                ui.weak("控制端口仅监听 127.0.0.1。免登录时支持 SOCKS4、4a 和 5。");
                ui.add_enabled_ui(stopped, |ui| {
                    Grid::new("socks_settings_fields")
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("监听端口");
                            ui.horizontal(|ui| {
                                ui.monospace("127.0.0.1");
                                ui.add(
                                    TextEdit::singleline(&mut self.port)
                                        .desired_width(62.0)
                                        .char_limit(5),
                                );
                                ui.weak("填 0 自动分配");
                            });
                            ui.end_row();
                            ui.checkbox(&mut self.bind, "启用 BIND");
                            ui.weak("等待本机 TCP 回连，60 秒超时");
                            ui.end_row();
                            ui.checkbox(&mut self.udp, "启用 UDP 转发");
                            ui.weak("SOCKS5 自动重组分片，按目标记录");
                            ui.end_row();
                            if self.udp {
                                ui.label("回包分片");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        TextEdit::singleline(&mut self.udp_fragment_size)
                                            .desired_width(62.0)
                                            .char_limit(5),
                                    );
                                    ui.weak("字节 / 片，填 0 不分片");
                                });
                                ui.end_row();
                            }
                            ui.checkbox(&mut self.require_login, "要求登录");
                            if self.require_login {
                                ui.weak("仅接受 SOCKS5 用户名和密码认证");
                            } else {
                                ui.weak("本机应用可直接连接");
                            }
                            ui.end_row();
                            if self.require_login {
                                ui.label("用户名");
                                ui.add(
                                    TextEdit::singleline(&mut self.username)
                                        .desired_width(240.0)
                                        .char_limit(255),
                                );
                                ui.end_row();
                                ui.label("密码");
                                if stopped {
                                    ui.add(
                                        TextEdit::singleline(&mut *self.password)
                                            .id(password_id)
                                            .password(true)
                                            .hint_text("每次启动时填写")
                                            .desired_width(240.0)
                                            .char_limit(255),
                                    );
                                } else {
                                    ui.weak("已设置，停止监听后失效");
                                }
                                ui.end_row();
                            }
                            for (title, enabled, ports) in [
                                ("解析 HTTP", &mut self.http, &mut self.http_ports),
                                ("解密 HTTPS", &mut self.https, &mut self.https_ports),
                            ] {
                                ui.checkbox(enabled, title);
                                ui.horizontal(|ui| {
                                    ui.label("目标端口");
                                    ui.add_enabled(
                                        *enabled,
                                        TextEdit::singleline(ports)
                                            .desired_width(230.0)
                                            .char_limit(512)
                                            .hint_text("80, 8080-8089"),
                                    );
                                });
                                ui.end_row();
                            }
                        });
                });
                if self.require_login {
                    ui.colored_label(
                        AMBER,
                        "SOCKS5 登录在本机明文传输，请用专用密码。密码不会写入文件或复制地址。",
                    );
                }
                if self.bind {
                    ui.weak("BIND 只在回环地址分配临时端口，校验首次回连的地址和指定端口。");
                }
                if self.udp {
                    ui.weak("UDP 需保持控制连接。分片须按序在 5 秒内到齐，目标闲置 60 秒后释放。");
                    ui.weak("仅当客户端支持分片时设置回包大小，如 1200 字节。每包最多 127 片。");
                }
                ui.weak("HTTP 解析仅用于 CONNECT。端口用逗号分隔，范围可写 8080-8089。");
                if self.https {
                    ui.colored_label(AMBER, "解密 HTTPS 需要客户端信任 TcpShow CA。");
                }
                ui.weak("使用 SOCKS5h 传递域名，可保留目标主机名并应用自定义 DNS。");
                ui.separator();
                if stopped {
                    let cfg = Config::new(
                        &self.port,
                        self.http.then_some(self.http_ports.as_str()),
                        self.https.then_some(self.https_ports.as_str()),
                    )
                    .and_then(|cfg| {
                        cfg.options(
                            self.bind,
                            self.udp.then_some(self.udp_fragment_size.as_str()),
                            self.require_login
                                .then_some((self.username.as_str(), self.password.as_str())),
                        )
                    });
                    ui.horizontal(|ui| {
                        let start =
                            Button::new(RichText::new("启动 SOCKS 代理").color(SURFACE).strong())
                                .fill(ACCENT);
                        if ui
                            .add_enabled(proxy.is_some() && cfg.is_ok(), start)
                            .clicked()
                        {
                            if let (Some(manager), Ok(config)) = (proxy, cfg) {
                                let (active, pending) = manager.start(config);
                                self.listener = Some(active);
                                self.pending = pending;
                                clear_password = true;
                            }
                        } else if let Err(message) = cfg {
                            ui.colored_label(AMBER, message);
                        } else if proxy.is_none() {
                            ui.colored_label(AMBER, "请先启动主代理。");
                        } else {
                            ui.weak("启动后请在客户端单独设置 SOCKS 代理。");
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !status.as_ref().unwrap().stopping,
                                Button::new("停止 SOCKS 代理"),
                            )
                            .clicked()
                        {
                            if let Some(active) = &self.listener {
                                active.stop();
                            }
                        }
                        ui.weak("关闭窗口后继续运行。停止监听会断开所有连接。");
                    });
                }
            });
        if clear_password || !self.open || !self.require_login {
            self.password.zeroize();
            // Password fields also hold an egui undo buffer. Forget it as
            // soon as the draft is used or dismissed.
            ctx.data_mut(|data| data.remove::<egui::text_edit::TextEditState>(password_id));
        }
        if let Some(win) = win {
            if std::mem::take(&mut self.raise) {
                ctx.move_to_top(win.response.layer_id);
            }
        }
    }
}
