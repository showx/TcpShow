//! Charles HTTP-Trace 1.0. Metadata is textual, but the delimited blocks may
//! contain arbitrary octets, including empty lines, embedded NULs and CRs.
use super::*;
use std::collections::HashSet;

const HEADER_LIMIT: usize = 128 * 1024;

fn line<'a>(rest: &mut &'a [u8]) -> &'a [u8] {
    match rest.iter().position(|&v| v == b'\n') {
        Some(i) => {
            let s = &rest[..i];
            *rest = &rest[i + 1..];
            s
        }
        None => std::mem::take(rest),
    }
}

fn without_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn block<'a>(rest: &mut &'a [u8], marker: &[u8], crlf: bool) -> Result<&'a [u8]> {
    ensure!(
        (1..=256).contains(&marker.len()) && marker.is_ascii(),
        "Trace 分隔符无效"
    );
    let start = *rest;
    while !rest.is_empty() {
        let offset = start.len() - rest.len();
        if without_cr(line(rest)) == marker {
            // Strip only the delimiter's newline. For LF files, a CR at
            // the end of the payload must survive as part of the data.
            let data = &start[..offset];
            let suffix: &[u8] = if crlf { b"\r\n" } else { b"\n" };
            return Ok(data.strip_suffix(suffix).unwrap_or(data));
        }
    }
    bail!("Trace 数据块缺少结束分隔符")
}

fn headers(data: &[u8], part: &mut Part, response: bool) -> Result<()> {
    ensure!(data.len() <= HEADER_LIMIT, "Trace 消息头过大");
    let mut head = Head::default();
    for (i, row) in data.split(|&b| b == b'\n').enumerate() {
        let row = without_cr(row);
        if row.is_empty() {
            break;
        }
        let text = std::str::from_utf8(row).context("Trace 消息头编码无效")?;
        if i == 0
            && !text.starts_with(':')
            && !text
                .split_ascii_whitespace()
                .next()
                .unwrap_or("")
                .contains(':')
        {
            if response {
                part.status = Some(
                    text.split_ascii_whitespace()
                        .nth(1)
                        .context("Trace 响应缺少状态码")?
                        .parse()
                        .context("Trace 响应状态码无效")?,
                );
            }
            head.first_line = Some(text.into());
            continue;
        }
        // HTTP/2 pseudo-headers use a leading colon instead of a start line.
        let skip = usize::from(text.starts_with(':'));
        let sep = text[skip..].find(':').context("Trace 消息头缺少分隔符")? + skip;
        let name = &text[..sep];
        let value = text[sep + 1..]
            .strip_prefix(' ')
            .unwrap_or(&text[sep + 1..]);
        if name == ":status" && response {
            part.status = Some(value.trim().parse().context("Trace 响应状态码无效")?);
        }
        ensure!(head.headers.len() < 4096, "Trace 消息头过多");
        head.headers.push(Field {
            name: name.into(),
            value: value.into(),
        });
    }
    part.header = Some(head);
    Ok(())
}

fn size(text: &str) -> Result<Option<i64>> {
    let n = text.parse().context("Trace 长度无效")?;
    ensure!(n >= -1, "Trace 长度无效");
    Ok(Some(n))
}

