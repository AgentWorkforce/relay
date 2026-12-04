//! Observing spawned agents: what each one is doing, and reclaiming the
//! place of one seen to have ended, reporting what it left unfinished.

use super::handover;
use super::lifecycle::{self, Transition};
use super::observe::Watched;
use super::wire::Reclaimed;
use crate::relay::daemon::Core;
use crate::relay::state::{Level, Listing, ProcessLiveness, WorkState};
use crate::relay::store::Target;
use chrono::Utc;
use std::collections::HashSet;
use std::time::Instant;

/// How many reclaimed places the live advertisement lists.
pub(super) const RECLAIMED_KEPT: usize = 8;

/// One scheduled pass retains its admission until all asynchronous end and
/// idle bookkeeping finishes. Direct scoped observations do not own this flag.
struct ObservationPass(std::sync::Arc<super::ledger::Ledger>);
impl Drop for ObservationPass {
    fn drop(&mut self) {
        self.0.lock().observing = false;
    }
}

/// The activity line for an agent seen to have ended unreleased.
pub fn ended_line(name: &str, turn_in_progress: bool, pending: Option<u32>) -> String {
    let mut line =
        format!("Spawned agent @{name} is no longer running; its place here is free again.");
    match (turn_in_progress, pending.unwrap_or(0)) {
        (false, 0) => {}
        (true, 0) => line.push_str(" It ended in the middle of a turn."),
        (false, 1) => line.push_str(" 1 message to it was not taken."),
        (false, n) => line.push_str(&format!(" {n} messages to it were not taken.")),
        (true, 1) => line.push_str(" It ended in the middle of a turn, with 1 message not taken."),
        (true, n) => line.push_str(&format!(
            " It ended in the middle of a turn, with {n} messages not taken."
        )),
    }
    line
}

impl Core {
    /// What each spawned agent's harness last said of its turn, by name.
    pub(crate) fn spawned_work(
        &self,
    ) -> std::collections::HashMap<String, crate::relay::state::WorkState> {
        let registrations = self.store.read(|store| {
            store
                .registrations
                .iter()
                .map(|registration| (registration.name.clone(), registration.clone()))
                .collect::<std::collections::HashMap<_, _>>()
        });
        let ledger = self.ledger();
        let state = ledger.lock();
        state
            .agents
            .iter()
            .filter_map(|(name, record)| {
                // Work is last-observed evidence, not current stop authority.
                // A removed row must not hide an otherwise retained binding.
                // Unknown records cannot supply evidence by name alone.
                let scope = state.record_spawn_scopes.get(name)?;
                if scope.name != *name
                    || !state
                        .observed_spawn_scopes
                        .get(name)
                        .is_some_and(|observed| observed.contains(scope))
                {
                    return None;
                }
                if let Some(registration) = registrations.get(name) {
                    // A present row still requires the exact active scope;
                    // never project an old turn onto a replacement or an
                    // ordinary registration that happens to reuse its name.
                    if registration.archived_at.is_some()
                        || state.record_for(registration).is_none()
                    {
                        return None;
                    }
                }
                Some((name.clone(), record.work?.state))
            })
            .collect()
    }

    /// The spawned agents present on the relay: every one not seen to have
    /// ended. One not yet observed keeps what it had, so a restart does
    /// not bring back an agent already gone. Asks for a fresh look when
    /// one is due.
    pub(crate) fn spawned_live(&self) -> HashSet<Target> {
        self.schedule_spawn_observation(false);
        let registrations = self.spawned_registrations();
        let ledger = self.ledger();
        let state = ledger.lock();
        registrations
            .into_iter()
            .filter(|r| match state.record_for(r).and_then(|a| a.process) {
                Some(seen) => seen.state != ProcessLiveness::Exited,
                None => r.missing_since.is_none(),
            })
            .map(|r| r.target)
            .collect()
    }

