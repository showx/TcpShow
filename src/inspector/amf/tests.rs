use super::*;
use crate::store::{tests::sample, RawResponse, Store};
use decoder::parse;
use flate2::{write::GzEncoder, Compression};
use std::io::Write;

fn packet() -> Vec<u8> {
    // Version 3. One AMF0 header, an AMF0 array containing AMF3, then a second message.
    let mut bytes = b"\0\x03\0\x01\0\x04Test\x01\0\0\0\x02\x01\x01\0\x02".to_vec();
    bytes.extend(b"\0\x04echo\0\x02/1\xff\xff\xff\xff");
    bytes.extend([10, 0, 0, 0, 1, 17, 10, 11, 1, 5, b'i', b'd', 4, 42, 1]);
    bytes.extend(b"\0\x0b/1/onResult\0\0\0\0\0\x03\x11\x04\x07");
    bytes
}

#[test]
fn packet_supports_mixed_messages_and_rejects_truncation() {
    let bytes = packet();
    let tree = parse(&bytes, Mode::Auto, None).unwrap();
    assert!(tree.title.contains("AMF3 封包 · 1 个消息头 · 2 条消息"));
    let text = tree.text();
    for term in [
        "mustUnderstand=true",
        "echo",
        "Integer 42",
        "/1/onResult",
        "Integer 7",
    ] {
        assert!(text.contains(term), "{text}");
    }
    for end in 0..bytes.len() {
        assert!(parse(&bytes[..end], Mode::Packet, None).is_err());
    }
    let mut bad = bytes.clone();
    bad[14] = 1; // header value declared one byte too short
    assert!(parse(&bad, Mode::Packet, None).is_err());
    // Index 0 ('id') is valid in the first message, but not in the second one.
    let mut second = bytes;
    second.truncate(second.len() - 2);
    second.extend([6, 0]);
    assert!(parse(&second, Mode::Packet, None).is_err());
}

#[test]
fn typed_amf0_values_cycles_and_dates() {
    let data = b"\x10\0\x04User\0\x04name\x02\0\x03Bob\0\x04self\x07\0\0\0\0\x09";
    let tree = parse(data, Mode::Auto, None).unwrap();
    assert!(tree.text().contains("User"));
    assert!(tree.text().contains("Bob"));
    assert!(tree.text().contains("引用 AMF0 #0"));
    let dates = [11, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff];
    assert!(parse(&dates, Mode::Amf0, None)
        .unwrap()
        .text()
        .contains("1970-01-01T00:00:00Z"));
    let ecma = b"\x08\0\0\0\x02\0\x01a\x01\x01\0\x01b\x05\0\0\x09";
    let tree = parse(ecma, Mode::Amf0, None).unwrap();
    assert!(tree.text().contains("Boolean true"));
    assert!(tree.text().contains("null"));
}

#[test]
fn amf3_reuses_string_traits_and_object_references_without_recursing() {
    // [User{name:'Joe'}, same traits & string, self-reference, -1]
    let bytes = b"\x09\x09\x01\x0a\x13\x09User\x09name\x06\x07Joe\x0a\x01\x06\x04\x09\x00\x04\xff\xff\xff\xff";
    let tree = parse(bytes, Mode::Amf3, None).unwrap();
    assert_eq!(tree.text().matches("Joe").count(), 2);
    assert_eq!(tree.text().matches("User").count(), 2);
    assert!(tree.text().contains("引用 AMF3 #0"));
    assert!(tree.text().contains("Integer -1"));
}

#[test]
fn arrays_vectors_dictionary_byte_array_and_external_wrapper() {
    let data =
        b"\x09\x07\x07key\x06\x03v\x0d\x03\x01\xff\xff\xff\xff\x0c\x05\x01\xff\x11\x03\x00\x03\x01";
    let mut valid = data.to_vec();
    valid.insert(9, 1); // end of associative members
    let tree = parse(&valid, Mode::Amf3, None).unwrap();
    let text = tree.text();
    for term in [
        "Vector<int>",
        "-1",
        "ByteArray[2]",
        "01, FF",
        "Dictionary[1]",
        "weakKeys=false",
        "key",
    ] {
        assert!(text.contains(term), "{text}");
    }
    let wrapped = b"\x0a\x07\x43flex.messaging.io.ArrayCollection\x09\x03\x01\x04\x7f";
    assert!(parse(wrapped, Mode::Amf3, None)
        .unwrap()
        .text()
        .contains("Integer 127"));
    assert!(parse(b"\x0a\x07\x07xyz", Mode::Amf3, None).is_err());
}

