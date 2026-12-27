use super::*;
use tokio::task::JoinHandle;

pub(super) async fn enqueue(broker: &Broker, session: u64, outbound: bool) -> JoinHandle<Decision> {
    let before = broker.len();
    let ws = broker.clone();
    let task =
        tokio::spawn(async move { ws.pause(session, outbound, 1, b"old".to_vec(), true).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while broker.len() == before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("message should have paused");
    task
}

#[tokio::test]
async fn decisions_are_isolated_by_session_and_direction_and_close_releases_waiters() {
    let broker = Broker::default();
    let (first, _, _) = broker.register(1, "ws://first/".into());
    let (_second, _, _) = broker.register(2, "ws://second/".into());
    broker.set_enabled(1, true, true);
    assert!(broker.enabled(1, true));
    assert!(!broker.enabled(1, false));
    assert!(!broker.enabled(2, true));
    assert_eq!(
        broker.pause(2, true, 1, vec![1], false).await,
        Decision::Pass
    );
    broker.set_enabled(1, false, true);
    broker.set_enabled(2, false, true);
    let outgoing = enqueue(&broker, 1, true).await;
    let incoming = enqueue(&broker, 1, false).await;
    let separate = enqueue(&broker, 2, false).await;
    broker.set_enabled(1, false, false);
    assert_eq!(incoming.await.unwrap(), Decision::Pass);
    assert_eq!(broker.len(), 2);
    drop(first);
    assert_eq!(outgoing.await.unwrap(), Decision::Pass);
    let (id, payload) = broker.next_pending().unwrap();
    assert_eq!(payload, b"old");
    broker.resolve(id, Decision::Replace(b"new".to_vec()));
    assert_eq!(separate.await.unwrap(), Decision::Replace(b"new".to_vec()));
    assert_eq!(broker.len(), 0);
}

#[tokio::test]
async fn cancellation_timeout_and_unsupported_messages_do_not_leave_stale_drafts() {
    let broker = Broker::default();
    let (_guard, _, _) = broker.register(1, "wss://local/".into());
    broker.set_enabled(1, true, true);
    for (opcode, payload) in [
        (9, vec![0]),
        (0, vec![9]),
        (1, vec![255]),
        (2, vec![0; EDIT_LIMIT + 1]),
    ] {
        assert_eq!(
            broker.pause(1, true, opcode, payload, false).await,
            Decision::Pass
        );
    }
    assert_eq!(
        broker
            .pause_for(1, true, 1, vec![], false, Duration::from_millis(1))
            .await,
        Decision::Pass
    );
    assert_eq!(broker.len(), 0);
    let task = enqueue(&broker, 1, true).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(broker.len(), 0);
    for bytes in [vec![255], b"old".to_vec(), vec![b'x'; EDIT_LIMIT + 1]] {
        let task = enqueue(&broker, 1, true).await;
        broker.resolve(broker.next_pending().unwrap().0, Decision::Replace(bytes));
        assert_eq!(task.await.unwrap(), Decision::Pass);
    }
}

#[tokio::test]
async fn full_queue_passes_new_messages_and_clear_preserves_the_tunnel() {
    let broker = Broker::default();
    let (_guard, mut server, mut client) = broker.register(1, "ws://local/".into());
    broker.set_enabled(1, true, true);
    let mut paused = vec![];
    for _ in 0..MAX_WAITING {
        paused.push(enqueue(&broker, 1, true).await);
    }
    assert_eq!(
        broker.pause(1, true, 1, vec![], false).await,
        Decision::Pass
    );
    broker.clear();
    for task in paused {
        assert_eq!(task.await.unwrap(), Decision::Pass);
    }
    assert!(broker.controls(1).is_none());
    assert!(broker.inject(1, true, 1, vec![]).is_err());
    for rx in [&mut client, &mut server] {
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}

#[tokio::test]
async fn injected_writes_are_bounded_and_acknowledged_in_each_direction() {
    let broker = Broker::default();
    let (guard, mut server, mut client) = broker.register(7, "wss://here/".into());
    assert!(broker.inject(99, true, 1, vec![]).is_err());
    assert!(broker.inject(7, true, 9, vec![]).is_err());
    assert!(broker.inject(7, true, 1, vec![255]).is_err());
    assert!(broker
        .inject(7, false, 2, vec![255; EDIT_LIMIT + 1])
        .is_err());
    let sent = broker
        .inject(7, true, 1, "文本".as_bytes().to_vec())
        .unwrap();
    let received = broker.inject(7, false, 2, vec![255]).unwrap();
    let text = server.try_recv().unwrap();
    let binary = client.try_recv().unwrap();
    assert_eq!(text.opcode, 1);
    assert_eq!(text.payload, "文本".as_bytes());
    assert_eq!(binary.opcode, 2);
    assert_eq!(binary.payload, [255]);
    text.reply.send(Ok(())).unwrap();
    binary.reply.send(Err("closed".into())).unwrap();
    assert_eq!(sent.await.unwrap(), Ok(()));
    assert_eq!(received.await.unwrap(), Err("closed".into()));
    for _ in 0..SEND_QUEUE {
        drop(broker.inject(7, true, 1, vec![]).unwrap());
    }
    assert!(broker.inject(7, true, 1, vec![]).is_err());
    drop(client);
    assert!(broker.inject(7, false, 1, vec![]).is_err());
    drop(guard);
    assert!(broker.controls(7).is_none());
}
