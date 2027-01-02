//! Provider-specific `SessionDirectory` helper implementations for `LocalSessions`.

use super::*;
use crate::relay::local::codex_homes::RuntimeCheck;

impl LocalSessions {
    pub(super) fn mobile_claude_runtime_impl(
        &self,
        target: &Target,
        caller_pid: i32,
    ) -> Option<crate::relay::mobile_handoff::Runtime> {
        if !crate::relay::claude_mobile_plugin::supported()
            || target.kind != SessionKind::ClaudeTerminal
        {
            return None;
        }
        let registry = claude::registry(&self.config.claude, &*self.table);
        let mut matches = registry
            .sessions
            .iter()
            .filter(|session| session.session_id == target.id);
        let session = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        if !crate::relay::claude_mobile_plugin::native_input_supported(session, &*self.table) {
            return None;
        }
        // The native Mods HTTP client runs inside Claude itself. A tool,
        // shell, or bridge-helper child is not a trusted native permission
        // or result source, even when ordinary Relay routes identify it.
        if caller_pid != session.pid {
            return None;
        }
        let process = self.table.process(session.pid)?;
        if process.uid != self.config.uid
            || !claude_start_matches(
                self.table.start_clock(),
                session.proc_start.as_deref()?,
                &process,
            )
        {
            return None;
        }
        Some(crate::relay::mobile_handoff::Runtime {
            pid: process.pid,
            start: process.start,
            idle: session.is_idle(),
        })
    }

    pub(super) fn claude_host_owns_input_impl(&self, target: &Target) -> Option<bool> {
        if target.kind != SessionKind::ClaudeTerminal {
            return None;
        }
        let registry = claude::registry(&self.config.claude, &*self.table);
        let mut matches = registry
            .sessions
            .iter()
            .filter(|session| session.session_id == target.id);
        let session = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        // The registry names the session; the live process must be its own.
        let process = self.table.process(session.pid)?;
        if process.uid != self.config.uid
            || !claude_start_matches(
                self.table.start_clock(),
                session.proc_start.as_deref()?,
                &process,
            )
        {
            return None;
        }
        Some(claude::host_owns_input(&*self.table, session))
    }

    pub(super) fn codex_app_host_owns_input_impl(&self, target: &Target) -> Option<bool> {
        if target.kind != SessionKind::Codex {
            return None;
        }
        codex::processes::codex_app_executable(&*self.table, self.config.uid, &target.id)?;
        // Asked in the Codex home the thread is proven in.
        let config = self.codex_config_for(&target.id)?;
        // Older Codex app builds can still expose a native window owner. Its
        // exact route takes precedence over the app server's queue route.
        let thread = codex::recent_threads(&config, 500)
            .into_iter()
            .find(|thread| thread.id.eq_ignore_ascii_case(&target.id))
            .map(|thread| thread.id)
            .unwrap_or_else(|| target.id.clone());
        let owners = codex::ipc::open_threads(&config.ipc_socket, std::slice::from_ref(&thread));
        Some(!owners.contains_key(&thread))
    }

    pub(super) fn mobile_claude_idle_impl(&self, target: &Target) -> Option<bool> {
        if target.kind != SessionKind::ClaudeTerminal {
            return None;
        }
        let registry = claude::registry(&self.config.claude, &*self.table);
        let mut matches = registry
            .sessions
            .iter()
            .filter(|session| session.session_id == target.id);
        let session = matches.next()?;
        matches.next().is_none().then(|| session.is_idle())
    }

    /// Combine live routes with internal evidence of loaded user chats.
    pub(super) fn automatic_candidates_impl(
        &self,
    ) -> Vec<crate::relay::sessions::AutomaticCandidate> {
        use crate::relay::sessions::AutomaticCandidate;
        let admitted = self.admission_check();
        let mut rows = self.fresh_sessions();
        if let Some(t3) = &self.t3 {
            t3.resolve_ui_directories(&mut rows);
        }
        let mut found: HashMap<Target, AutomaticCandidate> = rows
            .into_iter()
            .filter_map(|session| {
                let source_admitted = admitted(&session)?;
                let mut candidate = AutomaticCandidate::live(session)?;
                candidate.source_admitted = source_admitted;
                Some(candidate)
            })
            .map(|c| (c.session.target.clone(), c))
            .collect();
        for (session, proof) in self.codex_runtime_sessions() {
            if self.runtime_admitted(&session) {
                found
                    .entry(session.target.clone())
                    // A hook-backed live row still depends on this exact
                    // runtime proof. Keep it for the admission recheck.
                    .and_modify(|candidate| candidate.runtime = Some(proof.clone()))
                    .or_insert(AutomaticCandidate {
                        session,
                        runtime: Some(proof),
                        source_admitted: false,
                    });
            }
        }
        found.into_values().collect()
    }

