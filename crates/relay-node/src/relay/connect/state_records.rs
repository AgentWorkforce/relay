use super::session::ControlSendStart;
use super::state::ConnectState;
use crate::relay::store::{random_uuid, Target};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long a join attempt's idempotency key is kept for a retry. A retry
/// after this, when the first answer was lost, sends a new key; a
/// self-hosted room then answers 409 (`connect_guest_seat_taken`) because the
/// orphaned first join holds the seat. That is accepted: the person asks the
/// host for a new link.
const CONNECT_JOIN_ATTEMPT_TTL_MS: i64 = 15 * 60 * 1_000;
/// How long a left seat's record outlives its room's expiry as it was when
/// the chat left: a host may extend a room, and until the record goes a
/// notice for the room is injected, never adopted.
const LEAVE_KEPT_AFTER_EXPIRY_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
/// A safety bound on left seats, far above any normal use: past it the
/// oldest leaves go, with a warning.
pub(super) const CONNECT_LEAVES_BOUND: usize = 4_096;
/// How long a keyed send to a self-hosted room is remembered, as Relaycast
/// keeps a keyed send's receipt.
const CONTROL_SEND_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
/// The first pause after a self-hosted installation failed, doubled per
/// further failure up to [`ORIGIN_BACKOFF_MAX_MS`].
const ORIGIN_BACKOFF_MIN_MS: i64 = 2_000;
const ORIGIN_BACKOFF_MAX_MS: i64 = 60_000;

/// The key of a left seat: its chat, issuing site and room.
pub(super) fn left_seat_key(target: &Target, site: &str, connect_id: &str) -> String {
    format!("{}\n{site}\n{connect_id}", target.key())
}

/// A seat adopted from a site's notice that its chat left with `connect
/// leave` (`ConnectState::left_seats`).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct LeftSeat {
    pub(super) left_at_ms: i64,
    /// The room's expiry when the chat left it.
    pub(super) expires_at: String,
}

impl LeftSeat {
    /// Whether the record still keeps notices from adopting the room at
    /// `now_ms`: until a while after the room's expiry, or for good when
    /// the expiry is unreadable.
    pub(super) fn kept(&self, now_ms: i64) -> bool {
        DateTime::parse_from_rfc3339(&self.expires_at).map_or(true, |at| {
            at.timestamp_millis()
                .saturating_add(LEAVE_KEPT_AFTER_EXPIRY_MS)
                > now_ms
        })
    }
}

/// A keyed send to a self-hosted room. Control's send takes no idempotency
/// key, so the probe keeps its own record, saved before the send: a repeat
/// of the key replays a confirmed send's answer and never sends one whose
/// outcome is unknown again.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ControlSend {
    pub(super) request_hash: String,
    /// The answer of a confirmed send; none while its outcome is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) answer: Option<Value>,
    pub(super) expires_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct JoinAttempt {
    pub(super) request_hash: String,
    pub(super) idempotency_key: String,
    pub(super) expires_at_ms: i64,
}

#[derive(Debug, Default)]
pub(super) struct OriginGate {
    failures: u32,
    pub(super) until_ms: i64,
    pub(super) in_flight: bool,
}

impl ConnectState {
    /// Whether a failed self-hosted origin is still backing off at `now_ms`.
    pub(super) fn origin_gated(&self, origin: &str, now_ms: i64) -> bool {
        self.control_origins
            .get(origin)
            .is_some_and(|gate| gate.until_ms > now_ms)
    }

    /// Starts a pass over `origin`'s sessions unless one is running or the
    /// origin is backing off.
    pub(super) fn start_origin_pass(&mut self, origin: &str, now_ms: i64) -> bool {
        let gate = self.control_origins.entry(origin.to_string()).or_default();
        if gate.in_flight || gate.until_ms > now_ms {
            return false;
        }
        gate.in_flight = true;
        true
    }

    /// Records a call to `origin`: a failure backs it off exponentially,
    /// any answer clears the backoff.
    pub(super) fn record_origin_result(&mut self, origin: &str, failed: bool, now_ms: i64) {
        let gate = self.control_origins.entry(origin.to_string()).or_default();
        if failed {
            gate.failures = gate.failures.saturating_add(1);
            let pause = ORIGIN_BACKOFF_MIN_MS
                .saturating_mul(1_i64 << (gate.failures - 1).min(10))
                .min(ORIGIN_BACKOFF_MAX_MS);
            gate.until_ms = now_ms.saturating_add(pause);
        } else {
            gate.failures = 0;
            gate.until_ms = 0;
        }
    }

    /// Whether `target` left a seat in `connect_id` that was adopted from a
    /// site's notice, on any site.
    pub(crate) fn left_room(&self, target: &Target, connect_id: &str) -> bool {
        !self.left_keys(target, connect_id).is_empty()
    }

