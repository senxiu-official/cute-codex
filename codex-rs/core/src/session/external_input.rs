use super::session::Session;
use super::turn_context::TurnContext;
use crate::context::ExternalInputContext;
use crate::external_input::InputBoundary;
use crate::external_input::Pending;
use crate::external_input::Runtime;
use crate::external_input::recovery::restore;
use crate::stream_events_utils::mark_thread_memory_mode_polluted_if_external_context;
use anyhow::Result;
use anyhow::ensure;
use codex_history::RolloutItem;
use codex_protocol::external_input::Commit;
use codex_protocol::external_input::Delivery;
use codex_protocol::external_input::Envelope;
use codex_protocol::external_input::HoldReason;
use codex_protocol::external_input::Processing;
use codex_protocol::external_input::Receipt;
use codex_protocol::external_input::Recovered;
use codex_protocol::external_input::SourceKind;
use codex_protocol::external_input_record::Fact;
use codex_protocol::external_input_record::Record;
use codex_protocol::external_input_status::DeliveryState;
use codex_protocol::external_input_status::Status;
use codex_protocol::protocol::TruncationPolicy;
use codex_rollout::RolloutRecorder;
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) struct ExternalImageOutputs {
    pub(crate) replacements: Vec<(usize, codex_protocol::models::ResponseItem)>,
    pub(crate) unavailable: std::collections::BTreeSet<String>,
}

fn is_pending_identity_state(envelope: &Envelope) -> bool {
    let message = &envelope.message;
    message.delivery == Delivery::Passive
        && message.source.kind == SourceKind::Service
        && message.source.id == "cutex-agent-identity"
        && message.event_type == "agent_identity"
        && message.images.is_none()
        && message.id.strip_prefix("agent-identity-")
            .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok())
}

impl Session {
    // Keep the durable canonical item text-only. Resolve only authoritative
    // ledger entries in the final model request, never in transcript or audit.
    pub(crate) async fn external_image_outputs(
        &self,
        input: &[codex_protocol::models::ResponseItem],
        supports_images: bool,
    ) -> Result<ExternalImageOutputs> {
        use codex_protocol::models::ResponseItem;
        let mut outputs = ExternalImageOutputs { replacements: Vec::new(), unavailable: Default::default() };
        let state = self.external_input.lock().await;
        let Some(runtime) = state.as_ref() else { return Ok(outputs); };
        let mut work = Vec::new();
        for (index, item) in input.iter().enumerate() {
            let ResponseItem::FunctionCallOutput { id: Some(id), .. } = item else {continue;};
            let Some(found) = runtime.recovery.messages.get(&id.to_string()) else {continue;};
            let envelope = &found.commit.envelope;
            if let Some(images) = &envelope.message.images && *item == envelope.response_item()? {
                work.push((index, id.to_string(), item.clone(), images.clone()));
            }
        }
        if work.is_empty() { return Ok(outputs); }
        let root = runtime.image_root.clone();
        drop(state);
        tokio::task::spawn_blocking(move || {
            for (index, id, mut item, images) in work {
                if crate::external_image::project(root.as_deref(), &images, &mut item, supports_images).is_err() {
                    crate::external_image::mark_unavailable(&mut item, &images);
                    outputs.unavailable.insert(id);
                }
                outputs.replacements.push((index, item));
            }
            Ok(outputs)
        }).await?
    }

    /// Also guards compaction, which can sample before the regular input boundary.
    pub(crate) async fn ensure_external_input_policy_allows_sampling(&self) -> Result<()> {
        let state = self.external_input.lock().await;
        if let Some(runtime) = state.as_ref() {
            ensure!(
                !runtime.poisoned,
                "external input recovery required before sampling"
            );
            ensure!(
                runtime.policy_blocked.is_empty(),
                "receiver canonical byte policy blocks restored history; adjust trusted launch policy and restart"
            );
        }
        Ok(())
    }

