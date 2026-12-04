//! Inbound delivery: every message addressed to one of this computer's
//! agents is put into its session through the session's own route, then
//! settled with Relaycast.
//!
//! ```text
//! sender ─DM @name─▶ Relaycast deliveries ─push/poll─▶ core ─Injector─▶ session
//!                              ◀───────────────ack/fail────┘
//! ```
//!
//! Each agent has one line of work: deliveries its push socket carried, in
//! the order they were pushed, then a read of its queue when one was asked
//! for (a socket coming up or going down, a delivery the frame could not
//! carry, a retry coming due, the safety poll). A delivery is put into a
//! session at most once:
//!
//! - It is acknowledged only after the record that it was injected is on
//!   disk, so an acknowledgement lost on the way never causes a second
//!   injection: the next pass acknowledges again instead.
//! - An injection that may or may not have arrived is never repeated. It is
//!   recorded as in doubt and reported failed (not retryable), and reported
//!   failed again, never acknowledged, if Relaycast redelivers it.
//! - An agent being removed waits for the delivery in flight; nothing is
//!   injected for it once its removal returns.
//!
//! Every agent's queue also has a safety timer: five minutes with live push,
//! otherwise 3 s, backing off empty reads to 15 s. Successful queue reads
//! refresh server presence, as do acknowledged socket heartbeats. REST
//! heartbeats cover agents with neither form of confirmed presence: every
//! 30 s, or every 2 minutes with a live push socket to hosted Relaycast.
//! The supervisor also retries failed Relaycast
//! removals and, when auto-activation is on, registers newly found sessions.
//!
//! Automatic final answers run on their own timer: for each message whose
//! session could not answer it itself (or whose agent always answers), the
//! session's transcript is read and, once its turn is over, the answer is
//! claimed in the store before it is sent, so a concurrent socket send or a
//! lost response can never produce a second answer.

mod activation;
mod automatic;
#[cfg(all(test, unix))]
mod automatic_transport_tests;
mod cadence;
mod channel;
pub mod channel_text;
pub mod final_answer;
mod inbox_watch;
mod integration_routing;
#[cfg(test)]
mod lifecycle_tests;
mod native_settlement;
mod person_alert;
pub mod policy;
#[cfg(test)]
mod protected_actor_tests;
mod recheck;
pub(crate) mod session_text;
mod stuck;
mod timing;
pub use timing::DeliveryTiming;

#[cfg(test)]
pub(crate) mod drain_probe;
#[cfg(test)]
pub(crate) mod requester_wait_probe;

use crate::relay::backoff::WorkspaceScope;
use crate::relay::claude_delivery_policy::{Decision as ClaudeConsent, PriorOutcome};
use crate::relay::client;
use crate::relay::contract::claude_delivery::ClaudeDeliveryStatus;
use crate::relay::daemon::Core;
use crate::relay::files;
use crate::relay::inject::InjectOutcome;
use crate::relay::links::Endpoint;
use crate::relay::protocol::RpcError;
use crate::relay::push::{PushState, PushTarget};
use crate::relay::state::{now_ms, Level, Listing};
use crate::relay::store::{Destination, Registration, Reply, Store};
use crate::relay::store::{SessionKind, Target};
use crate::relay::workspace::Secret;
use cadence::{claim_due, heartbeat_interval, is_due, queue_poll_interval};
use futures_util::{future::BoxFuture, stream, StreamExt};
use policy::{Attachment, Delivery};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many delivery outcomes `activity.list` keeps.
const ACTIVITY_KEPT: usize = 50;
const HEARTBEAT_SPACING: Duration = Duration::from_millis(100);
const HEARTBEAT_WORKSPACES: usize = 4;

fn claude_policy_error(error: String) -> RpcError {
    RpcError::new(
        crate::relay::protocol::ErrorKind::StoreFailed,
        format!("Could not save Claude Code delivery choices. {error}"),
    )
}

fn queue_read_matches_credential(
    registration: &Registration,
    token: &Secret,
    current: Option<(&Registration, &Secret)>,
) -> bool {
    current.is_some_and(|(active, active_token)| {
        active.agent_id == registration.agent_id
            && active.base_url == registration.base_url
            && active_token == token
    })
}

/// What happened to one delivery, as `activity.list` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "skipped"))]
pub enum DeliveryOutcome {
    Injected,
    Skipped,
    Failed,
    Waiting,
    InDoubt,
    /// An automatic final answer was sent.
    Answered,
}

/// Where a message stands in the session it was handed to. A message the
/// session's own queue accepted is `handed_off`, or `waiting_for_turn` while
/// the session runs a turn it must finish first; it is `visible` once the
/// session records it (for a Codex queue handoff, its rollout records the
/// message's turn). A message Claude Code holds for the person's approval
/// before the session sees it is `held_for_approval`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverySettlement {
    HandedOff,
    WaitingForTurn,
    Visible,
    HeldForApproval,
}

impl DeliverySettlement {
    /// The settlement an injection outcome proves, if any.
    pub fn of(outcome: &InjectOutcome) -> Option<DeliverySettlement> {
        match outcome {
            InjectOutcome::Delivered => Some(DeliverySettlement::Visible),
            InjectOutcome::Accepted(_) => Some(DeliverySettlement::HandedOff),
            InjectOutcome::WaitingForTurn(_) => Some(DeliverySettlement::WaitingForTurn),
            _ => None,
        }
    }
}

/// A message delivered to one of this computer's agents.
#[derive(Clone, Debug, PartialEq, Serialize, schemars::JsonSchema, Deserialize)]
pub struct DeliveryActivity {
    pub at_ms: i64,
    pub agent: String,
    pub sender: Option<String>,
    pub preview: String,
    pub outcome: DeliveryOutcome,
    pub detail: Option<String>,
    /// Set for outcomes that place the message in the session.
    pub settlement: Option<DeliverySettlement>,
}

struct Retry {
    agent: String,
    after: Instant,
    /// Failed attempts in a row, for the backoff.
    failures: u32,
    /// Where a direct message falls in send order (`SendOrder::of`); `None`
    /// for anything else, which never holds a direct message back.
    send_order: Option<SendOrder>,
    /// Its last pass left it out of the session (`Waiting` or `Retry`):
    /// later direct messages to the same agent wait behind it
    /// (`behind_earlier_message`). Any other end of a pass clears it.
    holds_later: bool,
    /// Handed over (`Accepted`, `WaitingForTurn`, or a history the session
    /// already holds): the provider orders it from here, so it is never held
    /// behind an earlier message.
    handed_over: bool,
}

impl Retry {
    fn new(agent: &str, after: Instant, failures: u32, delivery: &Delivery) -> Retry {
        Retry {
            agent: agent.to_string(),
            after,
            failures,
            send_order: SendOrder::of(delivery),
            holds_later: false,
            handed_over: false,
        }
    }
}

/// A delivery a session's own queue (the mobile Claude handoff) acknowledged
/// and that has not settled yet.
struct Acknowledged {
    at: Instant,
    /// The prompt queue read the acknowledgment asked for is still owed: a
    /// pass in flight when it landed saves its retry after it and would push
    /// that read back out.
    read_owed: bool,
}

/// How long an acknowledgment is remembered for a delivery that never
/// settles here (its agent left, or it expired from the queue).
const ACKNOWLEDGED_FOR: Duration = Duration::from_secs(3600);

impl DeliveryState {
    /// Saves `retry` as `id`'s. A delivery its session's own queue already
    /// acknowledged stays handed over and holds no later message back,
    /// whatever the pass saving it read before the acknowledgment (#2296
    /// review); the first save after the acknowledgment is also made due.
    /// Returns whether that queue read is owed now.
    fn save_retry(&mut self, id: &str, mut retry: Retry) -> bool {
        let mut read_now = false;
        if let Some(ack) = self.acknowledged.get_mut(id) {
            retry.handed_over = true;
            retry.holds_later = false;
            if std::mem::take(&mut ack.read_owed) {
                retry.after = Instant::now();
                read_now = true;
            }
        }
        self.retries.insert(id.to_string(), retry);
        read_now
    }

    /// Records that `id`'s session took it from its own queue, and makes a
    /// pending retry the session's and due now. Returns the agent to read
    /// again, when `id` has a retry.
    fn acknowledge(&mut self, id: &str) -> Option<String> {
        self.acknowledged
            .retain(|_, ack| ack.at.elapsed() < ACKNOWLEDGED_FOR);
        self.acknowledged.insert(
            id.to_string(),
            Acknowledged {
                at: Instant::now(),
                read_owed: true,
            },
        );
        let retry = self.retries.get_mut(id)?;
        retry.after = Instant::now();
        retry.handed_over = true;
        retry.holds_later = false;
        Some(retry.agent.clone())
    }
}

/// What a direct message waits behind.
pub(crate) const BEHIND_EARLIER: &str =
    "Waiting — behind an earlier message to this session that has not gone in yet";

/// Where a direct message falls in the order direct messages to one agent
/// were sent: its send time, then, for two sent in the same millisecond, its
/// Relaycast message id, a snowflake that grows in send order. Channel posts
/// and a message whose send time is unknown have none: they are never held
/// and hold nothing back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SendOrder {
    sent_at_ms: i64,
    /// The message id as a number; `None` when it is not one.
    snowflake: Option<u128>,
}

