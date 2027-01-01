//! EdDSA JWS verification and JWKS caching for Agent Relay Cloud delegation keys.
use super::{
    Action, Claims, Condition, CLASSES, CONFIG_CHANGE, FAILED_READ_FOR, KEYS_FOR, KEYS_TIMEOUT,
    MAX_ACTIONS, MAX_APPROVAL_SECS, MAX_CONDITIONS, MAX_LIFETIME_SECS, MAX_TARGET, PROMPT_APPROVAL,
    PR_OPS, PUSH, SKEW_SECS, UNKNOWN_KID_EVERY,
};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

/// What this delivery must match for an attestation to count.
#[derive(Clone, Copy, Debug)]
pub struct Expected<'a> {
    pub workspace_id: &'a str,
    pub message_id: &'a str,
    pub recipient_agent_id: &'a str,
    /// The sender's immutable id, as Relaycast delivered it, when known.
    pub sender_id: Option<&'a str>,
    /// Seconds since the epoch.
    pub now: i64,
}

/// Why an attestation was not accepted. Logged; never shown to the sender.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not a compact JWS, or its parts are not readable.
    Malformed,
    /// A header other than `EdDSA` / `relay-delegation+jws`.
    Header,
    /// No published key has the JWS's key id.
    UnknownKey,
    BadSignature,
    /// The claims are not a v1 attestation (version, tier, actions).
    Claims,
    WrongWorkspace,
    WrongMessage,
    WrongRecipient,
    WrongSender,
    Expired,
    /// Issued in the future, or to live longer than Cloud issues.
    Lifetime,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refusal::Malformed => "malformed",
            Refusal::Header => "header",
            Refusal::UnknownKey => "unknown_kid",
            Refusal::BadSignature => "bad_signature",
            Refusal::Claims => "claims",
            Refusal::WrongWorkspace => "wrong_workspace",
            Refusal::WrongMessage => "wrong_message",
            Refusal::WrongRecipient => "wrong_recipient",
            Refusal::WrongSender => "wrong_sender",
            Refusal::Expired => "expired",
            Refusal::Lifetime => "lifetime",
        })
    }
}

/// Cloud's published Ed25519 keys, by key id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeySet {
    pub(super) keys: Vec<(String, Vec<u8>)>,
}

