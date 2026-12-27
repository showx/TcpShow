use std::collections::HashSet;
use std::fs;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _};
use egui::{ComboBox, Id, Modal, ScrollArea, TextEdit, Ui};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{Draft, Prepared};

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Profiles {
    active: Option<usize>,
    profiles: Vec<Profile>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Profile {
    name: String,
    variables: Vec<Variable>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Variable {
    name: String,
    // null records a secret slot. Its contents are never serialized.
    value: Option<String>,
    #[serde(skip)]
    secret: String,
}

fn path() -> anyhow::Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("无法定位配置目录")?
        .join("TcpShow")
        .join("environments.json"))
}

pub(super) fn valid_key(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

impl Profiles {
    pub(super) fn prepare(&self, draft: &Draft) -> Result<Prepared, String> {
        prepare(
            draft,
            self.current().map_or(&[], |p| p.variables.as_slice()),
        )
    }
    pub(super) fn name(&self) -> &str {
        self.current().map_or("无环境", |p| &p.name)
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.active.is_some_and(|i| i >= self.profiles.len()) {
            bail!("选中的环境不存在。");
        }
        let mut names = HashSet::new();
        for profile in &self.profiles {
            let name = &profile.name;
            if name.trim().is_empty() || name.trim() != name || !names.insert(name) {
                bail!("环境名不能为空、重复或带首尾空格。");
            }
            let mut keys = HashSet::new();
            for var in &profile.variables {
                if !valid_key(&var.name) || !keys.insert(&var.name) {
                    bail!("「{name}」中变量名须唯一，只能使用字母、数字、点、减号和下划线。");
                }
                if var
                    .value
                    .as_ref()
                    .unwrap_or(&var.secret)
                    .contains(['\r', '\n'])
                {
                    bail!("「{name}」中的变量值不能换行。");
                }
            }
        }
        Ok(())
    }

    fn load(path: &Path) -> anyhow::Result<Self> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let profiles: Self = serde_json::from_reader(BufReader::new(file))?;
        profiles.validate()?;
        Ok(profiles)
    }

    fn save(&self, path: &Path) -> anyhow::Result<()> {
        self.validate()?;
        let dir = path.parent().context("无法定位环境配置目录")?;
        fs::create_dir_all(dir)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        serde_json::to_writer_pretty(&mut tmp, self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    }

    fn current(&self) -> Option<&Profile> {
        self.active.and_then(|i| self.profiles.get(i))
    }

    pub(super) fn selector(&mut self, ui: &mut Ui) -> bool {
        let before = self.active;
        let selected = self.name();
        ComboBox::from_id_salt("current_environment")
            .width(152.0)
            .truncate()
            .selected_text(selected)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.active, None, "无环境");
                for (i, p) in self.profiles.iter().enumerate() {
                    ui.selectable_value(&mut self.active, Some(i), &p.name);
                }
            });
        self.active != before
    }

    fn add(&mut self) {
        let name = (1usize..)
            .map(|i| format!("环境 {i}"))
            .find(|name| !self.profiles.iter().any(|p| p.name == *name))
            .unwrap();
        self.active = Some(self.profiles.len());
        self.profiles.push(Profile {
            name,
            variables: Vec::new(),
        });
    }

    fn edit(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            self.selector(ui);
            if ui.button("新建环境").clicked() {
                self.add();
            }
            if let Some(i) = self.active {
                if ui.button("删除环境").clicked() {
                    self.profiles.remove(i);
                    self.active = i
                        .checked_sub(1)
                        .or((!self.profiles.is_empty()).then_some(0));
                }
            }
        });
        let Some(i) = self.active else {
            ui.weak("请选择或新建环境。选择「无环境」并保存可停用变量。");
            return;
        };
        let profile = &mut self.profiles[i];
        ui.horizontal(|ui| {
            ui.label("环境名");
            ui.text_edit_singleline(&mut profile.name);
            if ui.button("添加变量").clicked() {
                profile.variables.push(Variable {
                    name: String::new(),
                    value: Some(String::new()),
                    secret: String::new(),
                });
            }
        });
        ui.separator();
        let mut remove = None;
        ScrollArea::vertical()
            .id_salt(("environment_variables", i))
            .max_height(235.0)
            .show(ui, |ui| {
                if profile.variables.is_empty() {
                    ui.weak("尚无变量，点「添加变量」开始。");
                }
                for (j, var) in profile.variables.iter_mut().enumerate() {
                    ui.push_id((i, j), |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                TextEdit::singleline(&mut var.name)
                                    .desired_width(135.0)
                                    .hint_text("变量名"),
                            );
                            let secret = var.value.is_none();
                            let value = var.value.as_mut().unwrap_or(&mut var.secret);
                            ui.add(
                                TextEdit::singleline(value)
                                    .id_salt(("variable_value", secret))
                                    .password(secret)
                                    .desired_width(255.0)
                                    .hint_text(if secret {
                                        "仅本次运行有效"
                                    } else {
                                        "值"
                                    }),
                            );
                            let mut hide = secret;
                            if ui
                                .checkbox(&mut hide, "秘密")
                                .on_hover_text("勾选后不保存变量值。取消勾选会清空秘密值。")
                                .changed()
                            {
                                if hide {
                                    var.secret = var.value.take().unwrap_or_default();
                                } else {
                                    var.secret.clear();
                                    var.value = Some(String::new());
                                }
                            }
                            if ui.small_button("移除").clicked() {
                                remove = Some(j);
                            }
                        });
                    });
                }
            });
        if let Some(j) = remove {
            profile.variables.remove(j);
        }
    }
}

