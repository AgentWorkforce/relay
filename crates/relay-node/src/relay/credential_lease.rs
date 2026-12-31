//! Short-lived, scoped provider credentials for the sessions on this
//! computer (`credential_lease`, relay#2536).
//!
//! A session asks its own session socket for a lease
//! (`POST /credentials/lease`, `agent-relay-node auth lease`). The core
//! asks the credential broker, which is Agent Relay Cloud or a self-hosted
//! Control at the site this computer is signed in to
//! (`POST <site>/cloud/api/v1/workspaces/{ws}/credential-leases`), as the
//! session's own agent. The broker applies the workspace's
//! `credential_lease` policy and either mints a credential, says the owner
//! must approve first (Tier O: an approval reference and a link to approve
//! it), or refuses.
//!
//! The credential is a short list of environment variables. It lives only
//! in this process's memory ([`Leases`]): never in the store, a file, a log
//! line or a diagnostic. Each held value is zeroed when its lease is
//! dropped, expires, is revoked, the sign-in changes or the core stops.
//! Transient copies on the way out (the broker's HTTP body, the JSON written
//! to the session socket) are freed when the request ends, not zeroed. A
//! lease is bound to the sign-in that issued it and never handed out under
//! another. A lease the broker marks
//! `refreshable` (issued under a pre-approved rule, without an owner
//! approval) and that the session asked to keep fresh is minted again
//! shortly before it expires, while the core runs.
//!
//! Target grammar (`provider:env:scope`), TTL bounds and the wire shapes are
//! the shared contract with relay-control#676 and cloud#7285; see
//! `docs/design/credential-lease.md`.
//!
//! Who is asking is one seam ([`Caller`]): today the agent's id and its
//! Relaycast token travel in the body under the desktop's signed-in session,
//! as a delegation redeem does. A workload access token (`relay_wat_…`,
//! relay-control#443) replaces both when it exists, without changing the
//! routes or the cache.

mod core;
mod types;

use types::LISTED_LEASE_MAX_SECS;
pub use types::{
    env_names, Credential, LeaseInfo, LeaseRequest, Minted, Target, CONTRACT_VERSION,
    DEFAULT_TTL_SECS, MAX_TTL_SECS, MIN_TTL_SECS, PROVIDERS,
};

use crate::relay::cloud_session::CloudAccount;
use crate::relay::workspace::Secret;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// The longest lease id, approval reference or reason accepted, in bytes.
const MAX_ID: usize = 128;
/// How often held leases are checked for expiry and refresh.
pub const SWEEP_EVERY: Duration = Duration::from_secs(15);

fn log(message: std::fmt::Arguments<'_>) {
    crate::relay::diagnostics::write(format_args!("relay: credential lease: {message}"));
}

/// A plain machine code: lowercase letters, digits and underscores, at most
/// 64 bytes. Anything else a broker sends as a reason is not passed on.
fn is_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A lease id or approval reference: 1–128 letters, digits, `_` or `-`.
pub fn is_plain_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Who asks the broker for a lease: the seam a workload access token
/// (`relay_wat_…`, relay-control#443) widens. Today it is always the
/// session's own agent, by its id and Relaycast token, under the desktop's
/// signed-in session; a workload token will travel as the bearer instead.
pub(crate) struct Caller<'a> {
    pub agent_id: &'a str,
    pub token: &'a Secret,
}

impl Caller<'_> {
    /// A broker request body: the contract version and the caller's fields.
    fn fields(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("v".into(), json!(CONTRACT_VERSION));
        fields.insert("agent_id".into(), json!(self.agent_id));
        fields.insert("agent_token".into(), json!(self.token.expose()));
        fields
    }
}

/// One held lease.
struct Held {
    lease: LeaseInfo,
    credential: Credential,
    /// The agent name to mint again as, when kept fresh.
    agent_name: String,
    /// The TTL asked for, asked for again on renewal.
    ttl_seconds: u64,
    /// How long the broker granted, which may be shorter than asked: what
    /// freshness and renewal are timed by.
    lifetime_ms: i64,
    refresh: bool,
    /// The sign-in it was issued under: never handed out under another.
    binding: Binding,
}

