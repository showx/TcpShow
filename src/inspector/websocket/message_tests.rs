use super::*;
use crate::store::{tests::sample, Store};
use egui::{vec2, CentralPanel, Context, Pos2, RawInput, Rect};
use messages::collect;

fn part(seq: u64, opcode: u8, fin: bool, text: &str) -> WebSocketFrame {
    WebSocketFrame {
        elapsed_ms: seq,
        outbound: false,
        opcode,
        fin,
        len: text.len() as u64,
        hex: false,
        compressed: false,
        modified: false,
        injected: false,
        truncated: false,
        data_sequence: Some(seq),
        preview: text.into(),
    }
}
fn binary(seq: u64, opcode: u8, fin: bool, bytes: &str) -> WebSocketFrame {
    WebSocketFrame {
        hex: true,
        len: bytes.split_ascii_whitespace().count() as u64,
        ..part(seq, opcode, fin, bytes)
    }
}

#[test]
fn joins_by_direction_across_control_frames_and_utf8_boundaries() {
    let mut log = WebSocketLog::default();
    let outgoing = |mut f: WebSocketFrame| {
        f.outbound = true;
        f
    };
    log.push(binary(1, 1, false, "e4 bd"));
    log.push(outgoing(binary(5, 2, false, "01 ff 04")));
    log.push(part(0, 9, true, "ping"));
    log.push(outgoing(part(0, 10, true, "pong")));
    log.push(binary(2, 0, false, "a0 f0 9f"));
    log.push(outgoing(binary(6, 0, true, "00 80")));
    log.push(binary(3, 0, true, "99 82"));
    let rows = collect(&log);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].numbers, [2, 6]);
    assert_eq!(&*rows[0].frame.preview, "01 ff 04 00 80");
    assert!(rows[0].frame.hex && rows[0].frame.outbound);
    assert_eq!(rows[0].decoded, 5);
    assert_eq!(rows[1].numbers, [1, 5, 7]);
    assert_eq!(&*rows[1].frame.preview, "你🙂");
    assert!(!rows[1].frame.hex && !rows[1].frame.outbound);
    assert!(rows.iter().all(|r| r.warning.is_none() && r.frame.fin));
}

#[test]
fn gaps_and_evictions_never_invent_complete_messages() {
    let mut log = WebSocketLog::default();
    log.push(part(1, 1, false, "start"));
    log.push(part(3, 0, true, "end"));
    let rows = collect(&log);
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|m| m.frame.truncated && m.warning.is_some()));
    assert!(!rows[0].frame.fin);
    assert_eq!(rows[1].frame.opcode, 0);
    log.push(part(4, 1, false, "waiting"));
    assert!(!collect(&log)[2].frame.fin);
    log.push(part(5, 1, true, "new"));
    assert!(collect(&log)[2].warning.is_some());
    assert_eq!(&*collect(&log)[3].frame.preview, "new");
    let mut log = WebSocketLog::default();
    log.push(part(1, 1, false, "prefix"));
    for n in 2..514 {
        log.push(part(n, 0, n == 513, "x"));
    }
    let rows = collect(&log);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].warning.unwrap().contains("起始"));
    assert_eq!(rows[0].first(), 2);
    assert_eq!(rows[0].last(), 513);
}

#[test]
fn clipped_invalid_or_mixed_previews_are_not_replayable() {
    let mut log = WebSocketLog::default();
    log.push(part(1, 1, false, "abc"));
    log.push(WebSocketFrame {
        truncated: true,
        len: 8192,
        ..part(2, 0, false, "prefix")
    });
    log.push(part(3, 0, true, "tail"));
    log.push(binary(4, 1, true, "ff ff"));
    log.push(binary(5, 2, true, "fg"));
    log.push(WebSocketFrame {
        compressed: true,
        ..part(6, 1, false, "hello")
    });
    log.push(part(7, 0, true, "not compressed"));
    let messages = collect(&log);
    assert_eq!(messages.len(), 5);
    assert_eq!(&*messages[0].frame.preview, "abcprefix");
    assert_eq!(messages[0].frame.len, 8199);
    assert!(messages[1].frame.hex);
    assert_eq!(messages[2].decoded, 0);
    assert!(messages.iter().all(|m| m.frame.truncated));
}

#[test]
fn archived_messages_keep_decoded_bytes_and_warn_about_legacy_gaps() {
    let mut log = WebSocketLog::default();
    for (n, s) in ["web", "socket"].iter().enumerate() {
        let frame = WebSocketFrame {
            compressed: true,
            len: 1,
            ..part(n as u64 + 1, if n == 0 { 1 } else { 0 }, n == 1, s)
        };
        log.push(frame);
    }
    for (n, s) in ["old", "file"].iter().enumerate() {
        let mut frame =
            serde_json::to_value(part(n as u64 + 1, if n == 0 { 1 } else { 0 }, n == 1, s))
                .unwrap();
        frame.as_object_mut().unwrap().remove("data_sequence");
        log.push(serde_json::from_value(frame).unwrap());
    }
    let mut session = sample("GET", "local.test", "/ws", "http://local.test/ws");
    session.capture.websocket = Some(Box::new(log));
    session.status = 101;
    let store = Store::new();
    let id = store.begin(session).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.tcpshow");
    store.save_archive(&[id], &path).unwrap();
    let saved = Store::open_archive(&path)
        .unwrap()
        .detail(id)
        .unwrap()
        .websocket
        .unwrap();
    let messages = collect(&saved);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].frame.len, 2);
    assert_eq!(messages[0].decoded, 9);
    assert_eq!(&*messages[0].frame.preview, "websocket");
    assert!(messages[0].warning.is_none());
    assert_eq!(&*messages[1].frame.preview, "oldfile");
    assert!(messages[1].warning.unwrap().contains("旧记录"));
}

#[test]
fn joined_search_and_replay_require_an_intact_live_message() {
    let mut view = Viewer::default();
    view.bind(Some(5));
    view.merged = true;
    let mut log = WebSocketLog::default();
    let broker = Broker::default();
    let (_guard, _tx, _rx) = broker.register(5, "ws://here/".into());
    let ctx = Context::default();
    let render = |view: &mut Viewer, log: &WebSocketLog, live: bool| {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(330., 510.))),
            ..Default::default()
        };
        let shapes = ctx
            .run(input, |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    let width = ui.available_width();
                    view.show(ui, log, live.then_some(&broker));
                    assert!(ui.min_size().x <= width + 1.);
                });
            })
            .shapes;
        shapes.iter().any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().starts_with("编辑并重发")))
    };
    log.push(part(1, 1, false, "hel"));
    assert!(!render(&mut view, &log, true));
    log.push(part(2, 0, true, "lo"));
    log.push(part(3, 1, true, "next"));
    view.search = "ell".into();
    assert!(render(&mut view, &log, true));
    assert_eq!(view.selected, Some(1));
    assert!(!render(&mut view, &log, false));
    view.search.clear();
    for i in 0..17 {
        log.push(part(
            4 + i,
            if i == 0 { 1 } else { 0 },
            i == 16,
            &"x".repeat(4096),
        ));
    }
    assert!(!render(&mut view, &log, true));
    assert_eq!(view.selected, Some(4));
}
