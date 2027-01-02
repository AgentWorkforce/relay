//! Caller identification, runtime discovery, and auto-activation predicates
//! for `LocalSessions`.

use super::*;
use crate::relay::local::codex_homes::RuntimeCheck;

/// A caller's title when its session's own state names none.
fn fallback_title(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::T3 => "T3 Code thread",
        SessionKind::External => "External session",
        SessionKind::Droid => "Factory Droid session",
        SessionKind::Codex => "Codex session",
        SessionKind::ClaudeTerminal | SessionKind::ClaudeCloud => "Claude Code session",
        SessionKind::Grok | SessionKind::GrokOpen => "Grok session",
        SessionKind::OpenCode | SessionKind::OpenCodeOpen => "OpenCode session",
        SessionKind::MuseOpen => "Muse session",
        SessionKind::Devin => "Devin session",
        SessionKind::CursorCli => "Cursor CLI session",
        SessionKind::Copilot => "Copilot chat",
        SessionKind::Antigravity => "Antigravity session",
        SessionKind::Aside => "Aside chat",
        SessionKind::OpenClaw => "OpenClaw agent",
        SessionKind::Hermes => "Hermes",
        SessionKind::Pi => "Pi session",
        SessionKind::Omp => "Oh My Pi session",
    }
}

impl LocalSessions {
    pub(super) fn caller_for(
        &self,
        pid: i32,
        caller_use: CallerUse,
    ) -> Result<DiscoveredSession, CallerMiss> {
        // Everything under this user's OpenClaw Gateway is the Gateway's
        // agent, including its Codex runtime and the shells that it runs.
        crate::relay::antigravity::proof::lookup(&*self.table, || {
            let target = match self.openclaw_caller(pid) {
                Some(caller) => caller?,
                None => self.caller_target_for(pid, caller_use)?,
            };
            Ok(self.caller_row(target))
        })
    }

    /// The row for a caller's session `target`, named from its own state.
    pub(super) fn caller_row(&self, target: Target) -> DiscoveredSession {
        // Named from the session's own state, never by scanning every
        // process: identifying a caller reads only its ancestry.
        let found = match target.kind {
            SessionKind::ClaudeTerminal => self.claude_caller_row(&target),
            SessionKind::Droid | SessionKind::Codex | SessionKind::Grok | SessionKind::GrokOpen => {
                self.primary_caller_row(&target)
            }
            SessionKind::MuseOpen
            | SessionKind::OpenCodeOpen
            | SessionKind::Devin
            | SessionKind::Copilot
            | SessionKind::Antigravity
            | SessionKind::Aside
            | SessionKind::CursorCli
            | SessionKind::Pi
            | SessionKind::Omp => self.secondary_caller_row(&target),
            SessionKind::External
            | SessionKind::ClaudeCloud
            | SessionKind::OpenCode
            | SessionKind::OpenClaw
            | SessionKind::Hermes
            | SessionKind::T3 => None,
        };
        found
            .map(|s| DiscoveredSession { live: true, ..s })
            .unwrap_or_else(|| DiscoveredSession {
                title: fallback_title(target.kind).into(),
                target,
                directory: None,
                updated_at_ms: None,
                holder: None,
                host: None,
                live: true,
            })
    }

    fn claude_caller_row(&self, target: &Target) -> Option<DiscoveredSession> {
        claude::terminal_session(&self.config.claude, &*self.table, &target.id).map(|session| {
            let host = if claude::is_paseo_chat(
                &*self.table,
                &session,
                &claude::registry(&self.config.claude, &*self.table).sessions,
            ) {
                Some(crate::relay::paseo::HOST.to_string())
            } else {
                crate::relay::conductor::host(session.cwd.as_deref())
            };
            DiscoveredSession {
                target: target.clone(),
                title: session.display_name(),
                directory: session.cwd.clone(),
                updated_at_ms: session.updated_at_ms,
                host,
                live: true,
                holder: Some(claude::holder(&session)),
            }
        })
    }

