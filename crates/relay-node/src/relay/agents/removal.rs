//! Removing agents after their deliveries settle, including explicit end of
//! a session Agent Relay spawned and still owns.

use super::roster_publication::rejected_keys::KeyProof;
use super::{key_gone, removal_guards};
use crate::relay::client::{self, delete_once};
use crate::relay::daemon::Core;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::state::{Level, Listing};
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemovalMode {
    /// An ordinary Receive messages change. Integrations must be removed first.
    User,
    /// Confirmed Upload Off also removes integrations belonging to the session.
    UploadExcluded,
    /// Automatic cleanup after an archived session has settled its refusals.
    Archived,
    /// The explicit End Agent action: stop the owned spawn, then remove all
    /// relay resources that belonged to it.
    EndSpawned,
    /// Automatic end of a Grok leader sampled idle. `mark` is the turn that
    /// sample was measured from. A newer turn, or one still running, keeps it.
    /// An explicit End Agent uses [`RemovalMode::EndSpawned`] and still stops
    /// a leader that is working.
    IdleGrok { mark: Option<u64> },
}

// Result of only the final local decision. A retained registration is not
// evidence that remote cleanup was rolled back or that its identity is healthy.
enum RemovalFailure {
    /// A fresh file decision found no canonical or related owner. No next
    /// by-name DELETE is permitted; captured local teardown still must settle.
    Absent,
    Local(RpcError),
    Remote(relaycast::RelayError),
}
impl From<RpcError> for RemovalFailure {
    fn from(error: RpcError) -> Self {
        Self::Local(error)
    }
}
impl From<relaycast::RelayError> for RemovalFailure {
    fn from(error: relaycast::RelayError) -> Self {
        Self::Remote(error)
    }
}

enum KeyRemoval {
    Current(Registration, WorkspaceRemovalAttempt),
    Absent(Registration, WorkspaceRemovalAttempt),
}

enum RemovalPreparation {
    Proceed,
    Deferred,
    Absent,
}

enum RemovalCommit {
    Removed,
    AlreadyAbsent,
    Kept { same_owner: bool },
}

impl RemovalMode {
    fn removes_integrations(self) -> bool {
        self != RemovalMode::User
    }
}

// Credential rotation may change keys/tokens while removing this identity.
// Those changes cannot justify deleting a different owner, route or launch.
pub(super) fn same_archived_removal_owner_scope(
    current: &Registration,
    expected: &Registration,
) -> bool {
    current.name == expected.name
        && current.agent_id == expected.agent_id
        && current.target == expected.target
        && current.base_url == expected.base_url
        && current.control_url == expected.control_url
        && current.gate.is_some() == expected.gate.is_some()
        // Taking over the same invocation ends the captured cleanup's local
        // authority before its next effect, not only at the final Store CAS.
        && current.spawn.as_ref().map(|s| &s.taken_over_at)
            == expected.spawn.as_ref().map(|s| &s.taken_over_at)
        && current
            .spawn
            .as_ref()
            .map(|s| (&s.invocation_id, s.gate_launch))
            == expected
                .spawn
                .as_ref()
                .map(|s| (&s.invocation_id, s.gate_launch))
}

// PRE-EFFECT fence stays exact: do not DELETE an old alias that another
// writer already retired/reassigned before this decision.
fn same_archived_removal_identity(current: &Registration, expected: &Registration) -> bool {
    same_archived_removal_owner_scope(current, expected)
        && current.alias.as_ref().map(|a| (&a.name, &a.agent_id))
            == expected.alias.as_ref().map(|a| (&a.name, &a.agent_id))
        && current
            .retired()
            .map(|a| (&a.name, &a.agent_id))
            .eq(expected.retired().map(|a| (&a.name, &a.agent_id)))
}

// FINAL LOCAL CAS ONLY: our successful remote alias removals deliberately
// erased their exact local metadata. Accept deletion-only progress, never a
// newly added or remapped (name, ID) pair. This does not undo remote effects
// or provide atomic fencing against writes after the pre-effect decision.
fn same_archived_removal_after_alias_cleanup(
    current: &Registration,
    expected: &Registration,
) -> bool {
    same_archived_removal_owner_scope(current, expected)
        && current.spawn.as_ref().map(|s| &s.taken_over_at)
            == expected.spawn.as_ref().map(|s| &s.taken_over_at)
        // Only deletion-only resource progress belongs to this cleanup.
        // Never forget resources acquired during the canonical DELETE.
        && current.webhook.as_ref().is_none_or(|w| expected.webhook.as_ref() == Some(w))
        && current.integration_channel_id.as_ref().is_none_or(|c| expected.integration_channel_id.as_ref() == Some(c))
        && current.integration_channel_name.as_ref().is_none_or(|c| expected.integration_channel_name.as_ref() == Some(c))
        && current.integrations.iter().flatten().all(|entry| expected.integrations.iter().flatten().any(|old| {
            // Our checked cleanup may leave a pending/terminal record when
            // an explicitly refused resource is reported as left behind.
            // These lifecycle bits are not newly acquired remote resources.
            let mut resources = entry.clone();
            resources.ready = old.ready;
            resources.removal_cleanup = old.removal_cleanup;
            resources.terminal = old.terminal;
            resources == *old
        }))
        && current.alias.as_ref().is_none_or(|alias| {
            expected.alias.as_ref().is_some_and(|before| {
                alias.name == before.name && alias.agent_id == before.agent_id
            })
        })
        && current.retired().all(|alias| {
            expected
                .retired()
                .any(|before| alias.name == before.name && alias.agent_id == before.agent_id)
        })
}

// Remote alias work is distinct from the ledger's local stop authority. A
// normal retirement may invalidate a stop without erasing unstarted resources.
// Nothing here is serialized, nor is a restart/crash recovery claimed.
#[derive(Clone)]
pub(super) struct AbsentGateAliasCleanup {
    // Completion bookkeeping only, never permission for another effect.
    // A verified node carryover can relabel owner during an admitted await.
    identity: std::sync::Arc<()>,
    owner: Registration,
    pending: Vec<crate::relay::store::AgentAlias>,
    started: Vec<(String, String, Secret)>,
}

// Captured Relaycast work is separate from local spawn/Gate cleanup. The
// legacy channel/agent DELETE routes accept mutable names, not expected IDs.
// Retaining their exact IDs is evidence for a later same-owner removal, NEVER
// authority to DELETE while the local owner is absent, related or replaced.
// Memory only: restart/crash recovery and remote atomic fencing are not claimed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WorkspaceRemovalResource {
    Webhook(String),
    Channel { name: String, id: String },
    Agent { name: String, id: String },
}

impl WorkspaceRemovalResource {
    fn path(&self) -> String {
        let (kind, name) = match self {
            Self::Webhook(id) => ("webhooks", id),
            Self::Channel { name, .. } => ("channels", name),
            Self::Agent { name, .. } => ("agents", name),
        };
        format!("/v1/{kind}/{}", crate::relay::sdk_gaps::segment(name))
    }

    fn describe(&self) -> String {
        match self {
            Self::Webhook(id) => format!("webhook {id}"),
            Self::Channel { name, id } => format!("channel #{name} ({id})"),
            Self::Agent { name, id } => format!("agent @{name} ({id})"),
        }
    }
}

pub(super) struct WorkspaceRemovalCleanup {
    identity: std::sync::Arc<()>,
    owner: Registration,
    // Includes the actual legacy fallback key when owner.workspace_key is None.
    key: Option<Secret>,
    pending: Vec<WorkspaceRemovalResource>,
}

struct WorkspaceRemovalAttempt {
    identity: std::sync::Arc<()>,
    key: Option<Secret>,
    pending: Vec<WorkspaceRemovalResource>,
}

fn workspace_removal_resources(owner: &Registration) -> Vec<WorkspaceRemovalResource> {
    let mut pending = Vec::new();
    if let Some(webhook) = &owner.webhook {
        pending.push(WorkspaceRemovalResource::Webhook(webhook.id.clone()));
        pending.push(WorkspaceRemovalResource::Channel {
            name: webhook.channel_name.clone(),
            id: webhook.channel_id.clone(),
        });
    }
    if let Some(name) = &owner.integration_channel_name {
        let resource = WorkspaceRemovalResource::Channel {
            name: name.clone(),
            id: owner.integration_channel_id.clone().unwrap_or_default(),
        };
        if !pending.contains(&resource) {
            pending.push(resource);
        }
    }
    for alias in owner.alias.iter().chain(owner.retired()) {
        let resource = WorkspaceRemovalResource::Agent {
            name: alias.name.clone(),
            id: alias.agent_id.clone(),
        };
        if !pending.contains(&resource) {
            pending.push(resource);
        }
    }
    pending.push(WorkspaceRemovalResource::Agent {
        name: owner.name.clone(),
        id: owner.agent_id.clone(),
    });
    pending
}

fn same_workspace_removal_scope(a: &Registration, b: &Registration) -> bool {
    same_absent_gate_alias_scope(a, b)
        && same_archived_removal_identity(a, b)
        && a.workspace_key == b.workspace_key
        && a.webhook == b.webhook
        && a.integration_channel_id == b.integration_channel_id
        && a.integration_channel_name == b.integration_channel_name
        && a.integrations == b.integrations
}

