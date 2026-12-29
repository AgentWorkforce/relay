//! This computer's agents on the relay: putting a session on the relay
//! under a name, renaming it, taking it off, its inbound webhook, test
//! messages, the store-backed settings, and retrying removals that failed.
//!
//! Registering a session creates a Relaycast agent addressed
//! `name@<machine prefix>-<agent id>`; from then on anyone in the workspace
//! can DM or @mention it and `relay::delivery` puts each message into the
//! session. Removing it deletes the agent (freeing the name) with the
//! workspace key it was registered with, never whichever key is current.

use crate::relay::cloud_session::AgentOwner;
use crate::relay::contract::agents::history_retention as retention;
use crate::relay::contract::agents::{
    AgentIntegration, AgentWebhook, Agents, ArchivedAgent, LocalAgent,
};
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::managed_sessions::ManagedAuthority;
use crate::relay::people::identity_hash;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::push::{PushState, PushTarget};
use crate::relay::sdk_gaps;
use crate::relay::sessions::{AutomaticCandidate, DiscoveredSession};
use crate::relay::state::{Level, Listing};
use crate::relay::store::{
    iso8601_now, random_hex, AgentAlias, CleanupKind, PendingCleanup, Registration, SessionKind,
    Store, Target, TestSender, Webhook,
};
use crate::relay::workspace::{self, Secret};
use crate::relay::{claude_dirs, client, trusted};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub(crate) mod activation_claims;
mod activation_journal;
mod gate_enrolment;
pub(crate) use gate_enrolment::{GateCleanup, GateRenewals, Renewal};
mod naming;
mod owner_recovery;
mod registration_routes;
mod removal;
mod reply_setting;
pub(crate) mod roster_publication;
use activation_journal::auto_activation_allowance;
pub use naming::suggested_name;
use naming::suggested_name_numbered;
pub(crate) use roster_publication::present_registration_names;

/// The longest agent name.
pub const NAME_MAX: usize = 48;
const AUTO_ACTIVATE_GRACE_SECONDS: i64 = 5 * 60;
const AUTO_ACTIVATE_WINDOW_SECONDS: i64 = 60;
pub(crate) const AUTO_ACTIVATE_MAX_PER_WINDOW: usize = 5;
/// Bound automatic name allocation even when many matching names are taken.
const NAME_ATTEMPTS: usize = 100;

/// Whether the store keeps the setting `key` (spawning's among them); the
/// rest belong to settings extensions.
fn store_setting(key: &str) -> bool {
    crate::relay::store_settings::STORE_SETTINGS.contains(&key)
        || crate::relay::spawn::settings::KEYS.contains(&key)
        || crate::relay::question::settings::KEYS.contains(&key)
}

/// The settings that are lists or values, not true or false: their owners
/// check them.
fn checked_by_owner(key: &str) -> bool {
    is_list_setting(key)
        || crate::relay::spawn::CONFIGURED_KEYS.contains(&key)
        || crate::relay::question::settings::KEYS.contains(&key)
        || key == crate::relay::repositories::SETTING
        || key == crate::relay::delegation::SETTING
}

/// Settings whose value is a list (or, for session history, a number of
/// days) its owner checks and saves as given, never an on/off choice a
/// default pass could reverse.
fn is_list_setting(key: &str) -> bool {
    claude_dirs::is_folder_setting(key)
        || crate::relay::codex_dirs::is_home_setting(key)
        || trusted::is_list_key(key)
        || key == retention::SETTING
}

/// The `auto_join_repositories` list a change gives, as it is saved.
fn repositories_change(value: &Value) -> Result<Vec<String>, RpcError> {
    let entries: Vec<String> = serde_json::from_value(value.clone()).map_err(|_| {
        RpcError::invalid_params(format!(
            "{} must be a list of owner/name or owner/* entries.",
            crate::relay::repositories::SETTING
        ))
    })?;
    crate::relay::repositories::list(&entries).map_err(RpcError::invalid_params)
}

fn parse_time(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.with_timezone(&chrono::Utc))
}

/// Marks each registration whose session is gone with when it went, and
/// names those gone for the grace period that `leaves_after_grace`. An
/// automatic agent is present while its session is eligible; any other
/// while it is `live` (idle is live). A marked registration is neither
/// heartbeated nor listed; a hand-added one keeps its name and queue, back
/// the moment it runs again. An archived one is named due at once.
fn reconcile_lifecycle(
    store: &mut Store,
    eligible: &HashSet<Target>,
    live: &HashSet<Target>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    let now_text = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut due = Vec::new();
    for registration in store.registrations.iter_mut() {
        // An archived session leaves at once, however it was added.
        if registration.archived_at.is_some() {
            due.push(registration.name.clone());
            continue;
        }
        let automatic = registration.auto_activated == Some(true);
        let present = if automatic {
            eligible.contains(&registration.target)
        } else {
            live.contains(&registration.target)
        };
        if present {
            registration.missing_since = None;
        } else if roster_publication::leaves_after_grace(registration)
            && registration
                .missing_since
                .as_deref()
                .and_then(parse_time)
                .is_some_and(|missing| {
                    now.signed_duration_since(missing).num_seconds() >= AUTO_ACTIVATE_GRACE_SECONDS
                })
        {
            due.push(registration.name.clone());
        } else if registration
            .missing_since
            .as_deref()
            .and_then(parse_time)
            .is_none()
        {
            registration.missing_since = Some(now_text.clone());
        }
    }
    due
}

/// `raw` as a valid agent name, or `None`: 2–48 lowercase letters, digits
/// and single dashes, starting and ending with a letter or digit, so it
/// survives being typed after an `@` and placed in a URL path. Surrounding
/// whitespace and a leading `@` are forgiven.
pub fn normalize_name(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_lowercase();
    let name = lowered.strip_prefix('@').unwrap_or(&lowered);
    let name_byte = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = name.as_bytes();
    let valid = (2..=NAME_MAX).contains(&bytes.len())
        && bytes.iter().all(|b| name_byte(*b) || *b == b'-')
        && name_byte(bytes[0])
        && name_byte(bytes[bytes.len() - 1])
        && !name.contains("--");
    valid.then(|| name.to_string())
}

/// Async locks by key, created on first use.
#[derive(Default)]
pub struct KeyedLocks(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl KeyedLocks {
    pub(crate) fn get(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.into())
            .or_default()
            .clone()
    }
}

/// Serializes removal with both other target mutations and delivery. The
/// owned guards make it possible to acquire in the global target-then-agent
/// order before any remote identity or channel is deleted.
async fn removal_guards(
    target_locks: &KeyedLocks,
    agent_locks: &KeyedLocks,
    target_key: &str,
    name: &str,
) -> (
    tokio::sync::OwnedMutexGuard<()>,
    tokio::sync::OwnedMutexGuard<()>,
) {
    let changing = target_locks.get(target_key).lock_owned().await;
    let delivering = agent_locks.get(name).lock_owned().await;
    (changing, delivering)
}

pub use crate::relay::settings_watch::SettingsExtension;

/// An agent on the relay, as `agents.register` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema, Deserialize)]
pub struct Registered {
    pub name: String,
    pub address: String,
    /// The session was registered already; nothing changed.
    pub already_registered: bool,
}

/// A webhook as `agents.webhook.create` reports it. The secret is present
/// only to the call that created it.
#[derive(Clone, Debug)]
pub struct WebhookResult {
    pub id: String,
    pub url: String,
    pub secret: Option<Secret>,
    pub created: bool,
}

/// Sessions reached only through a probe-verified provider binding.
fn is_managed(kind: SessionKind) -> bool {
    matches!(
        kind,
        SessionKind::Grok | SessionKind::GrokOpen | SessionKind::OpenCode
    )
}

fn not_registered(name: &str) -> RpcError {
    RpcError::new(
        ErrorKind::NotFound,
        format!("No agent named @{name} is on the relay from this computer."),
    )
}

/// A session a spawn here started, asked to register on its own.
fn spawned_session() -> RpcError {
    RpcError::new(
        ErrorKind::Refused,
        "This session is being spawned by Agent Relay and is registered as its spawned agent once the spawn completes.",
    )
}

fn name_rules() -> RpcError {
    RpcError::invalid_params("Use 2–48 lowercase letters, digits and single dashes.")
}

fn key_gone(name: &str) -> RpcError {
    RpcError::new(
        ErrorKind::Refused,
        format!("The workspace key @{name} was registered with is gone. Restore that key first."),
    )
}

fn busy() -> RpcError {
    RpcError::new(
        ErrorKind::Busy,
        "Another change to this session is still running.",
    )
}

fn desktop_owner_pending() -> RpcError {
    RpcError::new(
        ErrorKind::NotSignedIn,
        "Agent Relay is still verifying the owner of this Cloud workspace. Complete Desktop sign-in and retry.",
    )
}

/// Add operation context without hiding the safe, actionable failure reason.
fn relaycast_error(error: &relaycast::RelayError, message: String) -> RpcError {
    let mut mapped = RpcError::from_relaycast(error);
    mapped.message = format!("{message} {}", mapped.message);
    mapped
}

fn is_name_taken(error: &relaycast::RelayError) -> bool {
    matches!(error, relaycast::RelayError::Api { code, status, .. }
        if code == "agent_already_exists" || *status == 409)
}

struct NewRegistration<'a> {
    session: &'a DiscoveredSession,
    name: &'a str,
    description: Option<&'a str>,
    added_by_session: bool,
    auto_activated: bool,
    workspace: &'a workspace::Workspace,
    route_binding: Option<String>,
    relink: Option<(&'a Registration, &'a AgentOwner)>,
}

impl Core {
    /// A trusted host can request a global pass, but cannot name the chat
    /// to register. Coalesce signals and leave network work off hook calls.
    pub(crate) fn request_codex_discovery(self: &Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.codex_discovery_refresh.swap(true, Ordering::AcqRel) {
            return;
        }
        let core = self.clone();
        struct Reset(Arc<Core>);
        impl Drop for Reset {
            fn drop(&mut self) {
                self.0
                    .codex_discovery_refresh
                    .store(false, Ordering::Release);
            }
        }
        let reset = Reset(core.clone());
        tokio::spawn(async move {
            let _reset = reset;
            for attempt in 0..3 {
                if attempt > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                core.activate_new_sessions().await;
            }
        });
    }

    /// The agents or the sign-in changed: the spawn node is claimed for them,
    /// the people in the workspace are trusted like the person, and the
    /// account hears of it.
    pub fn agents_changed(&self) {
        self.request_spawn_claim();
        if let Some(trusted) = &self.plugins.trusted {
            trusted.refresh_soon();
        }
        if let (Some(account), Some(core)) = (&self.plugins.account, self.arc()) {
            account.agents_changed(&core);
        }
    }

    /// This computer's name as agent metadata shows it.
    pub(crate) fn host_label(&self) -> String {
        let host = self.config.host_name.trim_end_matches('.');
        let host = if host.to_lowercase().ends_with(".local") {
            &host[..host.len() - ".local".len()]
        } else {
            host
        };
        if host.is_empty() {
            "computer".into()
        } else {
            host.into()
        }
    }

    /// The signed-in person's roster join key: which people and agents are
    /// their own.
    pub(crate) fn owner_hash(&self) -> Option<String> {
        self.plugins
            .cloud
            .account()
            .and_then(|account| account.user_id)
            .map(|id| identity_hash(&id))
    }

    /// The key a registration acts with in its own workspace: the one it
    /// was registered with, or (for stores from the first build) the
    /// current key when the origin matches.
    /// An agent enrolled through relaygate has none, and an empty key (a
    /// gate-only workspace's) is never one.
    pub(crate) fn key_for(&self, registration: &Registration) -> Option<Secret> {
        if registration.gate.is_some() {
            return None;
        }
        registration.workspace_key.clone().or_else(|| {
            self.workspace()
                .filter(|w| !w.is_gate_only() && w.base_url == registration.base_url)
                .map(|w| w.key)
        })
    }

    fn registration_named(&self, name: &str) -> Result<Registration, RpcError> {
        self.store
            .read(|store| store.registration_named(name).cloned())
            .ok_or_else(|| not_registered(name))
    }

    /// Whom new registrations name as their owner.
    pub(crate) fn agent_owner(&self) -> Option<AgentOwner> {
        self.plugins.cloud.agent_owner()
    }

    /// Whom `registration` was made for, whoever is signed in now. `None`
    /// when it was not recorded, which leaves published owner fields alone.
    pub(super) fn registered_owner(&self, registration: &Registration) -> Option<AgentOwner> {
        self.store
            .read(|store| store.owner_of(&registration.agent_id).cloned())
    }

    /// Account changes never transfer ownership of an existing agent.
    pub async fn credit_agents(&self) {
        // What waits on the account does not wait for Relaycast.
        self.agents_changed();
        self.recover_desktop_owners().await;
    }

    /// A Desktop chat on a Cloud-linked workspace must be able to sync as its
    /// owner. Wait for that workspace's account binding before creating an
    /// agent: sign-in can make the workspace available before its owner is
    /// attached. A later sign-in cannot prove who created an ownerless agent.
    /// A build that can never attach an owner (the standalone daemon with a
    /// saved workspace key) registers with the key alone instead of waiting.
    fn desktop_registration_owner(
        &self,
        workspace: &workspace::Workspace,
    ) -> Result<Option<AgentOwner>, RpcError> {
        let owner = self.agent_owner();
        if !workspace.source.is_cloud() || !self.plugins.cloud.can_attach_owner() {
            return Ok(owner);
        }
        let cloud = self.store.read(|store| store.cloud.clone());
        let Some(cloud) = cloud else {
            return Err(desktop_owner_pending());
        };
        let gate_url = cloud
            .gate_url
            .as_deref()
            .and_then(workspace::validated_base_url);
        if cloud.workspace_id != workspace.workspace_id
            || gate_url != workspace.gate_url
            || (!workspace.is_gate_only() && cloud.key != workspace.key)
        {
            return Err(desktop_owner_pending());
        }
        let Some(workspace_id) = cloud.account_workspace_id.as_deref() else {
            // The account has not bound this Cloud workspace yet. A Desktop
            // capable of signing in must not attribute it to whichever
            // account happens to be loaded now, or create an ownerless agent.
            return Err(desktop_owner_pending());
        };
        let owner = owner.filter(|owner| {
            !owner.user_id.is_empty() && owner.workspace_id.as_deref() == Some(workspace_id)
        });
        Ok(Some(owner.ok_or_else(desktop_owner_pending)?))
    }

    fn grok_open_fallback_account(
        &self,
        workspace: &workspace::Workspace,
    ) -> Option<(
        crate::relay::cloud_session::CloudAccount,
        crate::relay::store::CloudWorkspace,
    )> {
        if !workspace.source.is_cloud() || !self.plugins.cloud.can_attach_owner() {
            return None;
        }
        let account = self.plugins.cloud.account()?;
        if account.workspace_id.is_empty() {
            return None;
        }
        let bound = self.store.read(|store| store.cloud.clone())?;
        let gate_url = bound
            .gate_url
            .as_deref()
            .and_then(workspace::validated_base_url);
        (bound.workspace_id == workspace.workspace_id
            && bound.account_workspace_id.as_deref() == Some(account.workspace_id.as_str())
            && gate_url == workspace.gate_url
            && (workspace.is_gate_only() || bound.key == workspace.key))
            .then_some((account, bound))
    }

    /// An already-open Grok session can recover its signed-in person from
    /// Cloud after a restart, before the Desktop install has attached. That
    /// person belongs to this registration only when the saved Cloud binding
    /// and the account both name this workspace.
    pub(super) async fn registration_owner_for_session(
        &self,
        session: &DiscoveredSession,
        workspace: &workspace::Workspace,
    ) -> Result<Option<AgentOwner>, RpcError> {
        let pending = match self.desktop_registration_owner(workspace) {
            Ok(owner) => return Ok(owner),
            Err(error) => error,
        };
        if session.target.kind != SessionKind::GrokOpen {
            return Err(pending);
        }
        let account_generation = self.plugins.cloud.identity_sync_generation();
        let (account, bound) = self
            .grok_open_fallback_account(workspace)
            .ok_or_else(|| pending.clone())?;
        let owner_id = match account.user_id.as_deref() {
            Some(user_id) => user_id.to_owned(),
            None => self.saved_sign_in_person().await.ok_or_else(|| {
                RpcError::new(
                    ErrorKind::NotSignedIn,
                    "Agent Relay could not confirm who is signed in. Check your connection, or sign in again.",
                )
            })?,
        };
        if owner_id.is_empty()
            || self.plugins.cloud.identity_sync_generation() != account_generation
            || self.plugins.cloud.account() != Some(account.clone())
            || self.store.read(|store| store.cloud.clone()) != Some(bound)
            || self.verified_workspace_id().as_deref() != workspace.workspace_id.as_deref()
        {
            return Err(pending);
        }
        Ok(Some(AgentOwner {
            user_id: owner_id,
            workspace_id: Some(account.workspace_id),
        }))
    }

