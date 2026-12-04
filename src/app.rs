mod connection;

use crate::inspector::{Inspector, InspectorAction};
use connection::Connection;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Align, Button, Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Id, Key, Label, Layout, RichText, Sense, Stroke, TextEdit, TextStyle, Vec2,
};
use egui_extras::{Column, TableBuilder};

use crate::ca::Ca;
use crate::composer::{Composer, ComposerAction, Draft};
use crate::library::Library;
use crate::proxy::ProxyHandle;
use crate::store::{format_bytes, format_duration, Detail, Store, Summary};
use crate::sysproxy;

const ACCENT: Color32 = Color32::from_rgb(0x71, 0xD9, 0xBC);
const SURFACE: Color32 = Color32::from_rgb(0x1B, 0x24, 0x30);
const BORDER: Color32 = Color32::from_rgb(0x38, 0x48, 0x58);
const MUTED: Color32 = Color32::from_rgb(0xAD, 0xBC, 0xCB);
const GREEN: Color32 = Color32::from_rgb(0x3D, 0xD6, 0x8C);
const BLUE: Color32 = Color32::from_rgb(0x6C, 0xB6, 0xFF);
const AMBER: Color32 = Color32::from_rgb(0xE5, 0xA0, 0x4A);
const RED: Color32 = Color32::from_rgb(0xF0, 0x71, 0x78);
const PURPLE: Color32 = Color32::from_rgb(0xC7, 0x92, 0xEA);

enum Event {
    CertCheck(bool),
    Exported(Result<(usize, usize, std::path::PathBuf), String>),
    CertInstalled(Result<(), String>),
    SysProxy {
        active: bool,
        result: Result<(), String>,
    },
    PhoneReach {
        gen: u64,
        ok: bool,
    },
}

#[derive(Clone)]
struct Popup {
    title: String,
    body: String,
}

struct Toast {
    text: String,
    until: Instant,
}

pub struct TcpShowApp {
    store: Arc<Store>,
    ca: Option<Arc<Ca>>,
    ca_error: Option<String>,
    proxy: Option<ProxyHandle>,
    port: String,
    filter: String,
    applied_filter: String,
    filter_error: Option<String>,
    composer: Composer,
    library: Library,
    exporting: bool,
    recording: bool,
    phone_mode: bool,
    connection: Connection,
    listen_error: Option<String>,
    lan_ip: Option<Ipv4Addr>,
    lan_at: Option<Instant>,
    phone_ok: Option<bool>,
    phone_check: Option<(Ipv4Addr, u16)>,
    phone_checked_at: Option<Instant>,
    phone_gen: u64,
    qr_key: String,
    qr: Option<egui::TextureHandle>,
    sys_proxy: bool,
    sys_settings: Arc<parking_lot::Mutex<sysproxy::SystemProxy>>,
    sys_worker: Option<std::thread::JoinHandle<()>>,
    stop_after_restore: bool,
    sys_busy: bool,
    cert_busy: bool,
    cert_trusted: Option<bool>,
    selected: Option<u64>,
    detail: Option<Detail>,
    inspector: Inspector,
    scroll_selected: bool,
    follow: bool,
    split: f32,
    summaries: Vec<Summary>,
    seen_gen: u64,
    popup: Option<Popup>,
    toast: Option<Toast>,
    events: Receiver<Event>,
    tx: Sender<Event>,
    shutdown_done: bool,
}

