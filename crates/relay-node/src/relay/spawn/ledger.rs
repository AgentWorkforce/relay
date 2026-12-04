//! What a core holds in memory about its spawned agents: places being
//! reserved or starting, each agent's evidence, the node's last contact and
//! the places reclaimed.

use super::invoke::SpawnError;
use super::lifecycle::{self, AgentRecord, NodeSeen};
use super::node::{NodeInfo, NodeLink};
use super::observe::{Observe, RegistryObserver};
use super::session_ref;
use super::wire::{InventoryAgent, Reclaimed, SpawnFailure, SpawnRequest};
use crate::relay::daemon::Core;
use crate::relay::harness::{HarnessContext, Registry};
use crate::relay::state::{SpawnSlots, SpawnState, SpawnedAgentState};
use crate::relay::store::{Registration, Store};
use chrono::Utc;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Instant;
use tokio::sync::Notify;

/// How long a session socket request with no registration waits while a
/// spawn saves one (`Core::once_spawns_save`).
pub const SPAWN_SAVE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// What this core knows of its spawned agents beyond the store: places
/// being reserved, each agent's evidence, the node's last heartbeat, and
/// places reclaimed. In memory: a restarted core observes everything again
/// before it reclaims anything.
#[derive(Default)]
pub(crate) struct Ledger {
    pub(super) state: Mutex<LedgerState>,
    /// Orders a local carryover's real save and all evidence/memo transfers.
    /// Distinct from state: alias work must never run under the state mutex.
    pub(super) carryovers: Mutex<()>,
    pub(super) changed: Arc<Notify>,
    observer: Mutex<Option<Arc<dyn Observe>>>,
    pub(super) actions: super::actions::ActionLocks,
    /// Whether the node is claimed for the signed-in person (`claim`).
    claim: Mutex<super::claim::Memory>,
    /// Notified to check the claim at once.
    pub(super) claim_now: Arc<Notify>,
    /// Results the spawn node still owes Relaycast, kept across its
    /// connections and restarts.
    pub(super) results: Arc<Mutex<super::node::Results>>,
}

/// A released agent listed until its release result is sent.
pub(super) struct Releasing {
    pub(super) listed: (String, InventoryAgent),
    pub(super) since: Instant,
}

/// One actual observation's identity, invalidated by a later observation,
/// owned retirement or an explicit same-invocation node carryover.
#[derive(Clone)]
pub(super) struct ObservationTicket {
    pub(super) scope: super::SpawnStopScope,
    marker: Arc<()>,
    // A process followed and actually saved by this observation, but whose
    // replacement sample has not yet published. Evidence only, never authority.
    predecessor: Option<super::SpawnStopScope>,
}

/// A positively observed end kept only while its existing reclaimed entry is
/// retained. This is projection/notice progress, never a new cleanup authority.
#[derive(Clone)]
pub(super) struct RetainedExit {
    scope: super::SpawnStopScope,
    record: AgentRecord,
    pending: Option<bool>,
}

