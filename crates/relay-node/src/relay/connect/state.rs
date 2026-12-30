use super::ledger::{
    ConnectDeliveryRecord, FailedOutcome, HandledOutcome, PendingDelivery, PendingDeliveryKind,
    PersistedHandledOutcome, CONNECT_OUTCOMES_KEPT,
};
use super::lifecycle::CONNECT_EXPIRY_GRACE_MS;
use super::session::{ConnectSession, SavedClaim};
use super::state_records::{
    left_seat_key, ControlSend, JoinAttempt, LeftSeat, OriginGate, CONNECT_LEAVES_BOUND,
};
use super::types::log_safe;
use crate::platform::fs::{create_private_dir, write_atomic_outcome, AtomicWriteError};
use crate::relay::store::Target;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Serialize)]
struct PersistedConnectState {
    version: u8,
    sessions: Vec<ConnectSession>,
    #[serde(default)]
    handled: HashMap<String, PersistedHandledOutcome>,
    /// Refusals are additive for one release so the released probe, whose
    /// handled enum knows only delivered/in_doubt, can still load every
    /// Connect session and credential from this file on downgrade.
    #[serde(default)]
    failures: HashMap<String, FailedOutcome>,
    #[serde(default)]
    pending: HashMap<String, String>,
    #[serde(default)]
    pending_delivery: HashMap<String, PendingDelivery>,
    #[serde(default)]
    outcomes: Vec<ConnectDeliveryRecord>,
    #[serde(default)]
    join_attempts: HashMap<String, JoinAttempt>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    control_sends: HashMap<String, ControlSend>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    claims: HashMap<String, SavedClaim>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    left_seats: HashMap<String, LeftSeat>,
}

pub struct ConnectState {
    pub(super) path: PathBuf,
    pub sessions: HashMap<String, ConnectSession>,
    pub(super) handled: HashMap<String, HandledOutcome>,
    pub(super) failures: HashMap<String, FailedOutcome>,
    /// Delivery ledger key to message id for a session-side handoff that
    /// has not yet been observed in the transcript.
    pub(super) pending: HashMap<String, String>,
    /// Durable timing and reason for a local handoff that is still busy.
    /// This keeps ordinary Waiting/Retry results pending without retrying in
    /// a tight loop or resetting their age across a probe restart.
    pub(super) pending_delivery: HashMap<String, PendingDelivery>,
    /// Bounded, non-secret delivery results exposed through Connect status.
    pub(super) outcomes: Vec<ConnectDeliveryRecord>,
    /// Target key to an ambiguous Cloud join operation. It is persisted so a
    /// process restart cannot turn a timed-out request into a second guest.
    pub(super) join_attempts: HashMap<String, JoinAttempt>,
    /// Keyed sends to self-hosted rooms, persisted (see [`ControlSend`]).
    pub(super) control_sends: HashMap<String, ControlSend>,
    /// Target key to the saved-chat claim its seat received, persisted
    /// until the claim expires (see [`SavedClaim`]).
    claims: HashMap<String, SavedClaim>,
    /// Seats adopted from a site's notice (`desktop_seat`) that their chat
    /// then left with `connect leave`, keyed by [`left_seat_key`].
    /// Persisted: a later notice for that room never adopts it again; only
    /// a join over the socket clears it, or its room's end
    /// ([`LeftSeat::kept`]).
    pub(super) left_seats: HashMap<String, LeftSeat>,
    /// Connect inboxes poll quickly, but their presence heartbeat keeps the
    /// ordinary delivery heartbeat cadence.
    pub(super) last_heartbeat_ms: HashMap<String, i64>,
    pub(crate) inbox_reads: crate::relay::connect_inbox::InboxReads,
    /// Target keys of the sessions the latest discovery pass found running;
    /// `None` until a pass completes. Only a running session's credential
    /// is used, so Relaycast presence follows the session.
    live_targets: Option<HashSet<String>>,
    /// Agent id to when Cloud may next be asked for the expiry of a
    /// credential whose last expiry check could not reach it. In memory only:
    /// a restart asks again at once.
    expiry_retry_after_ms: HashMap<String, i64>,
    /// Agent id to the earliest time a self-hosted room's inbox may be read
    /// again, when Control asked for a pause (`retry_after_ms`, 429).
    pub(super) control_not_before_ms: HashMap<String, i64>,
    /// Self-hosted API origin to its backoff and whether a pass over its
    /// sessions is running. In memory only.
    pub(super) control_origins: HashMap<String, OriginGate>,
}