    /// Keeps at most `bound` leaves, the newest, warning when any go: a room
    /// whose leave goes could be adopted again by a notice.
    pub(super) fn bound_left_seats(&mut self, bound: usize) {
        if self.left_seats.len() <= bound {
            return;
        }
        let mut by_age: Vec<(String, LeftSeat)> = self.left_seats.drain().collect();
        by_age.sort_by_key(|(_, left)| std::cmp::Reverse(left.left_at_ms));
        let evicted = by_age.len() - bound;
        by_age.truncate(bound);
        self.left_seats = by_age.into_iter().collect();
        crate::relay::diagnostics::write(format_args!(
            "warning: relay connect forgot {evicted} left seats past the bound of {bound}"
        ));
    }

    /// The keys of every leave of `connect_id` by `target`, on any site.
    pub(super) fn left_keys(&self, target: &Target, connect_id: &str) -> Vec<String> {
        let prefix = format!("{}\n", target.key());
        let suffix = format!("\n{connect_id}");
        self.left_seats
            .keys()
            .filter(|key| key.starts_with(&prefix) && key.ends_with(&suffix))
            .cloned()
            .collect()
    }

    pub(crate) fn begin_join_attempt(
        &mut self,
        target: &Target,
        request_hash: &str,
    ) -> std::io::Result<Option<String>> {
        let now = Utc::now().timestamp_millis();
        self.join_attempts
            .retain(|_, attempt| attempt.expires_at_ms > now);
        let key = target.key();
        if let Some(attempt) = self.join_attempts.get(&key) {
            return Ok(
                (attempt.request_hash == request_hash).then(|| attempt.idempotency_key.clone())
            );
        }
        let attempt = JoinAttempt {
            request_hash: request_hash.to_string(),
            idempotency_key: format!("probe-v1-{}", random_uuid()),
            expires_at_ms: now.saturating_add(CONNECT_JOIN_ATTEMPT_TTL_MS),
        };
        let idempotency_key = attempt.idempotency_key.clone();
        self.join_attempts.insert(key.clone(), attempt);
        if let Err(error) = self.persist() {
            self.join_attempts.remove(&key);
            return Err(error);
        }
        Ok(Some(idempotency_key))
    }

    /// Starts, or recognises a repeat of, the keyed send `slot`
    /// ([`super::control_send_slot`]). A new send is saved as unresolved before it
    /// goes out, so a crash or a lost answer can never let it go out twice.
    pub(crate) fn begin_control_send(
        &mut self,
        slot: &str,
        request_hash: &str,
    ) -> std::io::Result<ControlSendStart> {
        let now = Utc::now().timestamp_millis();
        self.control_sends
            .retain(|_, send| send.expires_at_ms > now);
        if let Some(send) = self.control_sends.get(slot) {
            return Ok(if send.request_hash != request_hash {
                ControlSendStart::Conflict
            } else {
                match &send.answer {
                    Some(answer) => ControlSendStart::Replay(answer.clone()),
                    None => ControlSendStart::Unresolved,
                }
            });
        }
        self.control_sends.insert(
            slot.to_string(),
            ControlSend {
                request_hash: request_hash.to_string(),
                answer: None,
                expires_at_ms: now.saturating_add(CONTROL_SEND_TTL_MS),
            },
        );
        if let Err(error) = self.persist() {
            self.control_sends.remove(slot);
            return Err(error);
        }
        Ok(ControlSendStart::Send)
    }

    /// Settles the keyed send `slot`: `Some(answer)` when Control confirmed
    /// it, `None` when Control refused it before storing anything, so the
    /// key may be used again. A send whose outcome is unknown is not settled
    /// and stays unresolved. Best effort: a record that cannot be saved
    /// stays unresolved on disk, which never duplicates a send.
    pub(crate) fn finish_control_send(&mut self, slot: &str, answer: Option<Value>) {
        match answer {
            Some(answer) => {
                if let Some(send) = self.control_sends.get_mut(slot) {
                    send.answer = Some(answer);
                }
            }
            None => {
                self.control_sends.remove(slot);
            }
        }
        let _ = self.persist();
    }

    pub(crate) fn has_join_attempt(&self, target: &Target) -> bool {
        self.join_attempts
            .get(&target.key())
            .is_some_and(|attempt| attempt.expires_at_ms > Utc::now().timestamp_millis())
    }

    pub(crate) fn clear_join_attempt(&mut self, target: &Target, idempotency_key: &str) {
        let key = target.key();
        if self
            .join_attempts
            .get(&key)
            .is_none_or(|attempt| attempt.idempotency_key != idempotency_key)
        {
            return;
        }
        let previous = self.join_attempts.remove(&key);
        if self.persist().is_err() {
            if let Some(previous) = previous {
                self.join_attempts.insert(key, previous);
            }
        }
    }
}