/// The account and sign-in generation a lease was issued under. A sign-out,
/// another account or a new sign-in makes the lease unusable here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Binding {
    account: CloudAccount,
    generation: u64,
}

impl Held {
    fn new(
        lease: LeaseInfo,
        credential: Credential,
        agent_name: String,
        request: &LeaseRequest,
        binding: Binding,
        now_ms: i64,
    ) -> Held {
        let lifetime_ms = (lease.expires_at_ms - now_ms).max(1);
        Held {
            lease,
            credential,
            agent_name,
            ttl_seconds: request.ttl_seconds,
            lifetime_ms,
            refresh: request.refresh,
            binding,
        }
    }

    /// Whether it is within its renewal margin of expiry at `now_ms`.
    fn due(&self, now_ms: i64) -> bool {
        self.lease.expires_at_ms - now_ms <= refresh_margin_ms(self.lifetime_ms)
    }
}

/// The leases this core holds, in memory only, by agent id and target.
/// Dropping an entry zeroes its credential.
#[derive(Default)]
pub struct Leases {
    held: Mutex<HashMap<(String, Target), Held>>,
    sweeping: AtomicBool,
    /// Set (under the lock) when the core stops: nothing is held after it,
    /// even a lease whose mint was in flight.
    closed: AtomicBool,
}

impl std::fmt::Debug for Leases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Leases({} held)", self.len())
    }
}

/// How long before expiry a lease of `lifetime_ms` is minted again: a fifth
/// of its granted life, at least 30 seconds, and never more than half of it,
/// so a short grant is not due the moment it is issued.
fn refresh_margin_ms(lifetime_ms: i64) -> i64 {
    (lifetime_ms / 5).max(30_000.min(lifetime_ms / 2))
}

