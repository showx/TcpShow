use super::*;
use http::{HeaderMap, Method};

fn message(url: &str) -> Message {
    Message {
        method: Method::POST,
        uri: url.parse().unwrap(),
        status: None,
        headers: HeaderMap::new(),
        body: Some("Hello hello hello".into()),
    }
}

fn operation(target: Target, mode: Mode, key: &str, find: &str, value: &str) -> Rewrite {
    Rewrite {
        target,
        mode,
        key: key.into(),
        find: find.into(),
        value: value.into(),
        request: target != Target::Status,
        response: target == Target::Status,
        ..Default::default()
    }
}

fn apply(mut rule: Rewrite, msg: &mut Message) -> bool {
    rule.prepare().unwrap();
    rule.apply(msg).unwrap()
}

#[test]
fn only_enabled_operations_run_at_the_requested_stage() {
    let mut rule = operation(Target::Body, Mode::Set, "", "", "body");
    assert!(rule.applies(false));
    assert!(!rule.applies(true));
    rule.response = true;
    assert!(rule.applies(true));
    rule.enabled = false;
    assert!(!rule.applies(false) && !rule.applies(true));
    rule.request = false;
    rule.response = false;
    assert!(rule.prepare().is_err());
    rule.request = true;
    rule.target = Target::Status;
    assert!(rule.prepare().is_err());
    rule.response = true;
    rule.target = Target::Path;
    assert!(rule.prepare().is_err());
}

#[test]
fn header_operations_handle_repetitions_case_and_noops() {
    let mut msg = message("https://dev/");
    let header = |mode, find, value| operation(Target::Header, mode, "X-Check", find, value);
    assert!(apply(header(Mode::Add, "", "One"), &mut msg));
    assert!(apply(header(Mode::Add, "", "one two"), &mut msg));
    assert!(apply(header(Mode::Replace, "ONE", "OK"), &mut msg));
    let values: Vec<_> = msg.headers.get_all("x-check").iter().collect();
    assert_eq!(values, ["OK", "OK two"]);
    assert!(!apply(header(Mode::Replace, "missing", "x"), &mut msg));
    assert!(apply(header(Mode::Set, "", "new"), &mut msg));
    assert_eq!(msg.headers.len(), 1);
    assert_eq!(msg.headers["x-check"], "new");
    assert!(apply(header(Mode::Remove, "", ""), &mut msg));
    assert!(!apply(header(Mode::Remove, "", ""), &mut msg));
    assert!(msg.headers.is_empty());
}

#[test]
fn rejects_reserved_headers_and_invalid_field_values() {
    for key in [
        "",
        "bad name",
        "Host",
        "Connection",
        "Transfer-Encoding",
        "CONTENT-LENGTH",
        "Content-Encoding",
        "Content-Range",
        "Proxy-Authorization",
    ] {
        assert!(
            operation(Target::Header, Mode::Set, key, "", "x")
                .prepare()
                .is_err(),
            "{key}"
        );
    }
    assert!(
        operation(Target::Header, Mode::Add, "X-Test", "", "v\r\nBad: x")
            .prepare()
            .is_err()
    );
    assert!(operation(Target::Query, Mode::Set, " ", "", "")
        .prepare()
        .is_err());
}

#[test]
fn query_changes_only_the_named_parameters_and_preserves_wire_bytes() {
    let mut msg = message("https://dev/path?raw=%2f%FF&Tag=a%20b&%74ag=A+b&flag&tail=");
    let query = |mode, find, value| operation(Target::Query, mode, "tag", find, value);
    assert!(apply(query(Mode::Replace, "a b", "x&y"), &mut msg));
    assert_eq!(
        msg.uri.query(),
        Some("raw=%2f%FF&Tag=x%26y&%74ag=x%26y&flag&tail=")
    );
    assert!(apply(query(Mode::Add, "", "a+b c"), &mut msg));
    assert!(msg.uri.query().unwrap().ends_with("&tag=a%2Bb+c"));
    assert!(apply(query(Mode::Set, "", "一"), &mut msg));
    assert_eq!(msg.uri.query(), Some("raw=%2f%FF&tag=%E4%B8%80&flag&tail="));
    assert!(apply(query(Mode::Remove, "", ""), &mut msg));
    assert_eq!(msg.uri.query(), Some("raw=%2f%FF&flag&tail="));
}

