use crate::export::{self, Format};
use std::io::Write;
use std::path::PathBuf;

use super::*;
use crate::rules::Kind;

pub(super) enum FileResult {
    Opened(tabs::Opened),
    Saved {
        title: &'static str,
        written: usize,
        requested: usize,
        path: PathBuf,
    },
}

#[derive(Clone, Copy)]
pub(super) enum Save {
    Native,
    Charles(crate::charles::Format),
    Har,
    Summary(Format),
}

impl TcpShowApp {
    pub(super) fn reset_view(&mut self) {
        self.structure = structure::Structure::with_focus(
            std::mem::take(&mut self.structure.focused),
            self.structure.only,
        );
        self.inspector = Inspector::default();
        self.detail = None;
        self.seen_gen = 0;
        self.scroll_selected = !self.follow;
        self.sync_view();
    }

    pub(super) fn finish_file(&mut self, result: Result<FileResult, String>) {
        let task = self.file_task.take().unwrap_or("处理会话文件");
        match result {
            Ok(FileResult::Opened(opened)) => self.finish_open(opened),
            Ok(FileResult::Saved {
                title,
                written,
                requested,
                path,
            }) => {
                let skipped = requested - written;
                let suffix = if skipped == 0 {
                    String::new()
                } else {
                    format!("（{skipped} 条记录已移除或不适用）")
                };
                self.popup = Some(Popup {
                    title: title.into(),
                    body: format!("{written} 条会话{suffix}\n{}", path.display()),
                });
            }
            Err(err) => {
                self.popup = Some(Popup {
                    title: format!("{task}失败"),
                    body: err,
                })
            }
        }
    }

    pub(super) fn run_file(
        &mut self,
        label: &'static str,
        job: impl FnOnce() -> anyhow::Result<FileResult> + Send + 'static,
    ) {
        let tx = self.tx.clone();
        self.file_task = Some(label);
        std::thread::spawn(move || {
            let _ = tx.send(Event::File(job().map_err(|err| err.to_string())));
        });
    }

    pub(super) fn save_results(&mut self, kind: Save) {
        if self.file_task.is_some() {
            return;
        }
        self.sync_view();
        let ids: Vec<_> = self.summaries.iter().map(|s| s.id).collect();
        if ids.is_empty() {
            self.toast("当前没有可保存的会话");
        } else if matches!(kind, Save::Native | Save::Charles(_)) {
            self.confirm_save = Some((ids, kind));
        } else {
            self.save_file(ids, kind);
        }
    }

    pub(super) fn save_dialog(&mut self, ctx: &Context) {
        let Some((ids, kind)) = &mut self.confirm_save else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        let modal = egui::Modal::new(Id::new("save_sessions")).show(ctx, |ui| {
            ui.set_width(430.0);
            if let Save::Charles(format) = kind {
                use crate::charles::Format;
                ui.heading(format!("导出为 Charles · {} 条会话", ids.len()));
                ui.weak("将导出当前筛选结果中的 HTTP(S) 事务，跳过 TCP、UDP 和 WebSocket 帧。");
                ui.separator();
                for choice in Format::ALL {
                    ui.radio_value(format, choice, choice.label().0.trim_end_matches('…'));
                }
                ui.add_space(4.0);
                ui.weak(match format {
                    Format::Zip => "推荐用于交换二进制正文、HTTP/2 事务和备注。",
                    Format::Json => "包含完整事务和可用的正文，与 JSON 摘要不同。",
                    Format::Xml => "正文以 Base64 写入。Charles XML 不保留备注。",
                    Format::Trace => "Charles 5.1 读取 Trace 时可能在正文末尾多加换行，且不显示备注。",
                    Format::Legacy => "通过本机 Charles 的离线转换工具写入旧版会话。",
                });
                ui.separator();
                ui.label("文件包含地址、查询参数、消息头和已捕获的正文。");
            } else {
                ui.heading(format!("保存 {} 条会话", ids.len()));
                ui.label("文件会保留查询参数、消息头、备注、进程信息、已捕获的请求和响应原始字节、预览。正在传输的会话只保存当前进度。");
            }
            ui.colored_label(AMBER, "会话文件未加密，可能包含登录凭据和个人信息。");
            ui.weak("需要分享时，可改用「更多」中的 HAR 元数据导出。");
            ui.separator();
            ui.horizontal(|ui| {
                save = ui.button("选择保存位置…").clicked();
                cancel = ui.button("取消").clicked();
            });
        });
        if save {
            let (ids, kind) = self.confirm_save.take().unwrap();
            self.save_file(ids, kind);
        } else if cancel || modal.should_close() {
            self.confirm_save = None;
        }
    }