pub(super) fn same_absent_gate_alias_scope(a: &Registration, b: &Registration) -> bool {
    same_archived_removal_owner_scope(a, b)
        && a.spawn.as_ref().map(|s| {
            (
                &s.node_id,
                &s.node_name,
                &s.harness,
                s.process,
                &s.taken_over_at,
            )
        }) == b.spawn.as_ref().map(|s| {
            (
                &s.node_id,
                &s.node_name,
                &s.harness,
                s.process,
                &s.taken_over_at,
            )
        })
}

impl Core {
    /// Takes the agent off the relay: after any delivery in flight finishes,
    /// its webhook, integration channel and Relaycast identity are removed,
    /// followed by the local registration.
    pub async fn unregister(&self, name: &str) -> Result<(), RpcError> {
        self.unregister_with_integrations(name, RemovalMode::User)
            .await
    }

    /// The person confirmed taking this session off the relay while deleting
    /// its Cloud copy: [`Core::unregister`], integrations included, for both
    /// manual and automatic registrations.
    pub async fn unregister_upload_excluded(&self, name: &str) -> Result<(), RpcError> {
        self.unregister_with_integrations(name, RemovalMode::UploadExcluded)
            .await
    }

    /// Ends an agent this computer spawned and still owns, then removes its
    /// relay identity. The action lock serializes this with a Cloud release
    /// or take over; removal's delivery locks keep a new turn from starting
    /// between the last check and the stop.
    pub async fn end_spawned_agent(&self, name: &str) -> Result<(), RpcError> {
        let _agent = self.lock_spawn_action(name).await;
        self.unregister_with_integrations(name, RemovalMode::EndSpawned)
            .await
    }

    /// Ends the spawned Grok leader `name` only while it is still `agent_id`
    /// and still the idle stretch `mark` named. The action lock covers the
    /// identity check. The delivery locks inside removal cover the turn
    /// check, so a message injected after the idle sample is left running.
    pub async fn end_idle_grok_leader(
        &self,
        name: &str,
        agent_id: &str,
        mark: Option<u64>,
    ) -> Result<(), RpcError> {
        let _agent = self.lock_spawn_action(name).await;
        let expected = match self.registration_named(name) {
            Ok(current) if current.agent_id == agent_id => current,
            _ => return Ok(()),
        };
        self.end_idle_grok_leader_owned(&expected, mark, std::sync::Arc::new(|| true), _agent)
            .await
    }

    /// Observation retains its scheduled-pass admission; never wait for an
    /// action held by a takeover which may itself be waiting for observation.
    pub(crate) async fn try_end_idle_grok_leader_checked(
        &self,
        expected: &Registration,
        mark: Option<u64>,
        check: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), RpcError> {
        let Some(_agent) = self.try_lock_spawn_action(&expected.name) else {
            return Ok(());
        };
        self.end_idle_grok_leader_owned(expected, mark, check, _agent)
            .await
    }

    pub(crate) async fn end_idle_grok_leader_checked(
        &self,
        expected: &Registration,
        mark: Option<u64>,
        check: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), RpcError> {
        let _agent = self.lock_spawn_action(&expected.name).await;
        self.end_idle_grok_leader_owned(expected, mark, check, _agent)
            .await
    }

    /// Once admitted, the exact action and all final bookkeeping belong to
    /// the owned task, through its blocking release worker and ledger commit.
    /// Dropping the observation caller only drops its JoinHandle waiter.
    async fn end_idle_grok_leader_owned(
        &self,
        expected: &Registration,
        mark: Option<u64>,
        check: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
        action: impl Drop + Send + 'static,
    ) -> Result<(), RpcError> {
        let core = self.arc().ok_or_else(|| {
            RpcError::new(
                ErrorKind::Internal,
                "The idle cleanup owner is unavailable.",
            )
        })?;
        let owned = core.clone();
        let expected = expected.clone();
        match core
            .spawn_owned_write(async move {
                let _action = action;
                owned
                    .end_idle_grok_leader_held(&expected, mark, check)
                    .await
            })
            .await
        {
            Ok(result) => result,
            Err(error) => {
                if error.is_panic() {
                    crate::relay::server::discard_panic_payload(error.into_panic());
                }
                Err(RpcError::new(
                    ErrorKind::Internal,
                    "The owned idle cleanup stopped unexpectedly.",
                ))
            }
        }
    }

    async fn end_idle_grok_leader_held(
        &self,
        expected: &Registration,
        mark: Option<u64>,
        check: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), RpcError> {
        if !check() {
            return Ok(());
        }
        self.unregister_with_integrations_expected(
            &expected.name,
            RemovalMode::IdleGrok { mark },
            Some(expected),
            Some(check),
        )
        .await
    }

    pub(super) async fn unregister_archived(&self, name: &str) -> Result<(), RpcError> {
        self.unregister_with_integrations(name, RemovalMode::Archived)
            .await
    }

    // Exact production archived-removal caller for the sibling spawn lifecycle
    // regression only; no visibility change in the shipped Core API.
    #[cfg(test)]
    pub(crate) async fn unregister_archived_for_spawn_fence_test(
        &self,
        name: &str,
    ) -> Result<(), RpcError> {
        self.unregister_archived(name).await
    }

    async fn unregister_with_integrations(
        &self,
        name: &str,
        mode: RemovalMode,
    ) -> Result<(), RpcError> {
        self.unregister_with_integrations_expected(name, mode, None, None)
            .await
    }

