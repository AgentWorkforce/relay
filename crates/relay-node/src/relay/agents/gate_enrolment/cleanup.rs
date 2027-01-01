//! Cleanup and removal of relaygate enrolments and aliases.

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

    async fn run_gate_cleanups(&self, pending: VecDeque<GateCleanup>) {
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

    /// Takes a gate agent down with its own token (`DELETE /v1/agent`)
    /// after it could not be kept here (its save failed, or the name was
    /// taken here meanwhile). Never when a registration here holds the same
    /// agent: the gate has one agent per name. A delete that fails on an
    /// outage is tried again on later passes ([`Core::retry_gate_cleanups`]);
    /// one the gate refuses has nothing left to delete with.
    pub(in crate::relay::agents) async fn undo_gate_enrolment(
        &self,
        base_url: &str,
        token: &Secret,
        name: &str,
        agent_id: &str,
    ) {
        if self.gate_agent_held(agent_id) {
            return;
        }
        if let Err(error) = gate_delete_self(base_url, token).await {
            if gate_delete_retryable(&error) {
                let mut cleanup = GateCleanup {
                    base_url: base_url.to_owned(),
                    token: token.clone(),
                    name: name.to_owned(),
                    agent_id: agent_id.to_owned(),
                    recovery: None,
                    refused: false,
                    not_before: Instant::now(),
                };
                cleanup.wait_after(&error);
                self.gate_cleanups
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(cleanup);
            }
            self.hub.activity(
                Level::Warning,
                format!("@{name} could not be removed from relaygate yet: {error}."),
            );
        }
    }

    /// Deletes `alias`, an alias of a gate agent this computer no longer
    /// holds, at relaygate with its own token (`DELETE /v1/agent`). A token
    /// the gate refused (it expired) is replaced first by registering the
    /// alias again with its recovery proof, which reaches the same agent,
    /// and the delete is sent once more with the new one. An outage, at
    /// either step, is tried again on later passes from where it stopped
    /// ([`Core::retry_gate_cleanups`]); a gate that still refuses leaves an
    /// agent that expires with its token.
    pub(in crate::relay::agents) async fn delete_gate_alias(
        &self,
        base_url: &str,
        alias: &AgentAlias,
    ) {
        let recovery = self
            .store
            .read(|s| s.gate_recovery(base_url, &alias.name))
            .or_else(|| alias.gate.as_ref().and_then(|gate| gate.recovery.clone()));
        self.run_gate_cleanups(
            [GateCleanup {
                base_url: base_url.to_owned(),
                token: alias.token.clone(),
                name: alias.name.clone(),
                agent_id: alias.agent_id.clone(),
                recovery,
                refused: false,
                not_before: Instant::now(),
            }]
            .into(),
        )
        .await;
        if !self.gate_name_held(base_url, &alias.name, &alias.agent_id) {
            self.forget_gate_renewal(&alias.name);
        }
    }

    /// One attempt at `cleanup`, under its name's claim and gate lock: the
    /// error to wait out and try again after, if any.
    async fn gate_cleanup_step(&self, cleanup: &mut GateCleanup) -> Option<GateError> {
        let name = cleanup.name.clone();
        let mut renewed = false;
        loop {
            if self.gate_name_held(&cleanup.base_url, &name, &cleanup.agent_id) {
                return None;
            }
            if cleanup.refused {
                let Some(recovery) = cleanup.recovery.clone() else {
                    self.gate_left_behind(&name, &GateError::Unauthenticated);
                    return None;
                };
                match self
                    .register_gate_name_again(&cleanup.base_url, &name, &recovery)
                    .await
                {
                    Ok(token) => {
                        cleanup.token = token;
                        cleanup.refused = false;
                        renewed = true;
                    }
                    Err(error) if gate_delete_retryable(&error) => return Some(error),
                    Err(error) => {
                        self.gate_left_behind(&name, &error);
                        return None;
                    }
                }
            }
            match gate_delete_self(&cleanup.base_url, &cleanup.token).await {
                Ok(()) => return None,
                Err(GateError::Unauthenticated) if !renewed && cleanup.recovery.is_some() => {
                    cleanup.refused = true;
                }
                Err(error) if gate_delete_retryable(&error) => return Some(error),
                Err(error) => {
                    self.gate_left_behind(&name, &error);
                    return None;
                }
            }
        }
    }

    /// A new token for gate agent `name`, whose own was refused: registered
    /// again with `recovery`, the proof kept for its name.
    async fn register_gate_name_again(
        &self,
        base_url: &str,
        name: &str,
        recovery: &Secret,
    ) -> Result<Secret, GateError> {
        let device = self
            .device_token()
            .await
            .map_err(|_| GateError::Unauthenticated)?;
        let issued = gate_register(base_url, &device, name, recovery.expose()).await?;
        Ok(issued.token)
    }

    fn gate_agent_held(&self, agent_id: &str) -> bool {
        self.store.read(|s| {
            s.registrations
                .iter()
                .any(|r| r.agent_ids().iter().any(|id| id == agent_id))
        })
    }

    /// Whether a registration here holds gate agent `agent_id` or the name
    /// `name` at `base_url`, as any of its names.
    fn gate_name_held(&self, base_url: &str, name: &str, agent_id: &str) -> bool {
        self.store.read(|s| {
            s.registrations
                .iter()
                .any(|r| r.agent_id == agent_id || (r.base_url == base_url && r.answers_to(name)))
        })
    }

    /// Deletes gate agent `name` at relaygate with its own token, before
    /// its registration is dropped. A refused token is renewed once and
    /// the delete repeated. A gate that still refuses (the token cannot be
    /// renewed, the name is no longer this person's) leaves nothing this
    /// computer could remove: the agent goes, and what is left expires
    /// with its token. An outage keeps the registration, so removal can be
    /// retried.
    ///
    /// The caller holds `name`'s entry in [`Core::gate_locks`] from before
    /// this until the registration is dropped.
    pub(in crate::relay::agents) async fn remove_at_gate(
        &self,
        registration: &Registration,
        name: &str,
    ) -> Result<(), RpcError> {
        let token = || self.store.read(|s| s.tokens.get(name).cloned());
        let Some(mut current) = token() else {
            return Ok(());
        };
        let mut renewed = false;
        loop {
            match gate_delete_self(&registration.base_url, &current).await {
                Ok(()) => return Ok(()),
                Err(GateError::Unauthenticated) if !renewed => {
                    renewed = true;
                    match self.renew_gate_locked(name, Some(&current)).await {
                        Renewal::Renewed => match token() {
                            Some(next) => {
                                current = next;
                                continue;
                            }
                            None => return Ok(()),
                        },
                        Renewal::Stopped => {
                            self.gate_left_behind(name, &GateError::Unauthenticated);
                            return Ok(());
                        }
                        // Signed out, an outage, a wait: the agent may still
                        // be there, and its recovery proof is what reaches
                        // it again. The registration is kept.
                        Renewal::NotRenewed => {
                            let kind = match self.device_token().await {
                                Ok(_) => ErrorKind::RelaycastUnreachable,
                                Err(_) => ErrorKind::NotSignedIn,
                            };
                            let why = self.gate_error(name).unwrap_or_else(|| {
                                format!("@{name}: its relaygate token was refused and could not be renewed yet.")
                            });
                            return Err(RpcError::new(
                                kind,
                                format!("Could not remove @{name} from relaygate. {why} The registration was kept; retry when the connection is working."),
                            ));
                        }
                    }
                }
                Err(
                    error @ (GateError::Unauthenticated
                    | GateError::Refused { .. }
                    | GateError::NameTaken
                    | GateError::Invalid(_)),
                ) => {
                    self.gate_left_behind(name, &error);
                    return Ok(());
                }
                Err(error) => {
                    let mut mapped = gate_rpc_error(&error, name);
                    mapped.message = format!(
                        "Could not remove @{name} from relaygate. {} The registration was kept; retry when the connection is working.",
                        mapped.message,
                    );
                    return Err(mapped);
                }
            }
        }
    }

    fn gate_left_behind(&self, name: &str, error: &GateError) {
        self.hub.activity(
            Level::Warning,
            format!("@{name} could not be removed from relaygate: {error}. It was removed from this computer and expires at relaygate with its token."),
        );
    }
}

/// Whether a failed `DELETE /v1/agent` may succeed later with the same
/// token: an outage or a rate limit, not a refusal.
fn gate_delete_retryable(error: &GateError) -> bool {
    matches!(
        error,
        GateError::RateLimited { .. } | GateError::Unavailable { .. } | GateError::Other(_)
    )
}