impl TcpShowApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        apply_style(&cc.egui_ctx);
        let (tx, events) = mpsc::channel();
        let (ca, ca_error) = match Ca::load_or_create() {
            Ok(ca) => (Some(Arc::new(ca)), None),
            Err(err) => (None, Some(err.to_string())),
        };
        let store = Arc::new(Store::new());
        let mut app = Self {
            store,
            ca,
            ca_error: ca_error.clone(),
            proxy: None,
            port: "8888".into(),
            filter: String::new(),
            applied_filter: String::new(),
            filter_error: None,
            composer: Composer::default(),
            library: Library::default(),
            exporting: false,
            recording: true,
            phone_mode: false,
            connection: Connection::default(),
            listen_error: None,
            lan_ip: None,
            lan_at: None,
            phone_ok: None,
            phone_check: None,
            phone_checked_at: None,
            phone_gen: 0,
            qr_key: String::new(),
            qr: None,
            sys_proxy: false,
            sys_settings: Default::default(),
            sys_worker: None,
            stop_after_restore: false,
            sys_busy: false,
            cert_busy: false,
            cert_trusted: None,
            selected: None,
            detail: None,
            inspector: Inspector::default(),
            scroll_selected: false,
            follow: true,
            split: 0.56,
            summaries: Vec::new(),
            seen_gen: 0,
            popup: ca_error.map(|body| Popup {
                title: "证书还没准备好".into(),
                body,
            }),
            toast: None,
            events,
            tx,
            shutdown_done: false,
        };
        app.start_proxy();
        app.spawn_cert_check();
        app
    }

    fn proxy_running(&self) -> bool {
        self.proxy.as_ref().is_some_and(ProxyHandle::running)
    }

    fn listen_addr(&self) -> String {
        self.proxy
            .as_ref()
            .map(|proxy| proxy.addr().to_string())
            .unwrap_or_else(|| format!("127.0.0.1:{}", self.port.trim()))
    }

    fn start_proxy(&mut self) {
        let Ok(port @ 1..=65535) = self.port.trim().parse::<u16>() else {
            self.listen_error = Some("请输入 1 到 65535 之间的端口。".into());
            return;
        };
        self.start_on_port(port);
    }

    fn start_on_port(&mut self, port: u16) {
        if self.proxy_running() {
            return;
        }
        match ProxyHandle::start(
            &self.bind_spec(port),
            self.ca.clone(),
            Arc::clone(&self.store),
        ) {
            Ok(proxy) => {
                if let Ok(addr) = proxy.addr().parse::<SocketAddr>() {
                    self.port = addr.port().to_string();
                }
                self.proxy = Some(proxy);
                self.listen_error = None;
            }
            Err(err) => self.listen_error = Some(friendly_bind(err)),
        }
    }

    fn bind_spec(&self, port: u16) -> String {
        if self.phone_mode {
            format!("0.0.0.0:{port}")
        } else {
            format!("127.0.0.1:{port}")
        }
    }

    fn current_port(&self) -> u16 {
        self.proxy
            .as_ref()
            .and_then(|proxy| proxy.addr().rsplit_once(':')?.1.parse().ok())
            .or_else(|| self.port.trim().parse().ok())
            .unwrap_or(8888)
    }

    fn set_phone_mode(&mut self, on: bool) {
        if self.sys_busy || (self.phone_mode == on && self.proxy_running()) {
            return;
        }
        let running = self.proxy_running();
        let previous = self.phone_mode;
        self.phone_mode = on;
        self.connection.peer = None;
        self.lan_at = None;
        self.phone_ok = None;
        self.phone_check = None;
        self.phone_checked_at = None;
        self.phone_gen = self.phone_gen.wrapping_add(1);
        if let Some(mut proxy) = self.proxy.take() {
            proxy.stop();
        }
        self.start_proxy();
        if !self.proxy_running() {
            let failure = self.listen_error.take();
            self.phone_mode = false;
            if running && !previous {
                self.start_proxy();
            }
            if !self.proxy_running() && self.sys_proxy {
                self.apply_sys_proxy(false);
            }
            self.listen_error = failure;
        }
    }

    fn refresh_lan(&mut self) {
        let stale = self
            .lan_at
            .map(|at| at.elapsed() > Duration::from_secs(2))
            .unwrap_or(true);
        if !stale {
            return;
        }
        self.connection.interfaces = crate::lan::interfaces();
        self.connection.interface = self
            .connection
            .interface
            .filter(|ip| self.connection.interfaces.iter().any(|addr| addr.ip == *ip));
        let next = self
            .connection
            .interface
            .or_else(crate::lan::preferred_ipv4);
        if self.lan_ip != next {
            self.connection.peer = None;
            self.phone_ok = None;
            self.phone_check = None;
            self.phone_gen = self.phone_gen.wrapping_add(1);
            if let Some(proxy) = &self.proxy {
                proxy.reset_phone_peers();
            }
        }
        self.lan_ip = next;
        self.lan_at = Some(Instant::now());
    }

    fn status_listen(&self) -> String {
        if self.phone_mode {
            if let Some(ip) = self.lan_ip {
                let text = format!("手机 {ip}:{}", self.current_port());
                return if self.phone_ok == Some(false) {
                    format!("{text} 不通")
                } else {
                    text
                };
            }
        }
        format!("监听 {}", self.listen_addr())
    }

    fn schedule_phone_check(&mut self) {
        if !self.phone_mode || !self.proxy_running() {
            self.phone_ok = None;
            self.phone_check = None;
            return;
        }
        let Some(ip) = self.lan_ip else {
            self.phone_ok = None;
            return;
        };
        let port = self.current_port();
        let retry = self.phone_ok == Some(false)
            && self
                .phone_checked_at
                .map(|at| at.elapsed() > Duration::from_secs(2))
                .unwrap_or(false);
        if self.phone_check == Some((ip, port)) && !retry {
            return;
        }
        self.phone_check = Some((ip, port));
        self.phone_checked_at = Some(Instant::now());
        self.phone_ok = None;
        self.phone_gen = self.phone_gen.wrapping_add(1);
        let gen = self.phone_gen;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let ok = std::net::TcpStream::connect_timeout(
                &SocketAddr::from((ip, port)),
                Duration::from_millis(400),
            )
            .is_ok();
            let _ = tx.send(Event::PhoneReach { gen, ok });
        });
    }

    fn stop_proxy(&mut self) {
        if self.sys_busy {
            return;
        }
        if self.sys_proxy {
            self.stop_after_restore = true;
            self.apply_sys_proxy(false);
            return;
        }
        if let Some(mut proxy) = self.proxy.take() {
            proxy.stop();
        }
        self.phone_mode = false;
        self.connection.peer = None;
        self.phone_ok = None;
    }

    fn spawn_cert_check(&self) {
        let tx = self.tx.clone();
        let cert = self.ca.as_ref().map(|ca| ca.cert_path());
        std::thread::spawn(move || {
            let trusted = cert.is_some_and(|path| sysproxy::cert_trusted(&path));
            let _ = tx.send(Event::CertCheck(trusted));
        });
    }

    fn install_cert(&mut self, ctx: &Context) {
        let Some(ca) = &self.ca else {
            self.popup = Some(Popup {
                title: "证书未生成".into(),
                body: self
                    .ca_error
                    .clone()
                    .unwrap_or_else(|| "本地 CA 没有创建成功。".into()),
            });
            return;
        };
        self.cert_busy = true;
        let path = ca.cert_path();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Event::CertInstalled(sysproxy::trust_cert(&path)));
            ctx.request_repaint();
        });
    }

    fn on_cert_ready(&mut self, path: String) {
        self.cert_trusted = Some(true);

        self.popup = Some(Popup {
            title: "证书已就绪".into(),
            body: format!(
                "TcpShow CA 已设为系统信任的根证书。\n\n在「设备连接 → 本机」启用系统代理，再用浏览器访问 HTTPS 网站。\n\n需要单独配置信任的应用可以导入此文件：\n{path}"
            ),
        });
    }

    fn apply_sys_proxy(&mut self, enable: bool) {
        if self.sys_busy {
            return;
        }
        if enable && !self.proxy_running() {
            self.popup = Some(Popup {
                title: "系统代理".into(),
                body: "请先启动抓包代理。".into(),
            });
            return;
        }
        self.sys_busy = true;
        let tx = self.tx.clone();
        let settings = Arc::clone(&self.sys_settings);
        let port = self.current_port().to_string();
        self.sys_worker = Some(std::thread::spawn(move || {
            let mut settings = settings.lock();
            let result = if enable {
                settings.enable("127.0.0.1", &port)
            } else {
                settings.disable()
            };
            let _ = tx.send(Event::SysProxy {
                active: settings.is_active(),
                result,
            });
        }));
    }

    fn pump(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Exported(result) => {
                    self.exporting = false;
                    match result {
                        Ok((written, requested, path)) => {
                            let skipped = requested - written;
                            let suffix = if skipped == 0 {
                                String::new()
                            } else {
                                format!("（{skipped} 条记录已移除）")
                            };
                            self.popup = Some(Popup {
                                title: "HAR 已导出".into(),
                                body: format!("{written} 条会话{suffix}\n{}", path.display()),
                            });
                        }
                        Err(err) => {
                            self.popup = Some(Popup {
                                title: "HAR 导出失败".into(),
                                body: err,
                            })
                        }
                    }
                }
                Event::CertCheck(trusted) => self.cert_trusted = Some(trusted),
                Event::CertInstalled(result) => {
                    self.cert_busy = false;
                    match result {
                        Ok(()) => {
                            let path = self
                                .ca
                                .as_ref()
                                .map(|ca| ca.cert_path().display().to_string())
                                .unwrap_or_default();
                            self.on_cert_ready(path);
                        }
                        Err(err) => {
                            self.popup = Some(Popup {
                                title: "信任证书失败".into(),
                                body: format!("{err}\n\n也可以手动打开「钥匙串访问」→ 系统 → TcpShow CA → 信任 → 始终信任。"),
                            });
                        }
                    }
                }
                Event::PhoneReach { gen, ok } => {
                    if gen == self.phone_gen {
                        self.phone_ok = Some(ok);
                    }
                }
                Event::SysProxy { active, result } => {
                    self.sys_busy = false;
                    self.sys_proxy = active;
                    if let Some(worker) = self.sys_worker.take() {
                        let _ = worker.join();
                    }
                    if self.stop_after_restore && !active {
                        self.stop_proxy();
                    }
                    self.stop_after_restore = false;
                    if let Err(err) = result {
                        self.popup = Some(Popup {
                            title: "系统代理设置未完成".into(),
                            body: err,
                        });
                    }
                }
            }
        }
    }

    fn sync_view(&mut self) {
        let generation = self.store.generation();
        if generation == self.seen_gen && self.filter == self.applied_filter {
            return;
        }
        self.seen_gen = generation;
        if self.applied_filter != self.filter {
            self.applied_filter = self.filter.clone();
            self.filter_error = crate::filter::Query::parse(&self.filter).err();
        }
        self.summaries = self.store.filtered(&self.filter);
        let fingerprint = self.selected.and_then(|id| {
            self.summaries
                .iter()
                .find(|summary| summary.id == id)
                .map(|summary| summary.updated)
        });
        if fingerprint.is_none() {
            self.selected = self.summaries.first().map(|row| row.id);
        }
        let current = self
            .detail
            .as_ref()
            .map(|detail| (detail.id, detail.updated));
        if self.selected.is_some()
            && current
                .map(|(id, updated)| Some(id) == self.selected && Some(updated) == fingerprint)
                == Some(true)
        {
            return;
        }
        self.load_detail();
    }

    fn load_detail(&mut self) {
        let Some(id) = self.selected else {
            self.detail = None;
            return;
        };
        let Some(detail) = self.store.detail(id) else {
            self.selected = None;
            self.detail = None;
            return;
        };
        self.detail = Some(detail);
    }

    fn move_selection(&mut self, delta: isize) {
        if self.summaries.is_empty() {
            return;
        }
        let last = self.summaries.len() - 1;
        let next = self
            .selected
            .and_then(|id| self.summaries.iter().position(|s| s.id == id))
            .map(|i| (i as isize + delta).clamp(0, last as isize) as usize)
            .unwrap_or(if delta > 0 { 0 } else { last });
        self.selected = Some(self.summaries[next].id);
        self.scroll_selected = true;
        self.follow = false;
        self.load_detail();
    }

    fn copy_curl(&mut self, ctx: &Context) {
        match self
            .selected
            .and_then(|id| self.store.inspect(id, |s| s.curl()))
        {
            Some(Ok(command)) => {
                ctx.copy_text(command);
                self.toast("已复制 cURL");
            }
            Some(Err(err)) => self.toast(err),
            None => self.toast("请先选择一条请求"),
        }
    }

    fn edit_capture(&mut self, id: u64) {
        match self.store.inspect(id, Draft::from_session) {
            Some(Ok(draft)) => {
                self.connection.open = false;
                self.library.detach();
                self.composer.load(draft);
                self.toast("已载入请求，Cookie、Authorization 等常见凭据头需手动填写");
            }
            Some(Err(err)) => {
                self.popup = Some(Popup {
                    title: "无法载入请求".into(),
                    body: err,
                })
            }
            None => self.toast("这条记录已移除"),
        }
    }

    fn export_filtered(&mut self) {
        if self.exporting {
            return;
        }
        self.sync_view();
        let ids: Vec<_> = self.summaries.iter().map(|s| s.id).collect();
        if ids.is_empty() {
            self.toast("当前没有可导出的会话");
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_title("导出当前筛选的会话（仅元数据）")
            .add_filter("HTTP Archive", &["har"])
            .set_file_name("TcpShow.har")
            .save_file()
        else {
            return;
        };
        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        self.exporting = true;
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<_> {
                use std::io::{BufWriter, Write};
                let folder = path
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("保存位置无效"))?;
                let mut file = tempfile::NamedTempFile::new_in(folder)?;
                let mut writer = BufWriter::new(file.as_file_mut());
                let count = crate::har::write(&store, &ids, &mut writer)?;
                anyhow::ensure!(count > 0, "所选会话已移除，本次没有可导出的记录。");
                writer.flush()?;
                drop(writer);
                file.as_file().sync_all()?;
                file.persist(&path)?;
                Ok((count, ids.len(), path))
            })();
            let _ = tx.send(Event::Exported(result.map_err(|err| err.to_string())));
        });
    }

    fn clear_sessions(&mut self) {
        self.store.clear();
        self.selected = None;
        self.detail = None;
    }

    fn toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            until: Instant::now() + Duration::from_secs(2),
        });
    }

    fn shutdown(&mut self) -> bool {
        if self.shutdown_done {
            return true;
        }
        if let Some(worker) = self.sys_worker.take() {
            let _ = worker.join();
        }
        if let Err(err) = self.sys_settings.lock().disable() {
            self.popup = Some(Popup {
                title: "恢复系统代理失败".into(),
                body: format!("{err}\n请检查系统网络设置后再退出。"),
            });
            return false;
        }
        self.shutdown_done = true;
        if let Some(mut proxy) = self.proxy.take() {
            proxy.stop();
        }
        true
    }
}