impl KeySet {
    /// The OKP Ed25519 keys with a key id in a JWKS; others are left out.
    pub fn parse(jwks: &Value) -> KeySet {
        let keys = jwks["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|key| key["kty"] == "OKP" && key["crv"] == "Ed25519")
            .filter(|key| key.get("use").is_none_or(|usage| usage == "sig"))
            .filter_map(|key| {
                let kid = key["kid"].as_str().filter(|kid| !kid.is_empty())?;
                let x = URL_SAFE_NO_PAD.decode(key["x"].as_str()?).ok()?;
                (x.len() == 32).then(|| (kid.to_string(), x))
            })
            .collect();
        KeySet { keys }
    }

    pub fn get(&self, kid: &str) -> Option<&[u8]> {
        self.keys
            .iter()
            .find(|(id, _)| id == kid)
            .map(|(_, key)| key.as_slice())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// The JWS's key id, when its header is readable.
pub fn key_id(jws: &str) -> Option<String> {
    let header = jws.split('.').next()?;
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).ok()?).ok()?;
    header["kid"].as_str().map(str::to_string)
}

/// The claims of `jws` when it is Cloud's attestation for this delivery:
/// signed with a key in `keys`, and naming this workspace, message,
/// recipient and sender, still valid at `expected.now`.
pub fn verify(jws: &str, keys: &KeySet, expected: Expected<'_>) -> Result<Claims, Refusal> {
    let parts: Vec<&str> = jws.split('.').collect();
    let [header, payload, signature] = parts.as_slice() else {
        return Err(Refusal::Malformed);
    };
    let head_bytes = decode_part(header)?;
    let kid = parse_jws_kid(&head_bytes)?;
    let key = keys.get(&kid).ok_or(Refusal::UnknownKey)?;
    let signed = format!("{header}.{payload}");
    let sig_bytes = decode_part(signature)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(signed.as_bytes(), &sig_bytes)
        .map_err(|_| Refusal::BadSignature)?;
    let claims: Claims =
        serde_json::from_slice(&decode_part(payload)?).map_err(|_| Refusal::Claims)?;
    check_claims_shape(&claims)?;
    check_expected_claims(&claims, expected)?;
    check_lifetime(&claims, expected.now)?;
    Ok(claims)
}

fn decode_part(part: &str) -> Result<Vec<u8>, Refusal> {
    URL_SAFE_NO_PAD.decode(part).map_err(|_| Refusal::Malformed)
}

fn parse_jws_kid(head_bytes: &[u8]) -> Result<String, Refusal> {
    let head: Value = serde_json::from_slice(head_bytes).map_err(|_| Refusal::Malformed)?;
    if head["alg"] != "EdDSA" || head["typ"] != "relay-delegation+jws" || head.get("crit").is_some()
    {
        return Err(Refusal::Header);
    }
    head["kid"]
        .as_str()
        .map(str::to_string)
        .ok_or(Refusal::Header)
}

fn action_is_valid(action: &Action) -> bool {
    let class = action.class.as_str();
    let basic = CLASSES.contains(&class)
        && !action.target.trim().is_empty()
        && action.target.chars().count() <= MAX_TARGET
        // Shown exactly: a target the line would change (brackets,
        // control or line-separator characters, runs of spaces) is
        // refused, so the agent redeems exactly what was signed.
        && crate::relay::delivery::policy::one_line(&action.target) == action.target
        && action.conditions.len() <= MAX_CONDITIONS
        && action.conditions.iter().all(Condition::is_valid);
    if !basic {
        return false;
    }
    let class_ok = match class {
        CONFIG_CHANGE => action.config_change().is_some(),
        PR_OPS => action.pr_op().is_some(),
        PUSH => action.push_op().is_some(),
        _ => true,
    };
    let conditions_ok = match class {
        PROMPT_APPROVAL => action.conditions.is_empty(),
        CONFIG_CHANGE | PUSH => action.conditions.iter().all(|c| c.kind == "not_before"),
        _ => true,
    };
    class_ok && conditions_ok
}

fn check_claims_shape(claims: &Claims) -> Result<(), Refusal> {
    let actions_ok = !claims.actions.is_empty()
        && claims.actions.len() <= MAX_ACTIONS
        && claims.actions.iter().all(action_is_valid);
    // A config change is always single use.
    if claims.changes_config() && !claims.single_use {
        return Err(Refusal::Claims);
    }
    if claims.v != 1
        || !matches!(claims.tier.as_str(), "D" | "O")
        || !matches!(claims.standing.as_str(), "own_owner" | "code_owner")
        || !actions_ok
        || claims.approval_id.is_empty()
        || claims.delegate_agent_id.is_empty()
    {
        return Err(Refusal::Claims);
    }
    Ok(())
}

fn check_expected_claims(claims: &Claims, expected: Expected<'_>) -> Result<(), Refusal> {
    if claims.ws != expected.workspace_id {
        return Err(Refusal::WrongWorkspace);
    }
    if claims.message_id != expected.message_id {
        return Err(Refusal::WrongMessage);
    }
    if claims.recipient_agent_id != expected.recipient_agent_id {
        return Err(Refusal::WrongRecipient);
    }
    if expected
        .sender_id
        .is_some_and(|sender| sender != claims.delegate_agent_id)
    {
        return Err(Refusal::WrongSender);
    }
    Ok(())
}

fn check_lifetime(claims: &Claims, now: i64) -> Result<(), Refusal> {
    if claims.exp <= now {
        return Err(Refusal::Expired);
    }
    // Checked arithmetic: a signed claim with an out-of-range time
    // is refused, never wrapped.
    if claims.iat > now + SKEW_SECS
        || claims
            .exp
            .checked_sub(now)
            .is_none_or(|left| left > MAX_LIFETIME_SECS)
        || claims
            .exp
            .checked_sub(claims.iat)
            .is_none_or(|life| life > MAX_LIFETIME_SECS)
        || claims.exp < claims.iat
    {
        return Err(Refusal::Lifetime);
    }
    // The approval's own window, when signed, never ends before this
    // attestation does, nor later than any approval lives.
    if claims.approval_exp.is_some_and(|until| {
        until < claims.exp
            || until
                .checked_sub(claims.iat)
                .is_none_or(|life| life > MAX_APPROVAL_SECS)
    }) {
        return Err(Refusal::Lifetime);
    }
    Ok(())
}

/// Where this build's site publishes Cloud's delegation keys: Cloud's own
/// `/.well-known` under its `/cloud` base, then the site's root. The site is
/// the one the build was made for (`links::built_in_site_url`), never a
/// value read at run time.
pub fn keys_urls(site: &str) -> [String; 2] {
    [
        format!("{site}/cloud/.well-known/relay-delegation-keys.json"),
        format!("{site}/.well-known/relay-delegation-keys.json"),
    ]
}

/// Reads Cloud's JWKS; `None` when it could not be read.
pub type Fetch = Arc<dyn Fn() -> BoxFuture<'static, Option<Value>> + Send + Sync>;

/// Cloud's delegation keys as last read, kept for [`KEYS_FOR`].
#[derive(Default)]
pub struct Keys {
    cached: Mutex<Option<(Instant, KeySet)>>,
    /// The last read an unknown key id caused.
    pub(super) unknown_read: Mutex<Option<Instant>>,
    /// Replaces the read of this build's site, in tests.
    fetch: Mutex<Option<Fetch>>,
    /// Held while the keys are read, so reads never overlap.
    reading: tokio::sync::Mutex<()>,
    /// When a read last failed: lookups within [`FAILED_READ_FOR`] after it
    /// share that failure rather than each reading again.
    failed_at: Mutex<Option<Instant>>,
}

impl Keys {
    /// Reads the keys with `fetch` from now on, in place of this build's
    /// site.
    pub fn set_fetch(&self, fetch: Fetch) {
        *self.fetch.lock().unwrap_or_else(PoisonError::into_inner) = Some(fetch);
        *self.cached.lock().unwrap_or_else(PoisonError::into_inner) = None;
        *self
            .failed_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    async fn read(&self) -> Option<KeySet> {
        let fetch = self
            .fetch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let jwks = match fetch {
            Some(fetch) => fetch().await,
            None => fetch_site_keys().await,
        };
        let keys = jwks
            .filter(|jwks| jwks["keys"].is_array())
            .map(|jwks| KeySet::parse(&jwks));
        *self
            .failed_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = keys.is_none().then(Instant::now);
        let keys = keys?;
        // An empty JWKS is an authoritative answer. Replace the prior set
        // so a refresh that withdraws all keys does not keep trusting them.
        *self.cached.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((Instant::now(), keys.clone()));
        Some(keys)
    }

    /// The keys last read, while within [`KEYS_FOR`].
    fn fresh(&self) -> Option<KeySet> {
        self.cached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .filter(|(at, _)| at.elapsed() < KEYS_FOR)
            .map(|(_, keys)| keys)
    }

    /// The keys to check a JWS with key id `kid` against: those last read
    /// within [`KEYS_FOR`], read again when older or when they lack `kid`
    /// (at most once per [`UNKNOWN_KID_EVERY`]). Reads are one at a time:
    /// a lookup that arrives while one is in flight waits for it and uses
    /// its result, and an older read can never replace a newer one.
    pub async fn for_kid(&self, kid: &str) -> Option<KeySet> {
        if let Some(keys) = self.fresh().filter(|keys| keys.get(kid).is_some()) {
            return Some(keys);
        }
        let _reading = self.reading.lock().await;
        // A read that failed just now (perhaps while this one waited) is
        // shared, not repeated.
        let failed_recently = self
            .failed_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|at| at.elapsed() < FAILED_READ_FOR);
        // A read that finished while this one waited may have brought it.
        match self.fresh() {
            Some(keys) if keys.get(kid).is_some() => Some(keys),
            // A read that failed just now is shared here too.
            Some(keys) if failed_recently => Some(keys),
            Some(keys) => {
                {
                    let mut last = self
                        .unknown_read
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if last.is_some_and(|last| last.elapsed() < UNKNOWN_KID_EVERY) {
                        return Some(keys);
                    }
                    *last = Some(Instant::now());
                }
                Some(self.read().await.unwrap_or(keys))
            }
            None if failed_recently => None,
            None => self.read().await,
        }
    }
}

/// Cloud's JWKS from this build's site ([`keys_urls`]).
async fn fetch_site_keys() -> Option<Value> {
    for url in keys_urls(crate::relay::links::built_in_site_url()) {
        let Ok(answer) = crate::relay::cloud_http::send("GET", url, None, None, KEYS_TIMEOUT).await
        else {
            return None;
        };
        if answer.ok() && answer.body["keys"].is_array() {
            return Some(answer.body);
        }
        if answer.status != 404 {
            return None;
        }
    }
    None
}