impl SendOrder {
    fn of(delivery: &Delivery) -> Option<SendOrder> {
        if delivery.reason.as_deref() != Some("dm") {
            return None;
        }
        let id = &delivery.message_id;
        Some(SendOrder {
            sent_at_ms: delivery.created_at_ms?,
            snowflake: (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                .then(|| id.parse().ok())
                .flatten(),
        })
    }

    /// Whether this was certainly sent before `later`. Two sent in the same
    /// millisecond are ordered only by their snowflakes; otherwise neither is
    /// before the other, so neither ever waits for the other.
    fn before(&self, later: &SendOrder) -> bool {
        match self.sent_at_ms.cmp(&later.sent_at_ms) {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Greater => false,
            std::cmp::Ordering::Equal => matches!(
                (self.snowflake, later.snowflake),
                (Some(earlier), Some(later)) if earlier < later
            ),
        }
    }
}

/// How a `Waiting` reason bears on the messages behind it: whether the
/// session already holds this message (its history took it, its turn has not
/// started), or the provider is holding it behind another message it holds.
/// Either way the provider orders it, and the delivery core holds nothing
/// back behind it: a later message the session already holds must be free
/// to finish the handoff it began (#2290 review).
fn provider_orders(reason: &str) -> Option<bool> {
    use crate::relay::codex::router::{BEHIND_HIDDEN, BEHIND_QUEUE, HIDDEN_TURN_PENDING};
    match reason {
        HIDDEN_TURN_PENDING => Some(true),
        BEHIND_HIDDEN | BEHIND_QUEUE => Some(false),
        _ => None,
    }
}

type TerminalIntegration = (String, String, String);

/// Records that a provider resource ended. This is part of settling the
/// terminal event, not a consequence of successful session injection: an
/// in-doubt or permanently refused injection must still retire the binding.
fn mark_terminal(
    store: &mut Store,
    registration: &Registration,
    terminal: Option<&TerminalIntegration>,
) {
    let Some((entry_id, _, _)) = terminal else {
        return;
    };
    if let Some(mut current) = store
        .registrations
        .iter()
        .find(|current| current.agent_id == registration.agent_id)
        .cloned()
    {
        if let Some(entry) = current
            .integrations
            .iter_mut()
            .flatten()
            .find(|entry| &entry.id == entry_id)
        {
            entry.terminal = Some(true);
            store.update(current);
        }
    }
}

fn clean_terminal(
    core: &Arc<Core>,
    registration: &Registration,
    terminal: Option<TerminalIntegration>,
) {
    if let Some((_, provider, resource)) = terminal {
        let writer = core.clone();
        let name = registration.name.clone();
        core.spawn_owned_write(async move {
            if let Err(error) = writer
                .unsubscribe_terminal_integration(&name, &provider, &resource)
                .await
            {
                writer.hub.activity(
                    Level::Warning,
                    format!(
                        "Will retry cleanup of @{name}'s closed {provider} subscription: {}",
                        error.message
                    ),
                );
            }
        });
    }
}

#[derive(Default)]
struct Line {
    /// Exact in-memory pump owner; never an authority or persistent identity.
    owner: Option<Arc<()>>,
    /// Pushed deliveries, each with how many queue reads had started when
    /// it was pushed.
    pushed: VecDeque<(Delivery, u64)>,
    drain: bool,
    running: bool,
    /// Queue reads started.
    reads: u64,
    /// The number (in `reads`) of the last read that finished.
    read_done: u64,
}

impl Line {
    /// The next work: a pushed delivery once a read that started after it
    /// was pushed has finished (that read handed over anything queued before
    /// it, oldest first), else a requested read, else what was pushed. So a
    /// requested read goes before a push, but at most one does (#2290
    /// review): reads requested over and over cannot hold pushed work back.
    fn next(&mut self) -> Option<Work> {
        let read_since = |pushed_at: u64| self.read_done > pushed_at;
        if self.pushed.front().is_some_and(|(_, at)| read_since(*at)) || !self.drain {
            return self
                .pushed
                .pop_front()
                .map(|(delivery, _)| Work::Pushed(Box::new(delivery)));
        }
        self.drain = false;
        self.reads += 1;
        Some(Work::Drain(self.reads))
    }
}

/// The delivery runtime's memory. Nothing here needs to survive a
/// restart: what must is in the store.
#[derive(Default)]
pub struct DeliveryState {
    pub(crate) codex_mobile: crate::relay::codex_mobile::Manager,
    pub(crate) native_continuation_capabilities: crate::relay::native_continuation::Capabilities,
    lines: HashMap<String, Line>,
    /// Sticky unexpected pump termination; healthy lines must still drain.
    pump_failed: bool,
    /// Deliveries tried and not yet settled, by delivery id. Dropped once
    /// a delivery settles, leaves its queue, or its agent is removed.
    retries: HashMap<String, Retry>,
    /// Deliveries a session's own queue acknowledged that have not settled,
    /// by delivery id (`DeliveryState::acknowledge`). Dropped once the
    /// delivery settles, or after `ACKNOWLEDGED_FOR`.
    acknowledged: HashMap<String, Acknowledged>,
    /// One delayed integration retry per name and immutable agent identity.
    integration_retries: HashMap<String, String>,
    /// Deliveries waiting to go into their session (`stuck`).
    waiting: HashMap<String, stuck::Waited>,
    /// The last queue read's problem, per agent.
    pub(crate) queue_errors: BTreeMap<String, String>,
    activity: VecDeque<DeliveryActivity>,
    /// Recent person alerts, for their per-sender cap (`person_alert`).
    person_alerts: person_alert::PersonAlerts,
    /// Last queue read request/completion per agent. Push wakes are immediate;
    /// a successful read also satisfies the periodic safety net.
    last_queue_poll: HashMap<String, Instant>,
    /// Consecutive successful reads with no pending deliveries.
    empty_queue_reads: HashMap<String, u32>,
    /// Last REST heartbeat attempt, successful queue read, or acknowledged
    /// socket presence update. Failed reads never postpone a heartbeat.
    last_heartbeat: HashMap<String, Instant>,
    last_integration_cleanup: Option<Instant>,
    /// When automatic activation last reconciled, and what it saw.
    last_activation: Option<(Instant, activation::ActivationInputs)>,
    last_activation_failures: Vec<String>,
    /// Channel injections handed over and not yet settled, loaded from
    /// disk on first use (`channel::pins`).
    channel_pins: Option<channel::pins::ChannelPins>,
    /// Channel names by id, as the agents' channel lists gave them.
    channel_names: HashMap<String, String>,
    /// Run once, in a test, after a channel batch is prepared and before
    /// its pin is saved: where an organization hold can begin.
    #[cfg(test)]
    before_pin: Option<Box<dyn FnOnce() + Send>>,
    /// Run once, in a test, between a channel batch's final hold check and
    /// its pin save, while both hold the delivery lock.
    #[cfg(test)]
    between_check_and_pin: Option<Box<dyn FnOnce() + Send>>,
    /// Terminal Claude Code sessions holding relay messages not yet seen
    /// read, by agent name (`inbox_watch`).
    inbox: inbox_watch::Inboxes,
    codex_inbox: HashMap<String, crate::relay::claude::inbox::InboxStall>,
    /// Messages Claude Code holds for approval, by agent and message id,
    /// oldest first (`inbox_watch`).
    held: VecDeque<(String, String)>,
}

/// What one queue read returned (`Core::drain`).
struct QueueRead {
    /// Every delivery id it returned.
    ids: HashSet<String>,
    /// It was a full page (the oldest `QUEUE_PAGE`), so more may be queued
    /// after it.
    full: bool,
}

enum Work {
    Pushed(Box<Delivery>),
    /// A queue read, by its number in `Line::reads`.
    Drain(u64),
}

pub(crate) fn preview(delivery: &Delivery) -> String {
    let text = delivery.text.as_deref().unwrap_or_default();
    let text = if text.trim().is_empty() && !delivery.attachments.is_empty() {
        delivery
            .attachments
            .iter()
            .map(|attachment| format!("📎 {}", attachment.display_name()))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        text.to_string()
    };
    text.chars().take(140).collect()
}

impl Core {
    fn credit_queue_read_if_current(
        &self,
        registration: &Registration,
        token: &Secret,
        pending: bool,
        started: Instant,
        finished: Instant,
    ) {
        // Hold the store lock through the credit so a removal or replacement
        // cannot land between checking the credential and advancing presence.
        self.store.read(|store| {
            let current = store.credential_named(&registration.name);
            if queue_read_matches_credential(
                registration,
                token,
                current.as_ref().map(|(active, key)| (active, key)),
            ) {
                self.delivery.lock().unwrap().queue_read_succeeded(
                    &registration.name,
                    pending,
                    started,
                    finished,
                );
            }
        });
    }
    fn scope_claude_delivery(&self) -> Result<(), String> {
        let Some(workspace) = self.workspace() else {
            // Discovery can briefly have no answer while registrations still
            // drain. Keep the last durable scope instead of treating absence
            // as a workspace change and erasing its safety state.
            return Ok(());
        };
        let scope =
            WorkspaceScope::credential(&workspace.base_url, &workspace.key, "Claude delivery")
                .key()
                .to_string();
        self.claude_delivery.use_workspace(&scope).map(drop)
    }

    pub fn claude_delivery_status(&self) -> ClaudeDeliveryStatus {
        let _ = self.scope_claude_delivery();
        let registrations = self.store.read(|store| store.registrations.clone());
        self.claude_delivery.status(&registrations)
    }

    pub fn set_claude_delivery_restricted(&self, restricted: bool) -> Result<(), RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        self.claude_delivery
            .set_restricted(restricted)
            .map_err(claude_policy_error)?;
        self.request_claude_drains();
        Ok(())
    }

