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

use crate::relay::cloud_session::{segment, CloudAccount, CloudError};
use crate::relay::daemon::Core;
use crate::relay::outbound::OutboundError;
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use zeroize::Zeroizing;

/// The providers a target may name. Closed: a new one is a contract change.
pub const PROVIDERS: [&str; 4] = ["gcp", "cloudflare", "azure", "posthog"];

/// The shortest lease that may be asked for, in seconds.
pub const MIN_TTL_SECS: u64 = 60;
/// The longest lease that may be asked for, in seconds (the v1 cap: one
/// hour). The broker clamps further, to its rule's `max_ttl_seconds`.
pub const MAX_TTL_SECS: u64 = 60 * 60;

/// The longest a listed lease may run, in seconds: a broker may hold leases
/// longer than this node asks for (Control's cap is 12 hours).
const LISTED_LEASE_MAX_SECS: u64 = 12 * 60 * 60;

/// The wire contract version every broker request carries as `v`.
pub const CONTRACT_VERSION: u64 = 1;
/// The lease asked for when the session names no TTL, in seconds.
pub const DEFAULT_TTL_SECS: u64 = 15 * 60;

/// The longest segment of a target, in bytes.
const MAX_SEGMENT: usize = 63;
/// The most environment variables one credential may carry.
const MAX_ENV_VARS: usize = 16;
/// The longest value one environment variable may carry, in bytes.
const MAX_ENV_VALUE: usize = 16 * 1024;
/// The longest lease id, approval reference or reason accepted, in bytes.
const MAX_ID: usize = 128;
/// The longest approval link accepted, in bytes.
const MAX_URL: usize = 2048;
/// Clock disagreement allowed between the broker and this computer.
const SKEW_MS: i64 = 60_000;
/// How often held leases are checked for expiry and refresh.
pub const SWEEP_EVERY: Duration = Duration::from_secs(15);

/// The variables a credential may set, per provider: exact names, each a
/// token or an account identifier, so a broker can never hand a session
/// `PATH`, `LD_PRELOAD`, `CLOUDSDK_PYTHON` or any other variable that
/// changes what runs or where a credential is sent. Adding one is a
/// contract change.
pub fn env_names(provider: &str) -> &'static [&'static str] {
    match provider {
        "gcp" => &[
            "GOOGLE_OAUTH_ACCESS_TOKEN",
            "CLOUDSDK_AUTH_ACCESS_TOKEN",
            "GOOGLE_CLOUD_PROJECT",
            "CLOUDSDK_CORE_PROJECT",
        ],
        "cloudflare" => &["CLOUDFLARE_API_TOKEN", "CLOUDFLARE_ACCOUNT_ID"],
        "azure" => &[
            "AZURE_ACCESS_TOKEN",
            "AZURE_TENANT_ID",
            "AZURE_SUBSCRIPTION_ID",
            "AZURE_CLIENT_ID",
        ],
        "posthog" => &["POSTHOG_PERSONAL_API_KEY", "POSTHOG_PROJECT_ID"],
        _ => &[],
    }
}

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

fn segment_ok(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_SEGMENT
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// What a lease is for: `provider:env:scope`, such as `gcp:prod:readonly`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Target {
    pub provider: String,
    pub env: String,
    pub scope: String,
}

impl Target {
    /// Reads `provider:env:scope`: exactly three segments, each 1–63 of
    /// `[a-z0-9_-]` starting with a letter or digit, and a known provider.
    /// A requested target never holds a wildcard.
    pub fn parse(value: &str) -> Result<Target, &'static str> {
        let mut parts = value.split(':');
        let (Some(provider), Some(env), Some(scope), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("Name the target as provider:env:scope, such as gcp:prod:readonly.");
        };
        if ![provider, env, scope].into_iter().all(segment_ok) {
            return Err("Each part of provider:env:scope is 1–63 lowercase letters, digits, _ or -, starting with a letter or digit.");
        }
        if !PROVIDERS.contains(&provider) {
            return Err("The provider is one of gcp, cloudflare, azure or posthog.");
        }
        Ok(Target {
            provider: provider.into(),
            env: env.into(),
            scope: scope.into(),
        })
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}", self.provider, self.env, self.scope)
    }
}

