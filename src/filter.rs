use std::ops::RangeInclusive;

use crate::store::Session;

pub struct Query(Vec<Clause>);

struct Clause {
    excluded: bool,
    term: Term,
}

enum Term {
    Keyword(String),
    Note(String),
    Body {
        request: bool,
        pattern: regex::Regex,
    },
    Header(String),
    Method(String),
    Host(String),
    Process(String),
    Pid(u32),
    Version(http::Version),
    Grpc(bool),
    GrpcWeb(bool),
    GrpcStatus(u32),
    Path(String),
    ExactPath(String),
    ContentType(String),
    Scheme(String),
    Status(RangeInclusive<u16>),
    Error(bool),
    Tools(bool),
    MinMillis(u64),
}

impl Query {
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut clauses = Vec::new();
        for word in words(input)? {
            let negative = word.strip_prefix('-').filter(|rest| !rest.is_empty());
            clauses.push(Clause {
                excluded: negative.is_some(),
                term: Term::parse(negative.unwrap_or(&word))?,
            });
        }
        Ok(Self(clauses))
    }

    pub fn matches(&self, session: &Session) -> bool {
        self.0
            .iter()
            .all(|clause| clause.term.matches(session) != clause.excluded)
    }
}

impl Term {
    fn parse(word: &str) -> Result<Self, String> {
        let Some((field, value)) = word.split_once(':') else {
            return Ok(Self::Keyword(word.into()));
        };
        let field = field.to_ascii_lowercase();
        match field.as_str() {
            "method" | "host" | "path" | "pathis" | "type" | "scheme" | "status" | "error"
            | "minms" | "tools" | "process" | "pid" | "version" | "grpc" | "grpcweb"
            | "grpcstatus" | "note" | "reqbody" | "respbody" | "header"
                if value.is_empty() =>
            {
                Err(format!("请输入 {field}: 后面的值"))
            }
            "method" => Ok(Self::Method(value.into())),
            "note" => Ok(Self::Note(value.into())),
            "header" => Ok(Self::Header(value.into())),
            "reqbody" | "respbody" => Ok(Self::Body {
                request: field == "reqbody",
                pattern: regex::RegexBuilder::new(&regex::escape(value))
                    .case_insensitive(true)
                    .build()
                    .map_err(|_| "正文查找词过长".to_owned())?,
            }),
            "host" => Ok(Self::Host(value.into())),
            "process" => Ok(Self::Process(value.into())),
            "version" => match value.to_ascii_lowercase().trim_start_matches("http/") {
                "2" | "2.0" | "h2" => Ok(Self::Version(http::Version::HTTP_2)),
                "1.1" => Ok(Self::Version(http::Version::HTTP_11)),
                "1.0" => Ok(Self::Version(http::Version::HTTP_10)),
                "3" | "3.0" => Ok(Self::Version(http::Version::HTTP_3)),
                _ => Err("客户端协议版本可用 version:2 或 version:1.1".into()),
            },
            "grpc" if value.eq_ignore_ascii_case("true") => Ok(Self::Grpc(true)),
            "grpc" if value.eq_ignore_ascii_case("false") => Ok(Self::Grpc(false)),
            "grpc" => Err("gRPC 条件可用 grpc:true 或 grpc:false".into()),
            "grpcweb" if value.eq_ignore_ascii_case("true") => Ok(Self::GrpcWeb(true)),
            "grpcweb" if value.eq_ignore_ascii_case("false") => Ok(Self::GrpcWeb(false)),
            "grpcweb" => Err("gRPC-Web 条件可用 grpcweb:true 或 grpcweb:false".into()),
            "grpcstatus" => value
                .parse()
                .map(Self::GrpcStatus)
                .map_err(|_| "请填写 gRPC 状态码，例如 grpcstatus:0".into()),
            "pid" => value
                .parse()
                .ok()
                .filter(|&id| id > 0)
                .map(Self::Pid)
                .ok_or_else(|| "进程 PID 请填写正整数，例如 pid:123".into()),
            "path" => Ok(Self::Path(value.into())),
            "pathis" => Ok(Self::ExactPath(value.into())),
            "type" => Ok(Self::ContentType(value.into())),
            "scheme" => Ok(Self::Scheme(value.into())),
            "status" => status_range(value).map(Self::Status).ok_or_else(|| {
                "状态条件需要三位状态码或状态码类别，例如 status:404 或 status:5xx".into()
            }),
            "error" if value.eq_ignore_ascii_case("true") => Ok(Self::Error(true)),
            "error" if value.eq_ignore_ascii_case("false") => Ok(Self::Error(false)),
            "error" => Err("错误条件可用 error:true 或 error:false".into()),
            "tools" if value.eq_ignore_ascii_case("true") => Ok(Self::Tools(true)),
            "tools" if value.eq_ignore_ascii_case("false") => Ok(Self::Tools(false)),
            "tools" => Err("网络工具和代理规则可用 tools:true 或 tools:false".into()),
            "minms" => value
                .parse()
                .map(Self::MinMillis)
                .map_err(|_| "最短耗时请填写非负整数毫秒，例如 minms:1000".into()),
            _ => Ok(Self::Keyword(word.into())),
        }
    }

