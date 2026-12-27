use super::*;
use crate::dns::{self, Entry, Overrides, Table, LIMIT};

#[derive(Default)]
pub(super) struct Panel {
    open: bool,
    entries: Vec<Entry>,
    enabled: bool,
    error: Option<String>,
    load_error: Option<String>,
    scroll: Option<usize>,
    probe: String,
}

impl Panel {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn edit(&mut self, runtime: &Overrides, host: Option<&str>) {
        *self = Self {
            open: true,
            enabled: runtime.snapshot().len() != 0,
            ..Self::default()
        };
        match dns::path().and_then(|p| dns::read(&p)) {
            Ok(rows) => self.entries = rows,
            Err(e) => {
                self.load_error = Some(format!("无法读取 DNS 配置 · {e}"));
                return;
            }
        }
        if let Some(host) = host {
            self.probe = host.into();
            if let Some(i) = self
                .entries
                .iter()
                .position(|r| r.domain.eq_ignore_ascii_case(host))
            {
                self.scroll = Some(i);
            } else {
                self.add(host);
            }
        }
    }

    fn add(&mut self, name: &str) {
        if self.entries.len() >= LIMIT {
            self.error = Some(format!("最多可设置 {LIMIT} 条映射"));
            return;
        }
        self.scroll = Some(self.entries.len());
        self.entries.push(Entry::new(name));
        self.enabled = true;
    }

    fn apply(&mut self, runtime: &Overrides) -> anyhow::Result<()> {
        for row in &mut self.entries {
            row.domain = row.domain.trim().to_ascii_lowercase();
            row.ip = row.ip.trim().to_string();
        }
        let table = Table::compile(&self.entries)?;
        let path = dns::path()?;
        dns::save(&path, &self.entries)?;
        runtime.replace(if self.enabled {
            table
        } else {
            Table::default()
        });
        Ok(())
    }

    pub fn show(&mut self, ctx: &Context, runtime: &Overrides) {
        if !self.open {
            return;
        }
        let active = runtime.snapshot().len();
        let mut close = false;
        let modal = egui::Modal::new(Id::new("dns_overrides")).show(ctx, |ui| {
            ui.set_width(642.0);
            ui.horizontal(|ui| {
                ui.heading("自定义 DNS");
                if active > 0 {
                    ui.colored_label(GREEN, format!("{active} 条生效中"));
                } else {
                    ui.weak("未启用");
                }
            });
            if let Some(error) = &self.load_error {
                ui.colored_label(RED, error);
                ui.horizontal(|ui| {
                    if ui.button("重新读取").clicked() {
                        self.edit(runtime, None);
                    }
                    close = ui.button("关闭").clicked();
                });
                return;
            }
            ui.label("指定域名的连接地址，保留原来的 Host、端口和 TLS 校验域名。");
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.enabled, "启用自定义 DNS");
                if ui
                    .add_enabled(self.entries.len() < LIMIT, Button::new("添加映射"))
                    .clicked()
                {
                    self.add("");
                }
            });
            ui.separator();
            let mut remove = None;
            if self.entries.is_empty() {
                ui.add_space(12.);
                ui.weak("点「添加映射」，也可以在会话列表里右键域名添加。");
                ui.add_space(12.);
            } else {
                egui::ScrollArea::vertical()
                    .max_height(217.)
                    .show(ui, |ui| {
                        egui::Grid::new("dns_rows")
                            .num_columns(4)
                            .spacing([10., 6.])
                            .show(ui, |ui| {
                                ui.small("启用");
                                ui.small("域名");
                                ui.small("IPv4 或 IPv6");
                                ui.end_row();
                                for (i, row) in self.entries.iter_mut().enumerate() {
                                    ui.checkbox(&mut row.enabled, "");
                                    let name = ui.add(
                                        TextEdit::singleline(&mut row.domain)
                                            .hint_text("api.example.test")
                                            .desired_width(250.)
                                            .char_limit(256),
                                    );
                                    let ip = ui.add(
                                        TextEdit::singleline(&mut row.ip)
                                            .hint_text("127.0.0.1")
                                            .desired_width(241.)
                                            .char_limit(48),
                                    );
                                    if self.scroll == Some(i) {
                                        name.scroll_to_me(Some(Align::Center));
                                        if row.domain.is_empty() {
                                            name.request_focus();
                                        } else {
                                            ip.request_focus();
                                        }
                                        self.scroll = None;
                                    }
                                    if ui.small_button("移除").clicked() {
                                        remove = Some(i);
                                    }
                                    ui.end_row();
                                }
                            });
                    });
            }
            if let Some(i) = remove {
                self.entries.remove(i);
            }
            ui.weak("精确域名优先。*.example.test 匹配子域，多个通配规则以最长后缀为准。");
            ui.horizontal(|ui| {
                ui.label("匹配预览");
                ui.add(
                    TextEdit::singleline(&mut self.probe)
                        .hint_text("输入域名，无需发起请求")
                        .desired_width(225.)
                        .char_limit(254),
                );
                if !self.probe.is_empty() {
                    if !self.enabled {
                        ui.weak("已关闭");
                    } else {
                        match Table::compile(&self.entries) {
                            Ok(table) => {
                                if let Some(ip) = table.resolve(self.probe.trim()) {
                                    ui.colored_label(ACCENT, ip.to_string());
                                } else {
                                    ui.weak("未匹配，使用系统解析");
                                }
                            }
                            Err(_) => {
                                ui.colored_label(AMBER, "请先补全映射");
                            }
                        }
                    }
                }
            });
            ui.separator();
            ui.weak(
                "对代理流量、请求调试和集合运行生效。已启动的反向代理与端口转发需重启对应监听。",
            );
            ui.weak("映射保存在本机，重开应用后需手动启用。不会修改系统 DNS。");
            if let Some(message) = &self.error {
                ui.colored_label(RED, message);
            }
            ui.horizontal(|ui| {
                if ui.button("保存并应用").clicked() {
                    match self.apply(runtime) {
                        Ok(()) => close = true,
                        Err(e) => self.error = Some(e.to_string()),
                    }
                }
                if ui.button("取消").clicked() {
                    close = true;
                }
            });
        });
        if close || modal.should_close() {
            self.open = false;
        }
    }
}