#[derive(Default)]
pub(super) struct LedgerState {
    /// Invocations holding a place while they start.
    pub(super) reserved: BTreeSet<String>,
    /// Agents Relaycast registered whose launch has not finished, by
    /// invocation, with their node: listed in inventory until saved, so
    /// Relaycast never takes one still starting for missing.
    pub(super) starting: BTreeMap<String, (String, InventoryAgent)>,
    /// Agents released here whose release result has not been sent yet, by
    /// release invocation: listed in inventory until it is, so Relaycast
    /// completes the release rather than first taking the ended agent for
    /// missing, which fails it (`release`). No longer than a result is kept
    /// for sending (`RESULT_KEEP`).
    pub(super) releasing: BTreeMap<String, Releasing>,
    pub(super) failed: BTreeMap<String, super::failed::Cleanup>,
    /// Confirmed-absent owners whose exact local teardown still needs a
    /// fresh Store/launch decision. Never serialized or restored on restart;
    /// unreadable/reattached owners may retain these tuples for this Core's life.
    pub(super) absent_cleanups: Vec<Registration>,
    /// One tracked absent-teardown producer; queue polling never waits for it.
    pub(super) cleaning_absent: bool,
    /// Running agents a restart found whose registration the store could
    /// not take yet, by invocation: listed and holding their place until
    /// saved (`recover`).
    pub(super) unsaved: BTreeMap<String, super::recover::Unsaved>,
    /// Attempts whose unanswered register is being settled, by invocation
    /// and session id: one settler at a time (`unanswered`).
    pub(super) settling: BTreeSet<(String, String)>,
    /// Agents a spawn took over (`agent.recover`), with the invocation
    /// that took each over: another attempt's settling never takes them
    /// off the node. Dropped when the takeover fails or goes unanswered.
    pub(super) adopted: BTreeMap<String, String>,
    /// Agents being taken off the node (`agent.deregister`) without an
    /// answer yet, with how many such requests each has: never taken over
    /// meanwhile, as a deregistration may land after the takeover.
    pub(super) deregistering: BTreeMap<String, usize>,
    /// Agents whose `agent.deregister` lost its connection before an
    /// answer, so it may have landed or not: never taken over until a
    /// later one for the agent is confirmed.
    pub(super) deregister_lost: BTreeSet<String>,
    pub(super) agents: HashMap<String, AgentRecord>,
    /// Actual observation scopes recorded with AgentRecord under this mutex.
    /// Competing observations accumulate until owned retirement; an older
    /// in-flight observation cannot erase evidence of a newer invocation.
    pub(super) observed_spawn_scopes: HashMap<String, Vec<super::SpawnStopScope>>,
    /// Generation of the name-keyed lifecycle record and reclaimed entry.
    /// Missing bindings are unknown, never permission to delete by name.
    pub(super) record_spawn_scopes: HashMap<String, super::SpawnStopScope>,
    pub(super) reclaimed_spawn_scopes: HashMap<String, super::SpawnStopScope>,
    // Bounded by the same exact entries as reclaimed (RECLAIMED_KEPT), not
    // historical scope count. Restart/eviction conservatively loses this cache.
    retained_exits: HashMap<String, RetainedExit>,
    /// Exited was recorded, but its asynchronous end bookkeeping has not
    /// settled. Bound to the full spawn, not the short observation ticket.
    pub(super) unfinished_ends: HashMap<String, (super::SpawnStopScope, bool)>,
    observation_tickets: Vec<ObservationTicket>,
    pub(super) node: Option<NodeSeen>,
    pub(super) observing: bool,
    pub(super) observed: Option<Instant>,
    /// Free places as last advertised.
    pub(super) advertised_free: Option<u32>,
    /// Existing, non-home spawn folders prepared on the blocking pool before
    /// an advertisement. Heartbeat serialization only reads this cache.
    pub(super) recent_folders: Vec<String>,
    /// One background filesystem refresh at a time. A stalled mount must not
    /// accumulate blocking tasks on every heartbeat.
    pub(super) refreshing_folders: bool,
    pub(super) reclaimed: VecDeque<Reclaimed>,
    /// Agents being taken over (`handover`), each with whether it is to
    /// be stopped at once, in the middle of a turn, and its answer.
    pub(super) taking_over: HashMap<String, super::handover::TakingOver>,
    /// Spawned agents whose owner metadata is being published (`credit`).
    pub(super) crediting: BTreeSet<String>,
    /// Spawned agents left uncredited for good this run, by agent id: gone
    /// from Relaycast, credited to someone else there, or with no key to
    /// write with (`credit`). Asked again after a restart.
    pub(super) uncredited: BTreeSet<String>,
}

impl LedgerState {
    pub(super) fn trim_retained_exits(&mut self) {
        self.retained_exits.retain(|name, saved| {
            self.reclaimed_spawn_scopes.get(name) == Some(&saved.scope)
                && self.reclaimed.iter().any(|entry| entry.name == *name)
        });
    }

    pub(super) fn retain_pruned_exit(&mut self, scope: &super::SpawnStopScope) {
        if self.record_spawn_scopes.get(&scope.name) != Some(scope)
            || self.reclaimed_spawn_scopes.get(&scope.name) != Some(scope)
            || !self.reclaimed.iter().any(|entry| entry.name == scope.name)
        {
            return;
        }
        let Some(record) = self
            .agents
            .get(&scope.name)
            .filter(|record| !record.holds_slot())
        else {
            return;
        };
        let pending = self
            .unfinished_ends
            .get(&scope.name)
            .filter(|(held, _)| held == scope)
            .map(|(_, turn)| *turn);
        self.retained_exits.insert(
            scope.name.clone(),
            RetainedExit {
                scope: scope.clone(),
                record: record.clone(),
                pending,
            },
        );
        self.trim_retained_exits();
    }

