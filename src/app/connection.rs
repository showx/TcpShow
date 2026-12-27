use std::net::{IpAddr, Ipv4Addr};

use super::*;
use crate::guide;
use crate::lan::Addr;
use crate::phone::PhonePeer;

#[derive(Default, PartialEq)]
enum Device {
    #[default]
    Phone,
    Mac,
}

pub(super) struct Connection {
    pub(super) open: bool,
    device: Device,
    pub(super) interfaces: Vec<Addr>,
    pub(super) interface: Option<Ipv4Addr>,
    pub(super) peer: Option<IpAddr>,
}

impl Default for Connection {
    fn default() -> Self {
        Self {
            open: true,
            device: Device::Phone,
            interfaces: Vec::new(),
            interface: None,
            peer: None,
        }
    }
}

fn card(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(10)
        .inner_margin(18)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
}

fn primary(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    ui.add_enabled(
        enabled,
        Button::new(
            RichText::new(label)
                .strong()
                .color(Color32::from_rgb(14, 37, 34)),
        )
        .fill(ACCENT)
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(124.0, 35.0)),
    )
    .clicked()
}

fn copy_field(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(label).color(MUTED));
        ui.add(Label::new(RichText::new(value).monospace()).selectable(true));
        if ui
            .small_button("复制")
            .on_hover_text(format!("复制{label}"))
            .clicked()
        {
            ui.ctx().copy_text(value.to_owned());
            ui.data_mut(|d| d.insert_temp(ui.id().with(label), Instant::now()));
        }
        if ui
            .data(|d| d.get_temp::<Instant>(ui.id().with(label)))
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            ui.colored_label(ACCENT, "已复制");
        }
    });
}

fn step(
    ui: &mut egui::Ui,
    number: u8,
    title: &str,
    state: &str,
    note: &str,
    done: bool,
    problem: bool,
) {
    let color = if problem {
        AMBER
    } else if done {
        ACCENT
    } else {
        MUTED
    };
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::hover());
        let center = rect.center();
        ui.painter()
            .circle_stroke(center, 11.0, Stroke::new(1.25_f32, color));
        ui.painter().text(
            center,
            egui::Align2::CENTER_CENTER,
            number.to_string(),
            FontId::monospace(13.0),
            color,
        );
        ui.strong(title);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.colored_label(color, state);
        });
    });
    ui.add_space(1.0);
    ui.label(RichText::new(note).color(MUTED).size(14.0));
}

