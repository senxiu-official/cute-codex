//! Atomic ordered publications for the trusted launch occurrence.
use super::external_input::snapshot;
use super::session::Session;
use crate::context::ExternalInputContext;
use crate::external_input::{InputBoundary, Pending, Runtime, SoonBoundary};
use anyhow::{Result, ensure};
use codex_history::RolloutItem;
use codex_protocol::external_input::Delivery;
use codex_protocol::external_input_record::{Fact, OrderedBatch, Record};
use codex_protocol::external_input_status::{DeliveryState, Status};
use std::sync::Arc;

pub(crate) fn ordered_capacity(runtime: &Runtime) -> Result<(usize, usize)> {
    let mut passive_count = 0usize;
    let mut passive_bytes = 0usize;
    let mut total = runtime.pending.len();
    let mut count = |envelope: &codex_protocol::external_input::Envelope| -> Result<()> {
        if envelope.message.delivery == Delivery::Passive {
            passive_count += 1;
            passive_bytes = passive_bytes.saturating_add(serde_json::to_vec(envelope)?.len());
        }
        Ok(())
    };
    for pending in &runtime.pending {
        count(&pending.envelope)?;
    }
    for (id, reservation) in &runtime.owner_carries {
        if let Some(reservation) = reservation.upgrade()
            && let Some(envelope) = reservation
                .iter()
                .find(|envelope| &envelope.message.id == id)
        {
            count(envelope)?;
            total += 1;
        }
    }
    Ok((
        99usize
            .saturating_sub(passive_count)
            .min(100usize.saturating_sub(total)),
        OrderedBatch::MAX_BYTES.saturating_sub(passive_bytes),
    ))
}

