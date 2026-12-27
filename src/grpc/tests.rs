use std::io::Write;

use super::*;

fn stream(codec: &str, encoding: &str) -> Stream {
    Stream {
        data: Vec::new(),
        http_encoding: String::new(),
        transport: Transport::Native,
        warning: None,
        trailers: Vec::new(),
        encoding: encoding.into(),
        codec: codec.into(),
        truncated: false,
        done: true,
    }
}

#[test]
fn native_media_types_only() {
    let mut headers = HeaderMap::new();
    assert!(!is_grpc(&headers));
    for (value, expected) in [
        ("application/grpc", true),
        ("APPLICATION/gRPC+Proto ; charset=utf-8", true),
        ("application/grpc+json", true),
        ("application/grpc+custom-1", true),
        ("application/grpc+", false),
        ("application/grpc+bad type", false),
        ("application/grpc-web+proto", false),
        ("application/grpc-web-text", false),
        ("text/application/grpc", false),
    ] {
        headers.insert(http::header::CONTENT_TYPE, value.parse().unwrap());
        assert_eq!(is_grpc(&headers), expected, "{value}");
    }
}

#[test]
fn fragmented_envelopes_append_without_duplicating_or_trusting_sizes() {
    let data = [
        0, 0, 0, 0, 2, 8, 42, 0, 0, 0, 0, 0, 1, 0, 0, 0, 3, 1, 2, 3, 0, 255, 255, 255, 255,
    ];
    let mut index = Index::default();
    for end in 0..=data.len() {
        let bytes = &data[..end];
        index.update(bytes);
        index.update(bytes);
        assert_eq!(
            index.len(),
            [7, 12, 20].into_iter().filter(|&n| n <= end).count()
        );
        assert_eq!(
            index.partial(bytes).is_none(),
            matches!(end, 0 | 7 | 12 | 20)
        );
    }
    assert!(index.partial(&data).unwrap().contains("0/4294967295"));
    assert_eq!(index.message(&data, 0).payload, [8, 42]);
    assert!(index.message(&data, 1).payload.is_empty());
    assert_eq!(index.message(&data, 2).payload, [1, 2, 3]);
    assert_eq!(index.message(&data, 2).flag, 1);
}

#[test]
fn protobuf_preserves_wire_types_repetition_groups_and_nested_fields() {
    let data = [
        8, 0xac, 2, 8, 4, 18, 2, 8, 42, 26, 3, b'a', b'b', b'c', 37, 1, 2, 3, 4, 41, 1, 2, 3, 4, 5,
        6, 7, 8, 51, 8, 1, 52, 58, 3, 0xff, 0, 0x80,
    ];
    let (text, warning) = protobuf::describe(&data).unwrap();
    assert!(warning.is_none(), "{text}");
    for part in [
        "#1  varint  300",
        "#1  varint  4",
        "可能是子消息\n  #1  varint  42",
        "\"abc\"",
        "#4  fixed32  0x04030201",
        "#5  fixed64  0x0807060504030201",
        "#6  group\n  #1  varint  1",
        "ff 00 80",
    ] {
        assert!(text.contains(part), "{part} in {text}");
    }
    assert_eq!(protobuf::describe(&[]).unwrap().0, "空消息");
}