    fn metadata(
        &self,
        target: &Target,
        title: &str,
        description: Option<&str>,
        owner: Option<&AgentOwner>,
    ) -> Map<String, Value> {
        let mut metadata = Map::new();
        metadata.insert("source".into(), json!("relay-desktop"));
        metadata.insert("injectable".into(), json!("true"));
        metadata.insert("session_kind".into(), json!(target.kind.as_str()));
        metadata.insert("session_id".into(), json!(target.id));
        metadata.insert(
            "session_title".into(),
            json!(aliases::published_title(title)),
        );
        if matches!(target.kind, SessionKind::OpenClaw | SessionKind::Hermes) {
            metadata.insert("session_scope".into(), json!("agent"));
        }
        metadata.insert("host".into(), json!(self.host_label()));
        if let Some(description) = description.map(str::trim).filter(|d| !d.is_empty()) {
            let one_line = description.split_whitespace().collect::<Vec<_>>().join(" ");
            metadata.insert("objective".into(), json!(one_line));
        }
        let repository = self.store.read(|store| {
            store
                .registration_for(target)
                .and_then(|r| store.agent_repositories.get(&r.agent_id).cloned())
        });
        if let Some(repository) = repository {
            metadata.insert("repository".into(), json!(repository));
        }
        if let Some(owner) = owner {
            metadata.extend(owner.metadata());
        }
        metadata
    }

