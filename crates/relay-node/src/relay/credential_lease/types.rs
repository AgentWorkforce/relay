//! Target grammar, request parsing, broker response types, and credential storage.

use super::{is_code, is_plain_id};
use crate::relay::outbound::OutboundError;
use serde_json::{json, Map, Value};
use zeroize::Zeroizing;

/// The providers a target may name. Closed: a new one is a contract change.
pub const PROVIDERS: [&str; 4] = ["gcp", "cloudflare", "azure", "posthog"];

/// The shortest lease that may be asked for, in seconds.
pub const MIN_TTL_SECS: u64 = 60;
/// The longest lease that may be asked for, in seconds (12 hours). The
/// broker clamps further, to its rule's `max_ttl_seconds`.
pub const MAX_TTL_SECS: u64 = 12 * 60 * 60;
/// The lease asked for when the session names no TTL, in seconds.
pub const DEFAULT_TTL_SECS: u64 = 15 * 60;

/// The longest segment of a target, in bytes.
const MAX_SEGMENT: usize = 63;
/// The most environment variables one credential may carry.
const MAX_ENV_VARS: usize = 16;
/// The longest value one environment variable may carry, in bytes.
const MAX_ENV_VALUE: usize = 16 * 1024;
/// The longest approval link accepted, in bytes.
const MAX_URL: usize = 2048;
/// Clock disagreement allowed between the broker and this computer.
const SKEW_MS: i64 = 60_000;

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
        let known = |key: &String| {
            matches!(
                key.as_str(),
                "target" | "ttl_seconds" | "approval_ref" | "refresh"
            )
        };
        if !fields.keys().all(known) {
            return Err(invalid_lease(
                "Send only target, ttl_seconds, approval_ref and refresh.",
            ));
        }
        let target = fields
            .get("target")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_lease("Name the target as provider:env:scope."))
            .and_then(|target| Target::parse(target).map_err(invalid_lease))?;
        let ttl_seconds = parse_ttl(fields.get("ttl_seconds"))?;
        let approval_ref = parse_approval_ref(fields.get("approval_ref"))?;
        let refresh = parse_refresh(fields.get("refresh"))?;
        Ok(LeaseRequest {
            target,
            ttl_seconds,
            approval_ref,
            refresh,
        })
    }
}

fn invalid_lease(message: &str) -> OutboundError {
    OutboundError::new(400, "invalid_lease", message)
}

fn parse_ttl(value: Option<&Value>) -> Result<u64, OutboundError> {
    match value {
        None | Some(Value::Null) => Ok(DEFAULT_TTL_SECS),
        Some(value) => value
            .as_u64()
            .filter(|ttl| (MIN_TTL_SECS..=MAX_TTL_SECS).contains(ttl))
            .ok_or_else(|| invalid_lease("ttl_seconds is a whole number from 60 to 43200.")),
    }
}

fn parse_approval_ref(value: Option<&Value>) -> Result<Option<String>, OutboundError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|id| is_plain_id(id))
            .map(|id| Some(id.to_string()))
            .ok_or_else(|| invalid_lease("approval_ref is the reference the broker returned.")),
    }
}

