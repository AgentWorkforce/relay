//! The send token a send route's request may carry, and the session it names.

use super::Outbound;
use crate::relay::process::ProcessInfo;
use crate::relay::sessions::DiscoveredSession;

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

/// The send token the running request carries.
pub(super) fn carried() -> Option<String> {
    SEND_TOKEN.try_with(Clone::clone).ok().flatten()
}

impl Outbound {
    /// The session a send token names (`relay::session_tokens`), for a
    /// caller the kernel leaves unattributed: only on a send route that
    /// carried one (`SEND_TOKEN`), only while `session_send_tokens` is on,
    /// only for the registration the token was minted for, and only when
    /// that session is one the caller's own host process holds
    /// (`SessionDirectory::caller_among_held`). Anything else names nobody.
    pub(super) async fn token_caller(
        &self,
        original: Option<ProcessInfo>,
    ) -> Option<DiscoveredSession> {
        let original = original?;
        let token = carried()?;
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
}