    async fn unregister_with_integrations_expected(
        &self,
        name: &str,
        mode: RemovalMode,
        expected: Option<&Registration>,
        before_end: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), RpcError> {
        let registration = self.registration_named(name)?;
        if expected.is_some_and(|captured| {
            !crate::relay::spawn::same_observed_spawn_scope(captured, &registration)
        }) {
            return Ok(());
        }
        // Spawn/release/take-over hold agent/<name>. Ordinary cleanup did
        // not, so a new invocation could replace its ledger during stop.
        // Acquire without waiting BEFORE delivery locks: no reverse-order
        // action wait is introduced. Explicit end/idle entry points already
        // hold this same action guard across their complete removal call.
        let mut _spawn_action = if registration.spawn.is_some() && !mode.ends_owned_spawn() {
            Some(self.try_lock_spawn_action(name).ok_or_else(|| {
                RpcError::new(ErrorKind::Busy,
                    "This spawned agent is changing; cleanup was not started. Retry after its current action finishes.")
            })?)
        } else {
            None
        };
        let (_changing, _delivering) = removal_guards(
            &self.target_locks,
            &self.agent_locks,
            &registration.target.key(),
            name,
        )
        .await;
        let locked_registration = registration;
        // Another StoreHandle may have persisted a spawn while these locks
        // waited. A cached read cannot make the post-wait action decision.
        let (fresh, confirmed_absence) = self
            .store
            .update_current(|store| {
                let fresh = store.registration_named(name).cloned();
                let absent = fresh.is_none()
                    && !store.registrations.iter().any(|r| {
                        r.answers_to(name)
                            || r.agent_id == locked_registration.agent_id
                            || r.target == locked_registration.target
                    });
                (fresh, absent)
            })
            .map_err(|_| {
                RpcError::new(ErrorKind::StoreFailed,
            "This computer could not read current removal ownership; cleanup was not started.")
            })?;
        let mut registration = match fresh {
            Some(current) => current,
            None if confirmed_absence && mode == RemovalMode::Archived => {
                // Nothing may recreate or canonically DELETE this captured
                // owner. Keep exact local teardown before any alias wait;
                // stop still makes a fresh file/invocation decision afterward.
                self.remember_absent_spawn_cleanup(&locked_registration);
                self.remember_absent_gate_alias_cleanup(&locked_registration);
                let mut _aliases = Vec::new();
                for alias in locked_registration.names().into_iter().skip(1) {
                    _aliases.push(self.agent_locks.get(&alias).lock_owned().await);
                }
                return self.finish_absent_removal(&locked_registration).await;
            }
            None => return Err(RpcError::new(ErrorKind::Busy,
                "This captured removal owner is absent or replaced; no canonical DELETE was attempted. Inspect the current identity before retrying.")),
        };
        if expected.is_some_and(|captured| {
            !crate::relay::spawn::same_observed_spawn_scope(captured, &registration)
        }) {
            return Ok(());
        }
        // These guards belong to the originally captured subject/target. Do
        // not turn a fresh read into permission to clean up a replacement.
        // A newly attached spawn is supported only through the nonwaiting
        // action reacquisition below; an existing invocation remains exact.
        if registration.name != locked_registration.name
            || registration.agent_id != locked_registration.agent_id
            || registration.target != locked_registration.target
            || registration.base_url != locked_registration.base_url
            || registration.control_url != locked_registration.control_url
            || registration.gate.is_some() != locked_registration.gate.is_some()
            || locked_registration.spawn.as_ref().is_some_and(|spawn| {
                registration
                    .spawn
                    .as_ref()
                    .map(|current| (&current.invocation_id, current.gate_launch))
                    != Some((&spawn.invocation_id, spawn.gate_launch))
            })
        {
            return Err(RpcError::new(ErrorKind::Busy,
                "This agent's removal ownership changed while cleanup waited; its current registration was kept. Retry using the current agent."));
        }
        // Restore-origin may attach a spawn while these delivery locks wait.
        // Recheck the actual row before stop/forget; this nonwaiting attempt
        // does not introduce an action-lock wait after delivery locks.
        if registration.spawn.is_some() && !mode.ends_owned_spawn() && _spawn_action.is_none() {
            _spawn_action = Some(self.try_lock_spawn_action(name).ok_or_else(|| {
                RpcError::new(ErrorKind::Busy, "This agent became spawned while cleanup waited; its current action was kept. Retry after it finishes.")
            })?);
        }
        // A delivery in flight through any alias finishes first, too.
        let mut _delivering_aliases = Vec::new();
        for alias in registration.names().into_iter().skip(1) {
            _delivering_aliases.push(self.agent_locks.get(&alias).lock_owned().await);
        }
        if mode == RemovalMode::Archived {
            // An alias delivery guard can await AFTER the first fresh owner
            // read. Complete a newly confirmed absence here too; otherwise
            // prepare_removal would silently defer an owner no longer listed.
            let after_alias_wait = self.store.update_current(|store| {
                match store.registration_named(name) {
                    Some(current) if same_archived_removal_identity(current, &registration) => Some(false),
                    Some(_) => None,
                    None if !store.registrations.iter().any(|r|
                        r.answers_to(name) || r.agent_id == registration.agent_id || r.target == registration.target) => Some(true),
                    None => None,
                }
            }).map_err(|_| RpcError::new(ErrorKind::StoreFailed,
                "Current removal ownership could not be checked after the alias delivery wait; cleanup was not started."))?;
            match after_alias_wait {
                Some(true) => return self.finish_absent_removal(&registration).await,
                Some(false) => {},
                None => return Err(RpcError::new(ErrorKind::Busy,
                    "Removal ownership changed during the alias delivery wait; the current registration was kept.")),
            }
        }
        match self
            .prepare_removal(&registration, name, mode, before_end)
            .await?
        {
            RemovalPreparation::Proceed => {}
            RemovalPreparation::Deferred => return Ok(()),
            RemovalPreparation::Absent => return self.finish_absent_removal(&registration).await,
        }
        if mode.removes_integrations() {
            // Carry only this helper's initial/pending/final exact-CAS
            // snapshots, including its proved credential/resource progress.
            // A post-await arbitrary row is never removal authority.
            registration = self.remove_integrations(&registration, name, mode).await?;
        }
        // Held until the registration is dropped: a renewal can neither
        // run between the gate's delete and that, nor register it again.
        let _renewals = match &registration.gate {
            Some(_) => Some(self.gate_locks.get(name).lock_owned().await),
            None => None,
        };
        let launched_at_gate = registration
            .spawn
            .as_ref()
            .is_some_and(|spawn| spawn.gate_launch);
        let (cleanup_scope, workspace_attempt) = if registration.gate.is_some() {
            self.remove_at_gate(&registration, name, mode == RemovalMode::Archived)
                .await?;
            (registration.clone(), None)
        } else if !launched_at_gate {
            match self
                .remove_with_key(&registration, name, mode == RemovalMode::Archived)
                .await?
            {
                KeyRemoval::Current(scope, attempt) => (scope, Some(attempt)),
                KeyRemoval::Absent(scope, attempt) => {
                    return self
                        .finish_absent_removal_with_attempt(&scope, Some(attempt))
                        .await
                }
            }
        } else {
            (registration.clone(), None)
        };
        // A launched agent of a gate-only install has no workspace key: its
        // relaygate registration is ended with its own token once the
        // registration is dropped (`release_launch_gate`, below).
        let commit = if mode == RemovalMode::Archived {
            // Remote work awaited since the first decision. Never delete a
            // replacement/local revived registration by an old due name.
            // This cannot undo a remote effect already performed meanwhile.
            let ended = self.spawned_seen_ended();
            let now = chrono::Utc::now();
            self.store.update_current(|store| {
                let Some(current) = store.registrations.iter().find(|r| r.name == name) else {
                    return RemovalCommit::AlreadyAbsent;
                };
                let same_owner = same_archived_removal_owner_scope(current, &cleanup_scope);
                let allowed = same_archived_removal_after_alias_cleanup(current, &cleanup_scope)
                    && !store.has_pending_refusal_for(current)
                    && super::roster_publication::current_removal_due(store, current, &ended, now);
                if allowed {
                    store.remove(name);
                    RemovalCommit::Removed
                } else {
                    RemovalCommit::Kept { same_owner }
                }
            })
        } else {
            // Explicit cleanup also awaited remote work. Only the captured
            // owner/resources may be forgotten; archive due/refusal policy
            // remains specific to the archived branch above.
            self.store.update_current(|store| {
                let Some(current) = store.registration_named(name) else {
                    return RemovalCommit::AlreadyAbsent;
                };
                let same_owner = same_archived_removal_owner_scope(current, &cleanup_scope);
                if same_archived_removal_after_alias_cleanup(current, &cleanup_scope) {
                    store.remove(name);
                    RemovalCommit::Removed
                } else {
                    RemovalCommit::Kept { same_owner }
                }
            })
        }.map_err(|error| {
            RpcError::new(
                ErrorKind::StoreFailed,
                if launched_at_gate && registration.gate.is_none() {
                    format!("This computer could not save cleanup for @{name}; its Gate launch has not been released by this call. {error}")
                } else {
                    format!("@{name} was removed from Agent Relay, but this computer could not save that. {error}")
                },
            )
        })?;
        match commit {
            RemovalCommit::Removed => {}
            RemovalCommit::AlreadyAbsent => {
                return self
                    .finish_absent_removal_with_attempt(&cleanup_scope, workspace_attempt)
                    .await;
            }
            RemovalCommit::Kept { same_owner } => {
                // Resync only the current saved identities/credentials. Never
                // re-register, delete, or adopt the retained identity here.
                // This cannot undo any remote effects from the old decision.
                self.sync_agents().await;
                self.hub.invalidated(Listing::Agents);
                let detail = if same_owner {
                    "this same identity changed during cleanup and was kept"
                } else {
                    "this name now records a different identity or route, which was kept"
                };
                let error = RpcError::new(ErrorKind::Busy, format!(
                    "Cleanup for @{name} reached its local commit, but {detail}. Remote resources may already be removed. Verify or reconnect the current identity before retrying cleanup."
                ));
                self.hub.activity(Level::Warning, error.message.clone());
                return Err(error);
            }
        }
        self.forget_workspace_removal_progress(&cleanup_scope);
        self.stop_spawned(&registration);
        self.forget_agent_and_alias(&registration);
        self.forget_gate_renewal(name);
        if let (None, Some(spawn)) = (&registration.gate, &registration.spawn) {
            // A launched agent's relaygate registration ends with it.
            self.release_launch_gate(name, &spawn.invocation_id).await;
        }
        if registration.gate.is_some() {
            // Its aliases are gate agents of their own: each is deleted with
            // its own token, now that nothing here holds it.
            for alias in registration.alias.iter().chain(registration.retired()) {
                self.delete_gate_alias(&registration.base_url, alias).await;
            }
        }
        self.sync_agents().await;
        self.hub.invalidated(Listing::Agents);
        let left = match registration.alias_name() {
            Some(alias) => format!("@{alias} (@{name}) left the relay."),
            None => format!("@{name} left the relay."),
        };
        self.hub.activity(Level::Info, left);
        Ok(())
    }

    // Called with the original removal guards held. A later exact-owner retry
    // reuses only confirmed progress; no memo can supply a fresh registration,
    // credential, route, resource or permission to send while absent.
    fn workspace_removal_attempt(
        &self,
        owner: &Registration,
        key: Option<Secret>,
    ) -> WorkspaceRemovalAttempt {
        let mut held = self.gate_renewals.lock().unwrap();
        if let Some(cleanup) = held.workspace_removal_cleanups.iter().find(|cleanup| {
            same_workspace_removal_scope(&cleanup.owner, owner) && cleanup.key == key
        }) {
            return WorkspaceRemovalAttempt {
                identity: cleanup.identity.clone(),
                key: cleanup.key.clone(),
                pending: cleanup.pending.clone(),
            };
        }
        let identity = std::sync::Arc::new(());
        let pending = workspace_removal_resources(owner);
        held.workspace_removal_cleanups
            .push(WorkspaceRemovalCleanup {
                identity: identity.clone(),
                owner: owner.clone(),
                key: key.clone(),
                pending: pending.clone(),
            });
        WorkspaceRemovalAttempt {
            identity,
            key,
            pending,
        }
    }

    // Reporting/retention only: no current key can reset already captured
    // progress while the owner is absent. An actual retry also matches key.
    fn workspace_removal_for_absence(&self, owner: &Registration) -> WorkspaceRemovalAttempt {
        if let Some(attempt) = self
            .gate_renewals
            .lock()
            .unwrap()
            .workspace_removal_cleanups
            .iter()
            .find(|cleanup| same_workspace_removal_scope(&cleanup.owner, owner))
            .map(|cleanup| WorkspaceRemovalAttempt {
                identity: cleanup.identity.clone(),
                key: cleanup.key.clone(),
                pending: cleanup.pending.clone(),
            })
        {
            return attempt;
        }
        self.workspace_removal_attempt(owner, self.key_for(owner))
    }

    fn save_workspace_removal_progress(
        &self,
        owner: &Registration,
        attempt: &WorkspaceRemovalAttempt,
    ) {
        let mut held = self.gate_renewals.lock().unwrap();
        if let Some(cleanup) = held
            .workspace_removal_cleanups
            .iter_mut()
            .find(|cleanup| std::sync::Arc::ptr_eq(&cleanup.identity, &attempt.identity))
        {
            // Only the original attempt's proved key/own alias-save progress.
            // Never adopt an arbitrary post-await Store row.
            cleanup.owner = owner.clone();
            cleanup.key = attempt.key.clone();
            cleanup.pending = attempt.pending.clone();
        }
    }