pub(super) struct Environments {
    pub(super) saved: Profiles,
    editing: Option<Profiles>,
    error: Option<String>,
    load_error: Option<String>,
}

impl Default for Environments {
    fn default() -> Self {
        let (saved, load_error) = match path().and_then(|file| Profiles::load(&file)) {
            Ok(profiles) => (profiles, None),
            Err(err) => (
                Profiles::default(),
                Some(format!("读取 environments.json 失败，已保留原文件 · {err}")),
            ),
        };
        Self {
            saved,
            editing: None,
            error: None,
            load_error,
        }
    }
}

impl Environments {
    pub(super) fn open(&mut self) {
        self.error = None;
        let mut profiles = self.saved.clone();
        if profiles.profiles.is_empty() {
            profiles.add();
        }
        self.editing = Some(profiles);
    }

    pub(super) fn toolbar(&mut self, ui: &mut Ui) {
        let before = self.saved.active;
        if self.saved.selector(ui) {
            if let Err(err) = path().and_then(|file| self.saved.save(&file)) {
                self.saved.active = before;
                self.open();
                self.error = Some(format!("切换环境失败 · {err}"));
            }
        }
        if ui.button("环境变量…").clicked() {
            self.open();
        }
        if let Some(err) = &self.load_error {
            ui.colored_label(ui.visuals().error_fg_color, "读取失败")
                .on_hover_text(err);
        }
    }

