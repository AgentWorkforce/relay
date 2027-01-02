//! Delegated approval conditions, actions, claims, and verified attestations.
use super::{CONFIG_CHANGE, PR_OPS, PUSH};
use serde::{Deserialize, Serialize};

/// One structured condition (§5.5): checked by Cloud at redeem.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

impl Condition {
    /// Whether it is a v1 condition with the fields its type needs.
    pub fn is_valid(&self) -> bool {
        match self.kind.as_str() {
            "ci_green" | "mergeable" => true,
            "head_sha" => self.sha.as_deref().is_some_and(|sha| {
                sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }),
            "reviews_approved" => self.min.is_some_and(|min| (1..=10).contains(&min)),
            "not_before" => self
                .at
                .as_deref()
                .is_some_and(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok()),
            _ => false,
        }
    }

    /// The condition in words, as the delegate line lists it.
    pub fn words(&self) -> String {
        match self.kind.as_str() {
            "ci_green" => "CI is green".into(),
            "head_sha" => format!(
                "head is {}",
                self.sha
                    .as_deref()
                    .unwrap_or_default()
                    .chars()
                    .take(8)
                    .collect::<String>()
            ),
            "reviews_approved" => match self.min.unwrap_or(1) {
                1 => "it has 1 approving review".into(),
                min => format!("it has {min} approving reviews"),
            },
            "mergeable" => "it is mergeable".into(),
            "not_before" => format!("not before {}", self.at.as_deref().unwrap_or_default()),
            other => other.to_string(),
        }
    }
}

/// One approved action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub class: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Action {
    /// A `config_change` action's target as (agent id, setting, value):
    /// `<agent id>:<setting>=<value>`, each part non-empty, no wildcard.
    /// `None` for another class or a malformed target.
    pub fn config_change(&self) -> Option<(&str, &str, &str)> {
        if self.class != CONFIG_CHANGE || self.target.contains('*') {
            return None;
        }
        let (agent, change) = self.target.split_once(':')?;
        let (setting, value) = change.split_once('=')?;
        // Canonical parts only: no whitespace, control or format character
        // that the line would show differently from what is checked.
        let canonical = |part: &str| {
            !part.is_empty()
                && !part.chars().any(|c| {
                    c.is_whitespace() || crate::relay::delivery::policy::is_control_or_newline(c)
                })
        };
        (canonical(agent) && canonical(setting) && canonical(value))
            .then_some((agent, setting, value))
    }

    /// A `pr_ops` action's target as (pull request, operation in words):
    /// `owner/repo#N:<op>`, `<op>` one of `open`, `close`, `reopen`,
    /// `label=<name>`, `unlabel=<name>`, `request_review=<login>`,
    /// `rerun_ci` or `comment`. `None` for another class or a malformed
    /// target.
    pub fn pr_op(&self) -> Option<(&str, String)> {
        if self.class != PR_OPS {
            return None;
        }
        // The pull request ends at its number; the operation is everything
        // after the colon that follows it (a label may hold colons).
        let hash = self.target.find('#')?;
        let digits = self.target[hash + 1..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        let end = hash + 1 + digits;
        let (pull, rest) = self.target.split_at(end);
        let op = rest.strip_prefix(':')?;
        // Exactly `owner/repo`: two non-empty parts.
        let repo = &pull[..hash];
        if digits == 0 || !is_owner_repo(repo) {
            return None;
        }
        Some((pull, pr_op_words(op)?))
    }

    /// A `push` action's target as (repository, operation in words):
    /// `owner/repo:<branch>@<sha40>` or `owner/repo:pr-open:<head>[-><base>]`.
    /// `None` for another class or a malformed target. Shape only: which
    /// branches may be pushed is Cloud's to decide, at attest and at redeem.
    pub fn push_op(&self) -> Option<(&str, String)> {
        if self.class != PUSH {
            return None;
        }
        let (repo, rest) = self.target.split_once(':')?;
        let (owner, name) = repo.split_once('/')?;
        if !is_push_segment(owner)
            || !is_push_segment(name)
            || repo.contains('#')
            || name.contains('/')
        {
            return None;
        }
        let words = match rest.strip_prefix("pr-open:") {
            Some(heads) => match heads.split_once("->") {
                None if is_push_segment(heads) => format!("open a pull request from {heads}"),
                Some((head, base))
                    if is_push_segment(head) && is_push_segment(base) && !base.contains("->") =>
                {
                    format!("open a pull request from {head} into {base}")
                }
                _ => return None,
            },
            None => {
                // A branch may hold `@`: the commit follows the last one.
                let (branch, sha) = rest.rsplit_once('@')?;
                let commit = sha.len() == 40
                    && sha
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                if !is_push_segment(branch) || !commit {
                    return None;
                }
                format!("push {} without force to {branch}", &sha[..8])
            }
        };
        Some((repo, words))
    }

    /// The action in words, as the delegate line lists it: `merge X if CI
    /// is green and head is 3f2a1c9e`, or for a `config_change`, `change
    /// <setting> to <value> on @<agent id>`.
    pub fn words(&self) -> String {
        use crate::relay::delivery::policy::one_line;
        // The exact class and target to redeem, when the words do not
        // already read as them.
        let exact = format!(
            "(redeem as {} {})",
            one_line(&self.class),
            one_line(&self.target)
        );
        let action = match self.config_change() {
            Some((agent, setting, value)) => format!(
                "change {} to {} on @{} {exact}",
                one_line(setting),
                one_line(value),
                one_line(agent)
            ),
            None => match self.pr_op().or_else(|| self.push_op()) {
                Some((pull, op)) => format!("{} on {} {exact}", one_line(&op), one_line(pull)),
                None => format!("{} {}", one_line(&self.class), one_line(&self.target)),
            },
        };
        let conditions: Vec<String> = self
            .conditions
            .iter()
            .map(|condition| one_line(&condition.words()))
            .collect();
        match conditions.as_slice() {
            [] => action,
            [only] => format!("{action} if {only}"),
            [rest @ .., last] => format!("{action} if {} and {last}", rest.join(", ")),
        }
    }
}