    pub(crate) fn claim_name(&self, name: &str) -> Result<(), RpcError> {
        if self
            .claiming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.into())
        {
            Ok(())
        } else {
            Err(RpcError::new(
                ErrorKind::Conflict,
                format!("@{name} is already being registered for another session here. Choose another name."),
            ))
        }
    }

    async fn verify_not_fleet_owned(&self, target: &Target) -> Result<(), RpcError> {
        let directory = self.plugins.sessions.clone();
        let wanted = target.clone();
        match tokio::task::spawn_blocking(move || directory.fleet_owned(&wanted)).await {
            Ok(Ok(false)) => Ok(()),
            Ok(Ok(true)) => {
                Err(RpcError::new(
                    ErrorKind::Refused,
                    "This session is already managed by this computer's relay.",
                ))
            }
            Ok(Err(message)) => Err(RpcError::new(ErrorKind::FleetUnavailable, message)),
            Err(_) => {
                Err(RpcError::new(
                    ErrorKind::FleetUnavailable,
                    "Could not verify whether this session is already managed by this computer's relay.",
                ))
            }
        }
    }

    pub(crate) fn release_name(&self, name: &str) {
        self.claiming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
    }

    /// Puts the session `target` names on the relay, if discovery finds it.
    pub async fn register_target(
        &self,
        target: &Target,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<Registered, RpcError> {
        if is_managed(target.kind) {
            // A managed registration is answered only after the same live
            // authority check a new one gets, under the target lock.
            let lock = self.target_locks.get(&target.key());
            let _changing = lock.lock().await;
            if self.store.read(|s| s.registration_for(target).is_some()) {
                self.verify_managed_registration_authority(target).await?;
            }
            if let Some(registration) = self.store.read(|s| s.registration_for(target).cloned()) {
                return Ok(already_registered(&registration, &self.machine_prefix));
            }
        } else if let Some(registration) = self.store.read(|s| s.registration_for(target).cloned())
        {
            self.recover_desktop_owner_soon(&registration);
            return Ok(already_registered(&registration, &self.machine_prefix));
        }
        let sessions = self.plugins.sessions.clone();
        let wanted = target.clone();
        let session = tokio::task::spawn_blocking(move || sessions.find_session(&wanted))
            .await
            .ok()
            .flatten();
        let session = match session {
            Some(session) => session,
            None if is_managed(target.kind) => {
                return Err(RpcError::new(
                    ErrorKind::Refused,
                    "This managed session has no live probe-owned binding.",
                ))
            }
            None => {
                return Err(RpcError::new(
                    ErrorKind::Refused,
                    "This session is not running.",
                ))
            }
        };
        self.register_session(&session, name, description, false)
            .await
    }

    /// Registers `session` under `raw_name` (or its suggested name) and
    /// starts delivering to it. A session already on the relay is reported
    /// as it is.
    pub async fn register_session(
        &self,
        session: &DiscoveredSession,
        raw_name: Option<&str>,
        description: Option<&str>,
        added_by_session: bool,
    ) -> Result<Registered, RpcError> {
        self.register_session_with_origin(session, raw_name, description, added_by_session, false)
            .await
    }

    /// Repair one running Desktop chat on the account workspace explicitly
    /// chosen by its caller. Register on the destination before replacing
    /// the local credential. Never write to the displaced relay.
    pub(crate) async fn relink_session(
        &self,
        session: &DiscoveredSession,
        expected_workspace: &str,
    ) -> Result<Registered, RpcError> {
        let refused = || {
            RpcError::new(
            ErrorKind::Refused,
            format!("Sign in to Agent Relay on {} and connect workspace {expected_workspace} before relinking.", self.host_label()),
        )
        };
        let owner = self
            .agent_owner()
            .filter(|owner| {
                owner
                    .workspace_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(expected_workspace))
            })
            .ok_or_else(refused)?;
        let lock = self.target_locks.get(&session.target.key());
        let _changing = lock.lock().await;
        let status = self.refresh_workspace().await;
        let workspace = self
            .workspace()
            .filter(|workspace| {
                workspace.source.is_cloud()
                    && !workspace.is_gate_only()
                    && status.verification == crate::relay::state::Verification::Verified
                    && status.base_url.as_deref() == Some(workspace.base_url.as_str())
                    && workspace
                        .workspace_id
                        .as_ref()
                        .is_none_or(|id| Some(id) == status.workspace_id.as_ref())
            })
            .filter(|workspace| {
                self.store.read(|store| {
                    store.cloud.as_ref().is_some_and(|cloud| {
                        cloud
                            .account_workspace_id
                            .as_deref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(expected_workspace))
                            && cloud.base_url == workspace.base_url
                            && cloud.key == workspace.key
                    })
                })
            })
            .ok_or_else(refused)?;
        if self.agent_owner().as_ref() != Some(&owner) {
            return Err(refused());
        }

        self.store.reload().map_err(|error| {
            RpcError::new(
                ErrorKind::StoreFailed,
                format!("Could not refresh the local relay registration. {error}"),
            )
        })?;
        let existing = self.store.read(|store| store.registration_for(&session.target).cloned())
            .ok_or_else(|| RpcError::new(
                ErrorKind::Refused,
                "This chat has no local Relay registration yet. Register this chat with its intended name, then call join_relay.",
            ))?;
        if !session.live
            || existing.spawn.is_some()
            || existing.archived_at.is_some()
            || existing.gate.is_some()
            || is_managed(session.target.kind)
        {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "Relink requires a running Desktop chat with its own local registration. Restart a managed or spawned agent through its launcher.",
            ));
        }

        self.verify_not_fleet_owned(&session.target).await?;

        if existing.base_url == workspace.base_url {
            let roster = sdk_gaps::workspace_http(&workspace).map_err(|error| {
                relaycast_error(&error, "Could not verify the destination relay.".into())
            })?;
            let live = sdk_gaps::get_agent(&roster, &existing.name)
                .await
                .map_err(|error| {
                    relaycast_error(
                        &error,
                        "Could not verify the existing agent on the destination relay.".into(),
                    )
                })?;
            if live
                .as_ref()
                .is_some_and(|agent| agent["id"].as_str() == Some(existing.agent_id.as_str()))
            {
                let same_owner = self.agent_owner().as_ref() == Some(&owner);
                let current = self
                    .store
                    .update_latest(|store| {
                        if !same_owner
                            || store.agent_owners.get(&existing.agent_id) != Some(&owner)
                            || !store.cloud.as_ref().is_some_and(|cloud| {
                                cloud.account_workspace_id == owner.workspace_id
                                    && cloud.base_url == workspace.base_url
                                    && cloud.key == workspace.key
                            })
                        {
                            return Err(refused());
                        }
                        let current = store
                            .registrations
                            .iter_mut()
                            .find(|row| row.target == existing.target)
                            .ok_or_else(busy)?;
                        if current.agent_id != existing.agent_id
                            || current.base_url != existing.base_url
                            || current.workspace_key != existing.workspace_key
                            || current.display_name() != existing.display_name()
                            || current.archived_at.is_some()
                            || current.spawn.is_some()
                            || current.gate.is_some()
                        {
                            return Err(busy());
                        }
                        // The verified destination sees this exact caller. This
                        // does not authorize rewriting any sibling or cleanup key.
                        current.workspace_key = Some(workspace.key.clone());
                        Ok(current.clone())
                    })
                    .map_err(|error| {
                        RpcError::new(
                            ErrorKind::StoreFailed,
                            format!("Could not save the relinked registration. {error}"),
                        )
                    })??;
                self.sync_agents().await;
                self.hub.invalidated(Listing::Agents);
                self.agents_changed();
                return Ok(Registered {
                    address: current.link_address(&self.machine_prefix),
                    name: current.display_name().to_owned(),
                    already_registered: true,
                });
            }
            // Only the name we will register can conflict. A renamed chat's
            // original name may belong to somebody else in the destination.
            if live.is_some() && existing.name == existing.display_name() {
                return Err(RpcError::new(
                    ErrorKind::Conflict,
                    format!(
                        "@{} is already registered as a different agent on the destination relay.",
                        existing.name
                    ),
                ));
            }
        }

        if existing.webhook.is_some() {
            return Err(RpcError::new(ErrorKind::Refused,
                "Revoke this chat's webhook before relinking, then create a new webhook in the destination workspace."));
        }

        if existing
            .integrations
            .as_ref()
            .is_some_and(|entries| !entries.is_empty())
        {
            return Err(RpcError::new(ErrorKind::Refused,
                "Unsubscribe this chat's provider integrations before relinking, then subscribe again in the destination workspace."));
        }

        let route_binding = self.registration_route_binding(session).await?;
        let name = existing.display_name();
        self.claim_name(name)?;
        let result = self
            .create_registration(NewRegistration {
                session,
                name,
                description: None,
                added_by_session: true,
                auto_activated: existing.auto_activated == Some(true),
                workspace: &workspace,
                route_binding,
                relink: Some((&existing, &owner)),
            })
            .await;
        self.release_name(name);
        let registration = result?;
        self.sync_agents().await;
        self.hub.invalidated(Listing::Agents);
        Ok(Registered {
            address: registration.direct_address(&self.machine_prefix),
            name: registration.name,
            already_registered: false,
        })
    }

    async fn register_session_with_origin(
        &self,
        session: &DiscoveredSession,
        raw_name: Option<&str>,
        description: Option<&str>,
        added_by_session: bool,
        auto_activated: bool,
    ) -> Result<Registered, RpcError> {
        self.register_session_authorized(
            session,
            raw_name,
            description,
            added_by_session,
            auto_activated,
            None,
        )
        .await
    }

    fn automatic_activation_enabled(&self, session: &DiscoveredSession) -> bool {
        !self.store.read(|store| {
            store.codex_thread_held(
                &session.target,
                session.updated_at_ms,
                crate::relay::state::now_ms(),
            )
        }) && (auto_activation::activation_applies(
            &self.store.read(auto_activation::ActivationSettings::of),
            session.target.kind,
        ) || crate::relay::repositories::matched(
            &self.forced_repositories(),
            session.directory.as_deref(),
        )
        .is_some())
    }

    async fn register_session_authorized(
        &self,
        session: &DiscoveredSession,
        raw_name: Option<&str>,
        description: Option<&str>,
        added_by_session: bool,
        auto_activated: bool,
        candidate: Option<&AutomaticCandidate>,
    ) -> Result<Registered, RpcError> {
        let target = &session.target;
        let lock = self.target_locks.get(&target.key());
        let _changing = lock.lock().await;
        // An existing managed registration is answered only after the live
        // authority check; a new one is checked once its binding exists.
        if let Some(existing) = self.store.read(|s| s.registration_for(target).cloned()) {
            if is_managed(target.kind) {
                self.verify_managed_registration_authority(target).await?;
            }
            self.recover_desktop_owner_soon(&existing);
            return self.answer_registered(existing, raw_name, _changing).await;
        }
        // A session a spawn here has started is that spawn's agent: its own
        // connection (its SessionStart hook, an activation pass, its own
        // registration request) binds to the spawn's registration once the
        // spawn saves it, and never gets a second identity.
        if self.spawning_targets().contains(target) {
            return match self.saved_spawn_registration(target).await {
                Some(existing) => self.answer_registered(existing, raw_name, _changing).await,
                None => Err(spawned_session()),
            };
        }
        // An already-open Grok agent is pinned to the exact binding it is
        // registered against; delivery refuses any other. A Grok TUI session
        // listed from Grok's own registry has no binding yet: adding it binds
        // its leader first, so a Grok row is added like a Claude one. A row
        // that is not live has no leader to bind, so nothing is bound.
        if target.kind == SessionKind::GrokOpen && !session.live {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "No Grok leader is running for this session. Turn on Grok leader mode in Settings, then restart Grok.",
            ));
        }
        if target.kind == SessionKind::OpenCodeOpen && !session.live {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "This OpenCode window started before Agent Relay's OpenCode plugin was on. Restart OpenCode, then add the session.",
            ));
        }
        let route_binding = self.registration_route_binding(session).await?;
        if is_managed(target.kind) {
            self.verify_managed_registration_authority(target).await?;
        }
        let runtime_admission = if let Some(candidate) = candidate {
            let directory = self.plugins.sessions.clone();
            let candidate = candidate.clone();
            tokio::task::spawn_blocking(move || directory.automatic_candidate_current(&candidate))
                .await
                .unwrap_or(false)
        } else {
            false
        };
        if !session.live && !runtime_admission {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "This session is not running.",
            ));
        }
        // A fleet worker answers to its fleet name; ownership is read fresh,
        // and unknown ownership gives no second identity.
        self.verify_not_fleet_owned(target).await?;
        let name = match raw_name {
            Some(raw) => normalize_name(raw).ok_or_else(name_rules)?,
            None => suggested_name(session),
        };
        if !target.is_valid() {
            return Err(RpcError::invalid_params(
                "This session's id is not one Agent Relay can deliver to.",
            ));
        }
        self.refresh_workspace().await;
        let workspace = self.workspace().ok_or_else(|| {
            RpcError::new(
                ErrorKind::NotSignedIn,
                "No Agent Relay workspace key on this computer.",
            )
        })?;
        let still_admitted = if let Some(candidate) = candidate {
            let directory = self.plugins.sessions.clone();
            let candidate = candidate.clone();
            tokio::task::spawn_blocking(move || directory.automatic_candidate_current(&candidate))
                .await
                .unwrap_or(false)
        } else {
            runtime_admission
        };
        if candidate.is_some()
            && self.store.read(|s| {
                s.codex_thread_held(target, session.updated_at_ms, crate::relay::state::now_ms())
            })
        {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "This session was taken off the relay and has no new activity since.",
            ));
        }
        if candidate.is_some() && (!still_admitted || !self.automatic_activation_enabled(session)) {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "Automatic admission is disabled or its runtime proof expired.",
            ));
        }
        let retry_admission = candidate.cloned();
        let mut candidate = name;
        let mut attempt = 1;
        let registration = loop {
            if attempt > 1 {
                if let Some(automatic) = retry_admission.clone() {
                    let directory = self.plugins.sessions.clone();
                    let current = tokio::task::spawn_blocking(move || {
                        directory.automatic_candidate_current(&automatic)
                    })
                    .await
                    .unwrap_or(false);
                    if !current || !self.automatic_activation_enabled(session) {
                        return Err(RpcError::new(
                            ErrorKind::Refused,
                            "Automatic admission is disabled or its runtime proof expired.",
                        ));
                    }
                }
            }
            let result = if let Some(holder) = self
                .store
                .read(|s| s.name_holder(&candidate, target).cloned())
            {
                let location = if holder.base_url == workspace.base_url {
                    String::new()
                } else {
                    format!(" in {}", holder.base_url)
                };
                Err(RpcError::new(
                    ErrorKind::Conflict,
                    format!("@{candidate} is already used by another session here{location}. Turn that one off first, or choose another name."),
                ))
            } else if let Err(error) = self.claim_name(&candidate) {
                Err(error)
            } else {
                let result = self
                    .create_registration(NewRegistration {
                        session,
                        name: &candidate,
                        description,
                        added_by_session,
                        auto_activated,
                        workspace: &workspace,
                        route_binding: route_binding.clone(),
                        relink: None,
                    })
                    .await;
                self.release_name(&candidate);
                result
            };
            match result {
                Ok(registration) => break registration,
                Err(error)
                    if raw_name.is_none()
                        && error.data.kind == ErrorKind::Conflict
                        && attempt < NAME_ATTEMPTS =>
                {
                    attempt += 1;
                    candidate = suggested_name_numbered(session, attempt);
                }
                Err(error) => {
                    // A spawn saved this session's registration meanwhile:
                    // it is answered as that agent.
                    if let Some(existing) = self.saved_spawn_registration_now(target) {
                        return Ok(already_registered(&existing, &self.machine_prefix));
                    }
                    return Err(error);
                }
            }
        };
        self.sync_agents().await;
        self.hub.invalidated(Listing::Agents);
        self.hub.activity(
            Level::Info,
            format!("@{} is on the relay.", registration.name),
        );
        Ok(Registered {
            address: registration.direct_address(&self.machine_prefix),
            name: registration.name,
            already_registered: false,
        })
    }

    /// The live immutable route reference of an existing provider session.
    async fn live_route_binding(&self, target: &Target) -> Option<String> {
        let directory = self.plugins.sessions.clone();
        let wanted = target.clone();
        tokio::task::spawn_blocking(move || directory.route_binding(&wanted))
            .await
            .ok()
            .flatten()
    }

    /// Binds an already-open Grok session to its leader for the signed-in
    /// workspace and owner, as `sessions.existing.register` does. The probe
    /// finds and proves the leader itself; the row supplies only the session
    /// id and the working directory Grok recorded for it.
    async fn bind_open_grok(&self, session: &DiscoveredSession) -> Result<(), RpcError> {
        let directory = session.directory.clone().ok_or_else(|| {
            RpcError::new(
                ErrorKind::Refused,
                "This Grok session's working directory is unknown, so it cannot be bound.",
            )
        })?;
        let authority = self.open_grok_authority().await?;
        let request = crate::relay::existing_session::enablement::OpenLeaderRequest {
            session_id: session.target.id.clone(),
            directory: std::path::PathBuf::from(directory),
            workspace_id: authority.workspace_id,
            owner_id: authority.owner_id,
            owner_uid: authority.owner_uid,
        };
        let sessions = self.plugins.sessions.clone();
        tokio::task::spawn_blocking(move || sessions.register_existing(request))
            .await
            .map_err(|_| {
                RpcError::new(
                    ErrorKind::Internal,
                    "Binding this Grok session did not complete.",
                )
            })?
            .map_err(|message| RpcError::new(ErrorKind::Refused, message))?;
        self.hub.invalidated(Listing::Sessions);
        Ok(())
    }

    /// The signed-in workspace and owner a probe-owned binding is minted for
    /// and checked against.
    async fn registration_authority(&self) -> Result<ManagedAuthority, RpcError> {
        self.refresh_workspace().await;
        let workspace_id = self.verified_workspace_id().ok_or_else(|| {
            RpcError::new(
                ErrorKind::NotSignedIn,
                "A verified Agent Relay workspace is required for managed sessions.",
            )
        })?;
        let owner_id = self
            .agent_owner()
            .map(|owner| owner.user_id)
            .ok_or_else(|| {
                RpcError::new(
                    ErrorKind::NotSignedIn,
                    "A signed-in owner is required for managed sessions.",
                )
            })?;
        Ok(ManagedAuthority {
            workspace_id,
            owner_id,
            owner_uid: crate::relay::peer::current_uid(),
        })
    }

    /// Managed providers can be registered only while the same live record
    /// proves the current Relaycast workspace, signed-in owner and OS uid.
    /// This is deliberately independent of a caller-provided session row.
    async fn verify_managed_registration_authority(&self, target: &Target) -> Result<(), RpcError> {
        let expected = if target.kind == SessionKind::GrokOpen {
            self.open_grok_authority().await?
        } else {
            self.registration_authority().await?
        };
        let directory = self.plugins.sessions.clone();
        let wanted = target.clone();
        let actual = tokio::task::spawn_blocking(move || directory.managed_authority(&wanted))
            .await
            .ok()
            .flatten();
        if actual.as_ref() != Some(&expected) {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "This managed session is not bound to the current workspace and owner.",
            ));
        }
        Ok(())
    }

    async fn create_registration(
        &self,
        request: NewRegistration<'_>,
    ) -> Result<Registration, RpcError> {
        let NewRegistration {
            session,
            name,
            description,
            added_by_session,
            auto_activated,
            workspace,
            route_binding,
            relink,
        } = request;
        let owner = if let Some((_, owner)) = relink {
            Some(owner.clone())
        } else {
            self.registration_owner_for_session(session, workspace)
                .await?
        };
        let repository = self.repository_label(session.directory.as_deref());
        let (agent, gate) = match workspace.gate_url.as_deref() {
            // A gate-only install enrols at relaygate with the device token;
            // there is no workspace key to register with.
            Some(gate_url) => {
                let (issued, enrolment) = self
                    .enrol_at_gate(
                        gate_url,
                        name,
                        owner.as_ref().map(|owner| owner.user_id.as_str()),
                    )
                    .await?;
                let agent = crate::relay::sdk_gaps::RegisteredAgent {
                    // relaygate's answer names no agent: it is the name asked for.
                    name: name.to_string(),
                    id: issued.agent_id,
                    token: issued.token,
                };
                (agent, Some(enrolment))
            }
            None => {
                let workspace_scope = self.relaycast_scope(&workspace.base_url, &workspace.key);
                let result = client::register_agent(
                    &workspace.base_url,
                    &workspace.key,
                    name,
                    self.joining(),
                    {
                        let mut metadata = self.metadata(
                            &session.target,
                            &session.title,
                            description,
                            owner.as_ref(),
                        );
                        if let Some(repository) = &repository {
                            metadata.insert("repository".into(), json!(repository));
                        }
                        metadata
                    },
                )
                .await;
                self.observe_relaycast_write_result(&workspace_scope, &result);
                let agent = result.map_err(|error| {
                    if is_name_taken(&error) {
                        RpcError::new(
                            ErrorKind::Conflict,
                            format!(
                                "@{name} is already taken in this workspace. Choose another name."
                            ),
                        )
                    } else {
                        relaycast_error(
                            &error,
                            format!("Could not register @{name} on Agent Relay."),
                        )
                    }
                })?;
                (agent, None)
            }
        };
        let registration = Registration {
            owner_input_generation: None,
            name: agent.name.clone(),
            agent_id: agent.id.clone(),
            target: session.target.clone(),
            title: session.title.clone(),
            base_url: workspace.base_url.clone(),
            registered_at: iso8601_now(),
            workspace_key: gate.is_none().then(|| workspace.key.clone()),
            machine_prefix: Some(self.machine_prefix.clone()),
            added_by_session: Some(added_by_session),
            auto_activated: auto_activated.then_some(true),
            missing_since: None,
            archived_at: None,
            webhook: None,
            reply_with_final_answer: None,
            integration_channel_id: None,
            integration_channel_name: None,
            integrations: None,
            route_binding,
            spawn: None,
            mcp: None,
            alias: None,
            retired_aliases: None,
            cleared: None,
            registered_target: None,
            gate,
            control_url: workspace.control_url.clone(),
        };
        let same_owner = relink.is_none_or(|(_, owner)| self.agent_owner().as_ref() == Some(owner));
        let saved = self.store.update_latest(|store| {
            // Another process may have registered the target during the
            // network request. Keep its registration and clean up ours.
            let added = if let Some((expected, owner)) = relink {
                if !same_owner || !store.cloud.as_ref().is_some_and(|cloud| {
                    cloud.account_workspace_id == owner.workspace_id
                        && cloud.base_url == workspace.base_url && cloud.key == workspace.key
                }) {
                    return Err(RpcError::new(ErrorKind::Refused, "The signed-in workspace changed during relink. Connect the intended workspace and retry."));
                }
                let Some(current) = store.registration_for(&registration.target) else {
                    return Err(busy());
                };
                if !(current.agent_id == expected.agent_id
                    && current.base_url == expected.base_url
                    && current.workspace_key == expected.workspace_key
                    && current.display_name() == expected.display_name()
                    && current.archived_at.is_none()
                    && current.spawn.is_none()
                    && current.gate.is_none()
                    && current.webhook.is_none()
                    && current
                        .integrations
                        .as_ref()
                        .is_none_or(|entries| entries.is_empty()))
                {
                    return Err(busy());
                }
                // Preferences can change while the registration request is in
                // flight. Carry the latest values from this locked store read.
                let mut replacement = registration.clone();
                replacement.mcp = current.mcp.clone();
                replacement.reply_with_final_answer = current.reply_with_final_answer;
                store.add_relinked(replacement, agent.token.clone())
            } else {
                if let Some(existing) = store.registration_for(&registration.target) {
                    return Err(if existing.spawn.is_some() { spawned_session() } else { busy() });
                }
                store.add(registration.clone(), agent.token.clone())
            };
            if !added {
                return Err(RpcError::new(
                    ErrorKind::Conflict,
                    format!("@{} is already used by another session here. Turn that one off first, or choose another name.", agent.name),
                ));
            }
            if let Some(owner) = &owner {
                store.agent_owners.insert(registration.agent_id.clone(), owner.clone());
            }
            if let Some(repository) = &repository {
                store.agent_repositories.insert(registration.agent_id.clone(), repository.clone());
            }
            store
                .registration_named(&registration.name)
                .cloned()
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorKind::Internal,
                        format!("@{} was not found after saving.", agent.name),
                    )
                })
        });
        let undo = || async {
            if self.store.read(|store| {
                store
                    .credential_for_agent_id(&agent.id)
                    .is_some_and(|(current, _)| current.base_url == registration.base_url)
                    || (relink.is_none()
                        && registration.gate.is_none()
                        && store.registrations.iter().any(|current| {
                            current.base_url == registration.base_url
                                && current.answers_to(&agent.name)
                        }))
            }) {
                return;
            }
            if registration.gate.is_some() {
                self.undo_gate_enrolment(&workspace.base_url, &agent.token, &agent.name, &agent.id)
                    .await;
            } else if relink.is_some() {
                let cleanup = PendingCleanup {
                    agent_id: Some(agent.id.clone()),
                    kind: CleanupKind::Agent,
                    name: agent.name.clone(),
                    base_url: workspace.base_url.clone(),
                    workspace_key: workspace.key.clone(),
                };
                let result = client::delete_agent_if_id(
                    &cleanup.base_url,
                    &cleanup.workspace_key,
                    &cleanup.name,
                    &agent.id,
                )
                .await;
                let scope = self.relaycast_scope(&cleanup.base_url, &cleanup.workspace_key);
                self.observe_relaycast_write_result(&scope, &result);
                if result.is_err() {
                    let _ = self
                        .store
                        .remember(|store| store.add_pending_cleanup(cleanup));
                }
            } else {
                self.delete_or_retry(&workspace.base_url, &workspace.key, &agent.name)
                    .await;
            }
        };
        match saved {
            Ok(Ok(registration)) => {
                if registration.gate.is_some() {
                    self.forget_gate_renewal(&registration.name);
                    // relaygate's register takes no metadata: it follows.
                    self.publish_gate_registration(&registration, description)
                        .await;
                }
                Ok(registration)
            }
            Ok(Err(error)) => {
                undo().await;
                Err(error)
            }
            Err(error) => {
                // Without its token on disk the agent would outlive this
                // computer unreachable: take it back down, or keep retrying.
                undo().await;
                Err(RpcError::new(
                    ErrorKind::StoreFailed,
                    format!(
                        "Could not save the registration, so @{} was removed again. {error}",
                        agent.name
                    ),
                ))
            }
        }
    }

    /// Deletes an agent this computer no longer holds the token of; when
    /// Relaycast cannot be reached, records the deletion to retry (in memory
    /// at least, when the store cannot be saved either).
    pub(crate) async fn delete_or_retry(&self, base_url: &str, key: &Secret, name: &str) {
        let workspace = self.relaycast_scope(base_url, key);
        let result = client::delete_agent(base_url, key, name).await;
        self.observe_relaycast_write_result(&workspace, &result);
        if result.is_err() {
            let _ = self.store.remember(|store| {
                store.add_pending_cleanup(PendingCleanup {
                    agent_id: None,
                    kind: CleanupKind::Agent,
                    name: name.into(),
                    base_url: base_url.into(),
                    workspace_key: key.clone(),
                })
            });
        }
    }

    /// Deletes an agent whose removal `cleanup` already records (saved in
    /// the same store update that let go of its token), and drops the record
    /// once it is gone. It goes through `delete_agent_cleanup`, as the retry
    /// pass does: when Relaycast writes are paused, the name is held by
    /// another removal or registration, or the deletion fails, the record
    /// stays for `retry_pending_cleanups`, across a restart too.
    pub(crate) async fn delete_recorded_cleanup(&self, cleanup: PendingCleanup) {
        let workspace = self.relaycast_scope(&cleanup.base_url, &cleanup.workspace_key);
        if !self.relaycast_write_allowed(&workspace) {
            return;
        }
        let Some(result) = self.delete_agent_cleanup(&cleanup).await else {
            return;
        };
        self.observe_relaycast_write_result(&workspace, &result);
        if result.is_ok() {
            let _ = self.store.update(|store| {
                if let Some(list) = store.pending_cleanups.as_mut() {
                    list.retain(|c| *c != cleanup);
                    if list.is_empty() {
                        store.pending_cleanups = None;
                    }
                }
            });
        }
    }

    /// Carries out a recorded agent removal under its name's claim: `None`
    /// when the name is held (a registration or another removal in flight;
    /// tried again next pass). An agent answering to the name here again
    /// (a rename back, a new registration) is kept, and the removal counts
    /// as done without a DELETE.
    async fn delete_agent_cleanup(
        &self,
        cleanup: &PendingCleanup,
    ) -> Option<relaycast::Result<()>> {
        // The name is held for the removal, as a registration holds it
        // until saved: one in flight is waited out, and none starts
        // meanwhile.
        if !self.claim_cleanup_name(&cleanup.name) {
            return None;
        }
        // Re-read before the removal: the name may have been taken again
        // since the cleanup was recorded, and that agent is kept.
        let kept = self.store.read(|s| {
            if let Some(agent_id) = cleanup.agent_id.as_deref() {
                return s
                    .credential_for_agent_id(agent_id)
                    .is_some_and(|(row, _)| row.base_url == cleanup.base_url);
            }
            s.registrations
                .iter()
                .any(|r| r.answers_to(&cleanup.name) && r.base_url == cleanup.base_url)
        });
        let result = if kept {
            Ok(())
        } else if let Some(agent_id) = cleanup.agent_id.as_deref() {
            client::delete_agent_if_id(
                &cleanup.base_url,
                &cleanup.workspace_key,
                &cleanup.name,
                agent_id,
            )
            .await
        } else {
            client::delete_agent(&cleanup.base_url, &cleanup.workspace_key, &cleanup.name).await
        };
        self.release_name(&cleanup.name);
        Some(result)
    }

    /// Deletes a channel this computer created but recorded nowhere, or
    /// records it to retry.
    async fn delete_channel_or_retry(&self, base_url: &str, key: &Secret, name: &str) {
        let workspace = self.relaycast_scope(base_url, key);
        let result = client::delete_channel(base_url, key, name).await;
        self.observe_relaycast_write_result(&workspace, &result);
        if result.is_err() {
            let _ = self.store.remember(|store| {
                store.add_pending_cleanup(PendingCleanup {
                    agent_id: None,
                    kind: CleanupKind::Channel,
                    name: name.into(),
                    base_url: base_url.into(),
                    workspace_key: key.clone(),
                })
            });
        }
    }

    /// Retries Relaycast removals that failed earlier. Only what finished is
    /// dropped: a rename may record new ones meanwhile.
    pub(crate) async fn retry_pending_cleanups(&self) {
        self.retry_name_markers().await;
        let pending = self
            .store
            .read(|s| s.pending_cleanups.clone().unwrap_or_default());
        let mut done = Vec::new();
        for cleanup in pending {
            let workspace = self.relaycast_scope(&cleanup.base_url, &cleanup.workspace_key);
            if !self.relaycast_write_allowed(&workspace) {
                continue;
            }
            let result = match cleanup.kind {
                CleanupKind::Channel => {
                    client::delete_channel(&cleanup.base_url, &cleanup.workspace_key, &cleanup.name)
                        .await
                }
                CleanupKind::Agent => match self.delete_agent_cleanup(&cleanup).await {
                    Some(result) => result,
                    None => continue,
                },
            };
            self.observe_relaycast_write_result(&workspace, &result);
            if result.is_ok() {
                done.push(cleanup);
            }
        }
        if !done.is_empty() {
            let _ = self.store.update(|store| {
                if let Some(list) = store.pending_cleanups.as_mut() {
                    list.retain(|c| !done.contains(c));
                    if list.is_empty() {
                        store.pending_cleanups = None;
                    }
                }
            });
        }
    }

    /// Gives the agent an inbound webhook: a channel only it listens to and
    /// a webhook bound to that channel. Whatever is POSTed to the URL with
    /// the bearer becomes a message in the session. An agent that already
    /// has one gets it back without its secret.
    pub async fn create_webhook(&self, name: &str) -> Result<WebhookResult, RpcError> {
        let registration = self.registration_named(name)?;
        let lock = self.target_locks.get(&registration.target.key());
        let _changing = lock.lock().await;
        let registration = self.registration_named(name)?;
        if let Some(hook) = &registration.webhook {
            return Ok(WebhookResult {
                id: hook.id.clone(),
                url: hook.url.clone(),
                secret: None,
                created: false,
            });
        }
        let key = self.key_for(&registration).ok_or_else(|| key_gone(name))?;
        let token = self
            .store
            .read(|s| s.tokens.get(name).cloned())
            .ok_or_else(|| not_registered(name))?;
        let base = &registration.base_url;
        let channel = Webhook::channel_name(name, Some(&random_hex(16)));
        let failed = |error: &relaycast::RelayError| {
            relaycast_error(error, format!("Could not create a webhook for @{name}."))
        };
        let channel_id = match client::ensure_channel(
            base,
            &token,
            &channel,
            &format!("Inbound webhook for @{name}"),
        )
        .await
        {
            Ok(channel_id) => channel_id,
            // The channel may exist even though reading it back failed.
            Err(error) => {
                self.delete_channel_or_retry(base, &key, &channel).await;
                return Err(failed(&error));
            }
        };
        let hook =
            match client::create_webhook(base, &key, &format!("@{name} webhook"), &channel).await {
                Ok(hook) => hook,
                Err(error) => {
                    self.delete_channel_or_retry(base, &key, &channel).await;
                    return Err(failed(&error));
                }
            };
        let mut updated = registration.clone();
        updated.webhook = Some(Webhook {
            id: hook.id.clone(),
            url: hook.url.clone(),
            token: hook.token.clone(),
            channel_name: channel.clone(),
            channel_id,
        });
        // Saved means the merged store still holds it: another process may
        // have removed the agent meanwhile, and its removal wins.
        let saved = self
            .store
            .update(|store| store.update(updated))
            .map_err(|error| {
                RpcError::new(
                    ErrorKind::StoreFailed,
                    format!("Could not save the webhook, so it was removed again. {error}"),
                )
            })
            .and_then(|_| {
                let kept = self.store.read(|s| {
                    s.registration_named(name)
                        .and_then(|r| r.webhook.as_ref())
                        .is_some_and(|w| w.id == hook.id)
                });
                kept.then_some(()).ok_or_else(|| {
                    RpcError::new(
                        ErrorKind::NotFound,
                        format!("@{name} was removed meanwhile, so its webhook was removed too."),
                    )
                })
            });
        if let Err(error) = saved {
            let _ = client::delete_webhook(base, &key, &hook.id).await;
            self.delete_channel_or_retry(base, &key, &channel).await;
            return Err(error);
        }
        self.hub.invalidated(Listing::Agents);
        Ok(WebhookResult {
            id: hook.id,
            url: hook.url,
            secret: Some(hook.token),
            created: true,
        })
    }

    /// Stops the agent's webhook: its URL and bearer no longer work. True
    /// when there was none.
    pub async fn revoke_webhook(&self, name: &str) -> Result<bool, RpcError> {
        let registration = self.registration_named(name)?;
        let lock = self.target_locks.get(&registration.target.key());
        let Ok(_changing) = lock.try_lock() else {
            return Err(busy());
        };
        let registration = self.registration_named(name)?;
        let Some(webhook) = registration.webhook.clone() else {
            return Ok(true);
        };
        let key = self.key_for(&registration).ok_or_else(|| key_gone(name))?;
        let base = &registration.base_url;
        let removed = async {
            client::delete_webhook(base, &key, &webhook.id).await?;
            client::delete_channel(base, &key, &webhook.channel_name).await
        }
        .await;
        removed.map_err(|e| relaycast_error(&e, format!("Could not remove @{name}'s webhook.")))?;
        let mut updated = registration;
        updated.webhook = None;
        self.store
            .update(|store| store.update(updated))
            .map_err(|e| RpcError::store(&e))?;
        self.hub.invalidated(Listing::Agents);
        Ok(false)
    }

    /// Sends `text` to the agent through Relaycast, so it takes exactly the
    /// path a teammate's message does: as you when signed in to Agent Relay
    /// (it lands in your one conversation history), otherwise as this
    /// computer's test sender. Returns the message id.
    pub async fn test_message(
        &self,
        name: &str,
        text: Option<&str>,
    ) -> Result<Option<String>, RpcError> {
        let registration = self.registration_named(name)?;
        let body = text
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(
                "This is a test message from the Agent Relay desktop app. No reply is needed.",
            )
            .to_string();
        let endpoint = Endpoint::Address(registration.current_address(&self.machine_prefix));
        if self.plugins.cloud.account().is_some() {
            let sent = self.send_as_person(&endpoint, &body, None).await?;
            return Ok(sent.message_id);
        }
        let key = self.key_for(&registration).ok_or_else(|| key_gone(name))?;
        let base = &registration.base_url;
        let sender = self.test_sender(base, &key).await?;
        let sent = match client::send_dm(base, &sender.token, &endpoint, &body, None).await {
            Err(error) if crate::relay::node_credential::rejects_credential(&error) => {
                // The sender was removed elsewhere: make a new one, once.
                let id = crate::relay::delivery::policy::MessageRef::of(key.expose());
                let _ = self.store.update(|store| {
                    if let Some(senders) = store.test_senders.as_mut() {
                        senders.remove(&id);
                    }
                });
                let fresh = self.test_sender(base, &key).await?;
                client::send_dm(base, &fresh.token, &endpoint, &body, None).await
            }
            other => other,
        };
        let sent =
            sent.map_err(|e| relaycast_error(&e, "Could not send the test message.".into()))?;
        Ok(sent.message_id)
    }

    async fn test_sender(&self, base: &str, key: &Secret) -> Result<TestSender, RpcError> {
        let workspace = self.relaycast_scope(base, key);
        let id = crate::relay::delivery::policy::MessageRef::of(key.expose());
        if let Some(existing) = self
            .store
            .read(|s| s.test_senders.as_ref().and_then(|t| t.get(&id)).cloned())
        {
            return Ok(existing);
        }
        let mut metadata = Map::new();
        metadata.insert("source".into(), json!("relay-desktop"));
        metadata.insert("role".into(), json!("test-sender"));
        let mut last = None;
        for _ in 0..3 {
            let name = format!("desktop-tester-{}", random_hex(4));
            let result =
                client::register_agent(base, key, &name, &self.machine_prefix, metadata.clone())
                    .await;
            self.observe_relaycast_write_result(&workspace, &result);
            match result {
                Ok(agent) => {
                    let sender = TestSender {
                        name: agent.name,
                        token: agent.token,
                    };
                    let saved = self.store.update(|store| {
                        store
                            .test_senders
                            .get_or_insert_with(Default::default)
                            .insert(id.clone(), sender.clone());
                    });
                    if let Err(error) = saved {
                        self.delete_or_retry(base, key, &sender.name).await;
                        return Err(RpcError::store(&error));
                    }
                    return Ok(sender);
                }
                Err(error) if is_name_taken(&error) => last = Some(error),
                Err(error) => {
                    return Err(relaycast_error(
                        &error,
                        "Could not create a test sender.".into(),
                    ))
                }
            }
        }
        Err(last
            .map(|e| relaycast_error(&e, "Could not create a test sender.".into()))
            .unwrap_or_else(|| {
                RpcError::new(ErrorKind::Internal, "Could not create a test sender.")
            }))
    }

    /// Whether sessions may put themselves on the relay through the
    /// relay-send socket.
    pub fn allows_self_registration(&self) -> bool {
        self.store.read(Store::allows_self_registration)
    }

    /// Every setting: the store's and the extensions'.
    pub fn settings(&self) -> Map<String, Value> {
        let mut settings = self.store_settings();
        settings.extend(self.spawn_setting_values());
        // Not available on a gate-only install (`leaders::GATE_ONLY`):
        // absent, so `GET /settings` lists it unavailable and says why.
        if self.leader_approvals_unavailable().is_some() {
            settings.remove(crate::relay::leaders::SETTING);
        }
        // Likewise approvals from owners' delegates (`delegation::GATE_ONLY`).
        if self.delegation_unavailable().is_some() {
            settings.remove(crate::relay::delegation::SETTING);
            settings.remove(crate::relay::delegation::SPAWN_SETTING);
        }
        // Likewise naming the spawn node (`spawn::settings::NODE_NAME_GATE_ONLY`).
        if self.node_name_unavailable().is_some() {
            settings.remove(crate::relay::spawn::settings::NODE_NAME);
        }
        settings.extend(self.store.read(crate::relay::question::settings::values));
        for extension in &self.plugins.settings {
            settings.extend(extension.get());
        }
        settings.insert("detected_tools".into(), json!(self.detected_tools()));
        settings.insert(
            crate::relay::repositories::SETTING.into(),
            json!(self.auto_join_repositories()),
        );
        if let Some(policy) = self.settings_policy_state(&settings) {
            settings.insert(crate::relay::settings_policy::SETTING.into(), policy);
        }
        // Read only, once the list has been read (`relay::leaders`).
        if let Some(leaders) = self.workspace_leaders_status() {
            settings.insert("workspace_leaders".into(), json!(leaders));
        }
        settings
    }

    /// Applies each given setting; an unknown key, a wrong type or a
    /// setting the organization locked (`settings_policy`) changes nothing.
    pub fn set_settings(
        &self,
        changes: &Map<String, Value>,
    ) -> Result<Map<String, Value>, RpcError> {
        if let Some(refused) = self.settings_policy_refusal(&self.settings(), changes) {
            return Err(refused);
        }
        self.write_settings(changes)
    }

    /// [`Self::set_settings`] without the organization's locks: how the
    /// organization's own values are written.
    pub(crate) fn write_settings(
        &self,
        changes: &Map<String, Value>,
    ) -> Result<Map<String, Value>, RpcError> {
        let known = self.settings();
        let write_only = |key: &str| {
            self.plugins
                .settings
                .iter()
                .any(|extension| extension.write_only().contains(&key))
        };
        for (key, value) in changes {
            // Approvals from workspace leaders cannot work on a gate-only
            // install: turning them on is refused, saying why; turning
            // them off is still taken.
            let leader_approvals = key == crate::relay::leaders::SETTING;
            if let Some(reason) = self
                .leader_approvals_unavailable()
                .filter(|_| leader_approvals)
            {
                if value.as_bool() == Some(true) {
                    return Err(RpcError::setting_refused(reason.to_string()));
                }
            }
            // Approvals from owners' delegates likewise: only `off` is taken.
            let delegated = key == crate::relay::delegation::SETTING
                || key == crate::relay::delegation::SPAWN_SETTING;
            if let Some(reason) = self.delegation_unavailable().filter(|_| delegated) {
                let off = value.as_str() == Some(crate::relay::delegation::Accept::Off.name())
                    || value.as_bool() == Some(false);
                if !off {
                    return Err(RpcError::setting_refused(reason.to_string()));
                }
            }
            // Naming the spawn node likewise: only clearing it is taken.
            let node_name = key == crate::relay::spawn::settings::NODE_NAME;
            if let Some(reason) = self.node_name_unavailable().filter(|_| node_name) {
                // A name is refused; clearing it, or a value of the wrong
                // type, takes the usual path.
                if value.as_str().is_some_and(|name| !name.trim().is_empty()) {
                    return Err(RpcError::setting_refused(reason.to_string()));
                }
            }
            if !known.contains_key(key)
                && !write_only(key)
                && !leader_approvals
                && !delegated
                && !node_name
            {
                return Err(RpcError::invalid_params(format!(
                    "There is no setting named {key}."
                )));
            }
            // The lists and values among the settings are checked by
            // their owners.
            if !value.is_boolean() && !checked_by_owner(key) {
                return Err(RpcError::invalid_params(format!(
                    "{key} must be true or false."
                )));
            }
            if key == crate::relay::repositories::SETTING {
                repositories_change(value)?;
            }
            // A refusal known now refuses the whole batch before anything
            // is saved.
            if let Some(refused) = self
                .plugins
                .settings
                .iter()
                .find_map(|extension| extension.refuse(key, value))
            {
                return Err(RpcError::setting_refused(refused));
            }
        }
        // An extension can still fail after the store settings are saved
        // (its own write, or a check `refuse` cannot make): the store's part
        // of the batch is then put back, so a refused batch changes none of
        // the store's settings. Held from the store's save on:
        // `connect_detected_tools` is saved under the lock the default pass
        // reads it under, so a pass either finishes before an opt-out is
        // answered or sees it.
        let _changing = self
            .integration_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let write = self.save_store_settings(changes)?;
        let applied = (|| -> Result<(), RpcError> {
            for (key, value) in changes {
                if store_setting(key) {
                    continue;
                }
                if write_only(key) || is_list_setting(key) {
                    // A one-time default, not a choice to record: once it has
                    // written, the tool's own settings name the value, which the
                    // default pass already leaves alone. The Claude folders and
                    // Codex homes are lists no default pass touches.
                    for extension in &self.plugins.settings {
                        if let Some(result) = extension.set(key, value) {
                            result.map_err(RpcError::setting_refused)?;
                        }
                    }
                    continue;
                }
                // The person's own choice, recorded once the tool has changed, so
                // no default reverses it and a failed change is never kept.
                self.with_integration_choice(
                    key,
                    || {
                        for extension in &self.plugins.settings {
                            if let Some(result) = extension.set(key, value) {
                                result.map_err(RpcError::setting_refused)?;
                            }
                        }
                        Ok(())
                    },
                    |e| RpcError::store(&e),
                )?;
            }
            if let Some(value) = changes.get(crate::relay::repositories::SETTING) {
                let list = repositories_change(value)?;
                self.store
                    .update(|store| {
                        store.auto_join_repositories = (!list.is_empty()).then_some(list);
                    })
                    .map_err(|e| RpcError::store(&e))?;
            }
            Ok(())
        })();
        if let (Err(_), Some(write)) = (&applied, &write) {
            if let Err(restore) = self.restore_store_settings(changes, write) {
                crate::relay::diagnostics::write(format_args!(
                    "relay: settings.set could not put back the store settings: {}",
                    restore.message
                ));
            }
        }
        applied?;
        // Whether a shared Codex home can host an agent decides whether the
        // spawn node offers Codex (`Spawner::offered`): it is checked again.
        if changes
            .keys()
            .any(|key| crate::relay::codex_dirs::is_home_setting(key))
        {
            self.sync_spawn_node_soon();
        }
        Ok(self.settings())
    }

    /// This computer's agents on the relay.
    pub fn agents_list(&self) -> Agents {
        let store = self.store.snapshot();
        let status = self.status();
        let errors = self
            .delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue_errors
            .clone();
        let stalls = self.inbox_stalls();
        // An archived agent is listed as archived while its removal is
        // pending, never as still on the relay.
        let agents = store
            .registrations
            .iter()
            .filter(|r| r.archived_at.is_none())
            .map(|r| LocalAgent {
                name: r.name.clone(),
                alias: r.alias_name().map(str::to_owned),
                address: r.current_address(&self.machine_prefix),
                target: r.target.clone(),
                title: r.title.clone(),
                repository: store.agent_repositories.get(&r.agent_id).cloned(),
                registered_at: r.registered_at.clone(),
                added_by_session: r.added_by_session == Some(true),
                reply_with_final_answer: r.reply_with_final_answer,
                webhook: r.webhook.as_ref().map(AgentWebhook::from),
                integrations: r
                    .integrations
                    .iter()
                    .flatten()
                    .map(AgentIntegration::from)
                    .collect(),
                push: agent_push(&status.push, r),
                // Under any name still delivering, retired ones included.
                delivery_error: self
                    .gate_error(&r.name)
                    .or_else(|| r.names().iter().find_map(|n| errors.get(n)).cloned()),
                spawn: self.spawned_agent_state(r),
                inbox_stall: stalls.get(&r.name).cloned(),
            })
            .collect();
        let archived = store
            .archived_sessions
            .iter()
            .flatten()
            .map(|a| ArchivedAgent {
                name: a.name.clone(),
                address: a.address.clone(),
                target: a.target.clone(),
                title: a.title.clone(),
                archived_at: a.archived_at.clone(),
            })
            .collect();
        Agents { agents, archived }
    }

    /// Exactly one push channel per agent this computer delivers to (and
    /// one for the signed-in person while messaging is open).
    pub async fn sync_agents(&self) {
        let store = self.store.snapshot();
        // Only a registration whose session runs is present on the relay;
        // an ended session's keeps its name and queue but no channel.
        // An alias has a channel of its own into the same session.
        let mut targets: Vec<PushTarget> = store
            .credentials()
            .into_iter()
            .filter(|(r, _)| roster_publication::heartbeats(r))
            .map(|(r, token)| PushTarget {
                agent: r.name.clone(),
                base_url: r.base_url.clone(),
                workspace: self.relaycast_registration_scope(&r, &token),
                token,
                machine_address: Some(r.machine_address(&self.machine_prefix)),
            })
            .collect();
        for (name, (registration, token)) in self
            .retiring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if !targets.iter().any(|t| &t.agent == name) {
                targets.push(PushTarget {
                    agent: name.clone(),
                    base_url: registration.base_url.clone(),
                    token: token.clone(),
                    workspace: self.relaycast_registration_scope(registration, token),
                    machine_address: Some(registration.machine_address(&self.machine_prefix)),
                });
            }
        }
        targets.extend(self.person_push_target());
        self.sync_push(self.forget_stale_push(targets)).await;
        let error = self.store.error();
        self.hub.update(|status| status.agents.store_error = error);
        self.agents_changed();
        self.sync_spawn_node().await;
    }

    /// Records that the sessions of the agents `names` were archived: each
    /// is listed in the store's archived sessions and leaves the relay on
    /// the next pass, releasing its name, however it was added.
    pub(crate) fn mark_sessions_archived(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let prefix = self.machine_prefix.clone();
        let marked = self.store.update(|store| {
            names
                .iter()
                .filter(|name| store.mark_archived(name, &prefix, &now))
                .cloned()
                .collect::<Vec<_>>()
        });
        match marked {
            Ok(marked) if !marked.is_empty() => {
                self.hub.activity(
                    Level::Info,
                    format!(
                        "Session archived: @{} is leaving the relay and its name is released.",
                        marked.join(", @")
                    ),
                );
                self.hub.invalidated(Listing::Agents);
            }
            Ok(_) => {}
            Err(error) => self.hub.activity(
                Level::Warning,
                format!("Could not record that a session was archived: {error}"),
            ),
        }
    }

    /// Reconciles registrations with the sessions on this computer. Ended
    /// or no longer eligible automatic identities leave after a grace period
    /// even when admission has since been turned off; a manual or self-added
    /// registration whose session ended is kept but marked, so it stops
    /// heartbeating as present until its session runs again. New admissions
    /// are capped and their attempts durably rate-limited.
    pub(crate) async fn activate_new_sessions(&self) -> Vec<String> {
        let mut reconciling = self.auto_activation.lock().await;
        let sessions = self.plugins.sessions.clone();
        let (registered, manual): (Vec<(String, Target)>, Vec<Target>) = self.store.read(|s| {
            let active = s.registrations.iter().filter(|r| r.archived_at.is_none());
            (
                active
                    .clone()
                    .map(|r| (r.name.clone(), r.target.clone()))
                    .collect(),
                active
                    .filter(|r| r.auto_activated != Some(true) && r.spawn.is_none())
                    .map(|r| r.target.clone())
                    .collect(),
            )
        });
        let title_revision = self
            .roster_revision
            .load(std::sync::atomic::Ordering::SeqCst);
        let pi_auto_join = self.workspace().is_some()
            && auto_activation::activation_applies(
                &self.store.read(auto_activation::ActivationSettings::of),
                SessionKind::Pi,
            );
        let discovered = tokio::task::spawn_blocking(move || {
            sessions.pi_auto_join(pi_auto_join);
            let all = sessions.sessions();
            let mut live = sessions.present_targets(&all);
            live.extend(sessions.registered_present(&manual));
            let targets: Vec<Target> = registered.iter().map(|(_, t)| t.clone()).collect();
            let archived = sessions.archived(&targets);
            let archived: Vec<String> = registered
                .into_iter()
                .filter(|(_, target)| archived.contains(target))
                .map(|(name, _)| name)
                .collect();
            let found = sessions.automatic_candidates();
            (found, all, live, archived, sessions.cleared(&targets))
        })
        .await;
        if let Ok((_, _, live, _, _)) = &discovered {
            *self
                .runtime_presence
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                Some((std::time::Instant::now(), live.clone()));
            // Relay Connect credentials follow the same running sessions.
            self.connect
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe_live_targets(live);
        } else {
            *self
                .runtime_presence
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        let (found, all, mut live, archived, cleared) = discovered.unwrap_or_default();
        self.mark_sessions_archived(&archived);
        // A spawned agent is present while its spawner says it runs, and
        // its session is never activated a second time.
        let spawned = self.spawned_targets();
        let spawned_live = self.spawned_live();
        live.retain(|target| !spawned.contains(target));
        live.extend(spawned_live);
        let mut found: HashMap<Target, AutomaticCandidate> = found
            .into_iter()
            .filter(|candidate| !spawned.contains(&candidate.session.target))
            .map(|candidate| (candidate.session.target.clone(), candidate))
            .collect();
        let moved = self.follow_cleared(&cleared);
        // A Codex thread taken off the relay stays off until it shows new
        // activity; replayed or stopped-turn writes keep it held.
        let now_ms = crate::relay::state::now_ms();
        self.store.read(|store| {
            found.retain(|target, candidate| {
                !store.codex_thread_held(target, candidate.session.updated_at_ms, now_ms)
            })
        });
        let now = chrono::Utc::now();
        let now_text = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let mut failures = Vec::new();

        // An agent joins and stays by itself only while its session uploads.
        let mut eligible = super::admission::admit(self, &mut found, &moved, &mut failures).await;
        found.retain(|target, _| !moved.contains(target));
        // One build on this computer keeps each session on the relay.
        self.yield_held_sessions(&mut eligible, &live).await;
        let marked_before = self.store.read(present_registration_names);
        let due = match self.reconcile_discovered_registrations(
            &all,
            title_revision,
            &eligible,
            &live,
            now,
        ) {
            Ok(due) => due,
            Err(error) => {
                return vec![format!(
                    "Could not save auto-activation lifecycle state: {error}"
                )]
            }
        };
        let marked_after = self.store.read(present_registration_names);
        // On the first pass after start, agents marked absent by an earlier
        // run are announced too, so a restart never leaves one shown active.
        let first_pass = !self
            .presence_announced
            .swap(true, std::sync::atomic::Ordering::SeqCst);
        let marked_before = if first_pass {
            self.backfill_name_markers();
            // An archived one is announced as archived, not as ended.
            self.store.read(|s| {
                s.registrations
                    .iter()
                    .filter(|r| r.archived_at.is_none())
                    .map(|r| r.display_name().to_owned())
                    .collect()
            })
        } else {
            marked_before
        };
        if marked_after != marked_before {
            // Presence changed: the push channels follow the live sessions.
            let gone: Vec<&str> = marked_before
                .iter()
                .filter(|name| !marked_after.contains(name))
                .map(String::as_str)
                .collect();
            let back: Vec<&str> = marked_after
                .iter()
                .filter(|name| !marked_before.contains(name))
                .map(String::as_str)
                .collect();
            if !gone.is_empty() {
                self.hub.activity(
                    Level::Info,
                    format!(
                        "Session ended: @{} left the active relay; its name and queue are kept.",
                        gone.join(", @")
                    ),
                );
            }
            if !back.is_empty() {
                self.hub.activity(
                    Level::Info,
                    format!(
                        "Session running again: @{} is back on the relay.",
                        back.join(", @")
                    ),
                );
            }
            // Relaycast lists an agent as active until it is told otherwise,
            // so every device sees the change at once. Each change stays
            // pending until Relaycast confirms it, retried every pass.
            {
                let mut pending = self
                    .presence_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for name in &gone {
                    pending.insert(name.to_string(), "idle");
                }
                for name in &back {
                    pending.insert(name.to_string(), "active");
                }
            }
            self.sync_agents().await;
        }
        self.refresh_activity(&all).await;
        self.announce_pending_presence().await;
        for name in due {
            // An archived refusal must reach its sender before removing the
            // registration/token that can settle it. No queue read or injection.
            if self.store.read(|s| {
                s.registration_named(&name)
                    .is_some_and(|r| s.has_pending_refusal_for(r))
            }) {
                continue;
            }
            if let Err(error) = self.unregister_archived(&name).await {
                failures.push(format!("{name}: {}", error.message));
            }
        }

        if self.workspace().is_none() {
            return failures;
        }
        // Devin, open Muse, OpenClaw and Hermes sessions join by default:
        // a live lock-holding `devin` process (or this machine's sign-in,
        // for Devin Cloud), a live message-capable Muse registry record, an
        // OpenClaw Gateway that answers this user's loopback handshake, and
        // a Hermes API that answers its own key are already caller proof,
        // re-proved on every send — though an explicit Auto-activate off is
        // still honored. Every other provider needs the setting on, and an
        // open Pi or OpenCode session its own opt-in too.
        // A session in a repository the organization makes join (a locked
        // `auto_join_repositories`) joins whatever automatic activation says.
        let settings = self.store.read(auto_activation::ActivationSettings::of);
        let setting = settings.auto_activate;
        let forced = self.forced_repositories();
        if setting == Some(false) && forced.is_empty() {
            return failures;
        }
        found.retain(|target, candidate| {
            auto_activation::activation_applies(&settings, target.kind)
                || crate::relay::repositories::matched(
                    &forced,
                    candidate.session.directory.as_deref(),
                )
                .is_some()
        });
        if setting.is_none() && found.is_empty() {
            return failures;
        }

        let (allowance, wait_reason) = match self
            .store
            .update(|store| auto_activation_allowance(store, now))
        {
            Ok(allowance) => allowance,
            Err(error) => {
                failures.push(format!(
                    "Could not save auto-activation rate state: {error}"
                ));
                return failures;
            }
        };

        let (cleared, blocked) = self
            .activate_sessions(
                found.into_values(),
                allowance,
                &wait_reason,
                &now_text,
                &mut failures,
            )
            .await;
        self.record_activation_outcomes(
            &cleared,
            &blocked,
            &now_text,
            &mut failures,
            &mut *reconciling,
        )
        .await;
        // `found` iterates a HashMap, so the caller's change detection sees
        // the same outcome set in the same order every pass.
        failures.sort_unstable();
        failures
    }

    /// Deliveries in an agent's queue not yet put into its session.
    pub(crate) async fn waiting_deliveries(
        &self,
        registration: &Registration,
    ) -> Result<usize, RpcError> {
        let Some((registration, token)) = self.agent_credential(&registration.name) else {
            // No credential is not an empty queue. A gate launch keeps its
            // token in memory, so a restart cannot read what is still queued.
            return Err(RpcError::new(
                ErrorKind::Refused,
                format!(
                    "Could not read @{}'s messages. Agent Relay has no credential for it.",
                    registration.name
                ),
            ));
        };
        let page = client::deliveries_up_to(&registration.base_url, &token, client::QUEUE_PAGE)
            .await
            .map_err(|e| {
                relaycast_error(
                    &e,
                    format!("Could not read @{}'s messages.", registration.name),
                )
            })?;
        let pending = self.store.read(|store| {
            page.items
                .iter()
                .filter(|d| d.is_pending() && !store.was_handled(&d.id))
                .count()
        });
        // One read is the oldest slice, not the whole queue. Handled
        // entries can fill that slice and hide a later message, so an
        // empty count on a full page is not an empty queue.
        if pending == 0 && !page.complete_order(client::QUEUE_PAGE) {
            return Err(RpcError::new(
                ErrorKind::Refused,
                format!(
                    "Could not read @{}'s messages. The queue page was full or malformed, so a message may still be waiting.",
                    registration.name
                ),
            ));
        }
        Ok(pending)
    }
}