fn parse_refresh(value: Option<&Value>) -> Result<bool, OutboundError> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(refresh)) => Ok(*refresh),
        Some(_) => Err(invalid_lease("refresh is true or false.")),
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
            "machine": self.machine,
            "issued_at": self.issued_at,
            "expires_at": self.expires_at,
            "refreshable": self.refreshable,
            "approval_id": self.approval_id,
        })
    }

    /// Reads the broker's lease object, which must be for `target`.
    pub(super) fn from_broker(value: &Value, target: &Target, now_ms: i64) -> Option<LeaseInfo> {
        let text = |key: &str| value[key].as_str().map(str::to_string);
        let lease_id = text("lease_id").filter(|id| is_plain_id(id))?;
        // The broker answers for the target asked for, never another.
        if value["target"].as_str() != Some(target.to_string().as_str()) {
            return None;
        }
        let expires_at = text("expires_at")?;
        let expires_at_ms = crate::parse_iso_ms(&expires_at)?;
        let longest = now_ms + (MAX_TTL_SECS as i64) * 1000 + SKEW_MS;
        if expires_at_ms <= now_ms || expires_at_ms > longest {
            return None;
        }
        Some(LeaseInfo {
            lease_id,
            target: target.clone(),
            machine: text("machine").filter(|machine| is_plain_id(machine)),
            issued_at: text("issued_at").filter(|at| crate::parse_iso_ms(at).is_some()),
            expires_at,
            expires_at_ms,
            refreshable: value["refreshable"].as_bool() == Some(true),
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
    /// Reads the broker's `credential` object (`{"kind":"env","env":{…}}`)
    /// for `provider`: 1–16 variables whose names start with one of the
    /// provider's prefixes and whose values have no control characters.
    pub(super) fn from_broker(value: &Value, provider: &str) -> Option<Credential> {
        if value["kind"].as_str() != Some("env") {
            return None;
        }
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
    pub(super) fn to_value(&self) -> Value {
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
    /// The broker could not be asked or answered with something unusable.
    Unavailable { reason: String },
}

fn answer_reason(body: &Value) -> Option<String> {
    body["reason"]
        .as_str()
        .or(body["code"].as_str())
        .or(body["error"]["code"].as_str())
        .filter(|reason| is_code(reason))
        .map(str::to_string)
}

fn answer_approval_ref(body: &Value) -> Option<String> {
    body["approval_ref"]
        .as_str()
        .filter(|id| is_plain_id(id))
        .map(str::to_string)
}

impl Minted {
    pub(super) fn unavailable(reason: &str) -> Minted {
        Minted::Unavailable {
            reason: reason.into(),
        }
    }

    fn from_issued(body: &Value, target: &Target, now_ms: i64) -> Minted {
        if body["ok"].as_bool() != Some(true) {
            return Minted::unavailable("invalid_broker_answer");
        }
        let lease = LeaseInfo::from_broker(&body["lease"], target, now_ms);
        let credential = Credential::from_broker(&body["credential"], &target.provider);
        match (lease, credential) {
            (Some(lease), Some(credential)) => Minted::Issued { lease, credential },
            _ => Minted::unavailable("invalid_broker_answer"),
        }
    }

    fn from_approval_required(body: &Value) -> Minted {
        match answer_approval_ref(body) {
            Some(approval_ref) => Minted::ApprovalRequired {
                approval_ref,
                approve_url: body["approve_url"].as_str().and_then(approve_url),
                expires_at: body["expires_at"]
                    .as_str()
                    .filter(|at| crate::parse_iso_ms(at).is_some())
                    .map(str::to_string),
            },
            None => Minted::unavailable("invalid_broker_answer"),
        }
    }

    /// Reads the broker's answer (`status`, `body`) to a mint for `target`.
    pub fn from_answer(status: u16, body: &Value, target: &Target, now_ms: i64) -> Minted {
        if status == 401 {
            return Minted::unavailable("unauthorized");
        }
        if (400..500).contains(&status) {
            return Minted::Denied {
                reason: answer_reason(body).unwrap_or_else(|| "refused".into()),
            };
        }
        if !(200..300).contains(&status) {
            return Minted::unavailable("broker_unavailable");
        }
        match body["status"].as_str() {
            Some("issued") => Minted::from_issued(body, target, now_ms),
            Some("approval_required") => Minted::from_approval_required(body),
            Some("pending") => match answer_approval_ref(body) {
                Some(approval_ref) => Minted::Pending { approval_ref },
                None => Minted::unavailable("invalid_broker_answer"),
            },
            Some("denied") => Minted::Denied {
                reason: answer_reason(body).unwrap_or_else(|| "refused".into()),
            },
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