/// One lease a session asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseRequest {
    pub target: Target,
    pub ttl_seconds: u64,
    /// The owner approval to redeem, when the broker asked for one before.
    pub approval_ref: Option<String>,
    /// Keep the lease fresh while the core runs, if the broker allows it.
    pub refresh: bool,
}

impl LeaseRequest {
    /// Reads a session's request: `{"target", "ttl_seconds"?,
    /// "approval_ref"?, "refresh"?}`. Nothing else is accepted, so a session
    /// can never name another agent or machine.
    pub fn from_fields(fields: &Map<String, Value>) -> Result<LeaseRequest, OutboundError> {
        let invalid = |message: &str| OutboundError::new(400, "invalid_lease", message);
        let known = |key: &String| {
            matches!(
                key.as_str(),
                "target" | "ttl_seconds" | "approval_ref" | "refresh"
            )
        };
        if !fields.keys().all(known) {
            return Err(invalid(
                "Send only target, ttl_seconds, approval_ref and refresh.",
            ));
        }
        let target = fields
            .get("target")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("Name the target as provider:env:scope."))
            .and_then(|target| Target::parse(target).map_err(invalid))?;
        let ttl_seconds = match fields.get("ttl_seconds") {
            None | Some(Value::Null) => DEFAULT_TTL_SECS,
            Some(value) => value
                .as_u64()
                .filter(|ttl| (MIN_TTL_SECS..=MAX_TTL_SECS).contains(ttl))
                .ok_or_else(|| invalid("ttl_seconds is a whole number from 60 to 3600."))?,
        };
        let approval_ref = match fields.get("approval_ref") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_str()
                    .filter(|id| is_plain_id(id))
                    .ok_or_else(|| invalid("approval_ref is the reference the broker returned."))?
                    .to_string(),
            ),
        };
        let refresh = match fields.get("refresh") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(refresh)) => *refresh,
            Some(_) => return Err(invalid("refresh is true or false.")),
        };
        Ok(LeaseRequest {
            target,
            ttl_seconds,
            approval_ref,
            refresh,
        })
    }
}

/// A lease, without its credential: what may be listed, logged by id and
/// shown anywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseInfo {
    pub lease_id: String,
    pub target: Target,
    pub machine: Option<String>,
    pub issued_at: Option<String>,
    pub expires_at: String,
    pub expires_at_ms: i64,
    pub refreshable: bool,
    pub approval_id: Option<String>,
}

impl LeaseInfo {
    /// The lease as the session socket shows it.
    pub fn to_value(&self) -> Value {
        json!({
            "lease_id": self.lease_id,
            "target": self.target.to_string(),
            "provider": self.target.provider,
            "env": self.target.env,
            "scope": self.target.scope,
            "machine_id": self.machine,
            "issued_at": self.issued_at,
            "expires_at": self.expires_at,
            "refreshable": self.refreshable,
            "approval_id": self.approval_id,
        })
    }

    /// Reads the broker's lease object, which must be for `target` and
    /// expire within `longest_secs` (plus skew) of `now_ms`.
    fn from_broker(
        value: &Value,
        target: &Target,
        longest_secs: u64,
        now_ms: i64,
    ) -> Option<LeaseInfo> {
        let text = |key: &str| value[key].as_str().map(str::to_string);
        let lease_id = text("lease_id").filter(|id| is_plain_id(id))?;
        // The broker answers for the target asked for, never another.
        if value["target"].as_str() != Some(target.to_string().as_str()) {
            return None;
        }
        let expires_at = text("expires_at")?;
        let expires_at_ms = crate::parse_iso_ms(&expires_at)?;
        let longest = now_ms + (longest_secs as i64) * 1000 + SKEW_MS;
        if expires_at_ms <= now_ms || expires_at_ms > longest {
            return None;
        }
        Some(LeaseInfo {
            lease_id,
            target: target.clone(),
            machine: text("machine_id")
                .or_else(|| text("machine"))
                .filter(|machine| is_plain_id(machine)),
            issued_at: text("issued_at").filter(|at| crate::parse_iso_ms(at).is_some()),
            expires_at,
            expires_at_ms,
            // Issued without an owner approval (under a pre-approved rule or
            // grant), a lease can be minted again without asking; a broker
            // may also say so outright.
            // Only an explicit `"approval_id": null` says so: a missing field
            // proves nothing.
            refreshable: value["refreshable"]
                .as_bool()
                .unwrap_or(value.get("approval_id") == Some(&Value::Null)),
            approval_id: text("approval_id").filter(|id| is_plain_id(id)),
        })
    }
}

