use super::*;
use crate::store::tests::sample;
use crate::{har, store::Store};
use serde_json::{json, Value};
use std::fs;
use std::time::Duration;

#[test]
fn parse_help_filters_and_certificate_options() {
    let args = |line: &str| {
        line.split_whitespace()
            .map(OsString::from)
            .collect::<Vec<_>>()
    };
    for cmd in ["--help", "help", "ssl export -h", "convert --help"] {
        assert!(matches!(Command::parse(&args(cmd)), Ok(Command::Help)));
    }
    assert!(matches!(
        Command::parse(&args("convert a.har b.csv --filter grpc:true")),
        Ok(Command::Convert(_, _, "grpc:true"))
    ));
    assert!(matches!(
        Command::parse(&args("ssl export -")),
        Ok(Command::Certificate(None, true))
    ));
    assert!(matches!(
        Command::parse(&args("ssl export - CRT")),
        Ok(Command::Certificate(None, false))
    ));
    for cmd in [
        "wrong",
        "convert",
        "convert a.har b.json --filter status:abc",
        "convert a.har b.json --force",
        "ssl export x.p12",
        "ssl export - p12",
        "ssl export key.pem password",
    ] {
        assert!(Command::parse(&args(cmd)).is_err(), "{cmd}");
    }
}

#[test]
fn convert_offline_by_extension_and_reopen_with_original_ids() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = |name: &str| dir.path().join(name);
    let input = path("request.HAR");
    let archive = path("会话文件.TcpShow");
    let fixture = |method: &str, status: u16| {
        json!({
            "startedDateTime":"2026-02-14T01:02:03Z",
            "time":12.5,
            "request":{"method":method,"httpVersion":"HTTP/2","url":"https://api.test/orders?q=private",
                "bodySize":0,"headers":[{"name":"Authorization","value":"secret"}]},
            "response":{"status":status,"httpVersion":"h2","bodySize":4,"content":{"size":4,"text":"body"}}
        })
    };
    fs::write(
        &input,
        serde_json::to_vec(
            &json!({"log":{"version":"1.2","entries":[fixture("GET",200),fixture("POST",404)]}}),
        )?,
    )?;
    assert_eq!(convert(&input, &archive, "")?, (2, 2));
    let subset = path("only-post.tcpshow");
    assert_eq!(
        convert(&archive, &subset, "method:POST status:4xx")?,
        (1, 1)
    );
    let saved = Store::open_archive(&subset)?;
    assert_eq!(saved.filtered("")[0].id, 2);
    assert_eq!(
        saved.inspect(2, |s| s.resp_display.clone()).unwrap(),
        "body"
    );
    for suffix in ["har", "json", "csv"] {
        let out = path(&format!("summary.{suffix}"));
        assert_eq!(convert(&subset, &out, "")?, (1, 1));
        let data = fs::read_to_string(&out)?;
        for secret in ["private", "secret", "\"body\""] {
            assert!(!data.contains(secret));
        }
        assert!(data.contains("/orders"));
        assert!(convert(&archive, &out, "").is_err());
        assert_eq!(fs::read_to_string(&out)?, data);
        match suffix {
            "har" => assert_eq!(har::read(&out)?.filtered("status:404").len(), 1),
            "csv" => assert!(data.contains(
                "2,\"2026-02-14T01:02:03Z\",\"POST\",\"https\",\"api.test\",\"/orders\""
            )),
            "json" => {
                let json: Value = serde_json::from_str(&data)?;
                assert_eq!(json[0]["duration_ms"], 12.5);
                assert_eq!(json[0]["status"], 404);
                assert_eq!(json[0]["http_version"], "HTTP/2.0");
            }
            _ => unreachable!(),
        }
    }
    for target in ["empty.json", "empty.csv", "empty.har", "empty.tcpshow"] {
        let out = path(target);
        assert!(convert(&input, &out, "status:5xx").is_err());
        assert!(!out.exists());
    }
    let out = path("bad.out");
    assert!(convert(&input, &out, "").is_err());
    assert!(!out.exists());
    Ok(())
}