    pub(super) fn begin_observation(&mut self, scope: super::SpawnStopScope) -> ObservationTicket {
        // The canonical record is keyed by name. A newer observation of
        // any generation for that name supersedes publication authority;
        // historical competing scopes remain in observed_spawn_scopes.
        // Preserve exact pending follow evidence across a fresh pass for the
        // same saved scope. The new marker still invalidates old publication.
        let predecessor = self
            .observation_tickets
            .iter()
            .find(|held| held.scope == scope)
            .and_then(|held| held.predecessor.clone());
        self.observation_tickets
            .retain(|old| old.scope.name != scope.name);
        let ticket = ObservationTicket {
            scope,
            marker: Arc::new(()),
            predecessor,
        };
        self.observation_tickets.push(ticket.clone());
        ticket
    }

    #[cfg(test)]
    pub(super) fn current_observation_for_test(
        &self,
        scope: &super::SpawnStopScope,
    ) -> Option<ObservationTicket> {
        // Read the actual in-flight identity. Unlike record_tickets, this
        // accessor never mints/replaces publication authority.
        self.observation_tickets
            .iter()
            .find(|ticket| &ticket.scope == scope)
            .cloned()
    }

    pub(super) fn observation_current(&self, ticket: &ObservationTicket) -> bool {
        self.observation_tickets
            .iter()
            .any(|held| held.scope == ticket.scope && Arc::ptr_eq(&held.marker, &ticket.marker))
    }

    // Pruning retires publication authority only. Historical observed scopes
    // and reclaimed cleanup evidence deliberately remain separate.
    pub(super) fn retire_observation_ticket(&mut self, ticket: &ObservationTicket) {
        self.observation_tickets.retain(|held| {
            held.scope != ticket.scope || !Arc::ptr_eq(&held.marker, &ticket.marker)
        });
    }

    /// A process found by this exact observation is its own verified progress.
    /// Never relabel another observation or a competing lifecycle record.
    pub(super) fn advance_observation(
        &mut self,
        ticket: &ObservationTicket,
        scope: super::SpawnStopScope,
    ) -> Option<ObservationTicket> {
        if !self.observation_current(ticket)
            || self
                .observation_tickets
                .iter()
                .any(|held| held.scope == scope && !Arc::ptr_eq(&held.marker, &ticket.marker))
        {
            return None;
        }
        let held = self
            .observation_tickets
            .iter_mut()
            .find(|held| held.scope == ticket.scope && Arc::ptr_eq(&held.marker, &ticket.marker))?;
        if held.predecessor.is_none() {
            held.predecessor = Some(ticket.scope.clone());
        }
        held.scope = scope.clone();
        let next = held.clone();
        // Advancing the in-flight ticket is not publication of a new
        // process sample. Keep lifecycle, reclaimed and pending-end bindings
        // on the old process until bind_observation publishes the new one.
        Some(next)
    }

    pub(super) fn record_tickets(&mut self) -> Vec<ObservationTicket> {
        let scopes: Vec<_> = self.record_spawn_scopes.values().cloned().collect();
        scopes
            .into_iter()
            .filter_map(|scope| {
                // A pruning snapshot must not invalidate a newer generation's
                // in-flight observation just to reconstruct an old record ticket.
                match self
                    .observation_tickets
                    .iter()
                    .find(|held| held.scope.name == scope.name)
                {
                    Some(held) => (held.scope == scope).then(|| held.clone()),
                    None => Some(self.begin_observation(scope)),
                }
            })
            .collect()
    }

