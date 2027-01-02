//! Local execution evidence for sessions.list. Independent of roster sharing,
//! transport admission and delivery. No prompts, request ids or input values
//! cross the bridge. Never infer execution from registration or message traffic.
pub(crate) mod hook;
use super::sessions::{DiscoveredSession, SessionPartition};
use super::state::WorkState;
use super::store::Target;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub(crate) const TTL: Duration = Duration::from_secs(30);

pub(crate) fn fresh(at: i64, now: i64) -> bool {
    at <= now && now.saturating_sub(at) < TTL.as_millis() as i64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "unknown"))]
pub enum SessionWorkState {
    Working,
    /// A turn is open, possibly blocked on an unobserved request.
    InProgress,
    WaitingForApproval,
    NeedsInput,
    Idle,
    Done,
    Interrupted,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "unknown"))]
pub enum SessionWorkSource {
    External,
    ClaudeRegistry,
    CodexRollout,
    Harness,
    PendingRequest,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionWorkStatus {
    pub state: SessionWorkState,
    pub source: SessionWorkSource,
    /// Last successful verification, not the time of the last user message.
    pub observed_at_ms: Option<i64>,
    pub stale: bool,
    /// A question to the session's person is open: an escalation, which may
    /// outlive its tool call, or one its agent ended a turn with, where
    /// Relay can tell. Only blocking requests also change state. Omitted
    /// when no question is known to be waiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_pending_question: Option<bool>,
    /// Semantic changes only. Scoped to the lifetime of this core.
    pub revision: u64,
}

use SessionWorkSource as Source;
use SessionWorkState as State;

impl State {
    pub(crate) fn harness(work: WorkState) -> Self {
        match work {
            WorkState::Working => Self::InProgress,
            WorkState::Idle => Self::Idle,
            WorkState::Completed => Self::Done,
            // A generic wait can also be a provider-side condition.
            WorkState::Waiting | WorkState::Unknown => Self::Unknown,
        }
    }
}

/// An adapter returns a fresh observation, never prompts or delivery authority.
/// Built with [`WorkObservation::new`], so a later field breaks no adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorkObservation {
    pub state: SessionWorkState,
    pub source: SessionWorkSource,
    /// A turn ended with a question to the session's person that is still
    /// open. Independent of `state`: another agent's message can start the
    /// next turn first. `false` also when the adapter cannot tell.
    pub asked: bool,
}

impl WorkObservation {
    pub fn new(state: SessionWorkState, source: SessionWorkSource) -> Self {
        Self {
            state,
            source,
            asked: false,
        }
    }