#[test]
fn export_handles_streams_unsafe_csv_cells_and_concurrent_eviction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::new();
    let mut tcp = sample("TCP", "ignored", "/foo?secret", "tcp://api.test:1234/");
    tcp.scheme = "tcp".into();
    tcp.duration = Some(Duration::from_secs(1));
    tcp.capture.tools = "SOCKS · client 127.0.0.1".into();
    let stream = store.begin(tcp).unwrap();
    let mut req = sample(
        "=1+1",
        "secret",
        "/foo?secret",
        "http://user:secret@api.test/foo,bar?secret",
    );
    req.error = "secret".into();
    let request = store.begin(req).unwrap();
    let csv = dir.path().join("out.csv");
    let json = dir.path().join("out.json");
    let ids = [request, 999, stream];
    assert_eq!(export::save(&store, &ids, &csv, export::Format::Csv)?, 2);
    let text = fs::read_to_string(&csv)?;
    assert!(text.contains("\"'=1+1\""));
    assert!(text.contains("\"/foo,bar\""));
    assert!(text.contains("\"api.test:1234\""));
    assert!(!text.contains("secret") && !text.contains("127.0.0.1"));
    assert_eq!(export::save(&store, &ids, &json, export::Format::Json)?, 2);
    let data: Value = serde_json::from_slice(&fs::read(&json)?)?;
    assert_eq!(data[0]["method"], "=1+1");
    assert_eq!(data[0]["state"], "failed");
    assert_eq!(data[1]["scheme"], "tcp");
    assert!(data[1]["http_version"].is_null());
    assert!(export::save_har(&store, &[stream], &csv).is_err());
    store.clear();
    assert!(export::save(&store, &ids, &csv, export::Format::Csv).is_err());
    assert_eq!(fs::read_to_string(csv)?, text);
    Ok(())
}

#[test]
fn never_overwrite_output_created_during_conversion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("raced.csv");
    assert!(create_new(&out, |tmp| {
        fs::write(tmp, b"new")?;
        fs::write(&out, b"existing")?;
        Ok(())
    })
    .is_err());
    assert_eq!(fs::read(out)?, b"existing");
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[test]
fn public_export_needs_no_private_key_and_does_not_copy_unrelated_pem() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let uninitialized = dir.path().join("absent");
    assert!(certificate(&uninitialized, None, true, Vec::new()).is_err());
    assert!(!uninitialized.exists());

    let ca = Ca::load_or_create_in(dir.path())?;
    let pubdir = dir.path().join("public");
    fs::create_dir(&pubdir)?;
    fs::write(
        pubdir.join("ca.pem"),
        format!(
            "{}\n-----BEGIN PRIVATE KEY-----\nYWJj\n-----END PRIVATE KEY-----\n",
            ca.cert_pem().unwrap()
        ),
    )?;
    let mut pem = Vec::new();
    certificate(&pubdir, None, true, &mut pem)?;
    assert!(!String::from_utf8_lossy(&pem).contains("PRIVATE KEY"));
    let der = rustls_pemfile::certs(&mut pem.as_slice()).next().unwrap()?;
    assert_eq!(der.as_ref(), ca.cert_der());
    let crt = dir.path().join("out.crt");
    certificate(&pubdir, Some(&crt), false, io::sink())?;
    assert_eq!(fs::read(&crt)?, ca.cert_der());
    assert!(certificate(&pubdir, Some(&crt), true, io::sink()).is_err());
    assert!(!pubdir.join("ca.key").exists());
    Ok(())
}

#[test]
fn local_validation_reports_locations_without_copying_document() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("测试.JSON");
    let args = [OsString::from("validate"), path.clone().into_os_string()];
    assert!(matches!(Command::parse(&args),Ok(Command::Validate(p)) if p==path));
    let mut buf = vec![];
    fs::write(&path, "\u{feff}{\r\n\"secret\":42\r\n}")?;
    crate::inspector::validate_file(&path, &mut buf)?;
    let report: Value = serde_json::from_slice(&buf)?;
    assert_eq!(report["errors"], 0);
    assert!(report["issues"].as_array().unwrap().is_empty());
    assert!(!String::from_utf8_lossy(&buf).contains("secret"));
    buf.clear();
    fs::write(&path, "{\r\"id\":}")?;
    assert!(crate::inspector::validate_file(&path, &mut buf).is_err());
    let report: Value = serde_json::from_slice(&buf)?;
    assert_eq!(report["errors"], 1);
    assert_eq!(report["issues"][0]["line"], 2);
    assert_eq!(report["issues"][0]["severity"], "error");
    assert!(crate::inspector::validate_file(dir.path(), Vec::new()).is_err());
    fs::write(&path, vec![b' '; crate::store::DISPLAY_CAP + 1])?;
    assert!(crate::inspector::validate_file(&path, Vec::new()).is_err());
    Ok(())
}
