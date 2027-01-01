//! Relaycast push for registered agents: each agent's own direct node socket,
//! the only realtime route to an agent.
//!
//! ```text
//! POST /v1/agent/node-token (agent token)       ─▶ node id, name, token
//! wss://…/v1/node/ws?token=…  → node.register   ─▶ reply "register-…": live
//!                             ← deliver          ─▶ wake with the frame
//!                             → node.heartbeat every 15 s
//!                             ← correlated presence reply ─▶ replace REST heartbeat
//! ```
//!
//! A channel never acknowledges on the socket: the delivery runtime acks over
//! HTTP once the message is in the session. Whenever a socket goes live or
//! ends, the channel wakes a queue read, since something may have been pushed
//! while it was down. It reconnects with jittered backoff capped at 300 s
//! until stopped, with the node token it minted first (`tokens`): a new one
//! only once Relaycast refuses it, at the upgrade (401, 403) or in a
//! `node_token_invalid` register refusal. The backoff starts over only once a
//! socket held up ([`Liveness`]), so a gateway that accepts sockets and
//! drops them again is not answered with a reconnect every second or two.
//! A gateway that refuses the upgrade with 429 or 503, or closes the socket
//! with 1013 (try again later) or 1008, pauses the whole workspace's writes
//! in the shared [`RelaycastBackoff`], every channel's reconnect included,
//! for its `Retry-After` (or the close's `retry_after`) or else the
//! transient schedule, at most 300 s, never cutting short a longer pause
//! another socket started.
//!
//! `node.register` names this install's provider instance
//! (`<machine id>-<install id>`), so installs sharing one person identity
//! are told apart. A channel is live, and wakes a queue read, only once
//! `node.register` is accepted; one with no reply in 15 s is closed and
//! retried on the normal backoff. A refused one (`ok: false`) is held open
//! by Relaycast for about 30 s and then closed: 4009 when another install's
//! instance holds the node (`provider_instance_conflict`), 4001 otherwise.
//! Neither wakes a queue read. A conflict waits 30-60 s, or the refusal's
//! `retry_after` (capped at 300 s; the reply's, else the close's), or its
//! backoff if longer, counted from the refusal; the socket is left for Relaycast to close until then. Any
//! other refusal waits up to 60 s for Relaycast's close, then takes the
//! normal backoff, as a 4000 supersede does.

mod channel;
mod state;
mod tokens;

use crate::relay::backoff::{BackoffNotice, RelaycastBackoff, WorkspaceScope};
use crate::relay::sdk_gaps::NODE_HEARTBEAT_SECONDS;
use crate::relay::workspace::Secret;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

/// One agent the push manager keeps a socket open for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushTarget {
    pub agent: String,
    pub base_url: String,
    pub token: Secret,
    pub workspace: WorkspaceScope,
    /// The registration's persisted machine address (`<prefix>-<agent id>`);
    /// derived from `machine_prefix` and the node id when absent.
    pub machine_address: Option<String>,
}

impl PushTarget {
    /// Whether `other` is served by the same socket: everything but the
    /// workspace's display label, which changes as the workspace is
    /// verified and must not reconnect every channel.
    fn same_channel(&self, other: &PushTarget) -> bool {
        self.agent == other.agent
            && self.base_url == other.base_url
            && self.token == other.token
            && self.machine_address == other.machine_address
            && self.workspace.same_credentials(&other.workspace)
    }
}

/// A channel's connection state, as the status snapshot reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "connecting"))]
pub enum PushState {
    Connecting,
    Live,
    Waiting { retry_in_ms: u64 },
}

/// What a channel tells its owner.
#[derive(Clone, Debug, PartialEq)]
pub enum PushSignal {
    State {
        agent: String,
        state: PushState,
    },
    /// The channel stopped for good.
    Stopped {
        agent: String,
    },
    /// `Some(frame)`: a pushed `deliver` frame. `None`: read the queue.
    Wake {
        agent: String,
        frame: Option<Value>,
    },
    /// Server-confirmed presence, credited at send time, for this credential.
    Presence {
        target: PushTarget,
        sent_at: Instant,
    },
    /// A shared workspace gate entered a user-visible plan pause.
    Backoff {
        workspace: WorkspaceScope,
        notice: BackoffNotice,
    },
}

