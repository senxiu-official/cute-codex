use codex_history::RolloutItem;
use codex_protocol::external_input::Error;
use codex_protocol::external_input::HistoryEntry;
use codex_protocol::external_input::ProcessingPhase;
use codex_protocol::external_input::ProcessingRecord;
use codex_protocol::external_input::Recovery;
use codex_protocol::external_input::recover;
use codex_protocol::external_input_record::Fact;
use codex_protocol::external_input_record::Record;
use codex_protocol::protocol::EventMsg;

pub(crate) struct Restored {
    pub maintenance: super::maintenance::Maintenance,
    pub recovery: Recovery,
    pub paused: bool,
    pub permits: std::collections::BTreeSet<String>,
    pub ordered_batches: std::collections::BTreeMap<
        String,
        std::sync::Arc<codex_protocol::external_input_record::OrderedBatch>,
    >,
    pub ordered_committed: std::collections::BTreeSet<String>,
}

fn processing(record: &Record) -> Option<ProcessingRecord> {
    let (key, processing) = match &record.fact {
        Fact::Claim { key, attempt_id } => (
            key,
            ProcessingPhase::Claim {
                attempt_id: *attempt_id,
            },
        ),
        Fact::Output { key, attempt_id } => (
            key,
            ProcessingPhase::Output {
                attempt_id: *attempt_id,
            },
        ),
        Fact::Hold {
            key,
            attempt_id,
            reason,
        } => (
            key,
            ProcessingPhase::Hold {
                attempt_id: *attempt_id,
                reason: reason.clone(),
            },
        ),
        Fact::Retry {
            key,
            expected_attempt_id,
            retry_id,
        } => (
            key,
            ProcessingPhase::Retry {
                expected_attempt_id: *expected_attempt_id,
                retry_id: retry_id.clone(),
            },
        ),
        Fact::MaintenanceGate { .. }
        | Fact::MaintenanceInputClaim { .. }
        | Fact::MaintenanceInputRecorded { .. }
        | Fact::MaintenanceInterrupt { .. }
        | Fact::MaintenanceContinuation { .. }
        | Fact::Commit { .. }
        | Fact::DispatchGate { .. }
        | Fact::OrderedBatchAccepted { .. }
        | Fact::OrderedBatchCommitted { .. } => return None,
    };
    Some(ProcessingRecord {
        version: record.version,
        owner_id: record.owner_id.clone(),
        thread_id: record.thread_id.clone(),
        message_id: key.message_id.clone(),
        semantic_sha256: key.semantic_sha256.clone(),
        processing,
    })
}