    pub(super) fn bind_observation(
        &mut self,
        ticket: &ObservationTicket,
        process: crate::relay::state::ProcessLiveness,
    ) -> bool {
        if !self.observation_current(ticket) {
            return false;
        }
        if self.record_spawn_scopes.get(&ticket.scope.name) != Some(&ticket.scope) {
            // Absence pruning can remove the record while retaining its
            // reclaimed entry. Publication still needs that exact predecessor.
            let record = self.record_spawn_scopes.get(&ticket.scope.name).cloned();
            let reclaimed_only = record.is_none();
            let old =
                record.or_else(|| self.reclaimed_spawn_scopes.get(&ticket.scope.name).cloned());
            if let Some(old) = old {
                if old.same_invocation(&ticket.scope)
                    && self.reclaimed_spawn_scopes.get(&ticket.scope.name) == Some(&old)
                {
                    // No record remains to preserve its known exit. Unknown
                    // cannot replace that sole evidence with a fresh record;
                    // a later Running or Exited sample may publish normally.
                    if reclaimed_only && process == crate::relay::state::ProcessLiveness::Unknown {
                        return false;
                    }
                    let resumes_exact_exit = process
                        == crate::relay::state::ProcessLiveness::Exited
                        && old == ticket.scope
                        && self
                            .retained_exits
                            .get(&ticket.scope.name)
                            .is_some_and(|saved| saved.scope == ticket.scope);
                    if !resumes_exact_exit {
                        self.reclaimed.retain(|r| r.name != ticket.scope.name);
                        self.reclaimed_spawn_scopes.remove(&ticket.scope.name);
                    }
                }
            }
            // A same-full-scope known sample resumes the actual end episode,
            // including notice and pending cleanup progress. Unknown never
            // publishes a synthetic record: record_for may only project its
            // retained exact positive end. Different scopes cannot borrow it.
            let retained = self
                .retained_exits
                .get(&ticket.scope.name)
                .filter(|saved| saved.scope == ticket.scope)
                .cloned();
            self.unfinished_ends.remove(&ticket.scope.name);
            if let Some(saved) = retained {
                if let Some(turn) = saved.pending {
                    self.unfinished_ends
                        .insert(ticket.scope.name.clone(), (ticket.scope.clone(), turn));
                }
                self.agents.insert(ticket.scope.name.clone(), saved.record);
            } else {
                self.agents
                    .insert(ticket.scope.name.clone(), AgentRecord::default());
            }
            self.retained_exits.remove(&ticket.scope.name);
            self.record_spawn_scopes
                .insert(ticket.scope.name.clone(), ticket.scope.clone());
        }
        let scopes = self
            .observed_spawn_scopes
            .entry(ticket.scope.name.clone())
            .or_default();
        if let Some(old) = ticket
            .predecessor
            .as_ref()
            .filter(|old| **old != ticket.scope && old.same_invocation(&ticket.scope))
        {
            // Only this exact, verified follow predecessor is superseded by
            // successful publication. Keep genuine competing observations.
            scopes.retain(|scope| scope != old);
        }
        if !scopes.contains(&ticket.scope) {
            scopes.push(ticket.scope.clone());
        }
        if let Some(held) = self
            .observation_tickets
            .iter_mut()
            .find(|held| held.scope == ticket.scope && Arc::ptr_eq(&held.marker, &ticket.marker))
        {
            held.predecessor = None;
        }
        true
    }

    pub(super) fn record_for(&self, registration: &Registration) -> Option<&AgentRecord> {
        let scope = super::SpawnStopScope::of(registration)?;
        if self.record_spawn_scopes.get(&registration.name) == Some(&scope) {
            return self.agents.get(&registration.name);
        }
        // No active/newer name-keyed binding may be shadowed by retained exit.
        if self.record_spawn_scopes.contains_key(&registration.name)
            || self.agents.contains_key(&registration.name)
        {
            return None;
        }
        self.retained_exits
            .get(&registration.name)
            .filter(|saved| {
                saved.scope == scope
                    && self.reclaimed_spawn_scopes.get(&registration.name) == Some(&scope)
            })
            .map(|saved| &saved.record)
    }

    pub(super) fn retire_observed_scope(&mut self, scope: &super::SpawnStopScope) {
        // Actual name-keyed records and active observations require the
        // complete scope, including process and takeover. An old teardown
        // cannot erase a newer binding of even the same immutable invocation.
        let record = self.record_spawn_scopes.get(&scope.name);
        let reclaimed = self.reclaimed_spawn_scopes.get(&scope.name);
        let exact_binding = record == Some(scope) || reclaimed == Some(scope);
        let no_newer_binding = record.is_none_or(|held| held == scope)
            && reclaimed.is_none_or(|held| held == scope)
            && (!self.agents.contains_key(&scope.name) || record == Some(scope))
            && (!self.reclaimed.iter().any(|held| held.name == scope.name)
                || reclaimed == Some(scope));
        let no_competing_active = !self
            .observation_tickets
            .iter()
            .any(|held| held.scope.same_invocation(scope) && held.scope != *scope);
        // Only retirement of the exact currently bound invocation may retire
        // its historical pre-takeover memos. Otherwise remove the exact old
        // tuple only; unknown or newer evidence keeps its veto.
        let retire_history = exact_binding && no_newer_binding && no_competing_active;
        self.observation_tickets.retain(|held| held.scope != *scope);
        if self
            .unfinished_ends
            .get(&scope.name)
            .is_some_and(|(held, _)| held == scope)
        {
            self.unfinished_ends.remove(&scope.name);
        }
        if self.record_spawn_scopes.get(&scope.name) == Some(scope) {
            self.agents.remove(&scope.name);
            self.record_spawn_scopes.remove(&scope.name);
        }
        if self.reclaimed_spawn_scopes.get(&scope.name) == Some(scope) {
            self.reclaimed.retain(|held| held.name != scope.name);
            self.reclaimed_spawn_scopes.remove(&scope.name);
        }
        if let Some(scopes) = self.observed_spawn_scopes.get_mut(&scope.name) {
            scopes.retain(|held| held != scope && !(retire_history && held.same_invocation(scope)));
            if scopes.is_empty() {
                self.observed_spawn_scopes.remove(&scope.name);
            }
        }
        self.absent_cleanups.retain(|held| {
            super::SpawnStopScope::of(held).is_none_or(|held| {
                held != *scope && !(retire_history && held.same_invocation(scope))
            })
        });
        self.trim_retained_exits();
    }

