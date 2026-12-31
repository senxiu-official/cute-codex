use super::TurnInput;
use super::session::Session;
use anyhow::{Result, ensure};
use codex_history::RolloutItem;
use codex_protocol::external_input_record::{
    Fact, MaintenanceCheckpoint, MaintenanceInterruptPhase, MaintenanceInterruptRecord,
    MaintenanceTurnStatus,
};
use codex_protocol::protocol::{EventMsg, TurnAbortReason};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum MaintenanceError {
    #[error("maintenance operation conflict")]
    Conflict,
    #[error("maintenance blocked: {0}")]
    Blocked(&'static str),
    #[error("maintenance turn not found")]
    TurnNotFound,
}

pub(crate) fn encode_input(input: &TurnInput) -> Result<serde_json::Value> {
    let carries = match input {
        TurnInput::UserInput { metadata, .. } => metadata.owner_carries.as_deref().cloned(),
        _ => None,
    };
    Ok(
        serde_json::json!({"version": 1, "input": serde_json::to_value(input)?, "ownerCarries": carries}),
    )
}
pub(crate) fn decode_input(value: &serde_json::Value) -> Result<TurnInput> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("invalid maintenance input"))?;
    ensure!(
        object.len() == 3 && object.get("version") == Some(&serde_json::json!(1)),
        "unknown maintenance input format"
    );
    let mut input: TurnInput = serde_json::from_value(
        object
            .get("input")
            .ok_or_else(|| anyhow::anyhow!("missing input"))?
            .clone(),
    )?;
    let carries: Option<Vec<codex_protocol::external_input::Envelope>> = serde_json::from_value(
        object
            .get("ownerCarries")
            .ok_or_else(|| anyhow::anyhow!("missing carries"))?
            .clone(),
    )?;
    if let Some(carries) = carries {
        for envelope in &carries {
            envelope.validate()?;
        }
        let TurnInput::UserInput { metadata, .. } = &mut input else {
            anyhow::bail!("carries without owner input");
        };
        metadata.owner_carries = Some(Arc::new(carries));
    }
    ensure!(
        encode_input(&input)? == *value,
        "noncanonical or unsupported maintenance input"
    );
    Ok(input)
}

impl Session {
    pub(crate) async fn maintenance_blocked(&self) -> bool {
        self.external_input
            .lock()
            .await
            .as_ref()
            .is_some_and(|r| r.maintenance.blocks_admission() || r.poisoned)
    }
    /// Input fence -> external runtime -> active task -> pending input, everywhere.
    #[cfg(test)]
    pub(crate) async fn maintenance_gate(
        &self,
        operation: &str,
        held: bool,
    ) -> Result<(bool, bool, Option<String>)> {
        self.maintenance_gate_with_recovery(operation, held, false)
            .await
    }