impl Drop for TcpShowApp {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl eframe::App for TcpShowApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.pump();
        if self.connection.open || self.phone_mode {
            self.refresh_lan();
        }
        self.schedule_phone_check();
        if !self.composer.open && !self.connection.open {
            self.sync_view();
        }
        ctx.request_repaint_after(Duration::from_millis(
            if self.connection.open || self.composer.open {
                250
            } else {
                100
            },
        ));
        if ctx.input(|input| input.viewport().close_requested()) && !self.shutdown() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        let capture_keys = !self.connection.open
            && !self.composer.open
            && !self.library.is_open()
            && self.popup.is_none();
        if capture_keys && !ctx.wants_keyboard_input() {
            if ctx.input(|input| input.key_pressed(Key::ArrowDown)) {
                self.move_selection(1);
            }
            if ctx.input(|input| input.key_pressed(Key::ArrowUp)) {
                self.move_selection(-1);
            }
        }
        if capture_keys && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::F)) {
            ctx.memory_mut(|m| m.request_focus(Id::new("filter")));
        }

        egui::TopBottomPanel::top("workspace_bar")
            .frame(
                egui::Frame::new()
                    .fill(SURFACE)
                    .inner_margin(egui::Margin::symmetric(18, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    brand(ui);
                    ui.add_space(18.0);
                    let capture = !self.composer.open && !self.connection.open;
                    if nav_button(ui, "会话列表", capture) {
                        self.composer.open = false;
                        self.connection.open = false;
                        self.sync_view();
                    }
                    if nav_button(ui, "设备连接", self.connection.open && !self.composer.open) {
                        self.connection.open = true;
                        self.composer.open = false;
                    }
                    if nav_button(ui, "请求调试", self.composer.open) {
                        self.connection.open = false;
                        self.composer.open = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("请求收藏").clicked() {
                            self.library.browse();
                        }
                    });
                })
            });

        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::new()
                    .fill(SURFACE)
                    .inner_margin(egui::Margin::symmetric(16, 6)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(if self.proxy_running() { ACCENT } else { AMBER }, "●");
                    ui.label(if self.proxy_running() {
                        self.status_listen()
                    } else {
                        "代理已停止".into()
                    });
                    ui.separator();
                    ui.weak(if self.recording {
                        "录制已开启"
                    } else {
                        "录制已暂停"
                    });
                    if self.sys_proxy {
                        ui.weak("系统代理已开启");
                    }
                    if self.exporting {
                        ui.spinner();
                        ui.weak("正在导出 HAR");
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(toast) = &self.toast {
                            if Instant::now() < toast.until {
                                ui.colored_label(ACCENT, &toast.text);
                            }
                        }
                    });
                })
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(18, 14)),
            )
            .show(ctx, |ui| {
                if self.composer.open {
                    match self.composer.panel(ui) {
                        Some(ComposerAction::New) => {
                            self.library.detach();
                            self.composer.load(Draft::default());
                        }
                        Some(ComposerAction::Save) => self.library.prompt_save(),
                        Some(ComposerAction::Library) => self.library.browse(),
                        None => {}
                    }
                } else if self.connection.open {
                    self.connection_panel(ui);
                } else {
                    self.capture_toolbar(ui);
                    self.split_view(ui, ctx);
                }
            });
        if let Some(message) = self.library.show(ctx, &mut self.composer) {
            self.toast(message);
        }
        if self.composer.open {
            self.connection.open = false;
        }
        if let Some(popup) = self.popup.clone() {
            let mut close = false;
            egui::Window::new(&popup.title)
                .collapsible(false)
                .resizable(true)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .default_width(460.0)
                .show(ctx, |ui| {
                    ui.set_min_width(420.0);
                    ui.label(popup.body);
                    ui.add_space(10.0);
                    if ui.button("关闭").clicked() {
                        close = true;
                    }
                });
            if close {
                self.popup = None;
            }
        }
    }
}

