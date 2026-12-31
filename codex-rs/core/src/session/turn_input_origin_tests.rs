use super::*;
use crate::external_input::Runtime;
use crate::session::tests::make_session_and_context;
use codex_protocol::external_input::recover;
use pretty_assertions::assert_eq;

fn runtime() -> Runtime {
    Runtime {
        image_root: None,
        maintenance: Default::default(),
        policy: Default::default(),
        policy_blocked: Default::default(),
        dispatch_revision: 0,
        attempted_revision: 0,
        retry_exclusions: Default::default(),
        changed: tokio::sync::broadcast::channel(100).0,
        runtime_generation: None,
        ordered_batches: Default::default(),
        ordered_committed: Default::default(),
        owner: "owner".into(),
        recovery: recover("owner", "thread", &[]).unwrap(),
        work: Default::default(),
        pending: Vec::new(),
        owner_carries: Default::default(),
        paused: true,
        automatic_turns_held: false,
        automatic_gate_revision: uuid::Uuid::new_v4(),
        stopped: false,
        poisoned: false,
        retries: Default::default(),
        permits: Default::default(),
        exclusive_turn: None,
    }
}

#[tokio::test]
async fn host_hold_invalidates_a_delayed_open_and_a_previous_binding() {
    let mut first = runtime();
    let earlier_open = first.automatic_gate_revision.to_string();
    first.check_gate_revision(None, true).unwrap();
    let acknowledged = first.automatic_gate_revision;
    assert!(
        first
            .check_gate_revision(Some(&earlier_open), false)
            .is_err()
    );
    assert_eq!(first.automatic_gate_revision, acknowledged);
    assert!(first.check_gate_revision(None, false).is_err());
    let mut replacement = runtime();
    assert!(
        replacement
            .check_gate_revision(Some(&acknowledged.to_string()), false)
            .is_err()
    );
    first
        .check_gate_revision(Some(&acknowledged.to_string()), false)
        .unwrap();
    assert!(
        first
            .check_gate_revision(Some(&acknowledged.to_string()), false)
            .is_err()
    );
}

#[tokio::test]
async fn host_hold_blocks_goal_reservation_without_blocking_an_explicit_turn() {
    let (session, _) = make_session_and_context().await;
    let mut state = runtime();
    state.paused = false;
    state.automatic_turns_held = true;
    *session.external_input.lock().await = Some(state);
    assert!(matches!(
        reserve_idle_turn(
            &session,
            IdleReservation::Origin(TurnStartOrigin::Automatic),
            /*expected_previous_turn_id*/ None
        )
        .await,
        Err(NotSubmittedReason::Interrupted)
    ));
    assert!(session.active_turn.lock().await.is_none());
    assert!(
        reserve_idle_turn(
            &session,
            IdleReservation::Origin(TurnStartOrigin::Explicit),
            /*expected_previous_turn_id*/ None
        )
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn host_hold_defers_a_child_message_wake_without_consuming_it() {
    use codex_protocol::AgentPath;
    use codex_protocol::protocol::InterAgentCommunication;

    for held in [true, false] {
        let (session, _) = make_session_and_context().await;
        let mut state = runtime();
        state.paused = false;
        state.automatic_turns_held = held;
        *session.external_input.lock().await = Some(state);
        let communication = InterAgentCommunication::new(
            AgentPath::try_from("/root/worker").unwrap(),
            AgentPath::root(),
            Vec::new(),
            "child result".into(),
            /*trigger_turn*/ true,
        );
        session
            .input_queue
            .enqueue_mailbox_communication(communication.into(), Default::default())
            .await;
        assert_eq!(session.reserve_pending_work_turn().await.is_none(), held);
        assert!(session.input_queue.has_trigger_turn_mailbox_items().await);
    }
}

#[tokio::test]
async fn only_explicit_origin_can_reserve_while_paused() {
    let (session, _) = make_session_and_context().await;
    *session.external_input.lock().await = Some(runtime());
    assert!(matches!(
        reserve_idle_turn(
            &session,
            IdleReservation::Origin(TurnStartOrigin::Automatic),
            /*expected_previous_turn_id*/ None
        )
        .await,
        Err(NotSubmittedReason::Interrupted)
    ));
    assert!(session.active_turn.lock().await.is_none());
    assert!(
        reserve_idle_turn(
            &session,
            IdleReservation::Origin(TurnStartOrigin::Explicit),
            /*expected_previous_turn_id*/ None
        )
        .await
        .is_ok()
    );
    // Reservation itself never silently clears a durable gate.
    assert!(session.external_input.lock().await.as_ref().unwrap().paused);
}

#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "deterministically exercise reservation lock ordering"
)]
async fn interruption_cannot_pass_between_gate_check_and_reservation() {
    let (session, _) = make_session_and_context().await;
    let mut state = runtime();
    state.paused = false;
    *session.external_input.lock().await = Some(state);
    let active_guard = session.active_turn.lock().await;
    let reservation = reserve_idle_turn(
        &session,
        IdleReservation::Origin(TurnStartOrigin::Automatic),
        /*expected_previous_turn_id*/ None,
    );
    tokio::pin!(reservation);
    assert!(futures::poll!(&mut reservation).is_pending());
    // The reservation is waiting for active_turn while retaining the gate lock.
    assert!(session.external_input.try_lock().is_err());
    drop(active_guard);
    assert!(reservation.await.is_ok());
    let mut gate = session.external_input.lock().await;
    gate.as_mut().unwrap().paused = true;
    drop(gate);
    assert!(session.active_turn.lock().await.is_some());
}

