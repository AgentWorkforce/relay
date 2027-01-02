//! Owner-named trusted delegates: a message from an agent an owner named in
//! Agent Relay Cloud to relay their approval for named actions.
//!
//! Relaycast marks such a delivery `has_owner_approval` and nothing more;
//! the core never reads the approval from Relaycast. Before the delivery is
//! handed over (and so before it is acknowledged), the core asks Cloud,
//! with the desktop's own signed-in session and the recipient agent's
//! token, to attest it (`POST /workspaces/{ws}/messaging/delegation`). Cloud
//! answers with a compact JWS (EdDSA, Ed25519) naming the message, the
//! recipient and exactly the actions approved. The core checks the
//! signature against the keys Cloud publishes for this build's site
//! ([`keys_urls`], kept for [`KEYS_FOR`] and read again for an unknown key
//! id), that the message, recipient, workspace and sender are this
//! delivery's, and that it has not expired; it then writes
//! `policy::delegate_line` as the message's second line. Anything else
//! (the setting off, a gate-only install, no sign-in, Cloud's `none`, an
//! unreachable Cloud, a bad signature) leaves the message deliverable.
//! Public staging adds a non-authoritative notice with the reason.
//!
//! The person chooses whose delegates count with
//! [`SETTING`] (`delegated_approvals_from`): `off`, `own_owner` or
//! `code_owners` (the default: also delegates of any code owner of each
//! action's target). Cloud applies it; with `off` the core makes no call.
//!
//! An attested `prompt_approval` reply (`approve <ref>` / `deny <ref>`)
//! answers a spawned session's open request as `Approver::Delegate`
//! (`spawn::drive`, [`SPAWN_SETTING`]).
//!
//! A session redeems a single-use approval right before it acts through
//! the session socket's `POST /delegation/redeem`, as its own agent
//! ([`Core::redeem_delegation`]).

#[cfg(test)]
use crate::relay::cloud_session::CloudError;
#[cfg(test)]
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::is_control_or_newline;
#[cfg(test)]
use crate::relay::delivery::policy::Delivery;
#[cfg(test)]
use crate::relay::store::Registration;
use crate::relay::store::Store;
#[cfg(test)]
use crate::relay::workspace::Secret;
#[cfg(test)]
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
#[cfg(test)]
use base64::Engine;
#[cfg(test)]
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
#[cfg(test)]
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

mod actions;
mod core;
mod jws;

pub use actions::{Action, Attestation, Claims, Condition};
pub use jws::{key_id, keys_urls, verify, Expected, Fetch, KeySet, Keys, Refusal};

/// The setting naming whose delegates' approvals this computer accepts.
pub const SETTING: &str = "delegated_approvals_from";

/// The setting letting the machine owner's delegates approve or deny
/// spawned sessions' requests (`prompt_approval`): on unless the person turns
/// it off.
pub const SPAWN_SETTING: &str = "spawn_delegate_approvals";

/// Why approvals from owners' delegates ([`SETTING`]) are not available on
/// a gate-only install, as `GET /settings` lists it and a change other than
/// `off` is refused.
pub const GATE_ONLY: &str = "Approvals from owners' delegates are not available on this computer: it reaches its workspace only through relaygate, without the Agent Relay Cloud session that attests them.";

/// The action classes an approval may name (wire contract v1, §16.1).
pub const CLASSES: [&str; 11] = [
    "merge",
    "pr_ops",
    "deploy",
    "release",
    "secret_change",
    "destructive",
    "spend",
    "external_comms",
    PROMPT_APPROVAL,
    CONFIG_CHANGE,
    PUSH,
];

/// The class of operations on a pull request, targeting
/// `owner/repo#N:<op>`.
pub const PR_OPS: &str = "pr_ops";

/// The class of pushing one commit to a feature branch
/// (`owner/repo:<branch>@<sha40>`) or opening a pull request from one
/// (`owner/repo:pr-open:<head>[-><base>]`).
pub const PUSH: &str = "push";

/// The class whose one action changes one setting of the recipient session
/// (`<agent id>:<setting>=<value>`, exact): single use, redeemed right
/// before the agent makes the change itself. The node never applies it.
pub const CONFIG_CHANGE: &str = "config_change";

/// Settings a `config_change` may never name: the recipient's delegation
/// settings themselves, or a delegate could widen its own reach (§5.3).
pub const NEVER_CHANGED_BY_DELEGATES: [&str; 2] = [SETTING, SPAWN_SETTING];

/// The class whose one action answers one pending core permission request,
/// targeting `<session agent id>:<request ref>`.
pub const PROMPT_APPROVAL: &str = "prompt_approval";

/// The condition types an action may carry (§5.5).
pub const CONDITIONS: [&str; 5] = [
    "ci_green",
    "head_sha",
    "reviews_approved",
    "mergeable",
    "not_before",
];