    pub fn asking(mut self, asked: bool) -> Self {
        self.asked = asked;
        self
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Requests {
    pub approval: bool,
    pub input: bool,
}

impl Requests {
    pub(crate) fn add(&mut self, approval: bool) {
        if approval {
            self.approval = true
        } else {
            self.input = true
        }
    }

    fn for_target(target: &Target) -> Self {
        super::harness::sessions::facet(SessionPartition::for_target(target))
            .map(|provider| provider.pending(target))
            .unwrap_or_default()
    }

    fn state(self) -> Option<State> {
        if self.approval {
            Some(State::WaitingForApproval)
        } else if self.input {
            Some(State::NeedsInput)
        } else {
            None
        }
    }
}

/// One incarnation of a discovered target. An old worker cannot update a
/// disappeared/reappeared session. Samples are ordered by launch, never wall time.
struct Entry {
    holder: Option<crate::relay::contract::agents::SessionHolder>,
    owner: Option<(i32, Option<String>)>,
    epoch: u64,
    verified: Option<(Instant, i64)>,
    sample: Option<(Instant, i64, WorkObservation)>,
    last: Option<SessionWorkStatus>,
}

#[derive(Default)]
pub(crate) struct WorkBook {
    entries: HashMap<Target, Entry>,
    revision: u64,
}

pub(crate) struct Batch {
    targets: Vec<(Target, u64)>,
    started: Instant,
    at_ms: i64,
}

impl Batch {
    pub fn started_ms(&self) -> i64 {
        self.at_ms
    }
    pub fn targets(&self) -> Vec<Target> {
        self.targets.iter().map(|(t, _)| t.clone()).collect()
    }
}

impl WorkBook {
    /// Called under the presentation lock after filtering scope and fleet ownership.
    #[cfg(test)]
    pub fn reconcile(
        &mut self,
        rows: &[DiscoveredSession],
        partition: SessionPartition,
        ok: bool,
    ) -> Option<Batch> {
        self.reconcile_with_owners(rows, partition, ok, &HashMap::new())
    }

    pub fn reconcile_with_owners(
        &mut self,
        rows: &[DiscoveredSession],
        partition: SessionPartition,
        ok: bool,
        owners: &super::sessions::SessionOwners,
    ) -> Option<Batch> {
        let started = Instant::now();
        let at_ms = super::state::now_ms();
        let mut targets = Vec::new();
        // A provider can observe local execution independently of messaging.
        // Exclude only rows that have fallen out of discovery (including hidden ones).
        let eligible: HashMap<_, _> = rows.iter().map(|r| (&r.target, r.holder)).collect();
        self.entries.retain(|t, _| eligible.contains_key(t));
        for (t, holder) in eligible.into_iter().filter(|(t, _)| partition.contains(t)) {
            let owner = owners.get(t);
            let entry = match self.entries.entry(t.clone()) {
                std::collections::hash_map::Entry::Occupied(mut occupied) => {
                    let existing = occupied.get();
                    if existing.holder != holder || existing.owner.as_ref() != owner {
                        // Revoking the epoch also invalidates any read still in flight.
                        self.revision += 1;
                        occupied.insert(Entry {
                            holder,
                            owner: owner.cloned(),
                            epoch: self.revision,
                            verified: None,
                            sample: None,
                            last: None,
                        });
                    }
                    occupied.into_mut()
                }
                std::collections::hash_map::Entry::Vacant(vacant) => {
                    self.revision += 1;
                    vacant.insert(Entry {
                        holder,
                        owner: owner.cloned(),
                        epoch: self.revision,
                        verified: None,
                        sample: None,
                        last: None,
                    })
                }
            };
            if ok {
                entry.verified = Some((started, at_ms));
                targets.push((t.clone(), entry.epoch));
            } else {
                // Invalidate outstanding reads even if discovery later recovers.
                self.revision += 1;
                entry.epoch = self.revision;
                entry.verified = None;
                entry.sample = None;
            }
        }
        (!targets.is_empty()).then(|| Batch {
            targets,
            started,
            at_ms,
        })
    }

    #[cfg(test)]
    pub fn apply(&mut self, batch: Batch, observations: HashMap<Target, WorkObservation>) {
        let at = batch.at_ms;
        self.apply_timed(batch, |target| {
            observations.get(target).copied().map(|v| (at, v))
        });
    }

    pub fn apply_samples(
        &mut self,
        batch: Batch,
        samples: HashMap<Target, (i64, WorkObservation)>,
    ) {
        self.apply_timed(batch, |target| samples.get(target).copied())
    }

    pub fn apply_timed(
        &mut self,
        batch: Batch,
        read: impl Fn(&Target) -> Option<(i64, WorkObservation)>,
    ) {
        for (target, epoch) in batch.targets {
            let Some(entry) = self.entries.get_mut(&target) else {
                continue;
            };
            if entry.epoch != epoch
                || entry
                    .sample
                    .is_some_and(|(start, _, _)| start >= batch.started)
            {
                continue;
            }
            let (at, observation) = read(&target).unwrap_or((
                batch.at_ms,
                WorkObservation::new(State::Unknown, Source::Unknown),
            ));
            entry.sample = Some((batch.started, at, observation));
        }
    }

    #[cfg(test)]
    pub fn snapshot(
        &mut self,
        harness: &HashMap<Target, (State, i64)>,
    ) -> HashMap<Target, SessionWorkStatus> {
        self.snapshot_with_questions(harness, &HashMap::new())
    }

    pub fn snapshot_with_questions(
        &mut self,
        harness: &HashMap<Target, (State, i64)>,
        questions: &HashMap<Target, super::question::PendingQuestion>,
    ) -> HashMap<Target, SessionWorkStatus> {
        let now = Instant::now();
        let at_ms = super::state::now_ms();
        let mut result = HashMap::new();
        for (target, entry) in &mut self.entries {
            let mut requests = Requests::for_target(target);
            let question = questions.get(target);
            requests.input |= question.is_some_and(|q| q.blocking);
            let mut status = entry.resolve(now, at_ms, requests, harness.get(target).copied());
            if !status.stale && (question.is_some() || entry.asked(now, at_ms)) {
                status.has_pending_question = Some(true);
            }
            let revision = match entry.last {
                Some(old)
                    if old.has_pending_question == status.has_pending_question
                        && (old.state, old.source, old.stale)
                            == (status.state, status.source, status.stale) =>
                {
                    old.revision
                }
                _ => {
                    self.revision += 1;
                    self.revision
                }
            };
            status.revision = revision;
            entry.last = Some(status);
            result.insert(target.clone(), status);
        }
        result
    }
}

impl Entry {
    /// Whether a fresh, unambiguous sample says a question is open.
    fn asked(&self, now: Instant, at_ms: i64) -> bool {
        self.sample.is_some_and(|(start, ts, sample)| {
            sample.asked
                && sample.state != State::Unknown
                && now.saturating_duration_since(start) < TTL
                && fresh(ts, at_ms)
        })
    }

    fn resolve(
        &self,
        now: Instant,
        at_ms: i64,
        requests: Requests,
        harness: Option<(State, i64)>,
    ) -> SessionWorkStatus {
        let mut result = SessionWorkStatus {
            state: State::Unknown,
            source: Source::Unknown,
            observed_at_ms: None,
            stale: false,
            has_pending_question: None,
            revision: 0,
        };
        // Some platforms suspend their monotonic clock across sleep.
        let expired =
            |(start, ts)| now.saturating_duration_since(start) >= TTL || !fresh(ts, at_ms);
        if self.verified.is_none_or(expired) {
            result.stale = true;
            return result;
        }
        // Recompute the entire set. A completion cannot clear an unanswered
        // request; cancelling one request immediately reveals the next reason.
        if let Some(state) = requests.state() {
            result.state = state;
            result.source = Source::PendingRequest;
            result.observed_at_ms = Some(at_ms);
            return result;
        }
        if let Some((start, ts, s)) = self.sample {
            result.stale = expired((start, ts));
            result.observed_at_ms = (s.source != Source::Unknown).then_some(ts);
            result.source = s.source;
            if !result.stale && s.state != State::Unknown {
                result.state = s.state;
                return result;
            }
        }
        if let Some((state, ts)) = harness {
            result.source = Source::Harness;
            result.observed_at_ms = Some(ts);
            result.stale = false;
            result.state = state;
        }
        result
    }
}

#[cfg(test)]
mod tests;