/// Timing, fixed in production and shortened in tests.
#[derive(Clone, Copy, Debug)]
pub struct PushTiming {
    pub heartbeat: Duration,
    /// Backoff unit: reconnect `n` waits `min(300, 2^min(n, 8))` units,
    /// jittered.
    pub backoff_unit: Duration,
    pub jitter: fn() -> f64,
    /// The least time between two node-token mints.
    pub mint_gap: Duration,
}

impl Default for PushTiming {
    fn default() -> PushTiming {
        PushTiming {
            heartbeat: Duration::from_secs(NODE_HEARTBEAT_SECONDS),
            backoff_unit: Duration::from_secs(1),
            jitter: random_jitter,
            mint_gap: Duration::from_millis(250),
        }
    }
}

/// Uniform in `[0.5, 1.0]`.
pub fn random_jitter() -> f64 {
    let mut bytes = [0u8; 4];
    if getrandom::getrandom(&mut bytes).is_err() {
        return 1.0;
    }
    0.5 + 0.5 * (u32::from_le_bytes(bytes) as f64 / u32::MAX as f64)
}

/// The wait before reconnect attempt `attempt` (1-based), in backoff units.
pub fn backoff(attempt: u32, jitter: f64) -> f64 {
    let exponent = attempt.min(5) as i32;
    30f64.min(2f64.powi(exponent)) * jitter
}

/// The wait before a node socket's reconnect `attempt` (1-based), in
/// backoff units: 1-2 s at first, up to 300 s while sockets keep failing.
pub fn reconnect_backoff(attempt: u32, jitter: f64) -> f64 {
    let exponent = attempt.min(8) as i32;
    300f64.min(2f64.powi(exponent)) * jitter
}

/// A shared write-gate wait, stretched to between one and two times its
/// length by `jitter` (uniform in `[0.5, 1.0]`).
pub fn busy_spread(delay: Duration, jitter: f64) -> Duration {
    delay.mul_f64(3.0 - 2.0 * jitter.clamp(0.5, 1.0))
}

pub(crate) type HostedMint = Arc<
    dyn Fn() -> BoxFuture<'static, relaycast::Result<relaycast::types::DirectNodeToken>>
        + Send
        + Sync,
>;

/// Everything a channel needs besides its target.
#[derive(Clone)]
pub struct PushContext {
    pub version: String,
    pub machine_prefix: String,
    pub timing: PushTiming,
    pub signals: mpsc::UnboundedSender<PushSignal>,
    pub backoff: Arc<RelaycastBackoff>,
    /// Node tokens held across reconnects.
    pub tokens: Arc<tokens::NodeTokens>,
    /// This install's id, persisted by the core; with the machine id it
    /// names the node's provider instance.
    pub install_id: String,
}

impl PushContext {
    /// A context holding no node token yet.
    pub fn new(
        version: String,
        machine_prefix: String,
        timing: PushTiming,
        signals: mpsc::UnboundedSender<PushSignal>,
        backoff: Arc<RelaycastBackoff>,
    ) -> PushContext {
        PushContext {
            version,
            machine_prefix,
            timing,
            signals,
            backoff,
            tokens: Arc::default(),
            install_id: crate::relay::store::random_uuid(),
        }
    }

    /// The context with the install id the core persisted.
    pub fn with_install_id(self, install_id: String) -> PushContext {
        PushContext { install_id, ..self }
    }
}

