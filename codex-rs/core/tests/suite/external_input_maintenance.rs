//! Maintenance checkpoints keep queued input unconsumed across a bound restart.
use anyhow::Result;
use codex_core::context::CanonicalBytePolicy;
use codex_protocol::external_input::HoldReason;
use codex_protocol::external_input::{Delivery, Envelope, Message, Source, SourceKind};
use codex_protocol::external_input_record::{
    MaintenanceInterruptPhase, MaintenanceTurnStatus, OrderedBatch,
};
use codex_protocol::external_input_status::ProcessingState;
use codex_protocol::external_input_status::{DeliveryState, Status};
use codex_protocol::protocol::EventMsg;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::{
    ev_assistant_message, ev_completed, ev_response_created, mount_response_sequence, sse,
    sse_response, start_mock_server,
};
use core_test_support::test_codex::{TestCodex, test_codex};
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use std::time::Duration;
use wiremock::MockServer;

const OP: &str = "11111111-1111-4111-8111-111111111111";
const REQUEST: &str = "22222222-2222-4222-8222-222222222222";
const OWNER: &str = "cutex-owner";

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
        .with_config(|config| {
            config
                .web_search_mode
                .set(codex_protocol::config_types::WebSearchMode::Disabled)
                .unwrap();
        })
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
        .with_config(|config| {
            config
                .web_search_mode
                .set(codex_protocol::config_types::WebSearchMode::Disabled)
                .unwrap();
        })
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

