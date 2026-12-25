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
    offer(config, table, uid, sid, binding, message_id, text, false)
}

/// A Relay Connect message for `sid`: offered to its hooks on the
/// conversation's Connect thread and observed until the handover is recorded.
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
}

/// Observes an existing claim or offers the message to the next hook. With
/// `first_text`, retries keep the initial text until the claim expires or
/// the hook takes it.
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
) -> InjectOutcome {
    if !super::proof::SUPPORTED {
        return InjectOutcome::Refused(super::proof::UNSUPPORTED.into());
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
    // Finish a pending input release before interpreting its claim. The
    // previous attempt may have proved it never wrote to agy's input.
    if finish_input_release(config, &claim_id).is_err() {
        return InjectOutcome::Retry("Could not record the Antigravity delivery claim.".into());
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
    let offered = if first_text {
        config.inbox.offer_kept(&thread, &claim_id, text)
    } else {
        config.inbox.offer(&thread, &claim_id, text)
    };
    if offered.is_err() {
        return InjectOutcome::Retry("Could not record the Antigravity delivery offer.".into());
    }
    InjectOutcome::WaitingForTurn(
        "Waiting for this Antigravity conversation's next invocation or waiting stop hook.".into(),
    )
}

/// Takes back an unclaimed offer or reports what an existing claim proves.
pub(crate) fn withdraw(config: &AntigravityConfig, sid: &str, message_id: &str) -> InjectOutcome {
    if !crate::relay::store::is_uuid(sid) {
        return InjectOutcome::Refused("Invalid Antigravity conversation id.".into());
    }
    let claim_id = format!("{sid}:{message_id}");
    let mut claim = config.inbox.revoke_offer(&claim_id);
    if claim == Claimed::Elsewhere {
        // An input attempt may have proved it never wrote the turn. Keep
        // waiting if that release is still pending, rather than settle it
        // as an uncertain handoff.
        claim = if finish_input_release(config, &claim_id).is_ok() {
            config.inbox.revoke_offer(&claim_id)
        } else {
            Claimed::Unknown
        };
    }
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
    fn withdrawing_a_registered_message_preserves_the_connect_offer() {
        let home = tempfile::tempdir().unwrap();
        let config = open(home.path());
        config.prepare().unwrap();
        let registered_thread = format!("{SID}:agent-1:100");
        let connect_thread = format!("{SID}:{CONNECT_BINDING}");
        config
            .inbox
            .offer(&registered_thread, &format!("{SID}:registered"), "Relay")
            .unwrap();
        config
            .inbox
            .offer_kept(&connect_thread, &format!("{SID}:room"), "Connect")
            .unwrap();
        assert!(matches!(
            withdraw(&config, SID, "registered"),
            InjectOutcome::Refused(_)
        ));
        assert!(!config.inbox.has_offered(&registered_thread));
        assert!(config.inbox.has_offered(&connect_thread));
    }

    #[test]
    fn withdrawal_finishes_an_unrecorded_agy_input_release_and_keeps_other_offers() {
        let home = tempfile::tempdir().unwrap();
        let config = open(home.path());
        let claim = claim_input(&config, SID, "m1").unwrap();
        let thread = format!("{SID}:binding");
        config
            .inbox
            .offer(&thread, &format!("{SID}:m2"), "another pending message")
            .unwrap();
        config.inbox.fail_journal_writes(true);
        release_input(&config, claim);
        assert!(matches!(
            withdraw(&config, SID, "m1"),
            InjectOutcome::WaitingForTurn(_)
        ));
        config.inbox.fail_journal_writes(false);
        assert!(matches!(
            withdraw(&config, SID, "m1"),
            InjectOutcome::Refused(_)
        ));
        assert_eq!(config.inbox.claimed(&format!("{SID}:m1")), Claimed::Free);
        assert!(config.inbox.has_offered(&thread));
    }

    #[test]
    fn withdrawal_preserves_an_agy_input_claim_with_unknown_handoff() {
        let home = tempfile::tempdir().unwrap();
        let config = open(home.path());
        let _claim = claim_input(&config, SID, "m1").unwrap();
        assert!(matches!(
            withdraw(&config, SID, "m1"),
            InjectOutcome::InDoubt(_)
        ));
        assert_eq!(
            claim_input(&config, SID, "m1").err(),
            Some(InputTaken::Claimed)
        );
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