fn split_persisted_handled(
    persisted_handled: HashMap<String, PersistedHandledOutcome>,
    failures: &mut HashMap<String, FailedOutcome>,
) -> HashMap<String, HandledOutcome> {
    let mut handled = HashMap::new();
    for (ledger, outcome) in persisted_handled {
        match outcome {
            PersistedHandledOutcome::Delivered => {
                handled.insert(ledger, HandledOutcome::Delivered);
            }
            PersistedHandledOutcome::InDoubt => {
                handled.insert(ledger, HandledOutcome::InDoubt);
            }
            PersistedHandledOutcome::Refused => {
                failures.entry(ledger).or_insert(FailedOutcome::Refused);
            }
            PersistedHandledOutcome::Unavailable => {
                failures.entry(ledger).or_insert(FailedOutcome::Unavailable);
            }
        }
    }
    handled
}

fn backfill_pending_delivery(
    pending: &HashMap<String, String>,
    pending_delivery: &mut HashMap<String, PendingDelivery>,
    now: i64,
) {
    pending_delivery.retain(|ledger, _| pending.contains_key(ledger));
    for ledger in pending.keys() {
        pending_delivery
            .entry(ledger.clone())
            .or_insert_with(|| PendingDelivery {
                kind: PendingDeliveryKind::Waiting,
                detail: "Waiting for the local session.".into(),
                first_seen_ms: now,
                last_attempt_ms: 0,
                next_attempt_ms: 0,
                attempts: 0,
                accepted: false,
                behind_turn: false,
            });
    }
}