pub(super) fn read(mut data: &[u8], add: &mut Add<'_>) -> Result<()> {
    ensure!(
        without_cr(line(&mut data)) == b"HTTP-Trace-Version: 1.0",
        "只支持 Charles HTTP-Trace 1.0"
    );
    // Skip the file header, including the generator name.
    while !data.is_empty() && !without_cr(line(&mut data)).is_empty() {}
    while !data.is_empty() {
        let mut r = Record::default();
        let mut seen = HashSet::new();
        while !data.is_empty() {
            let raw = line(&mut data);
            let row = without_cr(raw);
            if row.is_empty() {
                break;
            }
            ensure!(
                row.len() <= HEADER_LIMIT && seen.len() < 256,
                "Trace 事务字段过大"
            );
            let row = std::str::from_utf8(row).context("Trace 字段编码无效")?;
            let (name, value) = row.split_once(':').context("Trace 事务字段无效")?;
            let name = name.to_ascii_lowercase();
            let value = value.trim();
            ensure!(seen.insert(name.clone()), "Trace 事务字段重复");
            if let Some(marker) = value.strip_prefix("<<") {
                let bytes = block(&mut data, marker.as_bytes(), raw.ends_with(b"\r"))?;
                match name.as_str() {
                    "request-header" => headers(bytes, &mut r.request, false)?,
                    "response-header" => headers(bytes, r.response.get_or_insert_default(), true)?,
                    "request-body" => r.request.bytes = bytes.to_owned(),
                    "response-body" => r.response.get_or_insert_default().bytes = bytes.to_owned(),
                    _ => {}
                }
                continue;
            }
            match name.as_str() {
                "method" => r.method = value.into(),
                "protocol-version" => r.protocol_version = value.into(),
                "protocol" => r.scheme = value.into(),
                "host" => r.host = value.into(),
                "port" => r.port = value.parse().context("Trace 端口无效")?,
                "file" => {
                    let (path, query) = value
                        .split_once('?')
                        .map_or((value, None), |(path, q)| (path, Some(q.to_owned())));
                    r.path = Some(path.into());
                    r.query = query;
                }
                "start-time" => r.times.start = value.into(),
                "request-begin-time" => r.times.request_begin = Some(value.into()),
                "request-time" => r.times.request_complete = Some(value.into()),
                "response-time" => r.times.response_begin = Some(value.into()),
                "end-time" => r.times.end = Some(value.into()),
                "request-header-size" => r.request.sizes.headers = size(value)?,
                "response-header-size" => {
                    r.response.get_or_insert_default().sizes.headers = size(value)?
                }
                "request-body-size" => r.request.sizes.body = size(value)?,
                "response-body-size" => {
                    r.response.get_or_insert_default().sizes.body = size(value)?
                }
                "request-header" | "response-header" | "request-body" | "response-body" => {
                    bail!("Trace 消息头或正文缺少起始分隔符")
                }
                "x-tcpshow-status" => r.tcp_show_state = Some(value.into()),
                "x-tcpshow-notes" => {
                    r.notes = Some(String::from_utf8(STANDARD.decode(value)?)?);
                }
                "x-tcpshow-request-truncated" => r.request.truncated = value.parse()?,
                "x-tcpshow-response-truncated" => {
                    r.response.get_or_insert_default().truncated = value.parse()?
                }
                _ => {}
            }
        }
        if seen.is_empty() {
            continue;
        }
        if let (Some(start), Some(end)) = (&r.times.request_begin, &r.times.request_complete) {
            r.durations.request = Some(
                (date(end)? - date(start)?)
                    .whole_milliseconds()
                    .try_into()?,
            );
        }
        add(r)?;
    }
    Ok(())
}

fn write_block(out: &mut dyn Write, name: &str, data: &[u8]) -> Result<()> {
    let mut nonce = [0; 12];
    let marker = loop {
        getrandom::fill(&mut nonce).map_err(|_| anyhow::anyhow!("无法生成 Trace 分隔符"))?;
        let marker = format!("--EOF-{}-", STANDARD.encode(nonce));
        if !data
            .split(|&b| b == b'\n')
            .any(|l| without_cr(l) == marker.as_bytes())
        {
            break marker;
        }
    };
    writeln!(out, "{name}:<<{marker}")?;
    out.write_all(data)?;
    writeln!(out, "\n{marker}")?;
    Ok(())
}