    fn save_file(&mut self, ids: Vec<u64>, kind: Save) {
        let (label, extension, title) = match kind {
            Save::Charles(format) => format.label(),
            Save::Har => ("导出 HAR 元数据", "har", "HAR 已导出"),
            Save::Native => ("保存会话", "tcpshow", "会话已保存"),
            Save::Summary(Format::Csv) => ("导出 CSV 摘要", "csv", "CSV 已导出"),
            Save::Summary(Format::Json) => ("导出 JSON 摘要", "json", "JSON 已导出"),
        };
        let Some(path) = rfd::FileDialog::new()
            .set_title(label)
            .add_filter(label, &[extension])
            .set_file_name(format!("TcpShow.{extension}"))
            .save_file()
        else {
            return;
        };
        let store = Arc::clone(self.viewed_store());
        self.run_file(label, move || {
            let written = match kind {
                Save::Charles(format) => crate::charles::save(&store, &ids, &path, format)?,
                Save::Native => store.save_archive(&ids, &path)?,
                Save::Har => export::save_har(&store, &ids, &path)?,
                Save::Summary(format) => export::save(&store, &ids, &path, format)?,
            };
            Ok(FileResult::Saved {
                title,
                written,
                requested: ids.len(),
                path,
            })
        });
    }

    pub(super) fn session_controls(&mut self, ui: &mut egui::Ui) {
        let can_save = self.file_task.is_none() && !self.summaries.is_empty();
        ui.menu_button("更多", |ui| {
            if ui
                .add(Button::new("新建实时会话").shortcut_text("⌘N"))
                .clicked()
            {
                ui.close_menu();
                self.new_capture();
            }
            if ui
                .add_enabled(
                    self.file_task.is_none(),
                    Button::new("打开会话、HAR 或 Charles…").shortcut_text("⌘O"),
                )
                .clicked()
            {
                ui.close_menu();
                self.open_archive();
            }
            if ui
                .add_enabled(can_save, Button::new("保存当前结果…").shortcut_text("⌘S"))
                .clicked()
            {
                ui.close_menu();
                self.save_results(Save::Native);
            }
            if ui
                .add_enabled(can_save, Button::new("导出当前结果为 HAR…"))
                .on_hover_text("仅导出 HTTP(S) 脱敏元数据，跳过 TCP 和 UDP 转发")
                .clicked()
            {
                ui.close_menu();
                self.save_results(Save::Har);
            }
            if ui
                .add_enabled(can_save, Button::new("导出为 Charles…"))
                .clicked()
            {
                ui.close_menu();
                self.save_results(Save::Charles(crate::charles::Format::Zip));
            }
            for (format, label) in [
                (Format::Csv, "导出 CSV 摘要…"),
                (Format::Json, "导出 JSON 摘要…"),
            ] {
                if ui
                    .add_enabled(can_save, Button::new(label))
                    .on_hover_text("只导出当前筛选结果的摘要，不含查询参数、消息头或正文")
                    .clicked()
                {
                    ui.close_menu();
                    self.save_results(Save::Summary(format));
                }
            }
            ui.separator();
            let archive = if self.autosave.active() {
                "● 定时归档…"
            } else {
                "定时归档…"
            };
            if ui.button(archive).clicked() {
                self.autosave.open();
                ui.close_menu();
            }
            if self.tabs.is_live() {
                ui.separator();
                if ui
                    .add_enabled(
                        self.file_task.is_none() && !self.autosave.busy(),
                        Button::new("清空当前标签"),
                    )
                    .clicked()
                {
                    self.confirm_clear();
                    ui.close_menu();
                }
            }
        });
        if self.tabs.is_live() {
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
            if self.mode != ListMode::Structure {
                ui.checkbox(&mut self.follow, "跟随最新");
            }
        }
        let base = self.compare.baseline(self.tabs.id());
        let title = base.map_or("比较".into(), |id| format!("比较 · #{}", id.id));
        ui.menu_button(title, |ui| {
            ui.set_max_width(320.0);
            if let Some(caption) = self.compare.baseline_caption() {
                ui.weak(caption);
                if ui.button("在当前标签查找同方法和路径").clicked() {
                    if let Some(filter) = self.compare.matching_filter() {
                        self.filter = filter;
                        self.structure.only = false;
                        self.seen_gen = 0;
                        self.sync_view();
                    }
                    ui.close_menu();
                }
                ui.separator();
            } else {
                ui.weak("设定基准后，可切换到其他标签比较");
            }
            if let Some(id) = self.selected {
                if let Some(action) = compare_menu(ui, id, base) {
                    self.session_action(action);
                }
            } else {
                ui.weak("请先选择一条会话");
            }
            if self.compare.has_result() && ui.button("查看上次比较").clicked() {
                self.compare.reopen();
                ui.close_menu();
            }
            if base.is_some() && ui.button("清除比较基准").clicked() {
                self.compare.clear();
                ui.close_menu();
            }
        });
    }