#[tokio::test]
async fn automatic_unbound_reservation_preserves_upstream_behavior() {
    let (session, _) = make_session_and_context().await;
    assert!(
        reserve_idle_turn(
            &session,
            IdleReservation::Origin(TurnStartOrigin::Automatic),
            /*expected_previous_turn_id*/ None
        )
        .await
        .is_ok()
    );
    assert!(matches!(
        reserve_idle_turn(
            &session,
            IdleReservation::Origin(TurnStartOrigin::Explicit),
            /*expected_previous_turn_id*/ None
        )
        .await,
        Err(NotSubmittedReason::NotIdle)
    ));
}

#[test]
fn trigger_text_cannot_select_explicit_origin() {
    let request = TurnInputRequest::user_input(vec![])
        .automatic_start()
        .on_start(TurnStartOptions {
            turn_trigger: Some("human".into()),
            ..Default::default()
        });
    assert_eq!(request.start_origin(), TurnStartOrigin::Automatic);
    assert_eq!(
        TurnInputRequest::user_input(vec![]).start_origin(),
        TurnStartOrigin::Explicit
    );
}

#[tokio::test]
async fn external_reservation_rechecks_work_under_the_gate_lock() {
    let (session, _) = make_session_and_context().await;
    *session.external_input.lock().await = Some(runtime());
    assert!(matches!(
        reserve_idle_turn(
            &session,
            IdleReservation::ExternalInput,
            /*expected_previous_turn_id*/ None
        )
        .await,
        Err(NotSubmittedReason::Interrupted)
    ));
    assert!(session.active_turn.lock().await.is_none());
}

#[tokio::test]
async fn poisoned_external_input_log_does_not_prevent_interrupting_reserved_turn() {
    let (session, _) = make_session_and_context().await;
    reserve_idle_turn(
        &session,
        IdleReservation::Origin(TurnStartOrigin::Explicit),
        /*expected_previous_turn_id*/ None,
    )
    .await
    .unwrap();
    let mut gate = runtime();
    gate.poisoned = true;
    *session.external_input.lock().await = Some(gate);
    let session = Arc::new(session);
    session.interrupt_task_with_external_gate().await;
    assert!(session.active_turn.lock().await.is_none());
    assert!(
        session
            .external_input
            .lock()
            .await
            .as_ref()
            .unwrap()
            .poisoned
    );
    assert!(matches!(
        reserve_idle_turn(
            &session,
            IdleReservation::Origin(TurnStartOrigin::Automatic),
            /*expected_previous_turn_id*/ None
        )
        .await,
        Err(NotSubmittedReason::Interrupted)
    ));
}

#[tokio::test]
async fn superseded_turn_does_not_reserve_or_clear_external_gate() {
    let (session, _) = make_session_and_context().await;
    *session.external_input.lock().await = Some(runtime());
    assert!(matches!(
        reserve_idle_turn(
            &session,
            IdleReservation::Origin(TurnStartOrigin::Explicit),
            Some("stale-turn"),
        )
        .await,
        Err(NotSubmittedReason::Superseded)
    ));
    assert!(session.active_turn.lock().await.is_none());
    assert!(session.external_input.lock().await.as_ref().unwrap().paused);
}
