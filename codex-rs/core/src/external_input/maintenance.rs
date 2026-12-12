use anyhow::{Result, ensure};
use codex_protocol::external_input_record::{
    Fact, MaintenanceCheckpoint, MaintenanceInterruptPhase, MaintenanceInterruptRecord,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// Cancellation before hooks finish cannot have partially recorded these inputs.
/// Once recording starts, only a successful persistence barrier clears uncertainty.
pub(crate) struct RecordingGuard {
    uncertain: Arc<AtomicBool>,
    writing: bool,
}
impl RecordingGuard {
    pub(crate) fn new(uncertain: Arc<AtomicBool>) -> Self {
        uncertain.store(true, Ordering::Release);
        Self {
            uncertain,
            writing: false,
        }
    }
    pub(crate) fn writing(&mut self) {
        self.writing = true;
    }
    pub(crate) fn has_writes(&self) -> bool {
        self.writing
    }
    pub(crate) fn complete(&mut self) {
        self.writing = false;
    }
}
impl Drop for RecordingGuard {
    fn drop(&mut self) {
        if !self.writing {
            self.uncertain.store(false, Ordering::Release);
        }
    }
}

#[derive(Default)]
pub(crate) struct Maintenance {
    pub held: Option<String>,
    pub released: BTreeSet<String>,
    pub checkpoint_order: Vec<String>,
    pub checkpoints: BTreeMap<String, MaintenanceCheckpoint>,
    pub retained_inputs: BTreeMap<String, Vec<crate::session::TurnInput>>,
    pub input_claims: BTreeSet<String>,
    pub input_recorded: BTreeSet<String>,
    pub interrupts: BTreeMap<String, MaintenanceInterruptRecord>,
    pub continuations: BTreeMap<String, String>,
    /// Accepted initial input, retained until recording crosses the checkpoint fence.
    pub recording_uncertain: Arc<AtomicBool>,
    pub initial_inputs: BTreeMap<String, Vec<crate::session::TurnInput>>,
}

pub(crate) fn validate_uuid(value: &str) -> Result<()> {
    let id = uuid::Uuid::parse_str(value)?;
    ensure!(
        !id.is_nil() && id.to_string() == value,
        "maintenance UUID must be canonical and non-nil"
    );
    Ok(())
}

pub(crate) fn validate_continuation(
    operation: &str,
    batch: &codex_protocol::external_input_record::OrderedBatch,
) -> Result<()> {
    use codex_protocol::external_input::{Delivery, SourceKind};
    validate_uuid(operation)?;
    batch.validate()?;
    let envelope = &batch.messages[0];
    validate_uuid(&envelope.message.id)?;
    ensure!(
        batch.messages.len() == 1
            && !batch.notes_at_start
            && batch.trigger_id.as_deref() == Some(envelope.message.id.as_str())
            && envelope.message.source.kind == SourceKind::Service
            && envelope.message.source.id == "cutex-maintenance"
            && envelope.message.event_type == "cutex.maintenance.continue.v1"
            && envelope.message.delivery == Delivery::AfterTurn,
        "invalid maintenance continuation shape"
    );
    Ok(())
}

impl Maintenance {
    pub fn blocks_admission(&self) -> bool {
        self.held.is_some() || self.uncertain() || self.recording_uncertain.load(Ordering::Acquire)
    }
    pub fn uncertain(&self) -> bool {
        self.input_claims
            .iter()
            .any(|id| !self.input_recorded.contains(id))
    }
    pub fn has_inputs(&self) -> bool {
        self.checkpoints
            .iter()
            .any(|(id, cp)| !cp.inputs.is_empty() && !self.input_claims.contains(id))
    }
    pub fn apply(&mut self, fact: &Fact) -> Result<()> {
        match fact {
            Fact::MaintenanceContinuation {
                operation_id,
                batch,
            } => {
                validate_continuation(operation_id, batch)?;
                ensure!(
                    self.held.as_ref() == Some(operation_id)
                        && !self.continuations.contains_key(operation_id)
                        && !self.interrupts.values().any(|record| record.operation_id
                            == *operation_id
                            && matches!(
                                record.phase,
                                MaintenanceInterruptPhase::InterruptRequested
                                    | MaintenanceInterruptPhase::Abandoned
                            )),
                    "invalid maintenance continuation ownership"
                );
                self.continuations
                    .insert(operation_id.clone(), batch.first_id().to_owned());
            }
            Fact::MaintenanceGate {
                operation_id,
                held,
                checkpoint,
            } => {
                validate_uuid(operation_id)?;
                if *held {
                    ensure!(
                        self.held.is_none() && !self.released.contains(operation_id),
                        "maintenance hold replay in history"
                    );
                    let cp = checkpoint
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("missing maintenance checkpoint"))?;
                    let mut ids = BTreeSet::new();
                    for envelope in &cp.pending {
                        envelope.validate()?;
                        ensure!(
                            ids.insert(envelope.message.id.clone()),
                            "duplicate checkpoint envelope"
                        );
                    }
                    ensure!(!self.uncertain(), "unresolved maintenance input claim");
                    self.checkpoint_order.push(operation_id.clone());
                    self.checkpoints
                        .insert(operation_id.clone(), (**cp).clone());
                    self.held = Some(operation_id.clone());
                } else {
                    ensure!(
                        self.held.as_ref() == Some(operation_id) && checkpoint.is_none(),
                        "invalid maintenance release"
                    );
                    ensure!(
                        !self
                            .interrupts
                            .values()
                            .any(|record| record.operation_id == *operation_id
                                && record.phase == MaintenanceInterruptPhase::InterruptRequested),
                        "release with unknown interrupt outcome"
                    );
                    self.held = None;
                    self.released.insert(operation_id.clone());
                }
            }
            Fact::MaintenanceInputClaim { operation_id } => {
                ensure!(
                    self.held.is_none()
                        && self.released.contains(operation_id)
                        && self
                            .checkpoints
                            .get(operation_id)
                            .is_some_and(|cp| !cp.inputs.is_empty())
                        && self.input_claims.insert(operation_id.clone()),
                    "invalid maintenance input claim"
                );
            }
            Fact::MaintenanceInputRecorded { operation_id } => {
                ensure!(
                    self.input_claims.contains(operation_id)
                        && self.input_recorded.insert(operation_id.clone()),
                    "invalid maintenance input record"
                );
            }
            Fact::MaintenanceInterrupt { interrupt } => {
                validate_uuid(&interrupt.operation_id)?;
                validate_uuid(&interrupt.request_id)?;
                ensure!(!interrupt.turn_id.is_empty(), "empty maintenance turn");
                if let Some(old) = self.interrupts.get(&interrupt.request_id) {
                    ensure!(
                        old.operation_id == interrupt.operation_id
                            && old.turn_id == interrupt.turn_id
                            && old.phase == MaintenanceInterruptPhase::InterruptRequested
                            && match interrupt.phase {
                                MaintenanceInterruptPhase::TerminalObserved =>
                                    interrupt.turn_status.is_some() && interrupt.was_halted,
                                MaintenanceInterruptPhase::AlreadyTerminal =>
                                    interrupt.turn_status.is_some() && !interrupt.was_halted,
                                MaintenanceInterruptPhase::Abandoned =>
                                    interrupt.turn_status.is_none()
                                        && !interrupt.was_halted
                                        && !self.continuations.contains_key(&interrupt.operation_id),
                                MaintenanceInterruptPhase::InterruptRequested => false,
                            }
                            && self.held.as_ref() == Some(&interrupt.operation_id),
                        "conflicting maintenance interrupt history"
                    );
                } else {
                    ensure!(
                        self.held.as_ref() == Some(&interrupt.operation_id),
                        "maintenance interrupt without owned hold"
                    );
                    ensure!(
                        (interrupt.phase == MaintenanceInterruptPhase::InterruptRequested
                            && interrupt.turn_status.is_none()
                            && !interrupt.was_halted)
                            || (interrupt.phase == MaintenanceInterruptPhase::AlreadyTerminal
                                && interrupt.turn_status.is_some()
                                && !interrupt.was_halted),
                        "invalid initial maintenance interrupt"
                    );
                }
                self.interrupts
                    .insert(interrupt.request_id.clone(), interrupt.clone());
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::external_input_record::MaintenanceTurnStatus;
    const OP: &str = "11111111-1111-4111-8111-111111111111";
    const OP2: &str = "22222222-2222-4222-8222-222222222222";
    const REQ: &str = "33333333-3333-4333-8333-333333333333";
    #[test]
    fn cancelled_hook_clears_recording_but_partial_write_stays_uncertain() {
        let uncertain = Arc::new(AtomicBool::new(false));
        drop(RecordingGuard::new(Arc::clone(&uncertain)));
        assert!(!uncertain.load(Ordering::Acquire));
        let mut recording = RecordingGuard::new(Arc::clone(&uncertain));
        recording.writing();
        drop(recording);
        assert!(uncertain.load(Ordering::Acquire));
        let mut recording = RecordingGuard::new(Arc::clone(&uncertain));
        recording.writing();
        recording.complete();
        drop(recording);
        assert!(!uncertain.load(Ordering::Acquire));
    }
    fn hold(operation: &str, with_input: bool) -> Fact {
        Fact::MaintenanceGate {
            operation_id: operation.into(),
            held: true,
            checkpoint: Some(Box::new(MaintenanceCheckpoint {
                pending: Vec::new(),
                inputs: if with_input {
                    vec![serde_json::json!({"fixture": true})]
                } else {
                    Vec::new()
                },
            })),
        }
    }
    fn release(operation: &str) -> Fact {
        Fact::MaintenanceGate {
            operation_id: operation.into(),
            held: false,
            checkpoint: None,
        }
    }
    #[test]
    fn released_operation_cannot_reclaim_or_release_another_hold() {
        let mut state = Maintenance::default();
        state.apply(&hold(OP, false)).unwrap();
        state.apply(&release(OP)).unwrap();
        state.apply(&hold(OP2, false)).unwrap();
        assert!(state.apply(&hold(OP, false)).is_err());
        assert!(state.apply(&release(OP)).is_err());
        assert_eq!(state.held.as_deref(), Some(OP2));
    }
    #[test]
    fn claimed_input_remains_uncertain_until_durable_record() {
        let mut state = Maintenance::default();
        state.apply(&hold(OP, true)).unwrap();
        assert!(
            state
                .apply(&Fact::MaintenanceInputClaim {
                    operation_id: OP.into()
                })
                .is_err()
        );
        state.apply(&release(OP)).unwrap();
        state
            .apply(&Fact::MaintenanceInputClaim {
                operation_id: OP.into(),
            })
            .unwrap();
        assert!(state.blocks_admission());
        assert!(!state.has_inputs());
        assert!(state.apply(&hold(OP2, false)).is_err());
        state
            .apply(&Fact::MaintenanceInputRecorded {
                operation_id: OP.into(),
            })
            .unwrap();
        assert!(!state.blocks_admission());
        assert!(
            state
                .apply(&Fact::MaintenanceInputClaim {
                    operation_id: OP.into()
                })
                .is_err()
        );
    }
    #[test]
    fn checkpoint_order_is_history_order_not_uuid_sort_order() {
        let mut state = Maintenance::default();
        state.apply(&hold(OP2, true)).unwrap();
        state.apply(&release(OP2)).unwrap();
        state.apply(&hold(OP, true)).unwrap();
        assert_eq!(state.checkpoint_order, vec![OP2.to_owned(), OP.to_owned()]);
    }
    #[test]
    fn unknown_interrupt_never_becomes_terminal_by_replaying_hold() {
        let mut state = Maintenance::default();
        state.apply(&hold(OP, false)).unwrap();
        let mut record = MaintenanceInterruptRecord {
            operation_id: OP.into(),
            request_id: REQ.into(),
            turn_id: "turn".into(),
            phase: MaintenanceInterruptPhase::InterruptRequested,
            was_halted: false,
            turn_status: None,
        };
        state
            .apply(&Fact::MaintenanceInterrupt {
                interrupt: record.clone(),
            })
            .unwrap();
        assert!(state.apply(&release(OP)).is_err());
        assert_eq!(
            state.interrupts[REQ].phase,
            MaintenanceInterruptPhase::InterruptRequested
        );
        record.phase = MaintenanceInterruptPhase::TerminalObserved;
        record.was_halted = true;
        record.turn_status = Some(MaintenanceTurnStatus::Interrupted);
        state
            .apply(&Fact::MaintenanceInterrupt {
                interrupt: record.clone(),
            })
            .unwrap();
        assert!(
            state
                .apply(&Fact::MaintenanceInterrupt { interrupt: record })
                .is_err()
        );
    }
    #[test]
    fn maintenance_identity_must_be_canonical_non_nil_uuid() {
        assert!(validate_uuid(OP).is_ok());
        for invalid in [
            "00000000-0000-0000-0000-000000000000",
            "{11111111-1111-4111-8111-111111111111}",
            "AAAAAAAA-1111-4111-8111-111111111111",
            "request",
        ] {
            assert!(validate_uuid(invalid).is_err(), "{invalid}");
        }
    }
}
