//! Relay Connect handoffs into a Codex thread: queued through the Codex
//! router, and once accepted only observed, never written to the queue again.
//! An Antigravity conversation takes them through its hooks: offered on its
//! Connect thread, then observed until the hook's handover is recorded.

use super::*;

impl LocalInjector {
    pub(super) fn connect_inject(
        &self,
        target: &Target,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        match target.kind {
            SessionKind::Codex => match self.codex_route(target) {
                CodexRoute::Default => self.codex.inject(&target.id, message_id, text),
                CodexRoute::Fleet(router) => router.inject(&target.id, message_id, text),
                // Another Codex home, as the default's Connect route but never
                // steering or interrupting its turns: a Conductor chat's Stop
                // hook once Agent Relay's hook is ready there, else the queue.
                CodexRoute::Home(router, _) => {
                    router.inject_queued(&target.id, message_id, text, &|| None, false)
                }
                CodexRoute::Unavailable(reason) => InjectOutcome::Retry(reason),
                CodexRoute::Refused(reason) => InjectOutcome::Refused(reason),
            },
            SessionKind::Antigravity => self.antigravity_connect(target, message_id, text),
            _ => self.inject(target, message_id, text),
        }
    }

    /// Offering again is idempotent: a message a hook already claimed is
    /// only observed, never offered a second time.
    fn antigravity_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        crate::relay::antigravity::send_connect(
            &self.config.antigravity,
            &*self.table,
            self.config.uid,
            &target.id,
            message_id,
            text,
        )
    }

    pub(super) fn connect_observe(
        &self,
        target: &Target,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        match target.kind {
            SessionKind::Codex => match self.codex_route(target) {
                CodexRoute::Fleet(router) | CodexRoute::Home(router, _) => {
                    router.observe(&target.id, message_id)
                }
                CodexRoute::Default => {
                    // This may be an ordinary Codex handoff, or a fleet
                    // handoff after restart with no live process from which
                    // to recover the isolated SQLite home. Either way only
                    // observe the shared rollout/default queue; never resend.
                    self.codex.observe(&target.id, message_id)
                }
                CodexRoute::Unavailable(reason) => {
                    if let Some(router) = self.cached_codex_router(target) {
                        router.observe(&target.id, message_id)
                    } else {
                        InjectOutcome::Accepted(reason)
                    }
                }
                CodexRoute::Refused(reason) => {
                    if self.cached_codex_router(target).is_some_and(|router| {
                        router.observe(&target.id, message_id) == InjectOutcome::Delivered
                    }) {
                        return InjectOutcome::Delivered;
                    }
                    let fleet = self
                        .fleet_codex
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .contains_key(&target.key());
                    let lost = if fleet {
                        "its fleet binding"
                    } else {
                        "its Codex home"
                    };
                    InjectOutcome::InDoubt(format!(
                        "Codex accepted this handoff before {lost} was lost — {reason}"
                    ))
                }
            },
            _ => self.inject_connect(target, message_id, text),
        }
    }

    /// The router a lost route last used: the fleet worker's, else the
    /// other Codex home's the thread was last proven in while that home is
    /// still shared. Cloned, so no lock is held through its queue and
    /// rollout reads.
    fn cached_codex_router(&self, target: &Target) -> Option<Arc<CodexRouter>> {
        self.fleet_codex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&target.key())
            .map(|cached| cached.router.clone())
            .or_else(|| self.hinted_home_router(target))
    }

    pub(super) fn connect_cancel(&self, target: &Target, message_id: &str) {
        if target.kind == SessionKind::Codex {
            match self.codex_route(target) {
                CodexRoute::Fleet(router) | CodexRoute::Home(router, _) => {
                    router.cancel(&target.id, message_id)
                }
                CodexRoute::Default => self.codex.cancel(&target.id, message_id),
                CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => {
                    let cleanup = self
                        .fleet_codex
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&target.key())
                        .map(|cached| cached.router.clone())
                        .or_else(|| self.cleanup_home_router(target));
                    if let Some(router) = cleanup {
                        router.cancel(&target.id, message_id);
                    }
                }
            }
        } else {
            self.cancel(target, message_id);
        }
    }
}
