//! Private, common ExternalInput runtime state. Legacy admission is volatile.
//! Ordered publications persist admission identity separately from context receipts.
mod api;
mod eligibility;
pub(crate) mod maintenance;
pub(crate) use eligibility::InputBoundary;
pub(crate) use eligibility::SoonBoundary;
#[cfg(all(debug_assertions, unix))]
pub(crate) mod probe;
pub(crate) mod recovery;

use codex_protocol::external_input::Envelope;
use codex_protocol::external_input::Recovery;
use codex_protocol::external_input_record::Record;
use std::collections::BTreeMap;

/// A pre-mutation refusal: the caller may release this publication claim.
#[derive(Debug, thiserror::Error)]
#[error("ordered passive capacity exhausted")]
pub struct ExternalInputPassiveCapacity;

/// Exact replay retains the most recent committed publications, not lifetime payloads.
pub(crate) const ORDERED_REPLAY_WINDOW: usize = 64;

pub(crate) struct Pending {
    pub ordered_batch: Option<std::sync::Arc<codex_protocol::external_input_record::OrderedBatch>>,
    pub envelope: Envelope,
    /// Soon arriving after task installation must wait for an input drain.
    pub running_turn: Option<std::sync::Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
    /// Identity of the active/reserved TurnState at after_turn admission.
    pub excluded_turn: Option<std::sync::Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
    /// Exclusive admission: only this reserved turn may consume the item.
    pub exclusive_turn: Option<ExclusiveTurn>,
}

/// A turn reserved by exclusive admission. It consumes its bound item and no
/// other active pending input. A stop_answer turn excludes passive input too.
#[derive(Clone)]
pub(crate) struct ExclusiveTurn {
    pub id: String,
    /// Original binding, retained after the volatile pending entry is consumed.
    pub input: Envelope,
    pub state: std::sync::Arc<tokio::sync::Mutex<crate::state::TurnState>>,
    /// Only this identity may pass the Stop gate, and only in this turn.
    pub stop_answer: Option<codex_protocol::external_input_record::MessageKey>,
}

pub(crate) struct Runtime {
    pub(crate) image_root: Option<std::path::PathBuf>,
    pub maintenance: maintenance::Maintenance,
    pub runtime_generation: Option<u64>,
    pub ordered_batches:
        BTreeMap<String, std::sync::Arc<codex_protocol::external_input_record::OrderedBatch>>,
    pub ordered_committed: std::collections::BTreeSet<String>,
    pub policy: crate::context::CanonicalBytePolicy,
    pub policy_blocked: std::collections::BTreeSet<String>,
    /// One automatic reservation per new admission/retry, including failed turns.
    pub dispatch_revision: u64,
    pub attempted_revision: u64,
    pub retry_exclusions:
        BTreeMap<String, std::sync::Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
    pub changed: tokio::sync::broadcast::Sender<String>,
    pub owner: String,
    pub recovery: Recovery,
    pub pending: Vec<Pending>,
    /// Weak reservations cannot outlive refused, blocked or cancelled owner input.
    pub owner_carries: BTreeMap<String, std::sync::Weak<Vec<Envelope>>>,
    pub paused: bool,
    /// Volatile provenance: only Stop in this process can allow stop_answer.
    /// Ordinary pause and restored gates never acquire this permission.
    pub stopped: bool,
    /// Set before fallible writes. Cancellation and uncertain completion leave
    /// it set, preventing subsequent sampling until strict process recovery.
    pub poisoned: bool,
    pub retries: BTreeMap<String, Record>,
    pub permits: std::collections::BTreeSet<String>,
    /// The reserved or running exclusive turn, if any.
    pub exclusive_turn: Option<ExclusiveTurn>,
}

impl Runtime {
    pub(crate) fn prune_ordered_replays(&mut self) {
        while self.ordered_committed.len() > ORDERED_REPLAY_WINDOW {
            // Receipt ordinals follow durable commit order, independently of IDs
            // and acceptance order. Pending publications never enter this set.
            let oldest = self
                .ordered_committed
                .iter()
                .min_by_key(|id| {
                    self.recovery
                        .messages
                        .get(*id)
                        .map(|found| found.commit.receipt.ordinal)
                })
                .cloned();
            let Some(oldest) = oldest else { break };
            self.ordered_committed.remove(&oldest);
            self.ordered_batches.remove(&oldest);
        }
    }

