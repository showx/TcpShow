use super::*;

impl TcpShowApp {
    pub(super) fn tools_menu(&mut self, ui: &mut egui::Ui) {
        let mirroring = self.store.mirror.active();
        let identifying = self.store.processes.active();
        let running = self.repeat.running();
        let reverse = self.listeners.active(true);
        let forwarding = self.listeners.active(false);
        let socks = self.socks.active();
        let dns = self.store.dns.snapshot().len() > 0;
        let rpc_breaks = self.store.rpc_breaks.active();
        let label = if running
            || mirroring
            || identifying
            || reverse
            || forwarding
            || dns
            || socks
            || rpc_breaks
        {
            "● 工具"
        } else {
            "工具"
        };
        ui.menu_button(label, |ui| {
            ui.set_min_width(170.0);
            if ui.button("环境变量…").clicked() {
                self.composer.manage_environments();
                ui.close_menu();
            }
            if ui.button("接口集合…").clicked() {
                self.library.browse();
                ui.close_menu();
            }
            if ui.button("批量运行接口…").clicked() {
                self.library.open_runner();
                ui.close_menu();
            }
            ui.separator();
            if ui
                .button(if socks {
                    "● SOCKS 代理…"
                } else {
                    "SOCKS 代理…"
                })
                .clicked()
            {
                self.socks.open();
                ui.close_menu();
            }
            if ui
                .button(if dns {
                    "● 自定义 DNS…"
                } else {
                    "自定义 DNS…"
                })
                .clicked()
            {
                self.dns.edit(&self.store.dns, None);
                ui.close_menu();
            }
            if dns && ui.button("停用自定义 DNS").clicked() {
                self.store.dns.replace(Default::default());
                ui.close_menu();
            }
            if ui
                .button(if reverse {
                    "● 反向代理…"
                } else {
                    "反向代理…"
                })
                .clicked()
            {
                self.listeners.open(true, None);
                ui.close_menu();
            }
            if ui
                .button(if forwarding {
                    "● 端口转发…"
                } else {
                    "端口转发…"
                })
                .clicked()
            {
                self.listeners.open(false, None);
                ui.close_menu();
            }
            ui.separator();
            if ui
                .button(if identifying {
                    "● 进程关联…"
                } else {
                    "进程关联…"
                })
                .clicked()
            {
                self.process.edit(&self.store.processes, None);
                ui.close_menu();
            }
            if ui
                .button(if mirroring {
                    "● 响应镜像…"
                } else {
                    "响应镜像…"
                })
                .clicked()
            {
                self.mirror.open(None);
                ui.close_menu();
            }
            ui.separator();
            crate::grpc::descriptors::menu(ui);
            if ui
                .button(if rpc_breaks {
                    "● RPC 消息断点…"
                } else {
                    "RPC 消息断点…"
                })
                .clicked()
            {
                self.rpc_editor.open(&self.store.rpc_breaks, None);
                ui.close_menu();
            }
            if rpc_breaks {
                let waiting = self.store.rpc_breaks.waiting();
                if ui
                    .button(format!("停用 RPC 断点并放行 · {waiting}"))
                    .clicked()
                {
                    self.store.rpc_breaks.configure(None);
                    ui.close_menu();
                }
            }
            let rpc = self
                .detail
                .as_ref()
                .filter(|d| d.grpc.is_some())
                .map(|d| d.id);
            if ui
                .add_enabled(!running && rpc.is_some(), Button::new("编辑并重发 RPC…"))
                .on_disabled_hover_text("请先选择 gRPC 或 gRPC-Web 请求，并等待当前发送结束")
                .clicked()
            {
                if let Some(id) = rpc {
                    self.session_action(SessionAction::ReplayRpc(
                        id,
                        0,
                        crate::grpc::descriptors::Current::get(ui.ctx()),
                    ));
                }
                ui.close_menu();
            }
            let validation = self.detail.as_ref().filter(|d| d.editable).map(|d| d.id);
            if ui
                .add_enabled(validation.is_some(), Button::new("校验响应…"))
                .on_hover_text("在本机校验 HTML、CSS、SVG、Feed、JSON 或 XML")
                .on_disabled_hover_text("请先选择 HTTP 或 HTTPS 会话")
                .clicked()
            {
                if let Some(id) = validation {
                    self.composer.open = false;
                    self.connection.open = false;
                    self.session_action(SessionAction::Validate(id));
                }
                ui.close_menu();
            }
            ui.separator();
            if self.repeat.has_hidden_results() && ui.button("查看重复请求结果…").clicked()
            {
                self.repeat.reopen();
                ui.close_menu();
            }
            if running {
                if ui.button("取消重复请求").clicked() {
                    self.repeat.cancel();
                    ui.close_menu();
                }
            } else {
                let selected = self.detail.as_ref().filter(|d| d.editable).map(|d| d.id);
                for (advanced, text) in [(false, "重复请求…"), (true, "高级重复请求…")]
                {
                    if ui
                        .add_enabled(selected.is_some(), Button::new(text))
                        .on_disabled_hover_text("请先选择一条 HTTP 或 HTTPS 请求")
                        .clicked()
                    {
                        if let Some(id) = selected {
                            self.session_action(SessionAction::Repeat(id, advanced));
                        }
                        ui.close_menu();
                    }
                }
            }
        });
    }

    pub(super) fn tool_windows(&mut self, ctx: &Context) {
        self.socks.show(ctx, self.proxy.as_ref().map(|p| &p.socks));
        self.dns.show(ctx, &self.store.dns);
        self.process.show(ctx, &self.store.processes);
        self.mirror.show(ctx, &self.store.mirror);
        self.listeners
            .show(ctx, self.proxy.as_ref().map(|p| &p.listeners));
        if let Some(id) = self.repeat.show(ctx, &self.store) {
            let validation = self.repeat.take_validation();
            let Some(tab) = self.store.inspect(id, |s| s.capture.tab) else {
                self.toast("这条记录已移除");
                return;
            };
            self.connection.open = false;
            self.composer.open = false;
            self.show_live_session(tab);
            self.sync_view();
            if !self.summaries.iter().any(|row| row.id == id) {
                self.filter.clear();
                self.structure.only = false;
                self.seen_gen = 0;
                self.sync_view();
            }
            self.session_action(SessionAction::Select(id));
            if let Some(kind) = validation {
                self.inspector.validate_as(kind);
            }
            self.scroll_selected = true;
        }
    }
}