    /// Canonical ExternalInput items that compaction must keep verbatim.
    ///
    /// These are the inputs of the compacting turn (committed with its turn id: the input that
    /// started it and any delivered while it runs) plus obligations that are still pending or
    /// claimed. Without them the model's latest visible input after compaction would be an older
    /// user message. Earlier, already processed events may be summarized away like tool output.
    /// The items are byte-identical to the ledger's canonical items, so claim validation and the
    /// boundary's missing-item restore keep recognizing them.
    pub(crate) async fn external_input_items_retained_by_compaction(
        &self,
        turn_id: &str,
    ) -> Vec<codex_protocol::models::ResponseItem> {
        let state = self.external_input.lock().await;
        let Some(runtime) = state.as_ref() else {
            return Vec::new();
        };
        let mut retained = runtime
            .recovery
            .messages
            .values()
            .filter(|found| {
                found.commit.receipt.turn_id == turn_id
                    || matches!(
                        found.processing,
                        Processing::Pending(_) | Processing::Claimed(_)
                    )
            })
            .collect::<Vec<_>>();
        retained.sort_unstable_by_key(|found| found.commit.receipt.ordinal);
        retained
            .into_iter()
            .filter_map(|found| found.commit.envelope.response_item().ok())
            .collect()
    }

    /// Called by the trusted launch owner before exposing the loaded thread.
    /// This never creates or resumes a thread or infers an owner from input text.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "publication must wait for complete recovery while admission remains excluded"
    )]
    #[cfg(test)]
    pub(crate) async fn bind_external_input(
        &self, owner: &str, policy: crate::context::CanonicalBytePolicy, runtime_generation: Option<u64>,
    ) -> Result<()> {
        self.bind_external_input_with_images(owner, policy, runtime_generation, None).await
    }

    pub(crate) async fn bind_external_input_with_images(
        &self,
        owner: &str,
        policy: crate::context::CanonicalBytePolicy,
        runtime_generation: Option<u64>,
        image_root: Option<std::path::PathBuf>,
    ) -> Result<()> {
        let mut state = self.external_input.lock().await;
        if let Some(runtime) = state.as_ref() {
            ensure!(
                runtime.owner == owner && !runtime.poisoned,
                "external input unavailable"
            );
            return Ok(());
        }
        let live = self
            .services
            .live_thread
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("external input requires persistent history"))?;
        let path = live
            .local_rollout_path()
            .await?
            .ok_or_else(|| anyhow::anyhow!("external input requires local history"))?;
        let (items, thread_id) = RolloutRecorder::load_external_input_history(&path).await?;
        ensure!(
            thread_id == Some(self.thread_id),
            "unreadable external input history"
        );
        let mut restored = restore(owner, &self.thread_id.to_string(), &items)?;
        let retries = items
            .iter()
            .filter_map(|item| match item {
                RolloutItem::ExternalInput(record) => match &record.fact {
                    Fact::Retry { retry_id, .. } => Some((retry_id.clone(), record.clone())),
                    _ => None,
                },
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        // Current policy is not history validity or receipt identity. Keep
        // historical receipts readable, but stop sampling until trusted restart
        // selects a policy that permits all recorded canonical external items.
        let mut policy_blocked = std::collections::BTreeSet::new();
        let mut history = self.state.lock().await;
        // Retained items stay in place; append only missing canonical items in
        // receipt order. This does not recreate their pre-compaction positions.
        let mut ordered = restored.recovery.messages.iter_mut().collect::<Vec<_>>();
        ordered.sort_unstable_by_key(|(_, found)| found.commit.receipt.ordinal);
        for (id, found) in ordered {
            let item = match ExternalInputContext::new(&found.commit.envelope, policy) {
                Ok(context) => context.into_response_item(),
                Err(codex_protocol::external_input::Error::Invalid(
                    "receiver canonical byte policy exceeded",
                )) => {
                    policy_blocked.insert(id.clone());
                    if let Processing::Pending(attempt) = found.processing {
                        self.write_external_input_fact(
                            owner,
                            Fact::Hold {
                                key: codex_protocol::external_input_record::MessageKey {
                                    message_id: id.clone(),
                                    semantic_sha256: found.commit.envelope.semantic_sha256.clone(),
                                },
                                attempt_id: attempt,
                                reason: HoldReason::CanonicalSizePolicy,
                            },
                        )
                        .await?;
                        found.processing =
                            Processing::Held(attempt, HoldReason::CanonicalSizePolicy);
                    }
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if matches!(found.processing, Processing::Pending(_))
                && !history.history.raw_items().any(|old| old == &item)
            {
                history.history.record_items(
                    std::iter::once(&item),
                    TruncationPolicy::Bytes(serde_json::to_vec(&item)?.len()),
                );
            }
        }
        drop(history);
        let mut ordered_pending = Vec::new();
        let mut held = false;
        let mut checkpoint_batches = std::collections::BTreeSet::new();
        for item in &items {
            match item {
                RolloutItem::ExternalInput(Record {
                    fact: Fact::MaintenanceGate { held: value, .. },
                    ..
                }) => held = *value,
                RolloutItem::ExternalInput(Record {
                    fact:
                        Fact::OrderedBatchAccepted { batch }
                        | Fact::MaintenanceContinuation { batch, .. },
                    ..
                }) if held => {
                    checkpoint_batches.insert(batch.first_id());
                }
                _ => {}
            }
        }
        for id in
            items.iter().filter_map(|item| match item {
                RolloutItem::ExternalInput(Record {
                    fact:
                        Fact::OrderedBatchAccepted { batch }
                        | Fact::MaintenanceContinuation { batch, .. },
                    ..
                }) => Some(batch.first_id()),
                _ => None,
            })
        {
            // A validated old committed publication may be outside the replay cache.
            let Some(batch) = restored.ordered_batches.get(id) else {
                continue;
            };
            if !restored.ordered_committed.contains(id)
                && (runtime_generation == Some(batch.messages[0].runtime_generation)
                    || checkpoint_batches.contains(id))
            {
                for envelope in &batch.messages {
                    ordered_pending.push(Pending {
                        ordered_batch: Some(Arc::clone(batch)),
                        envelope: envelope.clone(),
                        running_turn: None,
                        excluded_turn: None,
                        exclusive_turn: None,
                    });
                }
            }
        }
        // A durable maintenance checkpoint is the sole authority for carrying
        // unconsumed admissions across launch generations. Never rewrite identities.
        let mut restored_owner_carries = BTreeMap::new();
        for (operation, checkpoint) in &restored.maintenance.checkpoints {
            for envelope in &checkpoint.pending {
                ensure!(
                    envelope.owner_id == owner && envelope.thread_id == self.thread_id.to_string(),
                    "maintenance checkpoint binding mismatch"
                );
            }
            let mut retained = Vec::new();
            for value in &checkpoint.inputs {
                let input = super::maintenance::decode_input(value)?;
                if let super::TurnInput::UserInput { metadata, .. } = &input {
                    if let Some(carries) = &metadata.owner_carries {
                        for envelope in carries.iter() {
                            ensure!(
                                envelope.owner_id == owner
                                    && envelope.thread_id == self.thread_id.to_string(),
                                "maintenance carries binding mismatch"
                            );
                            if let Some(found) =
                                restored.recovery.messages.get(&envelope.message.id)
                            {
                                ensure!(
                                    found.commit.envelope == *envelope,
                                    "maintenance carrier identity conflict"
                                );
                            } else if !restored.maintenance.input_recorded.contains(operation) {
                                ensure!(
                                    restored_owner_carries
                                        .insert(
                                            envelope.message.id.clone(),
                                            Arc::downgrade(carries)
                                        )
                                        .is_none(),
                                    "duplicate maintenance carrier reservation"
                                );
                            }
                        }
                    }
                }
                retained.push(input);
            }
            if !restored.maintenance.input_recorded.contains(operation) {
                restored
                    .maintenance
                    .retained_inputs
                    .insert(operation.clone(), retained);
            }
        }
        if let Some(operation) = restored.maintenance.checkpoint_order.last() {
            let mut checkpoint_pending = Vec::new();
            for envelope in &restored.maintenance.checkpoints[operation].pending {
                if let Some(found) = restored.recovery.messages.get(&envelope.message.id) {
                    ensure!(
                        found.commit.envelope == *envelope,
                        "maintenance checkpoint identity conflict"
                    );
                    continue;
                }
                let ordered_batch = restored
                    .ordered_batches
                    .values()
                    .find(|batch| {
                        batch
                            .messages
                            .iter()
                            .any(|member| member.message.id == envelope.message.id)
                    })
                    .cloned();
                if let Some(batch) = &ordered_batch {
                    ensure!(
                        batch.messages.iter().any(|member| member == envelope),
                        "maintenance ordered identity conflict"
                    );
                    ensure!(
                        !restored.ordered_committed.contains(batch.first_id()),
                        "maintenance ordered commit is incomplete"
                    );
                }
                ordered_pending
                    .retain(|pending| pending.envelope.message.id != envelope.message.id);
                checkpoint_pending.push(Pending {
                    envelope: envelope.clone(),
                    ordered_batch,
                    running_turn: None,
                    excluded_turn: None,
                    exclusive_turn: None,
                });
            }
            checkpoint_pending.extend(ordered_pending);
            ordered_pending = checkpoint_pending;
        }
        self.maintenance_execution
            .set_held(restored.maintenance.blocks_admission());
        *state = Some(Runtime {
            image_root,
            maintenance: restored.maintenance,
            runtime_generation,
            ordered_batches: restored.ordered_batches,
            ordered_committed: restored.ordered_committed,
            policy,
            policy_blocked,
            dispatch_revision: 1,
            attempted_revision: 0,
            retry_exclusions: BTreeMap::new(),
            changed: tokio::sync::broadcast::channel(100).0,
            owner: owner.to_owned(),
            work: crate::external_input::ReceiptWork::restored(&restored.recovery),
            recovery: restored.recovery,
            pending: ordered_pending,
            owner_carries: restored_owner_carries,
            paused: restored.paused,
            automatic_turns_held: std::env::var("CUTEX_START_AUTOMATIC_TURNS_HELD").as_deref()
                == Ok("1"),
            automatic_gate_revision: uuid::Uuid::new_v4(),
            stopped: false,
            poisoned: false,
            retries,
            permits: restored.permits,
            exclusive_turn: None,
        });
        Ok(())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "status must observe one recovered state and its effective mode"
    )]
    pub(crate) async fn external_input_status(
        &self,
        owner: &str,
        id: &str,
        digest: &str,
    ) -> Result<Status> {
        let state = self.external_input.lock().await;
        let runtime = state
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("external input disabled"))?;
        ensure!(
            runtime.owner == owner && !runtime.poisoned,
            "external input recovery required"
        );
        let mut status = snapshot(runtime, id, digest);
        if status.processing.state
            == codex_protocol::external_input_status::ProcessingState::Pending
            && self
                .state
                .lock()
                .await
                .session_configuration
                .step_settings
                .collaboration_mode
                .mode
                == codex_protocol::config_types::ModeKind::Plan
        {
            status.processing =
                (&Processing::Held(status.processing.attempt_id, HoldReason::PlanMode)).into();
        }
        Ok(status)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "duplicate validation, receiver policy and admission must remain atomic"
    )]
    pub(crate) async fn admit_external_input(&self, envelope: Envelope) -> Result<(Status, bool)> {
        envelope.validate()?;
        ensure!(
            envelope.thread_id == self.thread_id.to_string(),
            "external input thread mismatch"
        );
        let mut state = self.external_input.lock().await;
        let runtime = state
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("external input disabled"))?;
        ensure!(
            runtime.owner == envelope.owner_id && !runtime.poisoned,
            "external input recovery required"
        );
        let found = snapshot(runtime, &envelope.message.id, &envelope.semantic_sha256);
        if found.delivery_state != DeliveryState::Unknown {
            return Ok((found, false));
        }
        ensure!(
            !runtime.maintenance.blocks_admission(),
            "maintenance gate holds volatile admission"
        );
        ensure!(
            runtime.policy_blocked.is_empty(),
            "receiver canonical byte policy blocks restored history; adjust trusted launch policy and restart"
        );
        if let Some(images) = &envelope.message.images {
            crate::external_image::verify(runtime.image_root.as_deref(), images)?;
        }
        ExternalInputContext::new(&envelope, runtime.policy)?;
        ensure!(runtime.admission_load() < 100, "external input overloaded");
        let id = envelope.message.id.clone();
        let digest = envelope.semantic_sha256.clone();
        runtime.dispatch_revision = runtime
            .dispatch_revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("external input dispatch revision exhausted"))?;
        // Linearize admission with the active/reserved-turn snapshot. The
        // runtime lock keeps concurrent admissions in this same order.
        let active = self.active_turn.lock().await;
        let excluded_turn = active.as_ref().map(|turn| Arc::clone(&turn.turn_state));
        let running_turn = active
            .as_ref()
            .filter(|turn| turn.task.is_some())
            .map(|turn| Arc::clone(&turn.turn_state));
        if is_pending_identity_state(&envelope) {
            // Ordinary admission is volatile until context is saved. A newer
            // identity replaces only an unconsumed identity on this occurrence.
            runtime.pending.retain(|pending| {
                pending.ordered_batch.is_some()
                    || pending.envelope.runtime_generation != envelope.runtime_generation
                    || !is_pending_identity_state(&pending.envelope)
            });
        }
        runtime.pending.push(Pending {
            ordered_batch: None,
            envelope,
            running_turn,
            excluded_turn,
            exclusive_turn: None,
        });
        drop(active);
        Ok((snapshot(runtime, &id, &digest), true))
    }

    /// Only a regular turn's safe input boundary calls this method. The durable
    /// pair precedes publication; ordinary best-effort record helpers are not used.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "pair flush and context publication must serialize against admission, status and interruption"
    )]
    pub(crate) async fn consume_external_input(
        &self,
        turn: &TurnContext,
        boundary: InputBoundary,
    ) -> Result<()> {
        let current_turn = self
            .active_turn
            .lock()
            .await
            .as_ref()
            .map(|turn| Arc::clone(&turn.turn_state));
        let mut state = self.external_input.lock().await;
        let Some(runtime) = state.as_mut() else {
            return Ok(());
        };
        ensure!(
            !runtime.poisoned,
            "external input recovery required before sampling"
        );
        if runtime.maintenance.blocks_admission() {
            return Ok(());
        }
        ensure!(
            runtime.policy_blocked.is_empty(),
            "receiver canonical byte policy blocks restored history; adjust trusted launch policy and restart"
        );
        let soon_boundary = self.external_input_soon_boundary(turn, boundary).await;
        self.services
            .live_thread
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("external input writer unavailable"))?;
        // A compaction summary is not the canonical input. Restore only released
        // pending obligations; held uncertain/no-output items require explicit retry.
        // Use the same missing-item placement rule as bind/resume.
        for (id, found) in runtime.pending_receipts() {
            if !runtime.processing_allowed(id, current_turn.as_ref())
                || runtime
                    .retry_exclusions
                    .get(id)
                    .zip(current_turn.as_ref())
                    .is_some_and(|(excluded, current)| Arc::ptr_eq(excluded, current))
            {
                continue;
            }
            let item = ExternalInputContext::new(&found.commit.envelope, runtime.policy)?
                .into_response_item();
            let mut history = self.state.lock().await;
            if !history.history.raw_items().any(|old| old == &item) {
                history.history.record_items(
                    std::iter::once(&item),
                    TruncationPolicy::Bytes(serde_json::to_vec(&item)?.len()),
                );
            }
        }
        let mut index = 0;
        // A retry permit belongs to an existing A4 item above. It never
        // authorizes new admission-to-context, including passive messages.
        while index < runtime.pending.len() {
            let pending = &runtime.pending[index];
            if let Some(batch) = pending.ordered_batch.clone() {
                let count = batch.messages.len();
                ensure!(
                    pending.envelope.message.id == batch.first_id()
                        && runtime
                            .pending
                            .get(index..index + count)
                            .is_some_and(|members| members
                                .iter()
                                .zip(&batch.messages)
                                .all(|(pending, envelope)| pending.envelope == *envelope)),
                    "ordered pending membership corrupted"
                );
                if soon_boundary
                    .as_ref()
                    .is_some_and(|boundary| runtime.can_consume_ordered(pending, boundary))
                {
                    self.persist_external_input_group(
                        runtime,
                        turn,
                        batch.messages.clone(),
                        Some(batch.first_id().to_owned()),
                    )
                    .await?;
                    runtime.pending.drain(index..index + count);
                } else {
                    index += count;
                }
                continue;
            }
            if runtime.paused
                && !(runtime.stopped
                    && runtime
                        .stop_answer_key(current_turn.as_ref())
                        .is_some_and(|key| {
                            key.message_id == pending.envelope.message.id
                                && key.semantic_sha256 == pending.envelope.semantic_sha256
                        }))
            {
                index += 1;
                continue;
            }
            if runtime.excluded_by_exclusive_turn(pending, current_turn.as_ref()) {
                index += 1;
                continue;
            }
            // A bound item is due at its own turn's first boundary.
            if pending.exclusive_turn.is_none()
                && pending.envelope.message.delivery == Delivery::AfterTurn
                && pending
                    .excluded_turn
                    .as_ref()
                    .zip(current_turn.as_ref())
                    .is_some_and(|(excluded, current)| Arc::ptr_eq(excluded, current))
            {
                index += 1;
                continue;
            }
            if pending.exclusive_turn.is_none()
                && pending.envelope.message.delivery == Delivery::Soon
                && !soon_boundary
                    .as_ref()
                    .is_some_and(|boundary| runtime.can_consume_soon(pending, boundary))
            {
                index += 1;
                continue;
            }
            let envelope = pending.envelope.clone();
            self.persist_external_input_pair(runtime, turn, envelope)
                .await?;
            runtime.pending.remove(index);
        }
        Ok(())
    }
    /// Reserve identities without admitting them to any tool/automatic boundary.
    /// The only strong reference travels with the owner input; rejection and
    /// cancellation release it automatically. Status remains receipt-free.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "identity reservation must be atomic"
    )]
    pub(crate) async fn reserve_owner_carries(
        &self,
        envelopes: Vec<Envelope>,
    ) -> Result<Arc<Vec<Envelope>>> {
        ensure!(
            !envelopes.is_empty() && envelopes.len() <= 100,
            "ownerCarries requires 1..100 envelopes"
        );
        let mut state = self.external_input.lock().await;
        let runtime = state
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("external input disabled"))?;
        ensure!(
            !runtime.poisoned && runtime.policy_blocked.is_empty(),
            "external input recovery required"
        );
        runtime
            .owner_carries
            .retain(|_, entry| entry.strong_count() > 0);
        ensure!(
            runtime.admission_load() + envelopes.len() <= 100,
            "external input overloaded"
        );
        let mut ids = std::collections::BTreeSet::new();
        for envelope in &envelopes {
            envelope.validate()?;
            ensure!(
                envelope.thread_id == self.thread_id.to_string()
                    && envelope.owner_id == runtime.owner,
                "external input owner/thread mismatch"
            );
            if let Some(images) = &envelope.message.images {
                crate::external_image::verify(runtime.image_root.as_deref(), images)?;
            }
            ExternalInputContext::new(envelope, runtime.policy)?;
            ensure!(
                ids.insert(envelope.message.id.clone()),
                "duplicate ownerCarries identity"
            );
            ensure!(
                snapshot(runtime, &envelope.message.id, &envelope.semantic_sha256).delivery_state
                    == DeliveryState::Unknown,
                "ownerCarries identity already admitted or committed; query externalInput/status before replay"
            );
        }
        let reservation = Arc::new(envelopes);
        for envelope in reservation.iter() {
            runtime
                .owner_carries
                .insert(envelope.message.id.clone(), Arc::downgrade(&reservation));
        }
        Ok(reservation)
    }

    /// A rejected owner hook can share a drain with accepted input. Release its
    /// reservation immediately even while the surrounding input batch stays alive.
    pub(crate) async fn discard_owner_carries(&self, carries: &Arc<Vec<Envelope>>) {
        let mut state = self.external_input.lock().await;
        if let Some(runtime) = state.as_mut() {
            for envelope in carries.iter() {
                if runtime
                    .owner_carries
                    .get(&envelope.message.id)
                    .and_then(std::sync::Weak::upgrade)
                    .is_some_and(|reserved| Arc::ptr_eq(&reserved, carries))
                {
                    runtime.owner_carries.remove(&envelope.message.id);
                    let _ = runtime.changed.send(envelope.message.id.clone());
                }
            }
        }
    }

    /// Called immediately after this input's owner message has been recorded,
    /// and only after its user-prompt hook accepted it. Delivery mode does not
    /// reschedule a carrier: this explicit owner boundary owns its consumption.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "durable pair and publication must serialize with status"
    )]
    pub(crate) async fn consume_owner_carries(
        &self,
        turn: &TurnContext,
        carries: &Arc<Vec<Envelope>>,
    ) -> Result<()> {
        let mut state = self.external_input.lock().await;
        let runtime = state
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("external input disabled"))?;
        ensure!(
            !runtime.poisoned && runtime.policy_blocked.is_empty(),
            "external input recovery required"
        );
        for envelope in carries.iter() {
            ensure!(
                runtime
                    .owner_carries
                    .get(&envelope.message.id)
                    .and_then(std::sync::Weak::upgrade)
                    .is_some_and(|reserved| Arc::ptr_eq(&reserved, carries)),
                "ownerCarries reservation lost"
            );
            ensure!(
                !runtime.recovery.messages.contains_key(&envelope.message.id),
                "ownerCarries already committed"
            );
            if let Some(images) = &envelope.message.images {
                crate::external_image::verify(runtime.image_root.as_deref(), images)?;
            }
            ExternalInputContext::new(envelope, runtime.policy)?;
        }
        // Flush the preceding owner record before publishing any carrier receipt.
        let live = self
            .services
            .live_thread
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("external input writer unavailable"))?;
        live.flush().await?;
        live.persist_for_read().await?;
        for envelope in carries.iter() {
            self.persist_external_input_pair(runtime, turn, envelope.clone())
                .await?;
            runtime.owner_carries.remove(&envelope.message.id);
        }
        Ok(())
    }

    async fn persist_external_input_pair(
        &self,
        runtime: &mut Runtime,
        turn: &TurnContext,
        envelope: Envelope,
    ) -> Result<()> {
        self.persist_external_input_group(runtime, turn, vec![envelope], None)
            .await
    }

    async fn persist_external_input_group(
        &self,
        runtime: &mut Runtime,
        turn: &TurnContext,
        envelopes: Vec<Envelope>,
        ordered_id: Option<String>,
    ) -> Result<()> {
        let live = self
            .services
            .live_thread
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("external input writer unavailable"))?;
        let next_ordinal = runtime
            .recovery
            .next_ordinal
            .checked_add(envelopes.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("external input receipt ordinal exhausted"))?;
        let mut pairs = Vec::with_capacity(envelopes.len());
        let mut records = Vec::with_capacity(envelopes.len() * 2 + 1);
        if let Some(id) = &ordered_id {
            records.push(RolloutItem::ExternalInput(Record {
                version: 1,
                owner_id: runtime.owner.clone(),
                thread_id: self.thread_id.to_string(),
                fact: Fact::OrderedBatchCommitted {
                    first_message_id: id.clone(),
                },
            }));
        }
        for (offset, envelope) in envelopes.into_iter().enumerate() {
            let item = ExternalInputContext::new(&envelope, runtime.policy)?.into_response_item();
            let receipt = Receipt::new(
                &envelope,
                turn.sub_id.clone(),
                runtime.recovery.next_ordinal + offset as u64,
            )?;
            let commit = Commit { envelope, receipt };
            records.push(RolloutItem::ExternalInput(Record {
                version: 1,
                owner_id: runtime.owner.clone(),
                thread_id: self.thread_id.to_string(),
                fact: Fact::Commit {
                    commit: Box::new(commit.clone()),
                },
            }));
            records.push(RolloutItem::ResponseItem(item.clone().into()));
            pairs.push((commit, item));
        }
        runtime.poisoned = true;
        #[cfg(all(debug_assertions, unix))]
        crate::external_input::probe::barrier(live, "before_pair", &pairs[0].0.envelope.message.id)
            .await?;
        live.append_items(&records).await?;
        live.flush().await?;
        live.persist_for_read().await?;
        #[cfg(all(debug_assertions, unix))]
        crate::external_input::probe::barrier(live, "after_flush", &pairs[0].0.envelope.message.id)
            .await?;
        for (commit, item) in pairs {
            let view = commit.envelope.view.clone();
            let message_id = commit.envelope.message.id.clone();
            // Preserve upstream external-context memory policy without replacing
            // the authoritative pair barrier with a best-effort history write.
            mark_thread_memory_mode_polluted_if_external_context(self, turn, &item).await;
            self.state.lock().await.history.record_items(
                std::iter::once(&item),
                TruncationPolicy::Bytes(serde_json::to_vec(&item)?.len()),
            );
            let processing = if commit.envelope.message.delivery.is_active() {
                Processing::Pending(None)
            } else {
                Processing::None
            };
            let found = Recovered { commit, processing };
            runtime.work.track(&message_id, &found);
            runtime.recovery.messages.insert(message_id.clone(), found);
            // The canonical pair already owns persistence. Publish the existing UI item only
            // after its original A4 barrier, without appending a second durable record.
            if let codex_protocol::models::ResponseItem::FunctionCallOutput {
                id: Some(id),
                name: Some(name),
                namespace,
                output,
                ..
            } = &item
            {
                self.send_event_raw_with_persistence(
                    codex_protocol::protocol::Event {
                        id: turn.sub_id.clone(),
                        msg: codex_protocol::protocol::EventMsg::ItemCompleted(
                            codex_protocol::protocol::ItemCompletedEvent {
                                content_token_count: None,
                                thread_id: self.thread_id,
                                turn_id: turn.sub_id.clone(),
                                item: codex_protocol::items::TurnItem::FunctionCallOutput(
                                    codex_protocol::items::FunctionCallOutputItem {
                                        id: id.to_string(),
                                        name: name.clone(),
                                        namespace: namespace.clone(),
                                        output: output.body.clone(),
                                        external_input_view: view,
                                    },
                                ),
                                started_at_ms: None,
                                completed_at_ms: chrono::Utc::now().timestamp_millis(),
                            },
                        ),
                    },
                    /*persist*/ false,
                    /*metadata*/ None,
                    || (),
                )
                .await;
            }
            self.send_raw_response_items(&turn.sub_id, std::slice::from_ref(&item))
                .await;
            let _ = runtime.changed.send(message_id);
        }
        runtime.recovery.next_ordinal = next_ordinal;
        if let Some(id) = ordered_id {
            runtime.ordered_committed.insert(id);
            runtime.prune_ordered_replays();
        }
        runtime.poisoned = false;
        Ok(())
    }
}

