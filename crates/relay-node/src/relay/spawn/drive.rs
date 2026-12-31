//! Relay transport for a spawned Codex thread's pending app-server requests,
//! and the machine owner's native turns.
//!
//! The verified machine owner's direct messages can start native user turns.
//! Choices, forms, input and local verification are sent to the owner. For
//! non-interactive agent spawns, permission prompts go to the agent that
//! spawned the session only, never also to the machine owner, while the
//! owner's approval settings allow it (`Core::send_approval`). The owner is
//! sent them only after turning approvals from the spawning agent off, or
//! when the spawning agent is unknown or gone and the prompt would otherwise
//! expire unanswered. Unsent prompts stay pending until they can be sent or
//! expire. The first valid
//! answer is recorded in the diagnostics log. With
//! **Approvals from workspace leaders** on (`settings::leader_approvals`,
//! off unless the machine owner turns it on), each listed workspace leader
//! is sent the requests it may approve or deny and may approve or deny them
//! as the machine owner could, whatever the spawn's approval profile
//! (`Approver::Leader`, `relay::leaders`); choices, forms, input and local
//! verification stay with the owner. With **Approvals from the owner's
//! delegates** on (`spawn_delegate_approvals`, on unless turned off), a
//! delegate of the machine owner whose reply carries an owner approval that
//! Agent Relay Cloud attests as a `prompt_approval` of exactly that request
//! may approve or deny it too (`Approver::Delegate`, `delegate`).

use super::wire::ApprovalProfile;
use crate::relay::client;
use crate::relay::codex::app_server::drive::{Notice, ReplyResult};
use crate::relay::contract::agents::WorkspaceLeader;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::{Delivery, MessageRef};
use crate::relay::harness::codex;
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps;
use crate::relay::state::SpawnClaimState;
use crate::relay::store::{Registration, SpawnRequester, Target};
use crate::relay::workspace::Secret;
use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

pub(crate) mod claude;
mod delegate;
mod native_input;
mod pairs;
mod replies;
mod requester;
mod routing;
pub(crate) use crate::relay::harness::runtime::ReplyDecision;
pub(crate) use delegate::DelegateApprover;

/// The known requester of a session still assigned to an agent profile.
fn permission_requester(registration: &Registration) -> Option<&SpawnRequester> {
    let spawn = registration.spawn.as_ref()?;
    if spawn.taken_over_at.is_some() || spawn.approval_profile == Some(ApprovalProfile::Interactive)
    {
        return None;
    }
    spawn
        .requester
        .as_ref()
        .filter(|requester| !requester.agent_id.is_empty())
}

fn watching() -> MutexGuard<'static, HashSet<Target>> {
    static WATCHING: OnceLock<Mutex<HashSet<Target>>> = OnceLock::new();
    WATCHING
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn claimed_by_signed_in(core: &Core) -> bool {
    core.status()
        .spawn
        .as_ref()
        .and_then(|spawn| spawn.claim.as_ref())
        .is_some_and(|claim| claim.state == SpawnClaimState::Claimed)
}

/// A spawned Codex thread the desktop still drives: not taken over.
fn driven_codex(registration: &Registration) -> bool {
    registration
        .spawn
        .as_ref()
        .is_some_and(|spawn| spawn.harness == codex::ID.name() && spawn.taken_over_at.is_none())
}

/// The prefix Relaycast gives a 1:1 DM conversation's channel id
/// (`dmch_<pair key>`). Group DMs and ordinary channels get other ids.
pub(crate) const ONE_TO_ONE_DM_CHANNEL: &str = "dmch_";

/// A 1:1 direct message whose immutable Relaycast sender id is `id`. A
/// name is never enough: it can be taken again.
///
/// That is a `dm` delivery that names no channel (a pushed `dm.received`)
/// or names the pair's own DM channel (the delivery queue names it), or a
/// reply in a thread of that DM conversation (`thread-reply` in a `dmch_`
/// channel). A channel post, a mention, a group DM and a thread reply in
/// any other channel never are.
pub(crate) fn direct_from(delivery: &Delivery, id: Option<&str>) -> bool {
    let in_dm_channel = delivery
        .channel_id
        .as_deref()
        .is_some_and(|channel| channel.starts_with(ONE_TO_ONE_DM_CHANNEL));
    let direct = match delivery.reason.as_deref() {
        Some("dm") => delivery.channel_id.is_none() || in_dm_channel,
        Some("thread-reply") => in_dm_channel,
        _ => false,
    };
    id.is_some() && delivery.sender_id.as_deref() == id && direct
}