fn is_owner_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let shaped = matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(name), None) if !owner.is_empty() && !name.is_empty()
    );
    shaped && !repo.contains(['#', ':']) && !repo.chars().any(char::is_whitespace)
}

fn pr_op_words(op: &str) -> Option<String> {
    let label = |value: &str| {
        !value.is_empty() && value.trim() == value && !value.chars().any(char::is_control)
    };
    let named = |value: &str| {
        !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control())
    };
    match op.split_once('=') {
        None => match op {
            "open" | "close" | "reopen" | "comment" => Some(op.to_string()),
            "rerun_ci" => Some("re-run CI".to_string()),
            _ => None,
        },
        // A label may hold single spaces (`help wanted`); the target's
        // exactness check refuses leading, trailing or repeated ones.
        Some(("label", name)) if label(name) => Some(format!("label {name}")),
        Some(("unlabel", name)) if label(name) => Some(format!("unlabel {name}")),
        Some(("request_review", login)) if named(login) => {
            Some(format!("request review from {login}"))
        }
        Some(_) => None,
    }
}

fn is_push_segment(value: &str) -> bool {
    !value.is_empty()
        && !value.chars().any(|c| {
            matches!(c, ':' | '*')
                || c.is_whitespace()
                || crate::relay::delivery::policy::is_control_or_newline(c)
        })
}

/// The claims of Cloud's attestation (wire contract v1, §16.4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub v: u64,
    pub ws: String,
    pub owner_id: String,
    #[serde(default)]
    pub owner_display: Option<String>,
    pub delegate_agent_id: String,
    pub grant_id: String,
    pub message_id: String,
    pub recipient_agent_id: String,
    pub approval_id: String,
    pub tier: String,
    pub actions: Vec<Action>,
    /// `own_owner` or `code_owner`: why the owner may approve for this
    /// recipient (§5.4). Absent reads as `own_owner`.
    #[serde(default = "own_owner")]
    pub standing: String,
    pub single_use: bool,
    /// The owner's words as the delegate quoted them, or `None` once
    /// redacted. Signed, but never printed in the delegate line: the
    /// message's own text carries it.
    #[serde(default)]
    pub quote: Option<String>,
    pub iat: i64,
    /// When this attestation expires: a few minutes after `iat`, so a
    /// delivery is verified fresh. It is not how long the approval lasts.
    pub exp: i64,
    /// When the approval itself expires, as Cloud checks it at redeem: the
    /// window the delegate line states. `None` from a signer that predates
    /// it, when the line falls back to `exp`.
    #[serde(default)]
    pub approval_exp: Option<i64>,
    pub jti: String,
}

fn own_owner() -> String {
    "own_owner".into()
}

impl Claims {
    /// Whether any action is a `config_change` (always single use).
    pub fn changes_config(&self) -> bool {
        self.actions
            .iter()
            .any(|action| action.class == CONFIG_CHANGE)
    }

    /// Whether the owner's standing is as a code owner of the target.
    pub fn code_owner(&self) -> bool {
        self.standing == "code_owner"
    }

    /// Until when the approval may be redeemed, for the delegate line: the
    /// signed `approval_exp`, else this attestation's own `exp`.
    pub fn redeemable_until(&self) -> i64 {
        self.approval_exp.unwrap_or(self.exp)
    }
}

/// An attestation this core verified, with the JWS it came as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attestation {
    pub claims: Claims,
    pub jws: String,
}
