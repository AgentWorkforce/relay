//! The agent store, `injectable-agents.json` in the app data directory: one
//! format on macOS and Linux.
//!
//! It holds every registration and its agent token, so it is written 0600
//! and only by swapping a fully written temporary file into place. Every
//! writer (this daemon, and until the thin clients land the apps themselves)
//! keeps the whole store in memory and writes it back whole, so a save takes
//! an exclusive `flock` on `injectable-agents.json.lock`, reads the file,
//! folds this process's changes onto whatever another process wrote since
//! (`Store::merged`), and writes the result. A file that exists but does not
//! decode is moved aside as `injectable-agents.json.unreadable-<time>`, never
//! replaced; one that cannot be read at all blocks every save.
//!
//! ```json
//! {
//!   "registrations": [{"name": "codex-api-3f2a", "agentID": "a_1",
//!     "target": {"kind": "codex", "id": "01a0…"}, "title": "Fix tests",
//!     "baseURL": "https://cast.agentrelay.com", "registeredAt": "2026-09-30T10:00:00Z",
//!     "workspaceKey": "rk_live_…", "machinePrefix": "desk", "addedBySession": false,
//!     "webhook": {"id", "url", "token", "channelName", "channelID"},
//!     "replyWithFinalAnswer": true, "integrationChannelID": "…", "integrationChannelName": "…",
//!     "integrations": [{"id", "provider", "resource", "workspaceID", "pathGlob", …}],
//!     "alias": {"name", "agentID", "token", "registeredAt"}}],
//!   "tokens": {"codex-api-3f2a": "at_live_…"},
//!   "cloud": {"key", "baseURL", "workspaceID", "accountWorkspaceID", "name", "relayfileWorkspaceID"},
//!   "cloudSession": {"accessToken", "accessTokenExpiresAt", "refreshToken", "refreshTokenExpiresAt", "siteURL"},
//!   "allowSelfRegistration": true, "autoActivate": false, "agentLedDefaultsApplied": true,
//!   "spawnRecentFolders": ["/Users/person/code/relay"],
//!   "pendingCleanups": [{"kind": "agent", "name", "baseURL", "workspaceKey"}],
//!   "testSenders": {"<key ref>": {"name", "token"}},
//!   "replies": [{"agentID", "messageID", "destination": {"thread": {"_0": "m_1"}}, "claimed", …}],
//!   "replyRoutes": [{"agentID", "messageID"}],
//!   "injectedDeliveryIDs": ["del_…"],
//!   "inDoubtDeliveryIDs": ["del_…"]
//! }
//! ```
//!
//! This is the macOS app's format plus `inDoubtDeliveryIDs`; the macOS app
//! still decodes it. Stores written by the Linux app (a top-level
//! `workspaceID`/`workspaceName`/`relayfileWorkspaceID` for the signed-in
//! account, and webhooks, integrations and reply parents keyed by session)
//! and by macOS 2026.09.5 (`workspaceKeySource`) are migrated when read, and
//! written back once in this format.

pub use crate::relay::owner_input::Intent as OwnerInputIntent;
use crate::relay::workspace::Secret;
#[cfg(test)]
use crate::relay::workspace::DEFAULT_BASE_URL;
use date_fields::{optional_timestamps, timestamp};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
#[cfg(test)]
use std::{
    fs,
    path::{Path, PathBuf},
};

mod activation_failures;
mod aliases;
mod archives;
mod cloud_types;
mod date_fields;
mod decode;
mod deliveries;
mod file;
pub mod ingress_records;
mod integration;
mod merge;
mod merge_helpers;
mod registration;
mod registry;
mod replies;
mod retired_threads;
mod session_kind;
pub mod session_refresh;
mod socket_claims;
pub use socket_claims::{HeldSocketClaims, OwnSocketClaim};
mod settings_extras;
pub mod spawn;

pub use activation_failures::{ActivationFailure, PublishedJournal, AUTO_ACTIVATION_FAILURES_KEPT};
pub use aliases::{AgentAlias, RetiredAlias};
pub use cloud_types::{
    ArchivedSession, CleanupKind, CloudSession, CloudWorkspace, DesktopIdentityClear,
    PendingCleanup, TestSender,
};
pub use decode::Decoded;
pub use deliveries::{PendingKeyMigration, PendingNativeSettlement, PendingRefusal};
use file::{blocking, Contents, HandleState};
pub use file::{StoreError, StoreFile, StoreHandle};
pub use integration::Integration;
pub use registration::{
    is_claude_session_id, is_uuid, GateEnrolment, GateRecovery, LaunchGate, LaunchGates,
    Registration, Target, Webhook,
};
pub use replies::{Destination, Payload, Reply, ReplyBinding, ReplyRoute};
pub use retired_threads::{RETIRED_KEEP_MS, RETIRED_SETTLE_MS};
pub use session_kind::SessionKind;
pub use settings_extras::SettingsExtras;
pub use spawn::{AgentRef, SessionRef, SpawnOrchestrator, SpawnOrigin, SpawnOwner, SpawnRequester};

