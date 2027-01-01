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
    let message = HookMessage {
        sid,
        binding,
        message_id,
        text,
        first_text: false,
    };
    offer(config, table, uid, message).unwrap_or_else(|| {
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
    let message = HookMessage {
        sid,
        binding: CONNECT_BINDING,
        message_id,
        text,
        first_text: true,
    };
    offer(config, table, uid, message).unwrap_or_else(|| {
        InjectOutcome::WaitingForTurn(
            "Waiting for this Antigravity conversation's next invocation or waiting stop hook."
                .into(),
        )
    })
}

/// A message for `sid`'s hooks on `binding`'s thread. With `first_text`, its
/// offer keeps the text it was first made with, until a hook takes it or its
/// claim's lifetime ends (`TurnInbox::offer_kept`).
struct HookMessage<'a> {
    sid: &'a str,
    binding: &'a str,
    message_id: &'a str,
    text: &'a str,
    first_text: bool,
}

/// The outcome of offering `message` to its conversation's hooks, or `None`
/// once it is offered and waits for a hook.
fn offer(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    message: HookMessage<'_>,
) -> Option<InjectOutcome> {
    let HookMessage {
        sid,
        binding,
        message_id,
        text,
        first_text,
    } = message;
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
    // An input claim (`claim_input`) whose release was not recorded is
    // finished first, so a message never written to agy's input is not
    // taken for one that may have been.
    if finish_input_release(config, &claim_id).is_err() {
        return Some(InjectOutcome::Retry(
            "Could not record the Antigravity delivery claim.".into(),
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

/// A message of a conversation claimed for the conversation's own input (a
/// spawned `agy`'s stream-json stdin, `harness::agy`) before it is written
/// there, so no hook of that conversation hands it over as well.
pub struct InputClaim {
    claim_id: String,
    probe: crate::relay::codex::turn_hook::ProbeClaim,
}

/// Why a message may not be written to its conversation's input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputTaken {
    /// A hook took it; that route (`send`) answers for it.
    Hook,
    /// It was claimed for the input before, by an attempt that may have
    /// written it (a core that stopped before recording the outcome).
    Claimed,
    /// The claim could not be written, so nothing may hand it over yet.
    Unrecorded,
}

impl std::fmt::Display for InputTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            InputTaken::Hook => "a hook already took the message",
            InputTaken::Claimed => "an earlier attempt already claimed the message",
            InputTaken::Unrecorded => "the claim on the message could not be recorded",
        })
    }
}

impl std::error::Error for InputTaken {}

/// Claims `message_id` of conversation `sid` for its own input, as `send`
/// keys it. Only a new claim may be written: one an earlier attempt left
/// may already be on the input, and writing it again would repeat the turn.
pub fn claim_input(
    config: &AntigravityConfig,
    sid: &str,
    message_id: &str,
) -> Result<InputClaim, InputTaken> {
    use crate::relay::codex::turn_hook::Taken;
    if config.prepare().is_err() {
        return Err(InputTaken::Unrecorded);
    }
    let claim_id = format!("{sid}:{message_id}");
    // An earlier attempt's release that could not be recorded is finished
    // first: claiming again would make its token stale.
    finish_input_release(config, &claim_id).map_err(|_| InputTaken::Unrecorded)?;
    // An existing claim is only observed: replacing its token would keep
    // the attempt holding it from releasing it.
    match config.inbox.claim_new_elsewhere(&claim_id) {
        Ok(probe) if probe.fresh() => Ok(InputClaim { claim_id, probe }),
        Ok(_) => Err(InputTaken::Claimed),
        Err(Taken::Hook { .. }) => Err(InputTaken::Hook),
        Err(Taken::Unrecorded) => Err(InputTaken::Unrecorded),
    }
}

/// Finishes the release of `claim_id`'s input claim that an earlier attempt
/// could not record, if there is one: both the one kept in memory
/// (`release_input`) and one whose receipt is on disk.
fn finish_input_release(config: &AntigravityConfig, claim_id: &str) -> std::io::Result<()> {
    let mut pending = config
        .input_releases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(probe) = pending.get(claim_id) {
        config.inbox.release_probe(claim_id, probe)?;
    }
    config.inbox.retry_probe_release(claim_id)?;
    pending.remove(claim_id);
    Ok(())
}

/// Gives back a claim whose message was never written, so a later attempt
/// may take any route again. A release that cannot be recorded now is
/// kept and finished before the message is next claimed.
pub fn release_input(config: &AntigravityConfig, claim: InputClaim) {
    if config
        .inbox
        .release_probe(&claim.claim_id, &claim.probe)
        .is_err()
    {
        config
            .input_releases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(claim.claim_id, claim.probe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "15c782ea-728f-47c9-be33-722f414b9f5b";

    fn open(home: &std::path::Path) -> AntigravityConfig {
        AntigravityConfig::from_env(&|_| None, home)
    }

    #[test]
    fn a_message_claimed_for_the_input_before_is_never_written_again() {
        let home = tempfile::tempdir().unwrap();
        let config = open(home.path());
        let claim = claim_input(&config, SID, "m1").expect("a new claim");
        // Written, and the core stopped before recording it: a retry, here
        // or in a new core, must not repeat the turn.
        drop(claim);
        assert_eq!(
            claim_input(&config, SID, "m1").err(),
            Some(InputTaken::Claimed)
        );
        let restarted = open(home.path());
        assert_eq!(
            claim_input(&restarted, SID, "m1").err(),
            Some(InputTaken::Claimed)
        );
    }

    /// A second attempt that finds the message claimed leaves the claim
    /// as it is, so the attempt holding it can still give it back.
    #[test]
    fn an_attempt_that_finds_a_claim_keeps_its_holder_able_to_release_it() {
        let home = tempfile::tempdir().unwrap();
        let config = open(home.path());
        let first = claim_input(&config, SID, "m1").expect("a new claim");
        assert_eq!(
            claim_input(&config, SID, "m1").err(),
            Some(InputTaken::Claimed)
        );
        // The first was never written: its release still counts.
        release_input(&config, first);
        assert!(claim_input(&config, SID, "m1").is_ok());
    }

    /// The hook route finishes an input release left unrecorded, so a
    /// message never written to agy's input is not left in doubt.
    #[test]
    fn the_hook_route_finishes_an_input_release_left_unrecorded() {
        if !super::super::proof::SUPPORTED {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let config = open(home.path());
        let claim = claim_input(&config, SID, "m1").unwrap();
        config.inbox.fail_journal_writes(true);
        release_input(&config, claim);
        config.inbox.fail_journal_writes(false);
        let table = crate::relay::process::FakeProcesses::default();
        let outcome = send(&config, &table, 0, SID, "b", "m1", "hello");
        assert!(!matches!(outcome, InjectOutcome::InDoubt(_)), "{outcome:?}");
        assert!(matches!(
            config.inbox.claimed(&format!("{SID}:m1")),
            Claimed::Free
        ));
    }

    #[test]
    fn a_released_claim_may_be_taken_again_even_once_its_release_failed() {
        let home = tempfile::tempdir().unwrap();
        let config = open(home.path());
        let claim = claim_input(&config, SID, "m1").unwrap();
        release_input(&config, claim);
        let claim = claim_input(&config, SID, "m1").expect("released, so new");
        // A release that cannot be written is kept and finished first.
        config.inbox.fail_journal_writes(true);
        release_input(&config, claim);
        assert_eq!(
            claim_input(&config, SID, "m1").err(),
            Some(InputTaken::Unrecorded)
        );
        config.inbox.fail_journal_writes(false);
        assert!(claim_input(&config, SID, "m1").is_ok());
    }
}