impl Leases {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, Target), Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many leases are held.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no lease is held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The held lease of `agent_id` for `target` with more than its refresh
    /// margin left, as the socket answers it. Asked with `refresh`, a
    /// refreshable lease is kept fresh from now on (an opt-in, never undone
    /// by a later request without it).
    /// One issued under another sign-in than `current` is dropped instead.
    fn fresh(
        &self,
        agent_id: &str,
        target: &Target,
        refresh: bool,
        current: Option<&Binding>,
        now_ms: i64,
    ) -> Option<Value> {
        let mut held = self.lock();
        let key = (agent_id.to_string(), target.clone());
        if held
            .get(&key)
            .is_some_and(|entry| current != Some(&entry.binding))
        {
            held.remove(&key);
            return None;
        }
        let entry = held.get_mut(&key)?;
        if entry.due(now_ms) {
            return None;
        }
        if refresh && entry.lease.refreshable {
            entry.refresh = true;
        }
        Some(issued_value(entry, true))
    }

    /// Holds `held`, unless the core has stopped (then it is dropped and
    /// zeroed, and `None` is returned).
    /// A kept-fresh opt-in on the lease it replaces, under the same sign-in,
    /// carries over: a later request without `refresh` never undoes it.
    fn insert(&self, agent_id: &str, mut held: Held) -> Option<Value> {
        let mut leases = self.lock();
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let key = (agent_id.to_string(), held.lease.target.clone());
        if let Some(old) = leases.get(&key) {
            held.refresh |= old.refresh && old.binding == held.binding;
        }
        let value = issued_value(&held, false);
        leases.insert(key, held);
        Some(value)
    }

    /// Puts `held` in place of `agent_id`'s lease `replacing`, only while
    /// that lease is still held: one revoked or replaced meanwhile is not
    /// brought back, and `held` is handed back instead.
    fn replace(&self, agent_id: &str, replacing: &str, held: Held) -> Result<Value, Held> {
        let mut leases = self.lock();
        if self.closed.load(Ordering::SeqCst) {
            return Err(held);
        }
        let key = (agent_id.to_string(), held.lease.target.clone());
        match leases.get(&key) {
            Some(current) if current.lease.lease_id == replacing => {
                let value = issued_value(&held, false);
                leases.insert(key, held);
                Ok(value)
            }
            _ => Err(held),
        }
    }

    /// The leases `agent_id` holds, without credentials.
    fn of(&self, agent_id: &str) -> Vec<Value> {
        let held = self.lock();
        let mut leases: Vec<&Held> = held
            .iter()
            .filter(|((agent, _), _)| agent == agent_id)
            .map(|(_, held)| held)
            .collect();
        leases.sort_by(|a, b| a.lease.target.cmp(&b.lease.target));
        leases
            .into_iter()
            .map(|held| {
                let mut value = held.lease.to_value();
                value["keep_fresh"] = json!(held.refresh && held.lease.refreshable);
                value
            })
            .collect()
    }

    /// Drops `agent_id`'s lease `lease_id`; whether it was held.
    fn remove(&self, agent_id: &str, lease_id: &str) -> bool {
        let mut held = self.lock();
        let before = held.len();
        held.retain(|(agent, _), entry| !(agent == agent_id && entry.lease.lease_id == lease_id));
        before != held.len()
    }

    /// Drops every expired lease and every one issued under another sign-in
    /// than `current`; the ones left to mint again.
    fn sweep(&self, current: Option<&Binding>, now_ms: i64) -> Vec<Renewal> {
        let mut held = self.lock();
        held.retain(|_, entry| {
            entry.lease.expires_at_ms > now_ms && current == Some(&entry.binding)
        });
        held.iter()
            .filter(|(_, entry)| entry.refresh && entry.lease.refreshable && entry.due(now_ms))
            .map(|((agent_id, target), entry)| Renewal {
                agent_id: agent_id.clone(),
                agent_name: entry.agent_name.clone(),
                replacing: entry.lease.lease_id.clone(),
                request: LeaseRequest {
                    target: target.clone(),
                    ttl_seconds: entry.ttl_seconds,
                    approval_ref: None,
                    refresh: true,
                },
            })
            .collect()
    }

    /// Drops every lease, zeroing each credential.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// Drops every lease and holds none from now on: the core is stopping.
    pub fn close(&self) {
        let mut leases = self.lock();
        self.closed.store(true, Ordering::SeqCst);
        leases.clear();
    }
}

/// A kept-fresh lease due to be minted again.
struct Renewal {
    agent_id: String,
    agent_name: String,
    /// The lease the new one replaces, only while it is still held.
    replacing: String,
    request: LeaseRequest,
}

fn issued_value(held: &Held, cached: bool) -> Value {
    json!({
        "ok": true,
        "status": "issued",
        "cached": cached,
        "keep_fresh": held.refresh && held.lease.refreshable,
        "lease": held.lease.to_value(),
        "credential": held.credential.to_value(),
    })
}

/// Whether `id` is an owner approval's own id (`apv_…`), redeemable as it is.
fn is_approval_ref(id: &str) -> bool {
    crate::relay::delegation::is_approval_id(id)
}

/// The machine an address host names, as the brokers read it (Cloud's
/// `addressMachine`): lowercased, a trailing `-<15–20 digits>` (a
/// registration's snowflake id) dropped.
pub fn address_machine(host: &str) -> String {
    let host = host.to_lowercase();
    if let Some((stem, suffix)) = host.rsplit_once('-') {
        if (15..=20).contains(&suffix.len())
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && !stem.is_empty()
        {
            return stem.to_string();
        }
    }
    host
}

/// A broker answer's own object: Control's `{"data":{…}}` unwrapped, Cloud's
/// bare body as it is.
fn unwrap_data(body: &Value) -> &Value {
    if body["data"].is_object() {
        &body["data"]
    } else {
        body
    }
}

fn refused(status: &str, reason: &str) -> Value {
    json!({"ok": false, "status": status, "reason": reason})
}

#[cfg(test)]
#[path = "credential_lease/tests.rs"]
mod tests;
