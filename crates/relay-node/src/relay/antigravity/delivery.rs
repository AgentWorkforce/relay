//! Durable hook-inbox delivery for Antigravity conversations.
use super::receipts::recorded;
use super::{sessions, AntigravityConfig};
use crate::relay::codex::turn_hook::Claimed;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::ProcessTable;
use std::time::Duration;

/// The hook-inbox binding of messages from a Relay Connect room. One per
/// conversation: a conversation's Connect deliveries share its
/// `<sid>:connect` thread, which the hook drains after its relay
/// registration's.
pub const CONNECT_BINDING: &str = "connect";

pub fn send(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    sid: &str,
    binding: &str,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    offer(config, table, uid, sid, binding, message_id, text, false).unwrap_or_else(|| {
        InjectOutcome::Waiting(
            "Waiting for this Antigravity conversation's next invocation or waiting stop hook."
                .into(),
        )
    })
}

/// A Relay Connect message for `sid`: offered to its hooks on the
/// conversation's Connect thread. Once offered it is accepted, waiting for
/// the conversation's next hook (`WaitingForTurn`), and later passes observe
/// it here until the hook's handover is recorded in its transcript.
pub fn send_connect(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    sid: &str,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    offer(
        config,
        table,
        uid,
        sid,
        CONNECT_BINDING,
        message_id,
        text,
        true,
    )
    .unwrap_or_else(|| {
        InjectOutcome::WaitingForTurn(
            "Waiting for this Antigravity conversation's next invocation or waiting stop hook."
                .into(),
        )
    })
}

/// The outcome of offering `message_id` to `sid`'s hooks on `binding`'s
/// thread, or `None` once it is offered and waits for a hook. With
/// `first_text`, the offer keeps the text it was first made with, until a
/// hook takes it or its claim's lifetime ends (`TurnInbox::offer_kept`).
#[allow(clippy::too_many_arguments)]
fn offer(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    sid: &str,
    binding: &str,
    message_id: &str,
    text: &str,
    first_text: bool,
) -> Option<InjectOutcome> {
    if !super::proof::SUPPORTED {
        return Some(InjectOutcome::Refused(super::proof::UNSUPPORTED.into()));
    }
    if !crate::relay::store::is_uuid(sid) {
        return Some(InjectOutcome::Refused(
            "Invalid Antigravity conversation id.".into(),
        ));
    }
    let thread = format!("{sid}:{binding}");
    let claim_id = format!("{sid}:{message_id}");
    if config.prepare().is_err() {
        return Some(InjectOutcome::Retry(
            "Could not open the Antigravity delivery state directory.".into(),
        ));
    }
    match config.inbox.claimed(&claim_id) {
        Claimed::Hook { at_ms } => {
            if recorded(config, sid, message_id) {
                return Some(InjectOutcome::Delivered);
            }
            if config.inbox.since(at_ms) < Duration::from_secs(30) {
                return Some(InjectOutcome::Accepted(
                    "Antigravity is accepting the hook message.".into(),
                ));
            }
            return Some(InjectOutcome::InDoubt(
                "The Antigravity hook claimed this message, but transcript acceptance is unconfirmed; it will not be submitted again."
                    .into(),
            ));
        }
        Claimed::Unknown | Claimed::Elsewhere => {
            return Some(InjectOutcome::InDoubt(
                "The Antigravity delivery claim is unavailable or belongs to another route.".into(),
            ));
        }
        Claimed::Free if recorded(config, sid, message_id) => {
            return Some(InjectOutcome::Delivered)
        }
        _ => {}
    }
    if !config.enabled() {
        return Some(InjectOutcome::Waiting(
            "Enable Antigravity hooks in ~/.gemini/config/hooks.json to receive Agent Relay messages."
                .into(),
        ));
    }
    if sessions::session(config, table, uid, sid).is_none() {
        return Some(InjectOutcome::Waiting(
            "That Antigravity conversation is not open in a live Antigravity runtime.".into(),
        ));
    }
    if config
        .prepare()
        .and_then(|()| {
            if first_text {
                config.inbox.offer_kept(&thread, &claim_id, text)
            } else {
                config.inbox.offer(&thread, &claim_id, text)
            }
        })
        .is_err()
    {
        return Some(InjectOutcome::Retry(
            "Could not record the Antigravity delivery offer.".into(),
        ));
    }
    None
}
