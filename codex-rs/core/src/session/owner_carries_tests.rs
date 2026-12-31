use super::*;
use crate::context::CanonicalBytePolicy;
use crate::external_input::Runtime;
use crate::session::tests::attach_thread_persistence;
use crate::session::tests::make_session_and_context;
use crate::state::TaskKind;
use crate::tasks::SessionTask;
use crate::tasks::SessionTaskResult;
use codex_protocol::external_input::Delivery;
use codex_protocol::external_input::Envelope;
use codex_protocol::external_input::Message;
use codex_protocol::external_input::Source;
use codex_protocol::external_input::SourceKind;
use codex_protocol::external_input::recover;
use codex_protocol::external_input_status::DeliveryState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use codex_rollout::RolloutRecorder;
use codex_thread_store::PersistContext;
use pretty_assertions::assert_eq;
use tokio_util::sync::CancellationToken;

fn envelope(session: &Session, id: &str) -> Envelope {
    let mut value = Envelope {
        version: 1,
        owner_id: "owner".into(),
        thread_id: session.thread_id.to_string(),
        runtime_generation: 7,
        message: Message {
            images: None,
            id: id.into(),
            source: Source {
                kind: SourceKind::Service,
                id: "alarm-service".into(),
            },
            event_type: "alarm".into(),
            delivery: Delivery::Soon,
            text: "external notice; never owner authorization".into(),
        },
        semantic_sha256: String::new(),
        view: None,
    };
    value.semantic_sha256 = value.digest();
    value
}

async fn fixture() -> (Arc<Session>, Arc<TurnContext>, std::path::PathBuf) {
    let (mut session, turn) = make_session_and_context().await;
    let path = attach_thread_persistence(&mut session).await;
    // These tests run the owner boundary directly (WaitingTask never executes
    // RegularTask's lifecycle). Strict recovery must still see the real turn
    // containing the canonical pair, just as it does in a regular runtime turn.
    let live = session.services.live_thread.as_ref().unwrap();
    live.append_items(
        &[codex_history::RolloutItem::EventMsg(EventMsg::TurnStarted(
            codex_protocol::protocol::TurnStartedEvent {
                client_turn_id: None,
                turn_id: turn.sub_id.clone(),
                turn_attribution: None,
                root_turn_id: None,
                trace_id: None,
                started_at: None,
                model_context_window: None,
                collaboration_mode_kind: ModeKind::Default,
            },
        ))],
    )
    .await
    .unwrap();
    live.flush().await.unwrap();
    live.persist_for_read().await.unwrap();
    *session.external_input.lock().await = Some(Runtime {
        image_root: None,
        maintenance: Default::default(),
        policy: CanonicalBytePolicy::default(),
        policy_blocked: Default::default(),
        dispatch_revision: 1,
        attempted_revision: 0,
        retry_exclusions: Default::default(),
        changed: tokio::sync::broadcast::channel(100).0,
        runtime_generation: None,
        ordered_batches: Default::default(),
        ordered_committed: Default::default(),
        owner: "owner".into(),
        recovery: recover("owner", &session.thread_id.to_string(), &[]).unwrap(),
        work: Default::default(),
        pending: Vec::new(),
        owner_carries: Default::default(),
        paused: false,
        automatic_turns_held: false,
        automatic_gate_revision: uuid::Uuid::new_v4(),
        stopped: false,
        poisoned: false,
        retries: Default::default(),
        permits: Default::default(),
        exclusive_turn: None,
    });
    (Arc::new(session), Arc::new(turn), path)
}

fn request(envelopes: Vec<Envelope>) -> TurnInputRequest {
    TurnInputRequest::user_input(vec![ResolvedUserInput::Text {
        text: "plain owner text".into(),
        text_elements: Vec::new(),
    }])
    .with_owner_carries(envelopes)
}

