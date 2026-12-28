//! Session discovery and kernel-authenticated caller operations.
use super::*;
mod mobile_claude_roots;
use crate::relay::harness::sessions as facets;

impl SessionDirectory for LocalSessions {
    fn native_read_turn(
        &self,
        pid: i32,
        target: &Target,
        message_ref: &str,
        helper: &Path,
    ) -> Option<crate::relay::native_consumption::ReadTurn> {
        self.native_read_command(pid, target, message_ref, helper)
    }
    fn cursor_hook_matches(&self, pid: i32, conversation: &str) -> bool {
        self.openclaw_caller(pid).is_none()
            && cursor_cli::hook_caller(&self.config.cursor, &*self.table, pid, conversation)
                .is_some()
    }

    fn copilot_context_accepted(&self, sid: &str, context: &str) -> bool {
        crate::relay::copilot::context_accepted(&self.config.copilot, sid, context)
    }

    fn configure_copilot_helper(&self, executable: PathBuf) {
        self.config.copilot.set_helper(executable);
    }

    fn copilot_hook(&self, pid: i32, payload: &serde_json::Value) -> Option<serde_json::Value> {
        crate::relay::copilot::hook_answer(
            &self.config.copilot,
            &*self.table,
            self.config.uid,
            pid,
            payload,
        )
    }

    fn configure_antigravity_helper(&self, executable: PathBuf) {
        self.config.antigravity.set_helper(executable);
    }

    fn antigravity_hook(
        &self,
        pid: i32,
        payload: &serde_json::Value,
        still_current: &(dyn Fn() -> bool + Sync),
    ) -> Option<serde_json::Value> {
        crate::relay::antigravity::hook_answer(
            &self.config.antigravity,
            &*self.table,
            self.config.uid,
            pid,
            payload,
            still_current,
        )
    }

    fn antigravity_hook_with_advisory(
        &self,
        pid: i32,
        payload: &serde_json::Value,
        still_current: &(dyn Fn() -> bool + Sync),
        take: &mut dyn FnMut() -> bool,
    ) -> Option<serde_json::Value> {
        crate::relay::antigravity::hook_with_advisory(
            &self.config.antigravity,
            &*self.table,
            self.config.uid,
            pid,
            payload,
            still_current,
            take,
        )
    }

    fn antigravity_wake_candidate(
        &self,
        pid: i32,
        allowed: &(dyn Fn(&str, &str) -> bool + Sync),
        still_current: &(dyn Fn() -> bool + Sync),
    ) -> Option<String> {
        crate::relay::antigravity::wake_candidate(
            &self.config.antigravity,
            &*self.table,
            self.config.uid,
            pid,
            allowed,
            still_current,
        )
    }

    fn mobile_claude_config_roots(&self) -> std::collections::BTreeMap<Target, PathBuf> {
        mobile_claude_roots::read(&self.config.claude, &*self.table)
    }

    fn mobile_claude_incarnation(
        &self,
        expected: &crate::relay::mobile_handoff::Runtime,
    ) -> Option<bool> {
        Some(self.table.process(expected.pid).is_some_and(|process| {
            process.uid == self.config.uid && process.start == expected.start
        }))
    }