    fn forget_workspace_removal_progress(&self, owner: &Registration) {
        self.gate_renewals
            .lock()
            .unwrap()
            .workspace_removal_cleanups
            .retain(|cleanup| {
                !same_workspace_removal_scope(&cleanup.owner, owner) || !cleanup.pending.is_empty()
            });
    }

    #[cfg(test)]
    pub(in crate::relay::agents) fn workspace_removal_progress_for_test(
        &self,
    ) -> Vec<(Registration, Vec<WorkspaceRemovalResource>)> {
        self.gate_renewals
            .lock()
            .unwrap()
            .workspace_removal_cleanups
            .iter()
            .map(|cleanup| (cleanup.owner.clone(), cleanup.pending.clone()))
            .collect()
    }

    /// Captured only after a fresh absence decision while removal's guards
    /// are owned. A new capture may add exact credentials for this same immutable
    /// subject, but never resets a credential already handed to Gate cleanup while
    /// this memo has unfinished work. Once fully settled, a later fresh
    /// capture is a new cleanup request with fresh ownership checks.
    fn remember_absent_gate_alias_cleanup(&self, registration: &Registration) {
        if registration.gate.is_none() {
            return;
        }
        let aliases: Vec<_> = registration
            .alias
            .iter()
            .chain(registration.retired())
            .cloned()
            .collect();
        if aliases.is_empty() {
            return;
        }
        let mut renewals = self.gate_renewals.lock().unwrap();
        let index = match renewals
            .absent_alias_cleanups
            .iter()
            .position(|held| same_absent_gate_alias_scope(&held.owner, registration))
        {
            Some(index) => index,
            None => {
                renewals.absent_alias_cleanups.push(AbsentGateAliasCleanup {
                    identity: std::sync::Arc::new(()),
                    owner: registration.clone(),
                    pending: Vec::new(),
                    started: Vec::new(),
                });
                renewals.absent_alias_cleanups.len() - 1
            }
        };
        let held = &mut renewals.absent_alias_cleanups[index];
        for alias in aliases {
            let credential = (
                alias.name.clone(),
                alias.agent_id.clone(),
                alias.token.clone(),
            );
            if !held.started.contains(&credential)
                && !held.pending.iter().any(|a| {
                    a.name == alias.name && a.agent_id == alias.agent_id && a.token == alias.token
                })
            {
                held.pending.push(alias);
            }
        }
    }

    pub(super) fn pending_absent_gate_aliases(
        &self,
        registration: &Registration,
    ) -> Option<Vec<crate::relay::store::AgentAlias>> {
        self.gate_renewals
            .lock()
            .unwrap()
            .absent_alias_cleanups
            .iter()
            .find(|held| same_absent_gate_alias_scope(&held.owner, registration))
            .map(|held| held.pending.clone())
    }

    pub(crate) fn has_absent_gate_alias_cleanup(&self, registration: &Registration) -> bool {
        self.pending_absent_gate_aliases(registration)
            .is_some_and(|pending| !pending.is_empty())
    }

    /// Called only for the exact before/after pair actually saved by carryover.
    /// No reselect/adoption: only node labels may differ, and pending/started
    /// alias metadata is left intact. Never hold the ledger lock here.
    pub(crate) fn carryover_absent_gate_alias_cleanup(
        &self,
        before: &Registration,
        after: &Registration,
    ) {
        let (Some(_), Some(next)) = (&before.spawn, &after.spawn) else {
            return;
        };
        let mut justified = before.clone();
        let spawn = justified.spawn.as_mut().unwrap();
        spawn.node_id = next.node_id.clone();
        spawn.node_name = next.node_name.clone();
        if justified != *after {
            return;
        }
        let mut renewals = self.gate_renewals.lock().unwrap();
        for held in &mut renewals.absent_alias_cleanups {
            if same_absent_gate_alias_scope(&held.owner, before) {
                let spawn = held.owner.spawn.as_mut().unwrap();
                spawn.node_id = next.node_id.clone();
                spawn.node_name = next.node_name.clone();
            }
        }
    }

    async fn resume_absent_gate_alias_cleanup(
        &self,
        registration: &Registration,
    ) -> Result<(), RpcError> {
        let (identity, pending) = {
            let renewals = self.gate_renewals.lock().unwrap();
            let held = renewals.absent_alias_cleanups.iter()
                .find(|held| same_absent_gate_alias_scope(&held.owner, registration))
                .ok_or_else(|| RpcError::new(ErrorKind::Busy,
                    "This captured Gate alias cleanup is no longer retained; no alias work was started."))?;
            (held.identity.clone(), held.pending.clone())
        };
        for alias in pending {
            // Keep the original complete Store/launch/observed-scope fence.
            let absent = self.absent_spawn_owner_current(registration).map_err(|_| RpcError::new(ErrorKind::StoreFailed,
                "The absent owner's current state could not be read before alias cleanup; every unstarted exact alias remains retained."))?;
            if !absent {
                return Err(RpcError::new(ErrorKind::Busy,
                "A current registration, launch or observed owner holds this captured subject; its remaining aliases were kept."));
            }
            self.delete_gate_alias_for_absent_owner(registration, &alias)
                .await?;
            // This helper completed or transferred the exact alias to its
            // existing owned retry queue. Do not retry it from this memo too.
            let credential = (
                alias.name.clone(),
                alias.agent_id.clone(),
                alias.token.clone(),
            );
            let mut renewals = self.gate_renewals.lock().unwrap();
            // A real saved carryover may have changed only this memo's node
            // labels while the request was in flight. Complete this exact
            // already-admitted credential by its stable memo identity. Every NEXT
            // effect still requires the full fresh scope check above.
            let held = renewals.absent_alias_cleanups.iter_mut()
                .find(|held| std::sync::Arc::ptr_eq(&held.identity, &identity))
                .ok_or_else(|| RpcError::new(ErrorKind::Busy,
                    "This completed alias request lost its retained cleanup identity; local teardown remains deferred."))?;
            held.pending.retain(|a| {
                a.name != alias.name || a.agent_id != alias.agent_id || a.token != alias.token
            });
            if !held.started.contains(&credential) {
                held.started.push(credential);
            }
        }
        let mut renewals = self.gate_renewals.lock().unwrap();
        let index = renewals.absent_alias_cleanups.iter()
            .position(|held| std::sync::Arc::ptr_eq(&held.identity, &identity))
            .ok_or_else(|| RpcError::new(ErrorKind::Busy,
                "This captured cleanup identity is no longer retained; local teardown remains deferred."))?;
        if !renewals.absent_alias_cleanups[index].pending.is_empty() {
            return Err(RpcError::new(
                ErrorKind::Busy,
                "A fresh captured alias was added during cleanup; its work remains retained.",
            ));
        }
        renewals.absent_alias_cleanups.remove(index);
        Ok(())
    }

    /// One finite, nonwaiting guard attempt per retained subject on the
    /// existing Gate maintenance pass. No mutex spans a Gate request.
    pub(crate) async fn retry_absent_gate_alias_cleanups(&self) {
        if self.stopping() {
            return;
        }
        let pending: Vec<_> = self
            .gate_renewals
            .lock()
            .unwrap()
            .absent_alias_cleanups
            .iter()
            .map(|held| held.owner.clone())
            .collect();
        for captured in pending {
            if self.stopping() {
                return;
            }
            let Some(_action) = self.try_lock_spawn_action(&captured.name) else {
                continue;
            };
            let Ok(_target) = self
                .target_locks
                .get(&captured.target.key())
                .try_lock_owned()
            else {
                continue;
            };
            let Ok(_delivery) = self.agent_locks.get(&captured.name).try_lock_owned() else {
                continue;
            };
            let Some(aliases) = self.pending_absent_gate_aliases(&captured) else {
                continue;
            };
            let mut _aliases = Vec::new();
            let mut available = true;
            // Pair identity is (name, agent ID), but delivery serialization
            // is by name. A fresh capture may retain two IDs for one name;
            // acquire that guard once, and never reacquire our canonical one.
            let mut delivery_names = std::collections::HashSet::from([captured.name.clone()]);
            for alias in &aliases {
                if !delivery_names.insert(alias.name.clone()) {
                    continue;
                }
                match self.agent_locks.get(&alias.name).try_lock_owned() {
                    Ok(held) => _aliases.push(held),
                    Err(_) => {
                        available = false;
                        break;
                    }
                }
            }
            if !available || self.stopping() {
                continue;
            }
            let _ = self.resume_absent_gate_alias_cleanup(&captured).await;
        }
    }

    /// Called only after a fresh complete absence decision, with this
    /// captured owner's action/target/delivery (including alias) guards held.
    /// The memo precedes all later awaits/fallible checks, and never becomes
    /// permission to stop a current/reattached registration.
    async fn finish_absent_removal(&self, registration: &Registration) -> Result<(), RpcError> {
        self.finish_absent_removal_with_attempt(registration, None)
            .await
    }

