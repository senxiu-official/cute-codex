use super::*;
use crate::external_input::Pending;
use crate::external_input::Runtime;
use codex_protocol::external_input::*;
use std::collections::BTreeMap;

fn runtime() -> Runtime {
    Runtime {
        image_root: None,
        maintenance: Default::default(),
        runtime_generation: None,
        ordered_batches: Default::default(),
        ordered_committed: Default::default(),
        policy: crate::context::CanonicalBytePolicy::default(),
        policy_blocked: Default::default(),
        dispatch_revision: 1,
        attempted_revision: 0,
        retry_exclusions: BTreeMap::new(),
        changed: tokio::sync::broadcast::channel(100).0,
        owner: "owner".into(),
        recovery: recover("owner", "thread", &[]).unwrap(),
        work: Default::default(),
        pending: Vec::new(),
        owner_carries: BTreeMap::new(),
        paused: false,
        automatic_turns_held: false,
        automatic_gate_revision: uuid::Uuid::new_v4(),
        stopped: false,
        poisoned: false,
        retries: BTreeMap::new(),
        permits: Default::default(),
        exclusive_turn: None,
    }
}

fn pending(delivery: Delivery) -> Pending {
    let mut envelope = Envelope {
        view: None,
        version: 1,
        owner_id: "owner".into(),
        thread_id: "thread".into(),
        runtime_generation: 7,
        message: Message {
            images: None,
            id: "message".into(),
            source: Source {
                kind: SourceKind::Agent,
                id: "agent".into(),
            },
            event_type: "opaque".into(),
            delivery,
            text: "data".into(),
        },
        semantic_sha256: String::new(),
    };
    envelope.semantic_sha256 = envelope.digest();
    Pending {
        ordered_batch: None,
        envelope,
        excluded_turn: None,
        running_turn: None,
        exclusive_turn: None,
    }
}

fn add_receipt(runtime: &mut Runtime, id: String, ordinal: u64, processing: Processing) {
    let mut envelope = pending(Delivery::Soon).envelope;
    envelope.message.id = id.clone();
    envelope.semantic_sha256 = envelope.digest();
    let found = Recovered {
        commit: Commit {
            receipt: Receipt::new(&envelope, "turn".into(), ordinal).unwrap(),
            envelope,
        },
        processing,
    };
    runtime.work.track(&id, &found);
    runtime.recovery.messages.insert(id, found);
}

#[test]
fn pending_receipts_keep_both_orders_across_hold_retry_and_restart() {
    use crate::external_input::ReceiptWork;
    let mut r = runtime();
    add_receipt(&mut r, "z".into(), 1, Processing::Pending(None));
    add_receipt(&mut r, "p".into(), 2, Processing::None);
    add_receipt(&mut r, "a".into(), 3, Processing::Pending(None));
    let attempt = uuid::Uuid::now_v7();
    for (next, pending_count, claimed_count, load) in [
        (Processing::Claimed(attempt), 1, 1, 2),
        (
            Processing::Held(Some(attempt), HoldReason::NoOutput),
            1,
            0,
            2,
        ),
        (Processing::Pending(Some(attempt)), 2, 0, 2),
        (Processing::Pending(Some(attempt)), 2, 0, 2),
        (Processing::Claimed(attempt), 1, 1, 2),
        (Processing::OutputObserved(attempt), 1, 0, 1),
    ] {
        let found = r.recovery.messages.get_mut("z").unwrap();
        r.work.transition("z", found, next);
        let rebuilt = ReceiptWork::restored(&r.recovery);
        assert_eq!(r.work, rebuilt);
        r.work = rebuilt;
        assert_eq!(r.work.claimed_ids().len(), claimed_count);
        assert_eq!(r.admission_load(), load);
        let committed: Vec<_> = r.pending_receipts().map(|(id, _)| id.as_str()).collect();
        let claims: Vec<_> = r.work.pending_ids().iter().map(String::as_str).collect();
        if pending_count == 2 {
            assert_eq!(committed, ["z", "a"]);
            assert_eq!(claims, ["a", "z"]);
        } else {
            assert_eq!(committed, ["a"]);
            assert_eq!(claims, ["a"]);
        }
    }
}

