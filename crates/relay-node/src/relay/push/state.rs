//! Socket liveness, register-refusal backoff, gateway overload pause, and
//! heartbeat presence-ack tracking for `super::channel`.

use super::{PushContext, PushTarget};
use crate::relay::integrations::retry_after_seconds;
use crate::relay::sdk_gaps::{self, NodeClose};
use serde_json::Value;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite;

/// How long a socket must stay live, in heartbeat periods (60 s), before a
/// reconnect starts the backoff over.
const STABLE_HEARTBEATS: u32 = 4;
/// Confirmed heartbeats that also prove a socket held up.
const STABLE_CONFIRMATIONS: u32 = 2;
/// The wait after another install's provider instance won the node, in
/// backoff units before jitter: 30-60 s.
const CONFLICT_UNITS: f64 = 60.0;
/// The most a refusal's `retry_after` may make a channel wait, in backoff
/// units (one per second).
const RETRY_AFTER_CAP_UNITS: f64 = 300.0;

/// What a refused `node.register` said, by reply and close together.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Refusal {
    /// Another install's provider instance holds the node (409
    /// `provider_instance_conflict`, close 4009).
    pub(super) conflict: bool,
    /// The least wait the refusal asked for.
    pub(super) retry_after: Option<Duration>,
}

impl Refusal {
    pub(super) fn of_reply(frame: &Value) -> Refusal {
        Refusal {
            conflict: sdk_gaps::is_instance_conflict(frame),
            retry_after: sdk_gaps::refusal_retry_after(frame),
        }
    }

    /// With what the close adds: a 4009, or a `retry_after` the reply left
    /// out.
    pub(super) fn closed(self, close: &NodeClose) -> Refusal {
        Refusal {
            conflict: self.conflict || close.is_instance_conflict(),
            retry_after: self.retry_after.or_else(|| close.retry_after()),
        }
    }

    /// The reconnect wait, in backoff units, given the reconnect `backoff`:
    /// at least the `retry_after` asked for (capped at 300 s), else 30-60 s
    /// for a conflict.
    pub(super) fn units(self, backoff: f64, jitter: f64) -> f64 {
        let asked = self
            .retry_after
            .map(|wait| wait.as_secs_f64().min(RETRY_AFTER_CAP_UNITS));
        let floor = match (asked, self.conflict) {
            (Some(asked), _) => asked,
            (None, true) => CONFLICT_UNITS * jitter,
            (None, false) => 0.0,
        };
        backoff.max(floor)
    }
}

/// How long one socket held up.
#[derive(Default)]
pub(super) struct Liveness {
    opened_at: Option<Instant>,
    pub(super) live_since: Option<Instant>,
    confirmed: u32,
}

impl Liveness {
    pub(super) fn opened(&mut self, at: Instant) {
        self.opened_at = Some(at);
    }

    pub(super) fn live(&mut self, at: Instant) {
        self.live_since.get_or_insert(at);
    }

    pub(super) fn confirmed(&mut self) {
        self.confirmed += 1;
    }

    /// Live for [`STABLE_HEARTBEATS`] heartbeat periods, or
    /// [`STABLE_CONFIRMATIONS`] heartbeats confirmed.
    pub(super) fn stable(&self, now: Instant, heartbeat: Duration) -> bool {
        self.live_since.is_some_and(|since| {
            self.confirmed >= STABLE_CONFIRMATIONS
                || now.saturating_duration_since(since) >= heartbeat * STABLE_HEARTBEATS
        })
    }

    /// Whether the socket ended within a heartbeat period of registering.
    pub(super) fn just_opened(&self, now: Instant, heartbeat: Duration) -> bool {
        self.opened_at
            .is_some_and(|at| now.saturating_duration_since(at) < heartbeat)
    }
}

/// Whether a socket closed with `code` was shed by an overloaded gateway:
/// 1013 (try again later), 1008 (policy), or no code within a heartbeat
/// period of registering.
pub(super) fn shed(close: Option<&NodeClose>, liveness: &Liveness, heartbeat: Duration) -> bool {
    match close.map(|close| close.code) {
        Some(1013 | 1008) => true,
        None => liveness.just_opened(Instant::now(), heartbeat),
        Some(_) => false,
    }
}

/// An upgrade refused with 429 or 503 pauses the workspace's writes for its
/// `Retry-After` (delay-seconds or an HTTP-date), else the transient
/// schedule.
pub(super) fn record_overload(
    context: &PushContext,
    target: &PushTarget,
    error: &tungstenite::Error,
) {
    let tungstenite::Error::Http(response) = error else {
        return;
    };
    if !matches!(response.status().as_u16(), 429 | 503) {
        return;
    }
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| retry_after_seconds(value, chrono::Utc::now()))
        .map(Duration::from_secs);
    context
        .backoff
        .record_write_pause(&target.workspace, retry_after);
}

/// Only the latest outstanding heartbeat can establish presence. Request IDs
/// correlate replies on this connection; an old/replayed/error reply or a node
/// liveness acknowledgement without agent presence must never extend the lease.
#[derive(Default)]
pub(super) struct PresenceAcks {
    sequence: u64,
    pending: Option<(String, Instant)>,
}

impl PresenceAcks {
    pub(super) fn sent(&mut self, at: Instant) -> String {
        self.sequence += 1;
        let id = format!("presence-{}", self.sequence);
        self.pending = Some((id.clone(), at));
        id
    }

    pub(super) fn confirm(
        &mut self,
        frame: &Value,
        agent_id: &str,
        now: Instant,
        max_age: Duration,
    ) -> Option<Instant> {
        let (id, _) = self.pending.as_ref()?;
        if frame["id"].as_str() != Some(id.as_str()) {
            return None;
        }
        let (_, sent_at) = self.pending.take()?;
        (frame["v"] == 1
            && frame["type"] == "reply"
            && frame["ok"] == true
            && frame["data"]["agent_presence"] == true
            && frame["data"]["agent_id"].as_str() == Some(agent_id)
            && now.saturating_duration_since(sent_at) < max_age)
            .then_some(sent_at)
    }
}