#[test]
fn malformed_tags_lengths_and_overflows_fall_back_to_hex() {
    let stream = stream("proto", "");
    for bad in [
        &[0][..],
        &[8, 128],
        &[12],
        &[11, 20],
        &[11],
        &[14],
        &[9, 0],
        &[13, 0],
        &[18, 128, 1, 2],
        &[8, 255, 255, 255, 255, 255, 255, 255, 255, 255, 2],
        &[128, 128, 128, 128, 16, 1],
    ] {
        let preview = stream.decode(&Message {
            flag: 0,
            payload: bad,
        });
        assert!(
            preview.warning.is_some() && preview.text.starts_with("[binary]"),
            "{bad:?}"
        );
    }
    let mut nested = vec![8, 42];
    for _ in 0..32 {
        nested = [vec![10, nested.len() as u8], nested].concat();
    }
    assert!(protobuf::describe(&nested).unwrap().1.is_some());
    let fields = [8, 1].repeat(100_000);
    let (text, warning) = protobuf::describe(&fields).unwrap();
    assert!(warning.is_some() && text.lines().count() <= 1024);
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn compression_is_per_envelope_and_limits_expansion() {
    let plain = br#"{"a":1}"#;
    let json = stream("json", "GZip");
    for (flag, data) in [(0, plain.to_vec()), (1, gzip(plain))] {
        let preview = json.decode(&Message {
            flag,
            payload: &data,
        });
        assert!(preview.warning.is_none() && preview.text.contains("\"a\": 1"));
    }
    let mut deflate = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    deflate.write_all(&[8, 42]).unwrap();
    let preview = stream("proto", "deflate").decode(&Message {
        flag: 1,
        payload: &deflate.finish().unwrap(),
    });
    assert!(preview.text.contains("42"));
    let oversized = gzip(&vec![b' '; DISPLAY_CAP + 1]);
    let rejected = json.decode(&Message {
        flag: 1,
        payload: &oversized,
    });
    assert!(rejected.warning.unwrap().contains("2 MiB"));
    for (flag, codec, encoding) in [
        (2, "json", "gzip"),
        (1, "json", ""),
        (1, "json", "gzip"),
        (1, "json", "unsupported"),
        (0, "custom", ""),
    ] {
        let preview = stream(codec, encoding).decode(&Message {
            flag,
            payload: plain,
        });
        assert!(preview.warning.is_some() && preview.text.starts_with("[binary]"));
    }
}

fn envelope(flag: u8, payload: &[u8]) -> Vec<u8> {
    [&[flag][..], &(payload.len() as u32).to_be_bytes(), payload].concat()
}

#[test]
fn grpc_web_is_distinct_from_native_and_supports_mixed_content_types() {
    let mut headers = HeaderMap::new();
    for (mime, valid) in [
        ("application/grpc-web", true),
        ("application/grpc-web-text", true),
        ("application/grpc-web+proto; charset=UTF-8", true),
        ("APPLICATION/GRPC-WEB-TEXT+JSON", true),
        ("application/grpc-web+", false),
        ("application/grpc-web-invalid", false),
        ("text/application/grpc-web-text+proto", false),
        ("application/grpc+proto", false),
    ] {
        headers.insert(http::header::CONTENT_TYPE, mime.parse().unwrap());
        assert_eq!(is_web(&headers), valid, "{mime}");
        assert_eq!(is_web_content_type(mime), valid, "{mime}");
        assert!(!(is_web(&headers) && is_grpc(&headers)));
    }
}

#[test]
fn grpc_web_text_accepts_padding_anywhere_and_does_not_count_a_trailer_as_data() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let mut rpc = crate::store::tests::sample(
        "POST",
        "demo.test",
        "/demo.Catalog/Read",
        "https://demo.test/demo.Catalog/Read",
    );
    rpc.req_headers = vec![("Content-Type".into(), "application/grpc-web+proto".into())];
    rpc.req_body = envelope(0, &[8, 42]);
    rpc.resp_headers = vec![
        (
            "content-type".into(),
            "application/grpc-web-text+json".into(),
        ),
        ("grpc-encoding".into(), "gzip".into()),
    ];
    rpc.status = 200;
    let msgs = [envelope(0, b"{}"), envelope(1, &gzip(br#"{"ok":true}"#))].concat();
    let response = [
        msgs.clone(),
        envelope(
            0x80,
            b"grpc-status: 7\r\ngrpc-message: access%20denied\r\nx-meta: one\r\nx-meta: two\r\n",
        ),
    ]
    .concat();
    let wire = response
        .chunks(5)
        .map(|b| STANDARD.encode(b))
        .collect::<Vec<_>>()
        .join("\r\n");
    let trailers = web_trailers(&rpc.resp_headers, wire.as_bytes());
    assert_eq!(trailers.len(), 4);
    assert_eq!(trailers[2].1, "one");
    assert_eq!(trailers[3].1, "two");
    rpc.capture.grpc = Some(Box::new(Capture::default()));
    let mut idx = Index::default();
    for i in 0..=wire.len() {
        let capture = rpc.capture.grpc.as_mut().unwrap();
        capture.response = wire.as_bytes()[..i].to_vec();
        let mut exchange = Exchange::new(&rpc);
        exchange.unpack_web();
        let reply = &exchange.streams[1];
        idx.update(&reply.data);
        assert!(idx.len() <= 2);
        assert!(reply.warning.is_none());
        assert!(msgs.starts_with(&reply.data));
    }
    assert_eq!(idx.len(), 2);
    rpc.capture.grpc.as_mut().unwrap().trailers = trailers;
    rpc.capture.response_size_known = true;
    let store = crate::store::Store::new();
    let id = store.begin(rpc).unwrap();
    assert_eq!(
        store
            .filtered("grpc:true grpcweb:true grpcstatus:7 error:true")
            .len(),
        1
    );
    let detail = store.detail(id).unwrap();
    assert!(detail.meta.contains("gRPC-Web") && !detail.editable);
    let exchange = detail.grpc.unwrap();
    assert_eq!(exchange.status, Some(7));
    assert_eq!(exchange.message, "access denied");
    assert_eq!(exchange.streams[0].data, envelope(0, &[8, 42]));
    let res = &exchange.streams[1];
    assert_eq!(res.trailers.len(), 4);
    assert_eq!(res.transport_label(), Some("Web · Base64"));
    assert!(res
        .decode(&idx.message(&res.data, 1))
        .text
        .contains("\"ok\": true"));
}

#[test]
fn grpc_web_checks_trailer_boundaries_compression_and_validation() {
    let headers = vec![
        ("Content-Type".into(), "application/grpc-web".into()),
        ("grpc-encoding".into(), "gzip".into()),
    ];
    let trailer = envelope(0x81, &gzip(b"grpc-status: 0"));
    assert_eq!(web_trailers(&headers, &trailer)[0].1, "0");
    let mut compressed = headers.clone();
    compressed.push(("Content-Encoding".into(), "gzip".into()));
    assert_eq!(web_trailers(&compressed, &gzip(&trailer))[0].1, "0");
    let valid = envelope(0x80, b"grpc-status: 0");
    for invalid in [
        envelope(0, &valid),
        envelope(0x82, b"grpc-status: 0"),
        envelope(0x80, b"grpc-status: 0\ninvalid"),
        envelope(0x80, b"invalid"),
        envelope(0x81, b"not gzip"),
        valid[..valid.len() - 1].to_vec(),
        [valid.clone(), envelope(0, b"")].concat(),
        envelope(0x80, &[0; 128 * 1024 + 1]),
    ] {
        assert!(web_trailers(&headers, &invalid).is_empty());
    }
    let mut body = stream("proto", "");
    body.transport = Transport::Text;
    body.data = b"AAAAAAIIKg==@@@!".to_vec();
    let mut rpc = Exchange {
        edited: [0, 0],
        path: "/demo.Catalog/Read".into(),
        streams: [stream("proto", ""), body],
        status: None,
        invalid_status: false,
        message: String::new(),
    };
    rpc.unpack_web();
    assert!(rpc.streams[1].warning.is_some());
    assert_eq!(rpc.streams[1].data, envelope(0, &[8, 42]));
}
