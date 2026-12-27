use super::{replay, Broker, Instant, Item, Location, Rule};
use egui::{Button, Color32, Context, Grid, Label, RichText, ScrollArea, TextEdit, Ui};
use std::collections::HashMap;

#[derive(Default)]
pub struct Editor {
    settings: Option<Rule>,
    selected: u64,
    drafts: HashMap<u64, Edit>,
    warning: Option<String>,
}

fn field(ui: &mut Ui, label: &str, value: &mut String, hint: &str, limit: usize) {
    ui.label(label);
    ui.add(
        TextEdit::singleline(value)
            .desired_width(320.)
            .hint_text(hint)
            .char_limit(limit),
    );
    ui.end_row();
}

impl Editor {
    pub fn is_open(&self) -> bool {
        self.settings.is_some() || !self.drafts.is_empty()
    }
    pub fn open(&mut self, broker: &Broker, from: Option<&str>) {
        let mut rule = broker.state.lock().rule.clone().unwrap_or_default();
        if let Some(uri) = from.and_then(|url| url.parse().ok()) {
            rule.location = Location::from_uri(&uri);
        }
        self.settings = Some(rule);
    }
    fn settings(&mut self, ctx: &Context, broker: &Broker) {
        let Some(rule) = &mut self.settings else {
            return;
        };
        let mut open = true;
        let mut close = false;
        egui::Window::new("RPC 消息断点设置")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(480.)
            .show(ctx, |ui| {
                let active = broker.state.lock().rule.clone();
                if let Some(active) = &active {
                    ui.colored_label(Color32::LIGHT_GREEN, format!("生效中  {}", active.location));
                } else {
                    ui.weak("未启用");
                }
                ui.weak("对新录制的 gRPC 和 gRPC-Web 调用生效。按原始地址匹配，忽略查询参数。");
                ui.separator();
                let l = &mut rule.location;
                Grid::new("rpc_rule")
                    .num_columns(2)
                    .spacing([12., 8.])
                    .show(ui, |ui| {
                        field(ui, "协议", &mut l.scheme, "http、https，留空匹配两者", 8);
                        field(
                            ui,
                            "主机",
                            &mut l.host,
                            "例 api.example.test 或 *.example.test",
                            255,
                        );
                        field(ui, "端口", &mut l.port, "留空匹配全部", 5);
                        field(ui, "路径", &mut l.path, "例 /demo.Catalog/*", 1024);
                        ui.label("暂停方向");
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut rule.directions[0], "请求消息");
                            ui.checkbox(&mut rule.directions[1], "响应消息");
                        });
                        ui.end_row();
                    });
                ui.separator();
                ui.weak("解压后限 64 KiB，HTTP 外层压缩、超限或队列满时放行。");
                ui.weak("最多暂停 60 秒。客户端仍会超时。会话仅记录实际转发的内容。");
                let valid = l.validate().and_then(|_| {
                    if rule.directions.contains(&true) {
                        Ok(())
                    } else {
                        Err("至少选择一个暂停方向".into())
                    }
                });
                if let Err(reason) = &valid {
                    ui.colored_label(Color32::LIGHT_RED, reason);
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            valid.is_ok(),
                            Button::new(if broker.active() {
                                "更新断点"
                            } else {
                                "启用断点"
                            }),
                        )
                        .on_hover_text("更新后自动放行已有断点，本次启动有效")
                        .clicked()
                    {
                        broker.configure(Some(rule.clone()));
                        close = true;
                    }
                    if broker.active() && ui.button("停用并放行全部").clicked() {
                        broker.configure(None);
                        close = true;
                    }
                    if ui.button("取消").clicked() {
                        close = true;
                    }
                });
            });
        if close || !open {
            self.settings = None;
        }
    }

    pub fn show(&mut self, ctx: &Context, broker: &Broker) {
        self.settings(ctx, broker);
        let queue = broker.queue();
        self.drafts
            .retain(|id, _| queue.iter().any(|m| m.serial == *id));
        if queue.is_empty() {
            self.warning = None;
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
        if !queue.iter().any(|m| m.serial == self.selected) {
            self.selected = queue[0].serial;
        }
        let mut open = true;
        egui::Window::new("RPC 消息断点")
            .open(&mut open)
            .collapsible(false)
            .min_size([468., 335.])
            .default_size([640., 450.])
            .show(ctx, |ui| {
                ui.set_min_size(ui.available_size());
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{} 条待处理", queue.len()));
                    egui::ComboBox::from_id_salt("rpc_pending")
                        .selected_text(
                            queue
                                .iter()
                                .find(|m| m.serial == self.selected)
                                .unwrap()
                                .label(),
                        )
                        .show_ui(ui, |ui| {
                            for item in &queue {
                                ui.selectable_value(&mut self.selected, item.serial, item.label());
                            }
                        });
                    if ui.button("停用并放行全部").clicked() {
                        broker.configure(None);
                    }
                });
                let item = queue.iter().find(|m| m.serial == self.selected).unwrap();
                let seconds = item
                    .until
                    .saturating_duration_since(Instant::now())
                    .as_secs()
                    + 1;
                ui.horizontal(|ui| {
                    ui.colored_label(Color32::LIGHT_YELLOW, format!("{seconds} 秒后放行"));
                    let url = item.uri.to_string();
                    ui.add(Label::new(RichText::new(&url).monospace()).truncate())
                        .on_hover_text(url);
                });
                let edit = self
                    .drafts
                    .entry(self.selected)
                    .or_insert_with(|| Edit::new(ctx, item));
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.strong(match edit.draft.mode {
                        replay::Mode::Protobuf => "Protobuf 文本",
                        replay::Mode::Hex => "HEX",
                        replay::Mode::Json => "JSON",
                    });
                    if edit.messages.has_text_mode()
                        && ui
                            .small_button(if edit.draft.mode == replay::Mode::Hex {
                                "切到文本"
                            } else {
                                "切到 HEX"
                            })
                            .clicked()
                    {
                        edit.toggle();
                    }
                    ui.weak(format!(
                        "{} · {}",
                        item.stream.transport_label().unwrap_or("原生 gRPC"),
                        edit.messages.compression(0)
                    ));
                    if ui.small_button("还原原文").clicked() {
                        *edit = Edit::new(ctx, item);
                    }
                });
                if let Some(name) = edit.messages.schema_name() {
                    ui.add(Label::new(name).truncate()).on_hover_text(name);
                }
                if let Some(reason) = edit.error.as_ref().or(self.warning.as_ref()) {
                    ui.add(Label::new(RichText::new(reason).color(Color32::LIGHT_RED)).truncate())
                        .on_hover_text(reason);
                }
                let height = (ui.available_height() - 52.).max(85.);
                let id = egui::Id::new("rpc_pause_text");
                if edit.reset
                    || ctx.data(|m| m.get_temp::<u64>(id.with("key"))) != Some(self.selected)
                {
                    egui::text_edit::TextEditState::default().store(ctx, id);
                    ctx.data_mut(|m| m.insert_temp(id.with("key"), self.selected));
                    edit.reset = false;
                }
                ScrollArea::vertical()
                    .id_salt("rpc_pending_text")
                    .max_height(height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let input = TextEdit::multiline(&mut edit.draft.text)
                            .id(id)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY)
                            .min_size(egui::vec2(0., height - 10.))
                            .char_limit(replay::INPUT_CAP + 1);
                        if ui.add(input).changed() {
                            edit.error = None;
                        }
                    });
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if ui.button("原样放行").clicked() {
                        broker.decide(item.serial, None);
                    }
                    if ui
                        .add_enabled(
                            edit.draft.dirty() || edit.messages.changed() > 0,
                            Button::new("执行修改"),
                        )
                        .clicked()
                    {
                        match edit.body() {
                            Ok(replacement) => {
                                if !broker.decide(item.serial, replacement) {
                                    self.warning = Some("消息已超时或连接已关闭".into());
                                }
                            }
                            Err(e) => edit.error = Some(format!("{e:#}")),
                        }
                    }
                    ui.weak("关闭窗口会放行当前队列");
                });
            });
        if !open {
            for item in &queue {
                broker.decide(item.serial, None);
            }
        }
    }
}