impl TcpShowApp {
    fn capture_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("会话列表");
            ui.weak(if self.filter.trim().is_empty() {
                format!("{} 条", self.summaries.len())
            } else {
                format!("{} / {} 条", self.summaries.len(), self.store.len())
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("更多", |ui| {
                    if ui
                        .add_enabled(
                            !self.exporting && !self.summaries.is_empty(),
                            Button::new("导出当前结果为 HAR…"),
                        )
                        .clicked()
                    {
                        ui.close_menu();
                        self.export_filtered();
                    }
                    if ui.button("清空全部会话").clicked() {
                        self.clear_sessions();
                        ui.close_menu();
                    }
                });
                if ui
                    .button(if self.recording {
                        "暂停录制"
                    } else {
                        "继续录制"
                    })
                    .clicked()
                {
                    self.recording = !self.recording;
                    self.store.set_recording(self.recording);
                }
                ui.checkbox(&mut self.follow, "跟随最新");
            });
        });
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 182.0).max(120.0);
            let changed = ui
                .add(
                    TextEdit::singleline(&mut self.filter)
                        .id(Id::new("filter"))
                        .hint_text("搜索主机、路径或状态码    ⌘F")
                        .desired_width(width),
                )
                .changed();
            if changed {
                self.sync_view();
            }
            ui.menu_button("筛选条件", |ui| {
                ui.weak("空格组合条件，减号排除");
                for (name, example) in [
                    ("POST 请求", "method:POST"),
                    ("客户端错误 · 4xx", "status:4xx"),
                    ("服务端错误 · 5xx", "status:5xx"),
                    ("传输失败", "error:true"),
                    ("JSON 响应", "type:json"),
                ] {
                    if ui.button(name).on_hover_text(example).clicked() {
                        self.filter = example.to_owned();
                        self.sync_view();
                        ui.close_menu();
                    }
                }
            });
            if ui
                .add_enabled(!self.filter.is_empty(), Button::new("重置"))
                .clicked()
            {
                self.filter.clear();
                self.sync_view();
            }
        });
        if let Some(err) = &self.filter_error {
            ui.colored_label(AMBER, err);
        }
        ui.add_space(4.0);
        ui.separator();
    }

    fn split_view(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        let available = ui.available_size();
        let gap = 12.0;
        let left = (available.x * self.split).clamp(360.0, (available.x - 340.0).max(360.0));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.allocate_ui_with_layout(
                Vec2::new(left, available.y),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(left);
                    self.request_table(ui);
                },
            );
            let (rect, response) =
                ui.allocate_exact_size(Vec2::new(gap, available.y), Sense::drag());
            if response.dragged() {
                self.split = ((left + response.drag_delta().x) / available.x).clamp(0.28, 0.72);
            }
            if response.hovered() || response.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            ui.painter().rect_filled(
                rect.shrink2(Vec2::new(2.0, 0.0)),
                CornerRadius::ZERO,
                Color32::from_rgb(0x3A, 0x3A, 0x3E),
            );
            let right = (available.x - left - gap).max(280.0);
            ui.allocate_ui_with_layout(
                Vec2::new(right, available.y),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(right);
                    self.detail_panel(ui, ctx);
                },
            );
        });
    }

    fn request_table(&mut self, ui: &mut egui::Ui) {
        if self.summaries.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(if self.filter.trim().is_empty() {
                        "还没有请求"
                    } else {
                        "没有匹配的请求"
                    })
                    .size(16.0),
                );
                ui.add_space(6.0);
                if self.filter.trim().is_empty() {
                    if ui.button("连接设备").clicked() {
                        self.connection.open = true;
                    }
                } else if ui.button("清除筛选").clicked() {
                    self.filter.clear();
                    self.sync_view();
                }
            });
            return;
        }
        let height = ui.available_height();
        let rows = std::mem::take(&mut self.summaries);
        let mut clicked = None;
        let mut context_id = None;
        let mut edit_id = None;
        let selected = self.selected;
        let width = ui.available_width();
        let show_id = width >= 560.0;
        let show_size = width >= 650.0;
        let show_type = width >= 830.0;
        let columns = [
            ("#", Column::exact(40.0), show_id),
            ("方法", Column::exact(55.0), true),
            ("状态", Column::exact(40.0), true),
            (
                "主机",
                Column::initial((width * 0.23).clamp(85.0, 200.0))
                    .clip(true)
                    .resizable(true),
                true,
            ),
            ("路径", Column::remainder().clip(true), true),
            (
                "类型",
                Column::initial(96.0).clip(true).resizable(true),
                show_type,
            ),
            ("大小", Column::exact(60.0), show_size),
            ("耗时", Column::exact(60.0), true),
        ];
        let mut table = TableBuilder::new(ui)
            .id_salt(("requests", show_id, show_size, show_type))
            .striped(true)
            .resizable(true)
            .stick_to_bottom(self.follow)
            .sense(Sense::click())
            .min_scrolled_height((height - 28.0).max(0.0))
            .max_scroll_height((height - 28.0).max(0.0));
        if std::mem::take(&mut self.scroll_selected) {
            if let Some(index) = rows.iter().position(|row| Some(row.id) == selected) {
                table = table.scroll_to_row(index, None);
            }
        }
        for &(_, column, visible) in &columns {
            if visible {
                table = table.column(column);
            }
        }
        table
            .header(24.0, |mut header| {
                for &(name, _, visible) in &columns {
                    if visible {
                        header.col(|ui| {
                            ui.strong(name);
                        });
                    }
                }
            })
            .body(|body| {
                body.rows(22.0, rows.len(), |mut row| {
                    let summary = &rows[row.index()];
                    let is_selected = selected == Some(summary.id);
                    row.set_selected(is_selected);
                    if show_id {
                        row.col(|ui| {
                            ui.monospace(summary.id.to_string());
                        });
                    }
                    row.col(|ui| {
                        ui.label(
                            RichText::new(&summary.method)
                                .monospace()
                                .color(method_color(&summary.method))
                                .strong(),
                        );
                    });
                    row.col(|ui| {
                        ui.label(
                            RichText::new(status_label(summary))
                                .monospace()
                                .color(status_color(summary))
                                .strong(),
                        );
                    });
                    row.col(|ui| {
                        ui.label(&summary.host).on_hover_text(&summary.host);
                    });
                    row.col(|ui| {
                        ui.label(&summary.path).on_hover_text(&summary.path);
                    });
                    if show_type {
                        row.col(|ui| {
                            ui.label(
                                RichText::new(&summary.content_type).color(Color32::from_gray(180)),
                            );
                        });
                    }
                    if show_size {
                        row.col(|ui| {
                            ui.monospace(format_bytes(summary.resp_size));
                        });
                    }
                    row.col(|ui| {
                        ui.monospace(format_duration(summary.duration));
                    });
                    if row.response().clicked() {
                        clicked = Some(summary.id);
                    }
                    row.response().context_menu(|ui| {
                        if ui.button("编辑并发送…").clicked() {
                            edit_id = Some(summary.id);
                            ui.close_menu();
                        }
                        if ui.button("查看这条").clicked() {
                            context_id = Some(summary.id);
                            ui.close_menu();
                        }
                    });
                });
            });
        self.summaries = rows;
        if let Some(id) = edit_id {
            self.edit_capture(id);
        }
        if let Some(id) = clicked.or(context_id) {
            self.selected = Some(id);
            self.follow = false;
            self.connection.open = false;
            self.load_detail();
        }
    }

    fn detail_panel(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        let Some(detail) = self.detail.as_ref() else {
            ui.add_space(24.0);
            ui.heading("请求详情");
            ui.weak("选中一条会话，查看请求、响应和耗时。");
            return;
        };
        let id = detail.id;
        match self.inspector.show(ui, detail) {
            Some(InspectorAction::EditRequest) => self.edit_capture(id),
            Some(InspectorAction::CopyCurl) => self.copy_curl(ctx),
            None => {}
        }
    }

    fn ensure_qr(&mut self, ctx: &Context, url: &str) {
        if self.qr_key == url && self.qr.is_some() {
            return;
        }
        let Some(image) = qr_image(url) else {
            return;
        };
        self.qr = Some(ctx.load_texture("tcpshow-phone-qr", image, egui::TextureOptions::NEAREST));
        self.qr_key = url.to_string();
    }
}