    fn matches(&self, session: &Session) -> bool {
        match self {
            Self::Method(value) => session.method.eq_ignore_ascii_case(value),
            Self::Note(value) => {
                if value == "*" {
                    !session.capture.notes.is_empty()
                } else {
                    contains(&session.capture.notes, value)
                }
            }
            Self::Header(value) => session
                .req_headers
                .iter()
                .chain(&session.resp_headers)
                .any(|(k, v)| contains(k, value) || contains(v, value)),
            Self::Body { request, pattern } => pattern.is_match(if *request {
                &session.req_display
            } else {
                &session.resp_display
            }),
            Self::Scheme(value) => session.scheme.eq_ignore_ascii_case(value),
            Self::Process(value) => session
                .capture
                .process
                .as_ref()
                .is_some_and(|p| value == "*" || contains(&p.name, value)),
            Self::Pid(id) => session
                .capture
                .process
                .as_ref()
                .is_some_and(|p| p.pid == *id),
            Self::Host(value) => contains(&session.host, value),
            Self::Path(value) => contains(&session.path, value),
            Self::ExactPath(value) => session.path.split('?').next() == Some(value.as_str()),
            Self::ContentType(value) => contains(&session.content_type, value),
            Self::Status(range) => range.contains(&session.status),
            Self::Version(value) => {
                !session.is_stream() && session.capture.request_version == *value
            }
            Self::Grpc(value) => session.is_grpc() == *value,
            Self::GrpcWeb(value) => session.is_grpc_web() == *value,
            Self::GrpcStatus(value) => session.grpc_status() == Some(*value),
            Self::Error(value) => session.has_error() == *value,
            Self::Tools(value) => session.capture.tools.is_empty() != *value,
            Self::MinMillis(ms) => session
                .duration
                .is_some_and(|d| d.as_millis() >= u128::from(*ms)),
            Self::Keyword(value) => {
                [
                    &session.method,
                    &session.host,
                    &session.path,
                    &session.url,
                    &session.content_type,
                ]
                .into_iter()
                .any(|field| contains(field, value))
                    || contains(&session.status_text(), value)
            }
        }
    }
}

fn contains(text: &str, needle: &str) -> bool {
    text.as_bytes()
        .windows(needle.len())
        .any(|part| part.eq_ignore_ascii_case(needle.as_bytes()))
}

fn status_range(value: &str) -> Option<RangeInclusive<u16>> {
    match value.as_bytes() {
        [first @ b'1'..=b'9', b'x' | b'X', b'x' | b'X'] => {
            let start = u16::from(*first - b'0') * 100;
            Some(start..=start + 99)
        }
        [b'1'..=b'9', b'0'..=b'9', b'0'..=b'9'] => {
            let status = value.parse().ok()?;
            Some(status..=status)
        }
        _ => None,
    }
}

fn words(input: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '\\' if quoted && matches!(chars.peek(), Some('"' | '\\')) => {
                word.push(chars.next().unwrap());
            }
            space if !quoted && space.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(ch),
        }
    }
    if quoted {
        return Err("请补上筛选词结尾的双引号".into());
    }
    if !word.is_empty() {
        words.push(word);
    }
    Ok(words)
}