#[test]
fn completed_receipts_do_not_expand_sampling_work() {
    use std::hint::black_box;
    use std::time::Instant;
    let mut r = runtime();
    add_receipt(&mut r, "pending".into(), 1, Processing::Pending(None));
    for done in [0, 256, 4096] {
        for i in r.recovery.messages.len() - 1..done {
            add_receipt(
                &mut r,
                format!("old-{:04}", 4096 - i),
                i as u64 + 2,
                Processing::OutputObserved(uuid::Uuid::nil()),
            );
        }
        // Reference the old consumer's full sort on the very same receipts.
        // Gate on work counts and order, never on wall time.
        let start = Instant::now();
        for _ in 0..32 {
            let mut all = r.recovery.messages.iter().collect::<Vec<_>>();
            all.sort_unstable_by_key(|(_, found)| found.commit.receipt.ordinal);
            assert_eq!(all.len(), done + 1);
            let ids = all
                .into_iter()
                .filter(|(_, found)| matches!(found.processing, Processing::Pending(_)));
            assert!(black_box(ids).map(|(id, _)| id.as_str()).eq(["pending"]));
        }
        let old = start.elapsed();
        let start = Instant::now();
        for _ in 0..32 {
            let ready = black_box(r.pending_receipts());
            assert_eq!(ready.len(), 1);
            assert!(ready.map(|(id, _)| id.as_str()).eq(["pending"]));
            assert_eq!(r.work.pending_ids().len(), 1);
            assert_eq!(r.admission_load(), 1);
        }
        eprintln!(
            "completed={done} samples=32 full_sort={old:?} indexed={:?}",
            start.elapsed()
        );
    }
}

#[test]
fn reserved_initial_running_drain_and_compaction_boundaries() {
    let runtime = runtime();
    let mut pending = pending(Delivery::Soon);
    let mut boundary = SoonBoundary {
        current: Arc::new(Mutex::new(TurnState::default())),
        input: InputBoundary::Initial,
        accepts_mail: true,
    };
    // Idle/reserved admission can join first direct input. Installed-task
    // admission waits until that input has been sampled, then a real drain.
    assert!(runtime.can_consume_soon(&pending, &boundary));
    pending.running_turn = Some(Arc::clone(&boundary.current));
    assert!(!runtime.can_consume_soon(&pending, &boundary));
    boundary.input = InputBoundary::Drain;
    assert!(runtime.can_consume_soon(&pending, &boundary));
    boundary.input = InputBoundary::Deferred;
    assert!(!runtime.can_consume_soon(&pending, &boundary));
    boundary.input = InputBoundary::Initial;
    boundary.current = Arc::new(Mutex::new(TurnState::default()));
    assert!(runtime.can_consume_soon(&pending, &boundary));
}

#[test]
fn continuation_uses_consumer_predicate_and_preserves_holds() {
    let mut runtime = runtime();
    runtime.pending.push(pending(Delivery::Soon));
    let mut boundary = SoonBoundary {
        current: Arc::new(Mutex::new(TurnState::default())),
        input: InputBoundary::Drain,
        accepts_mail: true,
    };
    assert!(runtime.has_soon_continuation(&boundary));
    boundary.accepts_mail = false;
    assert!(!runtime.has_soon_continuation(&boundary));
    boundary.accepts_mail = true;
    runtime.paused = true;
    assert!(!runtime.has_soon_continuation(&boundary));
    runtime.paused = false;
    runtime.poisoned = true;
    assert!(!runtime.has_soon_continuation(&boundary));
    runtime.poisoned = false;
    runtime.policy_blocked.insert("message".into());
    assert!(!runtime.has_soon_continuation(&boundary));
    runtime.policy_blocked.clear();
    for mode in [Delivery::AfterTurn, Delivery::Passive] {
        runtime.pending[0] = pending(mode);
        assert!(!runtime.has_soon_continuation(&boundary));
    }
}

#[test]
fn retry_permit_excludes_current_turn_and_never_releases_other_work() {
    let mut runtime = runtime();
    let value = pending(Delivery::Soon).envelope;
    let commit = Commit {
        receipt: Receipt::new(&value, "old-turn".into(), 1).unwrap(),
        envelope: value,
    };
    runtime.recovery.messages.insert(
        "message".into(),
        Recovered {
            commit,
            processing: Processing::Pending(None),
        },
    );
    runtime.work = crate::external_input::ReceiptWork::restored(&runtime.recovery);
    runtime.pending.push(pending(Delivery::Soon));
    runtime.paused = true;
    let mut boundary = SoonBoundary {
        current: Arc::new(Mutex::new(TurnState::default())),
        input: InputBoundary::Drain,
        accepts_mail: true,
    };
    assert!(!runtime.has_soon_continuation(&boundary));
    runtime.permits.insert("message".into());
    runtime
        .retry_exclusions
        .insert("message".into(), Arc::clone(&boundary.current));
    assert!(!runtime.has_soon_continuation(&boundary));
    boundary.current = Arc::new(Mutex::new(TurnState::default()));
    assert!(runtime.has_soon_continuation(&boundary));
    assert!(!runtime.can_consume_soon(&runtime.pending[0], &boundary));
    for processing in [
        Processing::Held(None, HoldReason::NoOutput),
        Processing::Held(None, HoldReason::RequestUncertain),
        Processing::OutputObserved(uuid::Uuid::nil()),
    ] {
        let found = runtime.recovery.messages.get_mut("message").unwrap();
        runtime.work.transition("message", found, processing);
        assert!(!runtime.has_soon_continuation(&boundary));
    }
}