fn status_label(summary: &Summary) -> String {
    if summary.has_error && summary.status == 0 {
        "ERR".into()
    } else if summary.status == 0 {
        "...".into()
    } else {
        summary.status.to_string()
    }
}

fn status_color(summary: &Summary) -> Color32 {
    if summary.has_error {
        return RED;
    }
    match summary.status {
        0 => Color32::GRAY,
        200..=299 => GREEN,
        300..=399 => BLUE,
        400..=499 => AMBER,
        _ => RED,
    }
}

fn method_color(method: &str) -> Color32 {
    match method {
        "GET" => BLUE,
        "POST" => GREEN,
        "PUT" | "PATCH" => AMBER,
        "DELETE" => RED,
        "CONNECT" => PURPLE,
        _ => Color32::from_gray(210),
    }
}

fn friendly_bind(err: anyhow::Error) -> String {
    let text = err.to_string();
    if text.contains("Address already in use") || text.contains("AddrInUse") {
        "端口已被占用。可以更换端口，或让 TcpShow 选择空闲端口。".into()
    } else {
        text
    }
}

fn install_fonts(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    insert_font(
        &mut fonts,
        "arial",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
        true,
        false,
    );
    insert_font(
        &mut fonts,
        "cjk",
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        true,
        true,
    );
    insert_font(
        &mut fonts,
        "mono",
        "/System/Library/Fonts/Monaco.ttf",
        false,
        false,
    );
    ctx.set_fonts(fonts);
}