impl Item {
    fn label(&self) -> String {
        format!(
            "会话 #{} · {} #{}",
            self.session,
            if self.response { "响应" } else { "请求" },
            self.sequence
        )
    }
}

struct Edit {
    messages: replay::Messages,
    draft: replay::Draft,
    error: Option<String>,
    reset: bool,
}
impl Edit {
    fn new(ctx: &Context, item: &Item) -> Self {
        let messages = item.messages(ctx);
        let (draft, error) = match messages.draft(0, false) {
            Ok(d) => (d, None),
            Err(e) => (
                messages.draft(0, true).expect("validated before enqueue"),
                Some(e.to_string()),
            ),
        };
        Self {
            messages,
            draft,
            error,
            reset: true,
        }
    }
    fn toggle(&mut self) {
        let hex = self.draft.mode != replay::Mode::Hex;
        match self
            .messages
            .apply(0, &mut self.draft)
            .and_then(|_| self.messages.draft(0, hex))
        {
            Ok(draft) => {
                self.draft = draft;
                self.error = None;
                self.reset = true;
            }
            Err(error) => self.error = Some(format!("{error:#}")),
        }
    }
    fn body(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        self.messages.apply(0, &mut self.draft)?;
        self.messages.body()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderMap, HeaderValue};
    use std::time::Duration;