    fn primary_caller_row(&self, target: &Target) -> Option<DiscoveredSession> {
        match target.kind {
            SessionKind::Droid => crate::relay::droid::discover(
                &crate::relay::droid::DroidConfig::from_local(&self.config),
                &*self.table,
            )
            .into_iter()
            .find(|row| row.target == *target),
            SessionKind::Codex => self
                .codex_config_for(&target.id)
                .and_then(|config| codex::thread(&config, &target.id)),
            SessionKind::Grok => grok_caller::session(&self.config, &self.table, target),
            SessionKind::GrokOpen => crate::relay::grok::discover(
                &self.config.grok,
                &*self.table,
                self.config.uid,
                true,
                &|_| false,
            )
            .into_iter()
            .find(|row| row.target == *target),
            _ => None,
        }
    }

    fn secondary_caller_row(&self, target: &Target) -> Option<DiscoveredSession> {
        match target.kind {
            SessionKind::MuseOpen => crate::relay::muse::discover(
                &self.config.muse,
                &*self.table,
                self.config.uid,
                true,
                &|_| false,
            )
            .into_iter()
            .find(|row| row.target == *target),
            SessionKind::OpenCodeOpen => crate::relay::opencode::discover(
                &self.config.opencode,
                &*self.table,
                self.config.uid,
            )
            .into_iter()
            .find(|row| row.target == *target),
            SessionKind::Devin => crate::relay::devin::session(
                &self.config.devin,
                &*self.table,
                self.config.uid,
                &target.id,
            ),
            SessionKind::Copilot => crate::relay::copilot::session(
                &self.config.copilot,
                &*self.table,
                self.config.uid,
                &target.id,
            ),
            SessionKind::Antigravity => crate::relay::antigravity::session(
                &self.config.antigravity,
                &*self.table,
                self.config.uid,
                &target.id,
            ),
            SessionKind::Aside => self.aside_session(&target.id),
            SessionKind::CursorCli => crate::relay::cursor_cli::session(
                &self.config.cursor,
                &*self.table,
                self.config.uid,
                &target.id,
            ),
            // Its own flavor's bindings, the registries their holders keep
            // open: never a process scan.
            kind @ (SessionKind::Pi | SessionKind::Omp) => self
                .config
                .extension(kind)
                .map(|extension| {
                    crate::relay::pi::discover(extension, &*self.table, self.config.uid)
                })
                .unwrap_or_default()
                .into_iter()
                .find(|row| row.target == *target),
            _ => None,
        }
    }

    /// Current root user chats held by a runtime in every shared Codex
    /// home, each kept only when the chat is proven in that home alone
    /// (`runtime_home`). Independent of routing.
    pub(in crate::relay::local) fn codex_runtime_sessions(
        &self,
    ) -> Vec<(DiscoveredSession, crate::relay::process::CodexRuntimeProof)> {
        self.listed_codex_configs()
            .iter()
            .flat_map(|config| self.codex_runtime_sessions_in(config))
            .filter(|(_, proof)| self.runtime_home(proof, RuntimeCheck::Presence).is_some())
            .collect()
    }

    /// Current root user chats a runtime holds in the Codex home `config`.
    pub(in crate::relay::local) fn codex_runtime_sessions_in(
        &self,
        config: &CodexConfig,
    ) -> Vec<(DiscoveredSession, crate::relay::process::CodexRuntimeProof)> {
        crate::relay::process::codex_runtime_proofs(&*self.scans, self.config.uid, &config.home)
            .into_iter()
            .filter_map(|proof| {
                let thread = codex::threads::read_runtime_user(config, proof.thread(), || {
                    proof.has_native_user_turn(&*self.scans)
                })?;
                let session = DiscoveredSession {
                    target: Target::new(SessionKind::Codex, proof.thread().to_string()),
                    title: thread.title,
                    directory: thread.directory,
                    updated_at_ms: thread.updated_at_ms,
                    host: None,
                    live: false,
                    holder: None,
                };
                Some((session, proof))
            })
            .collect()
    }

    /// Apply directory and fleet policy before automatic registration.
    pub(super) fn runtime_admitted(&self, session: &DiscoveredSession) -> bool {
        session.directory.as_deref().is_some_and(|dir| {
            !is_under(Path::new(dir), &self.config.auto_activate_excluded_dirs)
                || self.in_forced_repository(dir)
        }) && !self.without_fleet_owned(vec![session.clone()]).is_empty()
    }