/// Caller must supply the complete, strictly parsed native history. In particular,
/// the ordinary tolerant rollout reader's discarded parse errors are not absence.
pub(crate) fn restore(owner: &str, thread: &str, items: &[RolloutItem]) -> Result<Restored, Error> {
    let (ordered_batches, ordered_committed) = ordered_history(owner, thread, items)?;
    let processing: Vec<_> = items
        .iter()
        .map(|item| match item {
            RolloutItem::ExternalInput(record) => processing(record),
            _ => None,
        })
        .collect();
    let mut maintenance = super::maintenance::Maintenance::default();
    let mut entries = Vec::with_capacity(items.len());
    let mut turn_id = "";
    let mut paused = false;
    let mut permits = std::collections::BTreeSet::new();
    let mut retries = std::collections::BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        entries.push(match item {
            RolloutItem::ExternalInput(record) => {
                if record.version != 1 {
                    return Err(Error::Version);
                }
                if record.owner_id != owner || record.thread_id != thread {
                    return Err(Error::Conflict);
                }
                maintenance
                    .apply(&record.fact)
                    .map_err(|_| Error::Corrupt)?;
                match &record.fact {
                    Fact::MaintenanceGate { .. }
                    | Fact::MaintenanceInputClaim { .. }
                    | Fact::MaintenanceInputRecorded { .. }
                    | Fact::MaintenanceInterrupt { .. } => HistoryEntry::Other,
                    Fact::MaintenanceContinuation { .. } => HistoryEntry::Other,
                    Fact::Commit { commit } => HistoryEntry::Commit(commit),
                    Fact::OrderedBatchAccepted { .. } | Fact::OrderedBatchCommitted { .. } => {
                        HistoryEntry::Other
                    }
                    Fact::DispatchGate { paused: next, .. } => {
                        paused = *next;
                        if paused {
                            permits.clear();
                        }
                        HistoryEntry::Other
                    }
                    fact => {
                        match fact {
                            Fact::Retry { key, retry_id, .. }
                                if retries.insert(retry_id.clone()) =>
                            {
                                permits.insert(key.message_id.clone());
                            }
                            Fact::Claim { key, .. } => {
                                permits.remove(&key.message_id);
                            }
                            _ => {}
                        }
                        HistoryEntry::Processing(processing[index].as_ref().ok_or(Error::Corrupt)?)
                    }
                }
            }
            RolloutItem::ResponseItem(envelope) => HistoryEntry::Item {
                item: &envelope.item,
                turn_id,
            },
            RolloutItem::EventMsg { event: EventMsg::TurnStarted(event), .. } => {
                turn_id = &event.turn_id;
                HistoryEntry::Other
            }
            RolloutItem::EventMsg { event: EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_), .. } => {
                turn_id = "";
                HistoryEntry::Other
            }
            _ => HistoryEntry::Other,
        });
    }
    Ok(Restored {
        maintenance,
        recovery: recover(owner, thread, &entries)?,
        paused,
        permits,
        ordered_batches,
        ordered_committed,
    })
}

/// Validate a complete source snapshot before any fork/rollback filtering.
pub(crate) fn ensure_migration_allowed(items: &[RolloutItem]) -> Result<(), Error> {
    let Some(record) = items.iter().find_map(|item| {
        if let RolloutItem::ExternalInput(record) = item {
            Some(record)
        } else {
            None
        }
    }) else {
        return Ok(());
    };
    let restored = restore(&record.owner_id, &record.thread_id, items)?;
    let checkpoint_pending = restored
        .maintenance
        .checkpoint_order
        .last()
        .is_some_and(|id| {
            restored.maintenance.checkpoints[id]
                .pending
                .iter()
                .any(|envelope| {
                    !restored
                        .recovery
                        .messages
                        .contains_key(&envelope.message.id)
                })
        });
    if checkpoint_pending || restored.maintenance.held.is_some() || restored.maintenance.has_inputs() || restored.maintenance.uncertain() || restored.maintenance.interrupts.values().any(|r| r.phase == codex_protocol::external_input_record::MaintenanceInterruptPhase::InterruptRequested) || restored
        .ordered_batches
        .keys()
        .any(|id| !restored.ordered_committed.contains(id))
        || restored.recovery.messages.values().any(|found| {
            !matches!(
                found.processing,
                codex_protocol::external_input::Processing::None
                    | codex_protocol::external_input::Processing::OutputObserved(_)
            )
        })
    {
        return Err(Error::Invalid("unfinished external input migration"));
    }
    Ok(())
}

/// Validate a complete source snapshot for a conversation fork.
///
/// A fork child is never bound to the source's ExternalInput owner and its history is copied
/// without ledger facts ([`strip_fork_ledger`]), so the source's unfinished obligations stay with
/// the source. The ledger must still be readable: corrupt, conflicting or unknown-version facts
/// are errors.
pub(crate) fn ensure_fork_allowed(items: &[RolloutItem]) -> Result<(), Error> {
    let Some(record) = items.iter().find_map(|item| {
        if let RolloutItem::ExternalInput(record) = item {
            Some(record)
        } else {
            None
        }
    }) else {
        return Ok(());
    };
    restore(&record.owner_id, &record.thread_id, items).map(|_| ())
}