/// The secret part of a lease: environment variables, each value zeroed
/// when it is dropped. Its `Debug` names the variables only.
pub struct Credential {
    env: Vec<(String, Zeroizing<String>)>,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.env.iter().map(|(name, _)| name.as_str()).collect();
        write!(f, "Credential({names:?})")
    }
}

impl Credential {
    /// Reads the broker's `credential` object for `provider`: its `env`
    /// map, whatever its `kind` (`access_token`, `api_token`, `env`, …): 1–16
    /// variables from the provider's list ([`env_names`]) whose values have
    /// no control characters. A bare `token` is never used.
    fn from_broker(value: &Value, provider: &str) -> Option<Credential> {
        let vars = value["env"].as_object()?;
        if vars.is_empty() || vars.len() > MAX_ENV_VARS {
            return None;
        }
        let allowed = env_names(provider);
        let mut env = Vec::with_capacity(vars.len());
        for (name, secret) in vars {
            let name_ok = allowed.contains(&name.as_str());
            let secret = secret.as_str()?;
            let value_ok = !secret.is_empty()
                && secret.len() <= MAX_ENV_VALUE
                && !secret.chars().any(char::is_control);
            if !name_ok || !value_ok {
                return None;
            }
            env.push((name.clone(), Zeroizing::new(secret.to_string())));
        }
        env.sort_by(|a, b| a.0.cmp(&b.0));
        Some(Credential { env })
    }

    /// The variables' names.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.env.iter().map(|(name, _)| name.as_str())
    }

    /// The credential as the session socket hands it to its own session.
    fn to_value(&self) -> Value {
        let env: Map<String, Value> = self
            .env
            .iter()
            .map(|(name, secret)| (name.clone(), Value::String(secret.as_str().to_string())))
            .collect();
        json!({"kind": "env", "env": env})
    }
}

/// What the broker answered a mint.
#[derive(Debug)]
pub enum Minted {
    Issued {
        lease: LeaseInfo,
        credential: Credential,
    },
    /// The owner must approve first: open `approve_url`, then ask again with
    /// `approval_ref`.
    ApprovalRequired {
        approval_ref: String,
        approve_url: Option<String>,
        expires_at: Option<String>,
    },
    /// The approval named is not decided yet.
    Pending { approval_ref: String },
    /// The broker refused, with its reason code.
    Denied { reason: String },
    /// The broker could not be asked, or answered with something unusable.
    /// `approval_consumed`: the owner approval was spent before the provider
    /// failed, so a retry needs a new approval.
    Unavailable {
        reason: String,
        approval_consumed: bool,
    },
}

impl Minted {
    fn unavailable(reason: &str) -> Minted {
        Minted::Unavailable {
            reason: reason.into(),
            approval_consumed: false,
        }
    }