/// The most conditions one action may carry.
pub const MAX_CONDITIONS: usize = 5;

/// The longest target an action may name, in characters.
pub const MAX_TARGET: usize = 256;

/// The most actions one approval may name.
pub const MAX_ACTIONS: usize = 20;

/// How long Cloud's keys are used before they are read again.
pub const KEYS_FOR: Duration = Duration::from_secs(60 * 60);

/// The least time between two reads of the keys an unknown key id causes,
/// so a stream of made-up key ids cannot make the core read them each time.
pub const UNKNOWN_KID_EVERY: Duration = Duration::from_secs(30);

/// The longest an attestation may live (Cloud issues 300 seconds), with a
/// minute for clocks that disagree.
pub const MAX_LIFETIME_SECS: i64 = 300 + 60;

/// Clock skew allowed on `iat`.
const SKEW_SECS: i64 = 60;

/// The longest an approval may live (Cloud's `APPROVAL_MAX_MS`, 24 hours),
/// with [`SKEW_SECS`]: a signed `approval_exp` beyond it is refused. The
/// signers (Cloud and Control) clamp `approval_exp` to `iat` + 24 hours, so
/// a window that starts at a send time ahead of their clock stays inside it.
pub const MAX_APPROVAL_SECS: i64 = 24 * 60 * 60 + SKEW_SECS;

/// How long a read of the keys may take.
const KEYS_TIMEOUT: Duration = Duration::from_secs(10);

/// Whose delegates' approvals this computer accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Accept {
    Off,
    OwnOwner,
    CodeOwners,
}

impl Accept {
    /// From narrowest to widest.
    pub const ALL: [Accept; 3] = [Accept::Off, Accept::OwnOwner, Accept::CodeOwners];

    /// As `settings.get` and Cloud's `accept` name it.
    pub fn name(self) -> &'static str {
        match self {
            Accept::Off => "off",
            Accept::OwnOwner => "own_owner",
            Accept::CodeOwners => "code_owners",
        }
    }

    pub fn parse(value: &str) -> Option<Accept> {
        Accept::ALL
            .into_iter()
            .find(|accept| accept.name() == value)
    }

    /// A `settings.set` value, or why it is refused.
    pub fn read(value: &Value) -> Result<Accept, String> {
        value
            .as_str()
            .and_then(Accept::parse)
            .ok_or_else(|| format!("{SETTING} must be \"off\", \"own_owner\" or \"code_owners\"."))
    }

    /// Whether this choice accepts an approval with `standing` (`own_owner`
    /// or `code_owner`): `off` none, `own_owner` the own owner's only.
    pub fn permits(self, standing: &str) -> bool {
        match self {
            Accept::Off => false,
            Accept::OwnOwner => standing == "own_owner",
            Accept::CodeOwners => matches!(standing, "own_owner" | "code_owner"),
        }
    }

    /// Whether `asked` is a wider choice than `current` (the default when
    /// unset or unreadable): only the person makes one.
    pub fn widens(asked: &str, current: Option<&Value>) -> bool {
        let Some(asked) = Accept::parse(asked) else {
            return false;
        };
        let current = current
            .and_then(Value::as_str)
            .and_then(Accept::parse)
            .unwrap_or(Accept::CodeOwners);
        asked > current
    }
}

/// The choice in force: `code_owners` unless the person chose another.
pub fn accept(store: &Store) -> Accept {
    store
        .extras
        .delegated_approvals_from
        .as_deref()
        .and_then(Accept::parse)
        .unwrap_or(Accept::CodeOwners)
}

/// Whether the machine owner's delegates may answer spawned sessions'
/// requests here, as set: on unless the person turned it off.
pub fn spawn_delegate_approvals(store: &Store) -> bool {
    store.extras.spawn_delegate_approvals != Some(false)
}

/// Why an attached approval could not be verified for this delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerificationFailure {
    Disabled,
    GateOnly,
    SignedOut,
    CloudRefusedSignIn,
    DesktopCredentialRequired,
    DesktopProofRequired,
    DesktopProofUnavailable,
    WorkspaceMembershipRequired,
    WorkspaceMembershipUnavailable,
    CloudUnavailable,
    NoDelegateGrant,
    RecipientPolicy,
    ApprovalUnavailable,
    CloudRefused,
    KeysUnreadable,
    NoPublishedKeys,
    UnknownKey,
    InvalidAttestation,
    UnsupportedSource,
}