    /// The actual saved takeover retires only the precise binding it
    /// superseded. Equal invocation alone cannot erase another process or
    /// historical scope, and this never publishes a new process sample.
    pub(super) fn note_saved_takeover(&mut self, before: &Registration, after: &Registration) {
        let (Some(old), Some(new)) = (
            super::SpawnStopScope::of(before),
            super::SpawnStopScope::of(after),
        ) else {
            return;
        };
        let mut expected = old.clone();
        expected.process = None;
        expected.taken_over_at = new.taken_over_at.clone();
        if old.taken_over_at.is_some() || new.taken_over_at.is_none() || expected != new {
            return;
        }
        self.observation_tickets
            .retain(|ticket| ticket.scope != old);
        if let Some(scopes) = self.observed_spawn_scopes.get_mut(&old.name) {
            scopes.retain(|scope| scope != &old);
            if scopes.is_empty() {
                self.observed_spawn_scopes.remove(&old.name);
            }
        }
        if self.record_spawn_scopes.get(&old.name) == Some(&old) {
            self.agents.remove(&old.name);
            self.record_spawn_scopes.remove(&old.name);
        }
        if self.reclaimed_spawn_scopes.get(&old.name) == Some(&old) {
            self.reclaimed.retain(|r| r.name != old.name);
            self.reclaimed_spawn_scopes.remove(&old.name);
        }
        if self
            .unfinished_ends
            .get(&old.name)
            .is_some_and(|(scope, _)| scope == &old)
        {
            self.unfinished_ends.remove(&old.name);
        }
        self.absent_cleanups
            .retain(|held| super::SpawnStopScope::of(held).as_ref() != Some(&old));
        self.trim_retained_exits();
    }

    /// Only a successful fresh Store carryover can supersede a node label.
    /// Keep every other identity/process/takeover distinction and alias memo.
    pub(super) fn carry_observed_scope(&mut self, before: &Registration, after: &Registration) {
        let (Some(old), Some(new)) = (
            super::SpawnStopScope::of(before),
            super::SpawnStopScope::of(after),
        ) else {
            return;
        };
        let mut translated = old.clone();
        translated.node = new.node.clone();
        if translated != new {
            return;
        }
        self.observation_tickets
            .retain(|held| !held.scope.same_invocation(&old));
        if let Some(scopes) = self.observed_spawn_scopes.get_mut(&old.name) {
            for scope in scopes.iter_mut().filter(|held| held.same_invocation(&old)) {
                scope.node = new.node.clone();
            }
            let mut unique = Vec::new();
            for scope in scopes.drain(..) {
                if !unique.contains(&scope) {
                    unique.push(scope);
                }
            }
            *scopes = unique;
        }
        for binding in [
            &mut self.record_spawn_scopes,
            &mut self.reclaimed_spawn_scopes,
        ] {
            if let Some(scope) = binding
                .get_mut(&old.name)
                .filter(|held| held.same_invocation(&old))
            {
                scope.node = new.node.clone();
            }
        }
        if let Some(saved) = self.retained_exits.get_mut(&old.name) {
            if saved.scope.same_invocation(&old) {
                saved.scope.node = new.node.clone();
            }
        }
        if let Some((scope, _)) = self.unfinished_ends.get_mut(&old.name) {
            if scope.same_invocation(&old) {
                scope.node = new.node.clone();
            }
        }
        for memo in &mut self.absent_cleanups {
            if super::SpawnStopScope::of(memo).is_some_and(|held| held.same_invocation(&old)) {
                if let (Some(held), Some(carried)) = (memo.spawn.as_mut(), after.spawn.as_ref()) {
                    held.node_id = carried.node_id.clone();
                    held.node_name = carried.node_name.clone();
                }
            }
        }
    }

