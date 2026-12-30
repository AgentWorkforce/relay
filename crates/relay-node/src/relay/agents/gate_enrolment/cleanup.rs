//! Ownership of Gate removals while a retry pass is in flight.
use super::*;
use std::collections::VecDeque;
use std::sync::PoisonError;

/// Keep the current item and its unstarted siblings until each attempt
/// finishes. Cancellation returns the actual records, including any token
/// refreshed by the current attempt, without replacing intervening arrivals.
struct CleanupBatch<'a> {
    core: &'a Core,
    pending: VecDeque<GateCleanup>,
}

impl Drop for CleanupBatch<'_> {
    fn drop(&mut self) {
        if !self.pending.is_empty() {
            self.core
                .gate_cleanups
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(self.pending.drain(..));
        }
    }
}

struct CleanupClaim<'a> {
    core: &'a Core,
    name: &'a str,
}

impl Drop for CleanupClaim<'_> {
    fn drop(&mut self) {
        self.core.release_name(self.name);
    }
}

impl Core {
    /// Tries again each gate agent a removal could not delete yet, once its
    /// wait is over, from where it stopped. Nothing is kept for an install
    /// without a gate, so this does nothing there.
    pub(crate) async fn retry_gate_cleanups(&self) {
        let due = {
            let mut cleanups = self
                .gate_cleanups
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if cleanups.is_empty() {
                return;
            }
            let now = Instant::now();
            let (due, waiting) = std::mem::take(&mut *cleanups)
                .into_iter()
                .partition(|c| c.not_before <= now);
            *cleanups = waiting;
            due
        };
        self.run_gate_cleanups(due.into()).await;
    }

    pub(super) async fn run_gate_cleanups(&self, pending: VecDeque<GateCleanup>) {
        let mut batch = CleanupBatch {
            core: self,
            pending,
        };
        while let Some(cleanup) = batch.pending.front_mut() {
            let name = cleanup.name.clone();
            if self.claim_name(&name).is_err() {
                // Another enrolment owns this name. Leave its claim alone.
                cleanup.not_before = Instant::now() + RENEW_RETRY;
            } else {
                let _claim = CleanupClaim {
                    core: self,
                    name: &name,
                };
                let failed = {
                    let lock = self.gate_locks.get(&name);
                    let _removing = lock.lock().await;
                    self.gate_cleanup_step(cleanup).await
                };
                let Some(error) = failed else {
                    batch.pending.pop_front();
                    continue;
                };
                cleanup.wait_after(&error);
                self.hub.activity(
                    Level::Warning,
                    format!("@{name} could not be removed from relaygate yet: {error}."),
                );
            }
            // A deferred item belongs to the next pass, never this one.
            if let Some(deferred) = batch.pending.pop_front() {
                self.gate_cleanups
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(deferred);
            }
        }
    }
}
