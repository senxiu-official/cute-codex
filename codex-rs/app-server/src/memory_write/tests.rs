use super::*;
use serde_json::json;

fn request(directory: Value) -> JSONRPCRequest {
    JSONRPCRequest {
        method: "initialize".into(),
        id: RequestId::Integer(1),
        params: Some(
            json!({"capabilities":{"cutexMemoryWriteV1":{"directory":directory}, "experimentalApi":true}}),
        ),
        trace: None,
    }
}

#[test]
fn only_absolute_negotiated_directory_is_accepted() {
    let mut init = request(json!(std::env::temp_dir()));
    assert!(!take_capability(&mut init).unwrap().pause_on_rewind);
    assert_eq!(
        init.params,
        Some(json!({"capabilities":{"experimentalApi":true}}))
    );
    assert!(take_capability(&mut request(json!("relative"))).is_none());
    assert!(take_capability(&mut request(Value::Null)).is_none());
    let mut negotiated = request(json!(std::env::temp_dir()));
    negotiated.params.as_mut().unwrap()["capabilities"]["cutexMemoryWriteV1"]["pauseOnRewind"] =
        json!(true);
    assert!(take_capability(&mut negotiated).unwrap().pause_on_rewind);
    let mut other = request(json!(std::env::temp_dir()));
    other.method = "turn/start".into();
    assert!(take_capability(&mut other).is_none());
    assert!(
        MemoryConnection::default()
            .for_turn(CancellationToken::new())
            .is_none()
    );
}

fn connection() -> (
    MemoryConnection,
    mpsc::Sender<QueuedOutgoingMessage>,
    mpsc::Receiver<QueuedOutgoingMessage>,
) {
    let (tx, rx) = mpsc::channel(4);
    let mut connection = MemoryConnection::default();
    connection.set_writer(&tx);
    assert!(connection.activate(&Capability {
        directory: PathUri::from_host_native_path(std::env::temp_dir()).unwrap(),
        pause_on_rewind: true,
    }));
    (connection, tx, rx)
}

#[tokio::test]
async fn private_request_accepts_only_owning_connection_and_never_replays() {
    let (owner, _tx, mut rx) = connection();
    let (control, _tx2, mut other) = connection();
    let peer = owner.peer.get().unwrap();
    let request = peer.request("cutex/memory/write/begin", json!({"callId":"call"}));
    tokio::pin!(request);
    let message = tokio::select! {
        queued = rx.recv() => queued.unwrap().message,
        _ = &mut request => panic!("premature response"),
    };
    let wire = serde_json::to_value(&message).unwrap();
    let OutgoingMessage::MemoryWrite(rpc) = message else {
        panic!("public request")
    };
    assert_eq!(
        wire,
        json!({"id":rpc.id,"method":"cutex/memory/write/begin","params":{"callId":"call"}})
    );
    assert!(other.try_recv().is_err());
    assert!(control.receive(&rpc.id, Some(&json!("wrong peer"))));
    assert_eq!(peer.pending.lock().unwrap().len(), 1);
    assert!(owner.receive(&rpc.id, Some(&json!("owner"))));
    assert_eq!(request.await, Some(json!("owner")));
    assert!(owner.receive(&rpc.id, None));
    assert!(!owner.receive(&RequestId::Integer(1), None));
    assert!(peer.pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn timeout_and_cancellation_release_waiters() {
    let (owner, _tx, mut rx) = connection();
    let peer = owner.peer.get().unwrap();
    {
        let request = peer.request("cutex/memory/write/begin", Value::Null);
        tokio::pin!(request);
        tokio::select! {
            _ = rx.recv() => (),
            _ = &mut request => panic!("premature response"),
        }
        assert_eq!(peer.pending.lock().unwrap().len(), 1);
    }
    assert!(peer.pending.lock().unwrap().is_empty());
    assert!(
        peer.request("cutex/memory/write/finish", Value::Null)
            .await
            .is_none()
    );
    assert!(peer.pending.lock().unwrap().is_empty());
}