    // A started workspace removal carries its exact credential/progress. A
    // pre-attempt absence still cannot acquire remote authority from a memo.
    async fn finish_absent_removal_with_attempt(
        &self,
        registration: &Registration,
        attempt: Option<WorkspaceRemovalAttempt>,
    ) -> Result<(), RpcError> {
        // Retain responsibility BEFORE fallible local teardown. This is not a
        // remote retry: name-only cleanup cannot be authorized by absence.
        let workspace = (registration.gate.is_none()
            && !registration
                .spawn
                .as_ref()
                .is_some_and(|spawn| spawn.gate_launch))
        .then(|| attempt.unwrap_or_else(|| self.workspace_removal_for_absence(registration)));
        self.remember_absent_spawn_cleanup(registration);
        if registration.gate.is_some() {
            self.remember_absent_gate_alias_cleanup(registration);
            let pending = self
                .pending_absent_gate_aliases(registration)
                .unwrap_or_default();
            let mut held_names: std::collections::HashSet<_> =
                registration.names().into_iter().collect();
            let mut _retained_deliveries = Vec::new();
            // The caller already owns this capture's canonical/alias names.
            // Older unfinished captures may contain extra names. Acquire each
            // once without waiting under these guards; a busy name keeps ALL
            // unstarted work and local teardown for the next maintenance pass.
            for alias in &pending {
                if !held_names.insert(alias.name.clone()) {
                    continue;
                }
                let held = self.agent_locks.get(&alias.name).try_lock_owned().map_err(|_|
                    RpcError::new(ErrorKind::Busy,
                        "A retained alias still has a delivery in flight; its exact cleanup and local teardown were kept."))?;
                _retained_deliveries.push(held);
            }
            if !pending.is_empty() {
                self.resume_absent_gate_alias_cleanup(registration).await?;
            }
            if self.has_absent_gate_alias_cleanup(registration) {
                return Err(RpcError::new(
                    ErrorKind::Busy,
                    "Retained alias cleanup is still pending; the captured spawn was not stopped.",
                ));
            }
        }
        let stopped = self.stop_absent_spawned(registration).map_err(|_| RpcError::new(
            ErrorKind::StoreFailed,
            "The already absent spawn could not be checked safely before teardown; this Core retained its exact cleanup for a later maintenance pass.",
        ))?;
        if stopped {
            self.forget_absent_spawn_cleanup(registration);
            if let (None, Some(spawn)) = (&registration.gate, &registration.spawn) {
                self.release_launch_gate(&registration.name, &spawn.invocation_id)
                    .await;
            }
        }
        self.sync_agents().await;
        self.hub.invalidated(Listing::Agents);
        if !stopped {
            return Err(RpcError::new(ErrorKind::Busy,
                "Remote resources may already be removed, but a current local launch or registration was kept; exact old teardown remains deferred, not applied by name."));
        }
        if let Some(workspace) = workspace {
            if !workspace.pending.is_empty() {
                let resources = workspace
                    .pending
                    .iter()
                    .map(WorkspaceRemovalResource::describe)
                    .collect::<Vec<_>>()
                    .join(", ");
                let error = RpcError::new(ErrorKind::Busy, format!(
                    "The captured local owner is absent. This Core retained unfinished Relaycast cleanup for {resources}. No remaining by-name DELETE was attempted; inspect these exact resources in their original workspace, or retry only after the same owner is restored. Restarting this Core loses this in-memory cleanup record."));
                self.hub.activity(Level::Warning, error.message.clone());
                return Err(error);
            }
            self.forget_workspace_removal_progress(registration);
        }
        Ok(())
    }

    /// Removes a Relaycast-key agent from Relaycast with the workspace
    /// key, settling a rejected key first.
    async fn remove_with_key(
        &self,
        registration: &Registration,
        name: &str,
        archived: bool,
    ) -> Result<KeyRemoval, RpcError> {
        // Return only the same immutable identity/aliases plus credential
        // scope actually proved by this removal, never a fresh arbitrary row.
        let mut verified = registration.clone();
        let key = self.key_for(registration).ok_or_else(|| key_gone(name))?;
        let mut attempt = self.workspace_removal_attempt(&verified, Some(key.clone()));
        let mut removed = self
            .remove_remotely(&mut verified, name, &key, archived, &mut attempt)
            .await;
        if let Err(RemovalFailure::Remote(error)) = &removed {
            match self.prove_rejected_key(&verified, &key, error).await {
                KeyProof::Current {
                    key: current,
                    control_url,
                } => {
                    verified.workspace_key = Some(current.clone());
                    verified.control_url = control_url;
                    attempt.key = Some(current.clone());
                    self.save_workspace_removal_progress(&verified, &attempt);
                    removed = self
                        .remove_remotely(&mut verified, name, &current, archived, &mut attempt)
                        .await;
                }
                KeyProof::Unreachable => {
                    if !self
                        .leave_unreachable(&verified, name, archived, &mut attempt)
                        .await?
                    {
                        // Proof awaited; confirmed complete absence still owns
                        // captured local teardown and unfinished exact resources.
                        self.save_workspace_removal_progress(&verified, &attempt);
                        return Ok(KeyRemoval::Absent(verified, attempt));
                    }
                    // Existing explicit left-behind policy named these remote
                    // resources; it is not a confirmed remote deletion.
                    attempt.pending.clear();
                    removed = Ok(());
                }
                KeyProof::Unknown => {}
            }
        }
        self.save_workspace_removal_progress(&verified, &attempt);
        match removed {
            Ok(()) => Ok(KeyRemoval::Current(verified, attempt)),
            Err(RemovalFailure::Absent) => Ok(KeyRemoval::Absent(verified, attempt)),
            Err(RemovalFailure::Local(error)) => Err(error),
            Err(RemovalFailure::Remote(error)) => {
                let mut mapped = RpcError::from_relaycast(&error);
                let status = match &error {
                    relaycast::RelayError::Api { status, .. } => format!(" (HTTP {status})"),
                    _ => String::new(),
                };
                mapped.message = format!(
                    "Could not remove @{name} from Agent Relay{status}. {} The registration was kept; retry when the connection is working.",
                    mapped.message,
                );
                Err(mapped)
            }
        }
    }

    /// Takes an agent whose saved key's workspace is out of reach off this
    /// computer only. Its webhook is revoked by its id with the current key,
    /// in case it lives in this computer's workspace (its agent record was
    /// deleted there by hand); a webhook elsewhere answers not found and is
    /// untouched. Nothing is removed by name. What may be left is named,
    /// before the registration that recorded it is dropped.
    async fn leave_unreachable(
        &self,
        registration: &Registration,
        name: &str,
        archived: bool,
        attempt: &mut WorkspaceRemovalAttempt,
    ) -> Result<bool, RpcError> {
        // Proof awaited: Unreachable describes the remote workspace, not the
        // current local lifecycle. Never turn it into a revived agent's cleanup.
        if self
            .removal_current_or_absent(registration, archived, |_| ())?
            .is_none()
        {
            return Ok(false);
        }
        let mut left = Vec::new();
        if let Some(webhook) = &registration.webhook {
            let current = self
                .workspace()
                .filter(|w| w.base_url == registration.base_url);
            let revoked = match current {
                Some(current) => {
                    let base = &registration.base_url;
                    if self
                        .removal_current_or_absent(registration, archived, |_| ())?
                        .is_none()
                    {
                        return Ok(false);
                    }
                    let result = client::delete_once(
                        base,
                        &current.key,
                        &format!(
                            "/v1/webhooks/{}",
                            crate::relay::sdk_gaps::segment(&webhook.id)
                        ),
                    )
                    .await;
                    self.observe_relaycast_write_result(
                        &self.relaycast_scope(base, &current.key),
                        &result,
                    );
                    let revoked = result.is_ok();
                    if revoked {
                        // The fallback proves only this exact webhook, not
                        // its channel or any remaining by-name agent cleanup.
                        attempt.pending.retain(|resource| {
                            resource != &WorkspaceRemovalResource::Webhook(webhook.id.clone())
                        });
                        self.save_workspace_removal_progress(registration, attempt);
                    }
                    // The fallback awaited too. Confirmed absence transfers
                    // the exact unfinished suffix; related/replaced owners
                    // veto settlement rather than losing that responsibility.
                    if self
                        .removal_current_or_absent(registration, archived, |_| ())?
                        .is_none()
                    {
                        return Ok(false);
                    }
                    revoked
                }
                None => false,
            };
            let state = if revoked {
                "unless this workspace held it, "
            } else {
                ""
            };
            left.push(format!(
                "webhook {} ({}, {state}still live) and its channel #{}",
                webhook.id, webhook.url, webhook.channel_name
            ));
        }
        if let Some(channel) = &registration.integration_channel_name {
            left.push(format!("integration channel #{channel}"));
        }
        if registration.has_integrations() {
            left.push("integration subscriptions".into());
        }
        let rest = if left.is_empty() {
            String::new()
        } else {
            format!(" Remove its {} in that workspace.", left.join(", "))
        };
        self.hub.activity(
            Level::Warning,
            format!("@{name}'s workspace no longer accepts the key it registered with, and this computer's workspace does not hold this agent, so it was taken off this computer only; whatever it has in the workspace it registered with stays there.{rest}"),
        );
        Ok(true)
    }

    /// A fresh local decision before each remote request. This cannot bind
    /// Relaycast's by-name DELETE atomically against later remote/local writers.
    pub(super) fn removal_current<T>(
        &self,
        expected: &Registration,
        archived: bool,
        read: impl FnOnce(&crate::relay::store::Store) -> T,
    ) -> Result<T, RpcError> {
        self.removal_current_or_absent(expected, archived, read)?
            .ok_or_else(|| RpcError::new(ErrorKind::Busy,
                "Removal identity or alias roles changed before the next DELETE. Remote resources may already be removed; the current identity was kept."))
    }