    /// Reads the broker's answer (`status`, `body`) to a mint for `target`:
    /// Cloud's bare v1 body (`{"v":1,"status":…}`, 201 issued, 202 approval,
    /// 403 denied, 5xx unavailable) or Control's `{"data":{…}}` envelope with
    /// `{"error":{"code"}}` refusals.
    pub fn from_answer(status: u16, body: &Value, target: &Target, now_ms: i64) -> Minted {
        let body = unwrap_data(body);
        let reason = || {
            body["reason"]
                .as_str()
                .or(body["code"].as_str())
                .or(body["error"]["code"].as_str())
                .filter(|reason| is_code(reason))
                .map(str::to_string)
        };
        if status == 401 {
            return Minted::unavailable("unauthorized");
        }
        let success = (200..300).contains(&status);
        // The approval request to name on the retry: Cloud's
        // `approval_request_id`, Control's `request_id`.
        let approval_ref = || {
            ["approval_request_id", "request_id", "approval_ref"]
                .iter()
                .find_map(|key| body[*key].as_str())
                .filter(|id| is_plain_id(id))
                .map(str::to_string)
        };
        match body["status"].as_str() {
            Some("issued") if success => {
                let lease = LeaseInfo::from_broker(&body["lease"], target, MAX_TTL_SECS, now_ms);
                let credential = Credential::from_broker(&body["credential"], &target.provider);
                match (lease, credential) {
                    (Some(lease), Some(credential)) => Minted::Issued { lease, credential },
                    _ => Minted::unavailable("invalid_broker_answer"),
                }
            }
            Some("approval_required") if success => match approval_ref() {
                Some(approval_ref) => Minted::ApprovalRequired {
                    approval_ref,
                    approve_url: body["approve_url"].as_str().and_then(approve_url),
                    expires_at: body["expires_at"]
                        .as_str()
                        .filter(|at| crate::parse_iso_ms(at).is_some())
                        .map(str::to_string),
                },
                None => Minted::unavailable("invalid_broker_answer"),
            },
            Some("pending") if success => match approval_ref() {
                Some(approval_ref) => Minted::Pending { approval_ref },
                None => Minted::unavailable("invalid_broker_answer"),
            },
            Some("denied") => Minted::Denied {
                reason: reason().unwrap_or_else(|| "refused".into()),
            },
            Some("unavailable") => Minted::Unavailable {
                reason: reason().unwrap_or_else(|| "unavailable".into()),
                approval_consumed: body["approval_consumed"] == true,
            },
            _ if (400..500).contains(&status) => Minted::Denied {
                reason: reason().unwrap_or_else(|| "refused".into()),
            },
            _ if !success => {
                Minted::unavailable(&reason().unwrap_or_else(|| "broker_unavailable".into()))
            }
            _ => Minted::unavailable("invalid_broker_answer"),
        }
    }
}