    #[tokio::test]
    async fn rpc_pause_editor_recompresses_json_and_blocks_invalid_edits() {
        use std::io::Write;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(b"{}").unwrap();
        let payload = gzip.finish().unwrap();
        let mut original = vec![1];
        original.extend((payload.len() as u32).to_be_bytes());
        original.extend(payload);
        let ctx = Context::default();
        let broker = Broker::default();
        let mut editor = Editor::default();
        let url = "https://local.test/service/Call";
        editor.open(&broker, Some(url));
        let _ = ctx.run(Default::default(), |ctx| editor.show(ctx, &broker));
        let rule = editor.settings.take().unwrap();
        assert_eq!(rule.location.path, "/service/Call");
        broker.configure(Some(rule));
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("application/grpc+json"),
        );
        headers.insert("grpc-encoding", HeaderValue::from_static("gzip"));
        let r = broker.route(&url.parse().unwrap()).unwrap();
        assert!(r.lane(1, true, &headers).is_none());
        let lane = r.lane(1, false, &headers).unwrap();
        let task = tokio::spawn(async move { lane.edit(1, &original).await });
        tokio::task::yield_now().await;
        let _ = ctx.run(Default::default(), |ctx| editor.show(ctx, &broker));
        assert_eq!(editor.drafts.len(), 1);
        let draft = editor.drafts.get_mut(&editor.selected).unwrap();
        assert_eq!(draft.draft.text, "{}");
        draft.draft.text = "{".into();
        assert!(draft.body().is_err());
        draft.draft.text = r#"{"changed":true}"#.into();
        let decision = draft.body().unwrap();
        assert!(broker.decide(editor.selected, decision));
        let result = task.await.unwrap().unwrap();
        assert_eq!(result[0], 1);
        assert_eq!(
            crate::store::decode_one("gzip", &result[5..]).unwrap(),
            br#"{"changed":true}"#
        );
        let _ = ctx.run(Default::default(), |ctx| editor.show(ctx, &broker));
        assert!(editor.drafts.is_empty());
    }

    #[tokio::test]
    async fn rpc_pause_timeout_cancellation_and_queue_overflow_release_originals() {
        let uri = "http://localhost/service/Call".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/grpc"));
        let broker = Broker::default();
        broker.configure(Some(Rule {
            location: Location::from_uri(&uri),
            directions: [true, true],
        }));
        let route = broker.route(&uri).unwrap();
        let lane = route.lane(1, false, &headers).unwrap();
        assert!(lane
            .with_timeout(1, &[0; 5], Duration::from_millis(1))
            .await
            .is_none());
        assert_eq!(broker.waiting(), 0);
        let mut tasks = Vec::new();
        for _ in 0..super::super::MAX_PENDING {
            let lane = route.lane(1, false, &headers).unwrap();
            tasks.push(tokio::spawn(async move { lane.edit(1, &[0; 5]).await }));
        }
        tokio::task::yield_now().await;
        assert_eq!(broker.waiting(), super::super::MAX_PENDING);
        assert!(lane.edit(1, &[0; 5]).await.is_none());
        let aborted = tasks.pop().unwrap();
        aborted.abort();
        assert!(aborted.await.is_err());
        assert_eq!(broker.waiting(), super::super::MAX_PENDING - 1);
        broker.release(|id| id == 1);
        for t in tasks {
            assert!(t.await.unwrap().is_none());
        }
        assert_eq!(broker.waiting(), 0);
    }
}
