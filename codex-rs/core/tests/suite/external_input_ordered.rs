//! Ordered admission, capacity and durable recovery through real bound threads.
use anyhow::Result;
use codex_core::context::CanonicalBytePolicy;
use codex_protocol::external_input::Delivery;
use codex_protocol::external_input::Envelope;
use codex_protocol::external_input::Message;
use codex_protocol::external_input::Source;
use codex_protocol::external_input::SourceKind;
use codex_protocol::external_input_record::OrderedBatch;
use codex_protocol::external_input_status::DeliveryState;
use codex_protocol::external_input_status::ProcessingState;
use codex_protocol::external_input_status::Status;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_once;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use wiremock::MockServer;

const OWNER: &str = "cutex-owner";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_replay_window_expires_old_batches_without_readmission_before_and_after_restart()
-> Result<()> {
    use codex_protocol::protocol::EventMsg;
    use codex_protocol::turn_input::TurnInputRequest;
    use codex_protocol::user_input::UserInput;
    use core_test_support::wait_for_event;
    async fn verify(test: &TestCodex, publications: &[OrderedBatch]) -> Result<()> {
        let oldest = &publications[0];
        let old_status = status(test, &oldest.messages[0]).await;
        assert_eq!(old_status.delivery_state, DeliveryState::ContextPersisted);
        let error = test
            .codex
            .submit_external_input_batch(oldest.clone())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("overlaps existing admission"));
        assert_eq!(status(test, &oldest.messages[0]).await, old_status);
        let latest = publications.last().unwrap();
        let expected = vec![
            status(test, &latest.messages[0]).await,
            status(test, &latest.messages[1]).await,
        ];
        assert_eq!(
            test.codex
                .submit_external_input_batch(latest.clone())
                .await?,
            expected
        );
        let mut changed = latest.clone();
        changed.notes_at_start = true;
        assert!(
            test.codex
                .submit_external_input_batch(changed)
                .await
                .is_err()
        );
        let mut changed = latest.clone();
        changed.messages.reverse();
        assert!(
            test.codex
                .submit_external_input_batch(changed)
                .await
                .is_err()
        );
        assert_eq!(
            test.codex.external_input_batch_capacity(OWNER, 1).await?.0,
            99
        );
        Ok(())
    }
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    // Published contract: keep the last 64 committed batches, independently of IDs.
    let mut publications: Vec<_> = (0..66)
        .map(|i| {
            batch(
                vec![envelope(
                    &test,
                    &format!("replay-window-{i}"),
                    Delivery::Passive,
                )],
                false,
            )
        })
        .collect();
    publications.last_mut().unwrap().messages.push(envelope(
        &test,
        "replay-window-last-member",
        Delivery::Passive,
    ));
    for publication in &publications {
        test.codex
            .submit_external_input_batch(publication.clone())
            .await?;
    }
    let mock = mount_response_once(
        &server,
        sse_response(sse(vec![
            ev_response_created("window"),
            ev_assistant_message("answer", "done"),
            ev_completed("window"),
        ])),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "consume notes".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    verify(&test, &publications).await?;
    let resumed = restart(&server, &test, 1).await?;
    verify(&resumed, &publications).await?;
    assert_eq!(mock.requests().len(), 1);
    Ok(())
}

/// Restarts a fresh thread with the trusted launch binding, as cutex does.
async fn bound_thread(server: &MockServer) -> Result<TestCodex> {
    bound_thread_with_policy(server, CanonicalBytePolicy::default()).await
}

async fn bound_thread_with_policy(
    server: &MockServer,
    policy: CanonicalBytePolicy,
) -> Result<TestCodex> {
    let initial = test_codex().build(server).await?;
    initial.codex.ensure_rollout_materialized().await;
    initial.codex.flush_rollout().await?;
    let thread = initial.session_configured.thread_id.to_string();
    test_codex()
        .with_thread_manager(move |manager| {
            manager.with_external_input_generation(OWNER.to_string(), thread, policy, 1)
        })
        .restart(server, &initial)
        .await
}