    fn save_body(&mut self, id: u64, response: bool) {
        if self.file_task.is_some() {
            self.toast("请等待文件操作完成");
            return;
        }
        // Snapshot the selected side once, before opening the native save panel.
        let payload = self
            .viewed_store()
            .inspect(id, |s| {
                let partial = if response {
                    s.resp_truncated || s.duration.is_none()
                } else {
                    s.req_truncated || !s.capture.request_size_known
                };
                s.body_bytes(response)
                    .map(|bytes| (bytes.to_vec(), partial))
            })
            .flatten();
        let Some((bytes, partial)) = payload else {
            self.toast("没有可保存的正文字节，旧会话可能只有文本预览");
            return;
        };
        let part = if partial { "-partial" } else { "" };
        let side = if response { "response" } else { "request" };
        let description = if partial {
            "保存已捕获的部分正文"
        } else {
            "保存正文"
        };
        let Some(path) = rfd::FileDialog::new()
            .set_title(format!(
                "{description} · {} 字节，可能含敏感信息",
                bytes.len()
            ))
            .set_file_name(format!("TcpShow-{id}-{side}{part}.bin"))
            .save_file()
        else {
            return;
        };
        self.run_file(description, move || {
            let mut file = tempfile::NamedTempFile::new_in(
                path.parent()
                    .ok_or_else(|| anyhow::anyhow!("保存位置无效"))?,
            )?;
            file.write_all(&bytes)?;
            file.as_file().sync_all()?;
            file.persist(&path)?;
            Ok(FileResult::Saved {
                title: if partial {
                    "已保存部分正文"
                } else {
                    "正文已保存"
                },
                written: 1,
                requested: 1,
                path,
            })
        });
    }

    pub(super) fn session_action(&mut self, action: SessionAction) {
        match action {
            SessionAction::Edit(id) => self.edit_capture(id),
            SessionAction::ReplayRpc(id, n, schema) => {
                let Some(session) = self.viewed_store().inspect(id, Clone::clone) else {
                    self.toast("这条记录已移除");
                    return;
                };
                if let Err(error) = self.repeat.open_rpc(&session, schema, n) {
                    self.toast(error);
                }
            }
            SessionAction::SaveBody(id, response) => self.save_body(id, response),
            SessionAction::Validate(id) => {
                self.session_action(SessionAction::Select(id));
                self.inspector.validate_response();
            }
            SessionAction::Repeat(id, advanced) => {
                let store = self.viewed_store().clone();
                match store.inspect(id, |session| self.repeat.open(session, advanced)) {
                    Some(Ok(())) => {}
                    Some(Err(error)) => self.toast(error),
                    None => self.toast("这条记录已移除"),
                }
            }
            SessionAction::Listener(id, reverse) => {
                if let Some(url) = self.viewed_store().inspect(id, |s| s.url.clone()) {
                    self.listeners.open(reverse, Some(&url));
                } else {
                    self.toast("这条记录已移除");
                }
            }
            SessionAction::Mirror(id) | SessionAction::Process(id) => {
                let Some(uri) = self
                    .viewed_store()
                    .inspect(id, |s| s.url.parse::<http::Uri>().ok())
                    .flatten()
                else {
                    self.toast("无法获取这条记录的地址");
                    return;
                };
                if matches!(action, SessionAction::Mirror(_)) {
                    self.mirror.open(Some(&uri));
                } else {
                    self.process.edit(&self.store.processes, Some(&uri));
                }
            }
            SessionAction::Dns(host) => {
                if let Some(domain) = host.parse::<http::uri::Authority>().ok().filter(|a| {
                    a.host()
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_err()
                }) {
                    self.dns.edit(&self.store.dns, Some(domain.host()));
                } else {
                    self.toast("自定义 DNS 需要选择域名");
                }
            }
            SessionAction::FilterPid(pid) => {
                self.filter = format!("pid:{pid}");
                self.sync_view();
            }
            SessionAction::Select(id) => {
                self.selected = Some(id);
                self.follow = false;
                self.load_detail();
            }
            SessionAction::Base(id) | SessionAction::Compare(id) => {
                let Some(snapshot) = self.viewed_store().inspect(id, Clone::clone) else {
                    self.toast("这条记录已移除");
                    return;
                };
                if matches!(action, SessionAction::Base(_)) {
                    self.compare.set_baseline(self.tabs.source(), snapshot);
                    self.toast(format!("已设基准 #{id}，可切换标签选择对照请求"));
                } else {
                    self.compare.compare(self.tabs.source(), snapshot);
                }
            }
            SessionAction::Focus(origin) => {
                self.structure.focus(origin);
                self.seen_gen = 0;
                self.sync_view();
            }
            SessionAction::HostRule(host, kind) => match format!("{host}/*").parse() {
                Ok(uri) => self.rule_panel.open(&self.rules, kind, Some(&uri)),
                Err(_) => self.toast("无法获取主机地址"),
            },
            SessionAction::Rule(id, kind) => {
                let url = self
                    .viewed_store()
                    .inspect(id, |s| s.url.parse::<http::Uri>().ok())
                    .flatten();
                if let Some(uri) = url {
                    self.rule_panel.open(&self.rules, kind, Some(&uri));
                } else {
                    self.toast("无法获取这条记录的地址");
                }
            }
            SessionAction::Network(id) => {
                if let Some(row) = self.summaries.iter().find(|s| s.id == id) {
                    self.network.open(Some(&row.host));
                }
            }
        }
    }
}