    pub fn set_claude_session_delivery(
        &self,
        session_id: &str,
        direct: bool,
    ) -> Result<(), RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        let known = self.store.read(|store| {
            store.registrations.iter().any(|registration| {
                registration.target.kind == SessionKind::ClaudeTerminal
                    && registration.target.id == session_id
            })
        });
        if !known {
            return Err(RpcError::invalid_params(
                "Choose a local Claude Code session.",
            ));
        }
        self.claude_delivery
            .set_session(session_id, direct)
            .map_err(claude_policy_error)?;
        self.request_claude_drains();
        Ok(())
    }

    pub fn set_claude_sender_delivery(
        &self,
        sender: &str,
        name: &str,
        allowed: bool,
    ) -> Result<(), RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        if allowed && self.claude_delivery.organization_holds() {
            return Err(RpcError::setting_refused(
                crate::relay::claude_delivery_policy::ORGANIZATION_HOLD_REFUSAL.to_string(),
            ));
        }
        if sender.trim().is_empty() || sender.len() > 512 || name.len() > 256 {
            return Err(RpcError::invalid_params("Choose a valid workspace member."));
        }
        self.claude_delivery
            .set_sender(sender, name, allowed)
            .map_err(claude_policy_error)?;
        self.request_claude_drains();
        Ok(())
    }

    fn request_claude_drains(&self) {
        for name in self.store.read(|store| {
            store
                .registrations
                .iter()
                .filter(|registration| registration.target.kind == SessionKind::ClaudeTerminal)
                .map(|registration| registration.name.clone())
                .collect::<Vec<_>>()
        }) {
            self.request_drain(&name);
        }
    }

    fn hold_claude_delivery(&self, registration: &Registration, delivery: &Delivery) {
        let reason = if self.claude_delivery.organization_holds() {
            crate::relay::claude_delivery_policy::ORGANIZATION_HOLD_REASON
        } else {
            "Waiting for your approval in Agent Relay."
        };
        match self.claude_delivery.hold(registration, delivery) {
            Ok(true) => self.record(
                registration,
                delivery,
                DeliveryOutcome::Waiting,
                Some(reason.into()),
            ),
            Ok(false) => {}
            Err(error) => self.record(
                registration,
                delivery,
                DeliveryOutcome::Failed,
                Some(format!("Could not save the approval request — {error}")),
            ),
        }
    }

    pub fn approve_claude_delivery(&self, id: &str) -> Result<bool, RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        let agent = self
            .claude_delivery
            .approve(id)
            .map_err(claude_policy_error)?;
        if let Some(agent) = &agent {
            self.request_drain(agent);
        }
        Ok(agent.is_some())
    }

    pub fn dismiss_claude_delivery(&self, id: &str) -> Result<bool, RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        let agent = self
            .claude_delivery
            .dismiss(id)
            .map_err(claude_policy_error)?;
        if let Some(agent) = &agent {
            self.request_drain(agent);
        }
        Ok(agent.is_some())
    }

    /// `delivery` with each attachment saved where the session can open it,
    /// read with the credential the delivery was read with; the delivery
    /// itself when it carries none. Bounded; never fails.
    pub(crate) async fn with_saved_attachments(
        &self,
        delivery: &Delivery,
        base_url: &str,
        token: &Secret,
    ) -> Option<Delivery> {
        if delivery.attachments.is_empty() {
            return None;
        }
        let mut saved = delivery.clone();
        let source = files::RelaycastFiles::new(base_url, token);
        files::save_delivery_attachments_owned(
            self,
            &source,
            &self.config.app_data_dir.join(files::ATTACHMENTS_DIR),
            &mut saved,
            files::DOWNLOAD_TIMEOUT,
        )
        .await;
        Some(saved)
    }

    /// Gives every attachment that could not be saved the socket command
    /// that fetches it later, when this session can use the socket.
    pub(crate) async fn add_fetch_hints(&self, target: &Target, attachments: &mut [Attachment]) {
        let missing: Vec<String> = attachments
            .iter()
            .filter(|a| !matches!(a.local, Some(Ok(_))))
            .map(|a| a.file_id.clone())
            .collect();
        if missing.is_empty() {
            return;
        }
        let injector = self.plugins.injector.clone();
        let target = target.clone();
        let hints = tokio::task::spawn_blocking(move || {
            missing
                .into_iter()
                .map(|id| {
                    let hint = injector.fetch_hint(&target, &id);
                    (id, hint)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (id, hint) in hints {
            if let Some(attachment) = attachments.iter_mut().find(|a| a.file_id == id) {
                attachment.fetch_hint = hint;
            }
        }
    }
}

#[cfg(test)]
mod send_order_tests {
    use super::*;

    fn dm(message_id: &str, sent_at_ms: Option<i64>) -> Delivery {
        Delivery {
            id: format!("del_{message_id}"),
            message_id: message_id.into(),
            reason: Some("dm".into()),
            created_at_ms: sent_at_ms,
            ..Delivery::default()
        }
    }

    fn order(message_id: &str, sent_at_ms: i64) -> SendOrder {
        SendOrder::of(&dm(message_id, Some(sent_at_ms))).unwrap()
    }

    #[test]
    fn direct_messages_are_ordered_by_send_time() {
        let earlier = order("252128629858648064", 1_000);
        let later = order("252128629858648000", 1_001);
        assert!(earlier.before(&later));
        assert!(!later.before(&earlier));
    }

    // #2290 review: two sent in the same millisecond keep their send order
    // through their snowflakes, and neither waits for the other otherwise.
    #[test]
    fn a_tie_is_broken_by_the_snowflake_and_never_blocks_both_ways() {
        let first = order("252128629858648064", 1_000);
        let second = order("252128629858648065", 1_000);
        assert!(first.before(&second));
        assert!(!second.before(&first));
        assert!(!first.before(&first));
        let (a, b) = (order("m_1", 1_000), order("m_2", 1_000));
        assert!(!a.before(&b) && !b.before(&a));
        // A snowflake longer than another is the larger number.
        assert!(order("99", 1_000).before(&order("100", 1_000)));
    }

    #[test]
    fn only_a_direct_message_with_a_send_time_has_a_place() {
        assert_eq!(SendOrder::of(&dm("1", None)), None);
        let post = Delivery {
            reason: Some("message".into()),
            ..dm("1", Some(1_000))
        };
        assert_eq!(SendOrder::of(&post), None);
    }

    fn next(line: &mut Line) -> &'static str {
        match line.next() {
            Some(Work::Pushed(_)) => "pushed",
            Some(Work::Drain(_)) => "read",
            None => "none",
        }
    }

    // #2290 review: a requested read goes before a push, but only one; a
    // push with no read requested goes at once, as before.
    #[test]
    fn at_most_one_requested_read_goes_before_a_push() {
        let mut line = Line::default();
        line.pushed.push_back((dm("1", Some(1)), line.reads));
        assert_eq!(next(&mut line), "pushed");
        assert_eq!(next(&mut line), "none");

        line.pushed.push_back((dm("2", Some(2)), line.reads));
        line.drain = true;
        assert_eq!(next(&mut line), "read");
        // Asked for again while that read ran: the push still goes first
        // once it finished.
        line.drain = true;
        line.read_done = line.reads;
        assert_eq!(next(&mut line), "pushed");
        assert_eq!(next(&mut line), "read");

        // Pushed while a read was running: that read may have started
        // before older messages were queued, so a requested one goes first.
        line.drain = true;
        assert_eq!(next(&mut line), "read");
        line.pushed.push_back((dm("3", Some(3)), line.reads));
        line.read_done = line.reads;
        line.drain = true;
        assert_eq!(next(&mut line), "read");
        line.read_done = line.reads;
        line.drain = true;
        assert_eq!(next(&mut line), "pushed");
    }

    #[test]
    fn waits_the_provider_orders_hold_nothing_back() {
        use crate::relay::codex::router::{BEHIND_HIDDEN, BEHIND_QUEUE, BUSY, HIDDEN_TURN_PENDING};
        assert_eq!(provider_orders(HIDDEN_TURN_PENDING), Some(true));
        assert_eq!(provider_orders(BEHIND_HIDDEN), Some(false));
        assert_eq!(provider_orders(BEHIND_QUEUE), Some(false));
        assert_eq!(provider_orders(BUSY), None);
    }
}

#[cfg(test)]
mod interval_tests {
    use super::*;

    use crate::relay::daemon::Config;
    use crate::relay::paths::CorePaths;
    use crate::relay::push::PushTiming;

    #[test]
    fn queue_poll_cadence_is_per_registration_push_state() {
        let timing = DeliveryTiming {
            safety_poll: Duration::from_secs(30),
            fast_poll: Duration::from_secs(3),
            ..DeliveryTiming::default()
        };
        assert_eq!(
            queue_poll_interval(Some(&PushState::Live), timing, 0),
            Duration::from_secs(30)
        );
        assert_eq!(
            queue_poll_interval(Some(&PushState::Connecting), timing, 0),
            Duration::from_secs(3)
        );
        assert_eq!(queue_poll_interval(None, timing, 0), Duration::from_secs(3));
    }

    #[test]
    fn empty_queue_backoff_is_bounded_and_never_delays_live_push_safety() {
        let timing = DeliveryTiming::default();
        let delays: Vec<_> = (0..5)
            .map(|empty| queue_poll_interval(None, timing, empty).as_secs())
            .collect();
        assert_eq!(delays, vec![3, 6, 12, 15, 15]);
        assert_eq!(
            queue_poll_interval(None, timing, u32::MAX),
            Duration::from_secs(15)
        );
        assert_eq!(
            queue_poll_interval(Some(&PushState::Live), timing, u32::MAX),
            timing.safety_poll
        );
    }

    #[test]
    fn slow_queue_read_credits_request_start_and_preserves_newer_presence() {
        let started = Instant::now();
        let finished = started + Duration::from_secs(25);
        let mut state = DeliveryState::default();
        state.queue_read_succeeded("quiet", false, started, finished);
        assert_eq!(state.last_heartbeat["quiet"], started);
        assert_eq!(state.last_queue_poll["quiet"], finished);
        assert_eq!(state.empty_queue_reads["quiet"], 1);
        let heartbeat = started + Duration::from_secs(10);
        state.last_heartbeat.insert("quiet".into(), heartbeat);
        state.queue_read_succeeded("quiet", true, started, finished);
        assert_eq!(state.last_heartbeat["quiet"], heartbeat);
        assert_eq!(state.empty_queue_reads["quiet"], 0);
    }

    #[test]
    fn queue_read_presence_requires_the_exact_current_credential() {
        let original: Registration = serde_json::from_value(serde_json::json!({
            "name": "quiet", "agentID": "old-id",
            "target": {"kind": "codex", "id": "old-session"},
            "baseURL": "https://old.example", "registeredAt": 1790683200.0
        }))
        .unwrap();
        let old_token = Secret::new("old-token");
        assert!(queue_read_matches_credential(
            &original,
            &old_token,
            Some((&original, &old_token))
        ));
        assert!(!queue_read_matches_credential(&original, &old_token, None));
        let mut replacement = original.clone();
        replacement.agent_id = "new-id".into();
        assert!(!queue_read_matches_credential(
            &original,
            &old_token,
            Some((&replacement, &old_token))
        ));
        replacement = original.clone();
        replacement.base_url = "https://new.example".into();
        assert!(!queue_read_matches_credential(
            &original,
            &old_token,
            Some((&replacement, &old_token))
        ));
        let new_token = Secret::new("new-token");
        assert!(!queue_read_matches_credential(
            &original,
            &old_token,
            Some((&original, &new_token))
        ));
    }

    #[tokio::test]
    async fn a_delivery_pass_discovers_sessions_only_when_its_inputs_changed() {
        use crate::relay::sessions::{DiscoveredSession, SessionDirectory};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct CountingDirectory(AtomicUsize);
        impl SessionDirectory for CountingDirectory {
            fn sessions(&self) -> Vec<DiscoveredSession> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            }
            fn auto_activation_sessions(&self) -> Vec<DiscoveredSession> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let config = Config {
            paths: CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: Default::default(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        };
        let directory = Arc::new(CountingDirectory::default());
        let plugins = crate::relay::daemon::Plugins {
            sessions: directory.clone(),
            ..Default::default()
        };
        let (core, _signals) = Core::with_plugins(config, plugins);
        let discoveries = || directory.0.load(Ordering::SeqCst);

        core.poll_once().await;
        let first = discoveries();
        assert!(first > 0, "the first pass reconciles");
        core.poll_once().await;
        core.poll_once().await;
        assert_eq!(discoveries(), first, "unchanged passes read no process");

        // Discovery published a session: the next pass reconciles once.
        core.session_snapshot
            .lock()
            .unwrap()
            .1
            .push(DiscoveredSession {
                target: Target::new(SessionKind::Codex, "11111111-2222-3333-4444-555555555555"),
                title: "Thread".into(),
                directory: None,
                updated_at_ms: None,
                host: None,
                live: false,
                holder: None,
            });
        core.poll_once().await;
        let second = discoveries();
        assert!(second > first);
        core.poll_once().await;
        assert_eq!(discoveries(), second);

        // So does a registration change.
        let registration: Registration = serde_json::from_value(serde_json::json!({
            "name": "quiet", "agentID": "agent-id",
            "target": {"kind": "codex", "id": "other-session"},
            "baseURL": "https://cast.example", "registeredAt": 1790683200.0
        }))
        .unwrap();
        core.store
            .update(|s| s.registrations.push(registration))
            .unwrap();
        core.poll_once().await;
        assert!(discoveries() > second);

        // A published session that only moved to another folder.
        core.poll_once().await;
        let moved = discoveries();
        core.poll_once().await;
        assert_eq!(discoveries(), moved, "settled");
        core.session_snapshot.lock().unwrap().1[0].directory = Some("/Users/me/other".into());
        core.poll_once().await;
        assert!(discoveries() > moved, "a folder change reconciles");
        let settled = discoveries();
        core.session_snapshot.lock().unwrap().1[0].updated_at_ms = Some(42);
        core.poll_once().await;
        assert_eq!(discoveries(), settled, "a newer write time alone does not");

        // Activity keeps its own cadence while nothing activation reads
        // changed.
        core.poll_once().await;
        let third = discoveries();
        let aged = core.age_activity(Duration::from_secs(60)).unwrap();
        core.poll_once().await;
        assert_eq!(discoveries(), third, "no reconciliation");
        assert!(core.age_activity(Duration::ZERO).unwrap() > aged);
    }

    #[test]
    fn stale_queue_read_does_not_credit_the_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config {
            paths: CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: Default::default(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        };
        let (core, _signals) = Core::new(config);
        let original: Registration = serde_json::from_value(serde_json::json!({
            "name": "quiet", "agentID": "old-id",
            "target": {"kind": "codex", "id": "old-session"},
            "baseURL": "https://old.example", "registeredAt": 1790683200.0
        }))
        .unwrap();
        let old_token = Secret::new("old-token");
        let started = Instant::now();
        core.store
            .update(|s| {
                s.registrations.push(original.clone());
                s.tokens.insert("quiet".into(), old_token.clone());
            })
            .unwrap();
        core.credit_queue_read_if_current(&original, &old_token, false, started, started);
        assert_eq!(
            core.delivery.lock().unwrap().last_queue_poll["quiet"],
            started
        );

        for replacement in [None, Some("agent"), Some("url"), Some("token")] {
            core.delivery.lock().unwrap().last_queue_poll.clear();
            core.delivery.lock().unwrap().last_heartbeat.clear();
            core.delivery.lock().unwrap().empty_queue_reads.clear();
            core.store
                .update(|s| {
                    s.registrations.clear();
                    s.tokens.clear();
                    if let Some(change) = replacement {
                        let mut next = original.clone();
                        if change == "agent" {
                            next.agent_id = "new-id".into();
                        }
                        if change == "url" {
                            next.base_url = "https://new.example".into();
                        }
                        s.registrations.push(next);
                        s.tokens.insert(
                            "quiet".into(),
                            Secret::new(if change == "token" {
                                "new-token"
                            } else {
                                "old-token"
                            }),
                        );
                    }
                })
                .unwrap();
            core.credit_queue_read_if_current(&original, &old_token, false, started, started);
            let state = core.delivery.lock().unwrap();
            assert!(
                !state.last_queue_poll.contains_key("quiet"),
                "stale {replacement:?} queue read postponed polling"
            );
            assert!(
                !state.last_heartbeat.contains_key("quiet"),
                "stale {replacement:?} queue read credited presence"
            );
            assert!(
                !state.empty_queue_reads.contains_key("quiet"),
                "stale {replacement:?} queue read changed backoff"
            );
        }
    }

    #[test]
    fn gated_work_does_not_advance_its_schedule() {
        let mut schedule = HashMap::new();
        let now = Instant::now();
        assert!(!claim_due(
            &mut schedule,
            "alice",
            Duration::from_secs(30),
            false,
            now
        ));
        assert!(!schedule.contains_key("alice"));
        assert!(claim_due(
            &mut schedule,
            "alice",
            Duration::from_secs(30),
            true,
            now
        ));
    }
}

/// Records the reply paths a delivery opened, owned by the registration its
/// session has now: a renamed agent's remaining deliveries are answered as
/// the new name. Read in the same store change as the write, so a rename
/// cannot slip between them.
fn record_reply(
    store: &mut crate::relay::store::Store,
    delivery: &Delivery,
    registration: &Registration,
    manual: bool,
    prefix: &str,
) {
    let owner = store.reply_owner(registration).clone();
    store.record_reply_opportunity(delivery, &owner, manual, prefix);
}

/// Cleanup belongs to the actual task, not the line-map presence alone.
/// A newer same-name pump can already exist when an older normal pump exits.
struct PumpOwner {
    core: Arc<Core>,
    name: String,
    identity: Arc<()>,
    completed: bool,
}
impl Drop for PumpOwner {
    fn drop(&mut self) {
        let mut state = self
            .core
            .delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ours = state
            .lines
            .get(&self.name)
            .and_then(|line| line.owner.as_ref())
            .is_some_and(|own| Arc::ptr_eq(own, &self.identity));
        if !self.completed || ours {
            state.pump_failed = true;
        }
        if ours {
            state.lines.remove(&self.name);
        }
    }
}

impl Core {
    /// A push channel's wake: `frame` is a pushed delivery, `None` asks for
    /// a queue read.
    pub fn wake(&self, agent: String, frame: Option<Value>) {
        if self.is_person(&agent) {
            self.person_woke();
            // A marked DM to you may also raise a notification; the DM
            // itself is read with its conversation as before.
            if let Some(frame) = frame.as_ref() {
                self.alert_person(frame);
            }
            return;
        }
        match frame.as_ref().and_then(Delivery::from_push_frame) {
            Some(delivery) => self.enqueue(&agent, Some(delivery)),
            None => self.enqueue(&agent, None),
        }
    }

    /// Reads one agent's queue soon. A request made while the agent's work
    /// is running is folded into that run.
    pub fn request_drain(&self, name: &str) {
        self.enqueue(name, None);
    }

    fn enqueue(&self, name: &str, delivery: Option<Delivery>) {
        let start = {
            let mut state = self.delivery.lock().unwrap();
            let line = state.lines.entry(name.into()).or_default();
            match delivery {
                Some(delivery) => {
                    let reads = line.reads;
                    line.pushed.push_back((delivery, reads));
                }
                None => line.drain = true,
            }
            if std::mem::replace(&mut line.running, true) {
                None
            } else {
                let owner = Arc::new(());
                line.owner = Some(owner.clone());
                Some(owner)
            }
        };
        if let Some(identity) = start {
            if let Some(core) = self.arc() {
                let name = name.to_string();
                // Acquire the owner BEFORE spawning, and move it inside the
                // actual pump so panic/cancellation cannot orphan its line.
                let owner = PumpOwner {
                    core: core.clone(),
                    name: name.clone(),
                    identity,
                    completed: false,
                };
                tokio::spawn(async move {
                    let mut owner = owner;
                    core.pump(name).await;
                    owner.completed = true;
                });
            } else {
                let mut state = self
                    .delivery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.pump_failed = true;
                if state
                    .lines
                    .get(name)
                    .and_then(|line| line.owner.as_ref())
                    .is_some_and(|own| Arc::ptr_eq(own, &identity))
                {
                    state.lines.remove(name);
                }
            }
        }
    }

    /// Forgets the runtime's memory of a removed agent.
    pub(crate) fn forget_agent(&self, name: &str) {
        let approval_error = match self.claude_delivery.remove_agent(name) {
            Ok(true) => {
                self.hub.invalidated(Listing::Activity);
                None
            }
            Ok(false) => None,
            Err(error) => Some(format!(
                "Could not remove @{name}'s Claude approval requests — {error}"
            )),
        };
        let queue_error = {
            let mut state = self.delivery.lock().unwrap();
            state.queue_errors.remove(name);
            state.integration_retries.remove(name);
            state.retries.retain(|_, retry| retry.agent != name);
            state.waiting.retain(|_, waited| waited.agent != name);
            state.inbox.remove(name);
            state.queue_errors.values().next().cloned()
        };
        let error = approval_error.or(queue_error);
        self.hub
            .update(|status| status.agents.delivery_error = error);
    }

    async fn pump(self: Arc<Core>, name: String) {
        loop {
            let work = {
                let mut state = self.delivery.lock().unwrap();
                // After shutdown nothing new starts; what is left stays in
                // Relaycast's queue for the next start.
                if self.stopping() {
                    state.lines.remove(&name);
                    return;
                }
                let Some(line) = state.lines.get_mut(&name) else {
                    return;
                };
                // A requested queue read goes before what was pushed
                // meanwhile: it hands the queue over oldest first, so a
                // message that only the read has (its push missed or
                // unreadable) is not overtaken by a later pushed one
                // (#2288). `Line::next` bounds that to one read.
                match line.next() {
                    Some(work) => work,
                    None => {
                        state.lines.remove(&name);
                        return;
                    }
                }
            };
            match work {
                Work::Pushed(delivery) => {
                    if let Some((registration, _)) = self.agent_credential(&name) {
                        self.handle(&delivery, &registration, true).await;
                    }
                }
                Work::Drain(number) => {
                    let read = self.drain(&name).await;
                    let mut state = self.delivery.lock().unwrap();
                    let Some(line) = state.lines.get_mut(&name) else {
                        continue;
                    };
                    // Finished, read or not: a failing queue never holds
                    // pushed work back for more than this one read.
                    line.read_done = number;
                    let Some(read) = read else {
                        continue;
                    };
                    let pushed = line.pushed.len();
                    // What the read handed over is not handled again from its
                    // pushed copy. After a full page nothing pushed goes
                    // either: messages queued after the page, but before a
                    // pushed one, were not read yet. Each stays in the queue,
                    // and the next read hands them over oldest first.
                    line.pushed
                        .retain(|(delivery, _)| !read.full && !read.ids.contains(&delivery.id));
                    if read.full && line.pushed.len() < pushed {
                        line.drain = true;
                    }
                }
            }
        }
    }

    /// The registration and token an agent acts with: deliveries to it are
    /// handled, and the relay-send socket sends as it, with these. Includes
    /// an agent's alias, and an alias being renamed away from.
    pub fn agent_credential(&self, name: &str) -> Option<(Registration, Secret)> {
        let current = self.store.read(|store| store.credential_named(name));
        current.or_else(|| self.retiring.lock().unwrap().get(name).cloned())
    }

    /// Ignore acknowledgements queued by a socket for a retired credential.
    pub(crate) fn record_push_presence(&self, target: &PushTarget, sent_at: Instant) {
        if self
            .agent_credential(&target.agent)
            .is_some_and(|(registration, token)| {
                registration.base_url == target.base_url && token == target.token
            })
        {
            self.delivery
                .lock()
                .unwrap()
                .presence_confirmed(&target.agent, sent_at);
        }
    }

    /// Before a session sends through the relay-send socket as `agent`:
    /// claims the automatic final answer that send replaces (the exact turn
    /// for `reply_to`, else the latest from `endpoint`), on disk, so the
    /// answer loop never sends a second one. When the claim cannot be saved
    /// nothing may be sent.
    pub fn claim_socket_reply(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> Result<(), RpcError> {
        self.claim_socket_reply_if(agent, endpoint, reply_to, || true)
            .map(drop)
    }

    /// The ordinary socket send owns its initial send only if `admit` wins
    /// while its request is live, under the fresh Store lock. A cancellation
    /// that won while queued/blocked leaves automatic-answer state unchanged.
    pub(crate) fn claim_socket_reply_if(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, RpcError> {
        self.claim_socket_reply_if_with_admission(agent, endpoint, reply_to, None, admit)
    }

    pub(crate) fn claim_socket_reply_if_with_admission(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        admission: Option<&crate::relay::op_sender::hook::Admission>,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, RpcError> {
        let Some((registration, _)) = self.agent_credential(agent) else {
            return Ok(admit());
        };
        self.claim_socket_reply_for_waiting_request(
            &registration,
            endpoint,
            reply_to,
            admission,
            || true,
            admit,
        )
    }

    pub(crate) fn claim_socket_reply_for_waiting_request(
        &self,
        registration: &Registration,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        admission: Option<&crate::relay::op_sender::hook::Admission>,
        waiting: impl Fn() -> bool,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, RpcError> {
        self.claim_socket_reply_with_history_for_waiting_request(
            registration,
            endpoint,
            reply_to,
            admission,
            waiting,
            admit,
            None,
        )
        .map(|(claimed, _)| claimed)
    }

    /// Couple passive ordinary provenance and the answer claim in one fresh
    /// decision/save. No staged history is assigned on refusal/cancellation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim_socket_reply_with_history_for_waiting_request(
        &self,
        registration: &Registration,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        admission: Option<&crate::relay::op_sender::hook::Admission>,
        waiting: impl Fn() -> bool,
        admit: impl FnOnce() -> bool,
        history_scope: Option<crate::relay::store::ordinary_fallbacks::Scope>,
    ) -> Result<
        (
            bool,
            Option<crate::relay::store::ordinary_fallbacks::Attempt>,
        ),
        RpcError,
    > {
        self.claim_socket_reply_for_dispatch_with_history(
            registration,
            endpoint,
            reply_to,
            admission,
            waiting,
            admit,
            history_scope,
            None,
            false,
        )
    }

    /// Verify the credential actually retained by the ordinary dispatcher.
    /// Generic claim callers still validate saved owner/alias lineage without
    /// introducing a cached credential read before the cancellable Store wait.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn claim_socket_reply_for_dispatch_with_history(
        &self,
        registration: &Registration,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        admission: Option<&crate::relay::op_sender::hook::Admission>,
        waiting: impl Fn() -> bool,
        admit: impl FnOnce() -> bool,
        history_scope: Option<crate::relay::store::ordinary_fallbacks::Scope>,
        dispatch_token: Option<&Secret>,
        require_tracked_history: bool,
    ) -> Result<
        (
            bool,
            Option<crate::relay::store::ordinary_fallbacks::Attempt>,
        ),
        RpcError,
    > {
        // Tests only: this core's claim saves fail, as a full disk would.
        #[cfg(test)]
        if claim_save_failures::armed(&self.store.path()) {
            return Err(RpcError::new(
                crate::relay::protocol::ErrorKind::StoreFailed,
                "Could not save reply state (injected). This attempt did not start a send. If an earlier attempt used an Idempotency-Key, its delivery remains uncertain; preserve the same key, recipient, parent and text for any retry.",
            ));
        }
        // Retain every foreign actor guard through the fresh Store CAS/save.
        // Acquisitions are nonblocking, matching protected prequeue arbitration.
        let private = self.store.path().parent().map(std::path::Path::to_path_buf)
            .ok_or_else(|| RpcError::new(crate::relay::protocol::ErrorKind::StoreFailed,
                "Reply reservation storage is unavailable. This attempt did not start a send. If an earlier attempt used an Idempotency-Key, its delivery remains uncertain; preserve the same key, recipient, parent and text for any retry."))?;
        if admission
            .is_some_and(|held| !held.owns_ordinary_namespace(&private, &registration.agent_id))
        {
            return Err(RpcError::new(crate::relay::protocol::ErrorKind::Conflict,
                "The ordinary sender admission does not own this identity and storage. This attempt did not start a send. If an earlier attempt used an Idempotency-Key, its delivery remains uncertain; preserve the same key, recipient, parent and text for any retry."));
        }
        let states = crate::relay::op_sender::SenderStates::new(&private);
        let outbox = crate::relay::op_sender::journal::Outbox::new(&private);
        let mut retained_guards = Vec::new();
        // Read in the same change as the claim: during a rename the old
        // name still sends, but its answers are already the new agent's.
        self.store
            .update_current_while(waiting, |store| {
                // A target alone cannot authorize a replacement identity. A
                // genuine rename retains the captured name/id/time as an actual
                // saved forwarding credential, even when its answer owner id
                // changes. Titles, missing markers and workspace-key renewal
                // are not sender identity; a different dispatch bearer is.
                let mut holders = store.registrations.iter()
                    .filter(|row| row.answers_to(&registration.name));
                let current = holders.next();
                let unique_holder = holders.next().is_none();
                let credential = store.credential_named(&registration.name);
                let valid_sender = current.zip(credential.as_ref()).is_some_and(|(owner, (fresh, token))| {
                    let same_spawn = match (&registration.spawn, &fresh.spawn) {
                        (None, None) => true,
                        (Some(old), Some(now)) => old.invocation_id == now.invocation_id
                            && old.harness == now.harness && old.gate_launch == now.gate_launch
                            && old.process == now.process && old.taken_over_at == now.taken_over_at,
                        _ => false,
                    };
                    unique_holder && owner.target == registration.target
                        && fresh.name == registration.name && fresh.agent_id == registration.agent_id
                        && fresh.registered_at == registration.registered_at
                        && fresh.target == registration.target && fresh.base_url == registration.base_url
                        && fresh.control_url == registration.control_url && fresh.route_binding == registration.route_binding
                        && fresh.gate.is_some() == registration.gate.is_some() && same_spawn
                        && dispatch_token.is_none_or(|captured| captured == token)
                });
                if !valid_sender {
                    return Err(RpcError::new(crate::relay::protocol::ErrorKind::Conflict,
                        "The captured sender or its dispatch credential no longer owns this session. This attempt did not start a send."));
                }
                let owner = current.expect("validated unique current owner").agent_id.clone();
                // A deciding callback's Err/false does not roll back Store
                // mutations. Stage provenance on a private clone first.
                // This passive history exists only for generated fallback keys;
                // untracked caller keys must remain unknown, never KnownUnsent.
                let (staged_history, history_attempt) = if let Some(scope) = history_scope {
                    let mut staged = store.ordinary_fallback_history.clone();
                    let attempt = match staged.as_mut() {
                        Some(history) => history.begin(scope, true).map_err(|_|
                            RpcError::new(crate::relay::protocol::ErrorKind::Conflict,
                                "The ordinary key's recorded scope is unavailable or different. This attempt did not start a send; preserve the exact original key, route/mode, recipient, parent and text."))?,
                        None => None,
                    };
                    (staged, attempt)
                } else { (None, None) };
                if require_tracked_history && history_attempt.is_none() {
                    return Err(RpcError::new(crate::relay::protocol::ErrorKind::Conflict,
                        "The captured ordinary retry history is no longer available. This attempt did not start a send; preserve the exact original key, route/mode, recipient, parent and text."));
                }
                if history_attempt.is_some() {
                    // Every recorded ordinary key reaching this path is a
                    // retry: its initial unkeyed claim preceded generated-key
                    // fallback, or it originally had no answer to claim. Never
                    // consume a newer opportunity, including after NoWrite.
                    // This does not assert that any prior POST was accepted.
                    if !admit() { return Ok((false, None)); }
                    store.ordinary_fallback_history = staged_history;
                    return Ok((true, history_attempt));
                }
                if store.socket_reply_reserved(&owner, endpoint, reply_to) {
                    return Err(RpcError::new(
                        crate::relay::protocol::ErrorKind::Conflict,
                        "An unfinished automatic attempt owns this answer. This attempt did not start a send. If an earlier attempt used an Idempotency-Key, its delivery remains uncertain; preserve the same key, recipient, parent and text for any retry.",
                    ));
                }
                let reserved_parent = reply_to.map(str::to_owned)
                    .or_else(|| store.socket_reply_target(&owner, endpoint, None));
                if let Some(parent) = reserved_parent {
                    for reservation in store.pre_queue_intents.iter().flatten().filter(|intent| {
                        intent.agent_id == owner && intent.message_id == parent
                    }) {
                        let needed = match reservation.journal_actor_id.as_deref() {
                            None => true, // legacy/unknown never authorizes a competitor
                            Some(actor) if admission.is_some_and(|held| held.owns_ordinary_namespace(&private, actor)) =>
                                outbox.reservation_needed_ordinary(actor, &reservation.owner, &parent,
                                    admission.expect("validated held admission")).unwrap_or(true),
                            Some(actor) => match states.lock(actor) {
                                Err(_) => true,
                                Ok(guard) => {
                                    let needed = outbox.reservation_needed(actor, &reservation.owner, &parent, &guard)
                                        .unwrap_or(true);
                                    retained_guards.push(guard);
                                    needed
                                }
                            },
                        };
                        if needed {
                            return Err(RpcError::new(crate::relay::protocol::ErrorKind::Conflict,
                                "An unfinished protected operation reserves this answer. This attempt did not start a send. If an earlier attempt used an Idempotency-Key, its delivery remains uncertain; preserve the same key, recipient, parent and text for any retry."));
                        }
                    }
                }
                if !admit() {
                    return Ok((false, None));
                }
                store.claim_socket_reply(&owner, endpoint, reply_to);
                Ok((true, None))
            })
            .map_err(|error| {
                RpcError::new(
                    crate::relay::protocol::ErrorKind::StoreFailed,
                    format!("Could not save reply state. This attempt did not start a send. If an earlier attempt used an Idempotency-Key, its delivery remains uncertain; preserve the same key, recipient, parent and text for any retry. {error}"),
                )
            })?.unwrap_or(Ok((false, None)))
    }

    /// [`crate::relay::store::Store::socket_reply_target`] for `agent`,
    /// selected from the store as it is on disk now (what any other handle
    /// or process wrote, merged in), under its file lock: a stale copy never
    /// freezes "no answer" over one another writer recorded. An error means
    /// the store could not be read; nothing may be fixed from a guess.
    pub fn socket_reply_target(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        key: &str,
        held_actor: &crate::relay::op_sender::ActorLock,
    ) -> Result<
        crate::relay::op_sender::journal::AnswerPlan,
        crate::relay::op_sender::http::SendError,
    > {
        use crate::relay::op_sender::{
            http::SendError,
            journal::{AnswerPlan, Outbox},
            SenderStates,
        };
        let private = self
            .store
            .path()
            .parent()
            .map(std::path::Path::to_path_buf)
            .ok_or(SendError::Storage)?;
        let states = SenderStates::new(&private);
        // A same actor label does not prove that this store still shares the
        // directory and actual lock file acquired by the protected admission.
        if !held_actor.owns(&states, held_actor.actor()) {
            return Err(SendError::Unconfigured);
        }
        let Some((registration, _)) = self.agent_credential(agent) else {
            return Ok(AnswerPlan {
                target: None,
                pre_queue: false,
            });
        };
        if registration.agent_id != held_actor.actor() {
            return Err(SendError::Unconfigured);
        }
        let outbox = Outbox::new(&private);
        // Cross-alias actor guards are NONBLOCKING and retained through the
        // Core-file save/CAS. Never wait for another actor while holding the
        // shared Core-store lock; an in-flight pre-journal owner is retained.
        let mut retained_guards = Vec::new();
        self.store
            .update_current(|store| {
                if !held_actor.owns(&states, &registration.agent_id) {
                    return Err(SendError::Unconfigured);
                }
                let owner = store.reply_owner(&registration).agent_id.clone();
                if store.socket_reply_reserved(&owner, endpoint, reply_to) {
                    return Err(SendError::AnswerReserved);
                }
                let target = store.socket_reply_target(&owner, endpoint, reply_to);
                let pre_queue = reply_to.is_some_and(|parent| {
                    target.as_deref() == Some(parent)
                        && !store
                            .replies
                            .iter()
                            .flatten()
                            .any(|row| row.agent_id == owner && row.message_id == parent)
                });
                if let Some(parent) = reply_to.filter(|_| pre_queue) {
                    let existing: Vec<_> = store
                        .pre_queue_intents
                        .iter()
                        .flatten()
                        .filter(|intent| intent.agent_id == owner && intent.message_id == parent)
                        .cloned()
                        .collect();
                    for reservation in &existing {
                        if reservation.journal_actor_id.as_deref() == Some(held_actor.actor())
                            && reservation.owner == key
                        {
                            continue;
                        }
                        let needed = match reservation.journal_actor_id.as_deref() {
                            None => true,
                            Some(actor) if actor == held_actor.actor() => outbox
                                .reservation_needed(actor, &reservation.owner, parent, held_actor)
                                .unwrap_or(true),
                            Some(actor) => match states.lock(actor) {
                                Err(_) => true,
                                Ok(guard) => {
                                    let needed = outbox
                                        .reservation_needed(
                                            actor,
                                            &reservation.owner,
                                            parent,
                                            &guard,
                                        )
                                        .unwrap_or(true);
                                    retained_guards.push(guard);
                                    needed
                                }
                            },
                        };
                        if needed {
                            // Still unanswered: a claim-free send could race
                            // the automatic producer when it queues this row.
                            // Manual follow-ups require an already claimed
                            // answer, not another key's pending reservation.
                            return Err(SendError::AnswerReserved);
                        }
                    }
                    // Reservation settlement can invoke a sync callback; do
                    // not mutate the claim if that displaced the held owner.
                    if !held_actor.owns(&states, &registration.agent_id) {
                        return Err(SendError::Unconfigured);
                    }
                    let intents = store.pre_queue_intents.get_or_insert_with(Vec::new);
                    intents.retain(|c| c.agent_id != owner || c.message_id != parent);
                    intents.push(crate::relay::store::ReplyClaim {
                        agent_id: owner,
                        message_id: parent.into(),
                        owner: key.into(),
                        journal_actor_id: Some(held_actor.actor().into()),
                    });
                }
                Ok(AnswerPlan { target, pre_queue })
            })
            .map_err(|_| SendError::Storage)?
    }

    /// Claims exactly `target` for `agent`, for the protected operation
    /// `owner` ([`crate::relay::store::Store::claim_socket_reply_target`]),
    /// durably: the claim (a new one, or this operation's own from an
    /// earlier attempt) is settled to disk before this returns, so nothing
    /// is sent on a claim a crash could undo. An answer another producer
    /// claimed is [`TargetClaimError::Taken`]: nothing may be sent.
    pub fn claim_socket_reply_target(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        target: Option<&str>,
        owner: &str,
        pre_queue: bool,
        journal_actor: &str,
    ) -> Result<(), TargetClaimError> {
        self.claim_socket_reply_target_on_route(
            agent,
            endpoint,
            reply_to,
            target,
            owner,
            pre_queue,
            journal_actor,
            None,
        )
    }

    /// The socket's before-POST boundary. Revalidate its authenticated route
    /// in the same fresh store decision as the claim, including frozen None
    /// plans. Outcome-only recovery never calls this boundary.
    pub(crate) fn claim_socket_reply_target_on_route(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        target: Option<&str>,
        owner: &str,
        pre_queue: bool,
        journal_actor: &str,
        verified_route: Option<&crate::relay::store::ReplyRoute>,
    ) -> Result<(), TargetClaimError> {
        use crate::relay::store::TargetClaim;
        let Some((registration, _)) = self.agent_credential(agent) else {
            return Err(TargetClaimError::Gone);
        };
        if registration.agent_id != journal_actor {
            return Err(TargetClaimError::Gone);
        }
        #[cfg(test)]
        if target.is_some() && claim_save_failures::armed(&self.store.path()) {
            claim_save_failures::protected_hit(&self.store.path());
            return Err(TargetClaimError::NotSaved);
        }
        #[cfg(test)]
        protected_actor_tests::before_claim(&self.store.path());
        // Decided against the store as it is on disk now, under its lock.
        let (claim, claim_agent) = self
            .store
            .update_current(|store| {
                // The captured credential was only an early refusal check.
                // Re-select inside the SAME physical deciding transaction,
                // before all outcomes including frozen None/Nothing. Outcome-
                // only recovery never calls this before-POST boundary.
                let Some((current, _)) = store.credential_named(agent) else {
                    return Err(TargetClaimError::Gone);
                };
                if current.agent_id != journal_actor {
                    return Err(TargetClaimError::Gone);
                }
                let agent = store.reply_owner(&current).agent_id.clone();
                if let Some(expected) = verified_route {
                    if reply_to != Some(expected.message_id.as_str())
                        || store.reply_route(&agent, &expected.message_id).as_ref()
                            != Some(expected)
                    {
                        return Err(TargetClaimError::Gone);
                    }
                }
                // A retry owns its frozen answer, not a newer plain-DM
                // opportunity. Explicit replies still arbitrate their parent,
                // including follow-ups whose frozen target is None.
                // A frozen None is not permission to bypass an automatic
                // reservation that appeared since preparation. Select current
                // work only to CHECK reservation, never to claim a new answer.
                let current_parent = if target.is_none() && reply_to.is_none() {
                    store.socket_reply_parent(&agent, endpoint, None)
                } else {
                    None
                };
                let reserved_parent = target.or(reply_to).or(current_parent.as_deref());
                if store.automatic_reply_reserved_for_parent(&agent, reserved_parent) {
                    return Err(TargetClaimError::Reserved);
                }
                let claim = store.claim_socket_reply_target(
                    &agent,
                    endpoint,
                    reply_to,
                    target,
                    owner,
                    pre_queue,
                    journal_actor,
                );
                Ok((claim, agent))
            })
            .map_err(|_| TargetClaimError::NotSaved)??;
        match claim {
            TargetClaim::Nothing => Ok(()),
            TargetClaim::Taken => Err(TargetClaimError::Taken),
            TargetClaim::Gone => Err(TargetClaimError::Gone),
            TargetClaim::Claimed | TargetClaim::Owned => {
                #[cfg(test)]
                if claim_save_failures::settle_armed(&self.store.path()) {
                    return Err(TargetClaimError::NotSaved);
                }
                match self.store.settle_protected_reply_claim_on_route(
                    &claim_agent,
                    target.ok_or(TargetClaimError::Gone)?,
                    owner,
                    journal_actor,
                    verified_route,
                    reply_to.is_none(),
                ) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(TargetClaimError::Gone),
                    Err(_) => Err(TargetClaimError::NotSaved),
                }
            }
        }
    }

    /// The messages a session was shown a reply command for: the parents
    /// its socket send may answer beneath.
    pub fn reply_parents(&self, agent: &str) -> HashSet<String> {
        match self.agent_credential(agent) {
            Some((registration, _)) => self
                .store
                .read(|s| s.reply_routes_for(&s.reply_owner(&registration).agent_id)),
            None => Default::default(),
        }
    }

    /// The recorded route for one parent `agent` may answer (relay#2331).
    pub fn reply_route(
        &self,
        agent: &str,
        parent: &str,
    ) -> Option<crate::relay::store::ReplyRoute> {
        let (registration, _) = self.agent_credential(agent)?;
        self.store
            .read(|s| s.reply_route(&s.reply_owner(&registration).agent_id, parent))
    }

    /// The latest merged parent route, decided under the Core file lock.
    /// The caller already holds this operation's actor admission; taking it
    /// does not itself refresh this handle's independently saved Core store.
    pub(crate) fn reply_route_current(
        &self,
        registration: &Registration,
        parent: &str,
    ) -> Result<Option<crate::relay::store::ReplyRoute>, crate::relay::store::StoreError> {
        self.store.update_current(|store| {
            store.reply_route(&store.reply_owner(registration).agent_id, parent)
        })
    }

    /// Whether the session sent `delivery` itself, as its name or its alias.
    fn sent_by_itself(&self, delivery: &Delivery, registration: &Registration) -> bool {
        let Some(sender) = delivery.sender.as_deref() else {
            return false;
        };
        sender == registration.name
            || self
                .store
                .read(|s| s.reply_owner(registration).answers_to(sender))
    }

    /// Whether `registration` is still the agent under its name: not
    /// removed, nor replaced, since it was read.
    fn current(&self, registration: &Registration) -> bool {
        self.agent_credential(&registration.name)
            .is_some_and(|(active, _)| active.agent_id == registration.agent_id)
    }

    /// Reads `name`'s queue and handles what is pending; returns what the
    /// read returned, `None` when nothing was read.
    async fn drain(self: &Arc<Core>, name: &str) -> Option<QueueRead> {
        let (registration, token) = self.agent_credential(name)?;
        // An absent registration's queue is never read, not even by a retry
        // scheduled before its session ended: a read with its token would
        // show the agent active again. Its messages wait on Relaycast.
        if registration.missing_since.is_some() {
            return None;
        }
        let workspace = self.relaycast_registration_scope(&registration, &token);
        if !self.relaycast_poll_allowed(&workspace) {
            // A periodic request may have been queued just before another
            // call established the workspace pause. Do not let that gated
            // no-op consume this agent's safety-net interval.
            self.delivery.lock().unwrap().last_queue_poll.remove(name);
            return None;
        }
        let held_before_read = self.claude_delivery.held_ids_for_agent(name);
        let started = Instant::now();
        let result = client::deliveries(&registration.base_url, &token).await;
        self.observe_relaycast_result(&workspace, &result);
        match result {
            Ok(deliveries) => {
                self.credit_queue_read_if_current(
                    &registration,
                    &token,
                    deliveries.iter().any(|d| d.is_pending()),
                    started,
                    Instant::now(),
                );
                self.set_queue_error(name, None);
                // What left the queue (settled, expired) is not tried again.
                let queued: HashSet<&str> = deliveries.iter().map(|d| d.id.as_str()).collect();
                match self
                    .claude_delivery
                    .reconcile_queue(&held_before_read, &queued)
                {
                    Ok(true) => self.hub.invalidated(Listing::Activity),
                    Ok(false) => {}
                    Err(error) => self.set_queue_error(
                        name,
                        Some(format!(
                            "@{name}: Could not clean up expired approval requests — {error}"
                        )),
                    ),
                }
                let full = deliveries.len() >= client::QUEUE_PAGE as usize;
                self.keep_queued(name, &queued, !full);
                self.handle_pending(&deliveries, &registration).await;
                return Some(QueueRead {
                    ids: deliveries.into_iter().map(|d| d.id).collect(),
                    full,
                });
            }
            // A gate agent's token expired or was revoked: it registers
            // again, once, and its queue is read with the new token.
            Err(error)
                if registration.gate.is_some()
                    && crate::relay::sdk_gaps::is_gate_unauthenticated(&error)
                    && self.current(&registration) =>
            {
                match self.renew_gate_registration(name, Some(&token)).await {
                    crate::relay::agents::Renewal::Renewed => self.request_drain(name),
                    crate::relay::agents::Renewal::Stopped
                    | crate::relay::agents::Renewal::NotRenewed => {
                        let message = self
                            .gate_error(name)
                            .unwrap_or_else(|| RpcError::from_relaycast(&error).message);
                        self.set_queue_error(name, Some(format!("@{name}: {message}")));
                    }
                }
            }
            // An agent removed while its queue was read reports nothing.
            Err(error) if self.current(&registration) => {
                let mapped = RpcError::from_relaycast(&error);
                self.set_queue_error(name, Some(format!("@{name}: {}", mapped.message)));
            }
            Err(_) => {}
        }
        None
    }

    fn set_queue_error(&self, name: &str, error: Option<String>) {
        let first = {
            let mut state = self.delivery.lock().unwrap();
            match error {
                Some(error) => state.queue_errors.insert(name.into(), error),
                None => state.queue_errors.remove(name),
            };
            state.queue_errors.values().next().cloned()
        };
        self.hub
            .update(|status| status.agents.delivery_error = first);
    }

    /// One delivery, under its agent's lock: never handled twice at once,
    /// and never injected once the agent was removed or replaced since
    /// `read` was read.
    async fn handle(self: &Arc<Core>, delivery: &Delivery, read: &Registration, from_push: bool) {
        let lock = self.agent_locks.get(&read.name);
        let _delivering = lock.lock().await;
        if self.stopping() {
            return;
        }
        // The registration as it is now, not as the queue read began: a
        // webhook or integration channel added meanwhile already routes.
        let Some((registration, token)) = self
            .agent_credential(&read.name)
            .filter(|(active, _)| active.agent_id == read.agent_id)
        else {
            return;
        };
        // A pushed delivery for a session that has since ended waits too.
        if registration.missing_since.is_some() {
            return;
        }
        let (registration, token) = (&registration, &token);
        let waiting = {
            let mut state = self.delivery.lock().unwrap();
            match state.retries.get_mut(&delivery.id) {
                Some(retry) if retry.after > Instant::now() => true,
                // This pass decides again whether it holds later messages
                // back: only a new `Waiting` or `Retry` keeps it doing so, so
                // a message held for approval, skipped or settled never
                // blocks the session.
                Some(retry) => {
                    retry.holds_later = false;
                    false
                }
                None => false,
            }
        };
        if waiting {
            return;
        }
        let base = &registration.base_url;
        let workspace = self.relaycast_registration_scope(registration, token);
        // Consent belongs to the active desktop workspace, not to whichever
        // registration credential happened to read this delivery.
        let _ = self.scope_claude_delivery();
        if self
            .native_settlement_reservation(registration, &delivery.id)
            .is_some_and(|attempt| !attempt.ready_to_submit)
        {
            // The independent settlement lane owns this attempt even if
            // Relaycast still offers the row in its active queue.
            return;
        }
        let (handled, in_doubt, refused) = self.store.read(|s| {
            (
                s.was_handled(&delivery.id),
                s.was_in_doubt(&delivery.id),
                s.was_refused(&delivery.id),
            )
        });
        if handled {
            // Put into the session on an earlier pass whose settlement was
            // lost: make the record durable, then settle again. An ack would
            // record an in-doubt delivery as arrived, so it is failed again.
            if self.store.flush().is_ok() {
                let _ = if refused {
                    self.settle_refused_delivery(registration, token, &delivery.id)
                        .await
                } else if in_doubt {
                    self.relaycast_fail(
                        &workspace,
                        base,
                        token,
                        &delivery.id,
                        "in doubt, not resent",
                        false,
                    )
                    .await
                } else {
                    self.relaycast_ack(&workspace, base, token, &delivery.id)
                        .await
                };
                self.claude_delivery.finish(&delivery.id);
            }
            return;
        }
        if self.sent_by_itself(delivery, registration) {
            let _ = self
                .relaycast_ack(&workspace, base, token, &delivery.id)
                .await;
            return;
        }
        let Some(current) = self
            .admit_delivery(registration, delivery, &workspace, token)
            .await
        else {
            return;
        };
        let registration = &current;
        // The owner's reply to a live app-server request is a protocol
        // answer, not a new user turn (`spawn::drive`).
        if self
            .took_owner_reply(registration, delivery, (&workspace, base, token))
            .await
        {
            return;
        }
        match self.claude_delivery.decide(registration, delivery) {
            ClaudeConsent::Deliver => {}
            ClaudeConsent::Hold => {
                self.hold_claude_delivery(registration, delivery);
                return;
            }
            ClaudeConsent::Dismiss => {
                if self
                    .relaycast_ack(&workspace, base, token, &delivery.id)
                    .await
                {
                    self.claude_delivery.finish(&delivery.id);
                }
                self.record(
                    registration,
                    delivery,
                    DeliveryOutcome::Skipped,
                    Some("Dismissed by the local user.".into()),
                );
                return;
            }
            ClaudeConsent::ReadQueue => {
                if from_push {
                    self.request_drain(&registration.name);
                } else {
                    // The full queue record is also missing an authenticated
                    // address. Keep it visible for a one-time choice, but do
                    // not offer a persistent sender exception.
                    self.hold_claude_delivery(registration, delivery);
                }
                return;
            }
            ClaudeConsent::Handled(outcome) => {
                let recorded = match &outcome {
                    PriorOutcome::Delivered => self.store.remember(|store| {
                        store.record_injected(&delivery.id);
                    }),
                    PriorOutcome::InDoubt => self.store.remember(|store| {
                        store.record_in_doubt(&delivery.id);
                    }),
                    PriorOutcome::Refused(reason) => self.store.remember(|store| {
                        store.queue_refusal_with_reason(
                            &delivery.id,
                            &registration.agent_id,
                            Some(reason),
                        );
                    }),
                };
                if recorded.is_ok() {
                    match outcome {
                        PriorOutcome::Delivered => {
                            let _ = self
                                .relaycast_ack(&workspace, base, token, &delivery.id)
                                .await;
                        }
                        PriorOutcome::InDoubt => {
                            let _ = self
                                .relaycast_fail(
                                    &workspace,
                                    base,
                                    token,
                                    &delivery.id,
                                    "in doubt, not resent",
                                    false,
                                )
                                .await;
                        }
                        PriorOutcome::Refused(_) => {
                            self.settle_refused_delivery(registration, token, &delivery.id)
                                .await;
                        }
                    }
                    self.claude_delivery.finish(&delivery.id);
                }
                return;
            }
        }
        // Direct messages go in in the order they were sent: one sent after
        // a message still waiting for its retry would otherwise take the
        // session's next turn first (#2288). It waits, as any `Waiting`
        // message does, and goes once the earlier one settles or leaves the
        // queue; the earliest is never held, so the session is never wedged.
        if self.behind_earlier_message(registration, delivery) {
            self.keep_waiting(
                registration,
                delivery,
                &InjectOutcome::Waiting(BEHIND_EARLIER.into()),
            );
            return;
        }
        let from =
            |channel: Option<&str>| channel.is_some() && delivery.channel_id.as_deref() == channel;
        let via_webhook = from(registration.webhook.as_ref().map(|w| w.channel_id.as_str()));
        let via_integration = from(
            registration
                .integration_channel_id
                .as_deref()
                .filter(|channel| !channel.is_empty()),
        );
        let mut saved = self.with_saved_attachments(delivery, base, token).await;
        if let Some(saved) = saved.as_mut() {
            self.add_fetch_hints(&registration.target, &mut saved.attachments)
                .await;
        }
        let (text, hint, source) = self
            .session_text(
                registration,
                (delivery, saved.as_ref()),
                via_webhook,
                via_integration,
            )
            .await;
        // A delegate's owner approval, attested by Cloud and verified here,
        // puts the delegate line under a peer's attribution
        // (`relay::delegation`), before the hand-over and so before the
        // acknowledgement. Any failure leaves it a peer's message.
        let text = match source {
            // Every relayed source but the verified owner's own message: the
            // spawning agent's or a leader's frame keeps its line, and the
            // delegate line goes under it.
            session_text::InputSource::Peer
            | session_text::InputSource::Teammate
            | session_text::InputSource::Requester
            | session_text::InputSource::Leader
                if !via_webhook && !via_integration =>
            {
                self.with_delegation(registration, delivery, token, text)
                    .await
            }
            _ => text,
        };
        let terminal = via_integration
            .then(|| {
                delivery.text.as_deref().and_then(|text| {
                    crate::relay::integrations::terminal_integration(
                        registration,
                        text,
                        delivery.relayfile_path.as_deref(),
                    )
                })
            })
            .flatten();
        // The command is already in `text`. Record the parent before the
        // session can run it. A Muse courier can sit inside this call for
        // the whole receipt window after the prompt is visible.
        let manual = hint.is_some();
        if manual {
            self.authorize_dm_reply(registration, delivery);
        }
        // Whether this injection's outcome is journalled is decided before it
        // starts, so a hold lifted meanwhile cannot drop the marker of a
        // message injected under it.
        let journal = self
            .claude_delivery
            .records_outcome(registration, &delivery.id);
        let outcome = self
            .deliver_session_text(registration, delivery, text, source)
            .await;
        let prefix = self.machine_prefix.clone();
        match outcome {
            InjectOutcome::Delivered => {
                self.settled(&delivery.id);
                if journal {
                    let _ = self.claude_delivery.consume(
                        &delivery.id,
                        &registration.name,
                        PriorOutcome::Delivered,
                    );
                    // Delivered stays delivered; this only watches whether
                    // the session reads it.
                    self.watch_inbox(registration, &delivery.message_id);
                }
                let recorded = self.store.remember(|store| {
                    store.record_injected(&delivery.id);
                    record_reply(store, delivery, registration, manual, &prefix);
                    mark_terminal(store, registration, terminal.as_ref());
                });
                // Acknowledged only once the record that prevents a second
                // injection is on disk; otherwise the next pass retries the
                // save and the acknowledgement, never the injection.
                if recorded.is_ok() {
                    if !self.has_pending_native_settlement(registration, &delivery.id) {
                        let _ = self
                            .relaycast_ack(&workspace, base, token, &delivery.id)
                            .await;
                    }
                    clean_terminal(self, registration, terminal);
                    self.claude_delivery.finish(&delivery.id);
                }
                self.record_handed_over(registration, delivery).await;
            }
            InjectOutcome::InDoubt(reason) => {
                self.settled(&delivery.id);
                // The prompt, and its reply command, may already be in the
                // session: keep the reply paths as for a confirmed injection.
                // Reported only once the in-doubt record is on disk; until
                // then the next pass saves it and reports it.
                if journal {
                    let _ = self.claude_delivery.consume(
                        &delivery.id,
                        &registration.name,
                        PriorOutcome::InDoubt,
                    );
                }
                let recorded = self.store.remember(|store| {
                    store.record_in_doubt(&delivery.id);
                    record_reply(store, delivery, registration, manual, &prefix);
                    mark_terminal(store, registration, terminal.as_ref());
                });
                if recorded.is_ok()
                    && !self.has_pending_native_settlement(registration, &delivery.id)
                {
                    let _ = self
                        .relaycast_fail(
                            &workspace,
                            base,
                            token,
                            &delivery.id,
                            &format!("in doubt, not resent: {reason}"),
                            false,
                        )
                        .await;
                    clean_terminal(self, registration, terminal);
                    self.claude_delivery.finish(&delivery.id);
                }
                self.record(
                    registration,
                    delivery,
                    DeliveryOutcome::InDoubt,
                    Some(format!("May have arrived; not resent — {reason}")),
                );
            }
            InjectOutcome::Retry(reason) => {
                // Nothing reached the session, so the command was not shown.
                self.revoke_reply_parent(registration, &delivery.message_id);
                // It stays in Relaycast's queue:
                // tried again shortly (a briefly locked queue or a restarting
                // session usually clears in seconds), and it expires there if
                // the session never comes back.
                let (units, read_now) = {
                    let mut state = self.delivery.lock().unwrap();
                    let failures = state
                        .retries
                        .get(&delivery.id)
                        .map_or(0, |retry| retry.failures)
                        + 1;
                    let units = 30f64.min(3.0 * 2f64.powi(failures as i32 - 1));
                    let delay = self.config.delivery_timing.retry_unit.mul_f64(units);
                    let mut retry = Retry::new(
                        &registration.name,
                        Instant::now() + delay,
                        failures,
                        delivery,
                    );
                    // It did not arrive here: later ones wait behind it,
                    // unless its session already took it from its own queue.
                    retry.holds_later = true;
                    (units, state.save_retry(&delivery.id, retry))
                };
                if read_now {
                    self.request_drain(&registration.name);
                }
                self.drain_later(registration, units + 0.2);
                self.record(
                    registration,
                    delivery,
                    DeliveryOutcome::Failed,
                    Some(reason),
                );
            }
            InjectOutcome::Refused(reason) => {
                self.revoke_reply_parent(registration, &delivery.message_id);
                self.settled(&delivery.id);
                // A terminal event is not disposable even when its text cannot
                // enter the session. Save the retirement marker before making
                // Relaycast's non-retryable settlement durable.
                if journal {
                    let _ = self.claude_delivery.consume(
                        &delivery.id,
                        &registration.name,
                        PriorOutcome::Refused(reason.clone()),
                    );
                }
                let recorded = self
                    .store
                    .remember(|store| {
                        store.queue_refusal_with_reason(
                            &delivery.id,
                            &registration.agent_id,
                            Some(&reason),
                        );
                        mark_terminal(store, registration, terminal.as_ref());
                    })
                    .is_ok();
                // Hide an archived session immediately, but keep its
                // registration until the independent settlement journal drains.
                if registration.target.kind == SessionKind::ClaudeCloud
                    && crate::relay::claude::is_archived_refusal(&reason)
                {
                    // Through an alias, the session is archived under its name.
                    let name = self
                        .store
                        .read(|s| s.reply_owner(registration).name.clone());
                    self.mark_sessions_archived(std::slice::from_ref(&name));
                }
                if recorded {
                    self.settle_refused_delivery(registration, token, &delivery.id)
                        .await;
                    clean_terminal(self, registration, terminal);
                    self.claude_delivery.finish(&delivery.id);
                }
                self.record(
                    registration,
                    delivery,
                    DeliveryOutcome::Failed,
                    Some(format!("Refused; not retried — {reason}")),
                );
            }
            InjectOutcome::Waiting(_)
            | InjectOutcome::Accepted(_)
            | InjectOutcome::WaitingForTurn(_) => {
                // Waiting never handed the prompt over. Accepted and
                // waiting-for-turn did: the command becomes visible before
                // this delivery is confirmed, so the parent stays allowed.
                if matches!(outcome, InjectOutcome::Waiting(_)) {
                    self.revoke_reply_parent(registration, &delivery.message_id);
                }
                self.keep_waiting(registration, delivery, &outcome);
            }
        }
    }

    /// Leaves a delivery the session has not taken (`Waiting`) or not yet
    /// confirmed (`Accepted`, `WaitingForTurn`) in the queue, and looks
    /// again after five retry units.
    fn keep_waiting(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        outcome: &InjectOutcome,
    ) {
        let (InjectOutcome::Waiting(reason)
        | InjectOutcome::Accepted(reason)
        | InjectOutcome::WaitingForTurn(reason)) = outcome
        else {
            return;
        };
        self.note_waiting(registration, delivery, outcome);
        let read_now = {
            let mut state = self.delivery.lock().unwrap();
            let delay = self.config.delivery_timing.retry_unit.mul_f64(5.0);
            let mut retry = Retry::new(&registration.name, Instant::now() + delay, 0, delivery);
            match outcome {
                InjectOutcome::Waiting(reason) => match provider_orders(reason) {
                    Some(held) => retry.handed_over = held,
                    None => retry.holds_later = true,
                },
                _ => retry.handed_over = true,
            }
            state.save_retry(&delivery.id, retry)
        };
        if read_now {
            self.request_drain(&registration.name);
        }
        self.drain_later(registration, 5.2);
        self.record_settled(
            registration,
            delivery,
            DeliveryOutcome::Waiting,
            Some(reason.clone()),
            DeliverySettlement::of(outcome),
        );
    }

    /// Whether `delivery`, a direct message, must wait behind an earlier
    /// direct message to the same agent that is still out of the session
    /// (its last pass `Waiting` or `Retry`). One already handed over is the
    /// provider's to order and is never held. Messages are compared in send
    /// order, so the earliest waiting one is never held itself.
    fn behind_earlier_message(&self, registration: &Registration, delivery: &Delivery) -> bool {
        let Some(order) = SendOrder::of(delivery) else {
            return false;
        };
        let state = self.delivery.lock().unwrap();
        if state
            .retries
            .get(&delivery.id)
            .is_some_and(|retry| retry.handed_over)
        {
            return false;
        }
        state.retries.iter().any(|(id, retry)| {
            *id != delivery.id
                && retry.agent == registration.name
                && retry.holds_later
                && retry
                    .send_order
                    .is_some_and(|earlier| earlier.before(&order))
        })
    }

    /// Reads the agent's queue again after `units` retry units, if it is
    /// still on the relay then.
    fn drain_later(self: &Arc<Core>, registration: &Registration, units: f64) {
        let core = self.clone();
        let registration = registration.clone();
        let delay = self.config.delivery_timing.retry_unit.mul_f64(units);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if core.current(&registration) {
                core.request_drain(&registration.name);
            }
        });
    }

    fn record(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        outcome: DeliveryOutcome,
        detail: Option<String>,
    ) {
        self.record_settled(registration, delivery, outcome, detail, None);
    }

    fn record_settled(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        outcome: DeliveryOutcome,
        detail: Option<String>,
        settlement: Option<DeliverySettlement>,
    ) {
        self.record_activity(DeliveryActivity {
            at_ms: now_ms(),
            agent: registration.name.clone(),
            sender: delivery.sender.clone(),
            preview: preview(delivery),
            outcome,
            detail,
            settlement,
        });
    }

    pub(crate) fn record_activity(&self, entry: DeliveryActivity) {
        {
            let mut state = self.delivery.lock().unwrap();
            state.activity.push_front(entry);
            state.activity.truncate(ACTIVITY_KEPT);
        }
        self.hub.invalidated(Listing::Activity);
    }

    /// Recent delivery outcomes, newest first.
    pub fn activity_list(&self, limit: Option<usize>) -> Vec<DeliveryActivity> {
        let state = self.delivery.lock().unwrap();
        state
            .activity
            .iter()
            .take(limit.unwrap_or(ACTIVITY_KEPT))
            .cloned()
            .collect()
    }

    /// The safety net under push, until shutdown. A pass in progress
    /// finishes first.
    pub async fn delivery_loop(self: Arc<Core>) {
        let mut stopping = self.shutdown_requested();
        while !*stopping.borrow() {
            // Include the work in this pass in the poll interval. A slow
            // heartbeat cohort must not add another full sleep afterwards.
            let started = tokio::time::Instant::now();
            self.poll_once().await;
            // Re-evaluate after the pass: a newly joined Connect or a push
            // disconnect must select the fast cadence immediately.
            tokio::select! {
                _ = tokio::time::sleep_until(self.poll_deadline(started.into_std(), Instant::now()).into()) => {}
                _ = stopping.changed() => {}
            }
        }
    }

    /// Waits until every agent's line of work has stopped.
    pub(crate) async fn deliveries_stopped(&self) -> bool {
        loop {
            {
                let state = self
                    .delivery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.lines.is_empty() {
                    return !state.pump_failed;
                }
            }
            #[cfg(test)]
            drain_probe::observed_pending(&self.store.path());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn poll_interval(&self) -> Duration {
        if !self.connect.lock().unwrap().sessions.is_empty() {
            return self.config.delivery_timing.fast_poll;
        }
        // Only a present registration has a push channel; an absent one's
        // missing channel must not keep the fast poll going.
        let names: Vec<String> = self.store.read(|s| {
            s.registrations
                .iter()
                .filter(|r| r.missing_since.is_none())
                .map(|r| r.name.clone())
                .collect()
        });
        let status = self.status();
        let live = names
            .iter()
            .all(|name| status.push.get(name) == Some(&PushState::Live));
        let timing = self.config.delivery_timing;
        if !names.is_empty() && live {
            // Queue safety reads can be sparse while REST presence still
            // needs its own deadline (node heartbeats do not refresh it).
            timing.safety_poll.min(timing.heartbeat)
        } else {
            timing.fast_poll
        }
    }

    async fn settle_refused_delivery(
        &self,
        registration: &Registration,
        token: &Secret,
        id: &str,
    ) -> bool {
        let workspace = self.relaycast_registration_scope(registration, token);
        let reason = self.store.read(|s| {
            s.pending_refusal_settlements
                .as_deref()
                .unwrap_or_default()
                .iter()
                .find(|p| p.delivery_id == id)
                .and_then(|p| p.reason.as_deref())
                .map(|reason| format!("refused by the session: {reason}"))
                .unwrap_or_else(|| "refused by the session, not resent".into())
        });
        if self
            .relaycast_fail(
                &workspace,
                &registration.base_url,
                token,
                id,
                &reason,
                false,
            )
            .await
        {
            let _ = self.store.update(|s| s.settle_refusal(id));
            true
        } else {
            false
        }
    }

    async fn retry_terminal_settlements(&self) {
        self.retry_refused_settlements().await;
        self.retry_native_settlements().await;
    }

    #[cfg(test)]
    pub(crate) async fn handle_native_fixture(
        self: &Arc<Self>,
        delivery: &Delivery,
        registration: &Registration,
    ) {
        self.handle(delivery, registration, true).await;
        self.retry_native_settlements().await;
    }

    /// Retry terminal refusals even for absent/archived registrations. Never
    /// read their queue or make them present merely to settle a refusal.
    async fn retry_refused_settlements(&self) {
        let pending = self
            .store
            .read(|s| s.pending_refusal_settlements.clone().unwrap_or_default());
        for pending in pending {
            if self.stopping() {
                break;
            }
            let registration = self
                .store
                .read(|s| s.credential_for_agent_id(&pending.agent_id))
                .or_else(|| {
                    self.retiring
                        .lock()
                        .unwrap()
                        .values()
                        .find(|(r, _)| r.agent_id == pending.agent_id)
                        .cloned()
                });
            let Some((registration, token)) = registration else {
                // Explicit removal/rename may discard the final credential
                // after a late refusal. Retire unresolvable work, keep history.
                let _ = self
                    .store
                    .update(|s| s.settle_refusal(&pending.delivery_id));
                continue;
            };
            let lock = self.agent_locks.get(&registration.name);
            let _delivering = lock.lock().await;
            if self.store.read(|s| {
                s.pending_refusal_settlements
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|p| p == &pending)
            }) && self.store.flush().is_ok()
            {
                self.settle_refused_delivery(&registration, &token, &pending.delivery_id)
                    .await;
            }
        }
    }

    /// Fixture setup only: make the existing periodic scheduler eligible
    /// after setup reads. Does not request a drain or change production time.
    #[cfg(test)]
    pub(crate) fn make_queue_due_for_lifecycle_fixture(&self, name: &str) {
        self.delivery.lock().unwrap().last_queue_poll.remove(name);
    }

    /// One pass: auto-activation when its inputs changed, failed removals,
    /// the presence heartbeat, and every agent queue whose own safety-net
    /// interval is due.
    pub async fn poll_once(self: &Arc<Core>) {
        self.reconcile_sessions_if_due().await;
        self.retry_pending_cleanups().await;
        self.retry_gate_cleanups().await;
        self.renew_due_gate_registrations();
        let clean_integrations = {
            let mut state = self.delivery.lock().unwrap();
            let due = state
                .last_integration_cleanup
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(60));
            if due {
                state.last_integration_cleanup = Some(Instant::now());
            }
            due
        };
        if clean_integrations {
            let core = self.clone();
            tokio::spawn(async move { core.retry_unfinished_integrations().await });
        }
        let present = self.present_registrations();
        let names: HashSet<&str> = present
            .iter()
            .map(|(registration, _, _)| registration.name.as_str())
            .collect();
        self.delivery
            .lock()
            .unwrap()
            .last_heartbeat
            .retain(|name, _| names.contains(name.as_str()));
        self.poll_registration_queues(&present);
        let mut heartbeats: BoxFuture<'_, ()> =
            Box::pin(self.poll_registration_heartbeats(present.clone()));
        let mut refusals: BoxFuture<'_, ()> = Box::pin(self.retry_terminal_settlements());
        let mut refusals_finished = false;
        let cadence = self.config.delivery_timing.fast_poll;
        let mut polls = tokio::time::interval_at(tokio::time::Instant::now() + cadence, cadence);
        polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // A large or slow heartbeat cohort must not stretch delivery polls
        // from their own cadence to the cohort's total duration.
        let mut heartbeat_finished = false;
        let mut connect_polling = true;
        let mut connect_poll: BoxFuture<'_, ()> = Box::pin(self.poll_connects());
        loop {
            tokio::select! {
                _ = &mut heartbeats, if !heartbeat_finished => {
                    heartbeat_finished = true;
                    if !connect_polling && refusals_finished {
                        break;
                    }
                },
                _ = &mut connect_poll, if connect_polling => {
                    connect_polling = false;
                    if heartbeat_finished && refusals_finished {
                        break;
                    }
                },
                _ = &mut refusals, if !refusals_finished => {
                    refusals_finished = true;
                    if heartbeat_finished && !connect_polling { break; }
                },
                _ = polls.tick() => {
                    let present = self.present_registrations();
                    self.poll_registration_queues(&present);
                    // A held Connect read can outlive a full heartbeat
                    // interval. Keep due presence and refusal work moving,
                    // refreshing registrations after archives/removals.
                    if heartbeat_finished {
                        heartbeats = Box::pin(self.poll_registration_heartbeats(present));
                        heartbeat_finished = false;
                    }
                    if refusals_finished {
                        refusals = Box::pin(self.retry_terminal_settlements());
                        refusals_finished = false;
                    }
                    // Keep one Connect pass in flight without suspending
                    // heartbeats or agent queues on a slow inbox. Retain
                    // its per-Connect lock, and finish any settlement pass
                    // before leaving rather than canceling it midway.
                    if !connect_polling && !(heartbeat_finished && refusals_finished) {
                        connect_poll = Box::pin(self.poll_connects());
                        connect_polling = true;
                    }
                },
            }
        }
    }

    fn present_registrations(&self) -> Vec<(Registration, Secret, WorkspaceScope)> {
        // A registration whose session has ended keeps its name and queued
        // messages, but is neither heartbeated nor read until it runs again.
        // An alias is heartbeated and read as an agent of its own.
        let present: Vec<(Registration, Secret)> = self.store.read(|s| {
            s.credentials()
                .into_iter()
                .filter(|(registration, _)| registration.missing_since.is_none())
                .collect()
        });
        present
            .into_iter()
            .map(|(registration, token)| {
                let workspace = self.relaycast_registration_scope(&registration, &token);
                (registration, token, workspace)
            })
            .collect()
    }

    async fn poll_registration_heartbeats(
        &self,
        present: Vec<(Registration, Secret, WorkspaceScope)>,
    ) {
        // One heartbeat at a time per workspace leaves admission capacity
        // for other writers. Observe each response before admitting the next
        // agent, and pace the cohort instead of sending a startup burst.
        // Independent workspaces can progress while another is slow; queue
        // reads above are already running and do not wait for this cohort.
        let status = self.status();
        let mut workspaces: BTreeMap<String, Vec<_>> = BTreeMap::new();
        let now = self.store.read(Store::current_names);
        for agent in present.into_iter().filter(|a| now.contains(&a.0.name)) {
            workspaces
                .entry(agent.2.key().to_owned())
                .or_default()
                .push(agent);
        }
        let status = &status;
        stream::iter(workspaces.into_values().map(|agents| async move {
            let lock = self
                .agent_locks
                .get(&format!("heartbeats:{}", agents[0].2.key()));
            let _heartbeating = lock.lock().await;
            let mut attempted = false;
            for (registration, token, workspace) in agents {
                let interval = heartbeat_interval(
                    &registration.base_url,
                    status.push.get(&registration.name),
                    self.config.delivery_timing,
                );
                if !is_due(
                    &self.delivery.lock().unwrap().last_heartbeat,
                    &registration.name,
                    interval,
                    Instant::now(),
                ) {
                    continue;
                }
                if attempted {
                    tokio::time::sleep(HEARTBEAT_SPACING).await;
                }
                let allowed = self.relaycast_write_allowed(&workspace);
                if !claim_due(
                    &mut self.delivery.lock().unwrap().last_heartbeat,
                    &registration.name,
                    interval,
                    allowed,
                    Instant::now(),
                ) {
                    // Every remaining agent in this group shares the same
                    // gate. Leave them due instead of waiting between skips.
                    if !allowed {
                        break;
                    }
                    continue;
                }
                attempted = true;
                let result = client::heartbeat(&registration.base_url, &token).await;
                self.observe_relaycast_write_result(&workspace, &result);
            }
        }))
        .buffer_unordered(HEARTBEAT_WORKSPACES)
        .collect::<Vec<_>>()
        .await;
    }

    fn poll_registration_queues(&self, present: &[(Registration, Secret, WorkspaceScope)]) {
        // An absent registration's queue is not read: a read with its token
        // would show the agent active on every device, and its messages
        // wait on Relaycast for the session to run again.
        let names: HashSet<&str> = present
            .iter()
            .map(|(registration, _, _)| registration.name.as_str())
            .collect();
        let status = self.status();
        let due: Vec<String> = {
            let now = Instant::now();
            let timing = self.config.delivery_timing;
            let mut state = self.delivery.lock().unwrap();
            state
                .last_queue_poll
                .retain(|name, _| names.contains(name.as_str()));
            state
                .empty_queue_reads
                .retain(|name, _| names.contains(name.as_str()));
            present
                .iter()
                .filter_map(|(registration, _, _workspace)| {
                    let interval = queue_poll_interval(
                        status.push.get(&registration.name),
                        timing,
                        state
                            .empty_queue_reads
                            .get(&registration.name)
                            .copied()
                            .unwrap_or(0),
                    );
                    // `drain` owns the gate permit immediately before its
                    // HTTP call. If it loses the workspace's single-flight
                    // race, it removes this timestamp so the poll stays due.
                    claim_due(
                        &mut state.last_queue_poll,
                        &registration.name,
                        interval,
                        true,
                        now,
                    )
                    .then(|| registration.name.clone())
                })
                .collect()
        };
        for name in due {
            self.request_drain(&name);
        }
    }

    /// Sends automatic final answers until shutdown. A pass in progress
    /// finishes first. Owned pre-HTTP work can resume after settlement;
    /// a possibly dispatched automatic answer is never blindly replayed.
    pub async fn reply_loop(self: Arc<Core>) {
        let mut stopping = self.shutdown_requested();
        while !*stopping.borrow() {
            self.check_replies().await;
            self.check_inboxes().await;
            tokio::select! {
                _ = tokio::time::sleep(self.config.delivery_timing.replies) => {}
                _ = stopping.changed() => {}
            }
        }
    }

    /// One pass over unsent automatic answers.
    pub async fn check_replies(self: &Arc<Core>) {
        // Adopt independent writers once before selecting phases. Preserve
        // local unsaved/volatile facts through the normal merged-store path.
        if self.store.update_current(|_| ()).is_err() {
            return;
        }
        // Cleanup is driven by process-local memos, independently of retained
        // reply history. An orphan memo can settle/remove only its exact work;
        // it never authorizes extraction or another POST.
        let releases = self.store.read(|s| s.automatic_reply_releases.0.clone());
        let releasing: std::collections::HashSet<_> = releases
            .iter()
            .map(|m| (m.attempt.agent_id.as_str(), m.attempt.message_id.as_str()))
            .collect();
        for memo in &releases {
            let reply = Reply {
                agent_id: memo.attempt.agent_id.clone(),
                message_id: memo.attempt.message_id.clone(),
                destination: memo.attempt.destination.clone(),
                claimed: Some(true),
                sender_name: None,
                sender_address: None,
                channel_id: None,
                routing_version: Some(1),
            };
            if let Some(_guard) = self.automatic_reply_lock(&reply) {
                self.cleanup_automatic_release(&reply);
            }
        }
        let pending: Vec<(Reply, bool, bool)> = self.store.read(|s| {
            let channels: std::collections::HashSet<_> = s
                .registrations
                .iter()
                .filter_map(|r| {
                    r.integration_channel_id
                        .as_deref()
                        .filter(|channel| !channel.is_empty())
                        .map(|c| (r.agent_id.as_str(), c))
                })
                .collect();
            let integration_parents: std::collections::HashSet<_> = s
                .replies
                .iter()
                .flatten()
                .filter(|r| {
                    r.channel_id
                        .as_deref()
                        .is_some_and(|c| channels.contains(&(r.agent_id.as_str(), c)))
                })
                .map(|r| (r.agent_id.as_str(), r.message_id.as_str()))
                .chain(
                    s.reply_channel_evidence
                        .iter()
                        .flatten()
                        .filter(|e| {
                            channels.contains(&(e.agent_id.as_str(), e.channel_id.as_str()))
                        })
                        .map(|e| (e.agent_id.as_str(), e.message_id.as_str())),
                )
                .collect();
            // Index once: possibly-sent retained attempts never grant an
            // automatic send right, even when many claimed rows are owed.
            let attempts: std::collections::HashSet<_> = s
                .automatic_reply_attempts
                .iter()
                .flatten()
                .map(|a| (a.agent_id.as_str(), a.message_id.as_str()))
                .collect();
            let known_unsent: std::collections::HashSet<_> = s
                .automatic_reply_attempts
                .iter()
                .flatten()
                .filter(|attempt| !attempt.may_have_sent)
                .map(|attempt| (attempt.agent_id.as_str(), attempt.message_id.as_str()))
                .collect();
            s.replies
                .iter()
                .flatten()
                .filter(|r| {
                    !releasing.contains(&(r.agent_id.as_str(), r.message_id.as_str()))
                        && (r.claimed != Some(true)
                            || known_unsent.contains(&(r.agent_id.as_str(), r.message_id.as_str())))
                })
                .map(|reply| {
                    (
                        reply.clone(),
                        attempts.contains(&(reply.agent_id.as_str(), reply.message_id.as_str())),
                        integration_parents
                            .contains(&(reply.agent_id.as_str(), reply.message_id.as_str())),
                    )
                })
                .collect()
        });
        for (reply, had_attempt, integration_parent) in pending {
            self.check_reply(&reply, had_attempt, integration_parent)
                .await;
        }
        let _ = self.store.update(|store| store.prune_replies());
    }

    // Tests inject only a previously captured scheduling hint. All actual
    // current Store/registration/route/claim checks remain in check_reply.
    #[cfg(test)]
    pub(crate) async fn check_reply_with_captured_hint_for_test(
        self: &Arc<Core>,
        reply: &Reply,
        had_attempt: bool,
        integration_parent: bool,
    ) {
        self.check_reply(reply, had_attempt, integration_parent)
            .await;
    }

    async fn check_reply(
        self: &Arc<Core>,
        reply: &Reply,
        had_attempt: bool,
        integration_parent: bool,
    ) {
        let Some(_automatic_guard) = self.automatic_reply_lock(reply) else {
            return;
        };

        if self.cleanup_automatic_release(reply)
            || (had_attempt && self.retire_obsolete_automatic(reply))
        {
            return;
        }

        let owner = self.store.read(|s| {
            let name = &s
                .registrations
                .iter()
                .find(|r| r.agent_id == reply.agent_id)?
                .name;
            // A launched agent's view carries its relaygate registration.
            let raw = s
                .registrations
                .iter()
                .find(|r| r.agent_id == reply.agent_id)?;
            let (registration, captured_sender) =
                automatic::sender_scope(s, &reply.agent_id, &raw.target)?;
            let (_, token) = s.credential_named(name)?;
            // Capture actual sender/invocation with the credentials, never
            // relabel a stale token using a newer registration at reservation.
            let token = registration.sender_token(token);
            Some((registration, token, captured_sender))
        });
        let Some((registration, token, captured_sender)) = owner else {
            return;
        };
        if integration_parent {
            // Non-routable facts may veto the primary row. They never become
            // cleanup/dispatch work. Only an actual integration routing row
            // may use the existing exact-row retirement boundary.
            if reply.targets_integration(&registration) {
                let _ = automatic::discard_integration_reply(
                    &self.store,
                    reply,
                    &registration,
                    &captured_sender,
                );
            }
            return;
        }
        let changing = || {
            self.target_locks
                .get(&registration.target.key())
                .try_lock()
                .is_err()
        };
        if !registration.final_answers_on() || changing() {
            return;
        }
        let answer = match self.pending_automatic_text(reply) {
            Some(text) => Some(text),
            None => {
                let injector = self.plugins.injector.clone();
                let registered = registration.clone();
                let reference = reply.message_ref();
                tokio::task::spawn_blocking(move || {
                    injector.final_answer_registered(&registered, &reference)
                })
                .await
                .ok()
                .flatten()
            }
        };
        let Some(answer) = answer else {
            return;
        };
        if changing()
            || !self
                .requester_still_named(reply, &registration, &captured_sender.identity())
                .await
        {
            return;
        }
        // A gate agent's token is read again under its renewal lock, held
        // through the send: a renewal revokes the token it replaces, and
        // a send with that one would be recorded as in doubt and never
        // retried. A workspace-key agent's token never changes this way.
        // A renamed one sends as its alias, which renews under its own name.
        let sender = registration.display_name();
        let _renewals = match &registration.gate {
            Some(_) => {
                #[cfg(test)]
                requester_wait_probe::observe(&self.store.path());
                Some(self.gate_locks.get(sender).lock_owned().await)
            }
            None => None,
        };
        let token = match &registration.gate {
            // Read again after the lock wait, and only while `sender` is
            // still the session's current name: a rename meanwhile leaves
            // the answer unclaimed, for a later pass to send under the new
            // name.
            Some(_) => {
                let current = self.store.read(|s| {
                    let owner = s
                        .registrations
                        .iter()
                        .find(|r| r.agent_id == reply.agent_id)?;
                    if owner.display_name() != sender {
                        return None;
                    }
                    let (holder, token) = s.credential_named(sender)?;
                    (holder.target == owner.target).then_some(token)
                });
                let Some(current) = current else {
                    return;
                };
                current
            }
            None => token,
        };
        // A name can change owners while this request waits for renewal.
        // Recheck under the acquired lock before reserving the frozen answer.
        // This lookup does not renew or take the sender's Gate lock itself.
        if registration.gate.is_some()
            && !self
                .requester_still_named(reply, &registration, &captured_sender.identity())
                .await
        {
            return;
        }
        let attempt =
            match self.reserve_automatic_reply(reply, &registration, &answer, &captured_sender) {
                Ok(Some(attempt)) => attempt,
                Ok(None) => return,
                Err(_) => {
                    self.hub.activity(
                        Level::Error,
                        format!(
                            "Could not save a reply claim for @{}; no reply sent.",
                            registration.name
                        ),
                    );
                    return;
                }
            };
        if !self.admit_automatic_reply(&attempt, &registration) {
            self.retire_obsolete_automatic(reply);
            return;
        }
        let key = attempt.request_key.clone();
        let base = &attempt.base_url;
        let answer = &attempt.text;
        let (endpoint, parent) = match &attempt.destination {
            // Endpoint is ignored for an explicit thread parent.
            Destination::Thread(parent) => {
                (Endpoint::Name(String::new()), Some(parent.value.as_str()))
            }
            Destination::Dm(name) => (Endpoint::Name(name.value.clone()), None),
            Destination::Address(address) => (Endpoint::Address(address.value.clone()), None),
        };
        // ONE HTTP attempt for the already frozen automatic answer. A keyed
        // SDK retry could hide an accepted503 behind a final401 and wrongly
        // requeue this answer for extraction. Uncertain first results retain
        // the existing terminal/no-replay contract; only a first exact401 may
        // use the existing current-process refused-bearer cleanup.
        let sent = client::send_ordinary_once(
            base,
            &token,
            &endpoint,
            parent,
            &answer,
            &[],
            None,
            Some(key),
            false,
        )
        .await;
        // This exact FIRST HTTP attempt refused the Gate bearer. No hidden
        // earlier retry can have accepted it, so existing requeue is safe.
        if registration.gate.is_some() {
            if let Err(error) = &sent {
                if crate::relay::sdk_gaps::is_gate_unauthenticated(error) {
                    self.finish_automatic_reply(&attempt, true);
                    return;
                }
            }
        }
        self.finish_automatic_reply(&attempt, false);
        let (outcome, detail, preview) = match sent {
            Ok(_) => (
                DeliveryOutcome::Answered,
                Some("Final answer sent".to_string()),
                answer.chars().take(140).collect(),
            ),
            Err(_) => (
                DeliveryOutcome::InDoubt,
                Some("Reply may have arrived; not resent.".to_string()),
                format!("Reply ref {}", reply.message_ref()),
            ),
        };
        self.record_activity(DeliveryActivity {
            at_ms: now_ms(),
            agent: registration.name.clone(),
            sender: None,
            preview,
            outcome,
            detail,
            settlement: None,
        });
    }
}

/// Why a protected operation's answer claim stops its send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetClaimError {
    /// An unfinished automatic attempt still owns the answer.
    Reserved,
    /// The claim could not be saved (or settled durably).
    NotSaved,
    /// Another producer already claimed (gave) that answer.
    Taken,
    /// The fixed answer is no longer remembered: outcome only.
    Gone,
}

/// Tests only: make one core's (by store path) reply-claim saves fail.
#[cfg(test)]
pub(crate) mod claim_save_failures {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static ARMED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(crate) fn arm(store: &Path, on: bool) {
        let mut armed = ARMED.lock().unwrap();
        armed.retain(|p| p != store);
        if on {
            armed.push(store.to_path_buf());
        }
    }

    pub(super) fn armed(store: &Path) -> bool {
        ARMED.lock().unwrap().iter().any(|p| p == store)
    }

    static PROTECTED_HITS: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());
    pub(super) fn protected_hit(store: &Path) {
        let mut hits = PROTECTED_HITS.lock().unwrap();
        if let Some((_, count)) = hits.iter_mut().find(|(path, _)| path == store) {
            *count += 1;
        } else {
            hits.push((store.to_path_buf(), 1));
        }
    }
    pub(crate) fn protected_hits(store: &Path) -> usize {
        PROTECTED_HITS
            .lock()
            .unwrap()
            .iter()
            .find(|(path, _)| path == store)
            .map_or(0, |(_, n)| *n)
    }

    /// The claim is saved, but settling it durably fails.
    static SETTLE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(crate) fn arm_settle(store: &Path, on: bool) {
        let mut armed = SETTLE.lock().unwrap();
        armed.retain(|p| p != store);
        if on {
            armed.push(store.to_path_buf());
        }
    }

    pub(super) fn settle_armed(store: &Path) -> bool {
        SETTLE.lock().unwrap().iter().any(|p| p == store)
    }

    static ROLLBACK: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    pub(crate) fn arm_rollback(store: &Path, on: bool) {
        let mut armed = ROLLBACK.lock().unwrap();
        armed.retain(|p| p != store);
        if on {
            armed.push(store.to_path_buf());
        }
    }
    pub(super) fn rollback_armed(store: &Path) -> bool {
        ROLLBACK.lock().unwrap().iter().any(|p| p == store)
    }
}