fn owner_input(text: &str) -> TurnInputRequest {
    TurnInputRequest::user_input(vec![UserInput::Text {
        text: text.into(),
        text_elements: Vec::new(),
    }])
}
fn continuation(test: &TestCodex) -> OrderedBatch {
    let mut input = envelope(
        test,
        "33333333-3333-4333-8333-333333333333",
        Delivery::AfterTurn,
    );
    input.message.source = Source {
        kind: SourceKind::Service,
        id: "cutex-maintenance".into(),
    };
    input.message.event_type = "cutex.maintenance.continue.v1".into();
    input.semantic_sha256 = input.digest();
    OrderedBatch {
        trigger_id: Some(input.message.id.clone()),
        messages: vec![input],
        notes_at_start: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_release_with_abandon_option_wakes_pending_input() -> Result<()> {
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    test.codex.maintenance_gate(OP, true).await?;
    let input = envelope(&test, "pending-on-owner-release", Delivery::AfterTurn);
    let mut publication = batch(vec![input.clone()], false);
    publication.trigger_id = Some(input.message.id.clone());
    test.codex.submit_external_input_batch(publication).await?;
    let mock = mount_response_sequence(
        &server,
        vec![sse_response(sse(vec![
            ev_response_created("clean-release"),
            ev_assistant_message("answer", "done"),
            ev_completed("clean-release"),
        ]))],
    )
    .await;
    assert_eq!(
        test.codex
            .maintenance_gate_with_recovery(OP, false, true)
            .await?,
        (false, true, None)
    );
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(mock.requests().len(), 1);
    assert!(
        mock.requests()[0]
            .body_json()
            .to_string()
            .contains(&input.message.text)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordered_carry_window_closes_at_release() -> Result<()> {
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    let before = envelope(&test, "before-hold", Delivery::Passive);
    let during = envelope(&test, "during-hold", Delivery::Passive);
    let after = envelope(&test, "after-release", Delivery::Passive);
    test.codex
        .submit_external_input_batch(batch(vec![before.clone()], false))
        .await?;
    test.codex.maintenance_gate(OP, true).await?;
    test.codex
        .submit_external_input_batch(batch(vec![during.clone()], false))
        .await?;
    test.codex.maintenance_gate(OP, false).await?;
    test.codex
        .submit_external_input_batch(batch(vec![after.clone()], false))
        .await?;
    let resumed = restart(&server, &test, 2).await?;
    assert_eq!(
        status(&resumed, &before).await.delivery_state,
        DeliveryState::Pending
    );
    assert_eq!(
        status(&resumed, &during).await.delivery_state,
        DeliveryState::Pending
    );
    assert_eq!(
        status(&resumed, &after).await.delivery_state,
        DeliveryState::Pending
    );
    assert_eq!(
        status(&resumed, &after).await.processing.reason,
        Some(HoldReason::ContextMissing)
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    let mock = mount_response_sequence(
        &server,
        vec![sse_response(sse(vec![
            ev_response_created("window"),
            ev_assistant_message("answer", "done"),
            ev_completed("window"),
        ]))],
    )
    .await;
    resumed
        .codex
        .start_or_steer_turn(owner_input("consume carried notes"))
        .await?;
    wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let input = requests[0].body_json().to_string();
    assert!(input.contains(&before.message.text));
    assert!(input.contains(&during.message.text));
    assert!(!input.contains(&after.message.text));
    assert_eq!(
        status(&resumed, &after).await.processing.reason,
        Some(HoldReason::ContextMissing)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_after_turn_and_maintenance_tail_survive_generation_changes_without_dispatch()
-> Result<()> {
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    assert_eq!(
        test.codex.maintenance_gate(OP, true).await?,
        (true, true, None)
    );
    let first = envelope(&test, "old-after-turn", Delivery::AfterTurn);
    let mut publication = batch(vec![first.clone()], false);
    publication.trigger_id = Some(first.message.id.clone());
    test.codex.submit_external_input_batch(publication).await?;
    let tail = continuation(&test);
    test.codex
        .submit_maintenance_continuation(OP, tail.clone())
        .await?;
    let mut duplicate = tail.clone();
    duplicate.messages[0].message.id = "44444444-4444-4444-8444-444444444444".into();
    duplicate.messages[0].semantic_sha256 = duplicate.messages[0].digest();
    duplicate.trigger_id = Some(duplicate.messages[0].message.id.clone());
    assert!(
        test.codex
            .submit_maintenance_continuation(OP, duplicate.clone())
            .await
            .is_err()
    );
    assert!(
        test.codex
            .submit_external_input_batch(tail.clone())
            .await
            .is_err()
    );
    test.codex
        .submit_maintenance_continuation(OP, tail.clone())
        .await?;
    assert!(server.received_requests().await.unwrap().is_empty());
    let resumed = restart(&server, &test, 2).await?;
    assert_eq!(
        resumed.session_configured.thread_id,
        test.session_configured.thread_id
    );
    assert_eq!(
        resumed.codex.maintenance_gate(OP, true).await?,
        (true, false, None)
    );
    for input in [&first, &tail.messages[0]] {
        assert_eq!(
            status(&resumed, input).await.delivery_state,
            DeliveryState::Pending
        );
    }
    let resumed = restart(&server, &resumed, 3).await?;
    assert!(
        resumed
            .codex
            .submit_maintenance_continuation(OP, duplicate)
            .await
            .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    let mock = mount_response_sequence(
        &server,
        vec![sse_response(sse(vec![
            ev_response_created("resume"),
            ev_assistant_message("answer", "done"),
            ev_completed("resume"),
        ]))],
    )
    .await;
    resumed.codex.maintenance_gate(OP, false).await?;
    wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let input = requests[0].body_json().to_string();
    assert!(
        input.find(&first.message.text).unwrap()
            < input.find(&tail.messages[0].message.text).unwrap()
    );
    for envelope in [&first, &tail.messages[0]] {
        assert_eq!(
            status(&resumed, envelope).await.delivery_state,
            DeliveryState::ContextPersisted
        );
    }
    assert_eq!(resumed.codex.maintenance_gate(OP, true).await?.0, false);
    let prior = status(&resumed, &tail.messages[0]).await;
    assert_eq!(
        resumed
            .codex
            .submit_maintenance_continuation(OP, tail.clone())
            .await?,
        vec![prior]
    );
    let resumed = restart(&server, &resumed, 4).await?;
    assert_eq!(
        resumed
            .codex
            .submit_maintenance_continuation(OP, tail.clone())
            .await?,
        vec![status(&resumed, &tail.messages[0]).await]
    );
    assert_eq!(mock.requests().len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_turn_interrupt_preserves_ordinary_steer_and_after_turn_for_same_thread_restart()
-> Result<()> {
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    let mock = mount_response_sequence(
        &server,
        vec![
            sse_response(sse(vec![
                ev_response_created("long"),
                ev_assistant_message("old-answer", "late"),
                ev_completed("long"),
            ]))
            .set_delay(Duration::from_secs(30)),
            sse_response(sse(vec![
                ev_response_created("resumed"),
                ev_assistant_message("new-answer", "done"),
                ev_completed("resumed"),
            ])),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(owner_input("start-long-turn"))
        .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while mock.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    test.codex
        .start_or_steer_turn(owner_input("accepted-steer-kept-once"))
        .await?;
    let queued = envelope(&test, "pending-after-turn", Delivery::AfterTurn);
    test.codex.submit_external_input(queued.clone()).await?;
    let (_, changed, turn) = test.codex.maintenance_gate(OP, true).await?;
    assert!(changed);
    let turn = turn.expect("active long turn");
    let receipt = test.codex.maintenance_interrupt(OP, REQUEST, &turn).await?;
    assert_eq!(receipt.phase, MaintenanceInterruptPhase::TerminalObserved);
    assert_eq!(
        receipt.turn_status,
        Some(MaintenanceTurnStatus::Interrupted)
    );
    assert!(receipt.was_halted);
    assert_eq!(
        test.codex.maintenance_interrupt(OP, REQUEST, &turn).await?,
        receipt
    );
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(
        status(&test, &queued).await.delivery_state,
        DeliveryState::Pending
    );
    let resumed = restart(&server, &test, 2).await?;
    assert_eq!(
        resumed.session_configured.thread_id,
        test.session_configured.thread_id
    );
    assert_eq!(
        resumed
            .codex
            .maintenance_interrupt(OP, REQUEST, &turn)
            .await?,
        receipt
    );
    assert_eq!(mock.requests().len(), 1);
    resumed.codex.maintenance_gate(OP, false).await?;
    wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let body = requests[1].body_json().to_string();
    assert_eq!(body.matches("accepted-steer-kept-once").count(), 1);
    assert!(body.contains(&queued.message.text));
    assert_eq!(
        status(&resumed, &queued).await.delivery_state,
        DeliveryState::ContextPersisted
    );
    assert_eq!(
        resumed
            .codex
            .maintenance_interrupt(OP, REQUEST, &turn)
            .await?,
        receipt
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_exclusive_maintenance_restart_preserves_passive_pending_and_steer_without_retry()
-> Result<()> {
    let server = start_mock_server().await;
    let test = bound_thread(&server).await?;
    let early_note = envelope(&test, "passive-before-exclusive", Delivery::Passive);
    test.codex.submit_external_input(early_note.clone()).await?;
    let mock = mount_response_sequence(
        &server,
        vec![
            sse_response(sse(vec![
                ev_response_created("exclusive-long"),
                ev_completed("exclusive-long"),
            ]))
            .set_delay(Duration::from_secs(30)),
            sse_response(sse(vec![
                ev_response_created("resumed-exclusive"),
                ev_assistant_message("new-answer", "done"),
                ev_completed("resumed-exclusive"),
            ])),
        ],
    )
    .await;
    let trigger = envelope(&test, "exclusive-delegation", Delivery::AfterTurn);
    let (_, admitted_turn) = test
        .codex
        .submit_external_input_exclusive(trigger.clone())
        .await?
        .expect("exclusive starts immediately");
    tokio::time::timeout(Duration::from_secs(10), async {
        while mock.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let original_trigger = status(&test, &trigger).await;
    let original_note = status(&test, &early_note).await;
    assert_eq!(
        original_trigger.delivery_state,
        DeliveryState::ContextPersisted
    );
    assert_eq!(original_trigger.processing.state, ProcessingState::Claimed);
    assert_eq!(
        original_note.delivery_state,
        DeliveryState::ContextPersisted
    );
    assert!(
        mock.requests()[0]
            .body_json()
            .to_string()
            .contains(&early_note.message.text)
    );
    let late_note = envelope(&test, "passive-during-exclusive", Delivery::Passive);
    let queued = envelope(&test, "after-exclusive", Delivery::AfterTurn);
    test.codex.submit_external_input(late_note.clone()).await?;
    test.codex.submit_external_input(queued.clone()).await?;
    test.codex
        .start_or_steer_turn(owner_input("exclusive-steer-kept-once"))
        .await?;
    let (_, changed, active) = test.codex.maintenance_gate(OP, true).await?;
    assert!(changed);
    assert_eq!(active, admitted_turn);
    let turn = active.unwrap();
    let receipt = test.codex.maintenance_interrupt(OP, REQUEST, &turn).await?;
    assert_eq!(receipt.phase, MaintenanceInterruptPhase::TerminalObserved);
    assert_eq!(
        receipt.turn_status,
        Some(MaintenanceTurnStatus::Interrupted)
    );
    let interrupted = status(&test, &trigger).await;
    assert_eq!(interrupted.receipt, original_trigger.receipt);
    assert_eq!(interrupted.processing.state, ProcessingState::Held);
    assert_eq!(
        interrupted.processing.reason,
        Some(HoldReason::RequestUncertain)
    );
    for value in [&late_note, &queued] {
        assert_eq!(
            status(&test, value).await.delivery_state,
            DeliveryState::Pending
        );
    }
    let tail = continuation(&test);
    test.codex
        .submit_maintenance_continuation(OP, tail.clone())
        .await?;
    let resumed = restart(&server, &test, 2).await?;
    assert_eq!(
        resumed.session_configured.thread_id,
        test.session_configured.thread_id
    );
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(status(&resumed, &trigger).await, interrupted);
    assert_eq!(
        status(&resumed, &early_note).await.receipt,
        original_note.receipt
    );
    for value in [&late_note, &queued, &tail.messages[0]] {
        assert_eq!(
            status(&resumed, value).await.delivery_state,
            DeliveryState::Pending
        );
    }
    resumed.codex.maintenance_gate(OP, false).await?;
    wait_for_event(&resumed.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let body = requests[1].body_json().to_string();
    for text in [
        &early_note.message.text,
        &late_note.message.text,
        &trigger.message.text,
        &queued.message.text,
        &tail.messages[0].message.text,
    ] {
        assert_eq!(body.matches(text.as_str()).count(), 1, "{text}");
    }
    assert_eq!(body.matches("exclusive-steer-kept-once").count(), 1);
    assert_eq!(status(&resumed, &trigger).await, interrupted);
    assert_eq!(
        status(&resumed, &early_note).await.receipt,
        original_note.receipt
    );
    for value in [&late_note, &queued, &tail.messages[0]] {
        assert_eq!(
            status(&resumed, value).await.delivery_state,
            DeliveryState::ContextPersisted
        );
    }
    Ok(())
}
