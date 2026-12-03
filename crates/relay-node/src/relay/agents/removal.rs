//! Removing agents after their deliveries settle, including explicit end of
//! a session Agent Relay spawned and still owns.

use super::roster_publication::rejected_keys::KeyProof;
use super::{key_gone, removal_guards};
use crate::relay::client;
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
        match self.registration_named(name) {
            Ok(current) if current.agent_id == agent_id => {}
            _ => return Ok(()),
        }
        self.unregister_with_integrations(name, RemovalMode::IdleGrok { mark })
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
        let registration = self.registration_named(name)?;
        // Spawn/release/take-over hold agent/<name>. Ordinary cleanup did
        // not, so a new invocation could replace its ledger during stop.
        // Acquire without waiting BEFORE delivery locks: no reverse-order
        // action wait is introduced. Explicit end/idle entry points already
        // hold this same action guard across their complete removal call.
        let _spawn_action = if registration.spawn.is_some() && !mode.ends_owned_spawn() {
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
        let mut registration = self.registration_named(name)?;
        // A delivery in flight through any alias finishes first, too.
        let mut _delivering_aliases = Vec::new();
        for alias in registration.names().into_iter().skip(1) {
            _delivering_aliases.push(self.agent_locks.get(&alias).lock_owned().await);
        }
        if !self.prepare_removal(&registration, name, mode).await? {
            return Ok(());
        }
        if mode.removes_integrations() {
            if let Some((key, control_url)) = self.remove_integrations(&registration, name).await? {
                // Only the exact credential progress this call proved. Do not
                // adopt a fresh registration/alias/route/launch by mutable name.
                registration.workspace_key = Some(key);
                registration.control_url = control_url;
            }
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
        let cleanup_scope = if registration.gate.is_some() {
            self.remove_at_gate(&registration, name, mode == RemovalMode::Archived)
                .await?;
            registration.clone()
        } else if !launched_at_gate {
            self.remove_with_key(&registration, name, mode == RemovalMode::Archived)
                .await?
        } else {
            registration.clone()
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
            self.store.update(|store| { store.remove(name); RemovalCommit::Removed })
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
                if registration.gate.is_some() {
                    for alias in registration.alias.iter().chain(registration.retired()) {
                        self.delete_gate_alias(&registration.base_url, alias).await;
                    }
                }
                let stopped = self.stop_absent_spawned(&registration).map_err(|_| {
                    RpcError::new(
                        ErrorKind::StoreFailed,
                        "The already absent spawn could not be checked safely before teardown.",
                    )
                })?;
                if let (None, Some(spawn)) = (&registration.gate, &registration.spawn) {
                    self.release_launch_gate(name, &spawn.invocation_id).await;
                }
                self.sync_agents().await;
                self.hub.invalidated(Listing::Agents);
                if !stopped {
                    return Err(RpcError::new(ErrorKind::Busy,
                        "Remote resources may already be removed, but a newer local launch or registration was kept; old teardown was not applied by name."));
                }
                return Ok(());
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

    /// Removes a Relaycast-key agent from Relaycast with the workspace
    /// key, settling a rejected key first.
    async fn remove_with_key(
        &self,
        registration: &Registration,
        name: &str,
        archived: bool,
    ) -> Result<Registration, RpcError> {
        // Return only the same immutable identity/aliases plus credential
        // scope actually proved by this removal, never a fresh arbitrary row.
        let mut verified = registration.clone();
        let key = self.key_for(registration).ok_or_else(|| key_gone(name))?;
        let mut removed = self
            .remove_remotely(&mut verified, name, &key, archived)
            .await;
        if let Err(RemovalFailure::Remote(error)) = &removed {
            match self.prove_rejected_key(registration, &key, error).await {
                KeyProof::Current {
                    key: current,
                    control_url,
                } => {
                    verified.workspace_key = Some(current.clone());
                    verified.control_url = control_url;
                    removed = self
                        .remove_remotely(&mut verified, name, &current, archived)
                        .await;
                }
                KeyProof::Unreachable => {
                    self.leave_unreachable(registration, name).await;
                    removed = Ok(());
                }
                KeyProof::Unknown => {}
            }
        }
        removed.map_err(|failure| {
                let error = match failure {
                    RemovalFailure::Local(error) => return error,
                    RemovalFailure::Remote(error) => error,
                };
                let mut mapped = RpcError::from_relaycast(&error);
                let status = match &error {
                    relaycast::RelayError::Api { status, .. } => format!(" (HTTP {status})"),
                    _ => String::new(),
                };
                mapped.message = format!(
                    "Could not remove @{name} from Agent Relay{status}. {} The registration was kept; retry when the connection is working.",
                    mapped.message,
                );
                mapped
            })?;
        Ok(verified)
    }

    /// Takes an agent whose saved key's workspace is out of reach off this
    /// computer only. Its webhook is revoked by its id with the current key,
    /// in case it lives in this computer's workspace (its agent record was
    /// deleted there by hand); a webhook elsewhere answers not found and is
    /// untouched. Nothing is removed by name. What may be left is named,
    /// before the registration that recorded it is dropped.
    async fn leave_unreachable(&self, registration: &Registration, name: &str) {
        let mut left = Vec::new();
        if let Some(webhook) = &registration.webhook {
            let current = self
                .workspace()
                .filter(|w| w.base_url == registration.base_url);
            let revoked = match current {
                Some(current) => {
                    let base = &registration.base_url;
                    let result = client::delete_webhook(base, &current.key, &webhook.id).await;
                    self.observe_relaycast_write_result(
                        &self.relaycast_scope(base, &current.key),
                        &result,
                    );
                    result.is_ok()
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
    }

    /// A fresh local decision before each remote request. This cannot bind
    /// Relaycast's by-name DELETE atomically against later remote/local writers.
    pub(super) fn removal_current<T>(
        &self,
        expected: &Registration,
        archived: bool,
        read: impl FnOnce(&crate::relay::store::Store) -> T,
    ) -> Result<T, RpcError> {
        let ended = self.spawned_seen_ended();
        let now = chrono::Utc::now();
        self.store.update_current(|store| {
            let valid = store.registration_named(&expected.name).is_some_and(|current|
                same_archived_removal_identity(current, expected)
                    && (!archived || (!store.has_pending_refusal_for(current)
                        && super::roster_publication::current_removal_due(store, current, &ended, now))));
            if valid { Ok(read(store)) } else {
                Err(RpcError::new(ErrorKind::Busy,
                    "Removal identity or alias roles changed before the next DELETE. Remote resources may already be removed; the current identity was kept."))
            }
        }).map_err(|_| RpcError::new(ErrorKind::StoreFailed,
            "The current removal identity could not be loaded safely; no next DELETE was attempted."))?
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
        path: String,
        archived: bool,
    ) -> Result<(), RemovalFailure> {
        self.removal_preflight(registration, archived)?;
        let result = delete_once(&registration.base_url, key, &path).await;
        self.observe_relaycast_write_result(
            &self.relaycast_scope(&registration.base_url, key),
            &result,
        );
        result.map_err(RemovalFailure::Remote)
    }

    async fn remove_resources(
        &self,
        registration: &Registration,
        key: &Secret,
        archived: bool,
    ) -> Result<(), RemovalFailure> {
        if let Some(webhook) = &registration.webhook {
            self.remove_one_checked(
                registration,
                key,
                format!(
                    "/v1/webhooks/{}",
                    crate::relay::sdk_gaps::segment(&webhook.id)
                ),
                archived,
            )
            .await?;
            self.remove_one_checked(
                registration,
                key,
                format!(
                    "/v1/channels/{}",
                    crate::relay::sdk_gaps::segment(&webhook.channel_name)
                ),
                archived,
            )
            .await?;
        }
        if let Some(channel) = &registration.integration_channel_name {
            self.remove_one_checked(
                registration,
                key,
                format!("/v1/channels/{}", crate::relay::sdk_gaps::segment(channel)),
                archived,
            )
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
    ) -> Result<(), RemovalFailure> {
        self.remove_resources(remaining, key, archived).await?;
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
                format!(
                    "/v1/agents/{}",
                    crate::relay::sdk_gaps::segment(&alias.name)
                ),
                archived,
            )
            .await?;
            self.forget_removed_alias(remaining, &alias.name, &alias.agent_id);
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
        }
        self.remove_one_checked(
            remaining,
            key,
            format!("/v1/agents/{}", crate::relay::sdk_gaps::segment(name)),
            archived,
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
    ) -> Result<Option<(Secret, Option<String>)>, RpcError> {
        if !registration.has_integrations() {
            return Ok(None);
        }
        let mut proved_rotation = None;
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
        for (provider, resource) in entries {
            loop {
                // Boxed, so removal (reached from the outbound router and
                // the archive sweep) does not carry the cleanup's state.
                let Err(error) =
                    Box::pin(self.unsubscribe_integration_held(name, &provider, &resource, true))
                        .await
                else {
                    break;
                };
                if error.data.kind == ErrorKind::Unauthorized {
                    if !key_settled {
                        key_settled = true;
                        match self.settle_rejected_key(registration).await {
                            // Carry only this call's actual same-agent proof,
                            // including its Control route, to canonical cleanup.
                            KeyProof::Current { key, control_url } => {
                                let mut proved = registration.clone();
                                proved.workspace_key = Some(key.clone());
                                proved.control_url = control_url.clone();
                                // The proof HTTP itself awaited: do not retry
                                // integration cleanup on a replacement by name.
                                self.removal_preflight(&proved, false)?;
                                proved_rotation = Some((key, control_url));
                                continue;
                            }
                            KeyProof::Unreachable => workspace_unreachable = true,
                            KeyProof::Unknown => {
                                // A proof rejected by the fresh subject CAS
                                // may have observed a replacement while away.
                                // Preserve unknown transport failures, but do
                                // not continue cleanup on a changed local scope.
                                self.removal_preflight(registration, false)?;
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
        Ok(proved_rotation)
    }

    /// Settles a rejected key only while the captured removal identity and
    /// credential route still match. The returned progress is not a new owner.
    async fn settle_rejected_key(&self, expected: &Registration) -> KeyProof {
        let Ok(current) = self.registration_named(&expected.name) else {
            return KeyProof::Unknown;
        };
        if !same_archived_removal_identity(&current, expected) {
            return KeyProof::Unknown;
        }
        let Some(key) = self.key_for(&current) else {
            return KeyProof::Unknown;
        };
        self.prove_rejected_saved_key(&current, &key).await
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
    ) -> Result<bool, RpcError> {
        if mode == RemovalMode::Archived {
            let ended = self.spawned_seen_ended();
            let now = chrono::Utc::now();
            let allowed = self
                .store
                .update_current(|s| {
                    let Some(current) = s.registrations.iter().find(|r| r.name == name) else {
                        return false;
                    };
                    same_archived_removal_identity(current, registration)
                        && !s.has_pending_refusal_for(current)
                        && super::roster_publication::current_removal_due(s, current, &ended, now)
                })
                .unwrap_or(false);
            if !allowed {
                return Ok(false);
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
                return Ok(false);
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
                return Ok(false);
            }
            // Queue awaits can finish after an already dispatched automatic
            // request publishes a local refusal/recovery memo. Drain that
            // producer nonblockingly, then decide against the fresh store.
            // Our target guard excludes new producers in this Core. This is
            // not evidence of another process's exit or invisible memo.
            let Some(_automatic) = self.automatic_owner_lock(&registration.agent_id) else {
                return Ok(false);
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
                return Ok(false);
            }
            // Drop before keep_spawn_receipt/end_spawned or any remote await.
        }
        self.keep_spawn_receipt(registration)?;
        if mode.ends_owned_spawn() {
            self.end_spawned(registration).await.map_err(|reason| {
                RpcError::new(
                    ErrorKind::Internal,
                    format!("Could not end @{name}: {reason}. The agent was kept; try again."),
                )
            })?;
        }
        Ok(true)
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
        for change in ["id", "name", "target", "origin", "control", "invocation"] {
            let mut changed = expected.clone();
            match change {
                "id" => changed.agent_id = "replacement".into(),
                "name" => changed.name = "replacement".into(),
                "target" => changed.target.id = "replacement-target".into(),
                "origin" => changed.base_url = "https://other.invalid".into(),
                "control" => changed.control_url = Some("https://other.invalid".into()),
                "invocation" => changed.spawn.as_mut().unwrap().invocation_id = "inv-2".into(),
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
}

// Pinned SDKa7433eb retries DELETE internally without a before-attempt hook.
// Removal by mutable name needs a fresh local decision for each attempt, so
// this private gap makes exactly one guarded transport request. It changes no
// upstream route, conditional header, node scope or TLS/redirect policy.
async fn delete_once(base: &str, key: &Secret, path: &str) -> relaycast::Result<()> {
    use serde_json::Value;
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    crate::relay::request_log::observe("DELETE", &url, Value::Null, key.expose(), async {
        let options = relaycast::ClientOptions::new(key.expose())
            .with_base_url(base)
            .with_origin("relay-desktop", crate::VERSION);
        let transport = crate::relay::sdk_http::guarded_transport(&options)?;
        let mut response = transport
            .delete(&url)
            .bearer_auth(key.expose())
            .header("X-Relaycast-Origin-Client", "relay-desktop")
            .header("X-Relaycast-Origin-Version", crate::VERSION)
            .send()
            .await?;
        let status = response.status().as_u16();
        if status == 204 || status == 404 {
            return Ok(());
        }
        let retry_after_ms = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .and_then(|v| v.checked_mul(1000));
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > 65536 {
                return Err(relaycast::RelayError::InvalidResponse(
                    "Deletion response exceeds bounded envelope".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let data: Value = serde_json::from_slice(&bytes).map_err(|_| {
            relaycast::RelayError::api(
                "invalid_response_body",
                "Deletion endpoint returned an unreadable response",
                status,
            )
        })?;
        if (200..300).contains(&status) && data.get("ok") == Some(&Value::Bool(true)) {
            // Match pinned SDK delete::<()>: a present null is the unit
            // confirmation; absent or non-unit data is not deletion evidence.
            if data.get("data") != Some(&Value::Null) {
                return Err(relaycast::RelayError::InvalidResponse(
                    "Deletion response requires an explicit null data field".into(),
                ));
            }
            return Ok(());
        }
        Err(relaycast::RelayError::Api {
            code: data["error"]["code"]
                .as_str()
                .unwrap_or("delete_refused")
                .to_string(),
            message: data["error"]["message"]
                .as_str()
                .unwrap_or("Deletion was not confirmed")
                .to_string(),
            status,
            request_id: None,
            attempts: 1,
            retry_after_ms,
            details: None,
        })
    })
    .await
}
