//! Session discovery and kernel-authenticated caller operations.
use super::*;
mod antigravity;
mod caller_lookup;
mod mobile_claude_roots;
mod provider_hooks;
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

    fn antigravity_present(&self, pid: i32) -> bool {
        antigravity::present(self, pid)
    }

    fn antigravity_wake_candidate(
        &self,
        pid: i32,
        allowed: &(dyn Fn(&str, &str) -> bool + Sync),
        still_current: &(dyn Fn() -> bool + Sync),
    ) -> Option<String> {
        antigravity::wake_candidate(self, pid, allowed, still_current)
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
        self.mobile_claude_runtime_impl(target, caller_pid)
    }

    fn claude_host_owns_input(&self, target: &Target) -> Option<bool> {
        self.claude_host_owns_input_impl(target)
    }

    fn codex_app_host_owns_input(&self, target: &Target) -> Option<bool> {
        self.codex_app_host_owns_input_impl(target)
    }

    fn mobile_claude_idle(&self, target: &Target) -> Option<bool> {
        self.mobile_claude_idle_impl(target)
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
        self.without_unshared_codex(self.without_fleet_owned(self.without_t3_aliases(sessions)))
    }

    fn find_session(&self, target: &Target) -> Option<DiscoveredSession> {
        // Looked up by id: the listing holds only the newest chats.
        if target.kind == SessionKind::Aside {
            return self.aside_session(&target.id);
        }
        // Explicit registration does not trust presentation's retained rows.
        self.refresh_fleet_ownership();
        let row = self
            .without_fleet_owned(self.provider_sessions(SessionPartition::for_target(target))?)
            .into_iter()
            .find(|row| &row.target == target)?;
        if target.kind == SessionKind::T3 {
            return self.t3.as_ref()?.current_ui_session(&row);
        }
        Some(row)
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
        let mut rows = self.fresh_sessions();
        if let Some(t3) = &self.t3 {
            t3.resolve_ui_directories(&mut rows);
        }
        rows.into_iter()
            .filter(|session| eligible(session))
            .collect()
    }

    /// Combine live routes with internal evidence of loaded user chats.
    fn automatic_candidates(&self) -> Vec<crate::relay::sessions::AutomaticCandidate> {
        self.automatic_candidates_impl()
    }

    /// A discovery result must still prove its authority at admission.
    fn automatic_candidate_current(
        &self,
        candidate: &crate::relay::sessions::AutomaticCandidate,
    ) -> bool {
        self.automatic_candidate_current_impl(candidate)
    }

    /// Fleet ownership excludes lifetime presence; directory admission does not.
    fn present_targets(&self, discovered: &[DiscoveredSession]) -> HashSet<Target> {
        self.present_targets_impl(discovered)
    }

    /// A hand-registered Codex thread stays present while a trusted Codex of
    /// this user holds its writer lock: the proof its registration accepted.
    /// A fleet-owned thread is not, as in `present_targets`. An Aside chat is
    /// looked up by id, since the listing holds only the newest ones.
    fn registered_present(&self, targets: &[Target]) -> HashSet<Target> {
        self.registered_present_impl(targets)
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

    fn registered_targets_from(&self, source: crate::relay::sessions::RegisteredTargets) {
        *self
            .registered_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(source);
    }

    fn auto_activates(&self, session: &DiscoveredSession) -> bool {
        if session.target.kind == SessionKind::T3 {
            return self
                .t3
                .as_ref()
                .and_then(|t3| t3.current_ui_session(session))
                .is_some_and(|session| {
                    (self.activation_check())(&session)
                        && !self.without_fleet_owned(vec![session]).is_empty()
                });
        }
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

    fn registration_alias(&self, target: &Target) -> Result<Option<Target>, String> {
        if self.t3.is_none()
            || !matches!(target.kind, SessionKind::T3 | SessionKind::ClaudeTerminal)
        {
            return Ok(None);
        }
        let aliases = self.read_t3_claude_aliases(Some(target))?;
        if target.kind == SessionKind::ClaudeTerminal {
            let canonical = aliases.get(target).cloned();
            if let Some(canonical) = &canonical {
                if self.read_t3_claude_aliases(Some(canonical))?.len() > 1 {
                    return Err("More than one Claude session claims this T3 thread; wait for its runtime transition to finish.".into());
                }
            }
            return Ok(canonical);
        }
        if aliases.len() > 1 {
            return Err("More than one Claude session claims this T3 thread; wait for its runtime transition to finish.".into());
        }
        let registered = self.registered_targets();
        Ok(aliases
            .keys()
            .find(|target| registered.contains(*target))
            .or_else(|| aliases.keys().next())
            .cloned())
    }

    fn archived(&self, targets: &[Target]) -> HashSet<Target> {
        self.archived_impl(targets)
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
        self.caller_among_held_impl(original, claimed)
    }

    fn aside_bridge_caller(&self, pid: i32, session_id: &str) -> Option<DiscoveredSession> {
        self.aside_bridge_session(pid, session_id)
    }

    fn aside_was_shown(&self, session_id: &str, parent: &str) -> bool {
        crate::relay::aside::was_shown(&self.config.aside, session_id, parent)
    }

    fn aside_bridge_unsupported(&self) -> Option<&'static str> {
        self.config.aside.platform.unsupported()
    }

    fn aside_opens_for(&self, may: crate::relay::aside::MayOpen) {
        // The injector's copy of the configuration shares this opener.
        self.config.aside.opener.allow(may);
    }

    fn opencode_plugin_caller(&self, pid: i32, session_id: &str) -> Option<DiscoveredSession> {
        self.opencode_plugin_caller_impl(pid, session_id)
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
        self.codex_hook_turn_matches_impl(pid, thread, turn)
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
        self.managed_authority_impl(target)
    }
}
