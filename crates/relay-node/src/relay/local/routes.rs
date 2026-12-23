//! Provider route identity and reply transport selection.
use super::*;

impl LocalConfig {
    /// The Pi-style extension route that serves `kind`, if any.
    pub fn extension(&self, kind: SessionKind) -> Option<&crate::relay::pi::PiConfig> {
        match kind {
            SessionKind::Pi => Some(&self.pi),
            SessionKind::Omp => Some(&self.omp),
            _ => None,
        }
    }
}

impl LocalSessions {
    pub(super) fn live_route_binding(&self, target: &Target) -> Option<String> {
        if let Some(extension) = self.config.extension(target.kind) {
            return crate::relay::pi::binding(extension, &*self.table, self.config.uid, &target.id)
                .map(|binding| binding.reference);
        }
        if target.kind != SessionKind::GrokOpen {
            return None;
        }
        match existing_grok_claim(
            &self.config,
            &self.table,
            self.managed.as_deref(),
            &target.id,
        ) {
            Ok(ExistingClaim::Free(binding)) => Some(binding.credential_reference),
            _ => None,
        }
    }

    /// [`crate::relay::sessions::SessionDirectory::route_accepts`]: a
    /// Pi-style registration follows its pin's successor chain.
    pub(super) fn live_route_accepts(
        &self,
        registration: &crate::relay::store::Registration,
    ) -> bool {
        if let Some(extension) = self.config.extension(registration.target.kind) {
            return crate::relay::pi::accepts_live(
                extension,
                &*self.table,
                self.config.uid,
                registration,
            );
        }
        self.live_route_binding(&registration.target)
            .is_some_and(|live| registration.route_binding.as_deref() == Some(live.as_str()))
    }
}

impl LocalInjector {
    /// Whether the session's process can be identified on the relay-send
    /// socket now, so a reply command it is given can work.
    /// Whether socket commands for this session must go through the probe
    /// rather than curl (see [`outbound::reply_hint`]).
    pub(super) fn needs_probe_client(&self, target: &Target) -> bool {
        match target.kind {
            SessionKind::Codex => codex::processes::needs_probe_reply_client(
                &*self.table,
                self.config.uid,
                &target.id,
            ),
            // OpenCode's shells are named by their session tag, and Grok's
            // tools by `GROK_SESSION_ID`; macOS hides both in Apple's curl but
            // shows them in the probe.
            SessionKind::OpenCode
            | SessionKind::OpenCodeOpen
            | SessionKind::GrokOpen
            | SessionKind::Grok => true,
            // So are a Cursor editor conversation's tools, by
            // `CURSOR_CONVERSATION_ID`. A Cursor CLI session's are named by
            // the `cursor-agent` holding it, which curl reaches as well.
            SessionKind::CursorCli => cursor_cli::held(
                &self.config.cursor,
                &*self.table,
                self.config.uid,
                &target.id,
            )
            .is_none(),
            _ => false,
        }
    }
}
