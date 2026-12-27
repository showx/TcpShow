use super::*;
use ::xml::{
    attribute::OwnedAttribute,
    escape::{escape_str_attribute as attr, escape_str_pcdata as pcdata},
    reader::{ParserConfig2, XmlEvent},
};

fn get<'a>(fields: &'a [OwnedAttribute], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|f| f.name.local_name == name)
        .map(|f| f.value.as_str())
}
fn parsed<T: std::str::FromStr>(fields: &[OwnedAttribute], name: &str) -> Result<Option<T>> {
    get(fields, name)
        .map(|s| s.parse().map_err(|_| anyhow::anyhow!("无效属性 {name}")))
        .transpose()
}
fn transaction(a: &[OwnedAttribute]) -> Result<Record> {
    let time = |name: &str| -> Result<Option<String>> {
        if let Some(n) = parsed::<i64>(a, &format!("{name}Millis"))?.filter(|&v| v >= 0) {
            return Ok(Some(timestamp(
                time::OffsetDateTime::from_unix_timestamp_nanos(n as i128 * 1_000_000)?,
            )?));
        }
        Ok(get(a, name).map(str::to_owned))
    };
    let field = |key: &str| get(a, key).unwrap_or_default().to_owned();
    Ok(Record {
        status: field("status"),
        tcp_show_state: get(a, "tcpShowState").map(str::to_string),
        method: field("method"),
        scheme: field("protocol"),
        protocol_version: field("protocolVersion"),
        host: field("host"),
        port: parsed(a, "port")?.unwrap_or_default(),
        path: get(a, "path").map(str::to_owned),
        query: get(a, "query").filter(|s| !s.is_empty()).map(str::to_owned),
        times: Times {
            start: time("startTime")?.context("缺少开始时间")?,
            request_begin: time("requestBeginTime")?,
            request_complete: time("requestTime")?,
            response_begin: time("responseTime")?,
            end: time("endTime")?,
        },
        durations: Durations {
            total: parsed(a, "duration")?,
            request: parsed(a, "requestDuration")?,
            response: parsed(a, "responseDuration")?,
            latency: parsed(a, "latency")?,
            dns: parsed(a, "dnsDuration")?,
            connect: parsed(a, "connectDuration")?,
            ssl: parsed(a, "sslDuration")?,
        },
        ..Default::default()
    })
}
pub(super) fn read(data: &[u8], add: &mut Add<'_>) -> Result<()> {
    let source = std::str::from_utf8(data).context("Charles XML 需要 UTF-8")?;
    // Allow the official external identifier, never resolve it or accept
    // user-supplied entity declarations.
    let mut prolog = source.trim_start();
    loop {
        let delimiter = if prolog.starts_with("<?") {
            "?>"
        } else if prolog.starts_with("<!--") {
            "-->"
        } else if prolog.starts_with("<!DOCTYPE") {
            let decl = prolog.split_once('>').context("DTD 声明不完整")?.0;
            ensure!(
                !decl.contains('[') && decl.starts_with("<!DOCTYPE charles-session "),
                "不支持内联 DTD"
            );
            ">"
        } else {
            break;
        };
        prolog = prolog
            .split_once(delimiter)
            .context("XML 序言不完整")?
            .1
            .trim_start();
    }
    let reader = ParserConfig2::new()
        .max_attributes(128)
        .max_name_length(512)
        .max_attribute_length(131072)
        .max_data_length(LIMIT as usize)
        .max_entity_expansion_depth(1)
        .max_entity_expansion_length(4096)
        .allow_multiple_root_elements(false)
        .create_reader(data);
    let mut stack: Vec<String> = Vec::new();
    let mut record = Record::default();
    let mut part = Part::default();
    let mut key = String::new();
    let mut text = String::new();
    let mut encoded = false;
    for event in reader {
        match event? {
            XmlEvent::StartElement {
                name,
                attributes: a,
                ..
            } => {
                let tag = name.local_name;
                ensure!(stack.len() < 20, "XML 嵌套过深");
                text.clear();
                match (stack.last().map(String::as_str), tag.as_str()) {
                    (None, "charles-session") => {}
                    (None, _) => bail!("请选择 Charles 会话 XML 文件"),
                    (Some("charles-session"), "transaction") => record = transaction(&a)?,
                    (Some("transaction"), "request" | "response") => {
                        part = Part {
                            truncated: get(&a, "tcpShowTruncated") == Some("true"),
                            status: parsed(&a, "status")?,
                            sizes: Sizes {
                                headers: parsed(&a, "headers")?,
                                body: parsed(&a, "body")?,
                            },
                            mime_type: get(&a, "mime-type").map(str::to_owned),
                            charset: get(&a, "charset").map(str::to_owned),
                            ..Default::default()
                        };
                    }
                    (Some("request" | "response"), "headers") => {
                        part.header = Some(Head::default())
                    }
                    (Some("request" | "response"), "body") => {
                        ensure!(part.body.is_none(), "重复的 XML 正文");
                        let encoding = get(&a, "encoding").unwrap_or_default();
                        encoded = encoding.eq_ignore_ascii_case("base64");
                        ensure!(
                            encoded || matches!(encoding, "" | "text" | "plain" | "identity"),
                            "XML 正文编码无效"
                        );
                    }
                    (Some("headers"), "header") => key.clear(),
                    _ => {}
                }
                stack.push(tag);
            }
            XmlEvent::CData(s) | XmlEvent::Characters(s) | XmlEvent::Whitespace(s) => {
                text.push_str(&s)
            }
            XmlEvent::EndElement { .. } => {
                let tag = stack.pop().context("XML 元素不匹配")?;
                match (stack.last().map(String::as_str), tag.as_str()) {
                    (Some("header"), "name") => key = std::mem::take(&mut text),
                    (Some("header"), "value") => {
                        let h = part.header.as_mut().context("无效的 XML 头")?;
                        ensure!(h.headers.len() < 4096, "XML 消息头过多");
                        h.headers.push(Field {
                            name: std::mem::take(&mut key),
                            value: std::mem::take(&mut text),
                        });
                    }
                    (Some("headers"), "first-line") => {
                        part.header.as_mut().context("无效的 XML 头")?.first_line =
                            Some(std::mem::take(&mut text))
                    }
                    (Some("request" | "response"), "body") => {
                        let content = std::mem::take(&mut text);
                        part.body = Some(if encoded {
                            Body {
                                encoded: Some(content),
                                encoding: Some("base64".into()),
                                ..Default::default()
                            }
                        } else {
                            Body {
                                text: Some(content),
                                ..Default::default()
                            }
                        });
                    }
                    (Some("transaction"), "request") => record.request = std::mem::take(&mut part),
                    (Some("transaction"), "response") => {
                        record.response = Some(std::mem::take(&mut part))
                    }
                    (Some("charles-session"), "transaction") => add(std::mem::take(&mut record))?,
                    _ => {}
                }
                text.clear();
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn write(w: &mut dyn Write, r: &Record) -> Result<()> {
    write!(w,"  <transaction status=\"{}\" method=\"{}\" protocolVersion=\"{}\" protocol=\"{}\" host=\"{}\" port=\"{}\" actualPort=\"-1\" path=\"{}\"",attr(&r.status),attr(&r.method),attr(&r.protocol_version),attr(&r.scheme),attr(&r.host),r.port,attr(r.path.as_deref().unwrap_or("/")))?;
    if let Some(state) = &r.tcp_show_state {
        write!(w, " tcpShowState=\"{}\"", attr(state))?;
    }
    if let Some(q) = &r.query {
        write!(w, " query=\"{}\"", attr(q))?;
    }
    for (key, time) in [
        ("startTime", Some(&r.times.start)),
        ("requestBeginTime", r.times.request_begin.as_ref()),
        ("requestTime", r.times.request_complete.as_ref()),
        ("responseTime", r.times.response_begin.as_ref()),
        ("endTime", r.times.end.as_ref()),
    ] {
        if let Some(time) = time {
            write!(
                w,
                " {key}=\"{time}\" {key}Millis=\"{}\"",
                date(time)?.unix_timestamp_nanos() / 1_000_000
            )?;
        }
    }
    for (key, value) in [
        ("duration", r.durations.total),
        ("requestDuration", r.durations.request),
        ("responseDuration", r.durations.response),
        ("latency", r.durations.latency),
        ("dnsDuration", r.durations.dns),
        ("connectDuration", r.durations.connect),
        ("sslDuration", r.durations.ssl),
    ] {
        if let Some(n) = value {
            write!(w, " {key}=\"{n}\"")?;
        }
    }
    writeln!(w, ">")?;
    for (name, p) in [
        ("request", Some(&r.request)),
        ("response", r.response.as_ref()),
    ] {
        let Some(p) = p else {
            continue;
        };
        write!(
            w,
            "    <{name} headers=\"{}\" body=\"{}\"",
            p.sizes.headers.unwrap_or(0),
            p.sizes.body.unwrap_or(0)
        )?;
        if p.truncated {
            write!(w, " tcpShowTruncated=\"true\"")?;
        }
        if let Some(s) = p.status {
            write!(w, " status=\"{s}\"")?;
        }
        if let Some(m) = &p.mime_type {
            write!(w, " mime-type=\"{}\"", attr(m))?;
        }
        if let Some(m) = &p.charset {
            write!(w, " charset=\"{}\"", attr(m))?;
        }
        writeln!(w, ">")?;
        if let Some(h) = &p.header {
            writeln!(w, "      <headers>")?;
            if let Some(first) = &h.first_line {
                writeln!(w, "      <first-line>{}</first-line>", pcdata(first))?;
            }
            for f in &h.headers {
                writeln!(
                    w,
                    "        <header><name>{}</name><value>{}</value></header>",
                    pcdata(&f.name),
                    pcdata(&f.value)
                )?;
            }
            writeln!(w, "      </headers>")?;
        }
        if !p.bytes.is_empty() {
            writeln!(
                w,
                "      <body encoding=\"base64\"><![CDATA[{}]]></body>",
                STANDARD.encode(&p.bytes)
            )?;
        }
        writeln!(w, "    </{name}>")?;
    }
    writeln!(w, "  </transaction>")?;
    Ok(())
}