    /// The spawned agents this core has seen end (a Codex thread ends when
    /// it is archived), by name.
    pub(crate) fn spawned_seen_ended(&self) -> HashSet<String> {
        let registrations = self.spawned_registrations();
        let ledger = self.ledger();
        let state = ledger.lock();
        registrations
            .iter()
            .filter(|r| {
                state
                    .record_for(r)
                    .is_some_and(|record| !record.holds_slot())
            })
            .map(|r| r.name.clone())
            .collect()
    }

    /// Starts an observation pass in the background when one is due (or
    /// `now`) and none runs.
    pub(super) fn schedule_spawn_observation(&self, now: bool) {
        let Some(core) = self.arc() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() || self.spawned_registrations().is_empty()
        {
            return;
        }
        {
            let ledger = self.ledger();
            let mut state = ledger.lock();
            let due = now
                || state
                    .observed
                    .is_none_or(|at| at.elapsed() >= lifecycle::OBSERVE_EVERY);
            if state.observing || !due {
                return;
            }
            state.observing = true;
        }
        // Create ownership before spawn so cancellation before the first poll
        // also clears the scheduler flag. Keep it through all exit/idle work.
        let completion = ObservationPass(self.ledger());
        tokio::spawn(async move {
            let _completion = completion;
            core.observe_spawned().await;
        });
    }