fn insert_font(
    fonts: &mut FontDefinitions,
    name: &str,
    path: &str,
    proportional: bool,
    fallback_only: bool,
) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    fonts
        .font_data
        .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
    if proportional {
        let family = fonts.families.entry(FontFamily::Proportional).or_default();
        if fallback_only {
            family.push(name.to_owned());
        } else {
            family.insert(0, name.to_owned());
        }
    }
    let family = fonts.families.entry(FontFamily::Monospace).or_default();
    if name == "mono" {
        family.insert(0, name.to_owned());
    } else if name == "cjk" {
        family.push(name.to_owned());
    }
}

fn qr_image(url: &str) -> Option<egui::ColorImage> {
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    let modules = code.width();
    let quiet = 4usize;
    let scale = 8usize;
    let side = (modules + quiet * 2) * scale;
    let mut rgba = vec![255u8; side * side * 4];
    let colors = code.to_colors();
    for y in 0..modules {
        for x in 0..modules {
            if colors[y * modules + x] != qrcode::Color::Dark {
                continue;
            }
            for dy in 0..scale {
                for dx in 0..scale {
                    let px = (x + quiet) * scale + dx;
                    let py = (y + quiet) * scale + dy;
                    let i = (py * side + px) * 4;
                    rgba[i] = 0;
                    rgba[i + 1] = 0;
                    rgba[i + 2] = 0;
                    rgba[i + 3] = 255;
                }
            }
        }
    }
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [side, side],
        &rgba,
    ))
}

