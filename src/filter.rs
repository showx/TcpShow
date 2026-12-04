use std::ops::RangeInclusive;

use crate::store::Session;

pub struct Query(Vec<Clause>);

struct Clause {
    excluded: bool,
    term: Term,
}

enum Term {
    Keyword(String),
    Method(String),
    Host(String),
    Path(String),
    ContentType(String),
    Scheme(String),
    Status(RangeInclusive<u16>),
    Error(bool),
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
            "method" | "host" | "path" | "type" | "scheme" | "status" | "error"
                if value.is_empty() =>
            {
                Err(format!("请输入 {field}: 后面的值"))
            }
            "method" => Ok(Self::Method(value.into())),
            "host" => Ok(Self::Host(value.into())),
            "path" => Ok(Self::Path(value.into())),
            "type" => Ok(Self::ContentType(value.into())),
            "scheme" => Ok(Self::Scheme(value.into())),
            "status" => status_range(value).map(Self::Status).ok_or_else(|| {
                "状态条件需要三位状态码或状态码类别，例如 status:404 或 status:5xx".into()
            }),
            "error" if value.eq_ignore_ascii_case("true") => Ok(Self::Error(true)),
            "error" if value.eq_ignore_ascii_case("false") => Ok(Self::Error(false)),
            "error" => Err("错误条件可用 error:true 或 error:false".into()),
            _ => Ok(Self::Keyword(word.into())),
        }
    }

    fn matches(&self, session: &Session) -> bool {
        match self {
            Self::Method(value) => session.method.eq_ignore_ascii_case(value),
            Self::Scheme(value) => session.scheme.eq_ignore_ascii_case(value),
            Self::Host(value) => contains(&session.host, value),
            Self::Path(value) => contains(&session.path, value),
            Self::ContentType(value) => contains(&session.content_type, value),
            Self::Status(range) => range.contains(&session.status),
            Self::Error(value) => session.error.is_empty() != *value,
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