pub(super) fn snapshot(runtime: &Runtime, id: &str, digest: &str) -> Status {
    let stop_answer = runtime.stopped
        && runtime
            .exclusive_turn
            .as_ref()
            .and_then(|turn| turn.stop_answer.as_ref())
            .is_some_and(|key| key.message_id == id && key.semantic_sha256 == digest);
    let mut status = Status {
        message_id: id.into(),
        semantic_sha256: digest.into(),
        delivery_state: DeliveryState::Unknown,
        receipt: None,
        processing: (&Processing::None).into(),
    };
    if let Some(found) = runtime.recovery.messages.get(id) {
        if found.commit.envelope.semantic_sha256 != digest {
            status.delivery_state = DeliveryState::Conflict;
            return status;
        }
        status.delivery_state = DeliveryState::ContextPersisted;
        status.receipt = Some(found.commit.receipt.clone());
        status.processing = if runtime.policy_blocked.contains(id)
            && matches!(found.processing, Processing::Pending(_) | Processing::None)
        {
            let attempt = if let Processing::Pending(attempt) = found.processing {
                attempt
            } else {
                None
            };
            (&Processing::Held(attempt, HoldReason::CanonicalSizePolicy)).into()
        } else if runtime.paused
            && !runtime.permits.contains(id)
            && !stop_answer
            && let Processing::Pending(attempt) = found.processing
        {
            (&Processing::Held(attempt, HoldReason::Interrupted)).into()
        } else {
            (&found.processing).into()
        };
    } else if let Some(found) = runtime
        .pending
        .iter()
        .find(|found| found.envelope.message.id == id)
    {
        status.delivery_state = if found.envelope.semantic_sha256 == digest {
            DeliveryState::Pending
        } else {
            DeliveryState::Conflict
        };
        if found.envelope.message.delivery.is_active() {
            status.processing = if runtime.paused && !stop_answer {
                (&Processing::Held(None, HoldReason::Interrupted)).into()
            } else {
                (&Processing::Pending(None)).into()
            };
        }
    }
    if status.delivery_state == DeliveryState::Unknown {
        if let Some(envelope) = runtime
            .ordered_batches
            .values()
            .flat_map(|batch| batch.messages.iter())
            .find(|envelope| envelope.message.id == id)
        {
            status.delivery_state = if envelope.semantic_sha256 == digest {
                DeliveryState::Pending
            } else {
                DeliveryState::Conflict
            };
            if status.delivery_state == DeliveryState::Pending {
                status.processing = (&Processing::Held(None, HoldReason::ContextMissing)).into();
            }
        }
    }
    if status.delivery_state == DeliveryState::Unknown
        && let Some(reserved) = runtime
            .owner_carries
            .get(id)
            .and_then(std::sync::Weak::upgrade)
        && let Some(envelope) = reserved.iter().find(|envelope| envelope.message.id == id)
    {
        status.delivery_state = if envelope.semantic_sha256 == digest {
            DeliveryState::Pending
        } else {
            DeliveryState::Conflict
        };
    }
    status
}
