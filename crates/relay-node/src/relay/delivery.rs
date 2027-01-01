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
mod cadence;
mod channel;
pub mod channel_text;
mod claude_consent;
pub mod final_answer;
mod handle;
mod inbox_watch;
mod integration_routing;
mod native_settlement;
mod outcome;
mod person_alert;
pub mod policy;
mod queue;
mod recheck;
mod replies;
mod reply_routes;
mod scheduler;
pub(crate) mod session_text;
mod stuck;
mod timing;
pub use timing::DeliveryTiming;

use crate::relay::backoff::WorkspaceScope;
use crate::relay::daemon::Core;
use crate::relay::inject::InjectOutcome;
use crate::relay::state::Level;
use crate::relay::store::{Registration, Store};
use crate::relay::workspace::Secret;
use policy::Delivery;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many delivery outcomes `activity.list` keeps.
const ACTIVITY_KEPT: usize = 50;
const HEARTBEAT_SPACING: Duration = Duration::from_millis(100);
const HEARTBEAT_WORKSPACES: usize = 4;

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
    /// The settlement an injection outcome proves, if any. A spawned
    /// harness's busy wait (`turn_wait_taken` false) took nothing, so it
    /// proves none: the message is not with the session's queue.
    pub fn of(outcome: &InjectOutcome) -> Option<DeliverySettlement> {
        match outcome {
            InjectOutcome::Delivered => Some(DeliverySettlement::Visible),
            InjectOutcome::Accepted(_) => Some(DeliverySettlement::HandedOff),
            InjectOutcome::WaitingForTurn(reason) if turn_wait_taken(reason) => {
                Some(DeliverySettlement::WaitingForTurn)
            }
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
    /// Handed over (`Accepted`, a `WaitingForTurn` the provider took, or a
    /// history the session already holds): the provider orders it from here,
    /// so it is never held behind an earlier message.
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

impl Core {
    /// A peer inbox handoff that the provider already accepted must stay on
    /// that route when a retry checks for its final turn. Native input is
    /// selected separately and durably before it can be handed over.
    pub(crate) fn peer_handoff_selected(&self, delivery: &Delivery) -> bool {
        self.delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retries
            .get(&delivery.id)
            .is_some_and(|retry| retry.handed_over)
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

/// Whether a `WaitingForTurn` reason means the provider holds the message.
/// A spawned harness also answers `WaitingForTurn` for a busy thread or
/// session it wrote nothing to (`inject::SPAWNED_*`): that message is still
/// out of the session, so it holds later direct messages back as `Waiting`
/// does. Otherwise, when the turn ended, whichever retry came due first took
/// the next turn, and a direct message could land behind ones sent minutes
/// after it.
fn turn_wait_taken(reason: &str) -> bool {
    use crate::relay::inject::{
        SPAWNED_CLAUDE_BUSY, SPAWNED_CLAUDE_REQUEST_OPEN, SPAWNED_CODEX_BUSY,
    };
    !matches!(
        reason,
        SPAWNED_CODEX_BUSY | SPAWNED_CLAUDE_BUSY | SPAWNED_CLAUDE_REQUEST_OPEN
    )
}

#[derive(Default)]
struct Line {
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

/// Lock attempt observed by retry-ordering regressions.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryCheckpoint {
    AcceptanceAgent,
    AcceptanceWorkspace,
    RefusalAgent,
    RefusalWorkspace,
}

/// The delivery runtime's memory. Nothing here needs to survive a
/// restart: what must is in the store.
#[derive(Default)]
pub struct DeliveryState {
    pub(crate) devin_offers: crate::relay::devin::pending::Offers,
    pub(crate) codex_mobile: crate::relay::codex_mobile::Manager,
    pub(crate) native_continuation_capabilities: crate::relay::native_continuation::Capabilities,
    lines: HashMap<String, Line>,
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
    /// When the platform verdict behind a delivery's owner delegate line
    /// expires, by delivery id (`Core::owner_delegate_current`).
    pub(crate) owner_delegate_expiry: HashMap<String, i64>,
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
    #[cfg(test)]
    pub(crate) retry_checkpoint:
        Option<(String, RetryCheckpoint, std::sync::Arc<tokio::sync::Notify>)>,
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
    use super::cadence::{claim_due, queue_poll_interval};
    use super::*;

    use crate::relay::daemon::Config;
    use crate::relay::paths::CorePaths;
    use crate::relay::push::PushState;
    use crate::relay::push::PushTiming;
    use crate::relay::store::{SessionKind, Target};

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

#[cfg(test)]
impl Core {
    pub(crate) fn reached_retry_checkpoint(&self, id: &str, stage: RetryCheckpoint) {
        let notify = {
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .retry_checkpoint
                .as_ref()
                .is_some_and(|(target, expected, _)| target == id && *expected == stage)
            {
                state.retry_checkpoint.take().map(|(_, _, notify)| notify)
            } else {
                None
            }
        };
        if let Some(notify) = notify {
            notify.notify_one();
        }
    }

    pub(crate) async fn handle_native_fixture(
        self: &Arc<Self>,
        delivery: &Delivery,
        registration: &Registration,
    ) {
        self.handle(delivery, registration, true).await;
        self.retry_native_settlements().await;
    }

    pub(crate) async fn drain_native_fixture(self: &Arc<Self>, registration: &Registration) {
        self.drain(&registration.name).await;
    }
}

#[cfg(test)]
mod settlement_tests {
    use super::DeliverySettlement;
    use crate::relay::inject::{
        InjectOutcome, SPAWNED_CLAUDE_BUSY, SPAWNED_CLAUDE_REQUEST_OPEN, SPAWNED_CODEX_BUSY,
    };

    // A spawned harness's busy wait wrote nothing: activity must not say the
    // session's queue holds the message, as a provider's own queue wait does.
    #[test]
    fn a_busy_spawned_wait_proves_no_settlement_but_a_queued_turn_does() {
        for busy in [
            SPAWNED_CODEX_BUSY,
            SPAWNED_CLAUDE_BUSY,
            SPAWNED_CLAUDE_REQUEST_OPEN,
        ] {
            assert_eq!(
                DeliverySettlement::of(&InjectOutcome::WaitingForTurn(busy.into())),
                None,
                "{busy}"
            );
        }
        assert_eq!(
            DeliverySettlement::of(&InjectOutcome::WaitingForTurn(
                "Waiting — queued behind the session's active turn".into()
            )),
            Some(DeliverySettlement::WaitingForTurn)
        );
    }
}
