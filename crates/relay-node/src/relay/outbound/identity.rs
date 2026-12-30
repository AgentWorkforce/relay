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
        let give_up = tokio::time::Instant::now() + caller::WAIT;
        let has_token = SEND_TOKEN
            .try_with(|token| token.is_some())
            .unwrap_or(false);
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
            Err(CallerMiss::Unattributed) => self
                .token_caller_or_unattributed(pid, original)
                .await,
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

    /// The session a send token names (`relay::session_tokens`), for a
    /// caller the kernel leaves unattributed: only on a send route that
    /// carried one (`SEND_TOKEN`), only while `session_send_tokens` is on,
    /// only for the registration the token was minted for, and only when
    /// that session is one the caller's own host process holds
    /// (`SessionDirectory::caller_among_held`). Anything else names nobody.
    async fn token_caller(&self, original: Option<ProcessInfo>) -> Option<DiscoveredSession> {
        let original = original?;
        let token = SEND_TOKEN.try_with(Clone::clone).ok().flatten()?;
        if !crate::relay::session_tokens::well_formed(&token)
            || !self.core.store.read(|store| store.session_send_tokens_on())
        {
            return None;
        }
        let (target, agent_id) = self.core.session_tokens.target_of(&token)?;
        let current = self
            .core
            .store
            .read(|store| store.registration_for(&target).map(|r| r.agent_id.clone()));
        if current.as_deref() != Some(agent_id.as_str()) {
            return None;
        }
        let directory = self.core.plugins.sessions.clone();
        tokio::task::spawn_blocking(move || directory.caller_among_held(original, &target))
            .await
            .ok()
            .flatten()
    }

    /// The caller's session, its registration and the token it acts with.
    pub(super) async fn authorize(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<(DiscoveredSession, Registration, Secret), OutboundError> {
        let session = self.identify(pid, uid).await?;
        let registration = self
            .core
            .once_spawns_save(|store| store.registration_for(&session.target).cloned())
            .await
            .ok_or_else(|| OutboundError::not_registered())?;
        let (registration, token) =
            self.core
                .agent_credential(&registration.name)
                .ok_or_else(|| {
                    OutboundError::new(
                        403,
                        "not_a_relay_session",
                        format!("@{} has no token in this app.", registration.name),
                    )
                })?;
        Ok((session, registration, token))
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

tokio::task_local! {
    /// The send token a send route's request carried, for `identify`.
    static SEND_TOKEN: Option<String>;
}

/// Runs `body` with `token` as the send token `identify` may use.
pub(crate) async fn with_send_token<T>(
    token: Option<String>,
    body: impl std::future::Future<Output = T>,
) -> T {
    SEND_TOKEN.scope(token, body).await
}