    /// Used only by checked DELETE to transfer confirmed absence to captured
    /// teardown. Existing callers of removal_current keep strict Busy behavior.
    fn removal_current_or_absent<T>(
        &self,
        expected: &Registration,
        archived: bool,
        read: impl FnOnce(&crate::relay::store::Store) -> T,
    ) -> Result<Option<T>, RpcError> {
        let ended = self.spawned_seen_ended();
        let now = chrono::Utc::now();
        self.store.update_current(|store| {
            let valid = store.registration_named(&expected.name).is_some_and(|current|
                same_archived_removal_identity(current, expected)
                    && current.workspace_key == expected.workspace_key
                    && current.webhook == expected.webhook
                    && current.integration_channel_id == expected.integration_channel_id
                    && current.integration_channel_name == expected.integration_channel_name
                    && current.integrations == expected.integrations
                    && (!archived || (!store.has_pending_refusal_for(current)
                        && super::roster_publication::current_removal_due(store, current, &ended, now))));
            if valid { Ok(Some(read(store))) }
            else if archived && store.registration_named(&expected.name).is_none()
                && !store.registrations.iter().any(|current|
                    current.answers_to(&expected.name)
                        || current.agent_id == expected.agent_id
                        || current.target == expected.target)
            {
                Ok(None)
            } else {
                Err(RpcError::new(ErrorKind::Busy,
                    "Removal identity or alias roles changed before the next DELETE. Remote resources may already be removed; the current identity was kept."))
            }
        }).map_err(|_| RpcError::new(ErrorKind::StoreFailed,
            "The current removal identity could not be loaded safely; no next DELETE was attempted."))?
    }

    /// Fresh canonical Gate token, or no canonical DELETE when its owner is
    /// genuinely absent. A related current owner is never absence authority.
    pub(super) fn removal_gate_token(
        &self,
        expected: &Registration,
        archived: bool,
    ) -> Result<Option<Secret>, RpcError> {
        let ended = self.spawned_seen_ended();
        let now = chrono::Utc::now();
        self.store.update_current(|store| {
            if let Some(current)=store.registration_named(&expected.name) {
                if same_archived_removal_identity(current,expected)
                    && current.workspace_key == expected.workspace_key
                    && current.webhook == expected.webhook
                    && current.integration_channel_id == expected.integration_channel_id
                    && current.integration_channel_name == expected.integration_channel_name
                    && current.integrations == expected.integrations
                    && (!archived || (!store.has_pending_refusal_for(current)
                        && super::roster_publication::current_removal_due(store,current,&ended,now))) {
                    return store.tokens.get(&expected.name).cloned().map(Some).ok_or_else(||
                        RpcError::new(ErrorKind::Busy,
                            "The current Gate owner has no saved token; its registration was kept. Retry after its credential is restored."));
                }
            } else if !store.registrations.iter().any(|r|
                r.answers_to(&expected.name) || r.agent_id==expected.agent_id || r.target==expected.target) {
                return Ok(None);
            }
            Err(RpcError::new(ErrorKind::Busy,
                "The current Gate removal owner or eligibility changed; no next DELETE or renewal was attempted."))
        }).map_err(|_|RpcError::new(ErrorKind::StoreFailed,
            "The current Gate removal state could not be loaded safely; no next DELETE or renewal was attempted."))?
    }

    pub(super) fn removal_preflight(
        &self,
        expected: &Registration,
        archived: bool,
    ) -> Result<(), RpcError> {
        self.removal_current(expected, archived, |_| ())
    }

    async fn remove_one_checked(
        &self,
        registration: &Registration,
        key: &Secret,
        resource: WorkspaceRemovalResource,
        archived: bool,
        attempt: &mut WorkspaceRemovalAttempt,
    ) -> Result<(), RemovalFailure> {
        if self
            .removal_current_or_absent(registration, archived, |_| ())?
            .is_none()
        {
            return Err(RemovalFailure::Absent);
        }
        // A legacy None key resolves through the current matching workspace.
        // Compare that effective request credential after the fresh owner
        // fence; None == None on the saved row does not preserve old authority.
        // An explicit saved key remains independent of unrelated workspace changes.
        if self.key_for(registration).as_ref() != Some(key) {
            return Err(RpcError::new(ErrorKind::Busy,
                "The effective removal workspace key or origin changed before the next DELETE; confirmed progress was retained and current resources were kept.").into());
        }
        // Even a previously completed step must pass the fresh owner fence
        // before its caller advances local alias bookkeeping.
        if !attempt.pending.contains(&resource) {
            return Ok(());
        }
        let result = delete_once(&registration.base_url, key, &resource.path()).await;
        self.observe_relaycast_write_result(
            &self.relaycast_scope(&registration.base_url, key),
            &result,
        );
        result.map_err(RemovalFailure::Remote)?;
        attempt.pending.retain(|pending| pending != &resource);
        self.save_workspace_removal_progress(registration, attempt);
        Ok(())
    }

    async fn remove_resources(
        &self,
        registration: &Registration,
        key: &Secret,
        archived: bool,
        attempt: &mut WorkspaceRemovalAttempt,
    ) -> Result<(), RemovalFailure> {
        for resource in workspace_removal_resources(registration) {
            if matches!(&resource, WorkspaceRemovalResource::Agent { .. }) {
                continue;
            }
            self.remove_one_checked(registration, key, resource, archived, attempt)
                .await?;
        }
        Ok(())
    }

    async fn remove_remotely(
        &self,
        remaining: &mut Registration,
        name: &str,
        key: &Secret,
        archived: bool,
        attempt: &mut WorkspaceRemovalAttempt,
    ) -> Result<(), RemovalFailure> {
        self.remove_resources(remaining, key, archived, attempt)
            .await?;
        let aliases: Vec<_> = remaining
            .alias
            .iter()
            .chain(remaining.retired())
            .cloned()
            .collect();
        for alias in aliases {
            self.remove_one_checked(
                remaining,
                key,
                WorkspaceRemovalResource::Agent {
                    name: alias.name.clone(),
                    id: alias.agent_id.clone(),
                },
                archived,
                attempt,
            )
            .await?;
            self.forget_removed_alias(remaining, &alias.name, &alias.agent_id)?;
            // Advance only our own successful exact-role removal. The next
            // fresh decision must see this expected remaining snapshot, so
            // a failed local save or independent add/remap cannot be hidden.
            if remaining
                .alias
                .as_ref()
                .is_some_and(|a| a.name == alias.name && a.agent_id == alias.agent_id)
            {
                remaining.alias = None;
            }
            if let Some(retired) = remaining.retired_aliases.as_mut() {
                retired
                    .retain(|r| r.alias.name != alias.name || r.alias.agent_id != alias.agent_id);
                if retired.is_empty() {
                    remaining.retired_aliases = None;
                }
            }
            self.save_workspace_removal_progress(remaining, attempt);
        }
        self.save_workspace_removal_progress(remaining, attempt);
        self.remove_one_checked(
            remaining,
            key,
            WorkspaceRemovalResource::Agent {
                name: name.into(),
                id: remaining.agent_id.clone(),
            },
            archived,
            attempt,
        )
        .await
    }

    /// Unsubscribes every integration `registration` holds before its
    /// registration (the only record of them) is dropped. Without this an
    /// archived or ended agent left its relayfile webhook subscription and
    /// reply subscription behind for good, and the workspace's webhook
    /// subscription cap filled up.
    ///
    /// Only an explicit refusal (another workspace, signed out, a key that
    /// is missing, a resource already gone) lets removal go ahead, naming
    /// what may be left. A rejected saved key is first settled like every
    /// other removal write: a rotation found retries the cleanup with the
    /// current key, and a workspace proved out of reach is left as is.
    /// Anything else (a store that could not be saved, an outage, a key
    /// nothing proves either way) keeps the agent and its record, so the
    /// next pass retries.
    async fn remove_integrations(
        &self,
        registration: &Registration,
        name: &str,
        mode: RemovalMode,
    ) -> Result<Registration, RpcError> {
        if !registration.has_integrations() {
            return Ok(registration.clone());
        }
        let mut remaining = registration.clone();
        #[cfg(test)]
        integration_wait_probe::run(&self.store.path());
        let _integrating = self.integration_lock.lock().await;
        let entries: Vec<(String, String)> = registration
            .integrations
            .iter()
            .flatten()
            .map(|entry| (entry.provider.clone(), entry.resource.clone()))
            .collect();
        // Settled once per removal: a rotation found moves every saved copy,
        // and a workspace proved out of reach stays out of reach for every
        // later integration of this removal.
        let mut key_settled = false;
        let mut workspace_unreachable = false;
        let before_delete = |pending: &Registration, request_key: &Secret| {
            // The helper's pending snapshot was captured before effects and
            // may include only this call's already-proved credential progress.
            // Do not compare to the stale pre-rotation Control/key pair.
            let unchanged =
                self.removal_current(pending, mode == RemovalMode::Archived, |store| {
                    store
                        .registration_named(&pending.name)
                        .is_some_and(|current| {
                            current.integrations == pending.integrations
                                && current.integration_channel_id == pending.integration_channel_id
                                && current.integration_channel_name
                                    == pending.integration_channel_name
                                && current.webhook == pending.webhook
                        })
                })?;
            if unchanged && self.key_for(pending).as_ref() == Some(request_key) {
                Ok(())
            } else {
                Err(RpcError::new(ErrorKind::Busy,
                    "The captured integration entry, effective workspace key or resource routing changed before remote cleanup; current resources were kept."))
            }
        };
        for (provider, resource) in entries {
            loop {
                // Boxed, so removal (reached from the outbound router and
                // the archive sweep) does not carry the cleanup's state.
                let mut own_progress = None;
                let mut rejected_request_key = None;
                let result = Box::pin(self.unsubscribe_integration_held_checked(
                    name,
                    &provider,
                    &resource,
                    true,
                    Some(crate::relay::integrations::IntegrationRemovalCheck {
                        expected: &remaining,
                        progress: &mut own_progress,
                        rejected_request_key: &mut rejected_request_key,
                        before_delete: &before_delete,
                    }),
                ))
                .await;
                if let Some(progress) = own_progress {
                    // Only this call's exact initial/pending/final CAS progress,
                    // including on an error AFTER its pending save. Never a
                    // post-await arbitrary Store read or replacement adoption.
                    remaining = progress;
                }
                let Err(error) = result else {
                    break;
                };
                if error.data.kind == ErrorKind::Unauthorized {
                    if !key_settled {
                        key_settled = true;
                        // Only a Relaycast request made with this exact key
                        // can justify its rejected-key proof. A relayfile 401
                        // or an unrelated newly saved key is not that evidence.
                        let proof = match rejected_request_key.as_ref() {
                            Some(rejected) => self.settle_rejected_key(&remaining, rejected).await,
                            None => KeyProof::Unknown,
                        };
                        match proof {
                            // Carry only this call's actual same-agent proof,
                            // including its Control route, to canonical cleanup.
                            KeyProof::Current { key, control_url } => {
                                let mut proved = remaining.clone();
                                proved.workspace_key = Some(key.clone());
                                proved.control_url = control_url.clone();
                                // The proof HTTP itself awaited: do not retry
                                // integration cleanup on a replacement by name.
                                self.removal_preflight(&proved, false)?;
                                remaining = proved;
                                continue;
                            }
                            KeyProof::Unreachable => workspace_unreachable = true,
                            KeyProof::Unknown => {
                                // A proof rejected by the fresh subject CAS
                                // may have observed a replacement while away.
                                // Preserve unknown transport failures, but do
                                // not continue cleanup on a changed local scope.
                                self.removal_preflight(&remaining, false)?;
                            }
                        }
                    }
                    if workspace_unreachable {
                        self.integration_left_behind(name, &provider, &resource, &error);
                        break;
                    }
                }
                if !integration_cleanup_refused(error.data.kind) {
                    return Err(cleanup_kept(error, name, &provider));
                }
                self.integration_left_behind(name, &provider, &resource, &error);
                break;
            }
        }
        Ok(remaining)
    }

