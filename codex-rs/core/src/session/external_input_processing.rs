use super::session::Session;
use anyhow::Result;
use anyhow::ensure;
use codex_history::RolloutItem;
use codex_protocol::external_input::HoldReason;
use codex_protocol::external_input::Processing;
use codex_protocol::external_input_record::Fact;
use codex_protocol::external_input_record::MessageKey;
use codex_protocol::external_input_record::Record;
use codex_protocol::models::ResponseItem;
use uuid::Uuid;

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "canonical validation and durable claims must serialize against retry and interruption"
    )]
    pub(crate) async fn external_input_claim(
        &self,
        input: &[ResponseItem],
        unavailable_images: &std::collections::BTreeSet<String>,
    ) -> Result<Vec<(String, Uuid)>> {
        let current_turn = self
            .active_turn
            .lock()
            .await
            .as_ref()
            .map(|turn| std::sync::Arc::clone(&turn.turn_state));
        let mut state = self.external_input.lock().await;
        let Some(runtime) = state.as_mut() else {
            return Ok(Vec::new());
        };
        ensure!(
            !runtime.maintenance.blocks_admission(),
            "maintenance gate holds sampling"
        );
        ensure!(
            !runtime.poisoned,
            "external input recovery required before sampling"
        );
        ensure!(
            runtime.policy_blocked.is_empty(),
            "receiver canonical byte policy blocks restored history"
        );
        // Validate every eligible canonical item before persisting any claim.
        // Otherwise a missing later item could strand an earlier claim although
        // no request was attempted.
        let mut missing = Vec::new();
        for id in runtime.work.pending_ids() {
            let found = &runtime.recovery.messages[id];
            let excluded = runtime
                .retry_exclusions
                .get(id)
                .zip(current_turn.as_ref())
                .is_some_and(|(old, current)| std::sync::Arc::ptr_eq(old, current));
            if matches!(found.processing, Processing::Pending(_))
                && runtime.processing_allowed(id, current_turn.as_ref())
                && !excluded
                && !input.contains(&found.commit.envelope.response_item()?)
            {
                missing.push(id.clone());
            }
        }
        for id in &missing {
            let found = runtime
                .recovery
                .messages
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("validated external input disappeared"))?;
            let Processing::Pending(attempt) = found.processing else {
                unreachable!()
            };
            runtime.poisoned = true;
            self.write_external_input_fact(
                &runtime.owner,
                Fact::Hold {
                    key: MessageKey {
                        message_id: id.clone(),
                        semantic_sha256: found.commit.envelope.semantic_sha256.clone(),
                    },
                    attempt_id: attempt,
                    reason: HoldReason::ContextMissing,
                },
            )
            .await?;
            runtime.work.transition(
                id,
                found,
                Processing::Held(attempt, HoldReason::ContextMissing),
            );
            runtime.permits.remove(id);
            let _ = runtime.changed.send(id.clone());
            runtime.poisoned = false;
        }
        ensure!(
            missing.is_empty(),
            "canonical external input missing from effective request"
        );
        let mut claims = Vec::new();
        let stop_answer = runtime.stop_answer_key(current_turn.as_ref()).cloned();
        // A successful claim removes its own ID from the index.
        let pending = runtime.work.pending_ids().clone();
        for id in &pending {
            let found = runtime
                .recovery
                .messages
                .get_mut(id)
                .expect("indexed receipt");
            if !matches!(found.processing, Processing::Pending(_))
                || if let Some(key) = &stop_answer {
                    key.message_id != *id || (runtime.paused && !runtime.stopped)
                } else {
                    runtime.paused && !runtime.permits.contains(id)
                }
                || runtime
                    .retry_exclusions
                    .get(id)
                    .zip(current_turn.as_ref())
                    .is_some_and(|(old, current)| std::sync::Arc::ptr_eq(old, current))
            {
                continue;
            }
            let canonical = found.commit.envelope.response_item()?;
            let key = MessageKey {
                message_id: id.clone(),
                semantic_sha256: found.commit.envelope.semantic_sha256.clone(),
            };
            let (fact, processing) = if unavailable_images.contains(id) {
                let Processing::Pending(attempt) = found.processing else {
                    unreachable!()
                };
                (
                    Fact::Hold {
                        key,
                        attempt_id: attempt,
                        reason: HoldReason::AttachmentUnavailable,
                    },
                    Processing::Held(attempt, HoldReason::AttachmentUnavailable),
                )
            } else if input.contains(&canonical) {
                let attempt = Uuid::now_v7();
                claims.push((id.clone(), attempt));
                (
                    Fact::Claim {
                        key,
                        attempt_id: attempt,
                    },
                    Processing::Claimed(attempt),
                )
            } else {
                let attempt = match found.processing {
                    Processing::Pending(id) => id,
                    _ => unreachable!(),
                };
                (
                    Fact::Hold {
                        key,
                        attempt_id: attempt,
                        reason: HoldReason::ContextMissing,
                    },
                    Processing::Held(attempt, HoldReason::ContextMissing),
                )
            };
            runtime.poisoned = true;
            self.write_external_input_fact(&runtime.owner, fact).await?;
            runtime.work.transition(id, found, processing);
            let _ = runtime.changed.send(id.clone());
            runtime.permits.remove(id);
            runtime.retry_exclusions.remove(id);
            runtime.poisoned = false;
            ensure!(
                !matches!(
                    found.processing,
                    Processing::Held(_, HoldReason::ContextMissing)
                ),
                "canonical external input missing from effective request"
            );
        }
        Ok(claims)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "durable outcome records and in-memory processing state must publish atomically"
    )]
    pub(crate) async fn finish_external_input_attempt(
        &self,
        claims: &[(String, Uuid)],
        outcome: Option<bool>,
    ) -> Result<()> {
        let mut state = self.external_input.lock().await;
        let Some(runtime) = state.as_mut() else {
            return Ok(());
        };
        ensure!(!runtime.poisoned, "external input recovery required");
        for (id, attempt) in claims {
            let found = runtime
                .recovery
                .messages
                .get_mut(id)
                .ok_or_else(|| anyhow::anyhow!("external input claim missing"))?;
            // A completed response is authoritative even if later tool drain,
            // accounting, or cancellation fails. Never downgrade its observation.
            if found.processing == Processing::OutputObserved(*attempt)
                || found.processing == Processing::Held(Some(*attempt), HoldReason::NoOutput)
            {
                continue;
            }
            ensure!(
                found.processing == Processing::Claimed(*attempt),
                "external input claim changed"
            );
            let key = MessageKey {
                message_id: id.clone(),
                semantic_sha256: found.commit.envelope.semantic_sha256.clone(),
            };
            let (fact, processing) = match outcome {
                Some(true) => (
                    Fact::Output {
                        key,
                        attempt_id: *attempt,
                    },
                    Processing::OutputObserved(*attempt),
                ),
                outcome => {
                    let reason = if outcome.is_some() {
                        HoldReason::NoOutput
                    } else {
                        HoldReason::RequestUncertain
                    };
                    (
                        Fact::Hold {
                            key,
                            attempt_id: Some(*attempt),
                            reason: reason.clone(),
                        },
                        Processing::Held(Some(*attempt), reason),
                    )
                }
            };
            runtime.poisoned = true;
            self.write_external_input_fact(&runtime.owner, fact).await?;
            runtime.work.transition(id, found, processing);
            let _ = runtime.changed.send(id.clone());
            runtime.poisoned = false;
        }
        Ok(())
    }

    pub(crate) async fn hold_abandoned_external_input_claims(&self) -> Result<()> {
        let claims = {
            let state = self.external_input.lock().await;
            let Some(runtime) = state.as_ref() else {
                return Ok(());
            };
            runtime
                .work
                .claimed_ids()
                .iter()
                .filter_map(|id| {
                    let found = &runtime.recovery.messages[id];
                    if let Processing::Claimed(attempt) = found.processing {
                        Some((id.clone(), attempt))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        self.finish_external_input_attempt(&claims, /*outcome*/ None)
            .await
    }

    /// Returns whether the gate changed.
    pub(crate) async fn external_input_gate(&self, paused: bool) -> Result<bool> {
        self.set_external_input_gate(paused, false).await
    }

    pub(crate) async fn stop_external_input(&self) -> Result<bool> {
        self.set_external_input_gate(true, true).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the interruption gate must stay locked through durable publication"
    )]
    async fn set_external_input_gate(&self, paused: bool, owner_stop: bool) -> Result<bool> {
        let mut state = self.external_input.lock().await;
        self.set_external_input_gate_locked(&mut state, paused, owner_stop)
            .await
    }

    pub(crate) async fn set_external_input_gate_locked(
        &self,
        state: &mut Option<crate::external_input::Runtime>,
        paused: bool,
        owner_stop: bool,
    ) -> Result<bool> {
        let Some(runtime) = state.as_mut() else {
            return Ok(false);
        };
        ensure!(!runtime.poisoned, "external input recovery required");
        if runtime.paused == paused {
            // Stop never overrides an ordinary pause or a restored gate.
            if !owner_stop {
                runtime.stopped = false;
            }
            return Ok(false);
        }
        runtime.poisoned = true;
        // On failure or cancellation, both the gate and poison remain closed.
        runtime.paused = true;
        runtime.permits.clear();
        self.write_external_input_fact(
            &runtime.owner,
            Fact::DispatchGate {
                paused,
                reason: codex_protocol::external_input_record::GateReason::Interrupted,
            },
        )
        .await?;
        runtime.paused = paused;
        runtime.stopped = paused && owner_stop;
        runtime.poisoned = false;
        Ok(true)
    }

    pub(super) async fn write_external_input_fact(&self, owner: &str, fact: Fact) -> Result<()> {
        let live = self
            .services
            .live_thread
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("external input writer unavailable"))?;
        let record = Record {
            version: 1,
            owner_id: owner.into(),
            thread_id: self.thread_id.to_string(),
            fact,
        };
        live.append_items(&[RolloutItem::ExternalInput(record)])
            .await?;
        live.flush().await?;
        live.persist_for_read().await?;
        Ok(())
    }
}
