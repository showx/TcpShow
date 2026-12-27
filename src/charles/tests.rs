use super::*;
use crate::store::{tests::sample, RawResponse};
use http::Version;
use std::fs;
use std::time::Duration;

fn fixture(v: Version) -> Store {
    let store = Store::new();
    let mut s = sample(
        "POST",
        "api.test:9999",
        "/file?a=1&x=%20",
        "http://api.test:9999/file?a=1&x=%20",
    );
    s.capture.request_version = v;
    s.capture.response_version = Some(v);
    s.req_headers = vec![
        ("Content-Type".into(), "text/plain; charset=UTF-8".into()),
        ("X-Foo".into(), "A < B & C".into()),
        ("X-Foo".into(), "2".into()),
    ];
    s.req_body = "你好 test\r\n".as_bytes().to_vec();
    s.req_display = String::from_utf8(s.req_body.clone()).unwrap();
    s.req_size = s.req_body.len() as u64;
    s.resp_headers = vec![("Content-Type".into(), "application/octet-stream".into())];
    s.status = 201;
    s.duration = Some(Duration::from_millis(132));
    s.capture.response_headers_after = Some(Duration::from_millis(106));
    s.capture.notes = "联调一\n<备注> 🍑".into();
    s.capture.raw_response = Some(RawResponse {
        bytes: vec![0, 0xee, 3, 0xf5, 10, 0, 13],
        har_decoded: false,
    });
    s.resp_size = 7;
    store.begin(s).unwrap();
    store
}
#[test]
fn roundtrip_exchange_formats_preserves_http1_and_http2() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for v in [Version::HTTP_11, Version::HTTP_2] {
        let original = fixture(v);
        for format in [Format::Zip, Format::Json, Format::Trace, Format::Xml] {
            let file = dir.path().join(format!("test.{}", format.label().1));
            assert_eq!(save(&original, &[1], &file, format)?, 1);
            let store = open(&file)?;
            store
                .inspect(1, |s| {
                    assert_eq!(s.url, "http://api.test:9999/file?a=1&x=%20");
                    assert_eq!(s.status, 201);
                    assert_eq!(s.req_headers.len(), 3);
                    assert_eq!(s.req_headers[1].1, "A < B & C");
                    assert_eq!(s.capture.request_version, v);
                    assert_eq!(s.req_body, "你好 test\r\n".as_bytes());
                    assert_eq!(s.body_bytes(true).unwrap(), &[0, 0xee, 3, 0xf5, 10, 0, 13]);
                    assert_eq!(s.duration, Some(Duration::from_millis(132)));
                    assert_eq!(
                        s.capture.response_headers_after,
                        Some(Duration::from_millis(106))
                    );
                    assert!(!s.req_truncated && !s.resp_truncated);
                    if matches!(format, Format::Zip | Format::Json) {
                        assert_eq!(s.capture.notes, "联调一\n<备注> 🍑");
                    }
                })
                .unwrap();
        }
    }
    Ok(())
}
#[test]
fn annotated_files_and_message_filters_survive_reopening() -> Result<()> {
    let store = fixture(Version::HTTP_11);
    store.finish(1, |s| s.resp_display = "Mixed Case".into());
    let dir = tempfile::tempdir()?;
    let f = dir.path().join("fixture.tcpshow");
    store.save_archive(&[1], &f)?;
    let reopened = open(&f)?;
    for q in [
        "note:*",
        "note:联调",
        "header:X-FOO",
        "reqbody:你好",
        "respbody:\"mixed case\"",
        "reqbody:test -note:other",
    ] {
        assert_eq!(reopened.filtered(q).len(), 1, "{q}");
    }
    assert!(reopened.filtered("-note:*").is_empty());
    Ok(())
}
#[test]
fn xml_html_doctype_is_data_but_entity_declarations_are_rejected() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = dir.path().join("a.xml");
    let xml = r#"<?xml version="1.0"?><!DOCTYPE charles-session SYSTEM "https://www.charlesproxy.com/dtd/charles-session-1_2.dtd">
 <charles-session><transaction method="HEAD" protocol="http" host="local.test" path="/" startTimeMillis="0">
 <request headers="0" body="0"><headers/></request>
 <response status="304" body="0"><headers><header><name>Content-Length</name><value>9393</value></header></headers></response></transaction>
 <transaction method="GET" protocol="http" host="local.test" path="/" startTimeMillis="1">
 <request headers="0" body="0"><headers/></request>
 <response status="200"><body><![CDATA[<!DOCTYPE html><html>Test</html>]]></body></response>
 </transaction></charles-session>"#;
    fs::write(&p, xml)?;
    let store = open(&p)?;
    assert!(!store.detail(1).unwrap().resp_truncated);
    assert_eq!(
        store.detail(2).unwrap().resp_body_full,
        "<!DOCTYPE html><html>Test</html>"
    );
    fs::write(
        &p,
        xml.replace(
            "SYSTEM \"https://www.charlesproxy.com/dtd/charles-session-1_2.dtd\"",
            r#"[<!ENTITY bad "xyz">]"#,
        ),
    )?;
    assert!(open(&p).is_err());
    Ok(())
}
#[test]
fn invalid_untrusted_files_are_rejected_transactionally() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for (ext, data) in [
        ("chls", b"\xac\xed\x00\x05\x71\x00\x7e\x00\x00".as_slice()),
        (
            "chlsj",
            br#"[{"method":"GET","scheme":"http","host":"local.test@other.test"}]"#,
        ),
        ("chlz", b"not a zip"),
        ("xml", b"<html></html>"),
        (
            "trace",
            b"HTTP-Trace-Version: 1.0\n\nMethod: POST\nRequest-Body:<<EOF\nhello",
        ),
    ] {
        let p = dir.path().join(format!("bad.{ext}"));
        fs::write(&p, data)?;
        assert!(open(&p).is_err());
    }
    let f = dir.path().join("bad.chlz");
    let mut z = zip::ZipWriter::new(File::create(&f)?);
    z.start_file("1-meta.json", zip::write::SimpleFileOptions::default())?;
    z.write_all(b"{}")?;
    z.start_file("1-res.a", zip::write::SimpleFileOptions::default())?;
    z.start_file("1-res.b", zip::write::SimpleFileOptions::default())?;
    z.finish()?;
    assert!(open(&f).is_err());
    Ok(())
}
#[test]
fn missing_or_truncated_payload_is_not_made_replayable() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = fixture(Version::HTTP_11);
    store.finish(1, |s| s.req_truncated = true);
    for format in [Format::Zip, Format::Json, Format::Xml, Format::Trace] {
        let f = dir.path().join(format!("some.{}", format.label().1));
        save(&store, &[1], &f, format)?;
        assert!(open(&f)?.detail(1).unwrap().req_truncated);
    }
    Ok(())
}

// Synthetic HAR with two POSTs to local.fixture converted by Charles 5.1.
// No Java runtime is used to parse the saved object data.
#[test]
fn reads_legacy_file_without_java_including_references_and_binary_data() -> Result<()> {
    let data = include_bytes!("fixtures/two-posts.chls");
    let mut rows = Vec::new();
    legacy::read(data, &mut |r| {
        rows.push(r.into_session()?);
        Ok(())
    })?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].url, "https://local.fixture/abc/one");
    assert_eq!(rows[0].req_body, r#"{"test": "你好"}"#.as_bytes());
    assert_eq!(rows[1].url, "https://local.fixture:9090/abc/one");
    assert_eq!(rows[1].status, 201);
    assert_eq!(
        rows[1].body_bytes(true),
        Some([0, 1, 0xfa, 0x80, 0xee, 0x40].as_slice())
    );
    for n in [1, 64, 1220, 2900, data.len() - 1] {
        assert!(legacy::read(&data[..n], &mut |_| Ok(())).is_err());
    }
    Ok(())
}
