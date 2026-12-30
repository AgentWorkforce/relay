//! Per-agent delivery queue pump, socket wakes, credentials, and queue reads.

use super::policy::Delivery;
use super::{queue_read_matches_credential, QueueRead, Work};
use crate::relay::client;
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::protocol::RpcError;
use crate::relay::push::PushTarget;
use crate::relay::state::Listing;
use crate::relay::store::{OwnerInputIntent, Registration};
use crate::relay::workspace::Secret;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct QueueReadSnapshot {
    held_before_read: BTreeSet<String>,
    native_before_read: Vec<OwnerInputIntent>,
    unsaved_before_read: Vec<(String, String, String)>,
    native_fences_before_read: Vec<PathBuf>,
}

impl Core {
    pub(super) fn credit_queue_read_if_current(
        &self,
        registration: &Registration,
        token: &Secret,
        pending: bool,
        started: Instant,
        finished: Instant,
    ) {
        // Hold the store lock through the credit so a removal or replacement
        // cannot land between checking the credential and advancing presence.
        self.store.read(|store| {
            let current = store.credential_named(&registration.name);
            if queue_read_matches_credential(
                registration,
                token,
                current.as_ref().map(|(active, key)| (active, key)),
            ) {
                self.delivery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .queue_read_succeeded(&registration.name, pending, started, finished);
            }
        });
    }

    /// A push channel's wake: `frame` is a pushed delivery, `None` asks for
    /// a queue read.
    pub fn wake(&self, agent: String, frame: Option<Value>) {
        if self.is_person(&agent) {
            self.person_woke();
            // A marked DM to you may also raise a notification; the DM
            // itself is read with its conversation as before.
            if let Some(frame) = frame.as_ref() {
                self.alert_person(frame);
            }
            return;
        }
        match frame.as_ref().and_then(Delivery::from_push_frame) {
            Some(delivery) => self.enqueue(&agent, Some(delivery)),
            None => self.enqueue(&agent, None),
        }
    }

    /// Reads one agent's queue soon. A request made while the agent's work
    /// is running is folded into that run.
    pub fn request_drain(&self, name: &str) {
        self.enqueue(name, None);
    }

    fn enqueue(&self, name: &str, delivery: Option<Delivery>) {
        let start = {
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let line = state.lines.entry(name.into()).or_default();
            match delivery {
                Some(delivery) => {
                    let reads = line.reads;
                    line.pushed.push_back((delivery, reads));
                }
                None => line.drain = true,
            }
            !std::mem::replace(&mut line.running, true)
        };
        if start {
            if let Some(core) = self.arc() {
                let name = name.to_string();
                tokio::spawn(async move { core.pump(name).await });
            }
        }
    }

    /// Forgets the runtime's memory of a removed agent.
    pub(crate) fn forget_agent(&self, name: &str) {
        let approval_error = match self.claude_delivery.remove_agent(name) {
            Ok(true) => {
                self.hub.invalidated(Listing::Activity);
                None
            }
            Ok(false) => None,
            Err(error) => Some(format!(
                "Could not remove @{name}'s Claude approval requests — {error}"
            )),
        };
        let queue_error = {
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.devin_offers.forget_agent(name);
            state.queue_errors.remove(name);
            state.integration_retries.remove(name);
            state.retries.retain(|_, retry| retry.agent != name);
            state.waiting.retain(|_, waited| waited.agent != name);
            state.inbox.remove(name);
            state.queue_errors.values().next().cloned()
        };
        let error = approval_error.or(queue_error);
        self.hub
            .update(|status| status.agents.delivery_error = error);
    }

    async fn pump(self: Arc<Core>, name: String) {
        while let Some(work) = self.next_line_work(&name) {
            match work {
                Work::Pushed(delivery) => {
                    if let Some((registration, _)) = self.agent_credential(&name) {
                        self.handle(&delivery, &registration, true).await;
                    }
                }
                Work::Drain(number) => {
                    let read = self.drain(&name).await;
                    self.finish_drain_work(&name, number, read);
                }
            }
        }
    }