impl Session {
    pub(crate) async fn external_input_batch_capacity(
        &self,
        owner: &str,
        generation: u64,
    ) -> Result<(usize, usize)> {
        let state = self.external_input.lock().await;
        let runtime = state
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("external input disabled"))?;
        ensure!(
            runtime.owner == owner && runtime.runtime_generation == Some(generation),
            "ordered input launch binding mismatch"
        );
        ensure!(
            !runtime.poisoned && runtime.policy_blocked.is_empty(),
            "external input recovery required"
        );
        ordered_capacity(runtime)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "durable publication and boundary membership are atomic"
    )]
    pub(crate) async fn admit_external_input_batch(
        &self,
        batch: OrderedBatch,
    ) -> Result<(Vec<Status>, bool)> {
        self.admit_external_input_batch_with_maintenance(batch, None)
            .await
    }

    pub(crate) async fn admit_external_input_batch_with_maintenance(
        &self,
        batch: OrderedBatch,
        maintenance_operation: Option<&str>,
    ) -> Result<(Vec<Status>, bool)> {
        batch.validate()?;
        if let Some(operation) = maintenance_operation {
            crate::external_input::maintenance::validate_continuation(operation, &batch)?;
        }
        let first = &batch.messages[0];
        let mut state = self.external_input.lock().await;
        let runtime = state
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("external input disabled"))?;
        ensure!(
            first.owner_id == runtime.owner
                && first.thread_id == self.thread_id.to_string()
                && (maintenance_operation.is_some()
                    || runtime.runtime_generation == Some(first.runtime_generation)),
            "ordered input launch binding mismatch"
        );
        ensure!(
            !runtime.poisoned,
            super::maintenance::MaintenanceError::Blocked("history_recovery_required")
        );
        if let Some(known) = runtime.ordered_batches.get(batch.first_id()) {
            let known_operation = runtime
                .maintenance
                .continuations
                .iter()
                .find(|(_, id)| id.as_str() == batch.first_id())
                .map(|(op, _)| op.as_str());
            ensure!(
                known_operation == maintenance_operation,
                super::maintenance::MaintenanceError::Conflict
            );
            ensure!(
                known.notes_at_start == batch.notes_at_start && known.trigger_id == batch.trigger_id
                    && known.messages.len() == batch.messages.len()
                    && known.messages.iter().zip(&batch.messages).all(|(previous, current)| {
                        if current.version == 3 {
                            // Validation covers the digest, including ordered origins and image hashes.
                            current.version == previous.version
                                && current.runtime_generation == previous.runtime_generation
                                && current.semantic_sha256 == previous.semantic_sha256
                        } else {
                            current == previous
                        }
                    }),
                "ordered publication replay differs from original membership, order or mode"
            );
            return Ok((
                batch
                    .messages
                    .iter()
                    .map(|envelope| {
                        snapshot(runtime, &envelope.message.id, &envelope.semantic_sha256)
                    })
                    .collect(),
                false,
            ));
        }
        if let Some(operation) = maintenance_operation {
            ensure!(
                runtime.runtime_generation == Some(first.runtime_generation),
                super::maintenance::MaintenanceError::Conflict
            );
            ensure!(runtime.maintenance.held.as_deref() == Some(operation)
                && !runtime.maintenance.continuations.contains_key(operation)
                && !runtime.maintenance.interrupts.values().any(|record| record.operation_id == operation
                    && matches!(record.phase, codex_protocol::external_input_record::MaintenanceInterruptPhase::InterruptRequested | codex_protocol::external_input_record::MaintenanceInterruptPhase::Abandoned)),
                super::maintenance::MaintenanceError::Conflict);
        }
        ensure!(
            runtime.policy_blocked.is_empty(),
            "receiver canonical byte policy blocks ordered admission"
        );
        for envelope in &batch.messages {
            if let Some(images) = &envelope.message.images {
                crate::external_image::verify(runtime.image_root.as_deref(), images)?;
            }
            ExternalInputContext::new(envelope, runtime.policy)?;
            ensure!(
                snapshot(runtime, &envelope.message.id, &envelope.semantic_sha256).delivery_state
                    == DeliveryState::Unknown,
                "ordered batch overlaps existing admission; query original statuses"
            );
        }
        let (available_members, available_bytes) = ordered_capacity(runtime)?;
        let passive = batch
            .messages
            .iter()
            .filter(|envelope| envelope.message.delivery == Delivery::Passive)
            .collect::<Vec<_>>();
        let bytes = passive
            .iter()
            .try_fold(0usize, |sum, envelope| -> Result<usize> {
                Ok(sum + serde_json::to_vec(envelope)?.len())
            })?;
        if passive.len() > available_members || bytes > available_bytes {
            return Err(crate::ExternalInputPassiveCapacity.into());
        }
        let carries = runtime
            .owner_carries
            .values()
            .filter(|reservation| reservation.strong_count() > 0)
            .count();
        if runtime.pending.len() + carries + batch.messages.len() > 100 {
            return Err(crate::ExternalInputPassiveCapacity.into());
        }
        let revision = runtime
            .dispatch_revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("external input dispatch revision exhausted"))?;
        let active = self.active_turn.lock().await;
        if maintenance_operation.is_some() {
            ensure!(
                active.is_none() && !runtime.paused && !runtime.stopped,
                super::maintenance::MaintenanceError::Conflict
            );
            ensure!(
                self.state
                    .lock()
                    .await
                    .session_configuration
                    .step_settings
                    .collaboration_mode
                    .mode
                    != codex_protocol::config_types::ModeKind::Plan,
                super::maintenance::MaintenanceError::Conflict
            );
        }
        let excluded_turn = active.as_ref().map(|turn| Arc::clone(&turn.turn_state));
        let running_turn = active
            .as_ref()
            .filter(|turn| turn.task.is_some())
            .map(|turn| Arc::clone(&turn.turn_state));
        drop(active);
        let live = self
            .services
            .live_thread
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("external input writer unavailable"))?;
        runtime.poisoned = true;
        let fact = match maintenance_operation {
            Some(operation) => Fact::MaintenanceContinuation {
                operation_id: operation.into(),
                batch: Box::new(batch.clone()),
            },
            None => Fact::OrderedBatchAccepted {
                batch: Box::new(batch.clone()),
            },
        };
        live.append_items(&[RolloutItem::ExternalInput(Record {
            version: 1,
            owner_id: runtime.owner.clone(),
            thread_id: self.thread_id.to_string(),
            fact: fact.clone(),
        })])
        .await?;
        live.flush().await?;
        live.persist_for_read().await?;
        runtime.maintenance.apply(&fact)?;
        let batch = Arc::new(batch);
        runtime
            .ordered_batches
            .insert(batch.first_id().to_owned(), Arc::clone(&batch));
        for envelope in &batch.messages {
            runtime.pending.push(Pending {
                ordered_batch: Some(Arc::clone(&batch)),
                envelope: envelope.clone(),
                running_turn: running_turn.clone(),
                excluded_turn: excluded_turn.clone(),
                exclusive_turn: None,
            });
        }
        runtime.dispatch_revision = revision;
        runtime.poisoned = false;
        Ok((
            batch
                .messages
                .iter()
                .map(|envelope| snapshot(runtime, &envelope.message.id, &envelope.semantic_sha256))
                .collect(),
            true,
        ))
    }
}

impl Runtime {
    pub(crate) fn can_consume_ordered(&self, pending: &Pending, boundary: &SoonBoundary) -> bool {
        let Some(batch) = pending.ordered_batch.as_ref() else {
            return false;
        };
        if self.poisoned
            || !self.policy_blocked.is_empty()
            || self.paused
            || !boundary.accepts_mail
            || boundary.input == InputBoundary::Deferred
            || self.excluded_by_exclusive_turn(pending, Some(&boundary.current))
        {
            return false;
        }
        if batch.notes_at_start
            && !matches!(
                boundary.input,
                InputBoundary::Initial | InputBoundary::InitialDrain
            )
        {
            return false;
        }
        if matches!(
            boundary.input,
            InputBoundary::Initial | InputBoundary::InitialDrain
        ) && pending
            .running_turn
            .as_ref()
            .is_some_and(|running| Arc::ptr_eq(running, &boundary.current))
        {
            return false;
        }
        let after_turn = batch
            .messages
            .iter()
            .any(|envelope| envelope.message.delivery == Delivery::AfterTurn);
        if after_turn
            && pending
                .excluded_turn
                .as_ref()
                .is_some_and(|excluded| Arc::ptr_eq(excluded, &boundary.current))
        {
            return false;
        }
        // An exclusive turn must not steal companions of an unrelated active batch.
        if batch.trigger_id.is_some()
            && self
                .exclusive_turn
                .as_ref()
                .is_some_and(|turn| Arc::ptr_eq(&turn.state, &boundary.current))
        {
            return false;
        }
        true
    }
}