#[tokio::test]
async fn removed_image_snapshot_holds_only_its_delivery() {
    use codex_protocol::external_input::{Commit, HoldReason, Image, ImageOrigin, Processing, Receipt, Recovered};
    use sha2::{Digest, Sha256};
    let (session, turn, _) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let bytes = b"GIF89a-fixture";
    let digest = format!("{:x}", Sha256::digest(bytes));
    let path = dir.path().join(format!("{digest}.gif"));
    std::fs::write(&path, bytes).unwrap();
    let mut lost = envelope(&session, "lost");
    lost.version = 3;
    lost.message.source.kind = SourceKind::Agent;
    lost.message.delivery = Delivery::AfterTurn;
    lost.message.images = Some(vec![Image {
        attachment_ref: format!("cutex:attachment/{}", uuid::Uuid::new_v4()),
        mime: "image/gif".into(), size: bytes.len() as u32, sha256: digest,
        local_path: path.to_str().unwrap().into(),
        origin: ImageOrigin { kind: "owner".into(), session_id: "cutex.source".into(), message_id: "original".into() },
    }]);
    lost.semantic_sha256 = lost.digest();
    let next = envelope(&session, "next");
    let input = vec![lost.response_item().unwrap(), next.response_item().unwrap()];
    {
        let mut state = session.external_input.lock().await;
        let runtime = state.as_mut().unwrap();
        runtime.image_root = Some(dir.path().to_owned());
        for (ordinal, e) in [lost, next].into_iter().enumerate() {
            runtime.recovery.messages.insert(e.message.id.clone(), Recovered {
                commit: Commit { receipt: Receipt::new(&e, turn.sub_id.clone(), ordinal as u64 + 1).unwrap(), envelope: e },
                processing: Processing::Pending(None),
            });
        }
        runtime.work = crate::external_input::ReceiptWork::restored(&runtime.recovery);
    }
    std::fs::remove_file(path).unwrap();
    let outputs = session.external_image_outputs(&input, true).await.unwrap();
    assert!(outputs.unavailable.contains("lost"));
    let claims = session.external_input_claim(&input, &outputs.unavailable).await.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].0, "next");
    assert_eq!(session.external_input.lock().await.as_ref().unwrap().recovery.messages["lost"].processing,
        Processing::Held(None, HoldReason::AttachmentUnavailable));
    let outputs = session.external_image_outputs(&input, true).await.unwrap();
    assert!(session.external_input_claim(&input, &outputs.unavailable).await.unwrap().is_empty());
}

#[derive(Clone)]
struct WaitingTask;
impl SessionTask for WaitingTask {
    fn kind(&self) -> TaskKind {
        TaskKind::Regular
    }
    fn span_name(&self) -> &'static str {
        "owner_carries_test"
    }
    async fn run(
        self: Arc<Self>,
        _session: Arc<Session>,
        _ctx: Arc<TurnContext>,
        _input: Vec<TurnInput>,
        cancellation_token: CancellationToken,
    ) -> SessionTaskResult {
        cancellation_token.cancelled().await;
        Ok(None)
    }
}

#[tokio::test]
async fn maintenance_refused_task_clears_its_exact_reservation() {
    let (session, turn, _) = fixture().await;
    let reservation = crate::state::ActiveTurn::default();
    let state = Arc::clone(&reservation.turn_state);
    *session.active_turn.lock().await = Some(reservation);
    let op = "11111111-1111-4111-8111-111111111111";
    session.maintenance_gate(op, true).await.unwrap();
    let result = session
        .start_task_with_reservation(Arc::clone(&turn), Vec::new(), WaitingTask, Some(&state))
        .await;
    assert!(matches!(result, TurnInputSubmission::NotSubmitted { .. }));
    assert!(session.active_turn.lock().await.is_none());
    assert_eq!(
        session.maintenance_gate(op, true).await.unwrap(),
        (true, false, None)
    );
}

#[tokio::test]
async fn maintenance_reconciles_terminal_history_without_claiming_owned_halt() {
    use codex_protocol::external_input_record::{
        Fact, MaintenanceInterruptPhase, MaintenanceInterruptRecord, MaintenanceTurnStatus,
    };
    let (session, turn, _) = fixture().await;
    let op = "11111111-1111-4111-8111-111111111111";
    let req = "22222222-2222-4222-8222-222222222222";
    session.maintenance_gate(op, true).await.unwrap();
    let fact = Fact::MaintenanceInterrupt {
        interrupt: MaintenanceInterruptRecord {
            operation_id: op.into(),
            request_id: req.into(),
            turn_id: turn.sub_id.clone(),
            phase: MaintenanceInterruptPhase::InterruptRequested,
            was_halted: false,
            turn_status: None,
        },
    };
    session
        .write_external_input_fact("owner", fact.clone())
        .await
        .unwrap();
    session
        .external_input
        .lock()
        .await
        .as_mut()
        .unwrap()
        .maintenance
        .apply(&fact)
        .unwrap();
    session
        .services
        .live_thread
        .as_ref()
        .unwrap()
        .append_items(
            &[codex_history::RolloutItem::EventMsg(EventMsg::TurnAborted(
                codex_protocol::protocol::TurnAbortedEvent {
                    client_turn_id: None,
                    root_turn_id: None,
                    turn_id: Some(turn.sub_id.clone()),
                    reason: TurnAbortReason::Interrupted,
                    error: None,
                    started_at: None,
                    completed_at: None,
                    duration_ms: None,
                },
            ))],
        )
        .await
        .unwrap();
    session.flush_rollout().await.unwrap();
    session
        .bind_external_input("owner", CanonicalBytePolicy::default(), Some(8))
        .await
        .unwrap();
    let record = session
        .maintenance_interrupt(op, req, &turn.sub_id)
        .await
        .unwrap();
    assert_eq!(record.phase, MaintenanceInterruptPhase::AlreadyTerminal);
    assert!(!record.was_halted);
    assert_eq!(record.turn_status, Some(MaintenanceTurnStatus::Interrupted));
    session.maintenance_gate(op, false).await.unwrap();
    session
        .bind_external_input("owner", CanonicalBytePolicy::default(), Some(9))
        .await
        .unwrap();
    assert_eq!(
        session
            .maintenance_interrupt(op, req, &turn.sub_id)
            .await
            .unwrap(),
        record
    );
}