    /// Looks at every spawned agent, records what was seen, and reclaims
    /// the place of each one seen to have ended, reporting what it left
    /// unfinished. After a restart this is the reconciliation: nothing is
    /// reclaimed before it.
    pub(crate) async fn observe_spawned(&self) {
        let mut registrations = self.spawned_registrations();
        let ledger = self.ledger();
        let (mut tickets, record_tickets) = {
            let mut state = ledger.lock();
            let tickets: Vec<_> = registrations
                .iter()
                .map(|r| super::SpawnStopScope::of(r).map(|scope| state.begin_observation(scope)))
                .collect();
            (tickets, state.record_tickets())
        };
        // A core that started again takes up a spawned Claude's pending
        // requests, which its own output still holds.
        // And credits to the node's owner any agent not credited yet: one
        // spawned before, or before the claim settled.
        for registration in &registrations {
            self.watch_spawned_claude(registration);
            self.credit_spawned_soon(registration);
        }
        let spawner = self.plugins.spawner.clone();
        let observer = self.observer();
        let watched: Vec<Watched> = registrations
            .iter()
            .map(|r| Watched {
                name: r.name.clone(),
                target: r.target.clone(),
                process: r.spawn.as_ref().and_then(|spawn| spawn.process),
                alive: false,
            })
            .collect();
        let taken_over = handover::taken_over_times(&registrations);
        let (observed, adopted) = tokio::task::spawn_blocking(move || {
            handover::observe(spawner.as_ref(), observer.as_ref(), watched, &taken_over)
        })
        .await
        .unwrap_or_default();
        // A harness result must not adopt a process onto a replacement by name.
        // The action excludes this Core's retirement; the fresh Store CAS also
        // rejects another handle's changed scope. Advance only our own ticket.
        for (name, process) in adopted {
            let Some(index) = registrations.iter().position(|r| r.name == name) else {
                continue;
            };
            let Some(ticket) = tickets[index].clone() else {
                continue;
            };
            // This sample was taken using the discovered replacement,
            // not the saved process. It gains publication authority only
            // after both the exact save and ticket advancement succeed.
            tickets[index] = None;
            let Some(_action) = self.try_lock_spawn_action(&name) else {
                continue;
            };
            if !self.spawn_observation_current(&registrations[index], &ticket, false) {
                continue;
            }
            let changed = self
                .store
                .update_current(|store| {
                    let current = store.registrations.iter_mut().find(|r| r.name == name)?;
                    if current.archived_at.is_some()
                        || !super::same_observed_spawn_scope(current, &registrations[index])
                    {
                        return None;
                    }
                    current.spawn.as_mut()?.process = Some(process);
                    Some(current.clone())
                })
                .ok()
                .flatten();
            if let Some(changed) = changed {
                tickets[index] = super::SpawnStopScope::of(&changed)
                    .and_then(|scope| ledger.lock().advance_observation(&ticket, scope));
                registrations[index] = changed;
            }
        }
        // Failed refresh cannot authorize publication or prune a record.
        let _snapshot = match self
            .store
            .update_current(|store| store.registrations.clone())
        {
            Ok(current) => current,
            Err(_) => {
                return;
            }
        };
        let now = Utc::now();
        // Read before the ledger lock: a turn mark is a file, and the lock
        // is only the clock. The stop below reads the file again.
        let idle_samples: Vec<crate::relay::harness::grok::IdleSample> = registrations
            .iter()
            .map(|registration| self.grok_idle_sample(registration))
            .collect();
        // Test-only handoff at the exact fresh-read -> publication gap.
        #[cfg(test)]
        publication_probe::wait(&self.store.path()).await;
        let ledger = self.ledger();
        let (mut ended, mut idle_leaders, mut places, mut shown) =
            (Vec::new(), Vec::new(), false, false);
        // Couple fresh disk identity and finite ledger publication under the
        // actual Store file lock. Tickets alone cannot fence another handle.
        // Never wait for the ledger while retaining Store: existing inventory
        // readers can hold the ledger while reading this handle's cache.
        let published = self.store.try_read_current(|store| {
            let current = &store.registrations;
            let Some(mut state) = ledger.try_lock() else {
                return false;
            };
            state.observed = Some(Instant::now());
            if observed.len() == registrations.len() {
                for (((registration, observation), sample), ticket) in registrations
                    .iter()
                    .zip(observed)
                    .zip(idle_samples)
                    .zip(&tickets)
                {
                    let Some(ticket) = ticket else {
                        continue;
                    };
                    // Binding a new scope can replace an Exited record with
                    // one that holds a slot without producing Revived below.
                    let held_before = state
                        .agents
                        .get(&registration.name)
                        .map(|record| record.holds_slot());
                    if !current.iter().any(|r| {
                        r.name == registration.name
                            && r.archived_at.is_none()
                            && super::same_observed_spawn_scope(r, registration)
                    }) || !state.bind_observation(ticket, observation.process)
                    {
                        continue;
                    }
                    // The record borrow ends with this block. The match
                    // below borrows `state` again to record a reclaimed place.
                    let (transition, unfinished) = {
                        let record = state.agents.entry(registration.name.clone()).or_default();
                        let before = (
                            record.process.map(|p| p.state),
                            record.work.map(|w| w.state),
                        );
                        let transition = record.apply(observation, now);
                        places |= held_before != Some(record.holds_slot());
                        shown |= before != (Some(observation.process), Some(observation.work));
                        // A spawned Grok leader is its own process and does not
                        // exit when its client does. One quietly idle for
                        // GROK_LEADER_IDLE is ended below. A new turn mark, or
                        // any other state including unknown work, starts the
                        // clock over.
                        let quietly_idle = observation.process == ProcessLiveness::Running
                            && observation.work == WorkState::Idle
                            && !observation.turn_in_progress;
                        if is_grok_leader(registration) && quietly_idle {
                            if sample == crate::relay::harness::grok::IdleSample::Unreadable {
                                // A failed read is not a quiet stretch. Ending
                                // on it could stop a leader whose turn is running.
                                record.idle_since = None;
                                record.idle_mark = None;
                            } else {
                                let seen_mark = match sample {
                                    crate::relay::harness::grok::IdleSample::Seen(turn) => {
                                        turn.mark
                                    }
                                    _ => None,
                                };
                                let (since, mark) = lifecycle::note_grok_idle(
                                    record.idle_since,
                                    record.idle_mark,
                                    seen_mark,
                                    now,
                                );
                                record.idle_since = since;
                                record.idle_mark = mark;
                                if since.is_some_and(|since| {
                                    lifecycle::grok_leader_idle_due(since, now)
                                }) {
                                    idle_leaders.push((registration.clone(), ticket.clone(), mark));
                                }
                            }
                        } else {
                            record.idle_since = None;
                            record.idle_mark = None;
                        }
                        (transition, record.unfinished.clone())
                    };
                    match transition {
                        Transition::Ended { turn_in_progress } => {
                            state.reclaimed.retain(|r| r.name != registration.name);
                            state.reclaimed.push_front(Reclaimed {
                                name: registration.name.clone(),
                                agent_id: registration.agent_id.clone(),
                                unfinished: unfinished.unwrap_or_default(),
                            });
                            state.reclaimed.truncate(RECLAIMED_KEPT);
                            state
                                .reclaimed_spawn_scopes
                                .insert(registration.name.clone(), ticket.scope.clone());
                            let retained: HashSet<_> =
                                state.reclaimed.iter().map(|r| r.name.clone()).collect();
                            state
                                .reclaimed_spawn_scopes
                                .retain(|name, _| retained.contains(name));
                            state.trim_retained_exits();
                            state.unfinished_ends.insert(
                                registration.name.clone(),
                                (ticket.scope.clone(), turn_in_progress),
                            );
                            ended.push((registration.clone(), ticket.clone(), turn_in_progress));
                            places = true;
                        }
                        Transition::Revived => {
                            state.unfinished_ends.remove(&registration.name);
                            if state.reclaimed_spawn_scopes.get(&registration.name)
                                == Some(&ticket.scope)
                            {
                                state.reclaimed.retain(|r| r.name != registration.name);
                                state.reclaimed_spawn_scopes.remove(&registration.name);
                            }
                            state.trim_retained_exits();
                            places = true;
                        }
                        Transition::Unchanged => {
                            // Unknown retains a previously observed exit.
                            // Its unfinished bookkeeping still needs retry.
                            if state
                                .agents
                                .get(&registration.name)
                                .is_some_and(|record| !record.holds_slot())
                            {
                                if let Some((scope, turn_in_progress)) =
                                    state.unfinished_ends.get(&registration.name)
                                {
                                    if *scope == ticket.scope {
                                        ended.push((
                                            registration.clone(),
                                            ticket.clone(),
                                            *turn_in_progress,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            // Prune only the exact known record captured before this pass.
            // A fresh same-name replacement/unknown record is never by-name
            // retirement authority, even if it arrived during the harness wait.
            for ticket in record_tickets {
                if !current.iter().any(|r| r.name == ticket.scope.name)
                    && state.observation_current(&ticket)
                    && state.record_spawn_scopes.get(&ticket.scope.name) == Some(&ticket.scope)
                {
                    // Save only positively observed exact end progress before
                    // dropping publication authority. Historical competing
                    // scopes remain conservative cleanup vetoes.
                    state.retain_pruned_exit(&ticket.scope);
                    state.agents.remove(&ticket.scope.name);
                    state.record_spawn_scopes.remove(&ticket.scope.name);
                    state.retire_observation_ticket(&ticket);
                }
            }
            // This is a successful locked disk read: only positive current
            // absence/replacement/archival retires an old unfinished end.
            state.unfinished_ends.retain(|name, (scope, _)| {
                current.iter().any(|r| {
                    r.name == *name
                        && r.archived_at.is_none()
                        && super::SpawnStopScope::of(r).as_ref() == Some(scope)
                })
            });
            state.trim_retained_exits();
            true
        });
        if !matches!(published, Ok(true)) {
            return;
        }
        if places {
            self.spawn_places_changed();
        }
        if shown || places {
            self.hub.invalidated(Listing::Agents);
        }
        for (registration, ticket, turn_in_progress) in ended {
            if !self.spawn_observation_current(&registration, &ticket, true) {
                continue;
            }
            // What it was sent and never took stays in its Relaycast queue.
            let pending = self
                .waiting_deliveries(&registration)
                .await
                .ok()
                .map(|n| n as u32);
            #[cfg(test)]
            end_bookkeeping_probe::wait(&self.store.path()).await;
            // Its launch is over: so is its relaygate registration, and
            // only that launch's (a new launch may hold the name by now).
            // An answer it still owes goes out with that registration, so
            // cleanup stays pending while owed and is reconsidered after
            // that answer settles; removal may release it independently.
            if !self.spawn_observation_current(&registration, &ticket, true) {
                continue;
            }
            let gate_retry = if let Some(spawn) = &registration.spawn {
                let expected = &registration;
                let bound = &ticket;
                let gate_ledger = &ledger;
                self.release_ended_launch_gate_if(
                    &registration.name,
                    &spawn.invocation_id,
                    &registration.agent_id,
                    move |store| {
                        if !store.registrations.iter().any(|current| {
                            current.name == expected.name
                                && current.archived_at.is_none()
                                && super::same_observed_spawn_scope(current, expected)
                        }) {
                            return None;
                        }
                        // Never wait for ledger while retaining Store. This
                        // guard spans the finite launch-map decision/removal.
                        let state = gate_ledger.try_lock()?;
                        if !state.observation_current(bound)
                            || state.record_spawn_scopes.get(&expected.name) != Some(&bound.scope)
                            || !state
                                .agents
                                .get(&expected.name)
                                .is_some_and(|record| !record.holds_slot())
                        {
                            return None;
                        }
                        Some(state)
                    },
                )
                .await
                .needs_retry()
            } else {
                false
            };
            // The Gate wait is an authority boundary too. Couple this finite
            // bookkeeping decision to the actual current Store file; an old
            // local ticket alone cannot prove that the name still belongs here.
            // Do not wait for the ledger while retaining Store's file lock.
            let report = self.store.try_read_current(|store| {
                if !store.registrations.iter().any(|current| {
                    current.name == registration.name
                        && current.archived_at.is_none()
                        && super::same_observed_spawn_scope(current, &registration)
                }) {
                    return None;
                }
                let Some(mut state) = ledger.try_lock() else {
                    return None;
                };
                if !state.observation_current(&ticket)
                    || state.record_spawn_scopes.get(&registration.name) != Some(&ticket.scope)
                {
                    return None;
                }
                if let Some(unfinished) = state
                    .agents
                    .get_mut(&registration.name)
                    .and_then(|record| record.unfinished.as_mut())
                {
                    unfinished.pending_deliveries = pending;
                }
                let reclaimed_current =
                    state.reclaimed_spawn_scopes.get(&registration.name) == Some(&ticket.scope);
                for reclaimed in state
                    .reclaimed
                    .iter_mut()
                    .filter(|r| r.name == registration.name && reclaimed_current)
                {
                    reclaimed.unfinished.pending_deliveries = pending;
                }
                if !gate_retry {
                    state.unfinished_ends.remove(&registration.name);
                }
                // Keep cleanup retry progress separately from the actual end
                // notice. An owed answer or Store outage keeps cleanup
                // pending without repeating the ended notice.
                Some(
                    state
                        .agents
                        .get_mut(&registration.name)
                        .is_some_and(|record| {
                            let report = !record.ended_notice_sent;
                            record.ended_notice_sent = true;
                            report
                        }),
                )
            });
            let Ok(Some(report)) = report else {
                // Failed/contended reads leave the unfinished end and notice
                // untouched; a later actual pass can retry the exact scope.
                continue;
            };
            if report {
                self.hub.activity(
                    if turn_in_progress || pending.unwrap_or(0) > 0 {
                        Level::Warning
                    } else {
                        Level::Info
                    },
                    ended_line(&registration.name, turn_in_progress, pending),
                );
            }
            self.hub.invalidated(Listing::Agents);
            ledger.changed.notify_one();
        }
        // A cached owed answer can have completed in another handle. Adopt
        // once before the early keep decision; failure keeps every candidate.
        let idle_store_current =
            idle_leaders.is_empty() || self.store.update_current(|_| ()).is_ok();
        for (registration, ticket, mark) in idle_leaders {
            if !idle_store_current {
                continue;
            }
            // A message still queued, or a final answer still owed, keeps
            // the leader. A queue that cannot be read keeps it too: ending
            // it then could drop work. The clock stays, so the next pass
            // ends it once the queue is empty.
            let owes = self
                .store
                .read(|store| store.owes_automatic_reply(&registration.agent_id));
            if owes
                && self
                    .store
                    .update_current(|store| store.owes_automatic_reply(&registration.agent_id))
                    .unwrap_or(true)
            {
                // An earlier candidate's queue await may have outlived this
                // cached owed result. Failed adoption still keeps the leader.
                continue;
            }
            if self
                .waiting_deliveries(&registration)
                .await
                .ok()
                .filter(|pending| *pending == 0)
                .is_none()
            {
                continue;
            }
            let name = registration.name.clone();
            // The queue read can take long enough for a turn to start, or
            // for Relaycast to accept another message. Ending checks the
            // turn and the queue again once it holds the delivery lock.
            let Some(core) = self.arc() else {
                continue;
            };
            let expected = registration.clone();
            let observed = ticket.clone();
            let check = std::sync::Arc::new(move || {
                core.spawn_observation_current(&expected, &observed, true)
            });
            if let Err(error) = self
                .try_end_idle_grok_leader_checked(&registration, mark, check)
                .await
            {
                self.hub.activity(
                    Level::Warning,
                    format!(
                        "Spawned Grok leader @{name} has been idle for 24 hours, but Agent Relay could not end it: {}. It will try again.",
                        error.message
                    ),
                );
            }
        }
    }

    /// A completed observation retains no permission across a later Store,
    /// action-lock or network wait without this exact-generation decision.
    fn spawn_observation_current(
        &self,
        registration: &crate::relay::store::Registration,
        ticket: &super::ledger::ObservationTicket,
        require_record: bool,
    ) -> bool {
        let present = self
            .store
            .update_current(|store| {
                store.registrations.iter().any(|r| {
                    r.name == registration.name
                        && r.archived_at.is_none()
                        && super::same_observed_spawn_scope(r, registration)
                })
            })
            .unwrap_or(false);
        if !present {
            return false;
        }
        let ledger = self.ledger();
        let state = ledger.lock();
        state.observation_current(ticket)
            && (!require_record
                || state.record_spawn_scopes.get(&registration.name) == Some(&ticket.scope))
    }

    /// The session log of a spawned Grok leader. Other agents are absent:
    /// their idle stretch is not this clock.
    fn grok_idle_sample(
        &self,
        registration: &crate::relay::store::Registration,
    ) -> crate::relay::harness::grok::IdleSample {
        if !is_grok_leader(registration) {
            return crate::relay::harness::grok::IdleSample::Absent;
        }
        crate::relay::harness::grok::idle_sample(
            &self.grok_record_folder(),
            &registration.target.id,
        )
    }

    fn grok_record_folder(&self) -> std::path::PathBuf {
        self.config.app_data_dir.join("spawned-agents/grok")
    }
}

/// A spawned Grok this core still runs. A taken-over leader is the person's.
fn is_grok_leader(registration: &crate::relay::store::Registration) -> bool {
    registration.spawn.as_ref().is_some_and(|spawn| {
        spawn.harness == crate::relay::harness::grok::ID.name()
            && spawn.taken_over_at.is_none()
            && registration.target.kind == crate::relay::store::SessionKind::Grok
    })
}

/// Test-owned pause after the actual Store snapshot and before ledger bind.
#[cfg(test)]
pub(super) mod publication_probe {
    use std::{
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };
    use tokio::sync::oneshot;
    type Entry = (
        PathBuf,
        Arc<()>,
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
        Arc<AtomicUsize>,
    );
    static NEXT: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
    pub(in crate::relay::spawn) struct Guard {
        path: PathBuf,
        identity: Arc<()>,
        release: Option<oneshot::Sender<()>>,
        pub(in crate::relay::spawn) exited: Arc<AtomicUsize>,
    }
    impl Guard {
        pub(in crate::relay::spawn) fn release(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }
    }
    pub(in crate::relay::spawn) fn arm(path: &Path) -> (Guard, oneshot::Receiver<()>) {
        let (entered, waiting) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        let identity = Arc::new(());
        let exited = Arc::new(AtomicUsize::new(0));
        let mut next = NEXT.lock().unwrap();
        if next.iter().any(|held| held.0 == path) {
            drop(next);
            panic!("duplicate exact observation-publication probe");
        }
        next.push((
            path.into(),
            identity.clone(),
            entered,
            proceed,
            exited.clone(),
        ));
        (
            Guard {
                path: path.into(),
                identity,
                release: Some(release),
                exited,
            },
            waiting,
        )
    }
    pub(in crate::relay::spawn) async fn wait(path: &Path) {
        let entry = {
            let mut next = NEXT.lock().unwrap();
            next.iter()
                .position(|held| held.0 == path)
                .map(|index| next.remove(index))
        };
        if let Some((_, _, entered, proceed, exited)) = entry {
            let _ = entered.send(());
            let released = matches!(
                tokio::time::timeout(Duration::from_secs(10), proceed).await,
                Ok(Ok(()))
            );
            exited.store(if released { 1 } else { 2 }, Ordering::Release);
            assert!(
                released,
                "publication probe expiry/closed channel is failure, not progress"
            );
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let removed = {
                let mut next = NEXT.lock().unwrap();
                next.iter()
                    .position(|held| held.0 == self.path && Arc::ptr_eq(&held.1, &self.identity))
                    .map(|index| next.remove(index))
            };
            self.release();
            drop(removed);
        }
    }
}

/// Test-owned pause after the real queue read, before its fresh Store fence.
#[cfg(test)]
pub(super) mod end_bookkeeping_probe {
    use std::{
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };
    use tokio::sync::oneshot;
    type Entry = (
        PathBuf,
        Arc<()>,
        oneshot::Sender<()>,
        oneshot::Receiver<()>,
        Arc<AtomicUsize>,
    );
    static NEXT: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
    pub(in crate::relay::spawn) struct Guard {
        path: PathBuf,
        identity: Arc<()>,
        release: Option<oneshot::Sender<()>>,
        pub(in crate::relay::spawn) exited: Arc<AtomicUsize>,
    }
    impl Guard {
        pub(in crate::relay::spawn) fn release(&mut self) {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
        }
    }
    pub(in crate::relay::spawn) fn arm(path: &Path) -> (Guard, oneshot::Receiver<()>) {
        let (entered, waiting) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        let identity = Arc::new(());
        let exited = Arc::new(AtomicUsize::new(0));
        let mut next = NEXT.lock().unwrap();
        if next.iter().any(|held| held.0 == path) {
            drop(next);
            panic!("duplicate exact end-bookkeeping probe");
        }
        next.push((
            path.into(),
            identity.clone(),
            entered,
            proceed,
            exited.clone(),
        ));
        (
            Guard {
                path: path.into(),
                identity,
                release: Some(release),
                exited,
            },
            waiting,
        )
    }
    pub(in crate::relay::spawn) async fn wait(path: &Path) {
        let entry = {
            let mut next = NEXT.lock().unwrap();
            next.iter()
                .position(|held| held.0 == path)
                .map(|index| next.remove(index))
        };
        if let Some((_, _, entered, proceed, exited)) = entry {
            let _ = entered.send(());
            let released = matches!(
                tokio::time::timeout(Duration::from_secs(10), proceed).await,
                Ok(Ok(()))
            );
            exited.store(if released { 1 } else { 2 }, Ordering::Release);
            assert!(
                released,
                "end bookkeeping probe expiry/closed channel is failure, not progress"
            );
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let removed = {
                let mut next = NEXT.lock().unwrap();
                next.iter()
                    .position(|held| held.0 == self.path && Arc::ptr_eq(&held.1, &self.identity))
                    .map(|index| next.remove(index))
            };
            self.release();
            drop(removed);
        }
    }
}