    fn next_line_work(&self, name: &str) -> Option<Work> {
        let mut state = self
            .delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // After shutdown nothing new starts; what is left stays in
        // Relaycast's queue for the next start.
        if self.stopping() {
            state.lines.remove(name);
            return None;
        }
        let line = state.lines.get_mut(name)?;
        // A requested queue read goes before what was pushed
        // meanwhile: it hands the queue over oldest first, so a
        // message that only the read has (its push missed or
        // unreadable) is not overtaken by a later pushed one
        // (#2288). `Line::next` bounds that to one read.
        let work = line.next();
        if work.is_none() {
            state.lines.remove(name);
        }
        work
    }

    fn finish_drain_work(&self, name: &str, number: u64, read: Option<QueueRead>) {
        let mut state = self
            .delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(line) = state.lines.get_mut(name) else {
            return;
        };
        // Finished, read or not: a failing queue never holds
        // pushed work back for more than this one read.
        line.read_done = number;
        let Some(read) = read else {
            return;
        };
        let pushed = line.pushed.len();
        // What the read handed over is not handled again from its
        // pushed copy. After a full page nothing pushed goes
        // either: messages queued after the page, but before a
        // pushed one, were not read yet. Each stays in the queue,
        // and the next read hands them over oldest first.
        line.pushed
            .retain(|(delivery, _)| !read.full && !read.ids.contains(&delivery.id));
        if read.full && line.pushed.len() < pushed {
            line.drain = true;
        }
    }

    /// The registration and token an agent acts with: deliveries to it are
    /// handled, and the relay-send socket sends as it, with these. Includes
    /// an agent's alias, and an alias being renamed away from.
    pub fn agent_credential(&self, name: &str) -> Option<(Registration, Secret)> {
        let current = self.store.read(|store| store.credential_named(name));
        current.or_else(|| {
            self.retiring
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(name)
                .cloned()
        })
    }

    /// Ignore acknowledgements queued by a socket for a retired credential.
    pub(crate) fn record_push_presence(&self, target: &PushTarget, sent_at: Instant) {
        if self
            .agent_credential(&target.agent)
            .is_some_and(|(registration, token)| {
                registration.base_url == target.base_url && token == target.token
            })
        {
            self.delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .presence_confirmed(&target.agent, sent_at);
        }
    }

