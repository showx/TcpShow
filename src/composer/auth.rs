//! Auth is applied once, after environment expansion and header validation.
//! Credential values entered directly are usable until the draft is replaced;
//! collections persist only a single variable reference for a credential.
use base64::{engine::general_purpose::STANDARD, Engine};
use egui::{TextEdit, Ui};
use http::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize, Serializer};

use super::environment::{expand, valid_key, Mask, Variable};

#[derive(Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Auth {
    #[default]
    None,
    Basic {
        username: String,
        #[serde(default, serialize_with = "reference_only")]
        password: String,
    },
    Bearer {
        #[serde(default, serialize_with = "reference_only")]
        token: String,
    },
    ApiKey {
        name: String,
        #[serde(default, serialize_with = "reference_only")]
        value: String,
    },
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str(self.label())
    }
}

fn reference(value: &str) -> Option<&str> {
    let key = value.strip_prefix("{{")?.strip_suffix("}}")?.trim();
    valid_key(key).then_some(value)
}

fn reference_only<S: Serializer>(value: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(reference(value).unwrap_or_default())
}

impl Auth {
    pub(super) fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::None => "无认证",
            Self::Basic { .. } => "Basic",
            Self::Bearer { .. } => "Bearer",
            Self::ApiKey { .. } => "API Key",
        }
    }

    pub(super) fn temporary(&self) -> bool {
        let value = match self {
            Self::None => return false,
            Self::Basic { password, .. } => password,
            Self::Bearer { token, .. } => token,
            Self::ApiKey { value, .. } => value,
        };
        !value.is_empty() && reference(value).is_none()
    }

    pub(super) fn preview(&self) -> Option<String> {
        Some(match self {
            Self::None => return None,
            Self::Basic { .. } => "Authorization: Basic ***".into(),
            Self::Bearer { .. } => "Authorization: Bearer ***".into(),
            Self::ApiKey { name, .. } => format!("{name}: ***"),
        })
    }

    pub(super) fn apply(
        &self,
        request: &mut reqwest::Request,
        vars: &[Variable],
        mask: &mut Mask,
    ) -> Result<(), String> {
        if self.is_none() {
            return Ok(());
        }
        let name = match self {
            Self::ApiKey { name, .. } => {
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| "API Key 请求头名称无效。")?;
                if super::managed_header(name.as_str()) {
                    return Err("API Key 不能使用由客户端管理的请求头。".into());
                }
                name
            }
            _ => http::header::AUTHORIZATION,
        };
        if request.headers().contains_key(&name) {
            return Err(format!(
                "请求头已有 {name}。请移除重复的请求头或选择无认证。"
            ));
        }
        let field = |template: &str, mask: &mut Mask| {
            let value = expand(template, vars, false, Some(mask))?;
            if value.is_empty() || value.len() > 16 * 1024 || value.chars().any(char::is_control) {
                return Err("请填写不含控制字符的认证信息，单项上限为 16 KiB。".to_owned());
            }
            Ok(value)
        };
        let credential = match self {
            Self::None => return Ok(()),
            Self::Basic { username, password } => {
                let username = field(username, mask)?;
                if username.contains(':') {
                    return Err("Basic 用户名不能包含冒号。".into());
                }
                let password = field(password, mask)?;
                let encoded = STANDARD.encode(format!("{username}:{password}"));
                mask.remember(&password);
                mask.remember(&encoded);
                format!("Basic {encoded}")
            }
            Self::Bearer { token } => {
                let token = field(token, mask)?;
                if token.chars().any(char::is_whitespace) {
                    return Err("Bearer 令牌不能包含空白，请只填写令牌本身。".into());
                }
                mask.remember(&token);
                format!("Bearer {token}")
            }
            Self::ApiKey { value, .. } => {
                let value = field(value, mask)?;
                if value.trim() != value {
                    return Err("API Key 不能包含首尾空格。".into());
                }
                mask.remember(&value);
                value
            }
        };
        let mut header = HeaderValue::from_str(&credential).map_err(|_| "认证请求头无效。")?;
        header.set_sensitive(true);
        request
            .headers_mut()
            .try_insert(name, header)
            .map_err(|_| "请求头数量过多。")?;
        Ok(())
    }

    pub(super) fn edit(&mut self, ui: &mut Ui, reveal: &mut bool) {
        ui.horizontal_wrapped(|ui| {
            for option in [
                Self::None,
                Self::Basic {
                    username: String::new(),
                    password: String::new(),
                },
                Self::Bearer {
                    token: String::new(),
                },
                Self::ApiKey {
                    name: "X-API-Key".into(),
                    value: String::new(),
                },
            ] {
                let active = self.label() == option.label();
                if ui.selectable_label(active, option.label()).clicked() && !active {
                    *self = option;
                    *reveal = false;
                }
            }
        });
        ui.add_space(8.);
        let (value, label, hint) = match self {
            Self::None => {
                ui.weak("不自动添加认证信息。手写请求头仍会发送。");
                return;
            }
            Self::Basic { username, password } => {
                ui.label("用户名");
                ui.add(
                    TextEdit::singleline(username)
                        .hint_text("用户名或 {{user}}")
                        .desired_width(f32::INFINITY),
                );
                (password, "密码", "{{password}}")
            }
            Self::Bearer { token } => (token, "令牌", "{{token}}"),
            Self::ApiKey { name, value } => {
                ui.label("请求头名称");
                ui.add(
                    TextEdit::singleline(name)
                        .hint_text("X-API-Key")
                        .desired_width(f32::INFINITY),
                );
                (value, "密钥", "{{apiKey}}")
            }
        };
        ui.horizontal(|ui| {
            ui.label(label);
            ui.checkbox(reveal, "显示");
        });
        ui.add(
            TextEdit::singleline(value)
                .password(!*reveal)
                .hint_text(hint)
                .desired_width(f32::INFINITY),
        );
        if let Some(var) = reference(value) {
            ui.weak(format!("引用变量  {var}"));
        }
        ui.add_space(8.);
        if let Some(preview) = self.preview() {
            ui.monospace(preview);
        }
        ui.small("集合保存认证类型、用户名和请求头名称。密码、令牌或密钥只保存 {{变量名}} 引用，直接输入的值仅当前草稿可用。");
        ui.small("建议使用秘密变量和 HTTPS。切换认证方式会清空本页输入。");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composer::{environment::Profiles, Draft};

    fn input(auth: Auth) -> Draft {
        Draft {
            auth,
            url: "https://example.test/items".into(),
            ..Default::default()
        }
    }

    #[test]
    fn credentials_are_sensitive_and_raw_values_are_never_serialized() {
        let cases = [
            (
                Auth::Basic {
                    username: "user".into(),
                    password: "pa:ss".into(),
                },
                "authorization",
                "Basic dXNlcjpwYTpzcw==",
                "pa:ss",
            ),
            (
                Auth::Bearer {
                    token: "test-token".into(),
                },
                "authorization",
                "Bearer test-token",
                "test-token",
            ),
            (
                Auth::ApiKey {
                    name: "X-Api-Key".into(),
                    value: "test-key".into(),
                },
                "x-api-key",
                "test-key",
                "test-key",
            ),
        ];
        for (auth, header, expected, raw) in cases {
            let draft = input(auth);
            let plan = Profiles::default().prepare(&draft).unwrap();
            assert!(plan.request.headers()[header].is_sensitive());
            assert_eq!(plan.request.headers()[header], expected);
            assert!(!plan.mask.apply(expected.into()).contains(raw));
            assert!(!draft.auth.preview().unwrap().contains(raw));
            assert!(!format!("{draft:?}").contains(raw));
            let data = serde_json::to_string(&draft).unwrap();
            assert!(!data.contains(raw));
            let restored = serde_json::from_str(&data).unwrap();
            assert!(Profiles::default().prepare(&restored).is_err());
        }
    }

    #[test]
    fn headers_cannot_override_auth_or_inject_managed_fields() {
        for auth in [
            Auth::Basic {
                username: "bad:user".into(),
                password: "x".into(),
            },
            Auth::Bearer {
                token: "abc\r\nX-Header: 1".into(),
            },
            Auth::Bearer {
                token: "Bearer abc".into(),
            },
            Auth::ApiKey {
                name: "Host".into(),
                value: "other".into(),
            },
            Auth::ApiKey {
                name: "Proxy-Authorization".into(),
                value: "x".into(),
            },
            Auth::ApiKey {
                name: "Invalid Header".into(),
                value: "x".into(),
            },
        ] {
            assert!(Profiles::default().prepare(&input(auth)).is_err());
        }
        let mut draft = input(Auth::Bearer {
            token: "secret-token".into(),
        });
        draft.headers = "aUtHoRiZaTiOn: other".into();
        let reason = Profiles::default().prepare(&draft).err().unwrap();
        assert!(reason.contains("重复"));
        assert!(!reason.contains("secret-token"));
    }

    #[test]
    fn collections_preserve_exact_variable_references_only() {
        for (template, saved) in [
            ("{{token}}", "{{token}}"),
            ("{{ token }}", "{{ token }}"),
            ("{{token}} literal", ""),
            ("{{a}}{{b}}", ""),
            ("lit{{token}}", ""),
        ] {
            let draft = input(Auth::Bearer {
                token: template.into(),
            });
            assert_eq!(serde_json::to_value(draft).unwrap()["auth"]["token"], saved);
        }
    }
}