    /// Whether `directory` is in a repository the organization makes join
    /// the relay by itself, which no excluded directory keeps off.
    fn in_forced_repository(&self, directory: &str) -> bool {
        let source = self
            .forced_repositories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let entries = source.map(|source| source()).unwrap_or_default();
        crate::relay::repositories::matched(&entries, Some(directory)).is_some()
    }

    /// Whether automatic activation puts `session` on the relay: one
    /// predicate for activation itself and for `/setup/status`'s
    /// `auto_activates`, so the SessionStart hook never promises a join
    /// activation would not make.
    pub(super) fn activation_check(&self) -> impl Fn(&DiscoveredSession) -> bool + '_ {
        let admitted = self.admission_check();
        move |session| admitted(session).is_some()
    }

    /// An accepted row retains whether the source or local policy admitted it.
    pub(super) fn admission_check(&self) -> impl Fn(&DiscoveredSession) -> Option<bool> + '_ {
        let local = self.local_activation_check();
        move |session| {
            if !session.live {
                return None;
            }
            if let Some(admitted) = self.config.sources.remote.admission(session) {
                return admitted.then_some(true);
            }
            local(session).then_some(false)
        }
    }

    fn local_activation_check(&self) -> impl Fn(&DiscoveredSession) -> bool + '_ {
        let claude_registry = claude::registry(&self.config.claude, &*self.scans);
        move |session: &DiscoveredSession| self.session_locally_activates(session, &claude_registry)
    }

    fn session_locally_activates(
        &self,
        session: &DiscoveredSession,
        claude_registry: &claude::Registry,
    ) -> bool {
        if !session.live {
            return false;
        }
        if session.target.kind == SessionKind::Devin
            && session.host.as_deref() == Some(crate::relay::devin_cloud::CLOUD_HOST)
        {
            return false;
        }
        if let Some(admitted) = self.gateway_admits(session.target.kind) {
            return admitted;
        }
        let Some(directory) = session.directory.as_deref().map(Path::new) else {
            return false;
        };
        if is_under(directory, &self.config.auto_activate_excluded_dirs)
            && !directory
                .to_str()
                .is_some_and(|dir| self.in_forced_repository(dir))
        {
            return false;
        }
        match session.target.kind {
            SessionKind::ClaudeTerminal => {
                self.claude_terminal_activates(&session.target.id, claude_registry)
            }
            SessionKind::Codex
            | SessionKind::MuseOpen
            | SessionKind::OpenCodeOpen
            | SessionKind::Pi
            | SessionKind::Omp
            | SessionKind::CursorCli
            | SessionKind::Copilot
            | SessionKind::Antigravity => true,
            // A Grok TUI session is live only while a leader of this user is
            // running, the one route into it; registering it binds and proves
            // that leader first.
            SessionKind::GrokOpen => self.grok_open_reachable(&session.target.id),
            // A Devin row exists only while a `devin` process holds the
            // session's lock open. Devin Cloud rows return early above; any
            // other hosted row is never activated.
            SessionKind::Devin => session.host.is_none(),
            SessionKind::External
            | SessionKind::ClaudeCloud
            | SessionKind::Droid
            | SessionKind::Grok
            | SessionKind::OpenCode
            | SessionKind::OpenClaw
            | SessionKind::Hermes
            // An Aside chat never joins by itself: a message there acts
            // with that chat's signed-in browser, so only the person
            // puts one on the relay (`relay::aside`).
            | SessionKind::Aside => false,
            SessionKind::T3 => true,
        }
    }

    fn claude_terminal_activates(&self, id: &str, claude_registry: &claude::Registry) -> bool {
        claude::terminal_session(&self.config.claude, &*self.scans, id).is_some_and(|terminal| {
            claude::is_interactive_terminal(&*self.scans, &terminal)
                || claude::is_conductor_chat(
                    &*self.scans,
                    self.config.uid,
                    &terminal,
                    &claude_registry.sessions,
                )
                || claude::is_app_hosted_chat(&*self.scans, &terminal, claude_registry)
        })
    }
}