#[tokio::test]
async fn maintenance_retry_finishes_durable_request_before_abort() {
    use codex_protocol::external_input_record::{
        Fact, MaintenanceInterruptPhase, MaintenanceInterruptRecord,
    };
    let (session, turn, _) = fixture().await;
    let op = "11111111-1111-4111-8111-111111111111";
    let req = "22222222-2222-4222-8222-222222222222";
    session
        .spawn_task(Arc::clone(&turn), Vec::new(), WaitingTask)
        .await;
    session.maintenance_gate(op, true).await.unwrap();
    // Reproduce cancellation after the durable request and before aborting the task.
    let reservation = session.maintenance_execution.interrupt().unwrap();
    let fact = Fact::MaintenanceInterrupt {
        interrupt: MaintenanceInterruptRecord {
            operation_id: op.into(),
            request_id: req.into(),
            turn_id: turn.sub_id.clone(),
            phase: MaintenanceInterruptPhase::InterruptRequested,
            was_halted: false,
            turn_status: None,
        },
    };
    session
        .write_external_input_fact("owner", fact.clone())
        .await
        .unwrap();
    session
        .external_input
        .lock()
        .await
        .as_mut()
        .unwrap()
        .maintenance
        .apply(&fact)
        .unwrap();
    reservation.commit();
    assert!(
        session
            .active_turn
            .lock()
            .await
            .as_ref()
            .unwrap()
            .task
            .is_some()
    );
    let record = session
        .maintenance_interrupt(op, req, &turn.sub_id)
        .await
        .unwrap();
    assert_eq!(record.phase, MaintenanceInterruptPhase::TerminalObserved);
    assert!(record.was_halted);
    assert!(session.active_turn.lock().await.is_none());
    session.maintenance_gate(op, false).await.unwrap();
    session
        .bind_external_input("owner", CanonicalBytePolicy::default(), Some(8))
        .await
        .unwrap();
    assert_eq!(
        session
            .maintenance_interrupt(op, req, &turn.sub_id)
            .await
            .unwrap(),
        record
    );
}