#[test]
fn adds_first_and_removes_last_parameter_cleanly() {
    for original in ["https://dev/p", "https://dev/p?"] {
        let mut msg = message(original);
        assert!(apply(
            operation(Target::Query, Mode::Add, "q", "", "a"),
            &mut msg
        ));
        assert_eq!(msg.uri.to_string(), "https://dev/p?q=a");
        assert!(apply(
            operation(Target::Query, Mode::Remove, "q", "", ""),
            &mut msg
        ));
        assert_eq!(msg.uri.to_string(), "https://dev/p");
    }
}

#[test]
fn path_and_full_url_are_distinct_and_malformed_replacements_are_atomic() {
    let mut msg = message("https://dev/V1/v1/users?id=/v1");
    assert!(apply(
        operation(Target::Path, Mode::Replace, "", "/v1", "/v2"),
        &mut msg
    ));
    assert_eq!(msg.uri.to_string(), "https://dev/V1/v2/users?id=/v1");
    assert!(apply(
        operation(Target::Url, Mode::Set, "", "", "http://test:8888/a?q=v"),
        &mut msg
    ));
    assert_eq!(msg.uri.to_string(), "http://test:8888/a?q=v");
    for (target, find, value) in [
        (Target::Path, "/a", "/a?b"),
        (Target::Url, "http://test", "ftp://invalid"),
    ] {
        let before = msg.uri.clone();
        let mut rule = operation(target, Mode::Replace, "", find, value);
        rule.prepare().unwrap();
        assert!(rule.apply(&mut msg).is_err());
        assert_eq!(msg.uri, before);
    }
}

#[test]
fn validates_paths_and_absolute_destinations_before_enabling() {
    for value in [
        "ftp://dev/",
        "/relative",
        "https://u@dev/",
        "http://test:0",
        "http://a/#fragment",
    ] {
        assert!(
            operation(Target::Url, Mode::Set, "", "", value)
                .prepare()
                .is_err(),
            "{value}"
        );
    }
    for value in ["relative", "/a#part", "/a?x", "/has space"] {
        assert!(
            operation(Target::Path, Mode::Set, "", "", value)
                .prepare()
                .is_err(),
            "{value}"
        );
    }
}

#[test]
fn body_replacement_supports_first_all_regex_and_literal_dollars() {
    let mut msg = message("http://test/");
    let mut literal = operation(Target::Body, Mode::Replace, "", "hello", "$1");
    literal.all = false;
    assert!(apply(literal, &mut msg));
    assert_eq!(msg.body.as_ref().unwrap(), "Hello $1 hello");
    let mut regex = operation(Target::Body, Mode::Replace, "", "([Hh])ello", "${1}i");
    regex.regex = true;
    assert!(apply(regex, &mut msg));
    assert_eq!(msg.body.as_ref().unwrap(), "Hi $1 hi");
}

#[test]
fn refuses_uneditable_and_oversized_changes_without_damaging_original() {
    let mut msg = message("http://test/");
    let mut rule = operation(
        Target::Body,
        Mode::Replace,
        "",
        "hello",
        &"a".repeat(DISPLAY_CAP / 2 + 1),
    );
    // Reject oversized input on import, then exercise the independent expanded
    // result limit using a valid replacement repeated many times.
    assert!(rule.prepare().is_err());
    rule.value = "a".repeat(65536);
    rule.prepare().unwrap();
    let original = "hello".repeat(DISPLAY_CAP / rule.value.len() + 1);
    msg.body = Some(original.clone().into());
    assert!(rule.apply(&mut msg).is_err());
    assert_eq!(msg.body.as_ref().unwrap(), &original);
    msg.body = Some(vec![0xff].into());
    assert!(rule.apply(&mut msg).is_err());
    msg.body = None;
    assert!(rule.apply(&mut msg).is_err());
    assert!(operation(Target::Body, Mode::Remove, "", "", "")
        .prepare()
        .is_err());
    rule.find = "(".into();
    rule.regex = true;
    assert!(rule.prepare().is_err());
}

#[test]
fn response_status_requires_final_http_code() {
    let mut msg = message("https://test/");
    msg.status = Some(StatusCode::OK);
    assert!(apply(
        operation(Target::Status, Mode::Set, "", "", "404"),
        &mut msg
    ));
    assert_eq!(msg.status, Some(StatusCode::NOT_FOUND));
    let mut invalid = operation(Target::Status, Mode::Replace, "", "404", "101");
    invalid.prepare().unwrap();
    assert!(invalid.apply(&mut msg).is_err());
    assert_eq!(msg.status, Some(StatusCode::NOT_FOUND));
    for code in ["0", "101", "199", "600", "bad"] {
        assert!(operation(Target::Status, Mode::Set, "", "", code)
            .prepare()
            .is_err());
    }
}