    /// A discovery result must still prove its authority at admission.
    pub(super) fn automatic_candidate_current_impl(
        &self,
        candidate: &crate::relay::sessions::AutomaticCandidate,
    ) -> bool {
        let admission = self.config.sources.remote.admission(&candidate.session);
        if admission == Some(false) || (candidate.source_admitted && admission != Some(true)) {
            return false;
        }
        if candidate.session.target.kind == SessionKind::T3 {
            return self
                .t3
                .as_ref()
                .and_then(|t3| t3.current_ui_session(&candidate.session))
                .is_some_and(|session| {
                    session.directory == candidate.session.directory
                        && self.runtime_admitted(&session)
                });
        }
        let Some(proof) = candidate.runtime.as_ref() else {
            // A Codex row's home may have been turned off since it was
            // read: recheck its sharing before admitting it.
            return candidate.session.live
                && (candidate.session.target.kind != SessionKind::Codex
                    || self.codex_candidate_current(&candidate.session.target.id));
        };
        // Rechecked in the shared Codex home the chat is proven in now.
        let Some(home) = self.runtime_home(proof, RuntimeCheck::Current) else {
            return false;
        };
        candidate.session.target.kind == SessionKind::Codex
            && candidate.session.target.id == proof.thread()
            && codex::threads::read_runtime_user(&home, proof.thread(), || {
                proof.has_native_user_turn(&*self.table)
            })
            .is_some_and(|thread| {
                thread.directory == candidate.session.directory
                    && self.runtime_admitted(&candidate.session)
            })
    }

    /// Fleet ownership excludes lifetime presence; directory admission does not.
    pub(super) fn present_targets_impl(&self, discovered: &[DiscoveredSession]) -> HashSet<Target> {
        let mut targets: HashSet<_> = discovered
            .iter()
            .filter(|s| s.live)
            .map(|s| s.target.clone())
            .collect();
        let runtime = self
            .codex_runtime_sessions()
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        targets.extend(
            self.without_fleet_owned(runtime)
                .into_iter()
                .map(|s| s.target),
        );
        targets
    }

    /// A hand-registered Codex thread stays present while a trusted Codex of
    /// this user holds its writer lock: the proof its registration accepted.
    /// A fleet-owned thread is not, as in `present_targets`.
    pub(super) fn registered_present_impl(&self, targets: &[Target]) -> HashSet<Target> {
        let codex: Vec<&Target> = {
            let owned = self
                .fleet_owned
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            targets
                .iter()
                .filter(|t| t.kind == SessionKind::Codex && !owned.contains(&fleet_key(t)))
                .collect()
        };
        // Each thread is asked in the Codex home it is in.
        let homes = crate::relay::local::codex_homes::HomeSet::read(&self.config);
        let mut present = HashSet::new();
        for (config, targets) in homes.group(&self.codex_home_index, codex) {
            let live = codex::live_threads(
                &config,
                &*self.table,
                self.config.uid,
                targets.iter().map(|t| t.id.as_str()),
            );
            present.extend(
                targets
                    .into_iter()
                    .filter(|t| live.contains(&t.id.to_lowercase()))
                    .cloned(),
            );
        }
        present.extend(self.aside_present(targets));
        present
    }