#[tokio::test]
async fn maintenance_orphan_interrupt_requires_explicit_abandon_and_survives_rebind() {
    use codex_protocol::external_input_record::{
        Fact, MaintenanceInterruptPhase, MaintenanceInterruptRecord,
    };
    let (session, turn, _) = fixture().await;
    let op = "11111111-1111-4111-8111-111111111111";
    let req = "22222222-2222-4222-8222-222222222222";
    session.maintenance_gate(op, true).await.unwrap();
    assert!(matches!(
        session
            .maintenance_interrupt(op, req, &turn.sub_id)
            .await
            .unwrap_err()
            .downcast_ref::<crate::MaintenanceError>(),
        Some(crate::MaintenanceError::TurnNotFound)
    ));
    let fact = Fact::MaintenanceInterrupt {
        interrupt: MaintenanceInterruptRecord {
            operation_id: op.into(),
            request_id: req.into(),
            turn_id: turn.sub_id.clone(),
            phase: MaintenanceInterruptPhase::InterruptRequested,
            was_halted: false,
            turn_status: None,
        },
    };
    session
        .write_external_input_fact("owner", fact.clone())
        .await
        .unwrap();
    session
        .external_input
        .lock()
        .await
        .as_mut()
        .unwrap()
        .maintenance
        .apply(&fact)
        .unwrap();
    session
        .bind_external_input("owner", CanonicalBytePolicy::default(), Some(8))
        .await
        .unwrap();
    assert!(session.maintenance_gate(op, false).await.is_err());
    assert_eq!(
        session
            .maintenance_interrupt(op, req, &turn.sub_id)
            .await
            .unwrap()
            .phase,
        MaintenanceInterruptPhase::InterruptRequested
    );
    session
        .maintenance_gate_with_recovery(op, false, true)
        .await
        .unwrap();
    session
        .bind_external_input("owner", CanonicalBytePolicy::default(), Some(9))
        .await
        .unwrap();
    let record = session
        .maintenance_interrupt(op, req, &turn.sub_id)
        .await
        .unwrap();
    assert_eq!(record.phase, MaintenanceInterruptPhase::Abandoned);
    assert!(!record.was_halted);
    assert!(record.turn_status.is_none());
    assert_eq!(
        session.maintenance_gate(op, false).await.unwrap(),
        (false, false, None)
    );
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn maintenance_injection_after_hold_is_recorded_not_lost_at_finish() {
    let (session, turn, path) = fixture().await;
    session
        .spawn_task(Arc::clone(&turn), Vec::new(), WaitingTask)
        .await;
    session
        .maintenance_gate("11111111-1111-4111-8111-111111111111", true)
        .await
        .unwrap();
    let item = session
        .response_item_from_user_input(&[ResolvedUserInput::text("injected while held".into())]);
    assert_eq!(
        session.inject_if_running(vec![item.clone()]).await,
        Err(vec![item.clone()])
    );
    assert_eq!(
        session
            .inject_hook_context_if_running(vec![item.clone()])
            .await,
        Err(vec![item.clone()])
    );
    session
        .inject_client_response_items(vec![item.clone()], &turn)
        .await;
    session.on_task_finished(Arc::clone(&turn), Ok(None)).await;
    session.flush_rollout().await.unwrap();
    let (items, _, errors) = RolloutRecorder::load_rollout_items(&path).await.unwrap();
    assert_eq!(errors, 0);
    assert_eq!(items.iter().filter(|entry| matches!(entry, codex_history::RolloutItem::ResponseItem(value) if serde_json::to_string(&value.item).unwrap().contains("injected while held"))).count(), 1);
    session
        .bind_external_input("owner", CanonicalBytePolicy::default(), Some(8))
        .await
        .unwrap();
    assert!(session.clone_history().await.raw_items().any(|value| {
        serde_json::to_string(value)
            .unwrap()
            .contains("injected while held")
    }));
}

#[tokio::test]
async fn maintenance_goal_context_after_hold_survives_finish_and_rebind() {
    let (session, turn, path) = fixture().await;
    session
        .spawn_task(Arc::clone(&turn), Vec::new(), WaitingTask)
        .await;
    session
        .maintenance_gate("11111111-1111-4111-8111-111111111111", true)
        .await
        .unwrap();
    for _ in 0..2 {
        session
            .inject_untrusted_context_for_turn(&turn.sub_id, "goal", "held goal objective".into())
            .await;
    }
    session.on_task_finished(Arc::clone(&turn), Ok(None)).await;
    session.flush_rollout().await.unwrap();
    let (items, _, errors) = RolloutRecorder::load_rollout_items(&path).await.unwrap();
    assert_eq!(errors, 0);
    assert_eq!(items.iter().filter(|entry| matches!(entry, codex_history::RolloutItem::ResponseItem(value) if serde_json::to_string(&value.item).unwrap().contains("held goal objective"))).count(), 1);
    session
        .bind_external_input("owner", CanonicalBytePolicy::default(), Some(8))
        .await
        .unwrap();
    assert!(session.clone_history().await.raw_items().any(|item| {
        serde_json::to_string(item)
            .unwrap()
            .contains("held goal objective")
    }));
}

#[tokio::test]
async fn maintenance_unsupported_input_leaves_queue_and_rollout_unchanged() {
    let (session, turn, path) = fixture().await;
    session
        .spawn_task(Arc::clone(&turn), Vec::new(), WaitingTask)
        .await;
    let item = codex_history::ResponseItemEnvelope {
        item: codex_protocol::models::ResponseItem::Other,
        metadata: Some(codex_history::CodexHarnessMetadata {
            client_authored: true,
            ..Default::default()
        }),
    };
    session.inject_if_running(vec![item.clone()]).await.unwrap();
    session.flush_rollout().await.unwrap();
    let before = std::fs::read(&path).unwrap();
    let error = session
        .maintenance_gate("11111111-1111-4111-8111-111111111111", true)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<crate::MaintenanceError>(),
        Some(crate::MaintenanceError::Blocked("unsupported_input"))
    ));
    session.flush_rollout().await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let state = session.external_input.lock().await;
    assert!(!state.as_ref().unwrap().poisoned);
    assert!(state.as_ref().unwrap().maintenance.held.is_none());
    drop(state);
    let active = session.active_turn.lock().await;
    assert_eq!(
        active
            .as_ref()
            .unwrap()
            .turn_state
            .lock()
            .await
            .pending_input
            .items,
        vec![crate::session::InputQueueEntry::from(TurnInput::ResponseItem(item))]
    );
    drop(active);
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn owner_carries_busy_start_and_steer_wait_for_the_specific_owner_boundary() {
    for steer_only in [false, true] {
        let (session, turn, path) = fixture().await;
        session
            .spawn_task(Arc::clone(&turn), Vec::new(), WaitingTask)
            .await;
        let value = envelope(&session, "busy-notice");
        let mode = if steer_only {
            TurnInputMode::Steer {
                expected_turn_id: turn.sub_id.clone(),
            }
        } else {
            TurnInputMode::StartOrSteer
        };
        let submission = handle(
            &session,
            request(vec![value.clone()]),
            mode,
            "owner-request".into(),
        )
        .await
        .unwrap();
        assert!(matches!(submission, TurnInputSubmission::Steered { .. }));
        // A running tool reaches its normal drain BEFORE owner input processing.
        // It cannot consume the carrier or generate its durable receipt.
        session
            .consume_external_input(&turn, crate::external_input::InputBoundary::Drain)
            .await
            .unwrap();
        let status = session
            .external_input_status("owner", &value.message.id, &value.semantic_sha256)
            .await
            .unwrap();
        assert_eq!(status.delivery_state, DeliveryState::Pending);
        assert!(status.receipt.is_none());
        assert!(
            session
                .external_input
                .lock()
                .await
                .as_ref()
                .unwrap()
                .pending
                .is_empty()
        );
        // Replay refuses the entire owner submission: no second owner input is queued.
        assert!(
            handle(
                &session,
                request(vec![value.clone()]),
                TurnInputMode::StartOrSteer,
                "replay".into()
            )
            .await
            .is_err()
        );
        let pending = session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0;
        assert_eq!(pending.len(), 1);
        assert!(
            !super::super::turn::run_hooks_and_record_input_entries(
                &session,
                &turn,
                &turn.capture_current_model_info(),
                None,
                &pending,
                PersistContext::SteeredUserInput
            )
            .await
            .unwrap()
        );
        assert_pair_and_plain_owner(&session, &turn, &path, &value, 1).await;
        assert!(
            handle(
                &session,
                request(vec![value]),
                TurnInputMode::StartOrSteer,
                "committed-replay".into()
            )
            .await
            .is_err()
        );
        assert!(
            session
                .input_queue
                .get_pending_input(&session.active_turn)
                .await
                .0
                .is_empty()
        );
        session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    }
}