#[tokio::test]
async fn reserved_turn_admission_keeps_identity_without_running_deferral() {
    let (session, _) = crate::session::tests::make_session_and_context().await;
    *session.external_input.lock().await = Some(runtime());
    let reserved = crate::state::ActiveTurn::default();
    let identity = Arc::clone(&reserved.turn_state);
    *session.active_turn.lock().await = Some(reserved);
    let mut value = pending(Delivery::Soon).envelope;
    value.thread_id = session.thread_id.to_string();
    value.semantic_sha256 = value.digest();
    session.admit_external_input(value).await.unwrap();
    let state = session.external_input.lock().await;
    let runtime = state.as_ref().unwrap();
    let admitted = &runtime.pending[0];
    assert!(Arc::ptr_eq(
        admitted.excluded_turn.as_ref().unwrap(),
        &identity
    ));
    assert!(admitted.running_turn.is_none());
    let boundary = SoonBoundary {
        current: identity,
        input: InputBoundary::Initial,
        accepts_mail: true,
    };
    assert!(runtime.can_consume_soon(admitted, &boundary));
}

#[test]
fn ordered_companions_follow_one_start_gap_and_final_answer_boundary() {
    let runtime = runtime();
    let mut pending = pending(Delivery::Passive);
    let mut trigger = pending.envelope.clone();
    trigger.message.id = "trigger".into();
    trigger.message.delivery = Delivery::Soon;
    trigger.semantic_sha256 = trigger.digest();
    let batch = codex_protocol::external_input_record::OrderedBatch {
        messages: vec![pending.envelope.clone(), trigger],
        trigger_id: Some("trigger".into()),
        notes_at_start: false,
    };
    pending.ordered_batch = Some(Arc::new(batch));
    let mut boundary = SoonBoundary {
        current: Arc::new(Mutex::new(TurnState::default())),
        input: InputBoundary::Drain,
        accepts_mail: true,
    };
    assert!(runtime.can_consume_ordered(&pending, &boundary));
    boundary.accepts_mail = false;
    assert!(!runtime.can_consume_ordered(&pending, &boundary));
    boundary.accepts_mail = true;
    boundary.input = InputBoundary::Deferred;
    assert!(!runtime.can_consume_ordered(&pending, &boundary));
    boundary.input = InputBoundary::Initial;
    pending.running_turn = Some(Arc::clone(&boundary.current));
    assert!(!runtime.can_consume_ordered(&pending, &boundary));
    boundary.current = Arc::new(Mutex::new(TurnState::default()));
    assert!(runtime.can_consume_ordered(&pending, &boundary));
}

#[test]
fn ordered_notes_at_start_never_enter_an_intervening_tool_gap() {
    let runtime = runtime();
    let mut pending = pending(Delivery::Passive);
    pending.ordered_batch = Some(Arc::new(
        codex_protocol::external_input_record::OrderedBatch {
            messages: vec![pending.envelope.clone()],
            trigger_id: None,
            notes_at_start: true,
        },
    ));
    let mut boundary = SoonBoundary {
        current: Arc::new(Mutex::new(TurnState::default())),
        input: InputBoundary::Drain,
        accepts_mail: true,
    };
    assert!(!runtime.can_consume_ordered(&pending, &boundary));
    boundary.input = InputBoundary::Initial;
    assert!(runtime.can_consume_ordered(&pending, &boundary));
    boundary.input = InputBoundary::InitialDrain;
    assert!(runtime.can_consume_ordered(&pending, &boundary));
    pending.running_turn = Some(Arc::clone(&boundary.current));
    assert!(!runtime.can_consume_ordered(&pending, &boundary));
}