    /// Settles a rejected key only while the captured removal identity and
    /// credential route still match. The returned progress is not a new owner.
    async fn settle_rejected_key(&self, expected: &Registration, rejected: &Secret) -> KeyProof {
        // Do not turn a freshly sampled name/key into evidence about the
        // bearer actually rejected. The existing proof CAS still permits
        // precisely the same-agent current-key/Control progress it proves.
        if self.key_for(expected).as_ref() != Some(rejected)
            || self.removal_preflight(expected, false).is_err()
        {
            return KeyProof::Unknown;
        }
        self.prove_rejected_saved_key(expected, rejected).await
    }

    fn integration_left_behind(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
        error: &RpcError,
    ) {
        self.hub.activity(
            Level::Warning,
            format!(
                "@{name}'s {provider} subscription to {resource} could not be removed ({}); it may still be live in relayfile.",
                error.message
            ),
        );
    }

    /// Validates the selected removal under its delivery locks. Archive
    /// cleanup can be deferred without error while a refusal still settles.
    async fn prepare_removal(
        &self,
        registration: &Registration,
        name: &str,
        mode: RemovalMode,
        before_end: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<RemovalPreparation, RpcError> {
        if mode == RemovalMode::Archived {
            let ended = self.spawned_seen_ended();
            let now = chrono::Utc::now();
            #[cfg(test)]
            preparation_probe::run(&self.store.path());
            let decision = self.store.update_current(|s| {
                match s.registration_named(name) {
                    Some(current) if same_archived_removal_identity(current, registration)
                        && !s.has_pending_refusal_for(current)
                        && super::roster_publication::current_removal_due(s, current, &ended, now)
                        => RemovalPreparation::Proceed,
                    None if !s.registrations.iter().any(|current|
                        current.answers_to(name) || current.agent_id == registration.agent_id
                            || current.target == registration.target)
                        => RemovalPreparation::Absent,
                    _ => RemovalPreparation::Deferred,
                }
            }).map_err(|_| RpcError::new(ErrorKind::StoreFailed,
                "Current removal preparation could not be read safely; no cleanup or teardown was started."))?;
            match decision {
                RemovalPreparation::Proceed => {}
                decision => return Ok(decision),
            }
        }
        if registration.has_integrations() && !mode.removes_integrations() {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "Unsubscribe or clean up integrations before removing this agent.",
            ));
        }
        if mode.ends_owned_spawn() {
            let Some(spawn) = registration.spawn.as_ref() else {
                return Err(RpcError::new(
                    ErrorKind::Refused,
                    format!("Agent Relay did not spawn @{name}; take it off the relay instead."),
                ));
            };
            if spawn.taken_over_at.is_some() {
                return Err(RpcError::new(
                    ErrorKind::Refused,
                    format!("Agent Relay no longer runs @{name}; take it off the relay without ending its session."),
                ));
            }
        }
        if let RemovalMode::IdleGrok { mark } = mode {
            if !self.idle_grok_unchanged(registration, mark) {
                return Ok(RemovalPreparation::Deferred);
            }
            // The count in reconcile is already stale: this waited for the
            // delivery locks. A message Relaycast accepted in that gap is
            // not a turn yet, and those locks do not stop it arriving.
            if self
                .waiting_deliveries(registration)
                .await
                .ok()
                .filter(|pending| *pending == 0)
                .is_none()
            {
                return Ok(RemovalPreparation::Deferred);
            }
            // Queue awaits can finish after an already dispatched automatic
            // request publishes a local refusal/recovery memo. Drain that
            // producer nonblockingly, then decide against the fresh store.
            // Our target guard excludes new producers in this Core. This is
            // not evidence of another process's exit or invisible memo.
            let Some(_automatic) = self.automatic_owner_lock(&registration.agent_id) else {
                return Ok(RemovalPreparation::Deferred);
            };
            let keep = self
                .store
                .update_current(|store| {
                    let Some(current) = store
                        .registrations
                        .iter()
                        .find(|r| r.agent_id == registration.agent_id)
                    else {
                        return true;
                    };
                    current.target != registration.target
                        || current.spawn.as_ref().map(|s| &s.invocation_id)
                            != registration.spawn.as_ref().map(|s| &s.invocation_id)
                        || current
                            .spawn
                            .as_ref()
                            .is_some_and(|spawn| spawn.taken_over_at.is_some())
                        || store.owes_automatic_reply(&registration.agent_id)
                })
                .unwrap_or(true);
            if keep || !self.idle_grok_unchanged(registration, mark) {
                return Ok(RemovalPreparation::Deferred);
            }
            // Drop before keep_spawn_receipt/end_spawned or any remote await.
        }
        if before_end.as_ref().is_some_and(|check| !check()) {
            return Ok(RemovalPreparation::Deferred);
        }
        self.keep_spawn_receipt(registration)?;
        if mode.ends_owned_spawn() {
            let ended = self
                .end_spawned_if(registration, before_end)
                .await
                .map_err(|reason| {
                    RpcError::new(
                        ErrorKind::Internal,
                        format!("Could not end @{name}: {reason}. The agent was kept; try again."),
                    )
                })?;
            if !ended {
                return Ok(RemovalPreparation::Deferred);
            }
        }
        Ok(RemovalPreparation::Proceed)
    }

    /// Whether `registration` is still the quiet Grok stretch `mark` named.
    /// No session record means the idle sample had no turn to compare, so it
    /// stands. A record or log that cannot be read keeps the leader.
    fn idle_grok_unchanged(&self, registration: &Registration, mark: Option<u64>) -> bool {
        use crate::relay::harness::grok::IdleSample;
        match crate::relay::harness::grok::idle_sample(
            &self.config.app_data_dir.join("spawned-agents/grok"),
            &registration.target.id,
        ) {
            IdleSample::Absent => mark.is_none(),
            IdleSample::Unreadable => false,
            IdleSample::Seen(turn) => {
                crate::relay::spawn::lifecycle::grok_idle_still(mark, turn.work, turn.mark)
            }
        }
    }
}

impl RemovalMode {
    fn ends_owned_spawn(self) -> bool {
        matches!(self, Self::EndSpawned | Self::IdleGrok { .. })
    }
}

/// Whether integration cleanup was refused outright, so repeating it cannot
/// help and removal may go ahead without it.
fn integration_cleanup_refused(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::Refused
            | ErrorKind::NotSignedIn
            | ErrorKind::CloudRefused
            | ErrorKind::RelaycastRefused
            | ErrorKind::NotFound
    )
}

/// The error that keeps `name` because its `provider` cleanup failed: the
/// original one, so its kind and any `Retry-After` reach the caller.
pub(super) fn cleanup_kept(mut error: RpcError, name: &str, provider: &str) -> RpcError {
    error.message = format!(
        "Could not remove @{name}'s {provider} subscription: {} The agent was kept; its cleanup is retried.",
        error.message
    );
    error
}