impl TcpShowApp {
    pub(super) fn connection_panel(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("connection_workspace")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(if self.connection.device == Device::Phone {
                        "连接手机"
                    } else {
                        "本机代理"
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.selectable_value(&mut self.connection.device, Device::Mac, "本机");
                        ui.selectable_value(&mut self.connection.device, Device::Phone, "手机");
                    });
                });
                ui.add_space(8.0);
                if self.connection.device == Device::Phone {
                    ui.columns(2, |col| {
                        card(&mut col[0], |ui| self.pairing(ui));
                        card(&mut col[1], |ui| self.connection_progress(ui));
                    });
                } else {
                    self.mac_setup(ui);
                }
                ui.add_space(8.0);
                if let Some(failure) = &self.listen_error {
                    ui.colored_label(AMBER, failure);
                }
                self.listener_settings(ui);
            });
    }

    fn pairing(&mut self, ui: &mut egui::Ui) {
        let listening = self.phone_mode && self.proxy_running();
        ui.horizontal(|ui| {
            ui.strong("扫码配置");
            if listening {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(!self.sys_busy, Button::new("关闭手机连接"))
                        .clicked()
                    {
                        self.set_phone_mode(false);
                    }
                });
            }
        });
        if !listening || !self.phone_mode {
            ui.add_space(14.0);
            ui.vertical_centered(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(76.0, 94.0), Sense::hover());
                let handset = rect.shrink2(egui::vec2(13.0, 5.0));
                ui.painter().rect_stroke(
                    handset,
                    8,
                    Stroke::new(2.0_f32, ACCENT),
                    egui::StrokeKind::Inside,
                );
                ui.painter().line_segment(
                    [
                        handset.center_top() + egui::vec2(-7.0, 7.0),
                        handset.center_top() + egui::vec2(7.0, 7.0),
                    ],
                    Stroke::new(2.0_f32, ACCENT),
                );
                ui.painter().circle_filled(
                    handset.center_bottom() - egui::vec2(0.0, 8.0),
                    2.0,
                    ACCENT,
                );
                ui.add_space(6.0);
                ui.label(RichText::new("开启后，用手机扫码").strong().size(19.0));
                ui.label(RichText::new("手机和电脑需连接同一个局域网。").color(MUTED));
                ui.add_space(8.0);
                if primary(ui, "开启手机连接", !self.sys_busy) {
                    self.set_phone_mode(true);
                }
            });
            ui.add_space(12.0);
            return;
        }
        ui.add_space(4.0);
        if self.connection.interfaces.len() > 1 || self.connection.interface.is_some() {
            let before = self.connection.interface;
            let label = before.map_or_else(|| "自动选择网卡".into(), |ip| ip.to_string());
            egui::ComboBox::from_id_salt("phone_interface")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.connection.interface, None, "自动选择网卡");
                    for addr in &self.connection.interfaces {
                        ui.selectable_value(
                            &mut self.connection.interface,
                            Some(addr.ip),
                            format!("{}  ·  {}", addr.name, addr.ip),
                        );
                    }
                });
            if before != self.connection.interface {
                self.lan_at = None;
                self.phone_ok = None;
                self.refresh_lan();
                self.schedule_phone_check();
            }
        }
        let Some(ip) = self.lan_ip else {
            ui.colored_label(AMBER, "没有找到可用的局域网 IPv4 地址。");
            ui.label("请连接 Wi-Fi 或有线网络，地址会在这里自动更新。");
            return;
        };
        let port = self.current_port();
        let url = guide::phone_url(ip, port);
        self.ensure_qr(ui.ctx(), &url);
        ui.vertical_centered(|ui| {
            if let Some(qr) = &self.qr {
                ui.add(egui::Image::from_texture(qr).fit_to_exact_size(Vec2::splat(158.0)));
            }
            if ui.link("复制手机配置页地址").on_hover_text(&url).clicked() {
                ui.ctx().copy_text(url.clone());
                self.toast("已复制手机配置页地址");
            }
        });
        ui.add_space(4.0);
        ui.separator();
        copy_field(ui, "服务器", &ip.to_string());
        copy_field(ui, "端口", &port.to_string());
        ui.collapsing("自动代理配置（PAC）", |ui| {
            copy_field(ui, "网址", &format!("{url}proxy.pac"))
        });
        if self.phone_ok == Some(false) {
            ui.colored_label(AMBER, "本机也无法访问此地址，请检查网卡和监听端口。");
        }
    }

    fn connection_progress(&mut self, ui: &mut egui::Ui) {
        let live = self.phone_mode && self.proxy_running() && self.lan_ip.is_some();
        let peers = self
            .proxy
            .as_ref()
            .zip(self.lan_ip)
            .filter(|_| live)
            .map(|(proxy, ip)| proxy.phone_peers_for(ip))
            .unwrap_or_default();
        let ip = self
            .connection
            .peer
            .filter(|ip| peers.iter().any(|p| p.ip == *ip))
            .or_else(|| peers.first().map(|p| p.ip));
        self.connection.peer = ip;
        ui.horizontal_wrapped(|ui| {
            ui.strong("设备连接进度");
            if peers.len() > 1 {
                egui::ComboBox::from_id_salt("phone_peer")
                    .selected_text(ip.unwrap().to_string())
                    .show_ui(ui, |ui| {
                        for p in &peers {
                            ui.selectable_value(
                                &mut self.connection.peer,
                                Some(p.ip),
                                p.ip.to_string(),
                            );
                        }
                    });
            } else if let Some(ip) = ip {
                ui.monospace(ip.to_string());
            }
        });
        let peer = peers.iter().find(|p| Some(p.ip) == self.connection.peer);
        let guide = peer.is_some_and(|p| p.guide_seen);
        let proxy = peer.is_some_and(|p| p.proxy_seen);
        let https = peer.is_some_and(|p| p.https_seen);
        let failed = peer.and_then(|p| p.last_tls_error.as_deref());
        ui.add_space(8.0);
        step(
            ui,
            1,
            "打开手机配置页",
            if guide {
                "已访问"
            } else if live {
                "等待扫码"
            } else {
                "待开启"
            },
            "用手机系统相机扫码，浏览器会显示这台电脑的代理地址。",
            guide,
            false,
        );
        ui.separator();
        step(
            ui,
            2,
            "配置 Wi-Fi 代理",
            if proxy {
                "已收到请求"
            } else if live {
                "等待代理请求"
            } else {
                "待配置"
            },
            "按手机页面填写当前 Wi-Fi 的代理设置，保存后点「验证 HTTP」。",
            proxy,
            false,
        );
        ui.separator();
        let note = if https && failed.is_some() {
            "本次已收到 HTTPS 请求。另有连接握手失败，可展开查看该次错误。"
        } else if failed.is_some() {
            "检查手机是否已信任本次的 TcpShow CA，再回到手机配置页验证 HTTPS。"
        } else if peer.is_some_and(|p| p.cert_requested) && !https {
            "已收到证书下载请求。请在手机设置中完成安装与信任，再验证 HTTPS。"
        } else {
            "需要抓 HTTPS 时，在手机上安装并信任证书，再点「验证 HTTPS」。"
        };
        step(
            ui,
            3,
            "验证 HTTPS",
            if https {
                "已收到 HTTPS"
            } else if failed.is_some() {
                "握手失败"
            } else {
                "可选"
            },
            note,
            https,
            failed.is_some() && !https,
        );
        if let Some(reason) = failed {
            ui.collapsing("查看握手错误", |ui| {
                ui.label(reason);
            });
        }
        if proxy {
            ui.add_space(8.0);
            if !self.recording {
                ui.colored_label(AMBER, "录制已暂停。继续录制后即可查看新流量。");
            } else if self.store.len() == 0 {
                ui.weak("验证已到达。在手机上打开要调试的页面即可开始记录。");
            }
            if ui.button("查看抓包会话").clicked() {
                self.connection.open = false;
                self.show_live();
                self.sync_view();
            }
        }
        ui.separator();
        ui.collapsing("手机没有连进来？", |ui| {
            ui.label("扫码打不开：确认手机和电脑在同一局域网。多网卡时切换左侧地址，并检查访客网络是否隔离设备、Mac 防火墙是否允许 TcpShow 接收连接。");
            ui.label("网页能打开但没有请求：检查当前 Wi-Fi 的代理方式和端口，保存后回到手机页面点「验证 HTTP」。");
            ui.label("结束调试后，把这条 Wi-Fi 的代理改回原设置。");
            if ui.button("复制连接诊断").clicked() {
                ui.ctx().copy_text(self.diagnostic_text(peer));
                self.toast("已复制连接诊断");
            }
        });
    }

    fn diagnostic_text(&self, peer: Option<&PhonePeer>) -> String {
        let addr = self
            .lan_ip
            .map_or_else(|| "未获取".into(), |ip| ip.to_string());
        let device = peer.map_or_else(
            || "尚未收到局域网设备请求".into(),
            |p| {
                format!(
                    "设备 {}\n已访问页面 {}，已请求证书 {}，已发代理请求 {}，已发 HTTPS 请求 {}",
                    p.ip, p.guide_seen, p.cert_requested, p.proxy_seen, p.https_seen
                )
            },
        );
        format!(
            "TcpShow 手机连接\n监听 {}，局域网 {}，服务器 {addr}，端口 {}\n{device}",
            self.proxy_running(),
            self.phone_mode,
            self.current_port()
        )
    }

    fn mac_setup(&mut self, ui: &mut egui::Ui) {
        ui.columns(2, |col| {
            card(&mut col[0], |ui| {
                ui.strong("系统代理");
                ui.add_space(6.0);
                ui.label(if self.sys_proxy {
                    "macOS 正在使用 TcpShow。"
                } else {
                    "让遵循 macOS 系统代理设置的应用经过 TcpShow。"
                });
                ui.add_space(6.0);
                let text = if self.sys_busy {
                    "等待系统…"
                } else if self.sys_proxy {
                    "恢复原代理设置"
                } else {
                    "启用系统代理"
                };
                if primary(ui, text, !self.sys_busy) {
                    if !self.sys_proxy && !self.proxy_running() {
                        self.start_proxy();
                    }
                    if self.sys_proxy || self.proxy_running() {
                        self.apply_sys_proxy(!self.sys_proxy);
                    }
                }
                ui.separator();
                copy_field(ui, "服务器", "127.0.0.1");
                copy_field(ui, "端口", &self.current_port().to_string());
            });
            card(&mut col[1], |ui| {
                ui.strong("HTTPS 证书");
                ui.add_space(6.0);
                ui.label(match self.cert_trusted {
                    Some(true) => "本机已信任 TcpShow CA。",
                    Some(false) => "抓取 HTTPS 前，请将 TcpShow CA 加入系统信任。",
                    None => "正在检查本机的证书信任状态…",
                });
                if self.cert_trusted != Some(true)
                    && ui
                        .add_enabled(
                            !self.cert_busy,
                            Button::new(if self.cert_busy {
                                "正在安装…"
                            } else {
                                "安装 CA 证书"
                            }),
                        )
                        .clicked()
                {
                    self.install_cert(ui.ctx());
                }
                if let Some(ca) = &self.ca {
                    if ui.button("复制证书文件路径").clicked() {
                        ui.ctx().copy_text(ca.cert_path().display().to_string());
                        self.toast("已复制证书路径");
                    }
                }
            });
        });
    }

    fn start_for_device(&mut self, free_port: bool) {
        self.phone_mode = self.connection.device == Device::Phone;
        if free_port {
            self.start_on_port(0);
        } else {
            self.start_proxy();
        }
        if !self.proxy_running() {
            self.phone_mode = false;
        }
    }

    fn listener_settings(&mut self, ui: &mut egui::Ui) {
        let running = self.proxy_running();
        egui::CollapsingHeader::new("监听设置")
            .id_salt("listen_options")
            .default_open(!running)
            .open(self.listen_error.is_some().then_some(true))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("端口");
                    ui.add_enabled(
                        !running && !self.sys_busy,
                        TextEdit::singleline(&mut self.port).desired_width(68.0),
                    );
                    if running {
                        if ui
                            .add_enabled(!self.sys_busy, Button::new("停止监听"))
                            .clicked()
                        {
                            self.stop_proxy();
                        }
                        ui.weak("停止监听后可修改端口");
                    } else if ui
                        .add_enabled(!self.sys_busy, Button::new("启动监听"))
                        .clicked()
                    {
                        self.start_for_device(false);
                    }
                    if !running
                        && ui
                            .add_enabled(!self.sys_busy, Button::new("使用空闲端口"))
                            .clicked()
                    {
                        self.start_for_device(true);
                    }
                });
            });
    }
}
