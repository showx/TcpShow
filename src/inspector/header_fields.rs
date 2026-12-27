//! Derived header views only. Authentication rows contain a header name and
//! static labels. No raw credential or authentication parameter enters the UI.
use super::TEAL;
use egui::{Label, RichText, ScrollArea, Ui};
use serde_json::Value;

#[derive(Default)]
pub(super) struct Viewer;

const MAX_FIELD: usize = 16 * 1024;
const MAX_TOTAL: usize = 64 * 1024;
const MAX_ROWS: usize = 64;

fn headers(head: &str) -> impl Iterator<Item = (&str, &str)> {
    head.lines()
        .skip(1)
        .take_while(|s| !s.is_empty())
        .take(4096)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            let value = value.trim();
            if name.len() > 256
                || (!value.starts_with(['{', '[']) && auth(name).is_none())
                || http::HeaderName::from_bytes(name.as_bytes()).is_err()
            {
                return None;
            }
            Some((name, value))
        })
}

#[derive(Clone, Copy)]
enum Auth {
    Credentials,
    Challenge,
    Label(&'static str),
}

fn auth(name: &str) -> Option<Auth> {
    if name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("proxy-authorization")
    {
        Some(Auth::Credentials)
    } else if name.eq_ignore_ascii_case("www-authenticate")
        || name.eq_ignore_ascii_case("proxy-authenticate")
    {
        Some(Auth::Challenge)
    } else if name.eq_ignore_ascii_case("authentication-info")
        || name.eq_ignore_ascii_case("proxy-authentication-info")
    {
        Some(Auth::Label("认证信息"))
    } else if ["api-key", "x-api-key", "apikey", "x-apikey"]
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name))
    {
        Some(Auth::Label("API Key"))
    } else if ["x-auth-token", "x-access-token", "x-session-token"]
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name))
    {
        Some(Auth::Label("令牌"))
    } else {
        None
    }
}

fn scheme(s: &str) -> Option<&'static str> {
    let token = s.split_ascii_whitespace().next()?;
    [
        "Basic",
        "Bearer",
        "Digest",
        "Negotiate",
        "NTLM",
        "OAuth",
        "DPoP",
        "AWS4-HMAC-SHA256",
        "Signature",
        "SCRAM-SHA-1",
        "SCRAM-SHA-256",
        "ApiKey",
        "Token",
    ]
    .into_iter()
    .find(|known| known.eq_ignore_ascii_case(token))
}

fn summary(kind: Auth, value: &str) -> String {
    let mut names = Vec::new();
    let mut add = |part: &str| {
        if let Some(name) = scheme(part) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    };
    match kind {
        Auth::Label(label) => return label.into(),
        Auth::Credentials => add(value),
        Auth::Challenge => {
            // Commas in quoted realm/parameter values are not challenges.
            let (mut quoted, mut escaped, mut begin) = (false, false, 0);
            for (i, b) in value.bytes().enumerate() {
                if escaped {
                    escaped = false;
                } else if quoted && b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    quoted = !quoted;
                } else if !quoted && b == b',' {
                    add(&value[begin..i]);
                    begin = i + 1;
                }
            }
            add(&value[begin..]);
        }
    }
    if names.is_empty() {
        "未识别方案".into()
    } else {
        names.join("、")
    }
}

fn sensitive(name: &str) -> bool {
    if [
        "密码",
        "口令",
        "令牌",
        "密钥",
        "凭证",
        "凭据",
        "签名",
        "验证码",
    ]
    .iter()
    .any(|word| name.contains(word))
    {
        return true;
    }
    let key: String = name
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    [
        "auth",
        "credential",
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "passphrase",
        "passcode",
        "session",
        "cookie",
        "signature",
        "apisign",
        "xsign",
        "login",
        "refresh",
        "csrf",
        "xsrf",
        "jwt",
        "nonce",
        "webhook",
        "private",
        "certificate",
        "bearer",
        "clientcert",
        "secwebsocketaccept",
    ]
    .iter()
    .any(|word| key.contains(word))
        || matches!(
            key.as_str(),
            "pass" | "pwd" | "pin" | "otp" | "sid" | "xpass" | "xpwd" | "xpin" | "xotp" | "xsid"
        )
}

fn candidate(name: &str, value: &str) -> bool {
    value.starts_with(['{', '[']) && !sensitive(name)
}

pub(super) fn supports(head: &str) -> bool {
    headers(head).any(|(name, value)| auth(name).is_some() || candidate(name, value))
}

fn safe(value: &Value, depth: usize) -> bool {
    if depth > 24 {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().all(|v| safe(v, depth + 1)),
        Value::Object(map) => map.iter().all(|(k, v)| !sensitive(k) && safe(v, depth + 1)),
        // Also exclude common header lists such as [{"name":"Authorization","value":...}].
        Value::String(s) => scheme(s).is_none() && !sensitive(s),
        _ => true,
    }
}