pub(super) enum SessionAction {
    ReplayRpc(u64, usize, crate::grpc::descriptors::Current),
    Select(u64),
    Edit(u64),
    SaveBody(u64, bool),
    Validate(u64),
    Repeat(u64, bool),
    Listener(u64, bool),
    Mirror(u64),
    Process(u64),
    Dns(String),
    FilterPid(u32),
    Base(u64),
    Compare(u64),
    Network(u64),
    Rule(u64, Kind),
    HostRule(String, Kind),
    Focus(String),
}

fn compare_menu(
    ui: &mut egui::Ui,
    id: u64,
    baseline: Option<super::compare::Base>,
) -> Option<SessionAction> {
    if let Some(base) = baseline.filter(|base| !base.same_request(id)) {
        let source = if base.other_tab {
            "其他标签的 "
        } else {
            ""
        };
        if ui
            .button(format!("将 #{id} 与{source}#{} 比较", base.id))
            .clicked()
        {
            ui.close_menu();
            return Some(SessionAction::Compare(id));
        }
    }
    let label = if baseline.is_some_and(|base| base.same_request(id)) {
        format!("更新基准 #{id} 的快照")
    } else {
        format!("将 #{id} 设为比较基准")
    };
    if ui.button(label).clicked() {
        ui.close_menu();
        return Some(SessionAction::Base(id));
    }
    None
}

pub(super) fn session_menu(
    ui: &mut egui::Ui,
    row: &Summary,
    baseline: Option<super::compare::Base>,
) -> Option<SessionAction> {
    let id = row.id;
    let web = matches!(row.scheme.as_str(), "http" | "https") && row.method != "CONNECT";
    let http = web && !row.grpc && row.status != 101 && row.content_type != "websocket";
    if web {
        for kind in Kind::ALL {
            if !http && !row.grpc && !matches!(kind, Kind::Block | Kind::Recording) {
                continue;
            }
            if ui.button(format!("{}…", kind.label())).clicked() {
                ui.close_menu();
                return Some(SessionAction::Rule(id, kind));
            }
        }
        ui.separator();
    }
    if web {
        let mut save = None;
        ui.menu_button("保存正文", |ui| {
            for (side, label) in [(false, "请求正文…"), (true, "响应正文…")] {
                if ui.button(label).clicked() {
                    save = Some(SessionAction::SaveBody(id, side));
                    ui.close_menu();
                }
            }
        });
        if save.is_some() {
            ui.close_menu();
            return save;
        }
    }
    let action = if ui.button("查看这条").clicked() {
        SessionAction::Select(id)
    } else if http && ui.button("校验响应…").clicked() {
        SessionAction::Validate(id)
    } else if row.grpc && ui.button("编辑并重发 RPC…").clicked() {
        SessionAction::ReplayRpc(id, 0, crate::grpc::descriptors::Current::get(ui.ctx()))
    } else if http && ui.button("编辑并发送…").clicked() {
        SessionAction::Edit(id)
    } else if http && ui.button("重复请求…").clicked() {
        SessionAction::Repeat(id, false)
    } else if http && ui.button("高级重复请求…").clicked() {
        SessionAction::Repeat(id, true)
    } else if http && ui.button("响应镜像…").clicked() {
        SessionAction::Mirror(id)
    } else if web && ui.button("关联客户端进程…").clicked() {
        SessionAction::Process(id)
    } else if let Some(p) = row
        .process
        .as_ref()
        .filter(|p| ui.button(format!("仅显示 PID {}", p.pid)).clicked())
    {
        SessionAction::FilterPid(p.pid)
    } else if web && ui.button("为此主机设置 DNS…").clicked() {
        SessionAction::Dns(row.host.clone())
    } else if web && ui.button("反向代理…").clicked() {
        SessionAction::Listener(id, true)
    } else if ui.button("端口转发…").clicked() {
        SessionAction::Listener(id, false)
    } else if web && ui.button("为此主机设置网络工具…").clicked() {
        SessionAction::Network(id)
    } else {
        ui.separator();
        return compare_menu(ui, id, baseline);
    };
    ui.close_menu();
    Some(action)
}