impl VerificationFailure {
    fn from_cloud_reason(reason: &str) -> Self {
        match reason {
            "not_enabled" => Self::Disabled,
            "not_delegate" => Self::NoDelegateGrant,
            "recipient_policy" => Self::RecipientPolicy,
            "not_pending" | "no_approval" => Self::ApprovalUnavailable,
            "unavailable" => Self::CloudUnavailable,
            _ => Self::CloudRefused,
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Disabled => "delegated approvals are disabled",
            Self::GateOnly => "this installation reaches Relay through relaygate only",
            Self::SignedOut => "desktop is not signed in to Agent Relay Cloud",
            Self::CloudRefusedSignIn => "Cloud refused the desktop sign-in for this workspace",
            Self::DesktopCredentialRequired => {
                "Cloud requires a desktop credential for this workspace"
            }
            Self::DesktopProofRequired => "Cloud requires verified desktop sign-in",
            Self::DesktopProofUnavailable => "Cloud could not check desktop sign-in proof",
            Self::WorkspaceMembershipRequired => "Cloud requires current workspace membership",
            Self::WorkspaceMembershipUnavailable => "Cloud could not check workspace membership",
            Self::CloudUnavailable => "Cloud attestation is unavailable",
            Self::NoDelegateGrant => "Cloud found no eligible delegate grant for the sender",
            Self::RecipientPolicy => "recipient policy does not accept this approval",
            Self::ApprovalUnavailable => "Cloud could not retrieve the pending approval",
            Self::CloudRefused => "Cloud refused to attest the approval",
            Self::KeysUnreadable => "Cloud delegation keys could not be read",
            Self::NoPublishedKeys => "Cloud publishes no usable delegation keys",
            Self::UnknownKey => "Cloud did not publish the attestation's signing key",
            Self::InvalidAttestation => "the signed attestation failed verification",
            Self::UnsupportedSource => "this delivery route does not verify delegated approvals",
        }
    }
}

const PUBLIC_STAGING_SITE: &str = "https://app.public-staging.agentrelay.com";

pub(crate) fn approval_failure_notice(text: String, failure: VerificationFailure) -> String {
    approval_failure_notice_for_site(text, failure, crate::relay::links::built_in_site_url())
}

fn approval_failure_notice_for_site(
    text: String,
    failure: VerificationFailure,
    site: &str,
) -> String {
    if site == PUBLIC_STAGING_SITE {
        return crate::relay::delivery::policy::with_unverified_approval_line(&text, failure);
    }
    text
}

/// How long the core remembers which of a session's identities received an
/// approval (for its redeem): longer than any approval lives (24 hours).
pub const RECIPIENTS_FOR: Duration = Duration::from_secs(25 * 60 * 60);

/// Which agent ids received each verified approval, by approval id: a renamed
/// session has several (the registered one and its aliases), a channel
/// approval reaches several sessions under one id, and a redeem must go to
/// Cloud as the identity the attestation named for that session.
#[derive(Default)]
pub struct Recipients {
    by_approval: Mutex<std::collections::HashMap<String, Vec<(String, Instant)>>>,
}

impl Recipients {
    /// Remembers that `agent_id` received `approval_id`.
    pub fn remember(&self, approval_id: &str, agent_id: &str) {
        let mut map = self
            .by_approval
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for seen in map.values_mut() {
            seen.retain(|(_, at)| at.elapsed() < RECIPIENTS_FOR);
        }
        map.retain(|_, seen| !seen.is_empty());
        let seen = map.entry(approval_id.to_string()).or_default();
        seen.retain(|(id, _)| id != agent_id);
        seen.push((agent_id.to_string(), Instant::now()));
    }