#[derive(Default)]
struct Parsed<'a> {
    auth: Vec<(&'a str, String)>,
    json: Vec<(&'a str, String)>,
    skipped: bool,
}

fn parse(head: &str) -> Parsed<'_> {
    let mut list = Parsed::default();
    let mut remaining = MAX_TOTAL;
    for (name, value) in headers(head) {
        if list.auth.len() + list.json.len() >= MAX_ROWS {
            list.skipped = true;
            break;
        }
        if let Some(kind) = auth(name) {
            list.auth.push((name, summary(kind, value)));
        } else if candidate(name, value) {
            if value.len() > MAX_FIELD || value.len() > remaining {
                list.skipped = true;
                continue;
            }
            remaining -= value.len();
            let json = serde_json::from_str::<Value>(value)
                .ok()
                .filter(|v| safe(v, 0))
                .and_then(|v| serde_json::to_string_pretty(&v).ok());
            if let Some(text) = json {
                list.json.push((name, text));
            } else {
                list.skipped = true;
            }
        }
    }
    list
}

impl Viewer {
    pub(super) fn show(&mut self, ui: &mut Ui, head: &str) {
        let parsed = parse(head);
        ScrollArea::vertical()
            .id_salt("inspector-parsed-head")
            .show(ui, |ui| {
                if !parsed.auth.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("认证方案");
                        ui.weak("凭据和认证参数已隐藏");
                    });
                    for (name, label) in &parsed.auth {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(TEAL, *name);
                            ui.monospace(label);
                        });
                    }
                    ui.separator();
                }
                if !parsed.json.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("JSON 消息头");
                        ui.weak("已跳过常见敏感字段");
                    });
                    for (name, text) in &parsed.json {
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(TEAL, *name);
                            if ui.small_button("复制 JSON").clicked() {
                                ui.ctx().copy_text(text.clone());
                            }
                        });
                        let end = text.floor_char_boundary(4096);
                        ui.add(
                            Label::new(RichText::new(&text[..end]).monospace())
                                .wrap()
                                .selectable(true),
                        );
                        if end < text.len() {
                            ui.weak("仅预览前 4 KiB，可复制完整 JSON");
                        }
                        ui.separator();
                    }
                }
                if parsed.skipped {
                    ui.weak("已跳过可能含敏感信息、格式无效或超出查看上限的字段。");
                } else if parsed.auth.is_empty() && parsed.json.is_empty() {
                    ui.weak("没有可解析的认证或 JSON 消息头");
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_summary_exposes_only_standard_labels_and_names() {
        let source = "GET / HTTP/1.1\r\naUthORIzation: bASic c2FtcGxl\r\nProxy-Authorization: BEARER hidden\r\nX-Api-Key: {\"value\":\"private\"}\r\nAuthorization: unregistered-secret\r\n\r\nX-Body: {\"a\":1}";
        assert!(supports(source));
        let parsed = parse(source);
        assert_eq!(
            parsed.auth,
            [
                ("aUthORIzation", "Basic".into()),
                ("Proxy-Authorization", "Bearer".into()),
                ("X-Api-Key", "API Key".into()),
                ("Authorization", "未识别方案".into())
            ]
        );
        assert!(parsed.json.is_empty());
    }

    #[test]
    fn response_challenges_ignore_quoted_parameters_and_hide_info() {
        let head="HTTP/2 401\nWWW-Authenticate: Digest realm=\"private, Basic a\\\", NTLM b\", qop=\"auth,auth-int\", Bearer realm=\"demo\"\nProxy-Authenticate: Negotiate, Basic realm=\"edge\"\nAuthentication-Info: nextnonce=\"xyz\"";
        let parsed = parse(head);
        assert_eq!(
            parsed.auth,
            [
                ("WWW-Authenticate", "Digest、Bearer".into()),
                ("Proxy-Authenticate", "Negotiate、Basic".into()),
                ("Authentication-Info", "认证信息".into())
            ]
        );
    }

    #[test]
    fn nested_sensitive_values_never_enter_the_copyable_list() {
        let head = r#"HTTP/1.1 200 OK
Cookie: {"a":"private"}
Set-Cookie: [{"name":"private"}]
X_Custom_Secret: {"a":"private"}
X-Signed-Auth: {"a":"private"}
X-Client-Key: {"a":"private"}
X-Session: {"a":"private"}
X-Flags: {"nested":[{"access\u0054oken":"private"}]}
X-Meta: [{"name":"Proxy-Authorization","value":"private"}]
X-Meta: {"safe":"Basic private"}
X-Meta: {"登录凭证":"hidden"}
X-Debug: {"a":"private"
X-Good: {"id":2}
X-Good: [true,null]"#;
        assert!(supports(head));
        let parsed = parse(head);
        assert!(parsed.auth.is_empty() && parsed.skipped);
        assert_eq!(
            parsed.json,
            [
                ("X-Good", "{\n  \"id\": 2\n}".into()),
                ("X-Good", "[\n  true,\n  null\n]".into())
            ]
        );
    }

    #[test]
    fn skip_non_candidates_and_limit_input_size() {
        assert!(!supports(
            "HTTP/1.1 200 OK\nContent-Type: application/json\nSet-Cookie: {\"k\":1}\n\nX-More: []"
        ));
        let input = format!(
            "HTTP/1.1 200 OK\nX-Big: [\"{}\"]\nX-Good: []",
            "a".repeat(MAX_FIELD)
        );
        let result = parse(&input);
        assert!(result.skipped);
        assert_eq!(result.json, [("X-Good", "[]".into())]);
    }
}
