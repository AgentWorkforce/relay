use super::control;
use super::lifecycle::{terminal_connect_error, ExpiryCheck};
use super::poll_delivery::PollStep;
use super::session::ConnectSession;
use super::types::{connect_internal_error, log_connect_failure, ConnectAvailability};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::client;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::outbound::OutboundError;
use chrono::Utc;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub(super) fn heartbeat_due(last_ms: Option<i64>, now_ms: i64, interval: Duration) -> bool {
    last_ms.is_none_or(|last| {
        now_ms.saturating_sub(last) >= i64::try_from(interval.as_millis()).unwrap_or(i64::MAX)
    })
}

/// Marks an origin's pass finished when its task ends, however it ends.
struct OriginPass<'a>(&'a Core, &'a str);

impl Drop for OriginPass<'_> {
    fn drop(&mut self) {
        if let Some(gate) = self
            .0
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .control_origins
            .get_mut(self.1)
        {
            gate.in_flight = false;
        }
    }
}

impl Core {
    pub(crate) async fn poll_connects(self: &Arc<Self>) {
        let sessions: Vec<_> = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .values()
            .cloned()
            .collect();
        // Self-hosted rooms are read over their own installation's HTTP API,
        // and an installation that hangs must not hold anything else. Each
        // API origin's sessions run in their own task, apart from this sweep,
        // with at most one task per origin at a time, and an origin that
        // failed is skipped until its backoff expires. Hosted (Relaycast)
        // rooms keep this sweep as before.
        let mut origins: HashMap<String, Vec<ConnectSession>> = HashMap::new();
        let mut hosted = Vec::new();
        for session in sessions {
            if session.is_control_room() {
                origins
                    .entry(session.base_url.clone())
                    .or_default()
                    .push(session);
            } else {
                hosted.push(session);
            }
        }
        for (origin, group) in origins {
            let started = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .start_origin_pass(&origin, Utc::now().timestamp_millis());
            if !started {
                continue;
            }
            let core = Arc::clone(self);
            tokio::spawn(async move {
                let _pass = OriginPass(&core, &origin);
                for session in group {
                    let gated = core
                        .connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .origin_gated(&origin, Utc::now().timestamp_millis());
                    if gated {
                        break;
                    }
                    core.poll_connect_session(session).await;
                }
            });
        }
        for session in hosted {
            self.poll_connect_session(session).await;
        }
    }

    /// One read, inject and settle pass over one Connect credential.
    async fn poll_connect_session(self: &Arc<Self>, session: ConnectSession) {
        let workspace = self.relaycast_workspace_id_scope(
            &session.base_url,
            &session.connect_id,
            format!("Relay Connect {}", session.connect_id),
        );
        // A join-triggered poll and the periodic supervisor can overlap.
        // Serialize the complete read/inject/settle pass for this Connect
        // credential so one delivery cannot reach a session twice.
        let lock = self
            .agent_locks
            .get(&format!("connect:{}", session.agent_id));
        let _polling = lock.lock().await;
        // The seat as it is now: a rotation done while this pass waited
        // keeps the agent id but holds a new bearer.
        let Some(session) = self
            .connect_for(&session.target)
            .filter(|current| current.agent_id == session.agent_id)
        else {
            return;
        };
        let session = match self.confirm_connect_expiry(&session).await {
            ExpiryCheck::Open(session) => *session,
            ExpiryCheck::Gone(code) => {
                self.close_connect(&session, &code);
                return;
            }
        };
        // Every request with this credential refreshes its Relaycast
        // presence, so a session that is gone is neither heartbeated nor
        // read: its participants see it offline and its messages wait on
        // Relaycast for the session to run again, as a registration's do.
        if !self.connect_target_reachable(&session.target).await {
            self.connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .forget_heartbeat(&session.agent_id);
            return;
        }
        let Some(deliveries) = self.fetch_connect_deliveries(&session, &workspace).await else {
            return;
        };
        // Control-room acknowledgements, sent together after the pass.
        let mut acks: Vec<String> = Vec::new();
        // Whether reply hints use the probe client: one process-table
        // scan per pass, taken off the async workers, not one per message.
        let mut needs_probe: Option<bool> = None;
        for delivery in deliveries.into_iter().filter(|d| d.is_pending()) {
            let step = self
                .process_connect_delivery(
                    &session,
                    &workspace,
                    &mut acks,
                    &mut needs_probe,
                    delivery,
                )
                .await;
            if step == PollStep::Break {
                break;
            }
        }
        self.flush_control_acks(&session, acks).await;
    }