impl ConnectState {
    pub fn load(path: PathBuf) -> ConnectState {
        let persisted = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PersistedConnectState>(&bytes).ok())
            .filter(|state| state.version == 1);
        let now = Utc::now().timestamp_millis();
        let mut sessions = HashMap::new();
        let mut handled = HashMap::new();
        let mut failures = HashMap::new();
        let mut pending = HashMap::new();
        let mut pending_delivery = HashMap::new();
        let mut outcomes = Vec::new();
        let mut join_attempts = HashMap::new();
        let mut control_sends = HashMap::new();
        let mut claims = HashMap::new();
        let mut left_seats = HashMap::new();
        let mut claims_expired = false;
        if let Some(persisted) = persisted {
            failures = persisted.failures;
            handled = split_persisted_handled(persisted.handled, &mut failures);
            pending = persisted.pending;
            pending_delivery = persisted.pending_delivery;
            outcomes = persisted.outcomes;
            if outcomes.len() > CONNECT_OUTCOMES_KEPT {
                outcomes.drain(..outcomes.len() - CONNECT_OUTCOMES_KEPT);
            }
            join_attempts = persisted
                .join_attempts
                .into_iter()
                .filter(|(_, attempt)| {
                    attempt.expires_at_ms > now
                        && attempt.request_hash.len() == 64
                        && attempt.idempotency_key.starts_with("probe-v1-")
                })
                .collect();
            control_sends = persisted
                .control_sends
                .into_iter()
                .filter(|(_, send)| send.expires_at_ms > now)
                .collect();
            let saved_claims = persisted.claims.len();
            claims = persisted
                .claims
                .into_iter()
                .filter(|(_, claim)| claim.live(now))
                .collect();
            claims_expired = claims.len() != saved_claims;
            left_seats = persisted.left_seats;
            left_seats.retain(|_, left: &mut LeftSeat| left.kept(now));
            for session in persisted.sessions.into_iter().filter(ConnectSession::valid) {
                crate::relay::request_log::mark_connect_credential(session.token.expose());
                sessions.insert(session.target.key(), session);
            }
        }
        backfill_pending_delivery(&pending, &mut pending_delivery, now);
        let state = ConnectState {
            path,
            sessions,
            handled,
            failures,
            pending,
            pending_delivery,
            outcomes,
            join_attempts,
            control_sends,
            claims,
            left_seats,
            last_heartbeat_ms: HashMap::new(),
            inbox_reads: Default::default(),
            live_targets: None,
            expiry_retry_after_ms: HashMap::new(),
            control_not_before_ms: HashMap::new(),
            control_origins: HashMap::new(),
        };
        // An expired claim leaves the file too, not only memory.
        if claims_expired {
            let _ = state.persist();
        }
        state
    }

    /// Records the sessions a discovery pass found running.
    pub(crate) fn observe_live_targets(&mut self, live: &HashSet<Target>) {
        self.live_targets = Some(live.iter().map(Target::key).collect());
    }

    /// Whether the latest discovery pass found `target` running; `None`
    /// before the first pass.
    pub(crate) fn discovered_live(&self, target: &Target) -> Option<bool> {
        self.live_targets
            .as_ref()
            .map(|live| live.contains(&target.key()))
    }

    /// Forgets the heartbeat of a credential whose session stopped, so it
    /// is heartbeated at once when the session runs again.
    pub(super) fn forget_heartbeat(&mut self, agent_id: &str) {
        self.last_heartbeat_ms.remove(agent_id);
    }

    pub(super) fn persist(&self) -> std::io::Result<()> {
        let directory = self.path.parent().unwrap_or_else(|| Path::new("."));
        create_private_dir(directory)?;
        let snapshot = PersistedConnectState {
            version: 1,
            sessions: self.sessions.values().cloned().collect(),
            handled: self
                .handled
                .iter()
                .map(|(ledger, outcome)| {
                    let outcome = match outcome {
                        HandledOutcome::Delivered => PersistedHandledOutcome::Delivered,
                        HandledOutcome::InDoubt => PersistedHandledOutcome::InDoubt,
                    };
                    (ledger.clone(), outcome)
                })
                .collect(),
            failures: self.failures.clone(),
            pending: self.pending.clone(),
            pending_delivery: self.pending_delivery.clone(),
            outcomes: self.outcomes.clone(),
            join_attempts: self.join_attempts.clone(),
            control_sends: self.control_sends.clone(),
            claims: self.claims.clone(),
            left_seats: self.left_seats.clone(),
        };
        let bytes = serde_json::to_vec(&snapshot)?;
        match write_atomic_outcome(&self.path, &bytes) {
            Ok(()) => Ok(()),
            // The file already holds this state, so it is kept in memory
            // too: undoing it there would report a change that a restart
            // brings back. Only a crash before the directory sync could
            // still lose it.
            Err(AtomicWriteError::ReplacedUnsynced(error)) => {
                crate::relay::diagnostics::write(format_args!(
                    "warning: relay connect state saved but not synced: {}",
                    log_safe(&error.to_string())
                ));
                Ok(())
            }
            Err(AtomicWriteError::NotReplaced(error)) => Err(error),
        }
    }

    /// Whether an expiry check of `agent_id` that could not reach Cloud is
    /// still waiting out its pause at `now_ms`.
    pub(crate) fn expiry_retry_pending(&self, agent_id: &str, now_ms: i64) -> bool {
        self.expiry_retry_after_ms
            .get(agent_id)
            .is_some_and(|after| *after > now_ms)
    }

    /// Records when Cloud may next be asked for `agent_id`'s expiry, or
    /// clears the pause once Cloud answered.
    pub(crate) fn record_expiry_check(&mut self, agent_id: &str, retry_after_ms: Option<i64>) {
        match retry_after_ms {
            Some(after) => {
                self.expiry_retry_after_ms
                    .insert(agent_id.to_owned(), after);
            }
            None => {
                self.expiry_retry_after_ms.remove(agent_id);
            }
        }
    }

    /// Records a later Cloud expiry for a joined Connect, when the session
    /// at `target` is still the credential `agent_id`.
    pub(crate) fn set_expiry(
        &mut self,
        target: &Target,
        agent_id: &str,
        expires_at: &str,
    ) -> std::io::Result<Option<ConnectSession>> {
        let key = target.key();
        let Some(session) = self.sessions.get_mut(&key) else {
            return Ok(None);
        };
        if session.agent_id != agent_id {
            return Ok(None);
        }
        let previous = std::mem::replace(&mut session.expires_at, expires_at.to_owned());
        let updated = session.clone();
        if let Err(error) = self.persist() {
            if let Some(session) = self.sessions.get_mut(&key) {
                session.expires_at = previous;
            }
            return Err(error);
        }
        Ok(Some(updated))
    }

    pub fn insert(&mut self, session: ConnectSession) -> std::io::Result<()> {
        crate::relay::request_log::mark_connect_credential(session.token.expose());
        let key = session.target.key();
        let now = Utc::now().timestamp_millis();
        self.claims.retain(|_, claim| claim.live(now));
        // The new seat's claim replaces the target's saved one only once
        // the whole change is saved.
        let replaced_claim = SavedClaim::of(&session)
            .filter(|claim| claim.live(now))
            .map(|claim| self.claims.insert(key.clone(), claim));
        // A join over the socket (a seat with no notice sender) undoes the
        // chat's earlier leave of that room; a notice's adoption never does.
        let cleared_leaves: Vec<(String, LeftSeat)> = if session.notice_sender_id.is_none() {
            self.left_keys(&session.target, &session.connect_id)
                .into_iter()
                .filter_map(|leave| self.left_seats.remove_entry(&leave))
                .collect()
        } else {
            Vec::new()
        };
        let previous = self.sessions.insert(key.clone(), session);
        let previous_attempt = self.join_attempts.remove(&key);
        if let Err(error) = self.persist() {
            self.left_seats.extend(cleared_leaves);
            match previous {
                Some(previous) => self.sessions.insert(key.clone(), previous),
                None => self.sessions.remove(&key),
            };
            match replaced_claim {
                Some(Some(claim)) => {
                    self.claims.insert(key.clone(), claim);
                }
                Some(None) => {
                    self.claims.remove(&key);
                }
                None => {}
            }
            if let Some(previous_attempt) = previous_attempt {
                self.join_attempts.insert(key, previous_attempt);
            }
            return Err(error);
        }
        Ok(())
    }

    /// The unexpired saved-chat claim of the seat `target` last joined, if
    /// any, whether or not its room is still open.
    pub(crate) fn claim_for(&mut self, target: &Target) -> Option<SavedClaim> {
        let now = Utc::now().timestamp_millis();
        let before = self.claims.len();
        self.claims.retain(|_, claim| claim.live(now));
        if self.claims.len() != before {
            let _ = self.persist();
        }
        self.claims.get(&target.key()).cloned().or_else(|| {
            // A seat saved before claims were kept apart.
            self.sessions
                .get(&target.key())
                .and_then(SavedClaim::of)
                .filter(|claim| claim.live(now))
        })
    }

    /// Removes `target`'s seat (only `agent_id`'s, when given) with its
    /// delivery ledger. `leave`: the chat left it with `connect leave`, so a
    /// seat adopted from a notice is recorded as left in the same write.
    pub(super) fn remove(
        &mut self,
        target: &Target,
        agent_id: Option<&str>,
        leave: bool,
    ) -> std::io::Result<Option<ConnectSession>> {
        let key = target.key();
        if agent_id.is_some_and(|agent_id| {
            self.sessions
                .get(&key)
                .is_none_or(|session| session.agent_id != agent_id)
        }) {
            return Ok(None);
        }
        let Some(removed) = self.sessions.remove(&key) else {
            return Ok(None);
        };
        let ledger_prefix = format!("{}:", removed.agent_id);
        let old_handled = self.handled.clone();
        let old_failures = self.failures.clone();
        let old_pending = self.pending.clone();
        let old_pending_delivery = self.pending_delivery.clone();
        let old_outcomes = self.outcomes.clone();
        self.handled
            .retain(|ledger, _| !ledger.starts_with(&ledger_prefix));
        self.failures
            .retain(|ledger, _| !ledger.starts_with(&ledger_prefix));
        self.pending
            .retain(|ledger, _| !ledger.starts_with(&ledger_prefix));
        self.pending_delivery
            .retain(|ledger, _| !ledger.starts_with(&ledger_prefix));
        self.outcomes
            .retain(|record| !record.ledger.starts_with(&ledger_prefix));
        let old_left_seats = self.left_seats.clone();
        if leave && removed.notice_sender_id.is_some() {
            let now = Utc::now().timestamp_millis();
            self.left_seats.retain(|_, left| left.kept(now));
            self.left_seats.insert(
                left_seat_key(target, removed.site(), &removed.connect_id),
                LeftSeat {
                    left_at_ms: now,
                    expires_at: removed.expires_at.clone(),
                },
            );
            self.bound_left_seats(CONNECT_LEAVES_BOUND);
        }
        if let Err(error) = self.persist() {
            self.left_seats = old_left_seats;
            self.sessions.insert(key, removed);
            self.handled = old_handled;
            self.failures = old_failures;
            self.pending = old_pending;
            self.pending_delivery = old_pending_delivery;
            self.outcomes = old_outcomes;
            return Err(error);
        }
        Ok(Some(removed))
    }

    /// Cancels terminal-queue handoffs before exposing a restarted core.
    /// Expired sessions are deliberately loaded above so their target and
    /// pending message ids remain available for this startup reconciliation.
    /// Startup reconciliation of joined sessions whose saved expiry passed
    /// while the core was stopped. A host may have extended the room
    /// meanwhile, and only Cloud knows, so no session is closed here: the
    /// first poll confirms each with Cloud (`Core::confirm_connect_expiry`)
    /// before it reads, injects or settles anything for it, and closes it,
    /// with the expired-room notice, only when Cloud says it is over, or when
    /// Cloud cannot answer and the session is past [`CONNECT_EXPIRY_GRACE_MS`].
    /// A session already past that grace has its unaccepted terminal handoffs
    /// cancelled now, so none becomes a turn before Cloud answers; their
    /// ledger entries stay, so a room Cloud says was extended gets them
    /// handed over again.
    pub(crate) fn reconcile_expired(&mut self, injector: &dyn crate::relay::inject::Injector) {
        let now = Utc::now().timestamp_millis();
        let expired: Vec<_> = self
            .sessions
            .values()
            .filter(|session| {
                DateTime::parse_from_rfc3339(&session.expires_at)
                    .map(|at| now - at.timestamp_millis() > CONNECT_EXPIRY_GRACE_MS)
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        for session in expired {
            for message_id in self.cancellable_pending_for(&session.agent_id) {
                injector.cancel_connect(&session.target, &message_id);
            }
        }
    }

    pub(super) fn observe_participant(&mut self, session: &ConnectSession, name: &str) {
        let Some(current) = self
            .sessions
            .get_mut(&session.target.key())
            .filter(|current| current.agent_id == session.agent_id)
        else {
            return;
        };
        if name.is_empty()
            || current.agent_name == name
            || current
                .participants
                .iter()
                .any(|participant| participant.agent_name == name)
            || current
                .observed_participants
                .iter()
                .any(|participant| participant == name)
        {
            return;
        }
        current.observed_participants.push(name.to_string());
        // For an injected delivery the handled-ledger write below persists
        // this same snapshot before ack. Keeping the observation in memory
        // lets an immediate reply work even if this advisory write fails.
        let _ = self.persist();
    }
}