    pub(super) fn dialog(&mut self, ctx: &egui::Context) {
        let Some(edit) = &mut self.editing else {
            return;
        };
        let mut close = false;
        let mut retry = false;
        let response = Modal::new(Id::new("request_environments")).show(ctx, |ui| {
            ui.set_width(560.0);
            ui.heading("环境变量");
            if let Some(err) = &self.load_error {
                ui.colored_label(ui.visuals().error_fg_color, err);
                ui.horizontal(|ui| {
                    retry = ui.button("重新读取").clicked();
                    close = ui.button("关闭").clicked();
                });
                return;
            }
            ui.small("在 URL、请求头或正文中使用 {{name}}。查询参数中的变量会自动编码。");
            ui.small("普通值以明文保存在本机。秘密值仅本次运行有效，预览会隐藏它。");
            ui.add_space(5.0);
            edit.edit(ui);
            ui.separator();
            if let Some(err) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, err);
            }
            ui.horizontal(|ui| {
                if ui.button("保存并应用").clicked() {
                    match path().and_then(|file| edit.save(&file)) {
                        Ok(()) => {
                            self.saved = std::mem::take(edit);
                            close = true;
                        }
                        Err(err) => self.error = Some(format!("无法保存环境 · {err}")),
                    }
                }
                close |= ui.button("取消").clicked();
            });
        });
        if retry {
            *self = Self::default();
        } else if close || response.should_close() {
            self.editing = None;
        }
    }

    fn variables(&self) -> &[Variable] {
        self.saved.current().map_or(&[], |p| p.variables.as_slice())
    }

    pub(super) fn prepare(&self, draft: &Draft) -> Result<Prepared, String> {
        self.saved.prepare(draft)
    }

    pub(super) fn preview(
        &self,
        draft: &Draft,
        dns: &crate::dns::Overrides,
    ) -> Result<String, String> {
        let plan = self.prepare(draft)?.resolve(dns);
        let mut headers = expand(&draft.headers, self.variables(), false, None)?;
        if let Some(auth) = draft.auth.preview() {
            if !headers.is_empty() && !headers.ends_with('\n') {
                headers.push('\n');
            }
            headers.push_str(&auth);
        }
        let body = expand(&draft.body, self.variables(), false, None)?;
        Ok(format!("{}\n{}\n\n{}", plan.destination(), headers, body))
    }
}

#[cfg(test)]
pub(super) fn plain(draft: &Draft) -> Prepared {
    prepare(draft, &[]).unwrap()
}

// Keep the draft intact, including when a collection is saved during an in-flight request.
fn prepare(draft: &Draft, vars: &[Variable]) -> Result<Prepared, String> {
    let mut mask = Mask::default();
    let url = expand(&draft.url, vars, true, Some(&mut mask))?;
    let public_url = if mask.0.is_empty() {
        None
    } else {
        Some(expand(&draft.url, vars, true, None)?)
    };
    let headers = expand(&draft.headers, vars, false, Some(&mut mask))?;
    let body = expand(&draft.body, vars, false, Some(&mut mask))?;
    let mut request = Draft {
        method: draft.method.clone(),
        url,
        headers,
        body,
        ..Default::default()
    }
    .into_request()?;
    draft.auth.apply(&mut request, vars, &mut mask)?;
    let title = format!(
        "{} {}",
        request.method(),
        public_url
            .as_deref()
            .unwrap_or_else(|| request.url().as_str())
    );
    for (i, assertion) in draft.assertions.iter().enumerate() {
        if assertion.enabled {
            assertion
                .validate()
                .map_err(|err| format!("断言 {} · {err}", i + 1))?;
        }
    }
    let assertions = draft.assertions.clone();
    Ok(Prepared {
        request,
        title,
        assertions,
        mask,
        resolved: None,
    })
}

#[derive(Default)]
pub(super) struct Mask(Vec<String>);

impl Mask {
    pub(super) fn remember(&mut self, secret: &str) {
        if self.0.iter().any(|v| v == secret) {
            return;
        }
        let encoded = form_urlencoded::byte_serialize(secret.as_bytes()).collect::<String>();
        let quoted = serde_json::Value::String(secret.to_owned()).to_string();
        for value in [
            secret.to_owned(),
            encoded.replace('+', "%20"),
            encoded,
            quoted[1..quoted.len() - 1].to_owned(),
        ] {
            if !self.0.contains(&value) {
                self.0.push(value);
            }
        }
        self.0.sort_by_key(|v| std::cmp::Reverse(v.len()));
    }

    pub(super) fn apply(&self, mut text: String) -> String {
        for value in &self.0 {
            if text.contains(value) {
                text = text.replace(value, "*");
            }
        }
        text
    }
}