/// One agent's socket loop.
pub struct PushChannel {
    target: PushTarget,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl PushChannel {
    pub fn spawn(target: PushTarget, context: PushContext) -> PushChannel {
        Self::spawn_inner(target, context, None)
    }

    /// Hosted Muse lets Cloud mint the node token while keeping the connector's
    /// agent credential on the server.
    #[cfg(target_os = "linux")]
    pub(crate) fn spawn_with_hosted_mint(
        target: PushTarget,
        context: PushContext,
        mint: HostedMint,
    ) -> PushChannel {
        Self::spawn_inner(target, context, Some(mint))
    }

    fn spawn_inner(
        target: PushTarget,
        context: PushContext,
        mint: Option<HostedMint>,
    ) -> PushChannel {
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(channel::run(target.clone(), context, mint, stopped));
        PushChannel { target, stop, task }
    }

    pub fn target(&self) -> &PushTarget {
        &self.target
    }

    /// Closes the socket (going away) and waits for the loop to end; a
    /// wedged peer delays this by at most the close grace.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        let _ = self.task.await;
    }
}

/// Keeps exactly one channel per target agent.
pub struct PushManager {
    context: PushContext,
    channels: BTreeMap<String, PushChannel>,
}

impl PushManager {
    pub fn new(context: PushContext) -> PushManager {
        PushManager {
            context,
            channels: BTreeMap::new(),
        }
    }

    /// Stops channels whose agent left or whose target changed, and starts
    /// one for every new target. A new label alone keeps the channel.
    pub async fn sync(&mut self, targets: Vec<PushTarget>) {
        let wanted: BTreeMap<String, PushTarget> = targets
            .into_iter()
            .map(|target| (target.agent.clone(), target))
            .collect();
        self.context
            .tokens
            .retain(&wanted.values().collect::<Vec<_>>());
        let stale: Vec<String> = self
            .channels
            .iter()
            .filter(|(agent, channel)| {
                !wanted
                    .get(*agent)
                    .is_some_and(|target| target.same_channel(channel.target()))
            })
            .map(|(agent, _)| agent.clone())
            .collect();
        for agent in stale {
            if let Some(channel) = self.channels.remove(&agent) {
                channel.stop().await;
            }
        }
        for (agent, target) in wanted {
            if !self.channels.contains_key(&agent) {
                let channel = PushChannel::spawn(target, self.context.clone());
                self.channels.insert(agent, channel);
            }
        }
    }