    pub(super) fn captured_absent_spawn_matches(&self, captured: &Registration) -> bool {
        let Some(scope) = super::SpawnStopScope::of(captured) else {
            return false;
        };
        let observed = self.observed_spawn_scopes.get(&captured.name);
        if observed.is_some_and(|scopes| scopes.iter().any(|held| held != &scope)) {
            return false;
        }
        // A record without its generation cannot prove that a deferred old
        // cleanup owns it. Do not infer identity from equal lifecycle values.
        let has_agent = self.agents.contains_key(&captured.name);
        let has_reclaimed = self.reclaimed.iter().any(|r| r.name == captured.name);
        if (has_agent && self.record_spawn_scopes.get(&captured.name) != Some(&scope))
            || (has_reclaimed && self.reclaimed_spawn_scopes.get(&captured.name) != Some(&scope))
        {
            return false;
        }
        let has_record = has_agent || has_reclaimed;
        if has_record && observed.is_none_or(|scopes| scopes.is_empty()) {
            return false;
        }
        if self
            .reclaimed
            .iter()
            .any(|r| r.name == captured.name && r.agent_id != captured.agent_id)
        {
            return false;
        }
        !self
            .starting
            .values()
            .any(|(_, a)| a.name == captured.name && a.invocation_id != scope.invocation)
            && !self.unsaved.values().any(|e| {
                e.listed.1.name == captured.name && e.listed.1.invocation_id != scope.invocation
            })
            && !self.releasing.values().any(|e| {
                e.listed.1.name == captured.name && e.listed.1.invocation_id != scope.invocation
            })
    }

    /// Claims `agent_id` for one more `agent.deregister`.
    pub(super) fn claim_deregistering(&mut self, agent_id: &str) {
        *self.deregistering.entry(agent_id.to_string()).or_default() += 1;
    }

    /// Whether `agent_id` has a deregistration outstanding or lost.
    pub(super) fn is_deregistering(&self, agent_id: &str) -> bool {
        self.deregistering.contains_key(agent_id) || self.deregister_lost.contains(agent_id)
    }

    /// Gives back one claim to `agent_id`, answered or never sent.
    pub(super) fn release_deregistering(&mut self, agent_id: &str) {
        if let Some(pending) = self.deregistering.get_mut(agent_id) {
            *pending -= 1;
            if *pending == 0 {
                self.deregistering.remove(agent_id);
            }
        }
    }

    /// Whether the agent holds a place. One never observed does, as any
    /// agent not seen to have ended.
    pub(super) fn holds_slot(&self, registration: &Registration) -> bool {
        self.record_for(registration)
            .is_none_or(AgentRecord::holds_slot)
    }
}

impl Ledger {
    /// The ledger's state; a lock poisoned by a panic elsewhere still
    /// gives it, as every change to it is complete when made.
    pub(super) fn lock(&self) -> MutexGuard<'_, LedgerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Publication already holds the Store file lock. Never wait here:
    /// another ledger owner may be waiting on that Store's cached mutex.
    pub(super) fn try_lock(&self) -> Option<MutexGuard<'_, LedgerState>> {
        match self.state.try_lock() {
            Ok(state) => Some(state),
            Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// The claim, as `lock` gives the state.
    pub(super) fn memory(&self) -> MutexGuard<'_, super::claim::Memory> {
        self.claim.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn set_observer(&self, observer: Arc<dyn Observe>) {
        *self.observer.lock().unwrap_or_else(|e| e.into_inner()) = Some(observer);
    }
}

/// One ledger per core, by its app data folder. (Kept here rather than as a
/// `Core` field so `relay::spawn` stays self-contained.)
pub(super) static LEDGERS: LazyLock<Mutex<HashMap<PathBuf, Arc<Ledger>>>> =
    LazyLock::new(Default::default);

/// A place held while a spawn starts; given back when dropped.
pub(super) struct Reservation {
    ledger: Arc<Ledger>,
    invocation_id: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.ledger.lock().reserved.remove(&self.invocation_id);
    }
}

/// An agent registered on the node while it launches; forgotten when
/// dropped, by which time it is saved or has failed.
pub(super) struct Starting {
    pub(super) ledger: Arc<Ledger>,
    pub(super) invocation_id: String,
}

impl Drop for Starting {
    fn drop(&mut self) {
        self.ledger.lock().starting.remove(&self.invocation_id);
    }
}