fn envelope(test: &TestCodex, id: &str, delivery: Delivery) -> Envelope {
    let mut envelope = Envelope {
        version: 1,
        owner_id: OWNER.to_string(),
        thread_id: test.session_configured.thread_id.to_string(),
        runtime_generation: 1,
        message: Message {
            images: None,
            id: id.to_string(),
            source: Source {
                kind: SourceKind::Agent,
                id: "requester".to_string(),
            },
            event_type: "ASK".to_string(),
            delivery,
            text: format!("payload-{id}"),
        },
        semantic_sha256: String::new(),
        view: None,
    };
    envelope.semantic_sha256 = envelope.digest();
    envelope
}

fn batch(messages: Vec<Envelope>, notes_at_start: bool) -> OrderedBatch {
    OrderedBatch {
        messages,
        trigger_id: None,
        notes_at_start,
    }
}

async fn status(test: &TestCodex, e: &Envelope) -> Status {
    test.codex
        .external_input_status(OWNER, &e.message.id, &e.semantic_sha256)
        .await
        .unwrap()
}

async fn restart(server: &MockServer, test: &TestCodex, generation: u64) -> Result<TestCodex> {
    test.codex.flush_rollout().await?;
    let thread = test.session_configured.thread_id.to_string();
    test_codex()
        .with_thread_manager(move |manager| {
            manager.with_external_input_generation(
                OWNER.into(),
                thread,
                CanonicalBytePolicy::default(),
                generation,
            )
        })
        .restart(server, test)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_is_atomic_and_exact_replay_does_not_spend_capacity() -> Result<()> {
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    let a = envelope(&test, "a", Delivery::Passive);
    let b = envelope(&test, "b", Delivery::Passive);
    let publication = batch(vec![a.clone(), b.clone()], true);
    let accepted = test
        .codex
        .submit_external_input_batch(publication.clone())
        .await?;
    assert!(
        accepted
            .iter()
            .all(|s| s.delivery_state == DeliveryState::Pending && s.receipt.is_none())
    );
    let capacity = test.codex.external_input_batch_capacity(OWNER, 1).await?;
    assert_eq!(capacity.0, 97);
    assert_eq!(
        test.codex.submit_external_input_batch(publication).await?,
        accepted
    );
    assert_eq!(
        test.codex.external_input_batch_capacity(OWNER, 1).await?,
        capacity
    );
    assert!(
        test.codex
            .submit_external_input_batch(batch(vec![b, a.clone()], true))
            .await
            .is_err()
    );
    let fresh = envelope(&test, "fresh", Delivery::Passive);
    assert!(
        test.codex
            .submit_external_input_batch(batch(vec![fresh.clone(), a], true))
            .await
            .is_err()
    );
    assert_eq!(
        status(&test, &fresh).await.delivery_state,
        DeliveryState::Unknown
    );
    assert_eq!(
        test.codex.external_input_batch_capacity(OWNER, 1).await?,
        capacity
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "passive admission must not wake the model"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_is_shared_across_publications_and_recovered_on_same_generation() -> Result<()> {
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    for (start, end) in [(0, 50), (50, 99)] {
        let messages = (start..end)
            .map(|i| envelope(&test, &format!("m-{i}"), Delivery::Passive))
            .collect();
        test.codex
            .submit_external_input_batch(batch(messages, true))
            .await?;
    }
    assert_eq!(
        test.codex.external_input_batch_capacity(OWNER, 1).await?.0,
        0
    );
    let overflow = envelope(&test, "overflow", Delivery::Passive);
    assert!(
        test.codex
            .submit_external_input_batch(batch(vec![overflow.clone()], true))
            .await
            .is_err()
    );
    assert_eq!(
        status(&test, &overflow).await.delivery_state,
        DeliveryState::Unknown
    );
    let resumed = restart(&server, &test, 1).await?;
    assert_eq!(
        resumed
            .codex
            .external_input_batch_capacity(OWNER, 1)
            .await?
            .0,
        0
    );
    let old = envelope(&resumed, "m-0", Delivery::Passive);
    assert_eq!(
        status(&resumed, &old).await.delivery_state,
        DeliveryState::Pending
    );
    let next = restart(&server, &resumed, 2).await?;
    assert_eq!(
        next.codex.external_input_batch_capacity(OWNER, 2).await?,
        (99, 1048576)
    );
    let held = status(&next, &old).await;
    assert_eq!(held.delivery_state, DeliveryState::Pending);
    assert_eq!(held.processing.state, ProcessingState::Held);
    assert!(held.receipt.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_start_preserves_acceptance_and_member_order_with_individual_receipts() -> Result<()>
{
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    // Deliberately reverse lexical IDs: recovery must follow acceptance order.
    let note = envelope(&test, "z-older-note", Delivery::Passive);
    let result = envelope(&test, "a-result", Delivery::Passive);
    let later = envelope(&test, "b-later-note", Delivery::Passive);
    test.codex
        .submit_external_input_batch(batch(vec![note.clone()], true))
        .await?;
    test.codex
        .submit_external_input_batch(batch(vec![result.clone(), later.clone()], true))
        .await?;
    let resumed = restart(&server, &test, 1).await?;
    let mock = mount_response_once(
        &server,
        sse_response(sse(vec![
            ev_response_created("ordered"),
            ev_assistant_message("answer", "done"),
            ev_completed("ordered"),
        ])),
    )
    .await;
    resumed.submit_text_turn("read the queued context").await?;
    let request = mock.requests()[0].body_json().to_string();
    let positions = [&note, &result, &later].map(|e| {
        request
            .find(&e.message.text)
            .expect("canonical input in model context")
    });
    assert!(positions[0] < positions[1] && positions[1] < positions[2]);
    let mut receipts = Vec::new();
    for e in [&note, &result, &later] {
        let delivered = status(&resumed, e).await;
        assert_eq!(delivered.delivery_state, DeliveryState::ContextPersisted);
        receipts.push(delivered.receipt.unwrap());
    }
    assert_eq!(receipts[0].turn_id, receipts[2].turn_id);
    assert_eq!(receipts[0].ordinal + 1, receipts[1].ordinal);
    assert_eq!(receipts[1].ordinal + 1, receipts[2].ordinal);
    assert_eq!(
        resumed
            .codex
            .external_input_batch_capacity(OWNER, 1)
            .await?,
        (99, 1048576)
    );
    let next = restart(&server, &resumed, 2).await?;
    for (e, receipt) in [&note, &result, &later].into_iter().zip(receipts) {
        assert_eq!(status(&next, e).await.receipt, Some(receipt));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_batch_starts_one_turn_after_earlier_notes_in_supplied_order() -> Result<()> {
    use codex_protocol::protocol::EventMsg;
    use core_test_support::wait_for_event;
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    let note = envelope(&test, "old-startup", Delivery::Passive);
    test.codex
        .submit_external_input_batch(batch(vec![note.clone()], true))
        .await?;
    let companion = envelope(&test, "first-companion", Delivery::Passive);
    let trigger = envelope(&test, "active-trigger", Delivery::AfterTurn);
    let tail = envelope(&test, "last-companion", Delivery::Passive);
    let publication = OrderedBatch {
        messages: vec![companion.clone(), trigger.clone(), tail.clone()],
        trigger_id: Some(trigger.message.id.clone()),
        notes_at_start: false,
    };
    let mock = mount_response_once(
        &server,
        sse_response(sse(vec![
            ev_response_created("active"),
            ev_assistant_message("active-answer", "done"),
            ev_completed("active"),
        ])),
    )
    .await;
    test.codex
        .submit_external_input_batch(publication.clone())
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let request = mock.requests()[0].body_json().to_string();
    let mut previous = None;
    for e in [&note, &companion, &trigger, &tail] {
        let position = request
            .find(&e.message.text)
            .expect("ordered context member");
        if let Some(previous) = previous {
            assert!(previous < position);
        }
        previous = Some(position);
        assert_eq!(
            status(&test, e).await.delivery_state,
            DeliveryState::ContextPersisted
        );
    }
    let replay = test.codex.submit_external_input_batch(publication).await?;
    assert!(replay.iter().all(|s| s.receipt.is_some()));
    assert_eq!(mock.requests().len(), 1);
    assert!(
        test.codex
            .external_input_batch_capacity(OWNER, 2)
            .await
            .is_err()
    );
    assert!(
        test.codex
            .external_input_batch_capacity("wrong-owner", 1)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_batch_joins_the_next_tool_gap_in_supplied_order() -> Result<()> {
    use codex_protocol::protocol::EventMsg;
    use codex_protocol::turn_input::TurnInputRequest;
    use codex_protocol::user_input::UserInput;
    use core_test_support::responses::{ev_function_call, mount_response_sequence};
    use core_test_support::wait_for_event;
    use std::time::Duration;
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    let mock = mount_response_sequence(
        &server,
        vec![
            sse_response(sse(vec![
                ev_response_created("gap-first"),
                ev_function_call("gap-call", "test_tool", "{}"),
                ev_completed("gap-first"),
            ]))
            .set_delay(Duration::from_secs(1)),
            sse_response(sse(vec![
                ev_response_created("gap-second"),
                ev_assistant_message("gap-answer", "done"),
                ev_completed("gap-second"),
            ])),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "use a tool".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        while mock.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let first = envelope(&test, "gap-note-before", Delivery::Passive);
    let trigger = envelope(&test, "gap-result", Delivery::Soon);
    let last = envelope(&test, "gap-note-after", Delivery::Passive);
    let publication = OrderedBatch {
        messages: vec![first.clone(), trigger.clone(), last.clone()],
        trigger_id: Some(trigger.message.id.clone()),
        notes_at_start: false,
    };
    test.codex.submit_external_input_batch(publication).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let before = requests[0].body_json().to_string();
    let after = requests[1].body_json().to_string();
    let mut previous = None;
    for e in [&first, &trigger, &last] {
        assert!(!before.contains(&e.message.text));
        let position = after.find(&e.message.text).expect("member at tool gap");
        if let Some(previous) = previous {
            assert!(previous < position);
        }
        previous = Some(position);
        assert_eq!(
            status(&test, e).await.delivery_state,
            DeliveryState::ContextPersisted
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_capacity_is_aggregate_and_refusal_leaves_no_partial_admission() -> Result<()> {
    let server = start_mock_server().await;
    let test = bound_thread_with_policy(&server, CanonicalBytePolicy::Off).await?;
    let messages = |start: usize, end: usize| {
        (start..end)
            .map(|i| {
                let mut e = envelope(&test, &format!("large-{i}"), Delivery::Passive);
                e.message.text = "x".repeat(20000);
                e.semantic_sha256 = e.digest();
                e
            })
            .collect::<Vec<_>>()
    };
    let first = batch(messages(0, 40), true);
    test.codex
        .submit_external_input_batch(first.clone())
        .await?;
    let capacity = test.codex.external_input_batch_capacity(OWNER, 1).await?;
    assert_eq!(capacity.0, 59);
    assert!(capacity.1 < 400000);
    let second = batch(messages(40, 60), true);
    assert!(
        second.validate().is_ok(),
        "second request alone fits the wire budget"
    );
    let refused = test
        .codex
        .submit_external_input_batch(second.clone())
        .await
        .unwrap_err();
    assert!(
        refused
            .downcast_ref::<codex_core::ExternalInputPassiveCapacity>()
            .is_some()
    );
    for e in &second.messages {
        assert_eq!(
            status(&test, e).await.delivery_state,
            DeliveryState::Unknown
        );
    }
    assert_eq!(
        test.codex.external_input_batch_capacity(OWNER, 1).await?,
        capacity
    );
    test.codex.submit_external_input_batch(first).await?;
    assert_eq!(
        test.codex.external_input_batch_capacity(OWNER, 1).await?,
        capacity
    );
    Ok(())
}