    pub async fn stop(&mut self) {
        for (_, channel) in std::mem::take(&mut self.channels) {
            channel.stop().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::sdk_gaps::NodeClose;
    use state::{Liveness, PresenceAcks, Refusal};

    fn presence_reply(id: &str) -> Value {
        serde_json::json!({"v": 1, "id": id, "type": "reply", "ok": true,
            "data": {"agent_presence": true, "agent_id": "agent-1"}})
    }

    #[test]
    fn presence_ack_credits_send_time_once_and_requires_the_latest_request() {
        let mut acks = PresenceAcks::default();
        let sent = Instant::now();
        let first = acks.sent(sent);
        let second = acks.sent(sent + Duration::from_secs(15));
        let now = sent + Duration::from_secs(16);
        let limit = Duration::from_secs(15);
        assert_eq!(
            acks.confirm(&presence_reply(&first), "agent-1", now, limit),
            None
        );
        assert_eq!(
            acks.confirm(&presence_reply(&second), "agent-1", now, limit),
            Some(sent + Duration::from_secs(15))
        );
        assert_eq!(
            acks.confirm(&presence_reply(&second), "agent-1", now, limit),
            None
        );
    }

    #[test]
    fn stale_or_unconfirmed_agent_presence_cannot_suppress_rest() {
        let limit = Duration::from_secs(15);
        for invalid in [
            "stale",
            "error",
            "wrong-agent",
            "node-only",
            "wrong-version",
        ] {
            let mut acks = PresenceAcks::default();
            let sent = Instant::now();
            let id = acks.sent(sent);
            let mut reply = presence_reply(&id);
            let mut now = sent + Duration::from_secs(1);
            match invalid {
                "stale" => now = sent + limit,
                "error" => reply["ok"] = false.into(),
                "wrong-agent" => reply["data"]["agent_id"] = "agent-2".into(),
                "node-only" => reply["data"] = serde_json::json!({"online": true}),
                "wrong-version" => reply["v"] = 2.into(),
                _ => unreachable!(),
            }
            assert_eq!(
                acks.confirm(&reply, "agent-1", now, limit),
                None,
                "{invalid}"
            );
            assert_eq!(
                acks.confirm(&presence_reply(&id), "agent-1", now, limit),
                None
            );
        }
    }

    #[test]
    fn busy_waits_spread_between_one_and_two_gate_delays() {
        let gate = Duration::from_secs(2);
        assert_eq!(busy_spread(gate, 1.0), gate);
        assert_eq!(busy_spread(gate, 0.5), gate * 2);
        assert_eq!(busy_spread(gate, 0.75), Duration::from_secs(3));
    }

    #[test]
    fn backoff_grows_to_thirty_seconds() {
        let delays: Vec<f64> = [1, 2, 5, 9].iter().map(|n| backoff(*n, 1.0)).collect();
        assert_eq!(delays, vec![2.0, 4.0, 30.0, 30.0]);
        assert_eq!(backoff(3, 0.5), 4.0);
    }

    #[test]
    fn reconnects_back_off_from_a_second_or_two_up_to_five_minutes() {
        let delays: Vec<f64> = (1..=10).map(|n| reconnect_backoff(n, 1.0)).collect();
        assert_eq!(
            delays,
            vec![2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 256.0, 256.0]
        );
        assert_eq!(reconnect_backoff(1, 0.5), 1.0, "the first retry stays fast");
        assert_eq!(reconnect_backoff(u32::MAX, 0.5), 128.0);
        assert!(delays.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(delays.iter().all(|delay| *delay <= 300.0));
    }

    #[test]
    fn a_refused_register_waits_for_its_conflict_or_retry_after() {
        let conflict = Refusal {
            conflict: true,
            retry_after: None,
        };
        assert_eq!(conflict.units(2.0, 0.5), 30.0);
        assert_eq!(conflict.units(2.0, 1.0), 60.0);
        assert_eq!(conflict.units(256.0, 1.0), 256.0);
        let asked = Refusal {
            conflict: true,
            retry_after: Some(Duration::from_secs(45)),
        };
        assert_eq!(asked.units(2.0, 0.5), 45.0);
        let too_long = Refusal {
            retry_after: Some(Duration::from_secs(3600)),
            ..asked
        };
        assert_eq!(too_long.units(2.0, 1.0), 300.0);
        let rejected = Refusal::default();
        assert_eq!(rejected.units(4.0, 1.0), 4.0);
        // The 4009 close turns a plain refusal into a conflict and may add
        // the wait.
        let close = NodeClose {
            code: 4009,
            reason: r#"{"retry_after_ms":40000}"#.into(),
        };
        assert_eq!(
            rejected.closed(&close),
            Refusal {
                conflict: true,
                retry_after: Some(Duration::from_secs(40)),
            }
        );
        assert_eq!(asked.closed(&close), asked);
    }

    #[test]
    fn a_socket_is_stable_only_after_a_minute_live_or_two_confirmed_heartbeats() {
        let heartbeat = Duration::from_secs(NODE_HEARTBEAT_SECONDS);
        let opened = Instant::now();
        let mut liveness = Liveness::default();
        liveness.opened(opened);
        assert!(!liveness.stable(opened + Duration::from_secs(3600), heartbeat));
        assert!(liveness.just_opened(opened + Duration::from_secs(1), heartbeat));
        liveness.live(opened);
        for elapsed in [0, 1, 15, 30, 59] {
            assert!(
                !liveness.stable(opened + Duration::from_secs(elapsed), heartbeat),
                "{elapsed} s"
            );
        }
        assert!(liveness.stable(opened + Duration::from_secs(60), heartbeat));
        liveness.confirmed();
        assert!(!liveness.stable(opened + Duration::from_secs(20), heartbeat));
        liveness.confirmed();
        assert!(liveness.stable(opened + Duration::from_secs(20), heartbeat));
        assert!(!liveness.just_opened(opened + heartbeat, heartbeat));
    }

    #[test]
    fn jitter_stays_in_range() {
        for _ in 0..100 {
            let jitter = random_jitter();
            assert!((0.5..=1.0).contains(&jitter), "{jitter}");
        }
    }
}