    pub(crate) async fn maintenance_gate_with_recovery(
        &self,
        operation: &str,
        held: bool,
        abandon_unresolved: bool,
    ) -> Result<(bool, bool, Option<String>)> {
        crate::external_input::maintenance::validate_uuid(operation)?;
        ensure!(!held || !abandon_unresolved, MaintenanceError::Conflict);
        let _input = self.maintenance_input.lock().await;
        let mut state = self.external_input.lock().await;
        let runtime = state.as_mut().ok_or(MaintenanceError::Conflict)?;
        ensure!(
            !runtime.poisoned
                && !runtime
                    .maintenance
                    .recording_uncertain
                    .load(std::sync::atomic::Ordering::Acquire),
            MaintenanceError::Blocked("history_recovery_required")
        );
        let mut active = self.active_turn.lock().await;
        let active_id = active.as_ref().and_then(|a| a.turn_id.clone());
        if runtime.maintenance.released.contains(operation) {
            return Ok((false, false, active_id));
        }
        if runtime.maintenance.held.as_deref() == Some(operation) && held {
            return Ok((true, false, active_id));
        }
        if (held && runtime.maintenance.held.is_some())
            || (!held && runtime.maintenance.held.as_deref() != Some(operation))
        {
            return Err(MaintenanceError::Conflict.into());
        }
        ensure!(
            !runtime.maintenance.uncertain(),
            MaintenanceError::Blocked("input_outcome_unknown")
        );
        if held {
            ensure!(
                !self.maintenance_execution.has_finalizers(),
                MaintenanceError::Blocked("turn_cleanup_pending")
            );
            ensure!(
                active
                    .as_ref()
                    .and_then(|turn| turn.task.as_ref())
                    .is_none_or(|task| task.kind == crate::state::TaskKind::Regular),
                MaintenanceError::Blocked("non_regular_task_pending")
            );
            ensure!(
                runtime.can_checkpoint_exclusive(active.as_ref(), &self.thread_id.to_string()),
                MaintenanceError::Blocked("exclusive_turn_pending")
            );
            ensure!(
                active.as_ref().is_none_or(|turn| turn.finishing.is_none()),
                MaintenanceError::Blocked("turn_finishing")
            );
        } else if !abandon_unresolved {
            ensure!(
                !runtime
                    .maintenance
                    .interrupts
                    .values()
                    .any(|record| record.operation_id == operation
                        && record.phase == MaintenanceInterruptPhase::InterruptRequested),
                MaintenanceError::Blocked("interrupt_outcome_unknown")
            );
        }
        if abandon_unresolved {
            ensure!(
                active.is_none(),
                MaintenanceError::Blocked("active_turn_pending")
            );
            self.maintenance_execution
                .quiescent()
                .map_err(MaintenanceError::Blocked)?;
            ensure!(
                self.services
                    .unified_exec_manager
                    .list_processes()
                    .await
                    .is_empty(),
                MaintenanceError::Blocked("background_terminal_pending")
            );
            ensure!(
                !self.services.code_mode_service.has_active_cells(),
                MaintenanceError::Blocked("background_cell_pending")
            );
            ensure!(
                !runtime.maintenance.continuations.contains_key(operation),
                MaintenanceError::Conflict
            );
            let unresolved = runtime
                .maintenance
                .interrupts
                .values()
                .filter(|record| {
                    record.operation_id == operation
                        && record.phase == MaintenanceInterruptPhase::InterruptRequested
                })
                .cloned()
                .collect::<Vec<_>>();
            for mut interrupt in unresolved {
                interrupt.phase = MaintenanceInterruptPhase::Abandoned;
                interrupt.was_halted = false;
                interrupt.turn_status = None;
                let fact = Fact::MaintenanceInterrupt { interrupt };
                runtime.poisoned = true;
                self.write_external_input_fact(&runtime.owner, fact.clone())
                    .await?;
                runtime.maintenance.apply(&fact)?;
                runtime.poisoned = false;
            }
        }
        let mut pending_state = match active.as_ref() {
            Some(a) => Some(a.turn_state.lock().await),
            None => None,
        };
        let checkpoint = if held {
            let mut inputs = Vec::new();
            for initial in runtime.maintenance.initial_inputs.values() {
                for input in initial {
                    inputs.push(
                        encode_input(input)
                            .map_err(|_| MaintenanceError::Blocked("unsupported_input"))?,
                    );
                }
            }
            // A v1 checkpoint cannot replay a context attachment independently of its input.
            if let Some(task) = active.as_ref().and_then(|turn| turn.task.as_ref()) {
                let data = &task.turn_context.extension_data;
                ensure!(
                    data.get::<super::SubmittedAdditionalContext>().is_none(),
                    MaintenanceError::Blocked("unsupported_input")
                );
                if let Some(pending) = data.get::<super::turn::PendingToolContext>() {
                    ensure!(pending.lock().await.is_empty(), MaintenanceError::Blocked("unsupported_input"));
                }
            }
            if let Some(pending) = &pending_state {
                for entry in &pending.pending_input.items {
                    ensure!(entry.additional_context.is_none(), MaintenanceError::Blocked("unsupported_input"));
                    let input = &entry.input;
                    inputs.push(
                        encode_input(input)
                            .map_err(|_| MaintenanceError::Blocked("unsupported_input"))?,
                    );
                }
            }
            Some(Box::new(MaintenanceCheckpoint {
                pending: runtime.pending.iter().map(|p| p.envelope.clone()).collect(),
                inputs,
            }))
        } else {
            None
        };
        // Validate the complete round trip before making the hold durable. A
        // failed codec must leave both the live queues and history untouched.
        let retained = checkpoint
            .as_ref()
            .map(|checkpoint| {
                checkpoint
                    .inputs
                    .iter()
                    .map(decode_input)
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()
            .map_err(|_| MaintenanceError::Blocked("unsupported_input"))?
            .unwrap_or_default();
        let fact = Fact::MaintenanceGate {
            operation_id: operation.into(),
            held,
            checkpoint,
        };
        runtime.poisoned = true;
        self.write_external_input_fact(&runtime.owner, fact.clone())
            .await?;
        runtime.maintenance.apply(&fact)?;
        self.maintenance_execution.set_held(held);
        if held {
            for input in &retained {
                if let TurnInput::UserInput { metadata, .. } = input {
                    if let Some(carries) = &metadata.owner_carries {
                        for envelope in carries.iter() {
                            runtime
                                .owner_carries
                                .insert(envelope.message.id.clone(), Arc::downgrade(carries));
                        }
                    }
                }
            }
            runtime
                .maintenance
                .retained_inputs
                .insert(operation.into(), retained);
            if let Some(pending) = &mut pending_state {
                pending.pending_input.items.clear();
            }
            runtime.maintenance.initial_inputs.clear();
            drop(pending_state);
            if let Some(task) = active.as_mut().and_then(|a| a.task.as_mut()) {
                task.turn_context.take_initial_input();
            }
        }
        runtime.dispatch_revision = runtime
            .dispatch_revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("dispatch revision exhausted"))?;
        runtime.poisoned = false;
        Ok((held, true, active_id))
    }

    pub(crate) async fn maintenance_turn_status(
        &self,
        turn_id: &str,
    ) -> Result<(bool, Option<MaintenanceTurnStatus>)> {
        let live = self
            .services
            .live_thread
            .as_ref()
            .ok_or(MaintenanceError::Conflict)?;
        live.flush().await?;
        let path = live
            .local_rollout_path()
            .await?
            .ok_or(MaintenanceError::Conflict)?;
        let (items, thread, errors) =
            codex_rollout::RolloutRecorder::load_rollout_items(&path).await?;
        ensure!(
            errors == 0 && thread == Some(self.thread_id),
            "unreadable maintenance history"
        );
        let mut found = false;
        let mut status = None;
        for item in items {
            match item {
                RolloutItem::EventMsg { event: EventMsg::TurnStarted(e), .. } if e.turn_id == turn_id => {
                    found = true
                }
                RolloutItem::EventMsg { event: EventMsg::TurnComplete(e), .. } if e.turn_id == turn_id => {
                    found = true;
                    status = Some(if e.error.is_some() {
                        MaintenanceTurnStatus::Failed
                    } else {
                        MaintenanceTurnStatus::Completed
                    });
                }
                RolloutItem::EventMsg { event: EventMsg::TurnAborted(e), .. }
                    if e.turn_id.as_deref() == Some(turn_id) =>
                {
                    found = true;
                    status = Some(if e.reason == TurnAbortReason::Interrupted {
                        MaintenanceTurnStatus::Interrupted
                    } else {
                        MaintenanceTurnStatus::Failed
                    });
                }
                _ => {}
            }
        }
        Ok((found, status))
    }

    pub(crate) async fn maintenance_interrupt(
        self: &Arc<Self>,
        operation: &str,
        request: &str,
        turn: &str,
    ) -> Result<MaintenanceInterruptRecord> {
        crate::external_input::maintenance::validate_uuid(operation)?;
        crate::external_input::maintenance::validate_uuid(request)?;
        ensure!(!turn.is_empty(), "empty maintenance turn");
        {
            let mut state = self.external_input.lock().await;
            let runtime = state.as_mut().ok_or(MaintenanceError::Conflict)?;
            if let Some(old) = runtime.maintenance.interrupts.get(request) {
                ensure!(
                    old.operation_id == operation && old.turn_id == turn,
                    MaintenanceError::Conflict
                );
                let mut record = old.clone();
                if record.phase == MaintenanceInterruptPhase::InterruptRequested {
                    ensure!(
                        !runtime.poisoned,
                        MaintenanceError::Blocked("history_recovery_required")
                    );
                    if let (_, Some(status)) = self.maintenance_turn_status(turn).await? {
                        // Recovery proves terminal history, never who cancelled it.
                        record.phase = MaintenanceInterruptPhase::AlreadyTerminal;
                        record.turn_status = Some(status);
                        record.was_halted = false;
                        let fact = Fact::MaintenanceInterrupt {
                            interrupt: record.clone(),
                        };
                        runtime.poisoned = true;
                        self.write_external_input_fact(&runtime.owner, fact.clone())
                            .await?;
                        runtime.maintenance.apply(&fact)?;
                        runtime.poisoned = false;
                    }
                }
                if record.phase == MaintenanceInterruptPhase::InterruptRequested {
                    let active = self.active_turn.lock().await;
                    let live = active
                        .as_ref()
                        .and_then(|active| active.task.as_ref())
                        .is_some_and(|task| task.turn_context.sub_id == turn);
                    if live {
                        self.maintenance_execution
                            .quiescent()
                            .map_err(MaintenanceError::Blocked)?;
                        drop(active);
                        drop(state);
                        return self.finish_maintenance_interrupt(request, turn).await;
                    }
                }
                return Ok(record);
            }
            ensure!(
                runtime.maintenance.held.as_deref() == Some(operation),
                MaintenanceError::Conflict
            );
            ensure!(
                !runtime.poisoned,
                MaintenanceError::Blocked("history_recovery_required")
            );
            let active = self.active_turn.lock().await;
            ensure!(
                active
                    .as_ref()
                    .and_then(|active| active.task.as_ref())
                    .is_none_or(|task| task.kind == crate::state::TaskKind::Regular),
                MaintenanceError::Blocked("non_regular_task_pending")
            );
            let is_active = active
                .as_ref()
                .and_then(|a| a.task.as_ref())
                .is_some_and(|task| task.turn_context.sub_id == turn);
            let (_, status) = self.maintenance_turn_status(turn).await?;
            ensure!(
                status.is_some() || is_active,
                MaintenanceError::TurnNotFound
            );
            ensure!(
                !self.maintenance_execution.has_finalizers(),
                MaintenanceError::Blocked("turn_cleanup_pending")
            );
            let execution = self
                .maintenance_execution
                .interrupt()
                .map_err(MaintenanceError::Blocked)?;
            ensure!(
                self.services
                    .unified_exec_manager
                    .list_processes()
                    .await
                    .is_empty(),
                MaintenanceError::Blocked("background_terminal_pending")
            );
            ensure!(
                !self.services.code_mode_service.has_active_cells(),
                MaintenanceError::Blocked("background_cell_pending")
            );
            if let Some(active) = active.as_ref() {
                ensure!(
                    active.prompts.questions.is_empty()
                        && active.prompts.permissions.is_empty()
                        && !active
                        .turn_state
                        .lock()
                        .await
                        .has_maintenance_pending_prompts(),
                    MaintenanceError::Blocked("approval_or_input_pending")
                );
            }
            let record = MaintenanceInterruptRecord {
                operation_id: operation.into(),
                request_id: request.into(),
                turn_id: turn.into(),
                phase: if status.is_some() {
                    MaintenanceInterruptPhase::AlreadyTerminal
                } else {
                    MaintenanceInterruptPhase::InterruptRequested
                },
                was_halted: false,
                turn_status: status,
            };
            let fact = Fact::MaintenanceInterrupt {
                interrupt: record.clone(),
            };
            runtime.poisoned = true;
            self.write_external_input_fact(&runtime.owner, fact.clone())
                .await?;
            runtime.maintenance.apply(&fact)?;
            execution.commit();
            runtime.poisoned = false;
            if record.phase == MaintenanceInterruptPhase::AlreadyTerminal {
                return Ok(record);
            }
            // Durable request precedes cancellation; exact retries can finish it.
        }
        self.finish_maintenance_interrupt(request, turn).await
    }

    async fn finish_maintenance_interrupt(
        self: &Arc<Self>,
        request: &str,
        turn: &str,
    ) -> Result<MaintenanceInterruptRecord> {
        let halted = self.abort_turn_for_maintenance(turn).await;
        let (_, status) = self.maintenance_turn_status(turn).await?;
        let mut state = self.external_input.lock().await;
        let runtime = state.as_mut().ok_or(MaintenanceError::Conflict)?;
        let mut record = runtime
            .maintenance
            .interrupts
            .get(request)
            .ok_or(MaintenanceError::Conflict)?
            .clone();
        if record.phase != MaintenanceInterruptPhase::InterruptRequested {
            return Ok(record);
        }
        if let Some(status) = status {
            record.was_halted = halted && !runtime.paused;
            record.phase = if record.was_halted {
                MaintenanceInterruptPhase::TerminalObserved
            } else {
                MaintenanceInterruptPhase::AlreadyTerminal
            };
            record.turn_status = Some(status);
            let fact = Fact::MaintenanceInterrupt {
                interrupt: record.clone(),
            };
            runtime.poisoned = true;
            self.write_external_input_fact(&runtime.owner, fact.clone())
                .await?;
            runtime.maintenance.apply(&fact)?;
            runtime.poisoned = false;
        }
        Ok(record)
    }

    /// Caller holds the input fence until recorded/uncertain disposition is durable.
    pub(crate) async fn take_maintenance_inputs(&self) -> Result<(Vec<String>, Vec<TurnInput>)> {
        let mut state = self.external_input.lock().await;
        let Some(runtime) = state.as_mut() else {
            return Ok((Vec::new(), Vec::new()));
        };
        if runtime.maintenance.held.is_some() || runtime.paused {
            return Ok((Vec::new(), Vec::new()));
        }
        ensure!(
            !runtime.poisoned && !runtime.maintenance.uncertain(),
            "maintenance input recovery required"
        );
        let ids = runtime
            .maintenance
            .checkpoint_order
            .iter()
            .filter(|id| {
                !runtime.maintenance.checkpoints[*id].inputs.is_empty()
                    && !runtime.maintenance.input_claims.contains(*id)
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut inputs = Vec::new();
        for id in &ids {
            inputs.extend(
                runtime
                    .maintenance
                    .retained_inputs
                    .get(id)
                    .ok_or_else(|| anyhow::anyhow!("maintenance checkpoint inputs unavailable"))?
                    .iter()
                    .cloned(),
            );
            let fact = Fact::MaintenanceInputClaim {
                operation_id: id.clone(),
            };
            runtime.poisoned = true;
            self.write_external_input_fact(&runtime.owner, fact.clone())
                .await?;
            runtime.maintenance.apply(&fact)?;
            runtime.poisoned = false;
        }
        Ok((ids, inputs))
    }
    pub(crate) async fn maintenance_inputs_recorded(&self, ids: &[String]) -> Result<()> {
        let mut state = self.external_input.lock().await;
        let Some(runtime) = state.as_mut() else {
            return Ok(());
        };
        for id in ids {
            let fact = Fact::MaintenanceInputRecorded {
                operation_id: id.clone(),
            };
            runtime.poisoned = true;
            self.write_external_input_fact(&runtime.owner, fact.clone())
                .await?;
            runtime.maintenance.apply(&fact)?;
            runtime.maintenance.retained_inputs.remove(id);
            runtime.poisoned = false;
        }
        Ok(())
    }
}