    pub(super) fn archived_impl(&self, targets: &[Target]) -> HashSet<Target> {
        let of_kind = |kinds: &[SessionKind]| {
            targets
                .iter()
                .filter(|target| kinds.contains(&target.kind))
                .map(|target| target.id.as_str())
                .collect::<Vec<_>>()
        };
        // Each thread's archive is read in the Codex home it is in.
        // A thread with no recorded home is looked for among archived rows
        // too (`HomeSet::archived`).
        let codex = crate::relay::local::codex_homes::HomeSet::read(&self.config).archived(
            &self.codex_home_index,
            targets.iter().filter(|t| t.kind == SessionKind::Codex),
        );
        let opencode = of_kind(&[SessionKind::OpenCode, SessionKind::OpenCodeOpen]);
        let opencode = crate::relay::opencode::archived_ids(&self.config.opencode, opencode);
        let aside = self.aside_archived(targets);
        let t3 = self
            .t3
            .as_ref()
            .map(|t3| t3.archived_ui_targets(targets))
            .unwrap_or_default();
        // A Claude app session's archive is learned from the send it
        // refuses; the other kinds have no archive.
        targets
            .iter()
            .filter(|target| match target.kind {
                SessionKind::Codex => codex.contains(&target.id),
                SessionKind::OpenCode | SessionKind::OpenCodeOpen => opencode.contains(&target.id),
                SessionKind::Aside => aside.contains(target.id.as_str()),
                SessionKind::T3 => t3.contains(target),
                _ => false,
            })
            .cloned()
            .collect()
    }

    pub(super) fn caller_among_held_impl(
        &self,
        original: ProcessInfo,
        claimed: &Target,
    ) -> Option<DiscoveredSession> {
        let pid = original.pid;
        if self.table.process(pid)? != original {
            return None;
        }
        // Everything under an OpenClaw Gateway is the Gateway's agent, never
        // a session a host below it holds.
        if self.openclaw_caller(pid).is_some()
            || !matches!(
                self.caller(pid),
                Err(CallerMiss::Unattributed
                    | CallerMiss::Contested(_)
                    | CallerMiss::CodexHistoryUnavailable
                    | CallerMiss::CodexWitness(_))
            )
        {
            return None;
        }
        if !self.held_by_host(pid).contains(claimed) {
            return None;
        }
        let row = self.caller_row(claimed.clone());
        // Still the same caller once its row is read.
        (self.table.process(pid) == Some(original)).then_some(row)
    }

    pub(super) fn opencode_plugin_caller_impl(
        &self,
        pid: i32,
        session_id: &str,
    ) -> Option<DiscoveredSession> {
        if !self.config.opencode_open || !crate::relay::opencode::is_session_id(session_id) {
            return None;
        }
        let table = &*self.table;
        let uid = self.config.uid;
        let caller = table.process(pid).filter(|process| process.uid == uid)?;
        // Everything under an OpenClaw Gateway is the Gateway's agent, never
        // a session a host below it holds (as `caller_among_held`).
        if self.openclaw_caller(pid).is_some() {
            return None;
        }
        // A server Agent Relay runs is reached by its own route, not the
        // plugin's (`opencode::managed`).
        if table
            .environment_var(pid, crate::relay::opencode_serve::MARKER)
            .is_some()
        {
            return None;
        }
        let holds = crate::relay::opencode::open_processes(&self.config.opencode, table, uid)
            .into_iter()
            .find(|process| process.pid == pid)?
            .sessions
            .iter()
            .any(|session| session.session_id == session_id);
        if !holds {
            return None;
        }
        let row = self.caller_row(Target::new(SessionKind::OpenCodeOpen, session_id));
        // Still the same process once its record is read.
        (table.process(pid) == Some(caller)).then_some(row)
    }

    pub(super) fn codex_hook_turn_matches_impl(&self, pid: i32, thread: &str, turn: &str) -> bool {
        let Some(path) = self
            .codex_config_for(thread)
            .and_then(|config| codex::rollout::rollout_path(&config, thread))
        else {
            return false;
        };
        crate::relay::process::with_codex_hook_rollout(
            &*self.table,
            pid,
            self.config.uid,
            thread,
            &path,
            |verified_path| {
                codex::rollout::RolloutSummary::read(verified_path)
                    .is_some_and(|summary| summary.active_turn.as_deref() == Some(turn))
            },
        )
    }

    pub(super) fn managed_authority_impl(
        &self,
        target: &Target,
    ) -> Option<crate::relay::managed_sessions::ManagedAuthority> {
        if !matches!(target.kind, SessionKind::Grok | SessionKind::GrokOpen) {
            return self.managed.as_ref()?.authority(target);
        }
        match grok_route(&self.config, &self.table, self.managed.as_deref(), target) {
            GrokRoute::Managed(binding) => Some(binding.authority()),
            GrokRoute::Existing(binding) => Some(ManagedAuthority {
                workspace_id: binding.workspace_id,
                owner_id: binding.owner_id,
                owner_uid: binding.owner_uid,
            }),
            GrokRoute::Ambiguous | GrokRoute::Unavailable | GrokRoute::None => None,
        }
    }
}
