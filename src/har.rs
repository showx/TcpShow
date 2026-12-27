mod import;
pub use import::read;

use std::io::Write;
use std::time::Duration;

use http::{StatusCode, Uri};
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;

use crate::store::{Session, Store};

/// Export the IDs in the order shown in the capture list. Recording can continue
/// while writing. A session that was cleared or evicted is skipped.
pub fn write(store: &Store, ids: &[u64], mut writer: impl Write) -> anyhow::Result<usize> {
    writer.write_all(br#"{"log":{"version":"1.2","creator":"#)?;
    serde_json::to_writer(
        &mut writer,
        &json!({"name": "TcpShow", "version": env!("CARGO_PKG_VERSION")}),
    )?;
    writer.write_all(br#","comment":"Redacted metadata. Hosts, paths, header names, media types and lengths are retained. Bodies, query strings and credentials are omitted.","entries":["#)?;
    let mut count = 0;
    for &id in ids {
        let Some(entry) = store
            .inspect(id, |s| (!s.is_stream()).then(|| entry(s)))
            .flatten()
        else {
            continue;
        };
        let entry = entry?;
        if count > 0 {
            writer.write_all(b",")?;
        }
        serde_json::to_writer(&mut writer, &entry)?;
        count += 1;
    }
    writer.write_all(b"]}}\n")?;
    writer.flush()?;
    Ok(count)
}

fn entry(session: &Session) -> anyhow::Result<Value> {
    let meta = &session.capture;
    let total = session
        .duration
        .or(meta.response_headers_after)
        .unwrap_or(meta.request_ready_after);
    let prepared = meta.request_ready_after.min(total);
    let headers = meta
        .response_headers_after
        .unwrap_or(total)
        .clamp(prepared, total);
    let net = meta.network.unwrap_or_default();
    let [before, dns, tcp, tls, send, wait] = net.parts(headers - prepared);
    // HAR 1.2 defines ssl as part of connect, not a second additive cost.
    let blocked = if meta.network.is_some() {
        ms(prepared + before)
    } else {
        -1.0
    };
    let send = if meta.network.is_some() {
        ms(send)
    } else {
        ms(prepared)
    };
    let connect = if net.tcp.is_some() || net.tls.is_some() {
        ms(tcp + tls)
    } else {
        -1.0
    };
    let receive = ms(total - headers);
    let body_size = size(meta.response_size_known, session.resp_size);
    let encoded = session.resp_headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-encoding")
            && value
                .split(',')
                .any(|part| !part.trim().eq_ignore_ascii_case("identity"))
    });
    let state = if !session.error.is_empty() {
        "failed"
    } else if session.duration.is_none() {
        "pending"
    } else {
        "complete"
    };
    let status_text = StatusCode::from_u16(session.status)
        .ok()
        .and_then(|code| code.canonical_reason())
        .unwrap_or("");
    Ok(json!({
        "startedDateTime": meta.started_at.format(&Rfc3339)?,
        "time": ms(total),
        "request": {
            "method": session.method, "url": redacted_url(&session.url),
            "httpVersion": format!("{:?}", meta.request_version), "cookies": [],
            "headers": redacted_headers(&session.req_headers), "queryString": [],
            "headersSize": -1, "bodySize": size(meta.request_size_known, session.req_size)
        },
        "response": {
            "status": session.status, "statusText": status_text,
            "httpVersion": meta.response_version.map(|v| format!("{v:?}")).unwrap_or_default(),
            "headers": redacted_headers(&session.resp_headers), "cookies": [],
            "content": {
                "size": if encoded && body_size != 0 { -1 } else { body_size },
                "mimeType": media_type(&session.content_type).unwrap_or("")
            },
            "redirectURL": "", "headersSize": -1, "bodySize": body_size
        },
        "cache": {},
        "timings": {
            "blocked": blocked,
            "dns": net.dns.map_or(-1.0, |_| ms(dns)),
            "connect": connect,
            "ssl": net.tls.map_or(-1.0, |_| ms(tls)),
            "send": send, "wait": ms(wait), "receive": receive,
            "comment": "Proxy observations. Blocked includes request preparation and local delays when measured. TLS is included in connect. Unavailable phases are -1."
        },
        "_captureState": state
    }))
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn size(known: bool, bytes: u64) -> i64 {
    if known {
        i64::try_from(bytes).unwrap_or(-1)
    } else {
        -1
    }
}

fn redacted_url(url: &str) -> String {
    let Ok(uri) = url.parse::<Uri>() else {
        return "about:blank".to_owned();
    };
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return "about:blank".to_owned();
    };
    let host_port = authority.as_str().rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host_port}{}", uri.path())
}

fn media_type(value: &str) -> Option<&str> {
    let bare = value.split(';').next()?.trim();
    let (top, sub) = bare.split_once('/')?;
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    (token(top) && token(sub)).then_some(bare)
}

fn redacted_headers(headers: &[(String, String)]) -> Vec<Value> {
    headers
        .iter()
        .map(|(name, value)| {
            let safe = if name.eq_ignore_ascii_case("content-type") {
                media_type(value)
            } else if name.eq_ignore_ascii_case("content-length") && value.parse::<u64>().is_ok() {
                Some(value.as_str())
            } else {
                None
            };
            json!({"name": name, "value": safe.unwrap_or("[redacted]")})
        })
        .collect()
}