mod aliases;
pub(crate) mod auto_activation;
use aliases::already_registered;
pub(crate) use aliases::{agent_push, is_listed, update_registered_title};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex as StdMutex;
    use std::thread;
    use std::time::Duration;

    /// A `Core` in a tempdir, with the config every agent test repeats.
    fn test_core() -> (Arc<Core>, tempfile::TempDir) {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let (core, _signals) = Core::new(config);
        (core, temp)
    }

    /// The smallest Relaycast that answers `serve` PATCHes: the first
    /// request is a 400 (an immediate, non-retryable failure), the rest
    /// are 200s, and every request body is recorded in `hits`.
    fn patch_stub(
        listener: TcpListener,
        serve: usize,
        hits: Arc<StdMutex<Vec<String>>>,
    ) -> thread::JoinHandle<()> {
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while hits.lock().unwrap().len() < serve && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // macOS inherits the listener's nonblocking flag on accept.
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 8192];
                        loop {
                            let Ok(count) = stream.read(&mut buffer) else {
                                break;
                            };
                            if count == 0 {
                                break;
                            }
                            request.extend_from_slice(&buffer[..count]);
                            let Some(headers_end) =
                                request.windows(4).position(|window| window == b"\r\n\r\n")
                            else {
                                continue;
                            };
                            let body = request.len() - headers_end - 4;
                            let wanted = String::from_utf8_lossy(&request[..headers_end])
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|value| value.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if body >= wanted {
                                break;
                            }
                        }
                        hits.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&request).into_owned());
                        let (status, body) = if hits.lock().unwrap().len() == 1 {
                            (
                                "400 Bad Request",
                                r#"{"ok":false,"error":{"code":"boom","message":"rejected"}}"#,
                            )
                        } else {
                            (
                                "200 OK",
                                r#"{"ok":true,"data":{"id":"a1","name":"mirror","type":"agent","status":"active","persona":null}}"#,
                            )
                        };
                        write!(
                            stream,
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        })
    }

    #[tokio::test]
    async fn removal_waits_for_an_in_flight_delivery_before_cleanup_starts() {
        let target_locks = Arc::new(KeyedLocks::default());
        let agent_locks = Arc::new(KeyedLocks::default());
        let in_flight = agent_locks.get("open-code").lock_owned().await;
        let waiting_targets = target_locks.clone();
        let waiting_agents = agent_locks.clone();
        let removal = tokio::spawn(async move {
            removal_guards(
                &waiting_targets,
                &waiting_agents,
                "opencode:ses_exact",
                "open-code",
            )
            .await
        });

        tokio::task::yield_now().await;
        assert!(
            !removal.is_finished(),
            "cleanup must not delete the remote identity during delivery"
        );
        drop(in_flight);
        let guards = tokio::time::timeout(Duration::from_secs(1), removal)
            .await
            .expect("cleanup should continue after delivery")
            .unwrap();
        drop(guards);
    }

    fn session(id: &str, directory: &str, kind: SessionKind) -> DiscoveredSession {
        DiscoveredSession {
            target: Target::new(kind, id),
            title: "Fix tests".into(),
            directory: Some(directory.into()),
            updated_at_ms: None,
            host: None,
            live: true,
            holder: None,
        }
    }

    const THREAD: &str = "01a0c221-6806-7210-af25-97e104b15049";

    // InjectableAgentsTests.testNormalize… and test_normalizes_and_rejects.
    #[test]
    fn names_are_normalized_and_bad_ones_rejected() {
        assert_eq!(
            normalize_name("  @Codex-API-3f2a ").as_deref(),
            Some("codex-api-3f2a")
        );
        assert_eq!(normalize_name("ab").as_deref(), Some("ab"));
        for bad in [
            "",
            "a",
            "Bad Name!",
            "-lead",
            "trail-",
            "two--dashes",
            "under_score",
            "émile",
            "sp ace",
            &"a".repeat(49),
        ] {
            assert_eq!(normalize_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn suggested_names_use_at_most_two_task_words() {
        for (title, expected) in [
            ("Plan support", "claude-cloud-plan-support"),
            (
                "Can you please plan support for teams?",
                "claude-cloud-plan-support",
            ),
            ("Fix the login bug", "claude-cloud-fix-login"),
            ("Review", "claude-cloud-review"),
            ("Hermes", "claude-cloud-hermes"),
            ("Pi session", "claude-cloud-pi-session"),
            (
                "Claude Code session diagnostics",
                "claude-cloud-claude-code",
            ),
            ("Plan plan support", "claude-cloud-plan-support"),
        ] {
            let mut task = session(THREAD, "/projects/cloud", SessionKind::ClaudeTerminal);
            task.title = title.into();
            assert_eq!(suggested_name(&task), expected);
            assert_eq!(normalize_name(expected).as_deref(), Some(expected));
        }
    }

    #[test]
    fn suggested_names_do_not_treat_placeholder_titles_as_tasks() {
        for title in ["cloud", THREAD, "Untitled thread", "New session", "!!!", ""] {
            let mut task = session(THREAD, "/projects/cloud", SessionKind::Codex);
            task.title = title.into();
            assert_eq!(suggested_name(&task), "codex-cloud-session");
        }
    }

    #[test]
    fn suggested_names_treat_discovery_fallback_titles_as_placeholders() {
        // LocalSessions::caller supplies these when the caller is known but
        // its provider has no discoverable session metadata yet.
        for (kind, title) in [
            (SessionKind::Codex, "Codex session"),
            (SessionKind::ClaudeTerminal, "Claude Code session"),
            (SessionKind::ClaudeCloud, "Claude Code session"),
            (SessionKind::Grok, "Grok session"),
            (SessionKind::GrokOpen, "Grok session"),
            (SessionKind::OpenCode, "OpenCode session"),
            (SessionKind::OpenCodeOpen, "OpenCode session"),
            (SessionKind::MuseOpen, "Muse session"),
            (SessionKind::Devin, "Devin session"),
            (SessionKind::CursorCli, "Cursor CLI session"),
            (SessionKind::Copilot, "Copilot chat"),
            (SessionKind::Antigravity, "Antigravity session"),
            (SessionKind::OpenClaw, "OpenClaw agent"),
            (SessionKind::Hermes, "Hermes"),
            (SessionKind::Pi, "Pi session"),
            (SessionKind::Omp, "Oh My Pi session"),
        ] {
            for directory in [None, Some("/projects/cloud".to_string())] {
                let project = if directory.is_some() {
                    "cloud"
                } else {
                    "session"
                };
                let mut task = session(THREAD, "/projects/cloud", kind);
                task.directory = directory;
                // Exercise the same case/spacing normalization as task titles.
                task.title = format!("  {}  ", title.to_uppercase());
                let expected = format!("{}-{project}-session", kind.source());
                assert_eq!(suggested_name(&task), expected, "{title}");
                assert_eq!(
                    suggested_name_numbered(&task, 2),
                    format!("{expected}-2"),
                    "{title}"
                );
            }
        }
    }

    #[test]
    fn suggested_names_fit_the_length_limit() {
        let long = session(
            THREAD,
            &format!("/x/{}", "very-long-project-name-".repeat(6)),
            SessionKind::Codex,
        );
        let suggested = suggested_name(&long);
        assert!(suggested.len() <= NAME_MAX);
        assert_eq!(normalize_name(&suggested), Some(suggested));
        let mut long_task = long.clone();
        long_task.target.kind = SessionKind::OpenCode;
        long_task.title = "extraordinarilylong enormouslylongword".into();
        for number in [1, 2, 10, 100] {
            let name = suggested_name_numbered(&long_task, number);
            assert!(name.len() <= NAME_MAX, "{name}");
            assert_eq!(normalize_name(&name), Some(name.clone()));
            assert!(name.contains("extraordinar-enormouslylo"), "{name}");
        }
        let untitled = DiscoveredSession {
            directory: None,
            title: "!!!".into(),
            ..session(THREAD, "/", SessionKind::Codex)
        };
        assert!(suggested_name(&untitled).starts_with("codex-session-"));
    }

    #[test]
    fn suggested_names_cover_new_harnesses_and_ignore_scratch_directories() {
        for (kind, prefix) in [
            (SessionKind::OpenClaw, "openclaw"),
            (SessionKind::Hermes, "hermes"),
            (SessionKind::Pi, "pi"),
            (SessionKind::Omp, "omp"),
        ] {
            let task = session(THREAD, "/projects/cloud", kind);
            assert_eq!(suggested_name(&task), format!("{prefix}-cloud-fix-tests"));
        }
        let mut scratch = session(THREAD,
            "/Users/me/Library/Application Support/Claude/scratch-workspaces/a/b/scratch-2026-10-16-55cdc4",
            SessionKind::ClaudeTerminal);
        scratch.title = "Ping".into();
        assert_eq!(suggested_name(&scratch), "claude-session-ping");
    }

    fn automatic_registration(name: &str, id: &str, registered_at: &str) -> Registration {
        Registration {
            owner_input_generation: None,
            name: name.into(),
            agent_id: format!("agent-{name}"),
            target: Target::new(SessionKind::Codex, id),
            title: name.into(),
            base_url: "https://cast.agentrelay.com".into(),
            registered_at: registered_at.into(),
            workspace_key: None,
            machine_prefix: None,
            added_by_session: Some(false),
            auto_activated: Some(true),
            missing_since: None,
            archived_at: None,
            webhook: None,
            reply_with_final_answer: None,
            integration_channel_id: None,
            integration_channel_name: None,
            integrations: None,
            route_binding: None,
            spawn: None,
            mcp: None,
            alias: None,
            retired_aliases: None,
            cleared: None,
            registered_target: None,
            gate: None,
            control_url: None,
        }
    }

    #[tokio::test]
    async fn droid_final_answer_setting_is_rejected_without_changing_the_registration() {
        let (core, _temp) = test_core();
        let mut registration = automatic_registration(
            "droid-worker",
            "11111111-2222-4333-8444-555555555555",
            "now",
        );
        registration.target.kind = SessionKind::Droid;
        core.store
            .update(|store| store.registrations.push(registration))
            .unwrap();
        assert!(core
            .set_reply_setting("droid-worker", Some(true))
            .await
            .is_err());
        assert_eq!(
            core.registration_named("droid-worker")
                .unwrap()
                .reply_with_final_answer,
            None
        );
        core.set_reply_setting("droid-worker", Some(false))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn registered_managed_target_is_not_answered_without_a_verified_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let (core, _signals) = Core::new(config);
        let target = Target::new(SessionKind::OpenCode, "ses_exact");
        let mut registration =
            automatic_registration("managed-existing", "ses_exact", "2026-10-01T12:00:00Z");
        registration.target = target.clone();
        core.store
            .update(|store| store.registrations.push(registration))
            .unwrap();

        let error = core.register_target(&target, None, None).await.unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::NotSignedIn);
    }

    /// An integration setting kept in memory: `installed` decides whether it
    /// defaults on, `refuse` makes every change fail.
    struct FakeIntegration {
        key: &'static str,
        installed: std::sync::atomic::AtomicBool,
        on: std::sync::atomic::AtomicBool,
        refuse: std::sync::atomic::AtomicBool,
        sets: std::sync::atomic::AtomicUsize,
    }

    impl FakeIntegration {
        fn new(key: &'static str, installed: bool) -> Arc<FakeIntegration> {
            Arc::new(FakeIntegration {
                key,
                installed: installed.into(),
                on: false.into(),
                refuse: false.into(),
                sets: 0.into(),
            })
        }
    }

    impl SettingsExtension for FakeIntegration {
        fn get(&self) -> Map<String, Value> {
            let mut settings = Map::new();
            settings.insert(self.key.into(), json!(self.on.load(Ordering::SeqCst)));
            settings
        }
        fn set(&self, key: &str, value: &Value) -> Option<Result<(), String>> {
            if key != self.key {
                return None;
            }
            if self.refuse.load(Ordering::SeqCst) {
                return Some(Err("not now".into()));
            }
            self.sets.fetch_add(1, Ordering::SeqCst);
            self.on.store(value.as_bool().unwrap(), Ordering::SeqCst);
            Some(Ok(()))
        }
        fn default_on(&self) -> Vec<&'static str> {
            if self.installed.load(Ordering::SeqCst) {
                vec![self.key]
            } else {
                Vec::new()
            }
        }
    }

    /// An extension that fails in `set` (a check `refuse` cannot make) after
    /// the store settings in the same batch were saved: the store's part is
    /// put back, so the batch changes nothing it was refused for.
    #[tokio::test]
    async fn an_extension_failing_after_the_store_write_puts_the_store_back() {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let failing = FakeIntegration::new("failing_tool", false);
        failing.refuse.store(true, Ordering::SeqCst);
        let plugins = crate::relay::daemon::Plugins {
            settings: vec![failing.clone()],
            ..crate::relay::daemon::Plugins::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        let general = crate::relay::store_settings::AUTO_JOIN_GENERAL;
        let before = core.settings();
        let saved = core.store.snapshot();
        let mut batch = Map::new();
        batch.insert(general.into(), json!(before[general] != json!(true)));
        batch.insert(
            "accept_spawns".into(),
            json!(before["accept_spawns"] != json!(true)),
        );
        batch.insert("spawn_max_agents".into(), json!(3));
        batch.insert("failing_tool".into(), json!(true));
        // `refuse` lets it through; `set` fails.
        assert!(failing.refuse("failing_tool", &json!(true)).is_none());
        let refused = core.set_settings(&batch).unwrap_err();
        assert_eq!(refused.message, "not now");
        let after = core.settings();
        for key in [general, "accept_spawns", "spawn_max_agents"] {
            assert_eq!(after[key], before[key], "{key} is put back");
        }
        core.store.read(|store| {
            assert_eq!(
                store.extras.auto_join_general,
                saved.extras.auto_join_general
            );
            assert_eq!(store.accept_spawns, saved.accept_spawns);
            assert_eq!(store.spawn_max_agents, saved.spawn_max_agents);
        });
        // Without the failing key the same store change is saved.
        batch.remove("failing_tool");
        let settings = core.set_settings(&batch).unwrap();
        assert_ne!(settings[general], before[general]);
        assert_eq!(settings["spawn_max_agents"], 3);
    }

    /// An extension that, while its `set` runs, lets another writer save
    /// `auto_join_general` (as `POST /setup/auto-activate` could), then
    /// fails.
    struct RacingTool {
        core: std::sync::Mutex<std::sync::Weak<Core>>,
        newer: bool,
    }

    impl SettingsExtension for RacingTool {
        fn get(&self) -> Map<String, Value> {
            let mut settings = Map::new();
            settings.insert("racing_tool".into(), json!(false));
            settings
        }
        fn set(&self, key: &str, _value: &Value) -> Option<Result<(), String>> {
            if key != "racing_tool" {
                return None;
            }
            let core = self.core.lock().unwrap().upgrade().unwrap();
            let newer = self.newer;
            core.store
                .update(|store| store.extras.auto_join_general = Some(newer))
                .unwrap();
            Some(Err("not now".into()))
        }
    }

    /// The rollback puts back only what the batch wrote: a key another
    /// writer saved since keeps that newer value, the rest go back.
    #[tokio::test]
    async fn the_rollback_keeps_a_newer_write_by_another_writer() {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let racing = Arc::new(RacingTool {
            core: std::sync::Mutex::new(std::sync::Weak::new()),
            // The batch turns #general on; the other writer turns it off.
            newer: false,
        });
        let plugins = crate::relay::daemon::Plugins {
            settings: vec![racing.clone()],
            ..crate::relay::daemon::Plugins::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        *racing.core.lock().unwrap() = Arc::downgrade(&core);
        let general = crate::relay::store_settings::AUTO_JOIN_GENERAL;
        let saved = core.store.snapshot();
        assert_ne!(saved.extras.auto_join_general, Some(true));
        let mut batch = Map::new();
        batch.insert(general.into(), json!(true));
        batch.insert("spawn_max_agents".into(), json!(3));
        batch.insert("racing_tool".into(), json!(true));
        assert!(core.set_settings(&batch).is_err());
        core.store.read(|store| {
            assert_eq!(
                store.extras.auto_join_general,
                Some(false),
                "the other writer's newer value is kept"
            );
            assert_eq!(
                store.spawn_max_agents, saved.spawn_max_agents,
                "the batch's own write is put back"
            );
        });
    }

    #[tokio::test]
    async fn trusted_relay_senders_are_set_as_a_list() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join(".openclaw");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("openclaw.json"), "{}").unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let openclaw = crate::relay::openclaw::OpenClawConfig::new(
            &std::collections::BTreeMap::new(),
            temp.path(),
            &temp.path().join("app-data"),
        );
        let plugins = crate::relay::daemon::Plugins {
            settings: vec![Arc::new(crate::relay::trusted::TrustedSettings::new(
                openclaw.trusted.clone(),
                || true,
            ))],
            ..crate::relay::daemon::Plugins::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        let mut change = Map::new();
        change.insert("trusted_relay_senders".into(), json!(["ada-lovelace"]));
        let settings = core.set_settings(&change).unwrap();
        assert_eq!(settings["trusted_relay_senders"], json!(["ada-lovelace"]));
        assert_eq!(openclaw.trusted.list(), ["ada-lovelace"]);
        // A boolean is not a list.
        change.insert("trusted_relay_senders".into(), json!(true));
        assert!(core.set_settings(&change).is_err());
        // A refused list refuses its whole batch before anything is saved:
        // the store setting beside it keeps its value, and so do the senders.
        let key = crate::relay::store_settings::AUTO_JOIN_GENERAL;
        let before = core.settings()[key].clone();
        let mut batch = Map::new();
        batch.insert(key.into(), json!(before != json!(true)));
        batch.insert("trusted_relay_senders".into(), json!([42]));
        let refused = core.set_settings(&batch).unwrap_err();
        assert!(
            refused.message.contains("trusted_relay_senders"),
            "{}",
            refused.message
        );
        assert_eq!(core.settings()[key], before);
        assert_eq!(openclaw.trusted.list(), ["ada-lovelace"]);
        // So does a read-only setting.
        batch.insert("trusted_relay_senders".into(), json!(["grace-hopper"]));
        batch.insert(crate::relay::trusted::MEMBERS_LIST.into(), json!([]));
        assert!(core.set_settings(&batch).is_err());
        assert_eq!(core.settings()[key], before);
        assert_eq!(openclaw.trusted.list(), ["ada-lovelace"]);
    }

    /// A core the relay CLI manages keeps integration defaults off, so a
    /// first sign-in's "connect detected tools" turns nothing on that
    /// `relay init` did not choose.
    #[tokio::test]
    async fn a_cli_managed_core_connects_no_detected_tools_at_sign_in() {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let codex = FakeIntegration::new("codex_stop_hook", true);
        let plugins = crate::relay::daemon::Plugins {
            settings: vec![codex.clone()],
            ..crate::relay::daemon::Plugins::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        *core.workspace.lock().unwrap() = Some(signed_in());
        core.integration_defaults.store(false, Ordering::SeqCst);

        // A CLI-managed core returns at once, starting no pass.
        core.connect_detected_tools_soon();
        assert!(!codex.on.load(Ordering::SeqCst));
        assert_eq!(
            core.store.read(|s| s.integration_defaults_applied.clone()),
            None
        );

        // The same sign-in in a core the app hosts does connect it, on a
        // blocking thread that may wait behind other tests.
        core.integration_defaults.store(true, Ordering::SeqCst);
        core.connect_detected_tools_soon();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !codex.on.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the default pass connects the tool");
    }

    /// An organization's lock decides a tool's setting: the default pass
    /// never turns on what the organization locked off, even when the lock
    /// needed no write because the setting was already off.
    #[tokio::test]
    async fn a_locked_integration_is_not_turned_on_by_default() {
        let temp = tempfile::tempdir().unwrap();
        let (core, claude) = core_with_claude(temp.path());
        let policy: crate::relay::settings_policy::SettingsPolicy =
            serde_json::from_value(json!({"locked": {"direct_delivery": false}})).unwrap();
        core.apply_settings_policy(Some(policy)).unwrap();
        assert_eq!(claude.sets.load(Ordering::SeqCst), 0);
        core.apply_integration_defaults();
        assert!(!claude.on.load(Ordering::SeqCst));
        assert!(!core
            .pending_integration_defaults()
            .contains(&"direct_delivery"));
        // Without the lock, the default pass connects it as before.
        core.apply_settings_policy(None).unwrap();
        core.apply_integration_defaults();
        assert!(claude.on.load(Ordering::SeqCst));
    }

    /// A default whose write fails is not recorded, so the next apply tries
    /// it again once the tool accepts it.
    #[tokio::test]
    async fn a_default_that_failed_is_tried_again() {
        let temp = tempfile::tempdir().unwrap();
        let (core, claude) = core_with_claude(temp.path());
        claude.refuse.store(true, Ordering::SeqCst);
        let policy: crate::relay::settings_policy::SettingsPolicy =
            serde_json::from_value(json!({"defaults": {"direct_delivery": true}})).unwrap();
        core.apply_settings_policy(Some(policy.clone())).unwrap();
        assert!(!claude.on.load(Ordering::SeqCst));
        claude.refuse.store(false, Ordering::SeqCst);
        core.apply_settings_policy(Some(policy)).unwrap();
        assert!(claude.on.load(Ordering::SeqCst));
    }

    /// A default dropped from the policy and added back later still sees
    /// the person's choice made in between.
    #[tokio::test]
    async fn a_default_added_back_keeps_the_persons_choice() {
        let temp = tempfile::tempdir().unwrap();
        let (core, _claude) = core_with_claude(temp.path());
        let with = |n: u64| -> crate::relay::settings_policy::SettingsPolicy {
            serde_json::from_value(json!({"defaults": {"spawn_max_agents": n}})).unwrap()
        };
        core.apply_settings_policy(Some(with(4))).unwrap();
        assert_eq!(core.settings()["spawn_max_agents"], 4);
        let mut chosen = Map::new();
        chosen.insert("spawn_max_agents".into(), json!(6));
        core.set_settings(&chosen).unwrap();
        core.apply_settings_policy(Some(
            crate::relay::settings_policy::SettingsPolicy::default(),
        ))
        .unwrap();
        core.apply_settings_policy(Some(with(2))).unwrap();
        assert_eq!(core.settings()["spawn_max_agents"], 6);
        // Lifted altogether and given again: the choice still stands.
        core.apply_settings_policy(None).unwrap();
        core.apply_settings_policy(Some(with(3))).unwrap();
        assert_eq!(core.settings()["spawn_max_agents"], 6);
    }

    #[tokio::test]
    async fn integrations_default_on_once_and_an_opt_out_stays_off() {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let grok = FakeIntegration::new("grok_leader", true);
        let later = FakeIntegration::new("opencode_plugin", false);
        let plugins = crate::relay::daemon::Plugins {
            settings: vec![grok.clone(), later.clone()],
            ..crate::relay::daemon::Plugins::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);

        // Before sign-in nothing is written, but the tool is named.
        core.apply_integration_defaults();
        assert!(!grok.on.load(Ordering::SeqCst));
        assert_eq!(core.settings()["detected_tools"], json!(["Grok"]));
        *core.workspace.lock().unwrap() = Some(signed_in());

        // An installed tool is turned on; one not installed is left alone.
        core.apply_integration_defaults();
        assert!(grok.on.load(Ordering::SeqCst));
        assert!(!later.on.load(Ordering::SeqCst));
        assert_eq!(
            core.store.read(|s| s.integration_defaults_applied.clone()),
            Some(vec!["grok_leader".to_string()])
        );

        // The person turns it off: no later pass turns it back on.
        let mut off = Map::new();
        off.insert("grok_leader".into(), json!(false));
        core.set_settings(&off).unwrap();
        core.apply_integration_defaults();
        assert!(!grok.on.load(Ordering::SeqCst));

        // A tool installed later gets its default on the next pass, but a
        // change that fails now is retried, not recorded as done.
        later.installed.store(true, Ordering::SeqCst);
        later.refuse.store(true, Ordering::SeqCst);
        core.apply_integration_defaults();
        assert!(!later.on.load(Ordering::SeqCst));
        later.refuse.store(false, Ordering::SeqCst);
        core.apply_integration_defaults();
        assert!(later.on.load(Ordering::SeqCst));
        assert_eq!(later.sets.load(Ordering::SeqCst), 1);

        // A change the person makes that fails is not kept as their choice,
        // so the default still applies once the tool can be written.
        let blocked = FakeIntegration::new("blocked_tool", true);
        let core_with_blocked = {
            let config = crate::relay::daemon::Config {
                paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core2.sock"))
                    .unwrap(),
                home: temp.path().into(),
                app_data_dir: temp.path().join("app-data-2"),
                env: std::collections::BTreeMap::new(),
                version: "0.0.0-test".into(),
                host_name: "Test Desk.local".into(),
                rediscover_every: Duration::from_secs(3600),
                push_timing: crate::relay::push::PushTiming::default(),
                delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
            };
            let plugins = crate::relay::daemon::Plugins {
                settings: vec![blocked.clone()],
                ..crate::relay::daemon::Plugins::default()
            };
            Core::with_plugins(config, plugins).0
        };
        *core_with_blocked.workspace.lock().unwrap() = Some(signed_in());
        blocked.refuse.store(true, Ordering::SeqCst);
        let mut off = Map::new();
        off.insert("blocked_tool".into(), json!(false));
        assert!(core_with_blocked.set_settings(&off).is_err());
        assert_eq!(
            core_with_blocked
                .store
                .read(|s| s.integration_defaults_applied.clone()),
            None
        );
        blocked.refuse.store(false, Ordering::SeqCst);
        core_with_blocked.apply_integration_defaults();
        assert!(blocked.on.load(Ordering::SeqCst));

        // A setting already on is recorded without being rewritten.
        let already = FakeIntegration::new("direct_delivery", true);
        already.on.store(true, Ordering::SeqCst);
        assert!(already.default_on().contains(&"direct_delivery"));
    }

    fn signed_in() -> crate::relay::workspace::Workspace {
        crate::relay::workspace::Workspace {
            key: Secret::new("rk_live_test"),
            base_url: "https://cast.test".into(),
            workspace_id: None,
            source: crate::relay::workspace::WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        }
    }

    #[tokio::test]
    async fn tools_stay_untouched_when_the_person_declines_at_sign_in() {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let claude = FakeIntegration::new("direct_delivery", true);
        let codex = FakeIntegration::new("codex_stop_hook", true);
        let plugins = crate::relay::daemon::Plugins {
            settings: vec![claude.clone(), codex.clone()],
            ..crate::relay::daemon::Plugins::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        let settings = core.settings();
        assert_eq!(settings["connect_detected_tools"], true);
        assert_eq!(settings["detected_tools"], json!(["Claude Code", "Codex"]));

        let mut decline = Map::new();
        decline.insert("connect_detected_tools".into(), json!(false));
        core.set_settings(&decline).unwrap();
        *core.workspace.lock().unwrap() = Some(signed_in());
        core.apply_integration_defaults();
        assert_eq!(claude.sets.load(Ordering::SeqCst), 0);
        assert_eq!(codex.sets.load(Ordering::SeqCst), 0);
        assert_eq!(core.settings()["connect_detected_tools"], false);

        // Turned back on, the next pass connects both and names none.
        let mut accept = Map::new();
        accept.insert("connect_detected_tools".into(), json!(true));
        core.set_settings(&accept).unwrap();
        core.apply_integration_defaults();
        assert!(claude.on.load(Ordering::SeqCst) && codex.on.load(Ordering::SeqCst));
        assert_eq!(core.settings()["detected_tools"], json!([]));
    }

    /// A core signed in with Claude Code installed and not yet connected.
    fn core_with_claude(dir: &std::path::Path) -> (Arc<Core>, Arc<FakeIntegration>) {
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(dir.join("core.sock")).unwrap(),
            home: dir.into(),
            app_data_dir: dir.join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let claude = FakeIntegration::new("direct_delivery", true);
        let plugins = crate::relay::daemon::Plugins {
            settings: vec![claude.clone()],
            ..crate::relay::daemon::Plugins::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        *core.workspace.lock().unwrap() = Some(signed_in());
        (core, claude)
    }

    // Greptile #630: a pass that started before an opt-out was saved, and
    // waits behind the save, reads the choice once it may write and connects
    // nothing.
    #[tokio::test]
    async fn a_default_pass_waiting_behind_an_opt_out_connects_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let (core, claude) = core_with_claude(temp.path());
        let saving = core.integration_settings.lock().unwrap();
        let pass = {
            let core = core.clone();
            thread::spawn(move || core.apply_integration_defaults())
        };
        // The pass is waiting for the lock when the opt-out lands.
        thread::sleep(Duration::from_millis(100));
        core.store
            .update(|store| store.extras.connect_detected_tools = Some(false))
            .unwrap();
        drop(saving);
        pass.join().unwrap();
        assert_eq!(claude.sets.load(Ordering::SeqCst), 0);
        assert!(!claude.on.load(Ordering::SeqCst));
    }

    // Greptile #630: the apps read the settings again once a pass connects
    // a tool, so Settings shows it on; a pass that changes nothing is quiet.
    #[tokio::test]
    async fn a_default_pass_that_connects_a_tool_publishes_a_settings_update() {
        use crate::relay::protocol::Topic;
        let temp = tempfile::tempdir().unwrap();
        let (core, claude) = core_with_claude(temp.path());
        let mut events = core.hub().subscribe();
        let mut settings_updates = move || {
            std::iter::from_fn(|| events.try_recv().ok())
                .filter(|event| event.topic == Topic::Invalidated)
                .filter(|event| event.data == json!({ "what": "settings" }))
                .count()
        };
        core.apply_integration_defaults();
        assert!(claude.on.load(Ordering::SeqCst));
        assert_eq!(settings_updates(), 1);
        core.apply_integration_defaults();
        assert_eq!(settings_updates(), 0, "nothing changed, nothing published");
    }

    #[tokio::test]
    async fn title_refresh_fences_a_discovery_snapshot_before_native_publication() {
        use crate::relay::contract::agents::SessionTitleSetParams;
        use crate::relay::sessions::SessionDirectory;
        use std::sync::{mpsc, Mutex};

        struct PausedDirectory {
            title: Mutex<String>,
            ready: mpsc::SyncSender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl SessionDirectory for PausedDirectory {
            fn sessions(&self) -> Vec<DiscoveredSession> {
                vec![DiscoveredSession {
                    target: Target::new(SessionKind::Codex, THREAD),
                    title: self.title.lock().unwrap().clone(),
                    directory: None,
                    updated_at_ms: None,
                    live: true,
                    host: None,
                    holder: None,
                }]
            }
            fn auto_activation_sessions(&self) -> Vec<DiscoveredSession> {
                self.ready.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                Vec::new()
            }
            fn set_title(&self, _: &str, _: &str, title: &str) -> Result<String, String> {
                *self.title.lock().unwrap() = title.to_owned();
                Ok(title.to_owned())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::channel();
        let directory = Arc::new(PausedDirectory {
            title: Mutex::new("Old title".into()),
            ready: ready_tx,
            release: Mutex::new(release_rx),
        });
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let plugins = crate::relay::daemon::Plugins {
            sessions: directory,
            ..Default::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        let mut registration = automatic_registration("manual", THREAD, "2026-10-01T12:00:00Z");
        registration.auto_activated = None;
        registration.title = "Old title".into();
        core.store
            .update(|store| store.registrations.push(registration))
            .unwrap();
        let polling = core.clone();
        let poll = tokio::spawn(async move { polling.activate_new_sessions().await });
        tokio::task::spawn_blocking(move || {
            ready_rx.recv_timeout(Duration::from_secs(10)).unwrap()
        })
        .await
        .unwrap();
        crate::relay::session_titles::set_native_title(
            &core,
            SessionTitleSetParams {
                source: "codex".into(),
                session_id: THREAD.into(),
                title: "New title".into(),
            },
        )
        .await
        .unwrap();
        release_tx.send(()).unwrap();
        assert!(poll.await.unwrap().is_empty());
        // No second discovery or daemon loop can repair an incorrect overwrite.
        assert_eq!(
            core.store.read(|s| s.registrations[0].title.clone()),
            "New title"
        );
    }

    #[tokio::test]
    async fn the_poll_marks_a_manual_registration_whose_session_is_not_live() {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let (core, _signals) = Core::new(config);
        let mut manual = automatic_registration("manual", THREAD, "2026-10-01T12:00:00Z");
        manual.auto_activated = None;
        core.store
            .update(|store| store.registrations.push(manual))
            .unwrap();
        // No session directory lists the thread: the registration is marked
        // absent, kept, and its mark is on disk.
        let failures = core.activate_new_sessions().await;
        assert!(failures.is_empty(), "{failures:?}");
        let marked = core
            .store
            .read(|s| s.registrations[0].missing_since.clone());
        assert!(marked.is_some());
        let on_disk =
            std::fs::read_to_string(temp.path().join("app-data/injectable-agents.json")).unwrap();
        assert!(on_disk.contains("missingSince"), "{on_disk}");
        assert_eq!(core.store.read(|s| s.registrations.len()), 1);
    }

    #[test]
    fn an_ended_session_is_marked_absent_and_only_an_automatic_one_leaves() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-01T12:10:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut automatic = automatic_registration("automatic", THREAD, "2026-10-01T12:00:00Z");
        let mut manual = automatic_registration(
            "manual",
            "01a0c221-6806-7210-af25-97e104b15050",
            "2026-10-01T12:00:00Z",
        );
        manual.auto_activated = None;
        let mut store = Store {
            registrations: vec![automatic.clone(), manual.clone()],
            ..Store::default()
        };
        let none = HashSet::new();
        // Both sessions are gone: both are marked, so neither is present;
        // neither leaves yet.
        assert!(reconcile_lifecycle(&mut store, &none, &none, now).is_empty());
        assert_eq!(
            store.registrations[0].missing_since.as_deref(),
            Some("2026-10-01T12:10:00Z")
        );
        assert_eq!(
            store.registrations[1].missing_since.as_deref(),
            Some("2026-10-01T12:10:00Z")
        );
        assert!(present_registration_names(&store).is_empty());

        // Gone for the grace period: the automatic one leaves; the manual
        // one keeps its name and queue, absent until its session runs.
        automatic.missing_since = Some("2026-10-01T12:04:59Z".into());
        manual.missing_since = Some("2026-10-01T12:04:59Z".into());
        store.registrations = vec![automatic.clone(), manual.clone()];
        assert_eq!(
            reconcile_lifecycle(&mut store, &none, &none, now),
            ["automatic"]
        );
        assert!(present_registration_names(&store).is_empty());

        // The manual session runs again: present at once. The automatic one
        // needs eligibility, not just liveness.
        let live = HashSet::from([automatic.target.clone(), manual.target.clone()]);
        assert_eq!(
            reconcile_lifecycle(&mut store, &none, &live, now),
            ["automatic"]
        );
        assert_eq!(present_registration_names(&store), ["manual"]);
        let eligible = HashSet::from([automatic.target.clone()]);
        store.registrations = vec![automatic.clone(), manual.clone()];
        assert!(reconcile_lifecycle(&mut store, &eligible, &live, now).is_empty());
        assert_eq!(present_registration_names(&store), ["automatic", "manual"]);
    }

    #[test]
    fn automatic_admission_is_paced_never_capped() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-01T12:10:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut store = Store {
            auto_activation_events: Some(vec![
                "2026-10-01T12:09:59Z".into(),
                "2026-10-01T12:09:58Z".into(),
                "2026-10-01T12:09:57Z".into(),
            ]),
            ..Store::default()
        };
        let (allowance, _) = auto_activation_allowance(&mut store, now);
        assert_eq!(allowance, 2);
        store.auto_activation_events = Some(vec!["2026-10-01T12:09:59Z".into(); 5]);
        let (allowance, wait) = auto_activation_allowance(&mut store, now);
        assert_eq!(allowance, 0);
        assert!(wait.contains("rate limit"));

        store.auto_activation_events = None;
        store.registrations = (0..40)
            .map(|i| {
                automatic_registration(&format!("a-{i}"), &format!("s-{i}"), "2026-09-30T12:00:00Z")
            })
            .collect();
        let (allowance, _) = auto_activation_allowance(&mut store, now);
        assert_eq!(allowance, AUTO_ACTIVATE_MAX_PER_WINDOW, "never capped");
    }

    // A write pause must hold every blocker mirror: no PATCH leaves, and
    // the journal stays dirty so the next pass republishes it.
    #[tokio::test]
    async fn a_write_pause_publishes_nothing_and_keeps_the_mirror_dirty() {
        let (core, _temp) = test_core();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut registration = automatic_registration("mirror", THREAD, "2026-10-01T12:00:00Z");
        registration.base_url = base;
        registration.workspace_key = Some(Secret::new("workspace-key"));
        let scope = core.relaycast_scope(&registration.base_url, &Secret::new("workspace-key"));
        core.store
            .update(|store| store.registrations.push(registration))
            .unwrap();
        let denied: relaycast::Result<()> = Err(relaycast::RelayError::Api {
            code: "workspace_busy".into(),
            message: "busy".into(),
            status: 503,
            request_id: None,
            attempts: 1,
            retry_after_ms: Some(30_000),
            details: None,
        });
        core.observe_relaycast_write_result(&scope, &denied);
        assert!(!core.relaycast_write_allowed(&scope));

        let mut published = None;
        let mut failures = Vec::new();
        let blocked = BTreeMap::from([("codex:thread".to_string(), "limited".to_string())]);
        core.record_activation_outcomes(
            &[],
            &blocked,
            "2026-10-01T12:00:00Z",
            &mut failures,
            &mut published,
        )
        .await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(listener.accept().is_err(), "a paused write still went out");
        assert!(published.is_none(), "a paused publish must stay dirty");
        let journal = core.store.read(|s| s.auto_activation_failures.clone());
        assert_eq!(
            journal.unwrap()["codex:thread"].message,
            "limited",
            "the local journal still records the blocker"
        );
    }

    // A failed publish is retried on the next pass even when the journal
    // did not change, and a journal cleared by registration is mirrored
    // as an empty `blocked_sessions` rather than left stale remotely.
    #[tokio::test]
    async fn a_failed_mirror_retries_and_a_cleared_journal_reaches_the_roster() {
        let (core, _temp) = test_core();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(StdMutex::new(Vec::new()));
        let server = patch_stub(listener, 3, hits.clone());
        let mut registration = automatic_registration("mirror", THREAD, "2026-10-01T12:00:00Z");
        registration.base_url = base;
        registration.workspace_key = Some(Secret::new("workspace-key"));
        core.store
            .update(|store| store.registrations.push(registration))
            .unwrap();

        let mut published = None;
        let now = "2026-10-01T12:00:00Z";
        let blocked = BTreeMap::from([("codex:thread".to_string(), "limited".to_string())]);
        let mut failures = Vec::new();

        // First PATCH is rejected: the mirror stays dirty even though the
        // local journal recorded the blocker.
        core.record_activation_outcomes(&[], &blocked, now, &mut failures, &mut published)
            .await;
        assert!(published.is_none(), "a failed publish must stay dirty");
        assert_eq!(hits.lock().unwrap().len(), 1);

        // Same journal, next pass: the dirty mirror republishes anyway and
        // this time Relaycast takes it.
        core.record_activation_outcomes(&[], &blocked, now, &mut failures, &mut published)
            .await;
        assert_eq!(hits.lock().unwrap().len(), 2);
        assert!(published.is_some(), "a clean publish is remembered");

        // Nothing changed: no third PATCH.
        core.record_activation_outcomes(&[], &blocked, now, &mut failures, &mut published)
            .await;
        assert_eq!(hits.lock().unwrap().len(), 2, "a clean mirror stays quiet");

        // The session registered between passes: the local journal is
        // cleared and the roster hears `blocked_sessions: []`, not nothing.
        core.record_activation_outcomes(
            &["codex:thread".to_string()],
            &BTreeMap::new(),
            now,
            &mut failures,
            &mut published,
        )
        .await;
        let hits = hits.lock().unwrap();
        assert_eq!(
            hits.len(),
            3,
            "the cleared journal must be published: {failures:?}"
        );
        assert!(hits[0].contains("codex:thread"), "{}", hits[0]);
        assert!(hits[2].contains("\"blocked_sessions\":[]"), "{}", hits[2]);
        drop(hits);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn show_relay_messages_is_off_until_turned_on_and_is_kept() {
        use crate::relay::store_settings::SHOW_RELAY_MESSAGES;
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let (core, _signals) = Core::with_plugins(config, crate::relay::daemon::Plugins::default());
        // Delivery's flag is process-wide and every core sets it, so this
        // reads the store; `store_settings` tests the flag under its lock.
        use crate::relay::store::Store;
        assert_eq!(core.settings()[SHOW_RELAY_MESSAGES], json!(false));
        assert!(core.store.read(Store::hides_relay_messages));
        let mut on = Map::new();
        on.insert(SHOW_RELAY_MESSAGES.into(), json!(true));
        let settings = core.set_settings(&on).unwrap();
        assert_eq!(settings[SHOW_RELAY_MESSAGES], json!(true));
        assert_eq!(core.store.read(|s| s.show_relay_messages), Some(true));
        assert!(!core.store.read(Store::hides_relay_messages));
        // Other store settings are untouched by it.
        assert_eq!(settings["allow_self_registration"], json!(true));
        let mut off = Map::new();
        off.insert(SHOW_RELAY_MESSAGES.into(), json!(false));
        core.set_settings(&off).unwrap();
        assert!(core.store.read(Store::hides_relay_messages), "hidden again");
    }

    #[tokio::test]
    async fn released_aliases_retire_only_their_native_pins_and_free_capacity() {
        use crate::relay::delivery::policy::Delivery;
        use crate::relay::owner_input::Intent;
        use crate::relay::store::{RetiredAlias, REMEMBERED_DELIVERIES};

        for expired in [true, false] {
            let (core, _temp) = test_core();
            let mut registration = automatic_registration("worker", THREAD, "now");
            registration.base_url = "http://127.0.0.1:1".into();
            registration.workspace_key = Some(Secret::new("saved-workspace-key"));
            let alias = |name: &str| AgentAlias {
                owner_input_generation: None,
                name: name.into(),
                agent_id: format!("id-{name}"),
                token: Secret::new(format!("token-{name}")),
                registered_at: chrono::Utc::now().to_rfc3339(),
                gate: None,
            };
            let gone = alias("gone");
            let current = alias("current");
            let forwarding = alias("forwarding");
            registration.alias = Some(current.clone());
            registration.retired_aliases = Some(vec![
                RetiredAlias {
                    alias: gone.clone(),
                    retired_at: (chrono::Utc::now() - chrono::Duration::hours(25)).to_rfc3339(),
                },
                RetiredAlias {
                    alias: forwarding.clone(),
                    retired_at: chrono::Utc::now().to_rfc3339(),
                },
            ]);
            let pin = |id: usize, recipient: &str| Intent {
                terminal: None,
                owner_input_generation: None,
                delivery_id: format!("d-{id}"),
                recipient_id: recipient.into(),
                base_url: registration.base_url.clone(),
                target: registration.target.clone(),
                message_id: format!("m-{id}"),
                sender_id: Some("owner".into()),
            };
            let mut pins: Vec<_> = (0..REMEMBERED_DELIVERIES - 4)
                .map(|i| pin(i, &gone.agent_id))
                .collect();
            let mut kept = vec![
                pin(REMEMBERED_DELIVERIES, &registration.agent_id),
                pin(REMEMBERED_DELIVERIES + 1, &current.agent_id),
                pin(REMEMBERED_DELIVERIES + 2, &forwarding.agent_id),
                pin(REMEMBERED_DELIVERIES + 3, &gone.agent_id),
            ];
            kept[3].base_url = "https://other-workspace.example".into();
            pins.extend(kept.clone());
            core.store
                .update(|store| {
                    assert!(store.add(registration.clone(), Secret::new("canonical-token")));
                    store.owner_input_intents = Some(pins);
                })
                .unwrap();
            let delivery = Delivery {
                id: "new-after-release".into(),
                message_id: "m-new-after-release".into(),
                sender_id: Some("owner".into()),
                ..Default::default()
            };
            assert!(
                !core.pin_native_input(&registration, &delivery),
                "journal starts full"
            );
            let before = core.store.snapshot();
            let (stale_writer, _) = Core::new(core.config.clone());
            if expired {
                core.retry_name_markers().await;
            } else {
                core.forget_removed_alias(&registration.name, &gone.name);
            }
            let retired = core.store.snapshot();
            assert_eq!(retired.owner_input_intents.as_ref().unwrap(), &kept);
            assert!(retired.credential_for_agent_id(&gone.agent_id).is_none());
            for (ours, theirs) in [(&before, &retired), (&retired, &before)] {
                assert_eq!(
                    Store::merged(&before, ours, theirs).owner_input_intents,
                    Some(kept.clone())
                );
            }
            // An actual stale process saves after alias release, then a new
            // process reloads. Neither may resurrect the abandoned pins.
            stale_writer
                .store
                .remember(|store| {
                    store.pending_name_markers = Some(vec!["unrelated-dirty-marker".into()])
                })
                .unwrap();
            let (restarted, _) = Core::new(core.config.clone());
            assert_eq!(
                restarted.store.read(|s| s.owner_input_intents.clone()),
                Some(kept)
            );
            assert!(
                restarted.pin_native_input(&registration, &delivery),
                "alias release frees native admission capacity"
            );
            if expired {
                assert!(retired
                    .pending_cleanups
                    .iter()
                    .flatten()
                    .any(|cleanup| cleanup.name == gone.name));
            }
        }
    }

    /// Signed in as `owner` of the Cloud workspace `cloud-workspace`.
    struct BoundOwner;
    impl crate::relay::cloud_session::CloudAccess for BoundOwner {
        fn account(&self) -> Option<crate::relay::cloud_session::CloudAccount> {
            Some(crate::relay::cloud_session::CloudAccount {
                site_url: "https://agentrelay.example".into(),
                workspace_id: "cloud-workspace".into(),
                user_id: Some("owner".into()),
            })
        }
        fn agent_owner(&self) -> Option<AgentOwner> {
            Some(AgentOwner {
                user_id: "owner".into(),
                workspace_id: Some("cloud-workspace".into()),
            })
        }
        fn request(
            &self,
            _: &'static str,
            _: String,
            _: Option<Value>,
        ) -> futures_util::future::BoxFuture<
            '_,
            Result<Value, crate::relay::cloud_session::CloudError>,
        > {
            Box::pin(async { Ok(Value::Null) })
        }
    }

    /// The signed-in owner counts for a Desktop registration only through the
    /// saved Cloud binding of the very workspace it goes to: the same
    /// Relaycast workspace, gate and (for a workspace-key install) key.
    #[test]
    fn a_desktop_owner_counts_only_for_the_workspace_its_binding_names() {
        let temp = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock"))
                .unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: std::collections::BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let plugins = crate::relay::daemon::Plugins {
            cloud: Arc::new(BoundOwner),
            ..crate::relay::daemon::Plugins::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        let workspace = crate::relay::workspace::Workspace {
            key: Secret::new("rk_live_here"),
            base_url: "https://cast.test".into(),
            workspace_id: Some("rw_here".into()),
            source: crate::relay::workspace::WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        };
        let binding = crate::relay::store::CloudWorkspace {
            key: Secret::new("rk_live_here"),
            base_url: "https://cast.test".into(),
            workspace_id: Some("rw_here".into()),
            account_workspace_id: Some("cloud-workspace".into()),
            ..Default::default()
        };
        let owner = |saved: crate::relay::store::CloudWorkspace,
                     workspace: &crate::relay::workspace::Workspace| {
            core.store
                .update(|store| store.cloud = Some(saved))
                .unwrap();
            core.desktop_registration_owner(workspace)
                .map_err(|error| error.data.kind)
        };
        let bound = Some(AgentOwner {
            user_id: "owner".into(),
            workspace_id: Some("cloud-workspace".into()),
        });

        assert_eq!(owner(binding.clone(), &workspace), Ok(bound.clone()));
        let unbound = crate::relay::store::CloudWorkspace {
            account_workspace_id: None,
            ..binding.clone()
        };
        assert_eq!(owner(unbound, &workspace), Err(ErrorKind::NotSignedIn));
        let another_workspace = crate::relay::store::CloudWorkspace {
            workspace_id: Some("rw_elsewhere".into()),
            ..binding.clone()
        };
        assert_eq!(
            owner(another_workspace, &workspace),
            Err(ErrorKind::NotSignedIn)
        );
        let another_key = crate::relay::store::CloudWorkspace {
            key: Secret::new("rk_live_elsewhere"),
            ..binding.clone()
        };
        assert_eq!(
            owner(another_key.clone(), &workspace),
            Err(ErrorKind::NotSignedIn)
        );
        let with_gate = crate::relay::store::CloudWorkspace {
            gate_url: Some("https://gate.test".into()),
            ..binding.clone()
        };
        assert_eq!(
            owner(with_gate.clone(), &workspace),
            Err(ErrorKind::NotSignedIn)
        );

        // A gate-only install enrols with its device token, so a leftover
        // key in its binding does not matter; the gate itself must match.
        let gate_only = crate::relay::workspace::Workspace {
            gate_url: crate::relay::workspace::validated_base_url("https://gate.test"),
            ..workspace.clone()
        };
        assert_eq!(
            owner(
                crate::relay::store::CloudWorkspace {
                    key: Secret::new("rk_live_elsewhere"),
                    ..with_gate.clone()
                },
                &gate_only
            ),
            Ok(bound)
        );
        assert_eq!(
            owner(binding.clone(), &gate_only),
            Err(ErrorKind::NotSignedIn)
        );

        // No saved binding at all: sign-in has not finished.
        core.store.update(|store| store.cloud = None).unwrap();
        assert_eq!(
            core.desktop_registration_owner(&workspace)
                .map_err(|error| error.data.kind),
            Err(ErrorKind::NotSignedIn)
        );
    }
}