/// What Relaycast says of the 1:1 conversation between a session and a peer
/// (`Core::pair_conversation`). Relaycast lets a participant add a third
/// agent to a 1:1 conversation (`POST /v1/dm/{id}/participants`), keeping
/// its type and `dmch_` channel, so neither proves a message private.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairConversation {
    /// It exists, with exactly the session and the peer as participants.
    Private,
    /// None is listed: none exists yet, or the session left it (Relaycast
    /// no longer lists it to the session). Never safe for a notice.
    Absent,
    /// One has (or had) another participant.
    Shared,
    /// Relaycast could not be asked.
    Unknown,
}

/// How long the conversation lookup may take.
const PAIR_LOOKUP_WAIT: Duration = Duration::from_secs(3);

pub(crate) fn parse_reply(text: &str) -> Option<(ReplyDecision, &str)> {
    let mut words = text.split_ascii_whitespace();
    let verb = words.next()?;
    let reference = words.next()?;
    if reference.len() != 16 || !reference.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let decision = match verb {
        "approve" if words.next().is_none() => ReplyDecision::Approve,
        "deny" if words.next().is_none() => ReplyDecision::Deny,
        "choose" => {
            let choice = words.next()?.parse().ok()?;
            if words.next().is_some() {
                return None;
            }
            ReplyDecision::Choose(choice)
        }
        _ => return None,
    };
    Some((decision, reference))
}

/// What the owner's DM about a pending request did.
pub(crate) enum OwnerReply {
    /// Not the owner's reply to a request: delivered as a message.
    NotOne,
    /// Its delivery record could not be saved, so nothing was answered.
    Unsaved,
    /// Answered (or refused), with what to record.
    Settled(String),
}

/// Who answered a spawned session's pending request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Approver {
    /// The verified machine owner, by agent id.
    Owner(String),
    /// The agent that spawned the session, allowed to answer.
    Requester(SpawnRequester),
    /// A workspace leader, by agent id, approving or denying an approvable
    /// request as the machine owner could; never a choice, form, input or
    /// local verification. Never recorded as the owner.
    Leader(WorkspaceLeader),
    /// A delegate of the machine owner, approving or denying one approvable
    /// request named by an attested `prompt_approval` (`delegate`), Codex
    /// extra-permission requests included; never a choice, form, input or
    /// local verification. Never recorded as the owner.
    Delegate(DelegateApprover),
}

impl Approver {
    /// The immutable Relaycast id an answer must come from.
    pub(crate) fn id(&self) -> &str {
        match self {
            Approver::Owner(id) => id,
            Approver::Requester(requester) => &requester.agent_id,
            Approver::Leader(leader) => &leader.agent_id,
            Approver::Delegate(delegate) => &delegate.agent_id,
        }
    }

    /// Who answered, for the delivery record and the diagnostics log.
    pub(crate) fn describe(&self) -> String {
        match self {
            Approver::Owner(_) => "the machine owner".into(),
            Approver::Requester(requester) => format!(
                "the spawning agent @{} ({})",
                requester.name, requester.agent_id
            ),
            Approver::Leader(leader) => format!(
                "the workspace leader @{} ({})",
                leader.name, leader.agent_id
            ),
            Approver::Delegate(delegate) => delegate.describe(),
        }
    }
}

/// The closing line of an approval DM: who may answer it.
pub(crate) fn who_may_answer(requester: Option<&str>) -> String {
    match requester {
        None => "Only the signed-in machine owner may answer.".into(),
        Some(name) => format!(
            "The signed-in machine owner or @{name}, the agent that spawned this session, \
             may answer; the first answer counts."
        ),
    }
}

/// Which workspace leaders an approval DM says may answer it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leaders {
    /// None: the setting is off, or the request may not be approved.
    Not,
    /// Any listed leader.
    Listed,
    /// Only a listed leader that is one of the organization's admins: the
    /// organization holds every other sender's messages.
    Admins,
    /// The copy for one of the machine owner's delegates (`delegate`): its
    /// closing says how a delegate answers, not who else may.
    Delegate,
}

/// The closing line of an approval DM that a workspace leader may answer
/// too (`leaders`); without, [`who_may_answer`]. It never names the
/// leaders: one fixed sentence, so the text never waits for the list or
/// changes with it.
pub(crate) fn who_may_answer_with(requester: Option<&str>, leaders: Leaders) -> String {
    let leader = match leaders {
        Leaders::Not => return who_may_answer(requester),
        Leaders::Delegate => {
            return "As a delegate of the machine owner you may answer too, as the next line \
                    says; the first answer counts."
                .into()
        }
        Leaders::Listed => "a workspace leader",
        Leaders::Admins => "a workspace leader that is one of the organization's admins",
    };
    match requester {
        None => {
            format!("The signed-in machine owner or {leader} may answer; the first answer counts.")
        }
        Some(name) => format!(
            "The signed-in machine owner, @{name} (the agent that spawned this session) \
             or {leader} may answer; the first answer counts."
        ),
    }
}