    async fn fetch_connect_deliveries(
        &self,
        session: &ConnectSession,
        workspace: &WorkspaceScope,
    ) -> Option<Vec<Delivery>> {
        if session.is_control_room() {
            // A self-hosted room has no Relaycast presence to heartbeat:
            // its messages are read and acknowledged over its HTTP API.
            return match self.read_control_inbox(session).await {
                None => None,
                Some(Ok(items)) => Some(items),
                Some(Err(error)) => {
                    self.handle_control_inbox_error(session, &error).await;
                    None
                }
            };
        }
        if !self.heartbeat_hosted_connect(session, workspace).await {
            return None;
        }
        self.read_hosted_inbox(session, workspace).await
    }

    async fn handle_control_inbox_error(&self, session: &ConnectSession, error: &OutboundError) {
        if terminal_connect_error(error) {
            self.close_connect(session, &error.code);
        } else if error.code == "connect_unauthorized" {
            if let Ok(ConnectAvailability::Gone { code, .. }) =
                self.connect_availability(session).await
            {
                self.close_connect(session, &code);
            }
        }
    }

    /// Returns `false` if the Connect was closed and polling should stop.
    async fn heartbeat_hosted_connect(
        &self,
        session: &ConnectSession,
        workspace: &WorkspaceScope,
    ) -> bool {
        let is_due = {
            let now = crate::relay::state::now_ms();
            let state = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            heartbeat_due(
                state.last_heartbeat_ms.get(&session.agent_id).copied(),
                now,
                self.config.delivery_timing.heartbeat,
            )
        };
        if !is_due || !self.relaycast_write_allowed(workspace) {
            return true;
        }
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_heartbeat_ms
            .insert(session.agent_id.clone(), crate::relay::state::now_ms());
        let result = client::heartbeat(&session.base_url, &session.token).await;
        self.observe_relaycast_write_result(workspace, &result);
        match result {
            Ok(()) => true,
            Err(error) => !self.handle_relaycast_error(session, error).await,
        }
    }

    async fn read_hosted_inbox(
        &self,
        session: &ConnectSession,
        workspace: &WorkspaceScope,
    ) -> Option<Vec<Delivery>> {
        // An idle or failing inbox is read less and less often.
        let result = self.read_connect_inbox(session, workspace).await?;
        match result {
            Ok(items) => Some(items),
            Err(error) => {
                self.handle_relaycast_error(session, error).await;
                None
            }
        }
    }

    /// Closes the Connect if `error` proves the room is gone; returns `true`
    /// when closed.
    async fn handle_relaycast_error(
        &self,
        session: &ConnectSession,
        error: relaycast::RelayError,
    ) -> bool {
        if matches!(
            error,
            relaycast::RelayError::Api {
                status: 404 | 410,
                ..
            }
        ) {
            self.close_connect(session, "connect_ended");
            return true;
        }
        if error.is_auth_rejection() {
            if let Ok(ConnectAvailability::Gone { code, .. }) =
                self.connect_availability(session).await
            {
                self.close_connect(session, &code);
                return true;
            }
        }
        false
    }