    fn mobile_claude_runtime(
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

    fn claude_host_owns_input(&self, target: &Target) -> Option<bool> {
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

    fn codex_app_host_owns_input(&self, target: &Target) -> Option<bool> {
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

    fn mobile_claude_idle(&self, target: &Target) -> Option<bool> {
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

    fn title_capability(
        &self,
        source: &str,
        session_id: &str,
    ) -> crate::relay::contract::agents::SessionTitleCapability {
        self.native_title_capability(source, session_id)
    }

    fn set_title(&self, source: &str, session_id: &str, title: &str) -> Result<String, String> {
        self.set_native_title(source, session_id, title)
    }

    fn sessions(&self) -> Vec<DiscoveredSession> {
        self.discovered_sessions()
    }

    /// What the remote sources hide, such as Devin reviews: never
    /// discovered, and a registration one left behind is not listed as an
    /// offline session either.
    fn hidden_sessions(&self) -> std::collections::HashSet<Target> {
        self.config.sources.remote.hidden(&self.config)
    }

    fn presentation_partitions(&self) -> Vec<SessionPartition> {
        facets::presentation_partitions()
    }

    fn discover_partition(&self, partition: SessionPartition) -> Option<Vec<DiscoveredSession>> {
        self.provider_sessions(partition)
    }

    fn discover_with_owners(
        &self,
        partition: SessionPartition,
        owners: &mut crate::relay::sessions::SessionOwners,
    ) -> Option<Vec<DiscoveredSession>> {
        self.provider_sessions_with_owners(partition, Some(owners))
    }

    fn refresh_presentation_authority(&self) {
        self.refresh_fleet_ownership();
    }

    fn presentation_hides(&self, target: &Target) -> bool {
        self.codex_unshared(target)
    }

    fn filter_presentation(&self, sessions: Vec<DiscoveredSession>) -> Vec<DiscoveredSession> {
        self.without_unshared_codex(self.without_fleet_owned(sessions))
    }

    fn find_session(&self, target: &Target) -> Option<DiscoveredSession> {
        // Looked up by id: the listing holds only the newest chats.
        if target.kind == SessionKind::Aside {
            return crate::relay::aside::session(
                &self.config.aside,
                &*self.table,
                self.config.uid,
                &target.id,
            );
        }
        // Explicit registration does not trust presentation's retained rows.
        self.refresh_fleet_ownership();
        self.without_fleet_owned(self.provider_sessions(SessionPartition::for_target(target))?)
            .into_iter()
            .find(|row| &row.target == target)
    }

    fn navigation(&self, target: &Target) -> crate::relay::contract::agents::SessionNavigation {
        use crate::relay::{contract::agents::SessionNavigation, harness::runtime};
        let Some(provider) = runtime::catalog(target) else {
            return SessionNavigation::unavailable();
        };
        if !target.is_valid()
            || self.presentation_hides(target)
            || self.fleet_owned(target).unwrap_or(true)
        {
            return SessionNavigation::unavailable();
        }
        provider.navigate(self, target)
    }

    fn auto_activation_sessions(&self) -> Vec<DiscoveredSession> {
        let eligible = self.activation_check();
        self.fresh_sessions()
            .into_iter()
            .filter(|session| eligible(session))
            .collect()
    }

    /// Combine live routes with internal evidence of loaded user chats.
    fn automatic_candidates(&self) -> Vec<crate::relay::sessions::AutomaticCandidate> {
        use crate::relay::sessions::AutomaticCandidate;
        let admitted = self.admission_check();
        let mut found: HashMap<Target, AutomaticCandidate> = self
            .fresh_sessions()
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
    fn automatic_candidate_current(
        &self,
        candidate: &crate::relay::sessions::AutomaticCandidate,
    ) -> bool {
        let admission = self.config.sources.remote.admission(&candidate.session);
        if admission == Some(false) || (candidate.source_admitted && admission != Some(true)) {
            return false;
        }
        let Some(proof) = candidate.runtime.as_ref() else {
            // A Codex row's home may have been turned off since it was
            // read: recheck its sharing before admitting it.
            return candidate.session.live
                && (candidate.session.target.kind != SessionKind::Codex
                    || self.codex_candidate_current(&candidate.session.target.id));
        };
        // Rechecked in the shared Codex home the chat is proven in now.
        let Some(home) = self.runtime_home(proof) else {
            return false;
        };
        candidate.session.target.kind == SessionKind::Codex
            && candidate.session.target.id == proof.thread()
            && proof.current(&*self.table, self.config.uid, &home.home)
            && codex::threads::read_runtime_user(&home, proof.thread(), || {
                proof.has_native_user_turn(&*self.table)
            })
            .is_some_and(|thread| {
                thread.directory == candidate.session.directory
                    && self.runtime_admitted(&candidate.session)
            })
    }

    /// Fleet ownership excludes lifetime presence; directory admission does not.
    fn present_targets(&self, discovered: &[DiscoveredSession]) -> HashSet<Target> {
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
    /// A fleet-owned thread is not, as in `present_targets`. An Aside chat is
    /// looked up by id, since the listing holds only the newest ones.
    fn registered_present(&self, targets: &[Target]) -> HashSet<Target> {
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
        let homes = super::codex_homes::HomeSet::read(&self.config);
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
        let (aside, uid) = (&self.config.aside, self.config.uid);
        present.extend(
            targets
                .iter()
                .filter(|t| {
                    t.kind == SessionKind::Aside
                        && crate::relay::aside::present(aside, &*self.table, uid, &t.id)
                })
                .cloned(),
        );
        present
    }

    /// A trusted host ancestry grants only a global discovery nudge.
    fn trusted_codex_discovery_signal(&self, pid: i32) -> bool {
        crate::relay::process::trusted_codex_host(&*self.table, pid, self.config.uid)
    }

    fn pi_auto_join(&self, auto_join: bool) {
        self.config.pi.sync_auto_join(auto_join);
    }

    fn forced_repositories_from(&self, source: crate::relay::sessions::ForcedRepositories) {
        *self
            .forced_repositories
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(source);
    }

    fn auto_activates(&self, session: &DiscoveredSession) -> bool {
        // As candidate discovery does: a fleet's session is never activated
        // here, so it is never promised.
        (self.activation_check())(session)
            && !self.without_fleet_owned(vec![session.clone()]).is_empty()
    }

    fn work_observations(
        &self,
        targets: &[Target],
    ) -> HashMap<Target, crate::relay::session_status::WorkObservation> {
        facets::work(self, targets)
    }
    /// Called on a bounded discovery worker, outside presentation locks.
    fn timed_work_observations(
        &self,
        targets: &[Target],
        started: i64,
    ) -> std::collections::HashMap<Target, (i64, crate::relay::session_status::WorkObservation)>
    {
        facets::timed_work(self, targets, started)
    }

    fn activity(
        &self,
        sessions: &[(Target, Option<String>)],
    ) -> HashMap<Target, crate::relay::activity::SessionActivity> {
        facets::activity(self, sessions)
    }

    fn archived(&self, targets: &[Target]) -> HashSet<Target> {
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
        let codex = super::codex_homes::HomeSet::read(&self.config).archived(
            &self.codex_home_index,
            targets.iter().filter(|t| t.kind == SessionKind::Codex),
        );
        let opencode = of_kind(&[SessionKind::OpenCode, SessionKind::OpenCodeOpen]);
        let opencode = crate::relay::opencode::archived_ids(&self.config.opencode, opencode);
        let aside =
            crate::relay::aside::archived_ids(&self.config.aside, &of_kind(&[SessionKind::Aside]));
        // A Claude app session's archive is learned from the send it
        // refuses; the other kinds have no archive.
        targets
            .iter()
            .filter(|target| match target.kind {
                SessionKind::Codex => codex.contains(&target.id),
                SessionKind::OpenCode | SessionKind::OpenCodeOpen => opencode.contains(&target.id),
                SessionKind::Aside => aside.contains(&target.id),
                _ => false,
            })
            .cloned()
            .collect()
    }

    fn cleared(&self, targets: &[Target]) -> Vec<(Target, Target, i64)> {
        targets
            .iter()
            .filter(|target| target.kind == SessionKind::ClaudeTerminal)
            .filter_map(|target| {
                let cleared = claude::cleared(&self.config.claude, &*self.scans, &target.id)?;
                Some((
                    target.clone(),
                    Target::new(SessionKind::ClaudeTerminal, cleared.session_id),
                    cleared.at_ms,
                ))
            })
            .collect()
    }

    fn caller(&self, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
        self.caller_for(pid, CallerUse::Session)
    }

    fn caller_for_person_guard(&self, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
        self.caller_for(pid, CallerUse::PersonGuard)
    }

    fn caller_process(&self, pid: i32) -> Option<ProcessInfo> {
        self.table.process(pid)
    }

    fn caller_again(&self, contest: &Contest) -> Result<DiscoveredSession, CallerMiss> {
        let (caller, child) = (contest.caller, Some(contest.child));
        let found = crate::relay::antigravity::proof::lookup(&*self.table, || {
            self.antigravity_caller(caller, contest.host, child, &contest.sessions)
                .map(|target| self.caller_row(target))
        });
        // Still the same caller once its row is read.
        match self.table.process(caller.pid) == Some(caller) {
            true => found,
            false => {
                crate::relay::diagnostics::attribution_refused(
                    caller.pid,
                    "caller_recheck_process_changed",
                );
                Err(CallerMiss::Unattributed)
            }
        }
    }

    fn caller_among_held(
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

    fn aside_bridge_caller(&self, pid: i32, session_id: &str) -> Option<DiscoveredSession> {
        // A caller the kernel can name is that session, whatever it claims:
        // an agent Aside's daemon runs, say.
        if !matches!(self.caller(pid), Err(CallerMiss::Unattributed)) {
            return None;
        }
        crate::relay::aside::bridge_session(
            &self.config.aside,
            &*self.table,
            self.config.uid,
            pid,
            session_id,
        )
    }

    fn aside_bridge_unsupported(&self) -> Option<&'static str> {
        self.config.aside.platform.unsupported()
    }

    fn aside_opens_for(&self, may: crate::relay::aside::MayOpen) {
        // The injector's copy of the configuration shares this opener.
        self.config.aside.opener.allow(may);
    }

    fn opencode_plugin_caller(&self, pid: i32, session_id: &str) -> Option<DiscoveredSession> {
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

    fn holds_codex_thread(&self, pid: i32, thread: &str) -> bool {
        crate::relay::process::has_unambiguous_codex_hook_writer(
            &*self.table,
            pid,
            self.config.uid,
            thread,
        )
    }

    fn codex_hook_turn_matches(&self, pid: i32, thread: &str, turn: &str) -> bool {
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

    fn codex_hook_home(&self, thread: &str) -> Option<Option<PathBuf>> {
        self.codex_thread_home(thread)
    }

    fn codex_hook_thread_is_new(&self, thread: &str) -> bool {
        self.codex_thread_is_new(thread)
    }

    fn unreadable_session_files(&self) -> Vec<UnreadableSessionFile> {
        claude::registry(&self.config.claude, &*self.table).unreadable
    }

    fn fleet_owned(&self, target: &Target) -> Result<bool, String> {
        self.config
            .fleet
            .managed_targets_blocking()
            .map(|owned: HashSet<Target>| owned.contains(&fleet_key(target)))
            .map_err(|error| error.message)
    }

    fn launch_managed(&self, launch: ManagedLaunch) -> Result<DiscoveredSession, String> {
        self.managed
            .as_ref()
            .ok_or_else(|| "Managed provider launch is unavailable.".to_string())?
            .launch(launch)
    }

    fn route_binding(&self, target: &Target) -> Option<String> {
        self.live_route_binding(target)
    }

    fn route_accepts(&self, registration: &crate::relay::store::Registration) -> bool {
        self.live_route_accepts(registration)
    }

    fn register_existing(
        &self,
        request: enablement::OpenLeaderRequest,
    ) -> Result<DiscoveredSession, String> {
        self.register_existing_with(request, &|binding, authority| {
            crate::relay::existing_session::grok::inspect_session(
                binding,
                authority,
                EXISTING_GROK_INSPECT_TIMEOUT,
            )
        })
    }

    fn managed_authority(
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

/// A caller's title when its session's own state names none.
fn fallback_title(kind: SessionKind) -> &'static str {
    match kind {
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
    fn caller_for(&self, pid: i32, caller_use: CallerUse) -> Result<DiscoveredSession, CallerMiss> {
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
    fn caller_row(&self, target: Target) -> DiscoveredSession {
        // Named from the session's own state, never by scanning every
        // process: identifying a caller reads only its ancestry.
        let found = match target.kind {
            SessionKind::External => None,
            SessionKind::Droid => crate::relay::droid::discover(
                &crate::relay::droid::DroidConfig::from_local(&self.config),
                &*self.table,
            )
            .into_iter()
            .find(|row| row.target == target),
            SessionKind::Codex => self
                .codex_config_for(&target.id)
                .and_then(|config| codex::thread(&config, &target.id)),
            SessionKind::ClaudeTerminal => {
                claude::terminal_session(&self.config.claude, &*self.table, &target.id).map(
                    |session| DiscoveredSession {
                        target: target.clone(),
                        title: session.display_name(),
                        directory: session.cwd.clone(),
                        updated_at_ms: session.updated_at_ms,
                        host: if claude::is_paseo_chat(
                            &*self.table,
                            &session,
                            &claude::registry(&self.config.claude, &*self.table).sessions,
                        ) {
                            Some(crate::relay::paseo::HOST.to_string())
                        } else {
                            crate::relay::conductor::host(session.cwd.as_deref())
                        },
                        live: true,
                        holder: Some(claude::holder(&session)),
                    },
                )
            }
            SessionKind::Grok => grok_caller::session(&self.config, &self.table, &target),
            SessionKind::GrokOpen => crate::relay::grok::discover(
                &self.config.grok,
                &*self.table,
                self.config.uid,
                true,
                &|_| false,
            )
            .into_iter()
            .find(|row| row.target == target),
            SessionKind::MuseOpen => crate::relay::muse::discover(
                &self.config.muse,
                &*self.table,
                self.config.uid,
                true,
                &|_| false,
            )
            .into_iter()
            .find(|row| row.target == target),
            SessionKind::OpenCodeOpen => crate::relay::opencode::discover(
                &self.config.opencode,
                &*self.table,
                self.config.uid,
            )
            .into_iter()
            .find(|row| row.target == target),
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
            SessionKind::Aside => crate::relay::aside::session(
                &self.config.aside,
                &*self.table,
                self.config.uid,
                &target.id,
            ),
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
                .find(|row| row.target == target),
            SessionKind::ClaudeCloud
            | SessionKind::OpenCode
            | SessionKind::OpenClaw
            | SessionKind::Hermes => None,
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
    /// Current root user chats held by a runtime in every shared Codex
    /// home, each kept only when the chat is proven in that home alone
    /// (`runtime_home`). Independent of routing.
    pub(super) fn codex_runtime_sessions(
        &self,
    ) -> Vec<(DiscoveredSession, crate::relay::process::CodexRuntimeProof)> {
        self.listed_codex_configs()
            .iter()
            .flat_map(|config| self.codex_runtime_sessions_in(config))
            .filter(|(_, proof)| self.runtime_home(proof).is_some())
            .collect()
    }

    /// Current root user chats a runtime holds in the Codex home `config`.
    pub(super) fn codex_runtime_sessions_in(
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
    fn runtime_admitted(&self, session: &DiscoveredSession) -> bool {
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
    fn activation_check(&self) -> impl Fn(&DiscoveredSession) -> bool + '_ {
        let admitted = self.admission_check();
        move |session| admitted(session).is_some()
    }

    /// An accepted row retains whether the source or local policy admitted it.
    fn admission_check(&self) -> impl Fn(&DiscoveredSession) -> Option<bool> + '_ {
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
        let grok_reachable = move |session_id: &str| self.grok_open_reachable(session_id);
        move |session: &DiscoveredSession| {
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
                    claude::terminal_session(&self.config.claude, &*self.scans, &session.target.id)
                        .is_some_and(|terminal| {
                            claude::is_interactive_terminal(&*self.scans, &terminal)
                                || claude::is_conductor_chat(
                                    &*self.scans,
                                    self.config.uid,
                                    &terminal,
                                    &claude_registry.sessions,
                                )
                                || claude::is_app_hosted_chat(
                                    &*self.scans,
                                    &terminal,
                                    &claude_registry,
                                )
                        })
                }
                SessionKind::Codex => true,
                SessionKind::External | SessionKind::ClaudeCloud => false,
                // A Grok TUI session is live only while a leader of this
                // user is running, the one route into it; registering it
                // binds and proves that leader first, and a binding that
                // does not prove is refused, so nothing is sent.
                SessionKind::GrokOpen => grok_reachable(&session.target.id),
                // Launched by the probe, which registers it itself.
                SessionKind::Droid | SessionKind::Grok | SessionKind::OpenCode => false,
                // An open Muse session registers like a Codex one: the
                // row already admits only live message-capable sessions,
                // and delivery re-proves each one in Muse's own registry
                // on every send, pinning the courier reference.
                SessionKind::MuseOpen => true,
                // A Pi row exists only while a live Pi process of this user
                // holds its private registry open through Agent Relay's
                // extension, and an open OpenCode row only while a live
                // OpenCode process of this user serves it through the
                // plugin's socket; delivery re-proves that process on every
                // send. Whether either joins by itself is the store's
                // per-provider opt-in (`activation_applies`), so it is
                // eligible here like a Codex thread.
                SessionKind::OpenCodeOpen | SessionKind::Pi | SessionKind::Omp => true,
                // A Devin row exists only while a `devin` process holds
                // the session's lock open, which is also its caller
                // proof. Devin Cloud rows return early above; any other
                // hosted row is never activated.
                SessionKind::Devin => session.host.is_none(),
                // A Cursor CLI row exists only while a `cursor-agent`
                // holds its conversation open, which is also its caller
                // proof; like Codex, it joins only with the opt-in.
                SessionKind::CursorCli | SessionKind::Copilot | SessionKind::Antigravity => true,
                SessionKind::OpenClaw | SessionKind::Hermes => false,
                // Never by itself: a message in an Aside chat acts with that
                // chat's signed-in browser, so only the person puts one on
                // the relay (`relay::aside`).
                SessionKind::Aside => false,
            }
        }
    }
}
