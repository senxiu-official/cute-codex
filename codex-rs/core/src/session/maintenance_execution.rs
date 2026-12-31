//! One execution boundary for maintenance reservation and new side effects.
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct State {
    held: bool,
    interrupt: bool,
    tools: usize,
    providers: usize,
    finalizers: usize,
}
#[derive(Default)]
pub(crate) struct ExecutionFence {
    state: Mutex<State>,
    changed: Notify,
}
pub(crate) struct ExecutionPermit {
    fence: Arc<ExecutionFence>,
    provider: bool,
    completed: bool,
}
pub(crate) struct FinalizationGuard {
    fence: Arc<ExecutionFence>,
    completed: bool,
}

pub(crate) struct InterruptReservation {
    fence: Arc<ExecutionFence>,
    committed: bool,
}
impl ExecutionFence {
    pub(crate) fn quiescent(&self) -> Result<(), &'static str> {
        let state = self.state.lock().map_err(|_| "execution_fence_poisoned")?;
        if state.finalizers != 0 {
            return Err("turn_cleanup_pending");
        }
        if state.tools != 0 {
            return Err("tool_or_approval_pending");
        }
        if state.providers != 0 {
            return Err("provider_tool_request_pending");
        }
        Ok(())
    }
    pub(crate) fn finalizing(self: &Arc<Self>) -> FinalizationGuard {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finalizers += 1;
        FinalizationGuard {
            fence: Arc::clone(self),
            completed: false,
        }
    }
    pub(crate) fn has_finalizers(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.finalizers != 0)
            .unwrap_or(true)
    }

    pub(crate) fn set_held(&self, held: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.held = held;
        if !held {
            state.interrupt = false;
        }
        drop(state);
        self.changed.notify_waiters();
    }
    pub(crate) fn tool(self: &Arc<Self>) -> Result<ExecutionPermit, &'static str> {
        let mut state = self.state.lock().map_err(|_| "execution fence poisoned")?;
        if state.interrupt {
            return Err("maintenance interrupt reserved");
        }
        state.tools += 1;
        Ok(ExecutionPermit {
            fence: Arc::clone(self),
            provider: false,
            completed: true,
        })
    }
    pub(crate) async fn model(
        self: &Arc<Self>,
        provider_tools: bool,
        cancellation: &CancellationToken,
    ) -> Result<Option<ExecutionPermit>, &'static str> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut state = self.state.lock().map_err(|_| "execution fence poisoned")?;
                if !state.held && !state.interrupt {
                    if provider_tools {
                        state.providers += 1;
                    }
                    return Ok(provider_tools.then(|| ExecutionPermit {
                        fence: Arc::clone(self),
                        provider: true,
                        completed: false,
                    }));
                }
            }
            tokio::select! { _ = changed => {}, _ = cancellation.cancelled() => return Err("maintenance sampling cancelled") }
        }
    }
    /// Wait for the input fence before reserving hosted work. No provider permit
    /// exists while this future can be cancelled waiting for either gate.
    pub(crate) async fn model_with_input<'a>(
        self: &Arc<Self>,
        input: &'a tokio::sync::Mutex<()>,
        provider_tools: bool,
        cancellation: &CancellationToken,
    ) -> Result<(tokio::sync::MutexGuard<'a, ()>, Option<ExecutionPermit>), &'static str> {
        loop {
            self.model(false, cancellation).await?;
            let input = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err("maintenance sampling cancelled"),
                input = input.lock() => input,
            };
            let mut state = self.state.lock().map_err(|_| "execution fence poisoned")?;
            if state.held || state.interrupt {
                drop(state);
                drop(input);
                continue;
            }
            if provider_tools {
                state.providers += 1;
            }
            return Ok((
                input,
                provider_tools.then(|| ExecutionPermit {
                    fence: Arc::clone(self),
                    provider: true,
                    completed: false,
                }),
            ));
        }
    }

    pub(crate) fn interrupt(self: &Arc<Self>) -> Result<InterruptReservation, &'static str> {
        let mut state = self.state.lock().map_err(|_| "execution fence poisoned")?;
        if !state.held || state.interrupt {
            return Err("maintenance execution reservation conflict");
        }
        if state.tools != 0 {
            return Err("tool_or_approval_pending");
        }
        if state.providers != 0 {
            return Err("provider_tool_request_pending");
        }
        state.interrupt = true;
        Ok(InterruptReservation {
            fence: Arc::clone(self),
            committed: false,
        })
    }
}
impl InterruptReservation {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}
impl Drop for InterruptReservation {
    fn drop(&mut self) {
        if !self.committed {
            let mut state = self
                .fence
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.interrupt = false;
            drop(state);
            self.fence.changed.notify_waiters();
        }
    }
}
impl ExecutionPermit {
    /// Only a completed server response establishes that its hosted work settled.
    pub(crate) fn complete(&mut self) {
        self.completed = true;
    }
}
impl Drop for ExecutionPermit {
    fn drop(&mut self) {
        let mut state = self
            .fence
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.provider {
            if self.completed {
                state.providers -= 1;
            } else {
                tracing::warn!(
                    providers = state.providers,
                    "provider request abandoned; maintenance requires recovery"
                );
            }
        } else {
            state.tools -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_cleanup_stays_blocked_and_completed_cleanup_releases() {
        let fence = Arc::new(ExecutionFence::default());
        let cleanup = fence.finalizing();
        assert!(fence.has_finalizers());
        cleanup.complete();
        assert!(!fence.has_finalizers());
        drop(fence.finalizing());
        assert!(fence.has_finalizers());
    }
    #[test]
    fn interrupt_reservation_and_tool_admission_are_mutually_exclusive() {
        let fence = Arc::new(ExecutionFence::default());
        let tool = fence.tool().unwrap();
        fence.set_held(true);
        assert!(fence.interrupt().is_err());
        drop(tool);
        let reservation = fence.interrupt().unwrap();
        assert!(fence.tool().is_err());
        drop(reservation);
        assert!(fence.tool().is_ok());
        fence.interrupt().unwrap().commit();
        assert!(fence.tool().is_err());
        fence.set_held(false);
        assert!(fence.tool().is_ok());
    }
    #[tokio::test]
    async fn provider_request_prevents_interrupt_but_plain_model_does_not() {
        let fence = Arc::new(ExecutionFence::default());
        let cancellation = CancellationToken::new();
        let mut provider = fence.model(true, &cancellation).await.unwrap();
        fence.set_held(true);
        assert!(fence.interrupt().is_err());
        provider.as_mut().unwrap().complete();
        drop(provider);
        assert!(fence.interrupt().is_ok());
        fence.set_held(false);
        let plain = fence.model(false, &cancellation).await.unwrap();
        assert!(plain.is_none());
        fence.set_held(true);
        assert!(fence.interrupt().is_ok());
    }
    #[tokio::test]
    async fn abandoned_provider_request_stays_uncertain() {
        let fence = Arc::new(ExecutionFence::default());
        let request = fence.model(true, &CancellationToken::new()).await.unwrap();
        drop(request);
        fence.set_held(true);
        assert!(fence.interrupt().is_err());
    }
    #[tokio::test]
    async fn maintenance_cancelled_input_wait_never_reserves_provider() {
        for cancel_token in [false, true] {
            let fence = Arc::new(ExecutionFence::default());
            let input = tokio::sync::Mutex::new(());
            let held_input = input.lock().await;
            let cancellation = CancellationToken::new();
            let mut wait = Box::pin(fence.model_with_input(&input, true, &cancellation));
            assert!(futures::poll!(wait.as_mut()).is_pending());
            assert!(fence.quiescent().is_ok());
            if cancel_token {
                cancellation.cancel();
                assert!(wait.await.is_err());
            } else {
                drop(wait);
            }
            drop(held_input);
            fence.set_held(true);
            assert!(fence.interrupt().is_ok());
            assert!(fence.quiescent().is_ok());
        }
    }

    #[tokio::test]
    async fn maintenance_hold_winning_input_wait_does_not_lock_out_release() {
        let fence = Arc::new(ExecutionFence::default());
        let input = tokio::sync::Mutex::new(());
        let held_input = input.lock().await;
        let cancellation = CancellationToken::new();
        let mut wait = Box::pin(fence.model_with_input(&input, true, &cancellation));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        fence.set_held(true);
        drop(held_input);
        assert!(futures::poll!(wait.as_mut()).is_pending());
        assert!(input.try_lock().is_ok());
        assert!(fence.quiescent().is_ok());
        fence.set_held(false);
        let (guard, mut permit) = wait.await.unwrap();
        permit.as_mut().unwrap().complete();
        drop(permit);
        drop(guard);
        assert!(fence.quiescent().is_ok());
    }

    #[tokio::test]
    async fn held_model_wait_cancels_without_dispatch() {
        let fence = Arc::new(ExecutionFence::default());
        fence.set_held(true);
        let cancellation = CancellationToken::new();
        let wait = fence.model(false, &cancellation);
        tokio::pin!(wait);
        assert!(futures::poll!(wait.as_mut()).is_pending());
        cancellation.cancel();
        assert!(wait.await.is_err());
    }
}

// Dropping unfinished cleanup intentionally leaves admission blocked: a cancelled
// cleanup future cannot certify what its detached worker persisted.
impl FinalizationGuard {
    pub(crate) fn complete(mut self) {
        self.fence
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finalizers -= 1;
        self.completed = true;
    }
}
impl Drop for FinalizationGuard {
    fn drop(&mut self) {
        if !self.completed {
            tracing::warn!("turn cleanup abandoned; maintenance requires recovery");
        }
    }
}