    /// Every agent id that received `approval_id`, when the core saw it.
    pub fn of(&self, approval_id: &str) -> Vec<String> {
        self.by_approval
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(approval_id)
            .into_iter()
            .flatten()
            .filter(|(_, at)| at.elapsed() < RECIPIENTS_FOR)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// How long a failed read of the keys is shared with later lookups, so an
/// outage costs one timeout, not one per waiting delivery.
pub const FAILED_READ_FOR: Duration = Duration::from_secs(30);

/// The longest owner approval the session socket takes, in bytes: above the
/// largest valid v1 object, which is about 161 KB when every character is a
/// four-byte one written as a JSON `\u` escape pair (12 bytes): a 2000-char
/// quote (24 000), 20 actions of a 256-char target, a 280-char note and 5
/// conditions (about 6 800 each), and the other fields.
pub const MAX_OWNER_APPROVAL: usize = 192 * 1024;

/// `raw`, a delegate's `owner_approval` as sent to the session socket, read
/// as a JSON object, unchanged, or why it is refused. Its content is
/// Relaycast's to validate (`400 invalid_owner_approval`); the core never
/// invents, fills in or alters it.
pub fn owner_approval_json(raw: &str) -> Result<serde_json::Map<String, Value>, String> {
    if raw.len() > MAX_OWNER_APPROVAL {
        return Err(format!(
            "owner_approval is at most {MAX_OWNER_APPROVAL} bytes."
        ));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err("owner_approval must be a JSON object.".into()),
    }
}

/// What a redeem came to, as the session socket answers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Redeemed {
    /// Met: `consumed` when a single-use approval was used up by it;
    /// `checked`, for a pull request, the commit Cloud checked
    /// (`{head_sha}`), to pin the merge to; `approver`, when the approval
    /// came from a granted approver, who it is and who granted it
    /// (see [`approver_claim`]).
    Ok {
        consumed: bool,
        checked: Option<Value>,
        approver: Option<Value>,
    },
    /// Cloud's reason code, or `unavailable`; with `condition_unmet`, the
    /// conditions that do not hold yet (the approval is not consumed).
    Refused { reason: String, unmet: Vec<Value> },
}

impl Redeemed {
    pub fn refused(reason: &str) -> Redeemed {
        Redeemed::Refused {
            reason: reason.into(),
            unmet: Vec::new(),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Redeemed::Ok {
                consumed,
                checked,
                approver,
            } => {
                let mut value = json!({"ok": true, "consumed": consumed});
                if let Some(checked) = checked {
                    value["checked"] = checked.clone();
                }
                if let Some(approver) = approver {
                    value["approver"] = approver.clone();
                }
                value
            }
            Redeemed::Refused { reason, unmet } if unmet.is_empty() => {
                json!({"ok": false, "reason": reason})
            }
            Redeemed::Refused { reason, unmet } => {
                json!({"ok": false, "reason": reason, "unmet": unmet})
            }
        }
    }
}

/// Cloud's `approver` claim on a redeemed approval from a granted approver
/// (`{grant_id, agent_id, address, granted_by, granted_by_standing?}`),
/// rebuilt with only those fields. Agents read it to tell whether an
/// approver counts (the approval rules require it, with
/// `granted_by_standing: "code_owner"`), so a malformed claim is dropped
/// whole, never repaired: a missing or empty id, a field that is not a
/// string of at most 256 characters, a control or line-separator character
/// ([`is_control_or_newline`]) or any Unicode format character
/// ([`is_format_char`]), or a standing other than `code_owner` or `none`.
/// An absent standing stays absent; it is not a code owner's OK.
pub(crate) fn approver_claim(answer: &Value) -> Option<Value> {
    let claim = answer.get("approver")?.as_object()?;
    let field = |name: &str| {
        claim
            .get(name)?
            .as_str()
            .filter(|value| {
                !value.is_empty()
                    && value.chars().nth(256).is_none()
                    && !value
                        .chars()
                        .any(|c| is_control_or_newline(c) || is_format_char(c))
            })
            .map(str::to_string)
    };
    let mut rebuilt = serde_json::Map::new();
    for name in ["grant_id", "agent_id", "address", "granted_by"] {
        rebuilt.insert(name.into(), Value::String(field(name)?));
    }
    match claim.get("granted_by_standing") {
        None => {}
        Some(Value::String(standing)) if standing == "code_owner" || standing == "none" => {
            rebuilt.insert(
                "granted_by_standing".into(),
                Value::String(standing.clone()),
            );
        }
        Some(_) => return None,
    }
    Some(Value::Object(rebuilt))
}

/// Whether `c` is a Unicode format character (general category `Cf`; the same
/// set in Unicode 16 and 17), such as U+061C ARABIC LETTER MARK or a tag
/// character. [`is_control_or_newline`] covers only some of them, and
/// `char::is_control` none, so an approver claim checks the whole category, as
/// the SDK does with `\p{Cf}`.
fn is_format_char(c: char) -> bool {
    matches!(c,
        '\u{AD}' | '\u{600}'..='\u{605}' | '\u{61C}' | '\u{6DD}' | '\u{70F}'
        | '\u{890}'..='\u{891}' | '\u{8E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}'
        | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}' | '\u{110CD}'
        | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// An approval id as Cloud issues them: `apv_` and 8 to 64 letters and
/// digits.
pub fn is_approval_id(value: &str) -> bool {
    value.strip_prefix("apv_").is_some_and(|rest| {
        (8..=64).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Cloud's reason as the log shows it: the code itself when it is one
/// (lowercase letters and underscores, at most 64), never other text.
fn reason_code(reason: &str) -> &str {
    let is_code = !reason.is_empty()
        && reason.len() <= 64
        && reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    match is_code {
        true => reason,
        false => "no reason code",
    }
}

fn log(message: std::fmt::Arguments<'_>) {
    crate::relay::diagnostics::write(format_args!("relay: delegate approval: {message}"));
}

#[cfg(test)]
#[path = "delegation/test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "delegation/tests.rs"]
mod tests;