// Expand exactly once. A variable's value is data, never another template.
// Query names and values are encoded separately from the rest of the URL.
pub(super) fn expand(
    input: &str,
    vars: &[Variable],
    url: bool,
    mut mask: Option<&mut Mask>,
) -> Result<String, String> {
    if !input.contains("{{") {
        return Ok(input.to_owned());
    }
    const LIMIT: usize = 8 * 1024 * 1024;
    let before_fragment = input.split_once('#').map_or(input, |(s, _)| s);
    let query_start = before_fragment.find('?');
    let mut result = String::new();
    let mut rest = input;
    while let Some((plain, tail)) = rest.split_once("{{") {
        result.push_str(plain);
        if let Some(text) = tail.strip_prefix("{{") {
            result.push_str("{{");
            rest = text;
            continue;
        }
        let offset = input.len() - tail.len();
        let (key, next) = tail.split_once("}}").ok_or("变量缺少结束标记 }}。")?;
        let key = key.trim();
        if !valid_key(key) {
            return Err("请使用 {{name}} 形式的变量名。".into());
        }
        let var = vars
            .iter()
            .find(|v| v.name == key)
            .ok_or_else(|| format!("当前环境缺少变量「{key}」。请检查所选环境和变量名。"))?;
        let value = match &var.value {
            Some(value) => value.as_str(),
            None if var.secret.is_empty() => {
                return Err(format!("请先为秘密变量「{key}」填写本次运行的值。"))
            }
            None => match &mut mask {
                Some(mask) => {
                    mask.remember(&var.secret);
                    &var.secret
                }
                None => "***",
            },
        };
        if url && query_start.is_some_and(|start| offset > start && offset < before_fragment.len())
        {
            result.extend(form_urlencoded::byte_serialize(value.as_bytes()));
        } else {
            result.push_str(value);
        }
        if result.len() > LIMIT {
            return Err("替换变量后单个字段超过 8 MiB。".into());
        }
        rest = next;
    }
    result.push_str(rest);
    if result.len() > LIMIT {
        return Err("替换变量后单个字段超过 8 MiB。".into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as AsyncReader};
    use tokio::net::TcpListener;

    fn plain_var(key: &str, value: &str) -> Variable {
        Variable {
            name: key.into(),
            value: Some(value.into()),
            secret: String::new(),
        }
    }

    fn environments(base: &str) -> Environments {
        let mut saved = Profiles::default();
        saved.add();
        saved.profiles[0].variables = vec![
            plain_var("baseUrl", base),
            plain_var("term", "一 &+=#"),
            Variable {
                name: "token".into(),
                value: None,
                secret: "demo&key".into(),
            },
        ];
        Environments {
            saved,
            editing: None,
            error: None,
            load_error: None,
        }
    }

    #[test]
    fn secrets_do_not_persist_and_invalid_edits_preserve_last_saved_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environments.json");
        let mut profiles = environments("https://example.test").saved;
        profiles.add();
        profiles.profiles[1]
            .variables
            .push(plain_var("baseUrl", "https://staging.test"));
        profiles.save(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let data = fs::read_to_string(&path).unwrap();
        assert!(!data.contains("demo&key"));
        let loaded = Profiles::load(&path).unwrap();
        assert_eq!(loaded.active, Some(1));
        assert_eq!(
            expand(
                "{{baseUrl}}",
                &loaded.current().unwrap().variables,
                true,
                None
            )
            .unwrap(),
            "https://staging.test"
        );
        assert!(expand("{{token}}", &loaded.profiles[0].variables, false, None).is_err());
        profiles.profiles[0]
            .variables
            .push(plain_var("term", "duplicate"));
        assert!(profiles.save(&path).is_err());
        assert_eq!(data, fs::read_to_string(&path).unwrap());
        fs::write(&path, b"{").unwrap();
        assert!(Profiles::load(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{");
    }

    #[test]
    fn auth_templates_stay_unexpanded_on_disk_and_are_masked_in_preview() {
        let mut env = environments("https://example.test");
        let input = Draft {
            url: "{{baseUrl}}/orders".into(),
            auth: crate::composer::auth::Auth::ApiKey {
                name: "X-Key".into(),
                value: "{{token}}".into(),
            },
            ..Default::default()
        };
        let json = serde_json::to_string(&input).unwrap();
        assert!(!json.contains("demo&key"));
        let draft: Draft = serde_json::from_str(&json).unwrap();
        assert_eq!(input, draft);
        let preview = env.preview(&draft, &Default::default()).unwrap();
        assert!(preview.contains("X-Key: ***"));
        assert!(!preview.contains("demo&key"));
        assert_eq!(
            env.prepare(&draft).unwrap().request.headers()["x-key"],
            "demo&key"
        );
        env.saved.profiles[0].variables[2].secret.clear();
        assert!(env.prepare(&draft).is_err());
    }

    #[test]
    fn expansion_is_single_pass_and_fails_before_dispatch() {
        let mut env = environments("https://example.test");
        assert_eq!(
            expand("{{x}}", &[plain_var("x", "{{y}}")], false, None).unwrap(),
            "{{y}}"
        );
        let mut draft = Draft {
            url: "{{baseUrl}}".into(),
            ..Default::default()
        };
        for bad in ["{{missing}}", "{{missing", "{{bad key}}"] {
            draft.body = bad.into();
            assert!(env.prepare(&draft).is_err());
        }
        draft.body.clear();
        draft.assertions = serde_json::from_str(
            r#"[{"enabled":true,"kind":"status","field":"","expected":"bad"}]"#,
        )
        .unwrap();
        assert!(env.prepare(&draft).is_err());
        draft.assertions[0].enabled = false;
        assert!(env.prepare(&draft).is_ok());
        env.saved.profiles[0]
            .variables
            .push(plain_var("bad", "abc\r\nX: 1"));
        assert!(env.saved.validate().is_err());
    }

    #[tokio::test]
    async fn sends_expanded_templates_and_asserts_on_decoded_original_before_masking() {
        use std::io::Write;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let env = environments(&format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = AsyncReader::new(stream);
            let mut header = String::new();
            while !header.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut header).await.unwrap(), 0);
            }
            assert!(header
                .starts_with("POST /items?q=%E4%B8%80+%26%2B%3D%23&key=demo%26key HTTP/1.1\r\n"));
            assert!(header
                .to_lowercase()
                .contains("authorization: bearer demo&key\r\n"));
            let mut body = [0; 8];
            stream.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"demo&key");
            let mut gzip =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            gzip.write_all(br#"{"items":[{"id":42}],"echo":"demo&key"}"#)
                .unwrap();
            let data = gzip.finish().unwrap();
            let response = format!("HTTP/1.1 200 OK\r\nX-Secret: demo%26key\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n", data.len());
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            stream.get_mut().write_all(&data).await.unwrap();
        });
        let mut draft = Draft {
            method: "POST".into(),
            url: "{{baseUrl}}/items?q={{term}}&key={{token}}".into(),
            headers: "Authorization: Bearer {{token}}".into(),
            auth: Default::default(),
            body: "{{token}}".into(),
            assertions: serde_json::from_str(
                r#"[
                {"enabled":true,"kind":"json_equals","field":"$.items[0].id","expected":"42"},
                {"enabled":true,"kind":"body_contains","field":"","expected":"\"id\":42"},
                {"enabled":true,"kind":"header_contains","field":"X-SECRET","expected":"%26"}
            ]"#,
            )
            .unwrap(),
        };
        let preview = env.preview(&draft, &Default::default()).unwrap();
        assert!(preview.contains("Bearer ***") && !preview.contains("demo"));
        let plan = env.prepare(&draft).unwrap();
        assert!(!serde_json::to_string(&draft).unwrap().contains("demo"));
        draft.assertions.clear();
        let reply = crate::composer::send(plan).await.unwrap();
        server.await.unwrap();
        assert_eq!((reply.report.passed, reply.report.total), (3, 3));
        assert!(reply.body.contains("\"id\": 42"));
        assert!(![reply.title, reply.headers, reply.body]
            .iter()
            .any(|v| v.contains("demo")));
    }
}