pub(super) fn write(out: &mut dyn Write, r: &Record) -> Result<()> {
    writeln!(out, "Method: {}", r.method)?;
    writeln!(out, "Protocol-Version: {}", r.protocol_version)?;
    writeln!(out, "Protocol: {}", r.scheme)?;
    writeln!(out, "Host: {}", r.host)?;
    writeln!(out, "Port: {}", r.port)?;
    write!(out, "File: {}", r.path.as_deref().unwrap_or("/"))?;
    if let Some(q) = &r.query {
        write!(out, "?{q}")?;
    }
    writeln!(out)?;
    for (key, val) in [
        ("Start-Time", Some(&r.times.start)),
        ("Request-Begin-Time", r.times.request_begin.as_ref()),
        ("Request-Time", r.times.request_complete.as_ref()),
        ("Response-Time", r.times.response_begin.as_ref()),
        ("End-Time", r.times.end.as_ref()),
    ] {
        if let Some(t) = val {
            writeln!(out, "{key}: {t}")?;
        }
    }
    let state = r.tcp_show_state.as_deref().unwrap_or(&r.status);
    if !state.is_empty() && state != "COMPLETE" {
        writeln!(out, "X-TcpShow-Status: {state}")?;
    }
    if let Some(notes) = &r.notes {
        writeln!(out, "X-TcpShow-Notes: {}", STANDARD.encode(notes))?;
    }
    let empty = Part::default();
    let parts = [
        ("Request", &r.request),
        ("Response", r.response.as_ref().unwrap_or(&empty)),
    ];
    for (name, p) in parts {
        writeln!(
            out,
            "{name}-Header-Size: {}",
            p.sizes.headers.unwrap_or_default()
        )?;
        writeln!(
            out,
            "{name}-Body-Size: {}",
            p.sizes.body.unwrap_or(p.bytes.len() as i64)
        )?;
        writeln!(out, "{name}-Body-Decoded: {}", !p.bytes.is_empty())?;
        if p.truncated {
            writeln!(out, "X-TcpShow-{name}-Truncated: true")?;
        }
    }
    for (name, p) in parts {
        if let Some(h) = &p.header {
            let mut data = Vec::new();
            if let Some(first) = &h.first_line {
                ensure!(!first.contains(['\r', '\n']), "Trace 首行无效");
                write!(data, "{first}\r\n")?;
            }
            for f in &h.headers {
                ensure!(
                    !f.name.contains(['\r', '\n']) && !f.value.contains(['\r', '\n']),
                    "Trace 消息头无效"
                );
                write!(data, "{}: {}\r\n", f.name, f.value)?;
            }
            data.extend_from_slice(b"\r\n");
            ensure!(data.len() <= HEADER_LIMIT, "Trace 消息头过大");
            write_block(out, &format!("{name}-Header"), &data)?;
        }
    }
    for (name, p) in parts {
        if !p.bytes.is_empty() {
            write_block(out, &format!("{name}-Body"), &p.bytes)?;
        }
    }
    writeln!(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "HTTP-Trace-Version: 1.0\nGenerator: TcpShow/1.0\n\n";
    const BASE: &str = "Method: POST\nProtocol-Version: HTTP/1.1\nProtocol: https\nHost: local.fixture\nPort: 9090\nFile: /route?flag=1&name=%26\nStart-Time: 2026-12-27T04:38:45.125+08:00\nRequest-Begin-Time: 2026-12-27T04:38:45.125+08:00\nRequest-Time: 2026-12-27T04:38:45.128+08:00\nResponse-Time: 2026-12-27T04:38:45.155+08:00\nEnd-Time: 2026-12-27T04:38:45.162+08:00\n";

    fn first(data: &[u8]) -> Result<Record> {
        let mut record = None;
        read(data, &mut |item| {
            record = Some(item);
            Ok(())
        })?;
        record.context("Empty trace")
    }

    #[test]
    fn trace_lf_and_crlf_preserve_binary_lengths_queries_and_multiline_bodies() -> Result<()> {
        let binary = b"\x00\xFE\n\n--EOF-suffix\r\n\r";
        for separator in ["\n", "\r\n"] {
            let mut data = format!("{FILE}{BASE}Request-Header:<<--EOF\nPOST /route?flag=1&name=%26 HTTP/1.1\nX-App: a\nX-App: b\n\n\n--EOF\nResponse-Header:<<--EOF\nHTTP/1.1 201 Created\n\n\n--EOF\nRequest-Body:<<--EOF\n你好\n\n--EOF\nResponse-Body:<<--EOF\n").replace('\n',separator).into_bytes();
            data.extend(binary);
            data.extend(format!("{separator}--EOF{separator}{separator}").as_bytes());
            let mut item = first(&data)?;
            assert_eq!(item.durations.request, Some(3));
            assert_eq!(item.response.as_ref().unwrap().bytes, binary);
            item.notes = Some("first\nsecond".into());
            let mut out = FILE.as_bytes().to_vec();
            write(&mut out, &item)?;
            write(&mut out, &item)?;
            let mut count = 0;
            read(&out, &mut |r| {
                let s = r.into_session()?;
                assert_eq!(s.capture.notes, "first\nsecond");
                assert_eq!(s.url, "https://local.fixture:9090/route?flag=1&name=%26");
                assert_eq!(s.req_headers.len(), 2);
                assert_eq!(s.req_body, format!("你好{separator}").as_bytes());
                assert_eq!(s.status, 201);
                assert_eq!(s.body_bytes(true), Some(binary.as_slice()));
                assert_eq!(s.duration.unwrap().as_millis(), 37);
                assert!(!s.req_truncated && !s.resp_truncated);
                count += 1;
                Ok(())
            })?;
            assert_eq!(count, 2);
        }
        Ok(())
    }

    #[test]
    fn trace_h2_pseudo_headers_can_appear_without_first_lines() -> Result<()> {
        let text=format!("{FILE}{BASE}Request-Header:<<end\n:method: POST\n:path: /route?flag=1&name=%26\n\nend\nResponse-Header:<<end\n:status: 204\nx-test: yes\n\nend\n").replace("HTTP/1.1","HTTP/2");
        let s = first(text.as_bytes())?.into_session()?;
        assert_eq!(s.capture.request_version, http::Version::HTTP_2);
        assert_eq!(s.status, 204);
        assert_eq!(
            s.resp_headers,
            vec![("x-test".to_string(), "yes".to_string())]
        );
        Ok(())
    }

    #[test]
    fn trace_invalid_envelopes_never_emit_partial_records() {
        for bad in [
            "Request-Body:<<stop\nbody\nstop-extra\n",
            "Response-Body:<<\n",
            "Request-Header:<<end\nPOST / HTTP/1.1\ninvalid\nend\n",
            "Request-Body-Size: -2\n",
            "Host: duplicate\n",
            "Response-Body:<<END\nx\nEND\nResponse-Body:<<END\ny\nEND\n",
        ] {
            let input = format!("{FILE}{BASE}{bad}");
            assert!(read(input.as_bytes(), &mut |_| panic!("invalid trace accepted")).is_err());
        }
    }
}
