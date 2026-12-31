use super::state::ConnectState;
use crate::relay::delivery::DeliverySettlement;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(super) const CONNECT_OUTCOMES_KEPT: usize = 64;
pub(super) const CONNECT_HANDOFF_TTL_MS: i64 = 60 * 60 * 1_000;
pub(super) const CONNECT_HANDOFF_TTL_ENV: &str = "AGENT_RELAY_CONNECT_HANDOFF_TIMEOUT_SECONDS";
const CONNECT_RETRY_MIN_MS: i64 = 5_000;
const CONNECT_RETRY_MAX_MS: i64 = 30_000;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HandledOutcome {
    Delivered,
    InDoubt,
}

/// Reads short-lived pre-release state written while refusal was temporarily
/// stored in `handled`, but current writes emit only the two released values.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PersistedHandledOutcome {
    Delivered,
    InDoubt,
    Refused,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FailedOutcome {
    Refused,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettledOutcome {
    Handled(HandledOutcome),
    Failed(FailedOutcome),
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ConnectDeliveryOutcome {
    Injected,
    InDoubt,
    #[serde(alias = "unavailable")]
    Refused,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PendingDeliveryKind {
    Waiting,
    Retry,
    Accepted,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct PendingDelivery {
    pub(super) kind: PendingDeliveryKind,
    pub(super) detail: String,
    pub(super) first_seen_ms: i64,
    pub(super) last_attempt_ms: i64,
    pub(super) next_attempt_ms: i64,
    pub(super) attempts: u32,
    #[serde(default)]
    pub(super) accepted: bool,
    /// The accepted message waits for the turn the session is running.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(super) behind_turn: bool,
}

impl PendingDelivery {
    pub(super) fn settlement(&self) -> Option<DeliverySettlement> {
        match (self.accepted, self.behind_turn) {
            (false, _) => None,
            (true, false) => Some(DeliverySettlement::HandedOff),
            (true, true) => Some(DeliverySettlement::WaitingForTurn),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PendingAction {
    Attempt { final_attempt: bool },
    Wait,
}

pub(super) fn connect_handoff_ttl_ms(value: Option<&str>) -> i64 {
    value
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|seconds| (60..=24 * 60 * 60).contains(seconds))
        .and_then(|seconds| seconds.checked_mul(1_000))
        .unwrap_or(CONNECT_HANDOFF_TTL_MS)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ConnectDeliveryRecord {
    pub(super) ledger: String,
    pub(super) message_id: String,
    pub(super) outcome: ConnectDeliveryOutcome,
    /// Distinguishes a target that never accepted the handoff from a permanent
    /// refusal. Released probes ignore the entire additive outcomes field.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(super) unavailable: bool,
    pub(super) detail: String,
    pub(super) at_ms: i64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ConnectState {
    pub(super) fn remember_pending(
        &mut self,
        ledger: String,
        message_id: String,
    ) -> std::io::Result<()> {
        let now = Utc::now().timestamp_millis();
        self.pending.entry(ledger.clone()).or_insert(message_id);
        self.pending_delivery
            .entry(ledger)
            .or_insert_with(|| PendingDelivery {
                kind: PendingDeliveryKind::Waiting,
                detail: "Queued for local delivery.".into(),
                first_seen_ms: now,
                last_attempt_ms: 0,
                next_attempt_ms: 0,
                attempts: 0,
                accepted: false,
                behind_turn: false,
            });
        self.persist()
    }

    pub(super) fn pending_action(&self, ledger: &str, now: i64, ttl_ms: i64) -> PendingAction {
        let Some(pending) = self.pending_delivery.get(ledger) else {
            return PendingAction::Attempt {
                final_attempt: false,
            };
        };
        if !pending.accepted && now.saturating_sub(pending.first_seen_ms) >= ttl_ms {
            return PendingAction::Attempt {
                final_attempt: true,
            };
        }
        if pending.next_attempt_ms > now {
            PendingAction::Wait
        } else {
            PendingAction::Attempt {
                final_attempt: false,
            }
        }
    }

    pub(super) fn pending_was_accepted(&self, ledger: &str) -> bool {
        self.pending_delivery
            .get(ledger)
            .is_some_and(|pending| pending.accepted)
    }

    pub(super) fn remember_waiting(
        &mut self,
        ledger: &str,
        kind: PendingDeliveryKind,
        detail: String,
    ) -> std::io::Result<()> {
        let now = Utc::now().timestamp_millis();
        let Some(pending) = self.pending_delivery.get_mut(ledger) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "pending delivery disappeared before its outcome was recorded",
            ));
        };
        pending.kind = kind;
        pending.accepted |= kind == PendingDeliveryKind::Accepted;
        pending.detail = detail;
        pending.last_attempt_ms = now;
        pending.attempts = pending.attempts.saturating_add(1);
        // Observing an accepted handoff only reads Codex's queue and
        // rollout, so it never backs off: its settlement stays current.
        let shift = if pending.accepted {
            0
        } else {
            pending.attempts.saturating_sub(1).min(3)
        };
        let delay = CONNECT_RETRY_MIN_MS
            .saturating_mul(1_i64 << shift)
            .min(CONNECT_RETRY_MAX_MS);
        pending.next_attempt_ms = now.saturating_add(delay);
        self.persist()
    }

    /// Records that the provider's queue holds the exact message, and
    /// whether it waits behind the session's running turn. Returns whether
    /// that settlement changed.
    pub(super) fn remember_accepted(
        &mut self,
        ledger: &str,
        behind_turn: bool,
        reason: &str,
    ) -> std::io::Result<bool> {
        let before = self
            .pending_delivery
            .get(ledger)
            .and_then(PendingDelivery::settlement);
        if let Some(pending) = self.pending_delivery.get_mut(ledger) {
            pending.behind_turn = behind_turn;
        }
        self.remember_waiting(
            ledger,
            PendingDeliveryKind::Accepted,
            format!("Accepted by the local session queue — {reason}"),
        )?;
        let after = self
            .pending_delivery
            .get(ledger)
            .and_then(PendingDelivery::settlement);
        Ok(before != after)
    }

    /// Records a retryable local result. Once the configured unaccepted
    /// lifetime has elapsed, this *attempt's* result becomes the durable
    /// unavailable outcome; the caller never expires an item before making
    /// that final attempt.
    pub(super) fn remember_unaccepted_attempt(
        &mut self,
        ledger: &str,
        message_id: String,
        kind: PendingDeliveryKind,
        reason: &str,
        final_attempt: bool,
    ) -> std::io::Result<Option<String>> {
        if final_attempt {
            let detail = format!(
                "The local session remained unavailable without accepting the handoff — {reason}"
            );
            self.remember_failed(
                ledger.to_string(),
                message_id,
                FailedOutcome::Unavailable,
                detail.clone(),
            )?;
            return Ok(Some(detail));
        }
        let detail = match kind {
            PendingDeliveryKind::Retry => format!("Local delivery will retry — {reason}"),
            PendingDeliveryKind::Waiting => format!("Waiting for the local session — {reason}"),
            PendingDeliveryKind::Accepted => {
                format!("Accepted by the local session queue — {reason}")
            }
        };
        self.remember_waiting(ledger, kind, detail)?;
        Ok(None)
    }

    pub(super) fn remember_handled(
        &mut self,
        ledger: String,
        message_id: String,
        outcome: HandledOutcome,
        detail: String,
    ) -> std::io::Result<()> {
        self.pending.remove(&ledger);
        self.pending_delivery.remove(&ledger);
        let settled = if let Some(handled) = self.handled.get(&ledger).copied() {
            SettledOutcome::Handled(handled)
        } else if let Some(failed) = self.failures.get(&ledger).copied() {
            SettledOutcome::Failed(failed)
        } else {
            self.handled.insert(ledger.clone(), outcome);
            SettledOutcome::Handled(outcome)
        };
        if !self.outcomes.iter().any(|record| record.ledger == ledger) {
            let outcome = match settled {
                SettledOutcome::Handled(HandledOutcome::Delivered) => {
                    ConnectDeliveryOutcome::Injected
                }
                SettledOutcome::Handled(HandledOutcome::InDoubt) => ConnectDeliveryOutcome::InDoubt,
                SettledOutcome::Failed(_) => ConnectDeliveryOutcome::Refused,
            };
            self.record_outcome(ledger, message_id, outcome, false, detail);
        }
        self.persist()
    }

    pub(super) fn remember_failed(
        &mut self,
        ledger: String,
        message_id: String,
        outcome: FailedOutcome,
        detail: String,
    ) -> std::io::Result<()> {
        self.pending.remove(&ledger);
        self.pending_delivery.remove(&ledger);
        let settled = if let Some(handled) = self.handled.get(&ledger).copied() {
            SettledOutcome::Handled(handled)
        } else if let Some(failed) = self.failures.get(&ledger).copied() {
            SettledOutcome::Failed(failed)
        } else {
            self.failures.insert(ledger.clone(), outcome);
            SettledOutcome::Failed(outcome)
        };
        if !self.outcomes.iter().any(|record| record.ledger == ledger) {
            let (public, unavailable) = match settled {
                SettledOutcome::Handled(HandledOutcome::Delivered) => {
                    (ConnectDeliveryOutcome::Injected, false)
                }
                SettledOutcome::Handled(HandledOutcome::InDoubt) => {
                    (ConnectDeliveryOutcome::InDoubt, false)
                }
                SettledOutcome::Failed(FailedOutcome::Refused) => {
                    (ConnectDeliveryOutcome::Refused, false)
                }
                SettledOutcome::Failed(FailedOutcome::Unavailable) => {
                    (ConnectDeliveryOutcome::Refused, true)
                }
            };
            self.record_outcome(ledger, message_id, public, unavailable, detail);
        }
        self.persist()
    }

    pub(super) fn settled(&self, ledger: &str) -> Option<SettledOutcome> {
        self.handled
            .get(ledger)
            .copied()
            .map(SettledOutcome::Handled)
            .or_else(|| {
                self.failures
                    .get(ledger)
                    .copied()
                    .map(SettledOutcome::Failed)
            })
    }

    fn record_outcome(
        &mut self,
        ledger: String,
        message_id: String,
        outcome: ConnectDeliveryOutcome,
        unavailable: bool,
        detail: String,
    ) {
        if let Some(existing) = self
            .outcomes
            .iter_mut()
            .find(|record| record.ledger == ledger)
        {
            existing.outcome = outcome;
            existing.unavailable = unavailable;
            existing.detail = detail;
            existing.at_ms = Utc::now().timestamp_millis();
            return;
        }
        self.outcomes.push(ConnectDeliveryRecord {
            ledger,
            message_id,
            outcome,
            unavailable,
            detail,
            at_ms: Utc::now().timestamp_millis(),
        });
        if self.outcomes.len() > CONNECT_OUTCOMES_KEPT {
            self.outcomes
                .drain(..self.outcomes.len() - CONNECT_OUTCOMES_KEPT);
        }
    }

    pub(super) fn handled_detail(&self, ledger: &str) -> Option<&str> {
        self.outcomes
            .iter()
            .rev()
            .find(|record| record.ledger == ledger)
            .map(|record| record.detail.as_str())
    }

    pub(super) fn delivery_public(&self, agent_id: &str) -> Option<Value> {
        let prefix = format!("{agent_id}:");
        let mut pending: Vec<_> = self
            .pending
            .iter()
            .filter(|(ledger, _)| ledger.starts_with(&prefix))
            .filter_map(|(ledger, message_id)| {
                self.pending_delivery.get(ledger).map(|attempt| {
                    json!({
                        "message_id": message_id,
                        "outcome": attempt.kind,
                        "detail": attempt.detail,
                        "since_ms": attempt.first_seen_ms,
                        "last_attempt_ms": attempt.last_attempt_ms,
                        "next_attempt_ms": attempt.next_attempt_ms,
                        "attempts": attempt.attempts,
                        "accepted": attempt.accepted,
                        "settlement": attempt.settlement(),
                    })
                })
            })
            .collect();
        pending.sort_by(|left, right| {
            left["since_ms"]
                .as_i64()
                .cmp(&right["since_ms"].as_i64())
                .then_with(|| {
                    left["message_id"]
                        .as_str()
                        .cmp(&right["message_id"].as_str())
                })
        });
        let recent: Vec<_> = self
            .outcomes
            .iter()
            .filter(|record| record.ledger.starts_with(&prefix))
            .map(|record| {
                let outcome = if record.unavailable {
                    json!("unavailable")
                } else {
                    json!(record.outcome)
                };
                let settlement = (record.outcome == ConnectDeliveryOutcome::Injected
                    && !record.unavailable)
                    .then_some(DeliverySettlement::Visible);
                json!({
                    "message_id": record.message_id,
                    "outcome": outcome,
                    "detail": record.detail,
                    "at_ms": record.at_ms,
                    "settlement": settlement,
                })
            })
            .collect();
        (!pending.is_empty() || !recent.is_empty())
            .then(|| json!({"pending": pending, "recent": recent}))
    }

    #[cfg(test)]
    pub(super) fn pending_for(&self, agent_id: &str) -> Vec<String> {
        let prefix = format!("{agent_id}:");
        self.pending
            .iter()
            .filter(|(ledger, _)| ledger.starts_with(&prefix))
            .map(|(_, message_id)| message_id.clone())
            .collect()
    }

    /// Queue handoffs the provider has not accepted yet. Ending a Connect
    /// stops polling every pending delivery, but an accepted Codex queue item
    /// must be left in place so the working agent can consume it after its
    /// current turn.
    pub(super) fn cancellable_pending_for(&self, agent_id: &str) -> Vec<String> {
        let prefix = format!("{agent_id}:");
        self.pending
            .iter()
            .filter(|(ledger, _)| {
                ledger.starts_with(&prefix)
                    && !self
                        .pending_delivery
                        .get(*ledger)
                        .is_some_and(|attempt| attempt.accepted)
            })
            .map(|(_, message_id)| message_id.clone())
            .collect()
    }
}