/// Drop the source's ExternalInput ledger facts from a fork child's history, like subagent
/// spawn does. Returns how many items were removed.
pub(crate) fn strip_fork_ledger(items: &mut Vec<RolloutItem>) -> usize {
    let before = items.len();
    items.retain(|item| !matches!(item, RolloutItem::ExternalInput(_)));
    before - items.len()
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;

type OrderedHistory = (
    std::collections::BTreeMap<
        String,
        std::sync::Arc<codex_protocol::external_input_record::OrderedBatch>,
    >,
    std::collections::BTreeSet<String>,
);

fn ordered_history(
    owner: &str,
    thread: &str,
    items: &[RolloutItem],
) -> Result<OrderedHistory, Error> {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::sync::Arc;
    let mut batches = BTreeMap::new();
    let mut committed = BTreeSet::new();
    let mut members = BTreeSet::new();
    let mut allowed_commit_indices = BTreeSet::new();
    let mut prior_commits = BTreeSet::new();
    let mut replay_order = VecDeque::new();
    for (index, item) in items.iter().enumerate() {
        let RolloutItem::ExternalInput(record) = item else {
            continue;
        };
        if record.version != 1 {
            return Err(Error::Version);
        }
        if record.owner_id != owner || record.thread_id != thread {
            return Err(Error::Conflict);
        }
        match &record.fact {
            Fact::OrderedBatchAccepted { batch } | Fact::MaintenanceContinuation { batch, .. } => {
                batch.validate()?;
                if batches.contains_key(batch.first_id()) {
                    return Err(Error::Conflict);
                }
                for envelope in &batch.messages {
                    if envelope.owner_id != owner
                        || envelope.thread_id != thread
                        || prior_commits.contains(envelope.message.id.as_str())
                        || !members.insert(envelope.message.id.as_str())
                    {
                        return Err(Error::Conflict);
                    }
                }
                // Borrow from the already loaded rollout; clone only the retained
                // replay window and unresolved publications after full validation.
                batches.insert(batch.first_id(), batch.as_ref());
            }
            Fact::OrderedBatchCommitted { first_message_id } => {
                let batch = batches
                    .get(first_message_id.as_str())
                    .ok_or(Error::Corrupt)?;
                if !committed.insert(first_message_id.clone()) {
                    return Err(Error::Conflict);
                }
                let mut turn = None;
                for (offset, envelope) in batch.messages.iter().enumerate() {
                    let position = index + 1 + 2 * offset;
                    let Some(RolloutItem::ExternalInput(pair)) = items.get(position) else {
                        return Err(Error::Corrupt);
                    };
                    let Fact::Commit { commit } = &pair.fact else {
                        return Err(Error::Corrupt);
                    };
                    if commit.envelope != *envelope
                        || pair.owner_id != owner
                        || pair.thread_id != thread
                    {
                        return Err(Error::Conflict);
                    }
                    if turn
                        .as_ref()
                        .is_some_and(|turn| *turn != commit.receipt.turn_id)
                    {
                        return Err(Error::Corrupt);
                    }
                    turn = Some(commit.receipt.turn_id.clone());
                    let Some(RolloutItem::ResponseItem(item)) = items.get(position + 1) else {
                        return Err(Error::Corrupt);
                    };
                    if item.item != envelope.response_item()? {
                        return Err(Error::Corrupt);
                    }
                    allowed_commit_indices.insert(position);
                }
                replay_order.push_back(first_message_id.as_str());
                if replay_order.len() > super::ORDERED_REPLAY_WINDOW {
                    let expired = replay_order.pop_front().ok_or(Error::Corrupt)?;
                    batches.remove(expired);
                    committed.remove(expired);
                }
            }
            Fact::Commit { commit } => {
                if members.contains(commit.envelope.message.id.as_str())
                    && !allowed_commit_indices.remove(&index)
                {
                    return Err(Error::Corrupt);
                }
                prior_commits.insert(commit.envelope.message.id.as_str());
            }
            _ => {}
        }
    }
    Ok((
        batches
            .into_iter()
            .map(|(id, batch)| (id.to_owned(), Arc::new(batch.clone())))
            .collect(),
        committed,
    ))
}