#[test]
fn invalid_lengths_references_depth_and_large_output_are_bounded() {
    for data in [
        &[6, 0][..],
        &[9, 0],
        &[10, 1],
        &[12, 255, 255, 255, 255],
        &[10, 255, 255, 255, 255],
    ] {
        assert!(parse(data, Mode::Amf3, None).is_err());
    }
    let mut deeply_nested = [9u8, 3, 1].repeat(60);
    deeply_nested.push(1);
    assert!(parse(&deeply_nested, Mode::Amf3, None).is_err());
    assert!(parse(&[1; 8193], Mode::Amf3, None).is_err());
    let mut repeated = vec![6, 0xa0, 1]; // one 2 KiB string
    repeated.extend([b'a'; 2048]);
    repeated.extend([6, 0].repeat(600));
    assert!(parse(&repeated, Mode::Amf3, None).is_err());
    let mut multibyte = vec![6, 0xa0, 3];
    multibyte.extend([b'b'; 2046]);
    multibyte.extend("你".as_bytes());
    assert!(parse(&multibyte, Mode::Amf3, None).unwrap().shortened);
}

#[test]
fn filtering_reveals_parents_and_clearing_restores_collapsed_rows() {
    let tree = parse(&packet(), Mode::Packet, None).unwrap();
    let collapsed = vec![true; tree.rows.len()];
    let hits = visible_rows(&tree, &collapsed, "integer 42");
    assert_eq!(hits.len(), 4);
    assert!(tree.rows[hits[0]].text.contains("echo"));
    assert_eq!(visible_rows(&tree, &collapsed, "").len(), 3);
    assert!(visible_rows(&tree, &collapsed, "absent").is_empty());
}

#[test]
fn viewer_uses_mime_hint_and_keeps_request_and_decoded_response_separate() {
    assert!(supports(
        "HTTP/1.1 200 OK\r\ncontent-type: Application/X-AMF; charset=utf-8"
    ));
    assert!(!supports(
        "HTTP/1.1 200 OK\nContent-Type: application/octet-stream"
    ));
    let store = Store::new();
    let mut session = sample("POST", "local.test", "/amf", "http://local.test/amf");
    session.req_headers = vec![
        ("Content-Type".into(), "application/x-amf".into()),
        ("Content-Encoding".into(), "gzip".into()),
    ];
    session.resp_headers = vec![
        ("Content-Type".into(), "application/x-amf3".into()),
        ("Content-Encoding".into(), "gzip".into()),
    ];
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&packet()).unwrap();
    session.req_body = encoder.finish().unwrap();
    session.capture.raw_response = Some(RawResponse {
        bytes: vec![3],
        har_decoded: true,
    });
    let id = store.begin(session).unwrap();
    let detail = store.detail(id).unwrap();
    let mut viewer = Viewer::default();
    let ctx = egui::Context::default();
    for (tab, expected) in [
        (Tab::Request, "Integer 42"),
        (Tab::Response, "Boolean true"),
        (Tab::Request, "Integer 7"),
    ] {
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| viewer.show(ui, &detail, tab));
        });
        assert!(viewer
            .content
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .text()
            .contains(expected));
    }
}

#[test]
fn flex_alias_flags_and_payloads_stay_aligned() {
    let mut bytes = b"\x0a\x07\x07DSC".to_vec();
    bytes.extend([0x85, 2, 3, 6, 5, b'i', b'n', 12, 5, 0x17, 0x3a]); // body, destination, messageIdBytes
    bytes.extend([1, 6, 3, b'k']); // correlationId
    bytes.extend([1, 4, 7]); // operation
    let tree = parse(&bytes, Mode::Amf3, None).unwrap();
    let text = tree.text();
    for term in [
        "body: Boolean true",
        "destination: String \"in\"",
        "messageIdBytes: ByteArray[2]",
        "correlationId: String \"k\"",
        "operation: Integer 7",
    ] {
        assert!(text.contains(term), "{text}");
    }
    for (alias, groups) in [("DSK", 3), ("DSA", 2)] {
        let mut data = vec![10, 7, 7];
        data.extend(alias.as_bytes());
        data.extend(vec![0; groups]);
        assert!(parse(&data, Mode::Amf3, None).is_ok());
    }
}