fn brand(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 7, ACCENT);
    let points = [
        (4.0, 15.0),
        (9.0, 15.0),
        (12.0, 7.0),
        (16.0, 21.0),
        (19.0, 12.0),
        (24.0, 12.0),
    ];
    for pair in points.windows(2) {
        let at = |(x, y)| rect.min + egui::vec2(x, y);
        p.line_segment([at(pair[0]), at(pair[1])], Stroke::new(2.0_f32, SURFACE));
    }
    ui.label(
        RichText::new("TcpShow")
            .strong()
            .size(21.0)
            .color(Color32::WHITE),
    );
}

fn nav_button(ui: &mut egui::Ui, title: &str, selected: bool) -> bool {
    ui.add(
        Button::new(
            RichText::new(title)
                .color(if selected { ACCENT } else { MUTED })
                .strong(),
        )
        .fill(if selected {
            Color32::from_rgb(36, 63, 65)
        } else {
            Color32::TRANSPARENT
        })
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(88.0, 32.0)),
    )
    .clicked()
}

fn apply_style(ctx: &Context) {
    let mut style = (*ctx.style()).clone();
    let mut v = egui::Visuals::dark();
    v.panel_fill = Color32::from_rgb(18, 25, 34);
    v.window_fill = SURFACE;
    v.extreme_bg_color = Color32::from_rgb(15, 21, 29);
    v.faint_bg_color = Color32::from_rgb(24, 33, 44);
    v.code_bg_color = v.extreme_bg_color;
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = Color32::from_rgb(39, 74, 73);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(216, 225, 232));
    for (state, fill) in [
        (&mut v.widgets.inactive, Color32::from_rgb(41, 53, 67)),
        (&mut v.widgets.hovered, Color32::from_rgb(54, 71, 87)),
        (&mut v.widgets.open, Color32::from_rgb(43, 66, 77)),
        (&mut v.widgets.active, Color32::from_rgb(43, 80, 77)),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.corner_radius = CornerRadius::same(5);
        state.bg_stroke = Stroke::new(1.0_f32, BORDER);
        state.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(228, 236, 244));
    }
    style.visuals = v;
    for (kind, size) in [
        (TextStyle::Body, 15.0),
        (TextStyle::Button, 15.0),
        (TextStyle::Small, 13.0),
        (TextStyle::Heading, 23.0),
    ] {
        style
            .text_styles
            .insert(kind, FontId::new(size, FontFamily::Proportional));
    }
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(13.5, FontFamily::Monospace),
    );
    style.spacing.item_spacing = Vec2::new(8.0, 7.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.spacing.interact_size.y = 27.0;
    ctx.set_style(style);
}