/// The approval DM for `notice` of `agent`, naming `requester` when the
/// spawning agent may answer it too.
#[cfg(test)]
pub(crate) fn approval_text(agent: &str, notice: &Notice, requester: Option<&str>) -> String {
    approval_text_with(agent, notice, requester, Leaders::Not)
}

/// [`approval_text`], saying which workspace leaders may answer too
/// (`leaders`).
pub(crate) fn approval_text_with(
    agent: &str,
    notice: &Notice,
    requester: Option<&str>,
    leaders: Leaders,
) -> String {
    let reference = &notice.reference;
    let response = if notice.approvable {
        format!("Reply `approve {reference}` or `deny {reference}` within 15 minutes.")
    } else if notice.options.is_empty() {
        format!("Reply `deny {reference}` within 15 minutes. This question cannot be approved through a Relay DM because it requires input or local verification.")
    } else {
        format!(
            "Options: {}. Reply `choose {reference} <number>` or `deny {reference}` within 15 minutes.",
            notice.options.join(", ")
        )
    };
    format!(
        "[Codex approval {reference} for @{agent}]\nStatus: `waiting_for_approval`. Unanswered requests expire as an explicit denial after 15 minutes.\n{}\n{response} {}",
        notice.description,
        who_may_answer_with(requester, leaders)
    )
}

/// Sends `text`, the approval DM about `reference`, to `name` (agent id
/// `id`), under the request's key for that recipient.
async fn send_approval_dm(
    base_url: &str,
    token: &Secret,
    reference: &str,
    text: &str,
    name: &str,
    id: &str,
) -> relaycast::Result<client::Sent> {
    send_approval_dm_keyed(base_url, token, "spawn-approval", reference, text, name, id).await
}

/// [`send_approval_dm`] under a key of its own kind (`kind`): a delegate's
/// copy differs from a leader's, so an agent that is both gets both.
async fn send_approval_dm_keyed(
    base_url: &str,
    token: &Secret,
    kind: &str,
    reference: &str,
    text: &str,
    name: &str,
    id: &str,
) -> relaycast::Result<client::Sent> {
    let key = format!("{kind}-{reference}-{}", MessageRef::of(id));
    client::send_dm(
        base_url,
        token,
        &Endpoint::Name(name.into()),
        text,
        Some(key),
    )
    .await
}

/// The longest wait for the platform's owner-bot verdict that decides an
/// owner delegate's line (`Core::owner_delegate_sent`); the owner-input
/// verdict itself waits at most `report_back::REQUESTER_WAIT` of it.
const OWNER_DELEGATE_WAIT: Duration = Duration::from_secs(5);

/// How many times at most a leader's copy of an approval DM is sent: once,
/// and again only after a failed send, never once per watcher tick.
pub(crate) const LEADER_SENDS: u32 = 3;

/// The wait before a leader's failed copy is sent again.
#[cfg(not(test))]
const LEADER_RESEND_AFTER: Duration = Duration::from_secs(5);
#[cfg(test)]
const LEADER_RESEND_AFTER: Duration = Duration::from_millis(50);

/// How long a request's fixed approval DM is kept: longer than any request
/// stays open (Codex's 15 minutes, Claude's five).
const PLAN_KEPT: Duration = Duration::from_secs(20 * 60);

/// How often a spawned agent with no known spawning agent has it looked up
/// again (`Core::with_recovered_requester`) while its prompts wait.
pub(crate) const REQUESTER_LOOKUP_EVERY: Duration =
    Duration::from_millis(if cfg!(test) { 50 } else { 10_000 });

/// How long lookups of a spawning agent may keep failing before its prompts
/// go to the machine owner instead: well inside the shortest time a prompt
/// stays open (Claude's five minutes).
pub(crate) const REQUESTER_LOOKUP_GRACE: Duration =
    Duration::from_millis(if cfg!(test) { 5_000 } else { 120_000 });

/// The diagnostics line recording who answered `reference` of `agent`.
pub(crate) fn audit_line(
    harness: &str,
    agent: &str,
    reference: &str,
    approver: &Approver,
    result: ReplyResult,
) -> String {
    format!(
        "relay: {harness} approval {reference} for @{agent}: {result:?}, answered by {}",
        approver.describe()
    )
}
