use http::{header, HeaderName, HeaderValue, StatusCode, Uri};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::{breakpoints::Message, store::DISPLAY_CAP};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Target {
    #[default]
    Header,
    Query,
    Path,
    Url,
    Body,
    Status,
}

impl Target {
    pub const ALL: [Self; 6] = [
        Self::Header,
        Self::Query,
        Self::Path,
        Self::Url,
        Self::Body,
        Self::Status,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Header => "消息头",
            Self::Query => "查询参数",
            Self::Path => "路径",
            Self::Url => "完整 URL",
            Self::Body => "正文",
            Self::Status => "状态码",
        }
    }
    pub fn named(self) -> bool {
        matches!(self, Self::Header | Self::Query)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Mode {
    Add,
    #[default]
    Set,
    Remove,
    Replace,
}
impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Add => "添加",
            Self::Set => "设置",
            Self::Remove => "移除",
            Self::Replace => "查找替换",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Rewrite {
    pub enabled: bool,
    pub target: Target,
    pub mode: Mode,
    pub request: bool,
    pub response: bool,
    pub key: String,
    pub find: String,
    pub value: String,
    pub regex: bool,
    pub all: bool,
    #[serde(skip)]
    compiled: Option<Regex>,
}

impl Default for Rewrite {
    fn default() -> Self {
        Self {
            enabled: true,
            target: Target::Header,
            mode: Mode::Set,
            request: true,
            response: false,
            key: String::new(),
            find: String::new(),
            value: String::new(),
            regex: false,
            all: true,
            compiled: None,
        }
    }
}

fn status(value: &str) -> Result<StatusCode, String> {
    StatusCode::from_bytes(value.as_bytes())
        .ok()
        .filter(|s| (200..600).contains(&s.as_u16()))
        .ok_or_else(|| "状态码应在 200 到 599 之间".into())
}

pub fn valid_url(uri: &Uri) -> bool {
    matches!(uri.scheme_str(), Some("http" | "https"))
        && uri.authority().is_some_and(|a| {
            !a.host().is_empty()
                && !a.as_str().contains('@')
                && (a.as_str() == a.host() || a.port_u16().is_some_and(|p| p != 0))
        })
}

impl Rewrite {
    pub fn applies(&self, response: bool) -> bool {
        self.enabled
            && if response {
                self.response
            } else {
                self.request
            }
    }

    pub fn prepare(&mut self) -> Result<(), String> {
        self.compiled = None;
        if self.find.chars().count() > 2048
            || self.key.chars().count() > 512
            || self.value.chars().count() > 65536
        {
            return Err("查找内容、字段名或替换文本过长".into());
        }
        if !self.request && !self.response {
            return Err("请选择请求或响应".into());
        }
        if self.response && matches!(self.target, Target::Path | Target::Url | Target::Query)
            || self.request && self.target == Target::Status
        {
            return Err("操作类型与请求或响应不匹配".into());
        }
        if self.target.named() && self.key.trim().is_empty() {
            return Err("请填写字段名称".into());
        }
        if !self.target.named() && matches!(self.mode, Mode::Add | Mode::Remove) {
            return Err("此类型只支持设置或替换".into());
        }
        if self.target == Target::Header {
            let key: HeaderName = self.key.parse().map_err(|_| "消息头名称无效")?;
            if crate::proxy::is_hop(key.as_str())
                || matches!(
                    key,
                    header::HOST
                        | header::CONTENT_LENGTH
                        | header::CONTENT_ENCODING
                        | header::CONTENT_RANGE
                )
            {
                return Err("此消息头由代理管理".into());
            }
            if self.mode != Mode::Remove {
                HeaderValue::from_str(&self.value).map_err(|_| "消息头值无效")?;
            }
        }
        if self.mode == Mode::Replace {
            if self.find.is_empty() {
                return Err("请输入要查找的内容".into());
            }
            let pattern = if self.regex {
                self.find.clone()
            } else {
                regex::escape(&self.find)
            };
            self.compiled = Some(
                RegexBuilder::new(&pattern)
                    .case_insensitive(self.target.named())
                    .size_limit(512 * 1024)
                    .build()
                    .map_err(|e| format!("表达式无效 · {e}"))?,
            );
        }
        if self.mode == Mode::Set {
            match self.target {
                Target::Status => {
                    status(&self.value)?;
                }
                Target::Url
                    if self.value.contains('#')
                        || !self.value.parse::<Uri>().is_ok_and(|v| valid_url(&v)) =>
                {
                    return Err("请填写完整 HTTP(S) URL".into())
                }
                Target::Path
                    if self.value.parse::<http::uri::PathAndQuery>().is_err()
                        || !self.value.starts_with('/')
                        || self.value.contains(['?', '#']) =>
                {
                    return Err("路径应以 / 开头，不含查询参数".into())
                }
                _ => {}
            }
        }
        Ok(())
    }

    // Bound both the match count and expansion. A small regex can otherwise
    // turn a short body into gigabytes by repeatedly expanding a capture.
    fn substitute(&self, input: &str, limit: usize) -> Result<String, String> {
        let Some(pattern) = &self.compiled else {
            return if self.value.len() <= limit {
                Ok(self.value.clone())
            } else {
                Err("替换值过大".into())
            };
        };
        let mut out = String::new();
        let mut last = 0;
        for (index, caps) in pattern.captures_iter(input).enumerate() {
            if index >= 65536 {
                return Err("匹配次数过多".into());
            }
            let m = caps.get(0).unwrap();
            out.push_str(&input[last..m.start()]);
            if self.regex {
                let refs = self.value.matches('$').count();
                if refs.saturating_mul(m.len()) > limit.saturating_mul(2) {
                    return Err("捕获组展开后过大".into());
                }
                caps.expand(&self.value, &mut out);
            } else {
                out.push_str(&self.value);
            }
            if out.len() > limit {
                return Err("替换结果过大".into());
            }
            last = m.end();
            if !self.all {
                break;
            }
        }
        out.push_str(&input[last..]);
        if out.len() > limit {
            return Err("替换结果过大".into());
        }
        Ok(out)
    }

    pub fn apply(&self, msg: &mut Message) -> Result<bool, String> {
        match self.target {
            Target::Header => self.header(msg),
            Target::Query => self.query(msg),
            Target::Status => {
                let old = msg.status.ok_or("缺少响应状态码")?;
                let new = status(&self.substitute(old.as_str(), 3)?)?;
                msg.status = Some(new);
                Ok(new != old)
            }
            Target::Body => {
                let old = msg.body.as_ref().ok_or("正文不可编辑")?;
                let text = std::str::from_utf8(old).map_err(|_| "非文本正文")?;
                let new = self.substitute(text, DISPLAY_CAP)?;
                if text == new {
                    return Ok(false);
                }
                msg.body = Some(new.into());
                Ok(true)
            }
            Target::Url | Target::Path => {
                let new = if self.target == Target::Url {
                    self.substitute(&msg.uri.to_string(), 65535)?
                } else {
                    let path = self.substitute(msg.uri.path(), 65535)?;
                    if !path.starts_with('/') || path.contains(['?', '#']) {
                        return Err("重写路径无效".into());
                    }
                    return set_path(msg, &path, msg.uri.query().map(str::to_owned));
                };
                let uri: Uri = new.parse().map_err(|_| "重写 URL 无效")?;
                if !valid_url(&uri) || new.contains('#') {
                    return Err("重写 URL 无效".into());
                }
                let changed = msg.uri != uri;
                msg.uri = uri;
                Ok(changed)
            }
        }
    }

    fn header(&self, msg: &mut Message) -> Result<bool, String> {
        let key: HeaderName = self.key.parse().map_err(|_| "消息头名称无效")?;
        let mut values = Vec::new();
        let mut size = 0;
        if self.mode == Mode::Replace {
            let mut changed = false;
            for v in msg.headers.get_all(&key) {
                let next = match v.to_str() {
                    Ok(s) => {
                        let text = self.substitute(s, 65535)?;
                        changed |= s != text;
                        HeaderValue::from_str(&text).map_err(|_| "重写消息头无效")?
                    }
                    Err(_) => v.clone(),
                };
                size += next.as_bytes().len();
                if size > 128 * 1024 {
                    return Err("重写消息头过大".into());
                }
                values.push(next);
            }
            if !changed {
                return Ok(false);
            }
        } else if self.mode != Mode::Remove {
            values.push(HeaderValue::from_str(&self.value).map_err(|_| "消息头值无效")?);
        }
        let mut headers = msg.headers.clone();
        if self.mode != Mode::Add {
            headers.remove(&key);
        }
        for value in values {
            headers
                .try_append(key.clone(), value)
                .map_err(|_| "消息头数量过多")?;
        }
        if headers
            .iter()
            .map(|(k, v)| k.as_str().len() + v.as_bytes().len())
            .sum::<usize>()
            > 256 * 1024
        {
            return Err("重写消息头过大".into());
        }
        let changed = msg.headers != headers;
        msg.headers = headers;
        Ok(changed)
    }

    fn query(&self, msg: &mut Message) -> Result<bool, String> {
        let encode = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        let pair = || format!("{}={}", encode(&self.key), encode(&self.value));
        let mut segments = Vec::new();
        let mut found = false;
        let mut len = 0;
        for raw in msg
            .uri
            .query()
            .filter(|s| !s.is_empty())
            .into_iter()
            .flat_map(|s| s.split('&'))
        {
            let mut segment = raw.to_owned();
            if let Some((key, value)) = form_urlencoded::parse(raw.as_bytes()).next() {
                if key.eq_ignore_ascii_case(&self.key) {
                    match self.mode {
                        Mode::Remove => continue,
                        Mode::Set if found => continue,
                        Mode::Set => segment = pair(),
                        Mode::Replace => {
                            let next = self.substitute(&value, 65535)?;
                            if next != value {
                                segment =
                                    format!("{}={}", raw.split('=').next().unwrap(), encode(&next));
                            }
                        }
                        Mode::Add => {}
                    }
                    found = true;
                }
            }
            len += segment.len();
            if len > 65535 {
                return Err("重写查询串过长".into());
            }
            segments.push(segment);
        }
        if self.mode == Mode::Add || self.mode == Mode::Set && !found {
            segments.push(pair());
        }
        let query = (!segments.is_empty()).then(|| segments.join("&"));
        let path = msg.uri.path().to_owned();
        set_path(msg, &path, query)
    }
}

fn set_path(msg: &mut Message, path: &str, query: Option<String>) -> Result<bool, String> {
    let mut parts = msg.uri.clone().into_parts();
    let target = query.map_or_else(|| path.to_string(), |q| format!("{path}?{q}"));
    parts.path_and_query = Some(target.parse().map_err(|_| "重写路径无效")?);
    let uri = Uri::from_parts(parts).map_err(|_| "重写 URL 无效")?;
    let changed = msg.uri != uri;
    msg.uri = uri;
    Ok(changed)
}

#[cfg(test)]
mod tests;