    /// One call to a self-hosted room's HTTP API with the session's bearer.
    pub(crate) async fn control_call(
        &self,
        session: &ConnectSession,
        method: &'static str,
        operation: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, OutboundError> {
        let client = self.plugins.connect_cloud.clone();
        let request = session.control_request(method, operation, body, timeout);
        let answer = tokio::task::spawn_blocking(move || client.control(request))
            .await
            .unwrap_or_else(|_| Err(connect_internal_error(operation, &session.connect_id)));
        // An installation that did not answer, or failed, is backed off by
        // the sweep; any answer from it clears that.
        let unreachable = matches!(&answer, Err(error) if error.status >= 500
            && error.code != "connect_busy"
            && error.code != "connect_internal_error");
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_origin_result(
                &session.base_url,
                unreachable,
                Utc::now().timestamp_millis(),
            );
        if let Err(error) = &answer {
            if error.status >= 500 || error.status == 429 {
                log_connect_failure(
                    operation,
                    &session.connect_id,
                    &error.code,
                    &format!("http_{}", error.status),
                );
            }
        }
        answer
    }

    /// Reads a self-hosted room's inbox when it is due; `None` when this
    /// pass skips it.
    ///
    /// Poll model: Control's inbox can long-poll for up to 25 s, but the
    /// Connect pass is one sequential sweep holding each credential's lock,
    /// and the delivery loop starts the next sweep only when this one is done.
    /// A 25 s wait here would hold every other joined room's delivery, and an
    /// idle seat would pin one of Control's bounded waiters (one per seat,
    /// 200 per pod) all the time. So the read does not wait (`wait_ms: 0`)
    /// and is paced like a Relaycast inbox ([`super::super::connect_inbox`]): every
    /// pass while messages arrive or the session is sending, backing off to
    /// the idle bound otherwise. Control's `retry_after_ms` and 429 set the
    /// earliest next read.
    async fn read_control_inbox(
        &self,
        session: &ConnectSession,
    ) -> Option<Result<Vec<Delivery>, OutboundError>> {
        let now = Utc::now().timestamp_millis();
        if self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .control_not_before_ms
            .get(&session.agent_id)
            .is_some_and(|after| *after > now)
        {
            return None;
        }
        let started = std::time::Instant::now();
        if !self.connect_inbox_due(&session.agent_id, started) {
            return None;
        }
        let result = self
            .control_call(
                session,
                "POST",
                "inbox",
                Some(control::inbox_body(0, &[])),
                control::CONTROL_POLL_TIMEOUT,
            )
            .await
            .map(|body| control::parse_inbox(&body));
        let pause_ms = match &result {
            Ok(inbox) => inbox.retry_after_ms.map(|ms| ms.min(60_000) as i64),
            Err(error) if error.status == 429 || error.code == "connect_busy" => Some(5_000),
            Err(_) => None,
        };
        let pending = result
            .as_ref()
            .is_ok_and(|inbox| !inbox.deliveries.is_empty());
        {
            let mut state = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match pause_ms {
                Some(ms) => {
                    state
                        .control_not_before_ms
                        .insert(session.agent_id.clone(), now.saturating_add(ms));
                }
                None => {
                    state.control_not_before_ms.remove(&session.agent_id);
                }
            }
            let seats: HashSet<String> = state
                .sessions
                .values()
                .map(|seat| seat.agent_id.clone())
                .collect();
            state
                .control_not_before_ms
                .retain(|agent_id, _| seats.contains(agent_id));
        }
        self.record_connect_inbox_read(&session.agent_id, pending, started);
        Some(result.map(|inbox| inbox.deliveries))
    }

    /// Settles one delivery after its local outcome was durably recorded:
    /// acknowledged when `failure` is `None`, failed with it otherwise.
    ///
    /// A self-hosted Control room has no failure settlement: its delivery is
    /// pending until acknowledged. A refused or in-doubt message is final
    /// here too (the ledger keeps why, for status), so it is acknowledged,
    /// otherwise Control would return it on every read. The id is collected
    /// and sent with [`Core::flush_control_acks`] at the end of the pass.
    pub(super) async fn settle_connect_delivery(
        &self,
        session: &ConnectSession,
        workspace: &WorkspaceScope,
        acks: &mut Vec<String>,
        delivery_id: &str,
        failure: Option<&str>,
    ) {
        if session.is_control_room() {
            if !acks.iter().any(|id| id == delivery_id) {
                acks.push(delivery_id.to_string());
            }
            return;
        }
        match failure {
            None => {
                let _ = self
                    .relaycast_ack(workspace, &session.base_url, &session.token, delivery_id)
                    .await;
            }
            Some(detail) => {
                let _ = self
                    .relaycast_fail(
                        workspace,
                        &session.base_url,
                        &session.token,
                        delivery_id,
                        detail,
                        false,
                    )
                    .await;
            }
        }
    }

    /// Acknowledges a self-hosted room's settled deliveries, at most 100 per
    /// inbox call as Control allows. Every id here was settled in the ledger
    /// first, so a lost acknowledgement only makes Control return the
    /// delivery again, and the next pass acknowledges it without injecting
    /// it twice.
    pub(super) async fn flush_control_acks(&self, session: &ConnectSession, acks: Vec<String>) {
        if acks.is_empty() || !session.is_control_room() {
            return;
        }
        for chunk in acks.chunks(100) {
            let body = control::inbox_body(0, chunk);
            match self
                .control_call(
                    session,
                    "POST",
                    "inbox",
                    Some(body),
                    control::CONTROL_POLL_TIMEOUT,
                )
                .await
            {
                Ok(answer) => {
                    // The same call returns what is still pending: read it at
                    // the next pass instead of after an idle pause.
                    if !control::parse_inbox(&answer).deliveries.is_empty() {
                        self.wake_connect_inbox(session);
                    }
                }
                Err(error) => {
                    log_connect_failure(
                        "acknowledge",
                        &session.connect_id,
                        &error.code,
                        &format!("http_{}", error.status),
                    );
                    if terminal_connect_error(&error) {
                        self.close_connect(session, &error.code);
                    }
                    return;
                }
            }
        }
    }
}
