//! Periodic delivery scheduler: poll cadence, heartbeats, queue polling,
//! and terminal refusal retries.

use super::cadence::{claim_due, heartbeat_interval, is_due, queue_poll_interval};
use super::{HEARTBEAT_SPACING, HEARTBEAT_WORKSPACES};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::client;
use crate::relay::daemon::Core;
use crate::relay::push::PushState;
use crate::relay::store::{Registration, Store};
use crate::relay::workspace::Secret;
use futures_util::{future::BoxFuture, stream, StreamExt};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct PollLanes<'a> {
    heartbeats: BoxFuture<'a, ()>,
    heartbeat_finished: bool,
    connect_poll: BoxFuture<'a, ()>,
    connect_polling: bool,
    refusals: BoxFuture<'a, ()>,
    refusals_finished: bool,
    consumptions: BoxFuture<'a, ()>,
    consumptions_finished: bool,
}

fn refusal_settlement_reason(store: &Store, id: &str) -> Option<String> {
    let reason = match &store.pending_refusal_settlements {
        // An explicit journal is authoritative: a stale queue read must not
        // submit another failure after settlement removed this entry.
        Some(pending) => pending
            .iter()
            .find(|p| p.delivery_id == id)?
            .reason
            .as_deref(),
        // Older stores only retained the no-reinjection marker. They still
        // need their first non-retryable settlement, without a saved reason.
        None => None,
    };
    Some(
        reason
            .map(|reason| format!("refused by the session: {reason}"))
            .unwrap_or_else(|| "refused by the session, not resent".into()),
    )
}

impl<'a> PollLanes<'a> {
    fn new(core: &'a Arc<Core>, present: Vec<(Registration, Secret, WorkspaceScope)>) -> Self {
        Self {
            heartbeats: Box::pin(core.poll_registration_heartbeats(present)),
            heartbeat_finished: false,
            connect_poll: Box::pin(core.poll_connects()),
            connect_polling: true,
            refusals: Box::pin(core.retry_terminal_settlements()),
            refusals_finished: false,
            // Independent from refusal/acceptance passes: one slow consume
            // backlog must not hold their next pass. Never cancel an in-flight
            // evidence write merely because the other lanes finished.
            consumptions: Box::pin(core.retry_native_consumptions()),
            consumptions_finished: false,
        }
    }

    fn all_done(&self) -> bool {
        self.heartbeat_finished
            && !self.connect_polling
            && self.refusals_finished
            && self.consumptions_finished
    }

    fn restart_due(
        &mut self,
        core: &'a Arc<Core>,
        present: Vec<(Registration, Secret, WorkspaceScope)>,
    ) {
        // A held Connect read can outlive a full heartbeat
        // interval. Keep due presence and refusal work moving,
        // refreshing registrations after archives/removals.
        if self.heartbeat_finished {
            self.heartbeats = Box::pin(core.poll_registration_heartbeats(present));
            self.heartbeat_finished = false;
        }
        if self.refusals_finished {
            self.refusals = Box::pin(core.retry_terminal_settlements());
            self.refusals_finished = false;
        }
        if self.consumptions_finished {
            self.consumptions = Box::pin(core.retry_native_consumptions());
            self.consumptions_finished = false;
        }
        // Keep one Connect pass in flight without suspending
        // heartbeats or agent queues on a slow inbox. Retain
        // its per-Connect lock, and finish any settlement pass
        // before leaving rather than canceling it midway.
        if !self.connect_polling
            && !(self.heartbeat_finished && self.refusals_finished && self.consumptions_finished)
        {
            self.connect_poll = Box::pin(core.poll_connects());
            self.connect_polling = true;
        }
    }
}