    /// Before a session sends through the relay-send socket as `agent`:
    /// claims the automatic final answer that send replaces (the exact turn
    /// for `reply_to`, else the latest from `endpoint`), on disk, so the
    /// answer loop never sends a second one. When the claim cannot be saved
    /// nothing may be sent.
    pub fn claim_socket_reply(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> Result<(), RpcError> {
        let Some((registration, _)) = self.agent_credential(agent) else {
            return Ok(());
        };
        // Read in the same change as the claim: during a rename the old
        // name still sends, but its answers are already the new agent's.
        self.store
            .update(|store| {
                let owner = store.reply_owner(&registration).agent_id.clone();
                store.claim_socket_reply(&owner, endpoint, reply_to)
            })
            .map(drop)
            .map_err(|error| {
                RpcError::new(
                    crate::relay::protocol::ErrorKind::StoreFailed,
                    format!("Could not save reply state, so nothing was sent. {error}"),
                )
            })
    }

    /// The messages a session was shown a reply command for: the parents
    /// its socket send may answer beneath.
    pub fn reply_parents(&self, agent: &str) -> HashSet<String> {
        match self.agent_credential(agent) {
            Some((registration, _)) => self
                .store
                .read(|s| s.reply_routes_for(&s.reply_owner(&registration).agent_id)),
            None => Default::default(),
        }
    }

    /// The recorded route for one parent `agent` may answer (relay#2331).
    pub fn reply_route(
        &self,
        agent: &str,
        parent: &str,
    ) -> Option<crate::relay::store::ReplyRoute> {
        let (registration, _) = self.agent_credential(agent)?;
        self.store
            .read(|s| s.reply_route(&s.reply_owner(&registration).agent_id, parent))
    }

    /// Whether the session sent `delivery` itself, as its name or its alias.
    pub(super) fn sent_by_itself(&self, delivery: &Delivery, registration: &Registration) -> bool {
        let Some(sender) = delivery.sender.as_deref() else {
            return false;
        };
        sender == registration.name
            || self
                .store
                .read(|s| s.reply_owner(registration).answers_to(sender))
    }

    /// Whether `registration` is still the agent under its name: not
    /// removed, nor replaced, since it was read.
    pub(super) fn current(&self, registration: &Registration) -> bool {
        self.agent_credential(&registration.name)
            .is_some_and(|(active, _)| active.agent_id == registration.agent_id)
    }

    /// Reads `name`'s queue and handles what is pending; returns what the
    /// read returned, `None` when nothing was read.
    pub(super) async fn drain(self: &Arc<Core>, name: &str) -> Option<QueueRead> {
        let (registration, token) = self.agent_credential(name)?;
        // An absent registration's queue is never read, not even by a retry
        // scheduled before its session ended: a read with its token would
        // show the agent active again. Its messages wait on Relaycast.
        if registration.missing_since.is_some() {
            return None;
        }
        let workspace = self.relaycast_registration_scope(&registration, &token);
        if !self.relaycast_poll_allowed(&workspace) {
            // A periodic request may have been queued just before another
            // call established the workspace pause. Do not let that gated
            // no-op consume this agent's safety-net interval.
            self.delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .last_queue_poll
                .remove(name);
            return None;
        }
        let snapshot = self.snapshot_before_queue_read(name, &registration);
        let started = Instant::now();
        let result =
            client::deliveries_up_to(&registration.base_url, &token, client::QUEUE_PAGE).await;
        self.observe_relaycast_result(&workspace, &result);
        match result {
            Ok(page) => {
                let complete_ids = page.complete_ids(client::QUEUE_PAGE);
                let complete_order = page.complete_order(client::QUEUE_PAGE);
                let full = !complete_order;
                let raw_ids = page.raw_ids;
                let deliveries = page.items;
                self.credit_queue_read_if_current(
                    &registration,
                    &token,
                    deliveries.iter().any(|d| d.is_pending()),
                    started,
                    Instant::now(),
                );
                self.set_queue_error(name, None);
                // What left the queue (settled, expired) is not tried again.
                let queued: HashSet<&str> = raw_ids.iter().map(String::as_str).collect();
                self.reconcile_completed_queue_read(
                    name,
                    &registration,
                    snapshot,
                    &queued,
                    complete_ids,
                );
                self.keep_queued(name, &queued, complete_ids);
                self.handle_pending(&deliveries, &registration, complete_order)
                    .await;
                Some(QueueRead { ids: raw_ids, full })
            }
            Err(error) => {
                self.handle_drain_error(name, &registration, &token, error)
                    .await;
                None
            }
        }
    }

    fn snapshot_before_queue_read(
        &self,
        name: &str,
        registration: &Registration,
    ) -> QueueReadSnapshot {
        let held_before_read = self.claude_delivery.held_ids_for_agent(name);
        let native_before_read = self.store.read(|store| {
            store
                .owner_input_intents
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|pin| {
                    pin.recipient_id == registration.agent_id
                        && pin.base_url == registration.base_url
                })
                .cloned()
                .collect::<Vec<_>>()
        });
        let unsaved_before_read: Vec<_> = self
            .owner_input_unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(base, recipient, _)| {
                base == &registration.base_url && recipient == &registration.agent_id
            })
            .cloned()
            .collect();
        let native_fences_before_read = self.native_fence_snapshot(registration);
        QueueReadSnapshot {
            held_before_read,
            native_before_read,
            unsaved_before_read,
            native_fences_before_read,
        }
    }

    fn reconcile_completed_queue_read(
        &self,
        name: &str,
        _registration: &Registration,
        snapshot: QueueReadSnapshot,
        queued: &HashSet<&str>,
        complete_ids: bool,
    ) {
        if !complete_ids {
            return;
        }
        match self
            .claude_delivery
            .reconcile_queue(&snapshot.held_before_read, queued)
        {
            Ok(true) => self.hub.invalidated(Listing::Activity),
            Ok(false) => {}
            Err(error) => self.set_queue_error(
                name,
                Some(format!(
                    "@{name}: Could not clean up expired approval requests — {error}"
                )),
            ),
        }
        self.reconcile_native_fences(&snapshot.native_fences_before_read, queued);
        // Release failed-save retry fences only for pre-read
        // selections confirmed absent by this complete snapshot.
        let mut unsaved = self
            .owner_input_unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in snapshot.unsaved_before_read {
            if !queued.contains(key.2.as_str()) {
                unsaved.remove(&key);
            }
        }
        drop(unsaved);
        // A complete authenticated snapshot confirms these
        // pre-existing pending deliveries have settled/expired.
        // Never infer retirement from a truncated queue page or
        // a pin created while this read was in flight.
        let retired: Vec<_> = snapshot
            .native_before_read
            .into_iter()
            .filter(|pin| !queued.contains(pin.delivery_id.as_str()))
            .collect();
        let _ = self
            .store
            .update(|store| store.retire_owner_inputs(&retired));
    }

    async fn handle_drain_error(
        &self,
        name: &str,
        registration: &Registration,
        token: &Secret,
        error: relaycast::RelayError,
    ) {
        // A gate agent's token expired or was revoked: it registers
        // again, once, and its queue is read with the new token.
        if registration.gate.is_some()
            && crate::relay::sdk_gaps::is_gate_unauthenticated(&error)
            && self.current(registration)
        {
            match self.renew_gate_registration(name, Some(token)).await {
                crate::relay::agents::Renewal::Renewed => self.request_drain(name),
                crate::relay::agents::Renewal::Stopped
                | crate::relay::agents::Renewal::NotRenewed => {
                    let message = self
                        .gate_error(name)
                        .unwrap_or_else(|| RpcError::from_relaycast(&error).message);
                    self.set_queue_error(name, Some(format!("@{name}: {message}")));
                }
            }
            return;
        }
        // An agent removed while its queue was read reports nothing.
        if self.current(registration) {
            let mapped = RpcError::from_relaycast(&error);
            self.set_queue_error(name, Some(format!("@{name}: {}", mapped.message)));
        }
    }

    fn set_queue_error(&self, name: &str, error: Option<String>) {
        let first = {
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match error {
                Some(error) => state.queue_errors.insert(name.into(), error),
                None => state.queue_errors.remove(name),
            };
            state.queue_errors.values().next().cloned()
        };
        self.hub
            .update(|status| status.agents.delivery_error = first);
    }

    /// Reads the agent's queue again after `units` retry units, if it is
    /// still on the relay then.
    pub(super) fn drain_later(self: &Arc<Core>, registration: &Registration, units: f64) {
        let core = self.clone();
        let registration = registration.clone();
        let delay = self.config.delivery_timing.retry_unit.mul_f64(units);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if core.current(&registration) {
                core.request_drain(&registration.name);
            }
        });
    }

    /// The safety net under push, until shutdown. A pass in progress
    /// finishes first.
    pub async fn delivery_loop(self: Arc<Core>) {
        let mut stopping = self.shutdown_requested();
        while !*stopping.borrow() {
            // Include the work in this pass in the poll interval. A slow
            // heartbeat cohort must not add another full sleep afterwards.
            let started = tokio::time::Instant::now();
            self.poll_once().await;
            // Re-evaluate after the pass: a newly joined Connect or a push
            // disconnect must select the fast cadence immediately.
            tokio::select! {
                _ = tokio::time::sleep_until(self.poll_deadline(started.into_std(), Instant::now()).into()) => {}
                _ = stopping.changed() => {}
            }
        }
    }

    /// Waits until every agent's line of work has stopped.
    pub(crate) async fn deliveries_stopped(&self) {
        while !self
            .delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lines
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