#[cfg(test)]
mod cr19_removal_identity_tests {
    use super::*;
    #[test]
    fn archived_cleanup_preserves_identity_but_allows_credential_rotation() {
        let expected: Registration = serde_json::from_value(serde_json::json!({
            "name":"worker","agentID":"owner","baseURL":"https://origin.invalid",
            "target":{"kind":"codex","id":"old-target"},"registeredAt":"2026-12-02T00:00:00Z",
            "workspaceKey":"rk_old","spawn":{"nodeID":"node","nodeName":"desk",
                "invocationID":"inv-1","harness":"codex"}
        }))
        .unwrap();
        let mut rotated = expected.clone();
        rotated.workspace_key = Some(Secret::new("rk_current"));
        rotated.title = "new harmless title".into();
        assert!(same_archived_removal_identity(&rotated, &expected));
        for change in [
            "id",
            "name",
            "target",
            "origin",
            "control",
            "invocation",
            "takeover",
        ] {
            let mut changed = expected.clone();
            match change {
                "id" => changed.agent_id = "replacement".into(),
                "name" => changed.name = "replacement".into(),
                "target" => changed.target.id = "replacement-target".into(),
                "origin" => changed.base_url = "https://other.invalid".into(),
                "control" => changed.control_url = Some("https://other.invalid".into()),
                "invocation" => changed.spawn.as_mut().unwrap().invocation_id = "inv-2".into(),
                "takeover" => {
                    changed.spawn.as_mut().unwrap().taken_over_at =
                        Some("2026-12-04T00:00:00Z".into())
                }
                _ => unreachable!(),
            }
            assert!(
                !same_archived_removal_identity(&changed, &expected),
                "{change}"
            );
        }
    }
    #[test]
    fn alias_deletion_progress_is_final_only_and_checks_exact_name_id_pairs() {
        use crate::relay::store::{AgentAlias, RetiredAlias};
        fn alias(name: &str, id: &str) -> AgentAlias {
            AgentAlias {
                name: name.into(),
                agent_id: id.into(),
                token: Secret::new("at_public_test"),
                registered_at: "2026-12-02T00:00:00Z".into(),
                gate: None,
            }
        }
        let mut expected: Registration = serde_json::from_value(serde_json::json!({
            "name":"worker","agentID":"owner","baseURL":"https://origin.invalid",
            "target":{"kind":"codex","id":"old-target"},"registeredAt":"2026-12-02T00:00:00Z"
        }))
        .unwrap();
        expected.alias = Some(alias("current", "id-current"));
        expected.retired_aliases = Some(vec![RetiredAlias {
            alias: alias("retired", "id-retired"),
            retired_at: "2026-12-02T00:00:00Z".into(),
        }]);
        let mut progress = expected.clone();
        progress.alias = None;
        assert!(
            !same_archived_removal_identity(&progress, &expected),
            "pre-effect may not treat an externally removed old alias as still owned"
        );
        assert!(same_archived_removal_after_alias_cleanup(
            &progress, &expected
        ));
        progress.retired_aliases = None;
        assert!(same_archived_removal_after_alias_cleanup(
            &progress, &expected
        ));
        let mut swapped = expected.clone();
        swapped.alias.as_mut().unwrap().agent_id = "id-retired".into();
        swapped.retired_aliases.as_mut().unwrap()[0].alias.agent_id = "id-current".into();
        assert!(
            !same_archived_removal_after_alias_cleanup(&swapped, &expected),
            "independent sets of names and IDs are insufficient"
        );
        let mut replaced = progress;
        replaced.agent_id = "new-owner".into();
        assert!(!same_archived_removal_after_alias_cleanup(
            &replaced, &expected
        ));
        let mut moved_to_retired = expected.clone();
        let active = moved_to_retired.alias.take().unwrap();
        moved_to_retired
            .retired_aliases
            .as_mut()
            .unwrap()
            .push(RetiredAlias {
                alias: active,
                retired_at: "2026-12-02T00:00:00Z".into(),
            });
        assert!(!same_archived_removal_identity(
            &moved_to_retired,
            &expected
        ));
        assert!(!same_archived_removal_after_alias_cleanup(
            &moved_to_retired,
            &expected
        ));
        let mut promoted = expected.clone();
        promoted.alias = Some(promoted.retired_aliases.as_mut().unwrap().remove(0).alias);
        assert!(!same_archived_removal_identity(&promoted, &expected));
        assert!(!same_archived_removal_after_alias_cleanup(
            &promoted, &expected
        ));
        let mut rotated = expected.clone();
        rotated.workspace_key = Some(Secret::new("rk_rotated_public_test"));
        rotated.title = "new harmless title".into();
        rotated.alias.as_mut().unwrap().token = Secret::new("at_rotated_public_test");
        assert!(same_archived_removal_identity(&rotated, &expected));
        assert!(same_archived_removal_after_alias_cleanup(
            &rotated, &expected
        ));
    }
    #[test]
    fn n10_final_resource_fence_allows_own_cleanup_bits_but_not_new_resource_references() {
        let mut expected:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","baseURL":"https://relay.test","target":{"kind":"codex","id":"session"},"registeredAt":"2026-12-03T00:00:00Z"})).unwrap();
        let mut entry = crate::relay::store::Integration::new("github", "owner/repo", "rw_fixture");
        entry.ready = Some(true);
        entry.subscription_id = Some("captured-sub".into());
        expected.integrations = Some(vec![entry]);
        let mut current = expected.clone();
        let entry = &mut current.integrations.as_mut().unwrap()[0];
        entry.ready = Some(false);
        entry.removal_cleanup = Some(true);
        entry.terminal = Some(true);
        assert!(
            same_archived_removal_after_alias_cleanup(&current, &expected),
            "own possible-effect metadata does not masquerade as a new resource"
        );
        for field in ["id", "subscription", "url", "workspace", "filter"] {
            let mut changed = current.clone();
            let e = &mut changed.integrations.as_mut().unwrap()[0];
            match field {
                "id" => e.id = "new-entry".into(),
                "subscription" => e.subscription_id = Some("new-sub".into()),
                "url" => e.writeback_url = Some("https://changed.test".into()),
                "workspace" => e.workspace_id = "rw_other".into(),
                _ => e.event_types = Some(vec!["new-event".into()]),
            };
            assert!(
                !same_archived_removal_after_alias_cleanup(&changed, &expected),
                "{field}"
            );
        }
        current.integrations = None;
        assert!(
            same_archived_removal_after_alias_cleanup(&current, &expected),
            "own actual removal remains allowed"
        );
    }
}

// Pinned SDKa7433eb retries DELETE internally without a before-attempt hook.
// Removal by mutable name needs a fresh local decision for each attempt, so
// this private gap makes exactly one guarded transport request. It changes no
// upstream route, conditional header, node scope or TLS/redirect policy.

#[cfg(test)]
pub(super) mod integration_wait_probe {
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    static NEXT: Mutex<Vec<(PathBuf, Arc<()>, tokio::sync::oneshot::Sender<()>)>> =
        Mutex::new(Vec::new());
    pub(in crate::relay::agents) struct Guard(PathBuf, Arc<()>);
    pub(in crate::relay::agents) fn arm(
        path: &Path,
    ) -> (Guard, tokio::sync::oneshot::Receiver<()>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut next = NEXT.lock().unwrap();
        if next.iter().any(|(p, _, _)| p == path) {
            drop(next);
            panic!("duplicate exact integration wait probe");
        }
        let identity = Arc::new(());
        next.push((path.into(), identity.clone(), tx));
        (Guard(path.into(), identity), rx)
    }
    pub(super) fn run(path: &Path) {
        let tx = {
            let mut next = NEXT.lock().unwrap();
            next.iter()
                .position(|(p, _, _)| p == path)
                .map(|i| next.remove(i).2)
        };
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            NEXT.lock()
                .unwrap()
                .retain(|(p, id, _)| p != &self.0 || !Arc::ptr_eq(id, &self.1));
        }
    }

    #[test]
    fn n10_consumed_integration_wait_guard_keeps_a_new_registration() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("store");
        let (old, mut first) = arm(&path);
        run(&path);
        assert!(matches!(first.try_recv(), Ok(())));
        let (new, mut second) = arm(&path);
        drop(old);
        run(&path);
        assert!(matches!(second.try_recv(), Ok(())));
        drop(new);
        let (unused, mut closed) = arm(&path);
        drop(unused);
        assert!(matches!(
            closed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }
}

#[cfg(test)]
pub(super) mod preparation_probe {
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    type Callback = Box<dyn FnOnce() + Send>;
    static NEXT: Mutex<Vec<(PathBuf, Arc<()>, Callback)>> = Mutex::new(Vec::new());
    pub(in crate::relay::agents) struct Guard(PathBuf, Arc<()>);
    pub(in crate::relay::agents) fn arm(path: &Path, callback: Callback) -> Guard {
        let mut next = NEXT.lock().unwrap();
        if next.iter().any(|entry| entry.0 == path) {
            drop(next);
            panic!("duplicate exact removal preparation probe");
        }
        let identity = Arc::new(());
        next.push((path.into(), identity.clone(), callback));
        Guard(path.into(), identity)
    }
    pub(super) fn run(path: &Path) {
        let entry = {
            let mut next = NEXT.lock().unwrap();
            next.iter()
                .position(|entry| entry.0 == path)
                .map(|i| next.remove(i))
        };
        if let Some((_, _, callback)) = entry {
            callback();
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let removed = {
                let mut next = NEXT.lock().unwrap();
                next.iter()
                    .position(|entry| entry.0 == self.0 && Arc::ptr_eq(&entry.1, &self.1))
                    .map(|i| next.remove(i))
            };
            drop(removed);
        }
    }
}