/// Delivery ids remembered as handled. A redelivered message is already
/// stopped by these; the bound only keeps the file small.
pub const REMEMBERED_DELIVERIES: usize = 1_000;
// Relaycast delivery IDs never use this local, versioned marker namespace.
// Legacy store writers retain the established injectedDeliveryIDs strings.
const REFUSED_DELIVERY_MARKER: &str = "local-refusal:v1:";
const PENDING_REFUSAL_MARKER: &str = "local-pending-refusal:v1:";
const SETTLED_REFUSAL_MARKER: &str = "local-settled-refusal:v1:";

/// How many archived agents the store keeps a record of.
pub const ARCHIVED_SESSIONS_KEPT: usize = 50;
/// Sent reply records and reply routes kept per store.
pub const REMEMBERED_REPLIES: usize = 500;

/// Everything the core remembers about this computer's agents.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub registrations: Vec<Registration>,
    /// Forward-only, local binding of an immutable Relaycast agent id to the
    /// signed-in person present when this desktop registered it, or, for a
    /// spawned agent, the person its spawn node was claimed for once the
    /// agent's record names them (`spawn::credit`). A person without a
    /// Cloud workspace can still be the registration's owner for aliases.
    /// Registrations created without known ownership have no entry.
    #[serde(
        rename = "agentOwners",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub agent_owners: BTreeMap<String, crate::relay::cloud_session::AgentOwner>,
    /// Agent tokens by agent name.
    #[serde(default)]
    pub tokens: BTreeMap<String, Secret>,
    /// Missing means true: self-registration is opt-out.
    #[serde(
        rename = "allowSelfRegistration",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub allow_self_registration: Option<bool>,
    /// Missing means true: live-session activation is opt-out.
    #[serde(
        rename = "autoActivate",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_activate: Option<bool>,
    /// Experimental owner-initiated Claude continuation from mobile. Off by default.
    #[serde(
        rename = "mobileClaudeHandoff",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub mobile_claude_handoff: Option<bool>,
    /// Separate opt-in: Claude-only consent never enables another provider.
    #[serde(
        rename = "mobileNativeContinuation",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub mobile_native_continuation: Option<bool>,
    /// Missing means false: relay messages are hidden from agent chats, the
    /// agent reading each one from its hidden history.
    #[serde(
        rename = "showRelayMessages",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub show_relay_messages: Option<bool>,
    /// Missing means true: Agent Relay may start agents here unless the
    /// person turned it off.
    #[serde(rename = "acceptSpawns")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_spawns: Option<bool>,
    /// Missing means true: spawned Codex runs without its sandbox.
    #[serde(rename = "spawnFullAccessCodex")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_full_access_codex: Option<bool>,
    /// Missing means true: spawned Claude skips permission prompts.
    #[serde(rename = "spawnFullAccessClaude")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_full_access_claude: Option<bool>,
    /// Missing means false: only the node's owner may spawn here, not
    /// workspace owners and admins too.
    #[serde(rename = "spawnAllowTeammates")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_allow_teammates: Option<bool>,
    /// The name chosen for this computer's spawn node; missing means the
    /// computer's own (`<machine prefix>-desktop`).
    #[serde(
        rename = "spawnNodeName",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_node_name: Option<String>,
    /// The most spawned agents this computer runs at once; missing means
    /// no limit, as does 0. Older untouched settings were absent (default 12);
    /// explicit values, including 12, remain the person's chosen cap.
    #[serde(
        rename = "spawnMaxAgents",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_max_agents: Option<u32>,
    /// How spawned Codex is paid for (`subscription`, `api`); missing means
    /// not stated. Advertised, never checked.
    #[serde(
        rename = "spawnBillingCodex",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_billing_codex: Option<String>,
    /// How spawned Claude is paid for, as `spawn_billing_codex`.
    #[serde(
        rename = "spawnBillingClaude",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_billing_claude: Option<String>,
    /// Owner/name keys of the repositories spawned agents may be asked to
    /// work in, advertised as the node's `repo_keys`; missing means none.
    #[serde(
        rename = "spawnRepositories",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_repositories: Option<Vec<String>>,
    /// Successfully resolved spawn working folders, newest first. Kept
    /// locally after release; capability publication is separately gated by
    /// `spawnAllowTeammates` and filters folders that no longer exist.
    #[serde(
        rename = "spawnRecentFolders",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub spawn_recent_folders: Vec<String>,
    /// The spawn settings of harnesses other than Codex and Claude, by id
    /// (`spawn`).
    #[serde(rename = "spawnHarnesses")]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spawn_harnesses: BTreeMap<String, spawn::HarnessSpawnSettings>,
    /// Durable admission attempts inside the rate-limit window. Attempts,
    /// not just successes, are recorded so Relaycast failures cannot create
    /// a retry storm.
    #[serde(
        rename = "autoActivationEvents",
        default,
        deserialize_with = "optional_timestamps",
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_activation_events: Option<Vec<String>>,
    /// The last thing keeping each session off the relay, by `target.key()`:
    /// a failed registration attempt, or the write pause or rate window that
    /// kept the pass from attempting it at all. Diagnostics only — cleared
    /// when the session registers, kept for sessions that left while
    /// blocked, and bounded at [`AUTO_ACTIVATION_FAILURES_KEPT`]. `None` is
    /// a writer that never journaled; `Some(empty)` is a real clear a
    /// merge must propagate, like `pendingRefusalSettlements`.
    #[serde(
        rename = "autoActivationFailures",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_activation_failures: Option<BTreeMap<String, ActivationFailure>>,
    #[serde(
        rename = "agentLedDefaultsApplied",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_led_defaults_applied: Option<bool>,
    /// The integration settings (`direct_delivery`, `grok_leader`, ...) this
    /// computer has already turned on by default, or the person has set: each
    /// is turned on at most once, so turning one off stays off.
    #[serde(
        rename = "integrationDefaultsApplied",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub integration_defaults_applied: Option<Vec<String>>,
    #[serde(flatten)]
    pub extras: SettingsExtras,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudWorkspace>,
    #[serde(
        rename = "cloudSession",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cloud_session: Option<CloudSession>,
    /// Stable, non-secret installation id. Cloud reconciles only identity
    /// rows from this desktop, never another computer owned by the person.
    #[serde(
        rename = "desktopSyncSourceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub desktop_sync_source_id: Option<String>,
    #[serde(
        rename = "desktopIdentityClearsPending",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub desktop_identity_clears_pending: Option<Vec<DesktopIdentityClear>>,
    #[serde(
        rename = "pendingCleanups",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_cleanups: Option<Vec<PendingCleanup>>,
    /// The recovery proof made for each name this computer enrolled at a
    /// relaygate, kept after the agent is removed: relaygate reserves a
    /// deleted name for its owner with the same proof, and a register whose
    /// answer was lost has already bound it. Written before the register is
    /// sent. Absent for every workspace-key install.
    #[serde(
        rename = "gateRecoveries",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub gate_recoveries: Option<Vec<GateRecovery>>,
    /// Rotations whose saved-copy rewrite is still owed, each recorded
    /// before the replacement key's verification so a failed check does not
    /// drop it. A list, not a slot: A→B followed by B→C owes A's copies the
    /// rewrite just as much as B's, so a newer record must never overwrite
    /// an unfinished one.
    #[serde(
        rename = "pendingKeyMigrations",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_key_migrations: Option<Vec<PendingKeyMigration>>,
    /// The single-slot encoding builds before this list wrote; folded into
    /// `pending_key_migrations` on decode and never serialized.
    #[serde(rename = "pendingKeyMigration", default, skip_serializing)]
    pub(crate) pending_key_migration_legacy: Option<PendingKeyMigration>,
    /// Registrations whose `renamed_to` marker Relaycast has not confirmed.
    #[serde(rename = "pendingNameMarkers", default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_name_markers: Option<Vec<String>>,
    /// Agents that left because their session was archived, newest first,
    /// at most [`ARCHIVED_SESSIONS_KEPT`].
    #[serde(
        rename = "archivedSessions",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub archived_sessions: Option<Vec<ArchivedSession>>,
    /// Complete classification identities; the rich recent-agent list stays bounded.
    #[serde(
        rename = "archivedSessionKeys",
        default,
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub archived_session_keys: std::sync::Arc<BTreeSet<String>>,
    #[serde(
        rename = "testSenders",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub test_senders: Option<BTreeMap<String, TestSender>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies: Option<Vec<Reply>>,
    #[serde(
        rename = "replyRoutes",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reply_routes: Option<Vec<ReplyRoute>>,
    /// Put into a session: never injected again; a redelivery is acked.
    #[serde(rename = "injectedDeliveryIDs", default)]
    pub injected_delivery_ids: Vec<String>,
    /// Possibly put into a session: never injected again, and reported
    /// failed (never acked) on redelivery, since an ack records arrival.
    /// Bounded apart from `injectedDeliveryIDs`, so later traffic cannot
    /// evict one into a resend. Each is in `injectedDeliveryIDs` too: the
    /// macOS app does not keep this list and drops it when it saves.
    #[serde(rename = "inDoubtDeliveryIDs", default)]
    pub in_doubt_delivery_ids: Vec<String>,
    /// Explicitly refused: never offer the delivery to the session again;
    /// redelivery retries only its non-retryable failure settlement. Confirmation
    /// markers follow their IDs in this established field: current writers keep
    /// 1,000 real refusals (at most 2,000 strings). Older writers retain only
    /// 1,000 strings, potentially shortening confirmed history to 500 refusals.
    #[serde(
        rename = "refusedDeliveryIDs",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub refused_delivery_ids: Vec<String>,
    /// None is a legacy writer omitting the journal. An explicit journal can
    /// coexist with unjournaled legacy refusals; confirmation is per delivery.
    /// Keep credentials until settlement.
    #[serde(
        rename = "pendingRefusalSettlements",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_refusal_settlements: Option<Vec<PendingRefusal>>,
    /// None means an older store writer omitted the journal.
    #[serde(
        rename = "pendingNativeSettlements",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_native_settlements: Option<Vec<PendingNativeSettlement>>,
    /// Native selection is not authority and cannot be downgraded on retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_input_intents: Option<Vec<OwnerInputIntent>>,
    /// Monotone retirement keys: stale writers cannot resurrect native pins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_owner_inputs: Option<BTreeSet<String>>,
    /// Explicit helper-read bindings and their durable consumption outbox.
    /// An omitted journal cannot create consumption evidence for old deliveries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_reads: Option<Vec<crate::relay::native_consumption::NativeRead>>,
    /// Monotone, compact recipient/session retirement keys. Kept separately
    /// so stale writers cannot resurrect retired outbox rows or consume cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_native_reads: Option<BTreeSet<String>>,
    /// Codex threads explicitly taken off the relay (lowercase thread id to
    /// retirement time in ms): automatic activation leaves them off until
    /// they show new activity (`store::retired_threads`).
    #[serde(
        rename = "retiredCodexThreads",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub retired_codex_threads: BTreeMap<String, i64>,
    /// Append-only host observations. Merge preserves history present in any snapshot.
    /// An offline rewrite that removes this field can erase history; an absent
    /// journal cannot authorize acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_records: Option<ingress_records::IngressRecords>,
    /// The organization's workspace policy for this computer's settings,
    /// as the account last gave it, and the defaults it already applied
    /// (`relay::settings_policy`). Kept so a locked setting stays locked
    /// across a restart before the account reads the policy again.
    #[serde(
        rename = "organizationPolicy",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub organization_policy: Option<crate::relay::settings_policy::Stored>,
    /// `auto_join_repositories`: the repositories whose sessions join the
    /// relay by themselves (`relay::repositories`).
    #[serde(
        rename = "autoJoinRepositories",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_join_repositories: Option<Vec<String>>,
    /// The repository (`owner/name`) each agent's registration names, by
    /// Relaycast agent id: its session's, when `auto_join_repositories`
    /// named it at registration.
    #[serde(
        rename = "agentRepositories",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub agent_repositories: BTreeMap<String, String>,
    /// The relaygate registrations of launched agents, by agent name: made
    /// with each launch's one-time credential, kept in memory alone and
    /// never saved.
    #[serde(skip)]
    pub launch_gates: LaunchGates,
    /// The automatic answers sends in flight claimed, kept in memory alone.
    #[serde(skip)]
    pub held_socket_claims: HeldSocketClaims,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field(
                "registrations",
                &self
                    .registrations
                    .iter()
                    .map(|r| &r.name)
                    .collect::<Vec<_>>(),
            )
            .field("tokens", &self.tokens.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Independent windows: 1,000 ordinary injections and 1,000 refusals
    /// (up to three compatibility entries each), plus every unsettled refusal.
    pub(super) fn trim_injected_history(&mut self) {
        self.trim_refusal_history();
        let settled = self.settled_refusal_ids();
        if let Some(pending) = &mut self.pending_refusal_settlements {
            pending.retain(|entry| !settled.contains(&entry.delivery_id));
        }
        if self.refused_delivery_ids.is_empty()
            && self
                .pending_refusal_settlements
                .as_deref()
                .unwrap_or_default()
                .is_empty()
            && !self.injected_delivery_ids.iter().any(|id| {
                id.starts_with(REFUSED_DELIVERY_MARKER)
                    || id.starts_with(PENDING_REFUSAL_MARKER)
                    || id.starts_with(SETTLED_REFUSAL_MARKER)
            })
        {
            if self.injected_delivery_ids.len() > REMEMBERED_DELIVERIES {
                self.injected_delivery_ids
                    .drain(..self.injected_delivery_ids.len() - REMEMBERED_DELIVERIES);
            }
            return;
        }
        let own: HashSet<&str> = self
            .refused_delivery_ids
            .iter()
            .map(String::as_str)
            .collect();
        let pending: HashSet<&str> = self
            .pending_refusal_settlements
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|p| p.delivery_id.as_str())
            .collect();
        let mut seen = HashSet::new();
        let mut legacy: Vec<String> = self
            .injected_delivery_ids
            .iter()
            .filter_map(|id| id.strip_prefix(REFUSED_DELIVERY_MARKER))
            .filter(|id| !id.starts_with(SETTLED_REFUSAL_MARKER))
            .filter(|id| {
                !own.contains(id) && !pending.contains(id) && seen.insert((*id).to_owned())
            })
            .map(str::to_owned)
            .collect();
        let own_count = self
            .refused_delivery_ids
            .iter()
            .filter(|id| !id.starts_with(SETTLED_REFUSAL_MARKER))
            .count();
        let legacy_capacity = REMEMBERED_DELIVERIES.saturating_sub(own_count);
        if legacy.len() > legacy_capacity {
            legacy.drain(..legacy.len() - legacy_capacity);
        }
        let mut refusals = legacy;
        refusals.extend(
            self.refused_delivery_ids
                .iter()
                .filter(|id| !id.starts_with(SETTLED_REFUSAL_MARKER))
                .cloned(),
        );
        let mut seen: HashSet<String> = refusals.iter().cloned().collect();
        for pending in self
            .pending_refusal_settlements
            .as_deref()
            .unwrap_or_default()
        {
            if seen.insert(pending.delivery_id.clone()) {
                refusals.push(pending.delivery_id.clone());
            }
        }
        let mut ordinary: Vec<String> = self
            .injected_delivery_ids
            .iter()
            .filter(|id| {
                !id.starts_with(REFUSED_DELIVERY_MARKER)
                    && !id.starts_with(PENDING_REFUSAL_MARKER)
                    && !id.starts_with(SETTLED_REFUSAL_MARKER)
                    && !seen.contains(*id)
            })
            .cloned()
            .collect();
        if ordinary.len() > REMEMBERED_DELIVERIES {
            ordinary.drain(..ordinary.len() - REMEMBERED_DELIVERIES);
        }
        for id in refusals {
            ordinary.push(id.clone());
            ordinary.push(format!("{REFUSED_DELIVERY_MARKER}{id}"));
            if settled.contains(&id) {
                ordinary.push(format!("{SETTLED_REFUSAL_MARKER}{id}"));
            }
        }
        for pending in self
            .pending_refusal_settlements
            .as_deref()
            .unwrap_or_default()
        {
            ordinary.push(format!(
                "{PENDING_REFUSAL_MARKER}{}",
                serde_json::to_string(pending).expect("refusal IDs serialize")
            ));
        }
        self.injected_delivery_ids = ordinary;
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(self).expect("the store serializes");
        bytes.push(b'\n');
        bytes
    }
}

/// Seconds since the epoch as `YYYY-MM-DDTHH:MM:SSZ`, the form Foundation's
/// default ISO-8601 decoder reads.
pub fn iso8601_from_seconds(seconds: f64) -> String {
    chrono::DateTime::from_timestamp(seconds.trunc() as i64, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

pub fn iso8601_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// A random lowercase UUID (v4 layout).
pub fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).expect("the OS random source");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// `count` random lowercase hex digits.
pub fn random_hex(count: usize) -> String {
    random_uuid()
        .replace('-', "")
        .chars()
        .chain(random_uuid().replace('-', "").chars())
        .take(count)
        .collect()
}

#[cfg(test)]
mod tests;