    /// The caller holds the input fence, runtime and active-turn locks. Recovery
    /// receives a commit only after its canonical pair has crossed the read barrier.
    pub(crate) fn can_checkpoint_exclusive(
        &self,
        active: Option<&crate::state::ActiveTurn>,
        thread_id: &str,
    ) -> bool {
        if self
            .pending
            .iter()
            .any(|pending| pending.exclusive_turn.is_some())
        {
            return false;
        }
        let Some(bound) = &self.exclusive_turn else {
            return true;
        };
        let Some(active) = active else {
            return false;
        };
        let Some(task) = &active.task else {
            return false;
        };
        bound.stop_answer.is_none()
            && task.kind == crate::state::TaskKind::Regular
            && active.turn_id.as_deref() == Some(bound.id.as_str())
            && task.turn_context.sub_id == bound.id
            && std::sync::Arc::ptr_eq(&active.turn_state, &bound.state)
            && bound.input.owner_id == self.owner
            && bound.input.thread_id == thread_id
            && self
                .recovery
                .messages
                .get(&bound.input.message.id)
                .is_some_and(|found| {
                    found.commit.envelope == bound.input && found.commit.receipt.turn_id == bound.id
                })
    }

    pub(crate) fn has_dispatch_work(&self) -> bool {
        !self.poisoned
            && !self.maintenance.blocks_admission()
            && self.policy_blocked.is_empty()
            && ((!self.paused && self.maintenance.has_inputs())
                || (!self.paused
                    && self.pending.iter().any(|pending| {
                        pending.exclusive_turn.is_none()
                            && pending.envelope.message.delivery.is_active()
                    }))
                || self.recovery.messages.iter().any(|(id, found)| {
                    matches!(
                        found.processing,
                        codex_protocol::external_input::Processing::Pending(_)
                    ) && (!self.paused || self.permits.contains(id))
                }))
    }

    /// True if `pending` must not join the turn whose state is `current`: a
    /// bound item joins only its own turn, and an exclusive turn takes no
    /// other active item.
    pub(crate) fn excluded_by_exclusive_turn(
        &self,
        pending: &Pending,
        current: Option<&std::sync::Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
    ) -> bool {
        let is_current = |turn: &ExclusiveTurn| {
            current.is_some_and(|current| std::sync::Arc::ptr_eq(&turn.state, current))
        };
        match &pending.exclusive_turn {
            Some(bound) => !is_current(bound),
            None => {
                (pending.envelope.message.delivery.is_active()
                    || self
                        .exclusive_turn
                        .as_ref()
                        .is_some_and(|turn| turn.stop_answer.is_some()))
                    && self.exclusive_turn.as_ref().is_some_and(is_current)
            }
        }
    }

    /// Gate permission is scoped to the exact reserved turn and message, not a
    /// retry permit or a temporary global reopening.
    pub(crate) fn stop_answer_key(
        &self,
        current: Option<&std::sync::Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
    ) -> Option<&codex_protocol::external_input_record::MessageKey> {
        self.exclusive_turn
            .as_ref()
            .filter(|turn| {
                current.is_some_and(|current| std::sync::Arc::ptr_eq(&turn.state, current))
            })
            .and_then(|turn| turn.stop_answer.as_ref())
    }

    pub(crate) fn processing_allowed(
        &self,
        id: &str,
        current: Option<&std::sync::Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
    ) -> bool {
        if self.maintenance.blocks_admission() {
            return false;
        }
        if let Some(key) = self.stop_answer_key(current) {
            return key.message_id == id && (!self.paused || self.stopped);
        }
        !self.paused || self.permits.contains(id)
    }

    /// Pending admissions plus unfinished committed obligations.
    pub(crate) fn admission_load(&self) -> usize {
        self.pending.len()
            + self
                .owner_carries
                .values()
                .filter(|entry| entry.strong_count() > 0)
                .count()
            + self
                .recovery
                .messages
                .values()
                .filter(|found| {
                    !matches!(
                        found.processing,
                        codex_protocol::external_input::Processing::None
                            | codex_protocol::external_input::Processing::OutputObserved(_)
                    )
                })
                .count()
    }
}
