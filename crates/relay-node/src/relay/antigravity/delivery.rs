//! Durable hook-inbox delivery for Antigravity conversations.
use super::receipts::recorded;
use super::{sessions, AntigravityConfig};
use crate::relay::codex::turn_hook::Claimed;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::ProcessTable;
use std::time::Duration;

pub fn send(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    sid: &str,
    binding: &str,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    if !super::proof::SUPPORTED {
        return InjectOutcome::Refused(
            "Antigravity live delivery is currently available only on macOS.".into(),
        );
    }
    if !crate::relay::store::is_uuid(sid) {
        return InjectOutcome::Refused("Invalid Antigravity conversation id.".into());
    }
    let thread = format!("{sid}:{binding}");
    let claim_id = format!("{sid}:{message_id}");
    if config.prepare().is_err() {
        return InjectOutcome::Retry(
            "Could not open the Antigravity delivery state directory.".into(),
        );
    }
    if let Some(outcome) = receipt(config, sid, message_id, config.inbox.claimed(&claim_id)) {
        return outcome;
    }
    if !config.enabled() {
        return InjectOutcome::Waiting(
            "Enable Antigravity hooks in ~/.gemini/config/hooks.json to receive Agent Relay messages."
                .into(),
        );
    }
    if sessions::session(config, table, uid, sid).is_none() {
        return InjectOutcome::Waiting(
            "That Antigravity conversation is not open in a live Antigravity runtime.".into(),
        );
    }
    if config.inbox.offer(&thread, &claim_id, text).is_err() {
        return InjectOutcome::Retry("Could not record the Antigravity delivery offer.".into());
    }
    InjectOutcome::WaitingForTurn(
        "Waiting for this Antigravity conversation's next invocation or waiting stop hook.".into(),
    )
}

/// Takes back an unclaimed offer or reports the hook's existing receipt.
pub(crate) fn withdraw(config: &AntigravityConfig, sid: &str, message_id: &str) -> InjectOutcome {
    if !crate::relay::store::is_uuid(sid) {
        return InjectOutcome::Refused("Invalid Antigravity conversation id.".into());
    }
    let claim_id = format!("{sid}:{message_id}");
    let claim = config.inbox.revoke_offer(&claim_id);
    if claim == Claimed::Unknown {
        return InjectOutcome::WaitingForTurn(
            "Could not confirm withdrawal of the Antigravity delivery offer.".into(),
        );
    }
    receipt(config, sid, message_id, claim)
        .unwrap_or_else(|| InjectOutcome::Refused(super::ownership::REFUSAL.into()))
}

fn receipt(
    config: &AntigravityConfig,
    sid: &str,
    message_id: &str,
    claim: Claimed,
) -> Option<InjectOutcome> {
    match claim {
        Claimed::Hook { at_ms } => {
            if recorded(config, sid, message_id) {
                return Some(InjectOutcome::Delivered);
            }
            if config.inbox.since(at_ms) < Duration::from_secs(30) {
                return Some(InjectOutcome::Accepted(
                    "Antigravity is accepting the hook message.".into(),
                ));
            }
            Some(InjectOutcome::InDoubt(
                "The Antigravity hook claimed this message, but transcript acceptance is unconfirmed; it will not be submitted again."
                    .into(),
            ))
        }
        Claimed::Unknown | Claimed::Elsewhere => Some(InjectOutcome::InDoubt(
            "The Antigravity delivery claim is unavailable or belongs to another route.".into(),
        )),
        Claimed::Free if recorded(config, sid, message_id) => Some(InjectOutcome::Delivered),
        _ => None,
    }
}