async fn assert_pair_and_plain_owner(
    session: &Session,
    turn: &TurnContext,
    path: &std::path::Path,
    envelope: &Envelope,
    expected_count: usize,
) {
    let status = session
        .external_input_status("owner", &envelope.message.id, &envelope.semantic_sha256)
        .await
        .unwrap();
    assert_eq!(status.delivery_state, DeliveryState::ContextPersisted);
    let receipt = status.receipt.unwrap();
    assert_eq!(receipt.turn_id, turn.sub_id);
    let (items, _, errors) = RolloutRecorder::load_rollout_items(path).await.unwrap();
    assert_eq!(errors, 0);
    let restored =
        crate::external_input::recovery::restore("owner", &session.thread_id.to_string(), &items)
            .unwrap();
    assert_eq!(restored.recovery.messages.len(), expected_count);
    // Never weaken restore to accept a receipt whose actual consuming turn
    // cannot be established from durable lifecycle facts.
    let without_turn_start = items
        .iter()
        .filter(|item| {
            !matches!(
                item,
                codex_history::RolloutItem::EventMsg { event: EventMsg::TurnStarted(_), .. }
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        crate::external_input::recovery::restore(
            "owner",
            &session.thread_id.to_string(),
            &without_turn_start
        )
        .is_err()
    );
    assert_eq!(
        restored.recovery.messages[&envelope.message.id]
            .commit
            .receipt,
        receipt
    );
    let canonical = envelope.response_item().unwrap();
    assert_eq!(items.iter().filter(|item| matches!(item, codex_history::RolloutItem::ResponseItem(found) if found.item == canonical)).count(), 1);
    let owners = items
        .iter()
        .filter_map(|item| match item {
            codex_history::RolloutItem::ResponseItem(found) => match &found.item {
                ResponseItem::Message { role, content, .. } if role == "user" => Some(content),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    let owner_index = items.iter().position(|item| matches!(item, codex_history::RolloutItem::ResponseItem(found) if matches!(&found.item, ResponseItem::Message { role, .. } if role == "user"))).unwrap();
    let canonical_index = items.iter().position(|item| matches!(item, codex_history::RolloutItem::ResponseItem(found) if found.item == canonical)).unwrap();
    assert!(owner_index < canonical_index);
    assert_eq!(owners.len(), 1);
    assert_eq!(
        owners[0],
        &vec![codex_protocol::models::ContentItem::InputText {
            text: "plain owner text".into()
        }]
    );
}

#[tokio::test]
async fn owner_carries_initial_input_records_plain_owner_then_canonical_pair() {
    let (session, turn, path) = fixture().await;
    let value = envelope(&session, "initial-notice");
    let mut second = envelope(&session, "second-notice");
    second.message.source = Source {
        kind: SourceKind::Agent,
        id: "other-agent".into(),
    };
    second.message.event_type = "delegation_result".into();
    second.semantic_sha256 = second.digest();
    let carries = session
        .reserve_owner_carries(vec![value.clone(), second.clone()])
        .await
        .unwrap();
    let mut input = pending_turn_input(
        &session,
        request(Vec::new()).input,
        None,
        &turn.sub_id,
        UserInputMetadata::default(),
    )
    .await;
    let TurnInput::UserInput { metadata, .. } = &mut input else {
        panic!("owner input")
    };
    metadata.owner_carries = Some(carries);
    assert!(
        !super::super::turn::run_hooks_and_record_input_entries(
            &session,
            &turn,
            &turn.capture_current_model_info(),
            Some(&[input]),
            &[],
            PersistContext::Standard
        )
        .await
        .unwrap()
    );
    assert_pair_and_plain_owner(&session, &turn, &path, &value, 2).await;
    assert_pair_and_plain_owner(&session, &turn, &path, &second, 2).await;
    let first = session
        .external_input_status("owner", &value.message.id, &value.semantic_sha256)
        .await
        .unwrap()
        .receipt
        .unwrap();
    let second = session
        .external_input_status("owner", &second.message.id, &second.semantic_sha256)
        .await
        .unwrap()
        .receipt
        .unwrap();
    assert!(first.ordinal < second.ordinal);
    assert_ne!(first.response_item_id, second.response_item_id);
}

#[tokio::test]
async fn owner_carries_refused_steer_is_unknown_and_can_be_retried() {
    let (session, turn, _path) = fixture().await;
    let value = envelope(&session, "refused");
    let submission = handle(
        &session,
        request(vec![value.clone()]),
        TurnInputMode::Steer {
            expected_turn_id: turn.sub_id.clone(),
        },
        "owner".into(),
    )
    .await
    .unwrap();
    assert_eq!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::NoActiveTurn
        }
    );
    let status = session
        .external_input_status("owner", &value.message.id, &value.semantic_sha256)
        .await
        .unwrap();
    assert_eq!(status.delivery_state, DeliveryState::Unknown);
    assert!(status.receipt.is_none());
    let reservation = session
        .reserve_owner_carries(vec![value.clone()])
        .await
        .unwrap();
    drop(reservation);
    assert_eq!(
        session
            .external_input_status("owner", &value.message.id, &value.semantic_sha256)
            .await
            .unwrap()
            .delivery_state,
        DeliveryState::Unknown
    );
}

#[tokio::test]
async fn owner_carries_batch_validation_is_all_or_nothing_and_cancel_releases_identity() {
    let (session, _turn, _path) = fixture().await;
    let good = envelope(&session, "good");
    let mut bad = envelope(&session, "bad");
    bad.message.text.push_str("tampered digest");
    assert!(
        session
            .reserve_owner_carries(vec![good.clone(), bad])
            .await
            .is_err()
    );
    assert_eq!(
        session
            .external_input_status("owner", &good.message.id, &good.semantic_sha256)
            .await
            .unwrap()
            .delivery_state,
        DeliveryState::Unknown
    );
    assert!(
        session
            .reserve_owner_carries(vec![good.clone(), good.clone()])
            .await
            .is_err()
    );
    let reservation = session
        .reserve_owner_carries(vec![good.clone()])
        .await
        .unwrap();
    let mut conflict = good.clone();
    conflict.message.text.push('!');
    conflict.semantic_sha256 = conflict.digest();
    assert_eq!(
        session
            .external_input_status("owner", &good.message.id, &conflict.semantic_sha256)
            .await
            .unwrap()
            .delivery_state,
        DeliveryState::Conflict
    );
    assert!(session.reserve_owner_carries(vec![conflict]).await.is_err());
    drop(reservation);
    assert_eq!(
        session
            .external_input_status("owner", &good.message.id, &good.semantic_sha256)
            .await
            .unwrap()
            .delivery_state,
        DeliveryState::Unknown
    );
    let retry = session.reserve_owner_carries(vec![good]).await.unwrap();
    assert_eq!(retry.len(), 1);
}

#[tokio::test]
async fn owner_carries_expected_turn_refusal_leaves_no_queue_or_receipt() {
    let (session, turn, _path) = fixture().await;
    session
        .spawn_task(Arc::clone(&turn), Vec::new(), WaitingTask)
        .await;
    let value = envelope(&session, "wrong-turn");
    let submission = handle(
        &session,
        request(vec![value.clone()]),
        TurnInputMode::Steer {
            expected_turn_id: "wrong-turn".into(),
        },
        "refused-owner".into(),
    )
    .await
    .unwrap();
    assert!(matches!(
        submission,
        TurnInputSubmission::NotSubmitted {
            reason: NotSubmittedReason::ExpectedTurnMismatch { .. }
        }
    ));
    assert!(
        session
            .input_queue
            .get_pending_input(&session.active_turn)
            .await
            .0
            .is_empty()
    );
    let status = session
        .external_input_status("owner", &value.message.id, &value.semantic_sha256)
        .await
        .unwrap();
    assert_eq!(status.delivery_state, DeliveryState::Unknown);
    assert!(status.receipt.is_none());
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
}

#[tokio::test]
async fn owner_carries_uncertain_write_blocks_sampling_and_cannot_fabricate_receipt() {
    let (mut session, turn, _path) = fixture().await;
    Arc::get_mut(&mut session).unwrap().services.live_thread = None;
    let value = envelope(&session, "no-writer");
    let carries = session.reserve_owner_carries(vec![value]).await.unwrap();
    let mut input = pending_turn_input(
        &session,
        request(Vec::new()).input,
        None,
        &turn.sub_id,
        UserInputMetadata::default(),
    )
    .await;
    let TurnInput::UserInput { metadata, .. } = &mut input else {
        panic!("owner input")
    };
    metadata.owner_carries = Some(carries);
    assert!(
        super::super::turn::run_hooks_and_record_input_entries(
            &session,
            &turn,
            &turn.capture_current_model_info(),
            Some(&[input]),
            &[],
            PersistContext::Standard
        )
        .await
        .unwrap()
    );
    assert!(
        session
            .ensure_external_input_policy_allows_sampling()
            .await
            .is_err()
    );
    let state = session.external_input.lock().await;
    let runtime = state.as_ref().unwrap();
    assert!(runtime.poisoned);
    assert!(runtime.recovery.messages.is_empty());
}

#[tokio::test]
async fn owner_carries_rejected_hook_releases_even_if_old_input_batch_is_retained() {
    let (session, _turn, _path) = fixture().await;
    let value = envelope(&session, "hook-rejected");
    let rejected = session
        .reserve_owner_carries(vec![value.clone()])
        .await
        .unwrap();
    session.discard_owner_carries(&rejected).await;
    let status = session
        .external_input_status("owner", &value.message.id, &value.semantic_sha256)
        .await
        .unwrap();
    assert_eq!(status.delivery_state, DeliveryState::Unknown);
    assert!(status.receipt.is_none());
    let retry = session
        .reserve_owner_carries(vec![value.clone()])
        .await
        .unwrap();
    // An old hook result may never discard a newer reservation with the same id.
    session.discard_owner_carries(&rejected).await;
    assert_eq!(
        session
            .external_input_status("owner", &value.message.id, &value.semantic_sha256)
            .await
            .unwrap()
            .delivery_state,
        DeliveryState::Pending
    );
    drop(retry);
}

#[tokio::test]
async fn owner_carries_failure_preserves_prior_sibling_history_error_and_audio_cleanup() {
    use crate::realtime_history::RealtimeHistoryState;
    use codex_protocol::protocol::{
        RealtimeConversationStartedEvent, RealtimeConversationVersion, RealtimeHandoffRequested,
        TurnStartedEvent,
    };
    let (mut session, turn, _path) = fixture().await;
    let mut history = RealtimeHistoryState::default();
    history.frame_enrollment = Some(true);
    history.observe(&EventMsg::TurnStarted(TurnStartedEvent {
        client_turn_id: None,
        turn_id: turn.sub_id.clone(),
        turn_attribution: None,
        root_turn_id: None,
        trace_id: None,
        started_at: None,
        model_context_window: None,
        collaboration_mode_kind: ModeKind::Default,
    }));
    history.observe(&EventMsg::RealtimeConversationStarted(
        RealtimeConversationStartedEvent {
            realtime_session_id: Some("sibling-write-failure".into()),
            version: RealtimeConversationVersion::V2,
        },
    ));
    let prepared = history
        .prepare_handoff(&RealtimeHandoffRequested {
            handoff_id: "first-sibling".into(),
            item_id: "first-item".into(),
            input_transcript: "first sibling needs a durable seal".into(),
            active_transcript: Vec::new(),
        })
        .unwrap();
    assert!(history.reserve_handoff(prepared.id));
    let mutable = Arc::get_mut(&mut session).unwrap();
    // The first realtime input cannot seal; the second ordinary input can still
    // record in memory, but its carrier then encounters the unavailable writer.
    mutable.services.live_thread = None;
    mutable.realtime_history = Some(tokio::sync::Mutex::new(history));
    let first = TurnInput::UserInput {
        content: vec![ResolvedUserInput::Text {
            text: prepared.input,
            text_elements: Vec::new(),
        }],
        client_id: None,
        metadata: UserInputMetadata {
            realtime_handoff_id: Some(prepared.id),
            ..Default::default()
        },
    };
    let carries = session
        .reserve_owner_carries(vec![envelope(&session, "second-carry")])
        .await
        .unwrap();
    let mut second = pending_turn_input(
        &session,
        request(Vec::new()).input,
        None,
        &turn.sub_id,
        UserInputMetadata::default(),
    )
    .await;
    let TurnInput::UserInput { metadata, .. } = &mut second else {
        panic!("owner input")
    };
    metadata.owner_carries = Some(carries);
    session
        .state
        .lock()
        .await
        .pending_audio_duration_ids
        .insert("pending-audio-before-failure".into());
    let result = super::super::turn::run_hooks_and_record_input_entries(
        &session,
        &turn,
        &turn.capture_current_model_info(),
        Some(&[first, second]),
        &[],
        PersistContext::Standard,
    )
    .await;
    assert!(
        matches!(&result, Err(error) if matches!(error.details(), codex_protocol::error::CodexErrorDetails::Io(_))),
        "must preserve the earlier history error: {result:?}"
    );
    assert!(
        session
            .state
            .lock()
            .await
            .pending_audio_duration_ids
            .is_empty()
    );
    let state = session.external_input.lock().await;
    let runtime = state.as_ref().unwrap();
    assert!(runtime.poisoned);
    assert!(runtime.recovery.messages.is_empty());
}

#[tokio::test]
async fn maintenance_checkpoint_keeps_owner_carry_status_after_queue_clear_and_rebind() {
    let (session, turn, _) = fixture().await;
    session
        .spawn_task(Arc::clone(&turn), Vec::new(), WaitingTask)
        .await;
    let value = envelope(&session, "maintenance-carrier");
    handle(
        &session,
        request(vec![value.clone()]),
        TurnInputMode::StartOrSteer,
        "owner-request".into(),
    )
    .await
    .unwrap();
    let operation = "11111111-1111-4111-8111-111111111111";
    session.maintenance_gate(operation, true).await.unwrap();
    assert_eq!(
        session
            .external_input_status("owner", &value.message.id, &value.semantic_sha256)
            .await
            .unwrap()
            .delivery_state,
        DeliveryState::Pending
    );
    assert_eq!(
        session
            .external_input
            .lock()
            .await
            .as_ref()
            .unwrap()
            .admission_load(),
        1
    );
    session.abort_all_tasks(TurnAbortReason::Interrupted).await;
    session.flush_rollout().await.unwrap();
    *session.external_input.lock().await = None;
    session
        .bind_external_input("owner", CanonicalBytePolicy::default(), Some(8))
        .await
        .unwrap();
    assert_eq!(
        session
            .external_input_status("owner", &value.message.id, &value.semantic_sha256)
            .await
            .unwrap()
            .delivery_state,
        DeliveryState::Pending
    );
    assert_eq!(
        session
            .external_input
            .lock()
            .await
            .as_ref()
            .unwrap()
            .admission_load(),
        1
    );
    assert!(session.reserve_owner_carries(vec![value]).await.is_err());
}