/// An approval link, passed on only when it parses as an https URL (http
/// whose host really is loopback, for a local Control), with no user
/// information that could disguise its host.
fn approve_url(value: &str) -> Option<String> {
    if value.len() > MAX_URL || value.chars().any(|c| c.is_control() || c == ' ') {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let loopback = matches!(
        url.host(),
        Some(url::Host::Domain("localhost"))
            | Some(url::Host::Ipv4(std::net::Ipv4Addr::LOCALHOST))
            | Some(url::Host::Ipv6(std::net::Ipv6Addr::LOCALHOST))
    );
    let allowed = match url.scheme() {
        "https" => url.host().is_some(),
        "http" => loopback,
        _ => false,
    };
    allowed.then(|| value.to_string())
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

impl Core {
    /// This computer's node name, as a lease's `machine`.
    /// The machine `registration`'s agent is on, as the broker derives it
    /// from the agent's proven address: the address's host, lowercased,
    /// without a per-registration numeric suffix (`desk-2564…` → `desk`).
    fn lease_machine(&self, registration: &Registration) -> String {
        address_machine(&registration.machine_address(&self.machine_prefix))
    }

    /// The sign-in a lease would be issued under now, if any.
    pub(crate) fn lease_binding(&self) -> Option<Binding> {
        let cloud = &self.plugins.cloud;
        let generation = cloud.identity_sync_generation();
        Some(Binding {
            account: cloud.account()?,
            generation,
        })
    }

    /// Why leases cannot be asked for here, if they cannot.
    fn leases_unavailable(&self) -> Option<&'static str> {
        if self.delegation_unavailable().is_some() {
            return Some("gate_only");
        }
        if self.plugins.cloud.account().is_none() {
            return Some("signed_out");
        }
        None
    }

    /// One broker call as `caller`, pinned to the account and sign-in that
    /// authorized it, since the body carries the agent's token.
    ///
    /// The request goes out only as `binding`, the snapshot the caller took
    /// (and stores with what it holds), never one read again here.
    async fn lease_broker(
        &self,
        binding: &Binding,
        method: &'static str,
        path: &str,
        body: Value,
    ) -> Result<crate::relay::cloud_http::Answer, CloudError> {
        let path = format!(
            "/workspaces/{}/credential-leases{path}",
            segment(&binding.account.workspace_id)
        );
        self.plugins
            .cloud
            .request_for_account(&binding.account, binding.generation, method, path, body)
            .await
    }

    /// Whether the sign-in is still `binding`.
    fn still_bound(&self, binding: &Binding) -> bool {
        self.lease_binding().as_ref() == Some(binding)
    }

    /// Asks the broker for `request` as `registration`'s agent: the held
    /// lease when it is fresh, else a new one. The answer is what the
    /// session socket returns.
    pub(crate) async fn lease_credential(
        &self,
        registration: &Registration,
        token: &Secret,
        request: &LeaseRequest,
    ) -> Value {
        let now = crate::relay::state::now_ms();
        // A redeem always goes to the broker, so a decided approval is used.
        if request.approval_ref.is_none() {
            if let Some(held) = self.credential_leases.fresh(
                &registration.agent_id,
                &request.target,
                request.refresh,
                self.lease_binding().as_ref(),
                now,
            ) {
                return held;
            }
        }
        self.mint_lease(registration, token, request, None).await
    }

    /// Mints `request` at the broker as `registration`'s agent and holds
    /// it. A renewal names the lease it `replacing`: when that lease was
    /// revoked or replaced while the broker answered, the new one is not
    /// held and is revoked at the broker straight away.
    async fn mint_lease(
        &self,
        registration: &Registration,
        token: &Secret,
        request: &LeaseRequest,
        replacing: Option<&str>,
    ) -> Value {
        if let Some(reason) = self.leases_unavailable() {
            return refused("unavailable", reason);
        }
        // Taken before asking: the request is pinned to this sign-in.
        let Some(binding) = self.lease_binding() else {
            return refused("unavailable", "signed_out");
        };
        let caller = Caller {
            agent_id: &registration.agent_id,
            token,
        };
        let mut body = caller.fields();
        body.insert("machine_id".into(), json!(self.lease_machine(registration)));
        body.insert("target".into(), json!(request.target.to_string()));
        body.insert("ttl_seconds".into(), json!(request.ttl_seconds));
        if let Some(approval) = &request.approval_ref {
            body.insert("approval_ref".into(), json!(approval));
        }
        let target = request.target.to_string();
        let minted = match self
            .lease_broker(&binding, "POST", "", Value::Object(body))
            .await
        {
            Ok(answer) => Minted::from_answer(
                answer.status,
                &answer.body,
                &request.target,
                crate::relay::state::now_ms(),
            ),
            Err(CloudError::Rejected) => Minted::unavailable("unauthorized"),
            Err(CloudError::SignedOut) => Minted::unavailable("signed_out"),
            Err(CloudError::GateOnly { .. }) => Minted::unavailable("gate_only"),
            Err(_) => Minted::unavailable("broker_unavailable"),
        };
        match minted {
            // Issued under a sign-in that has since changed: never held or
            // handed to the session (the other account's broker lease lapses
            // on its own; this sign-in cannot revoke it).
            Minted::Issued { lease, .. } if !self.still_bound(&binding) => {
                log(format_args!(
                    "{} for {target} dropped: the sign-in changed while it was issued",
                    lease.lease_id
                ));
                refused("unavailable", "sign_in_changed")
            }
            Minted::Issued { lease, credential } => {
                log(format_args!(
                    "issued {} for {target} to {} until {}",
                    lease.lease_id, registration.agent_id, lease.expires_at
                ));
                let held = Held::new(
                    lease,
                    credential,
                    registration.name.clone(),
                    request,
                    binding,
                    crate::relay::state::now_ms(),
                );
                let value = match replacing {
                    None => match self.credential_leases.insert(&registration.agent_id, held) {
                        Some(value) => value,
                        None => return refused("unavailable", "stopping"),
                    },
                    Some(old) => {
                        match self
                            .credential_leases
                            .replace(&registration.agent_id, old, held)
                        {
                            Ok(value) => value,
                            Err(orphan) => {
                                // Dropped (and zeroed) here; not left live there.
                                let lease_id = orphan.lease.lease_id.clone();
                                drop(orphan);
                                log(format_args!(
                                    "{old} went while renewing; revoking its replacement {lease_id}"
                                ));
                                self.revoke_credential_lease(registration, token, &lease_id)
                                    .await;
                                return refused("denied", "lease_revoked");
                            }
                        }
                    }
                };
                self.start_lease_sweep();
                value
            }
            Minted::ApprovalRequired {
                approval_ref,
                approve_url,
                expires_at,
            } => {
                log(format_args!(
                    "{target} for {} needs owner approval {approval_ref}",
                    registration.agent_id
                ));
                // An approval request id (`apq_…`) is not an approval: it is
                // redeemable only once approved, by the approval's own id
                // (`apv_…`), unless the broker resolves request ids itself.
                json!({"ok": false, "status": "approval_required",
                    "approval_request_id": approval_ref,
                    "approval_ref": is_approval_ref(&approval_ref).then_some(&approval_ref),
                    "approve_url": approve_url, "expires_at": expires_at})
            }
            // Named as for `approval_required`: a request id is never offered
            // as the ref to retry with.
            Minted::Pending { approval_ref } => {
                json!({"ok": false, "status": "pending",
                    "approval_request_id": approval_ref,
                    "approval_ref": is_approval_ref(&approval_ref).then_some(&approval_ref)})
            }
            Minted::Denied { reason } => {
                log(format_args!(
                    "{target} for {} refused: {reason}",
                    registration.agent_id
                ));
                refused("denied", &reason)
            }
            Minted::Unavailable {
                reason,
                approval_consumed,
            } => {
                log(format_args!(
                    "{target} for {} not issued: {reason}",
                    registration.agent_id
                ));
                let mut answer = refused("unavailable", &reason);
                if approval_consumed {
                    answer["approval_consumed"] = json!(true);
                }
                answer
            }
        }
    }

    /// The leases `registration`'s agent holds here, and the broker's list
    /// of its active leases when the broker can be asked (`null` when not).
    /// Neither carries a credential.
    pub(crate) async fn list_credential_leases(
        &self,
        registration: &Registration,
        token: &Secret,
    ) -> Value {
        let held = self.credential_leases.of(&registration.agent_id);
        let broker = if self.leases_unavailable().is_some() {
            Value::Null
        } else {
            let caller = Caller {
                agent_id: &registration.agent_id,
                token,
            };
            // A POST: the agent's token never rides in a URL.
            let answer = match self.lease_binding() {
                Some(binding) => Some(
                    self.lease_broker(&binding, "POST", "/list", Value::Object(caller.fields()))
                        .await,
                ),
                None => None,
            };
            match answer.unwrap_or(Err(CloudError::SignedOut)) {
                Ok(answer) if (200..300).contains(&answer.status) => unwrap_data(&answer.body)
                    ["leases"]
                    .as_array()
                    .map(|leases| {
                        leases
                            .iter()
                            .filter_map(|lease| {
                                let target = Target::parse(lease["target"].as_str()?).ok()?;
                                // Metadata only: a credential is never listed.
                                LeaseInfo::from_broker(
                                    lease,
                                    &target,
                                    LISTED_LEASE_MAX_SECS,
                                    crate::relay::state::now_ms(),
                                )
                                .map(|lease| lease.to_value())
                            })
                            .collect::<Vec<_>>()
                    })
                    .map(Value::from)
                    .unwrap_or(Value::Null),
                _ => Value::Null,
            }
        };
        json!({"ok": true, "held": held, "broker": broker})
    }

    /// Revokes `registration`'s agent's lease `lease_id`: dropped (and
    /// zeroed) here first, whatever the broker answers, then revoked there.
    pub(crate) async fn revoke_credential_lease(
        &self,
        registration: &Registration,
        token: &Secret,
        lease_id: &str,
    ) -> Value {
        let dropped = self
            .credential_leases
            .remove(&registration.agent_id, lease_id);
        if let Some(reason) = self.leases_unavailable() {
            return json!({"ok": false, "dropped": dropped, "status": "unavailable", "reason": reason});
        }
        let caller = Caller {
            agent_id: &registration.agent_id,
            token,
        };
        let path = format!("/{}/revoke", segment(lease_id));
        let answer = match self.lease_binding() {
            Some(binding) => {
                self.lease_broker(&binding, "POST", &path, Value::Object(caller.fields()))
                    .await
            }
            None => Err(CloudError::SignedOut),
        };
        match answer {
            // A 2xx that refuses outright, or is not a revoke answer at all,
            // is no confirmation.
            Ok(answer)
                if (200..300).contains(&answer.status)
                    && unwrap_data(&answer.body)["ok"] == false =>
            {
                let body = unwrap_data(&answer.body);
                let reason = body["reason"]
                    .as_str()
                    .or(body["code"].as_str())
                    .or(body["error"]["code"].as_str())
                    .filter(|reason| is_code(reason))
                    .unwrap_or("refused");
                json!({"ok": false, "dropped": dropped, "status": "denied", "reason": reason})
            }
            Ok(answer)
                if (200..300).contains(&answer.status)
                    && !unwrap_data(&answer.body)["lease"].is_object()
                    && unwrap_data(&answer.body)["ok"] != true =>
            {
                json!({"ok": false, "dropped": dropped, "status": "unavailable", "reason": "invalid_broker_answer"})
            }
            // `{"v":1,"lease":{…},"upstream_revoked":…}`, or Control's
            // `{"data":{"lease":{…}}}`.
            Ok(answer) if (200..300).contains(&answer.status) => {
                log(format_args!("revoked {lease_id}"));
                let body = unwrap_data(&answer.body);
                let revoked_at = body["lease"]["revoked_at"]
                    .as_str()
                    .or(body["revoked_at"].as_str())
                    .filter(|at| crate::parse_iso_ms(at).is_some());
                let mut done = json!({"ok": true, "dropped": dropped, "revoked_at": revoked_at});
                if let Some(upstream) = body["upstream_revoked"].as_bool() {
                    done["upstream_revoked"] = json!(upstream);
                }
                done
            }
            // Already revoked: it is revoked.
            Ok(answer) if answer.status == 409 => {
                json!({"ok": true, "dropped": dropped, "already_revoked": true})
            }
            Ok(answer) if answer.status < 500 && answer.status != 401 => {
                let body = unwrap_data(&answer.body);
                let reason = body["reason"]
                    .as_str()
                    .or(body["code"].as_str())
                    .or(body["error"]["code"].as_str())
                    .or(answer.body["error"]["code"].as_str())
                    .filter(|reason| is_code(reason))
                    .unwrap_or("refused");
                json!({"ok": false, "dropped": dropped, "status": "denied", "reason": reason})
            }
            Ok(answer) if answer.status == 401 => {
                json!({"ok": false, "dropped": dropped, "status": "unavailable", "reason": "unauthorized"})
            }
            _ => {
                json!({"ok": false, "dropped": dropped, "status": "unavailable", "reason": "broker_unavailable"})
            }
        }
    }

    /// Starts the one task that drops expired leases and mints kept-fresh
    /// ones again, if it is not running. It ends when no lease is held or
    /// the core stops, zeroing every credential on the way out.
    fn start_lease_sweep(&self) {
        if self.credential_leases.sweeping.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(core) = self.me.upgrade() else {
            self.credential_leases
                .sweeping
                .store(false, Ordering::SeqCst);
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.credential_leases
                .sweeping
                .store(false, Ordering::SeqCst);
            return;
        };
        let weak = Arc::downgrade(&core);
        drop(core);
        runtime.spawn(async move {
            loop {
                let Some(core) = weak.upgrade() else { return };
                let mut stop = core.shutdown_requested();
                if core.stopping() {
                    core.credential_leases.close();
                    core.credential_leases
                        .sweeping
                        .store(false, Ordering::SeqCst);
                    return;
                }
                core.sweep_leases().await;
                if core.credential_leases.is_empty() {
                    core.credential_leases
                        .sweeping
                        .store(false, Ordering::SeqCst);
                    // A lease held between the check and the store starts
                    // its own sweep; one started meanwhile is left to run.
                    if core.credential_leases.is_empty()
                        || core.credential_leases.sweeping.swap(true, Ordering::SeqCst)
                    {
                        return;
                    }
                }
                drop(core);
                tokio::select! {
                    _ = tokio::time::sleep(SWEEP_EVERY) => {}
                    _ = stop.changed() => {}
                }
            }
        });
    }

    /// One sweep: expired leases dropped, kept-fresh ones near expiry
    /// minted again as their agent. One that cannot be minted again stays
    /// until it expires.
    pub(crate) async fn sweep_leases(&self) {
        let due = self
            .credential_leases
            .sweep(self.lease_binding().as_ref(), crate::relay::state::now_ms());
        for renewal in due {
            let Some((registration, token)) = self.agent_credential(&renewal.agent_name) else {
                continue;
            };
            if registration.agent_id != renewal.agent_id {
                continue;
            }
            let _ = self
                .mint_lease(
                    &registration,
                    &token,
                    &renewal.request,
                    Some(&renewal.replacing),
                )
                .await;
        }
    }
}

#[cfg(test)]
#[path = "credential_lease/tests.rs"]
mod tests;