impl Core {
    pub(super) fn poll_interval(&self) -> Duration {
        if !self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .is_empty()
        {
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

    pub(super) async fn settle_refused_delivery(
        &self,
        registration: &Registration,
        token: &Secret,
        id: &str,
    ) -> bool {
        let Some(reason) = self.store.read(|s| refusal_settlement_reason(s, id)) else {
            return true;
        };
        let workspace = self.relaycast_registration_scope(registration, token);
        if self
            .try_relaycast_fail(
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
            let Some((registration, token)) = self.refusal_credential(&pending.agent_id) else {
                // Explicit removal/rename may discard the final credential
                // after a late refusal. Retire unresolvable work, keep history.
                let _ = self
                    .store
                    .update(|s| s.settle_refusal(&pending.delivery_id));
                continue;
            };
            let lock = self.agent_locks.get(&registration.name);
            #[cfg(test)]
            self.reached_retry_checkpoint(
                &pending.delivery_id,
                super::RetryCheckpoint::RefusalAgent,
            );
            let Ok(_delivering) = lock.try_lock() else {
                continue;
            };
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

    fn refusal_credential(&self, agent_id: &str) -> Option<(Registration, Secret)> {
        self.store
            .read(|s| s.credential_for_agent_id(agent_id))
            .or_else(|| {
                self.retiring
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .values()
                    .find(|(r, _)| r.agent_id == agent_id)
                    .cloned()
            })
    }

    /// One pass: auto-activation when its inputs changed, failed removals,
    /// the presence heartbeat, and every agent queue whose own safety-net
    /// interval is due.
    pub async fn poll_once(self: &Arc<Core>) {
        self.reconcile_sessions_if_due().await;
        self.retry_pending_cleanups().await;
        self.retry_gate_cleanups().await;
        self.renew_due_gate_registrations();
        self.maybe_spawn_integration_cleanup();
        let present = self.present_registrations();
        let names: HashSet<&str> = present
            .iter()
            .map(|(registration, _, _)| registration.name.as_str())
            .collect();
        self.delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_heartbeat
            .retain(|name, _| names.contains(name.as_str()));
        self.poll_registration_queues(&present);
        let mut lanes = PollLanes::new(self, present);
        let cadence = self.config.delivery_timing.fast_poll;
        let mut polls = tokio::time::interval_at(tokio::time::Instant::now() + cadence, cadence);
        polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // A large or slow heartbeat cohort must not stretch delivery polls
        // from their own cadence to the cohort's total duration.
        loop {
            tokio::select! {
                _ = &mut lanes.heartbeats, if !lanes.heartbeat_finished => {
                    lanes.heartbeat_finished = true;
                    if lanes.all_done() { break; }
                },
                _ = &mut lanes.connect_poll, if lanes.connect_polling => {
                    lanes.connect_polling = false;
                    if lanes.all_done() { break; }
                },
                _ = &mut lanes.refusals, if !lanes.refusals_finished => {
                    lanes.refusals_finished = true;
                    if lanes.all_done() { break; }
                },
                _ = &mut lanes.consumptions, if !lanes.consumptions_finished => {
                    lanes.consumptions_finished = true;
                    if lanes.all_done() { break; }
                },
                _ = polls.tick() => {
                    let present = self.present_registrations();
                    self.poll_registration_queues(&present);
                    lanes.restart_due(self, present);
                },
            }
        }
    }

    fn maybe_spawn_integration_cleanup(self: &Arc<Core>) {
        let clean_integrations = {
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let push = &status.push;
        stream::iter(
            workspaces
                .into_values()
                .map(|agents| self.heartbeat_workspace_group(push, agents)),
        )
        .buffer_unordered(HEARTBEAT_WORKSPACES)
        .collect::<Vec<_>>()
        .await;
    }

    async fn heartbeat_workspace_group(
        &self,
        push: &BTreeMap<String, PushState>,
        agents: Vec<(Registration, Secret, WorkspaceScope)>,
    ) {
        let lock = self
            .agent_locks
            .get(&format!("heartbeats:{}", agents[0].2.key()));
        let _heartbeating = lock.lock().await;
        let mut attempted = false;
        for (registration, token, workspace) in agents {
            let interval = heartbeat_interval(
                &registration.base_url,
                push.get(&registration.name),
                self.config.delivery_timing,
            );
            if !is_due(
                &self
                    .delivery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .last_heartbeat,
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
                &mut self
                    .delivery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .last_heartbeat,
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
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
}

#[cfg(test)]
#[path = "scheduler/refusal_tests.rs"]
mod refusal_tests;