impl Core {
    /// `read` from the store, waiting up to [`SPAWN_SAVE_WAIT`] while it
    /// finds nothing and a spawn is between registering its agent and
    /// saving it: a spawned agent can run its first message's report
    /// command before its launch is confirmed and saved.
    pub(crate) async fn once_spawns_save<T>(
        &self,
        read: impl Fn(&Store) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + SPAWN_SAVE_WAIT;
        loop {
            let found = self.store.read(&read);
            let starting = !self.ledger().lock().starting.is_empty();
            if found.is_some() || !starting || Instant::now() >= deadline {
                return found;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    pub(crate) fn ledger(&self) -> Arc<Ledger> {
        LEDGERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(self.config.app_data_dir.clone())
            .or_default()
            .clone()
    }

    /// Serializes an app-initiated end with spawn, release and take-over
    /// work for the same agent without exposing the ledger's guard type.
    pub(crate) async fn lock_spawn_action(&self, name: &str) -> impl Drop {
        self.ledger()
            .actions
            .get(format!("agent/{name}"))
            .lock_owned()
            .await
    }

    pub(super) fn observer(&self) -> Arc<dyn Observe> {
        let ledger = self.ledger();
        let mut observer = ledger.observer.lock().unwrap_or_else(|e| e.into_inner());
        observer
            .get_or_insert_with(|| {
                Arc::new(RegistryObserver(Registry::builtin(&HarnessContext::local(
                    &self.config.env,
                    &self.config.home,
                    &self.config.app_data_dir,
                ))))
            })
            .clone()
    }

    pub(super) fn slots_in(&self, state: &LedgerState, spawned: &[Registration]) -> SpawnSlots {
        let held = spawned.iter().filter(|r| state.holds_slot(r)).count() + state.unsaved.len();
        let held = held as u32;
        // A spawn already saved holds its place as a registration until its
        // reservation is dropped: counted once.
        let saved: BTreeSet<&str> = spawned
            .iter()
            .filter_map(|r| r.spawn.as_ref().map(|s| s.invocation_id.as_str()))
            .collect();
        let reserved = state
            .reserved
            .iter()
            .filter(|id| !saved.contains(id.as_str()))
            .count() as u32;
        SpawnSlots {
            max: self.spawn_settings().max_agents,
            held,
            reserved,
        }
    }

    pub(crate) fn spawn_slots(&self) -> SpawnSlots {
        let ledger = self.ledger();
        let state = ledger.lock();
        self.slots_in(&state, &self.spawned_registrations())
    }

    /// Shows the places in the status.
    pub(super) fn show_spawn_places(&self) {
        let slots = self.spawn_slots();
        self.hub.update(|status| {
            if let Some(spawn) = status.spawn.as_mut().filter(|s| s.state != SpawnState::Off) {
                spawn.slots = Some(slots);
            }
        });
    }

    /// Shows the places in the status and tells the node at once.
    pub(super) fn spawn_places_changed(&self) {
        self.show_spawn_places();
        self.ledger().changed.notify_one();
    }

    /// Takes a place for `request`, or refuses: never waits for one.
    pub(super) fn reserve_place(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
    ) -> Result<Reservation, SpawnError> {
        let ledger = self.ledger();
        let mut state = ledger.lock();
        // Relaycast sending an invocation again while it is still starting
        // must not reserve twice: the second would free the first's place
        // when it ends.
        if state.reserved.contains(&request.invocation_id) {
            return Err(format!(
                "spawn_in_progress: invocation {} is already starting here",
                request.invocation_id
            )
            .into());
        }
        let slots = self.slots_in(&state, &self.spawned_registrations());
        if let Err(refusal) = lifecycle::admit(slots, state.advertised_free) {
            return Err(SpawnError::Failure(Box::new(SpawnFailure {
                code: refusal.code(),
                message: refusal.message(),
                node: link.node.node_name.clone(),
                harness: Some(request.harness),
                active: Some(slots.held),
                reserved: Some(slots.reserved),
                max: Some(slots.max),
                observed_at: lifecycle::iso(Utc::now()),
                retryable: true,
            })));
        }
        state.reserved.insert(request.invocation_id.clone());
        drop(state);
        Ok(Reservation {
            ledger,
            invocation_id: request.invocation_id.clone(),
        })
    }

    /// A spawned agent's place and lifecycle, as its row shows it.
    pub(crate) fn spawned_agent_state(
        &self,
        registration: &Registration,
    ) -> Option<SpawnedAgentState> {
        let spawn = registration.spawn.as_ref()?;
        let ledger = self.ledger();
        let state = ledger.lock();
        let record = state.record_for(registration).cloned().unwrap_or_default();
        let now = Utc::now();
        Some(SpawnedAgentState {
            harness: spawn.harness.clone(),
            holds_slot: record.holds_slot(),
            node: lifecycle::node_evidence(state.node, now),
            process: record.process_evidence(now),
            work: record.work_evidence(now),
            unfinished: record.unfinished,
        })
    }

    /// The agents this node hosts: those holding a place. One left out is
    /// marked offline by Relaycast (`agent.exited missing_from_inventory`).
    pub(super) fn spawned_inventory(&self, node: &NodeInfo) -> Vec<InventoryAgent> {
        let ledger = self.ledger();
        let mut state = ledger.lock();
        // A result never sent within this is given up, and so is its agent.
        state
            .releasing
            .retain(|_, r| r.since.elapsed() < super::node::RESULT_KEEP);
        let mut agents: Vec<InventoryAgent> = self
            .spawned_registrations()
            .into_iter()
            .filter(|r| r.missing_since.is_none() && state.holds_slot(r))
            .filter_map(|r| inventory_entry(&r).filter(|(id, _)| *id == node.node_id))
            .map(|(_, agent)| agent)
            .collect();
        let unsaved = state.unsaved.values().map(|u| &u.listed);
        let releasing = state.releasing.values().map(|r| &r.listed);
        let listed = state.starting.values().chain(releasing);
        for (node_id, agent) in listed.chain(unsaved) {
            if *node_id == node.node_id
                && !agents
                    .iter()
                    .any(|a| a.invocation_id == agent.invocation_id)
            {
                agents.push(agent.clone());
            }
        }
        agents
    }

    /// Gives back a released agent's place: nothing of it is kept.
    pub(super) fn forget_spawned(&self, captured: &Registration) {
        self.forget_record(captured);
        self.spawn_places_changed();
    }

    fn forget_record(&self, captured: &Registration) {
        if let Some(scope) = super::SpawnStopScope::of(captured) {
            self.ledger().lock().retire_observed_scope(&scope);
        }
    }

    /// The captured absent owner may be forgotten only while all actual
    /// ledger generations still name it. Recheck AFTER the harness call.
    pub(super) fn forget_absent_spawned(&self, captured: &Registration) -> bool {
        {
            let ledger = self.ledger();
            let mut state = ledger.lock();
            if !state.captured_absent_spawn_matches(captured) {
                return false;
            }
            state.retire_observed_scope(
                &super::SpawnStopScope::of(captured).expect("captured spawn"),
            );
        }
        self.spawn_places_changed();
        true
    }

    /// Gives back the place of an agent being released. The node is not
    /// told yet: the agent stays listed until its release result is sent
    /// (`release_result_sent`).
    pub(super) fn forget_releasing(&self, captured: &Registration) {
        self.forget_record(captured);
        self.show_spawn_places();
    }

    /// Keeps `registration` listed while the release `invocation_id` is
    /// answered, however its process is observed meanwhile.
    pub(super) fn mark_releasing(&self, invocation_id: &str, registration: &Registration) {
        if let Some(listed) = inventory_entry(registration) {
            let since = Instant::now();
            let releasing = Releasing { listed, since };
            let ledger = self.ledger();
            ledger
                .lock()
                .releasing
                .insert(invocation_id.to_string(), releasing);
        }
    }

    /// The release `invocation_id` failed: its agent is not released.
    pub(super) fn unmark_releasing(&self, invocation_id: &str) {
        self.ledger().lock().releasing.remove(invocation_id);
    }

    /// The result of the action `invocation_id` was written to Relaycast:
    /// an agent it released stops being listed, and Relaycast learns at
    /// once, after the result.
    pub(crate) fn release_result_sent(&self, invocation_id: &str) {
        let removed = self.ledger().lock().releasing.remove(invocation_id);
        if removed.is_some() {
            self.spawn_places_changed();
        }
    }
}

/// How a spawned registration is listed in inventory, with its node.
fn inventory_entry(registration: &Registration) -> Option<(String, InventoryAgent)> {
    let spawn = registration.spawn.as_ref()?;
    let agent = InventoryAgent {
        agent_id: registration.agent_id.clone(),
        name: registration.name.clone(),
        invocation_id: spawn.invocation_id.clone(),
        session_ref: session_ref(&spawn.invocation_id),
    };
    Some((spawn.node_id.clone(), agent))
}
