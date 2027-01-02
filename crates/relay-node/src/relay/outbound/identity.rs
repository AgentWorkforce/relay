//! Caller identification, authorization, rate limiting, and optional send
//! token attribution for the relay-send socket.

use super::caller::{self, caller_session};
use super::{Outbound, OutboundError, RATE_LIMIT, RATE_WINDOW};
use crate::relay::process::ProcessInfo;
use crate::relay::sessions::{CallerMiss, DiscoveredSession};
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;

impl Outbound {
    /// The supported live session the caller runs inside, registered or
    /// not.
    pub async fn identify(&self, pid: i32, uid: u32) -> Result<DiscoveredSession, OutboundError> {
        if uid != self.uid {
            return Err(OutboundError::not_this_user());
        }
        if let Some(claimed) = super::aside::claimed() {
            return self.aside_caller(pid, claimed).await;
        }
        let give_up = tokio::time::Instant::now() + caller::WAIT;
        let has_token = super::send_token::carried().is_some();
        let original = if has_token {
            let directory = self.core.plugins.sessions.clone();
            tokio::task::spawn_blocking(move || directory.caller_process(pid))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        match caller_session(&self.core, pid).await {
            Ok(session) => Ok(session),
            Err(CallerMiss::Unreadable(file)) => Err(OutboundError::session_file_unreadable(&file)),
            Err(CallerMiss::CodexHistoryUnavailable) => self
                .token_caller(original)
                .await
                .ok_or_else(OutboundError::codex_history_unavailable),
            Err(CallerMiss::CodexWitness(refusal)) => self
                .token_caller(original)
                .await
                .ok_or_else(|| OutboundError::codex_witness_refused(pid, refusal)),
            Err(CallerMiss::Unattributed) => self.token_caller_or_unattributed(pid, original).await,
            // The token is not tried again after the wait. A token-bearing
            // request whose caller changed during the first look is refused.
            Err(CallerMiss::Contested(contest)) => {
                self.resolve_contested_caller(pid, has_token, original, *contest, give_up)
                    .await
            }
            Err(CallerMiss::NotASession) => {
                crate::relay::diagnostics::attribution_refused(pid, "socket_no_session_ancestor");
                Err(OutboundError::not_a_session())
            }
        }
    }

    async fn token_caller_or_unattributed(
        &self,
        pid: i32,
        original: Option<ProcessInfo>,
    ) -> Result<DiscoveredSession, OutboundError> {
        match self.token_caller(original).await {
            Some(session) => Ok(session),
            None => {
                crate::relay::diagnostics::attribution_refused(pid, "socket_caller_unattributed");
                Err(OutboundError::not_a_session())
            }
        }
    }

    async fn resolve_contested_caller(
        &self,
        pid: i32,
        has_token: bool,
        original: Option<ProcessInfo>,
        contest: crate::relay::sessions::Contest,
        give_up: tokio::time::Instant,
    ) -> Result<DiscoveredSession, OutboundError> {
        if has_token && original != Some(contest.caller) {
            crate::relay::diagnostics::attribution_refused(pid, "socket_contested_caller_changed");
            return Err(OutboundError::not_a_session());
        }
        if let Some(session) = self.token_caller(original).await {
            return Ok(session);
        }
        caller::settled(&self.core.plugins.sessions, contest, give_up)
            .await
            .map_err(|_| {
                crate::relay::diagnostics::attribution_refused(
                    pid,
                    "socket_contested_caller_unsettled",
                );
                OutboundError::not_a_session()
            })
    }

    /// The caller's session, its registration and the token it acts with.
    pub(super) async fn authorize(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<(DiscoveredSession, Registration, Secret), OutboundError> {
        let session = self.identify(pid, uid).await?;
        self.authorize_registered_session(session).await
    }

    pub(super) fn admit(&self, session_key: &str) -> Result<(), OutboundError> {
        let now = (self.clock)();
        let mut sent = self
            .sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recent = sent.entry(session_key.to_string()).or_default();
        while recent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= RATE_WINDOW)
        {
            recent.pop_front();
        }
        if recent.len() >= RATE_LIMIT {
            return Err(OutboundError::new(
                429,
                "rate_limited",
                format!(
                    "This session made {RATE_LIMIT} relay requests in the last minute; wait a moment."
                ),
            ));
        }
        recent.push_back(now);
        Ok(())
    }
}
