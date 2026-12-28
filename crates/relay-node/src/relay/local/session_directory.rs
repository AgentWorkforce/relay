//! Native title operations and the fleet-filtered session listing.
use super::*;

/// How long rows from the last Codex read still count as running while its
/// database cannot be read: a lock held through a long write is a brief
/// miss, but past this the sessions are not known to run, so their agents
/// stop heartbeating and, by themselves, leave after the grace period.
pub(super) const RETAINED_LIVE_FOR: Duration = Duration::from_secs(5 * 60);

/// Native renames fence older reads, including the fallback used while the
/// Codex database is unavailable. Do not hold this mutex across provider I/O.
#[derive(Default)]
pub(super) struct CodexDiscoveryCache {
    revision: u64,
    threads: Vec<DiscoveredSession>,
    /// When `threads` was last read from Codex: on the monotonic clock, so
    /// a clock set back cannot stretch the cap, and on the wall clock, so a
    /// sleep counts toward it as it does toward the grace period.
    read_at: Option<(std::time::Instant, chrono::DateTime<chrono::Utc>)>,
}

/// Whether rows read `awake` ago on the monotonic clock and `slept` ago on
/// the wall clock still stand: the longer of the two is held to the cap, so
/// neither a sleep nor a clock set back stretches it.
fn still_fresh(awake: Duration, slept: Duration) -> bool {
    awake.max(slept) < RETAINED_LIVE_FOR
}

impl CodexDiscoveryCache {
    /// The rows as last read, live only within `RETAINED_LIVE_FOR` of it.
    pub(super) fn retained(&self) -> Vec<DiscoveredSession> {
        let fresh = self.read_at.is_some_and(|(awake, wall)| {
            let slept = chrono::Utc::now()
                .signed_duration_since(wall)
                .to_std()
                .unwrap_or_default();
            still_fresh(awake.elapsed(), slept)
        });
        self.threads
            .iter()
            .cloned()
            .map(|row| DiscoveredSession {
                live: row.live && fresh,
                ..row
            })
            .collect()
    }

    /// Retained rows describe presentation, never a successful fresh proof.
    /// A native rename also invalidates provider reads that started before it.
    fn finish_fresh(
        &mut self,
        revision: u64,
        threads: Option<Vec<DiscoveredSession>>,
    ) -> Option<Vec<DiscoveredSession>> {
        let threads = threads?;
        if revision != self.revision {
            return None;
        }
        Some(self.finish(revision, Some(threads)))
    }

    fn finish(
        &mut self,
        revision: u64,
        threads: Option<Vec<DiscoveredSession>>,
    ) -> Vec<DiscoveredSession> {
        if revision == self.revision {
            if let Some(threads) = threads {
                self.threads = threads;
                self.read_at = Some((std::time::Instant::now(), chrono::Utc::now()));
            }
        }
        self.threads.clone()
    }

    fn renamed(&mut self, id: &str, title: &str) {
        self.revision = self.revision.wrapping_add(1);
        for thread in &mut self.threads {
            if thread.target.id.eq_ignore_ascii_case(id) {
                thread.title = title.to_owned();
            }
        }
    }
}

impl LocalSessions {
    pub fn new(config: LocalConfig, table: Arc<dyn ProcessTable>) -> LocalSessions {
        let codex_home_index = CodexHomeIndex::for_config(&config);
        LocalSessions {
            config,
            scans: table.clone(),
            table,
            fleet_owned: Default::default(),
            forced_repositories: Default::default(),
            registered_targets: Default::default(),
            codex_threads: Default::default(),
            codex_other_threads: Default::default(),
            codex_loaded: Default::default(),
            codex_home_index,
            codex_hook: None,
            managed: None,
            t3: None,
            t3_aliases: Default::default(),
            openclaw: Default::default(),
            hermes: Default::default(),
        }
    }

    pub(crate) fn with_t3(mut self, t3: Option<Arc<crate::relay::harness::t3::T3Adapter>>) -> Self {
        self.t3 = t3;
        self
    }

    pub fn with_codex_hook(mut self, hook: Arc<codex::stop_hook::StopHookInbox>) -> Self {
        self.codex_hook = Some(hook);
        self
    }

    /// Discovery scans read `scans` instead of the direct table.
    pub fn with_scans(mut self, scans: Arc<dyn ProcessTable>) -> Self {
        self.scans = scans;
        self
    }

    fn all(&self) -> Vec<DiscoveredSession> {
        self.collect_partitions(|partition| {
            self.provider_sessions(partition).unwrap_or_else(|| {
                if partition != SessionPartition::Codex {
                    return Vec::new();
                }
                let retained = self
                    .codex_threads
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .retained();
                self.retained_codex_sessions(retained)
            })
        })
    }

    /// Automatic admission needs fresh evidence, not retained presentation.
    pub(super) fn fresh_sessions(&self) -> Vec<DiscoveredSession> {
        self.refresh_fleet_ownership();
        let rows = self
            .collect_partitions(|partition| self.provider_sessions(partition).unwrap_or_default());
        self.without_fleet_owned(self.without_t3_aliases(rows))
    }

    fn collect_partitions(
        &self,
        discover: impl FnMut(SessionPartition) -> Vec<DiscoveredSession>,
    ) -> Vec<DiscoveredSession> {
        self.presentation_partitions()
            .into_iter()
            .filter(|partition| {
                !matches!(
                    partition,
                    SessionPartition::OpenClaw | SessionPartition::Hermes
                )
            })
            .flat_map(discover)
            .chain(self.gateway_sessions())
            .collect()
    }

    pub(super) fn set_codex_title(
        &self,
        session_id: &str,
        write: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, String> {
        let title = write()?;
        self.codex_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .renamed(session_id, &title);
        self.codex_other_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .renamed(session_id, &title);
        Ok(title)
    }

    pub(super) fn native_title_capability(
        &self,
        source: &str,
        session_id: &str,
    ) -> crate::relay::contract::agents::SessionTitleCapability {
        if source == "opencode" {
            if let Some(ManagedBinding::OpenCode(binding)) =
                self.managed.as_ref().and_then(|managed| {
                    managed.binding(&Target::new(SessionKind::OpenCode, session_id))
                })
            {
                return if crate::relay::opencode_existing::inspect_session(
                    &*self.table,
                    &crate::relay::opencode_existing::SystemHttp,
                    &binding,
                    Duration::from_secs(5),
                )
                .is_ok()
                {
                    crate::relay::session_titles::supported()
                } else {
                    crate::relay::session_titles::unsupported(
                        "This managed OpenCode session is unavailable.",
                    )
                };
            }
        }
        crate::relay::session_titles::capability(
            &self.config,
            &self.codex_home_index,
            &*self.table,
            source,
            session_id,
        )
    }

    pub(super) fn set_native_title(
        &self,
        source: &str,
        session_id: &str,
        title: &str,
    ) -> Result<String, String> {
        if source == "codex" {
            return self.set_codex_title(session_id, || {
                crate::relay::session_titles::set(
                    &self.config,
                    &self.codex_home_index,
                    &*self.table,
                    source,
                    session_id,
                    title,
                )
            });
        }
        if source == "opencode" {
            if let Some(ManagedBinding::OpenCode(binding)) =
                self.managed.as_ref().and_then(|managed| {
                    managed.binding(&Target::new(SessionKind::OpenCode, session_id))
                })
            {
                let title = crate::relay::session_titles::validate_title(title)
                    .map_err(|error| error.message)?;
                return crate::relay::session_titles::opencode::set_binding(
                    &*self.table,
                    &crate::relay::opencode_existing::SystemHttp,
                    &binding,
                    &title,
                );
            }
        }
        crate::relay::session_titles::set(
            &self.config,
            &self.codex_home_index,
            &*self.table,
            source,
            session_id,
            title,
        )
    }

    pub(super) fn discovered_sessions(&self) -> Vec<DiscoveredSession> {
        self.refresh_fleet_ownership();
        self.without_fleet_owned(self.without_t3_aliases(self.all()))
    }

    pub(super) fn refresh_fleet_ownership(&self) {
        // While a broker cannot be read, the last known ownership stands;
        // registering any session reads ownership fresh and fails closed.
        if let Ok(owned) = self.config.fleet.managed_targets_blocking() {
            *self
                .fleet_owned
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = owned;
        }
    }

    pub(super) fn without_fleet_owned(
        &self,
        mut sessions: Vec<DiscoveredSession>,
    ) -> Vec<DiscoveredSession> {
        // Keep the full pass's existing ID collision rule: a local/earlier
        // provider row shadows a Devin Cloud row, before fleet filtering.
        // Gateways were appended after Devin and do not take part.
        if sessions
            .iter()
            .any(|row| row.host.as_deref() == Some(crate::relay::devin_cloud::CLOUD_HOST))
        {
            let held: HashSet<String> = sessions
                .iter()
                .filter(|row| {
                    row.host.as_deref() != Some(crate::relay::devin_cloud::CLOUD_HOST)
                        && !matches!(row.target.kind, SessionKind::OpenClaw | SessionKind::Hermes)
                })
                .map(|row| row.target.id.clone())
                .collect();
            sessions.retain(|row| {
                row.host.as_deref() != Some(crate::relay::devin_cloud::CLOUD_HOST)
                    || !held.contains(&row.target.id)
            });
        }
        let owned = self
            .fleet_owned
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        sessions.retain(|row| !owned.contains(&fleet_key(&row.target)));
        sessions
    }

    pub(super) fn provider_sessions(
        &self,
        partition: SessionPartition,
    ) -> Option<Vec<DiscoveredSession>> {
        let found = match partition {
            SessionPartition::Droid => crate::relay::droid::discover(
                &crate::relay::droid::DroidConfig::from_local(&self.config),
                &*self.scans,
            ),
            SessionPartition::All => self.all(),
            SessionPartition::Codex => self.codex_sessions()?,
            SessionPartition::Claude => {
                let mut found = claude::discover(&self.config.claude, &*self.scans);
                // Claude Code on the web sessions the remote sources list.
                crate::relay::claude_web::extend(&self.config, &mut found);
                found
            }
            SessionPartition::Grok => self.grok_sessions(),
            SessionPartition::Muse => self.muse_sessions(),
            SessionPartition::Pi => self.pi_sessions(),
            SessionPartition::OpenCode => self.opencode_sessions(),
            SessionPartition::Devin => self.devin_sessions(),
            SessionPartition::Copilot => crate::relay::copilot::discover(
                &self.config.copilot,
                &*self.scans,
                self.config.uid,
            )?,
            SessionPartition::Antigravity => crate::relay::antigravity::discover(
                &self.config.antigravity,
                &*self.scans,
                self.config.uid,
            )?,
            SessionPartition::CursorCli => {
                cursor_cli::discover(&self.config.cursor, &*self.scans, self.config.uid)
            }
            SessionPartition::OpenClaw => self
                .config
                .openclaw
                .as_ref()
                .filter(|c| c.enabled())
                .map(|config| self.openclaw.sessions(config))
                .unwrap_or_default(),
            SessionPartition::Hermes => self
                .config
                .hermes
                .as_ref()
                .filter(|c| c.enabled())
                .map(|config| self.hermes.sessions(config))
                .unwrap_or_default(),
            SessionPartition::T3 => match &self.t3 {
                Some(t3) => {
                    let mut sessions = t3.ui_sessions()?;
                    let aliases = if sessions.is_empty() {
                        HashMap::new()
                    } else {
                        self.read_t3_claude_aliases(None).unwrap_or_default()
                    };
                    if !aliases.is_empty() {
                        let registered = self.registered_targets();
                        let claimed: HashSet<_> = aliases
                            .iter()
                            .filter_map(|(claude, t3)| registered.contains(claude).then_some(t3))
                            .collect();
                        sessions.retain(|row| !claimed.contains(&row.target));
                    }
                    *self.t3_aliases.lock().unwrap_or_else(|e| e.into_inner()) = aliases;
                    sessions
                }
                None => Vec::new(),
            },
        };
        Some(found)
    }

    pub(super) fn without_t3_aliases(
        &self,
        mut rows: Vec<DiscoveredSession>,
    ) -> Vec<DiscoveredSession> {
        if self.t3.is_none() || !rows.iter().any(|row| row.target.kind == SessionKind::T3) {
            return rows;
        }
        let registered = self.registered_targets();
        let aliases = self.t3_aliases.lock().unwrap_or_else(|e| e.into_inner());
        let t3_rows: HashSet<_> = rows
            .iter()
            .filter(|row| row.target.kind == SessionKind::T3)
            .map(|row| row.target.clone())
            .collect();
        let legacy: HashSet<_> = aliases
            .iter()
            .filter_map(|(claude, t3)| registered.contains(claude).then_some(t3))
            .collect();
        rows.retain(|row| {
            !legacy.contains(&row.target)
                && (registered.contains(&row.target)
                    || !aliases
                        .get(&row.target)
                        .is_some_and(|target| t3_rows.contains(target)))
        });
        rows
    }

    pub(super) fn registered_targets(&self) -> HashSet<Target> {
        let source = self
            .registered_targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        source.map(|read| read()).unwrap_or_default()
    }

    /// Preserve a registered Claude route when pairing uncovers another
    /// route into the same chat. A new chat uses its T3 route.
    pub(super) fn read_t3_claude_aliases(
        &self,
        wanted: Option<&Target>,
    ) -> Result<HashMap<Target, Target>, String> {
        let Some(t3) = &self.t3 else {
            return Ok(HashMap::new());
        };
        let registry = claude::registry(&self.config.claude, &*self.scans);
        // Only a new Claude admission needs to check for a saved T3 address
        // during a disconnect. Presentation can keep showing legacy chats.
        let registered = wanted
            .filter(|target| target.kind == SessionKind::ClaudeTerminal)
            .map(|_| self.registered_targets())
            .unwrap_or_default();
        let mut aliases = HashMap::new();
        for session in &registry.sessions {
            if wanted.is_some_and(|target| {
                target.kind == SessionKind::ClaudeTerminal && target.id != session.session_id
            }) || !claude::app::is_t3_chat(&*self.scans, session, &registry)
            {
                continue;
            }
            let Some(t3_target) =
                t3.ui_target_for_process(&*self.scans, session.pid, wanted.is_some(), &registered)?
            else {
                continue;
            };
            if wanted.is_some_and(|target| target.kind == SessionKind::T3 && *target != t3_target) {
                continue;
            }
            aliases.insert(
                Target::new(SessionKind::ClaudeTerminal, &session.session_id),
                t3_target,
            );
        }
        Ok(aliases)
    }

    /// Every shared Codex home's threads (`codex_homes_sessions`). Each
    /// pass is also the background look at running Codex processes that
    /// remembers a home known only from one's `CODEX_HOME`: it is listed in
    /// Settings, unshared until the person turns it on.
    fn codex_sessions(&self) -> Option<Vec<DiscoveredSession>> {
        self.config
            .codex_homes
            .remember_running(&*self.scans, &self.config.codex.home);
        let default = self.default_codex_sessions();
        self.codex_homes_sessions(default)
    }

    /// The default Codex home's threads, as before other homes.
    fn default_codex_sessions(&self) -> Option<Vec<DiscoveredSession>> {
        let revision = self
            .codex_threads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .revision;
        let threads = codex::try_discover(
            &self.config.codex,
            &*self.scans,
            self.config.uid,
            &self.codex_loaded,
        )
        .map(|mut rows| {
            let hook_ready = self.codex_hook.as_ref().is_some_and(|hook| hook.is_ready());
            for (mut session, proof) in self.codex_runtime_sessions_in(&self.config.codex) {
                // A root chat can fall outside the recent page while its
                // terminal (e.g. Orca's per-tab Codex) still drains the queue.
                // Other runtime-only chats need the trusted turn hook.
                let home = &self.config.codex.home;
                session.live = if hook_ready {
                    proof.current(&*self.table, self.config.uid, home)
                } else {
                    proof
                        .terminal_executable(&*self.table, self.config.uid, home)
                        .is_some()
                };
                if let Some(row) = rows.iter_mut().find(|row| row.target == session.target) {
                    row.live |= session.live;
                } else {
                    rows.push(session);
                }
            }
            rows
        });
        self.codex_threads
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .finish_fresh(revision, threads)
    }

    fn grok_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        // Each Grok row is offered exactly when delivery would use it: a
        // managed row is judged by the same per-session claim `grok_route`
        // reads, so a session both routes claim, or one whose claim cannot
        // be read, is listed under neither kind.
        if let Some(managed) = &self.managed {
            let routed = |session: &DiscoveredSession| {
                session.target.kind != SessionKind::Grok
                    || self.config.existing_grok.is_none()
                    || matches!(
                        existing_grok_claim(
                            &self.config,
                            &self.scans,
                            self.managed.as_deref(),
                            &session.target.id,
                        ),
                        Ok(ExistingClaim::Absent)
                    )
            };
            found.extend(
                managed
                    .sessions_for(SessionKind::Grok)
                    .into_iter()
                    .filter(routed),
            );
        }
        if let Ok(existing) =
            existing_grok_bindings(&self.config, &self.scans, self.managed.as_deref())
        {
            // A proved binding says the leader runs, not that the client
            // does: the shared leader outlives a closed TUI. The row is live
            // only while the session is still deliverable: the TUI registry
            // lists it, or the Paseo stdio client is attached to a leader
            // that is running.
            let open =
                crate::relay::grok::open_sessions(&self.config.grok, &*self.scans, self.config.uid);
            let hosted: HashSet<String> =
                crate::relay::grok::paseo_sessions(&*self.scans, self.config.uid)
                    .into_iter()
                    .map(|session| session.session_id)
                    .collect();
            found.extend(existing.free.iter().map(|binding| {
                let live = open.iter().any(|session| {
                    session.session_id == binding.session_id
                        && session.cwd.as_deref().is_some_and(|cwd| {
                            Path::new(cwd) == binding.cwd
                                || std::fs::canonicalize(cwd).ok()
                                    == std::fs::canonicalize(&binding.cwd).ok()
                        })
                });
                DiscoveredSession {
                    title: crate::relay::grok::binding_title(binding, &*self.scans)
                        .unwrap_or_else(|| format!("Grok {}", binding.model_id)),
                    live,
                    host: hosted
                        .contains(&binding.session_id)
                        .then(|| crate::relay::paseo::HOST.to_string()),
                    ..enablement::session(binding)
                }
            }));
            found.extend(self.open_grok_sessions(&existing));
        }
        found
    }

    fn muse_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        // Open Muse sessions the person started, delivered to through a
        // probe-owned courier. On by default (`AGENT_RELAY_ENABLE_MUSE_OPEN=0`
        // turns it off). A TUI is read from this probe's registry when that
        // directory exists. A `muse serve` session Paseo drives is listed
        // from that process even when this probe has no Muse directory: its
        // log is in the process's own store.
        if self.config.muse_open {
            found.extend(crate::relay::muse::discover(
                &self.config.muse,
                &*self.scans,
                self.config.uid,
                true,
                &|_| false,
            ));
        }
        found
    }

    fn pi_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        for extension in [&self.config.pi, &self.config.omp] {
            found.extend(crate::relay::pi::discover(
                extension,
                &*self.scans,
                self.config.uid,
            ));
        }
        found
    }

    fn opencode_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        if let Some(managed) = &self.managed {
            found.extend(managed.sessions_for(SessionKind::OpenCode));
        }
        // OpenCode sessions held by a process running Agent Relay's plugin,
        // which the person installs from Settings.
        if self.config.opencode_open && self.config.opencode.installed() {
            found.extend(crate::relay::opencode::discover(
                &self.config.opencode,
                &*self.scans,
                self.config.uid,
            ));
            // OpenCode windows opened before the plugin was on: listed, not
            // live, until OpenCode restarts.
            found.extend(crate::relay::opencode::needing_restart(
                &self.config.opencode,
                &*self.scans,
                self.config.uid,
            ));
        }
        found
    }

    fn devin_sessions(&self) -> Vec<DiscoveredSession> {
        let mut found = Vec::new();
        lock_held::discover_devin(&self.config, &*self.scans, &mut found);
        found
    }
}

pub(super) fn fleet_key(target: &Target) -> Target {
    match target.kind {
        SessionKind::GrokOpen => Target::new(SessionKind::Grok, target.id.clone()),
        _ => target.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(title: &str) -> DiscoveredSession {
        DiscoveredSession {
            target: Target::new(SessionKind::Codex, "11111111-2222-3333-4444-555555555555"),
            title: title.into(),
            directory: None,
            updated_at_ms: None,
            live: false,
            host: None,
            holder: None,
        }
    }

    #[test]
    fn confirmed_rename_survives_an_unreadable_database() {
        let mut cache = CodexDiscoveryCache::default();
        let id = thread("Old title").target.id;
        cache.finish(0, Some(vec![thread("Old title")]));
        cache.renamed(&id, "Confirmed title");
        // Discovery starts after the rename, but its database read fails.
        let revision = cache.revision;
        assert_eq!(cache.finish(revision, None)[0].title, "Confirmed title");
        // A later successful provider read may still discover an external rename.
        assert_eq!(
            cache.finish(revision, Some(vec![thread("External title")]))[0].title,
            "External title"
        );
    }

    #[test]
    fn an_in_flight_old_read_cannot_poison_the_renamed_fallback() {
        let mut cache = CodexDiscoveryCache::default();
        cache.finish(0, Some(vec![thread("Old title")]));
        let before = cache.revision;
        cache.renamed(&thread("").target.id, "Confirmed title");
        assert_eq!(
            cache.finish(before, Some(vec![thread("Old title")]))[0].title,
            "Confirmed title"
        );
        assert_eq!(
            cache.finish(cache.revision, None)[0].title,
            "Confirmed title"
        );
    }

    #[test]
    fn retained_rename_is_not_fresh_authority_after_failure_or_an_old_read() {
        let mut cache = CodexDiscoveryCache::default();
        cache
            .finish_fresh(0, Some(vec![thread("Old title")]))
            .unwrap();
        let in_flight = cache.revision;
        cache.renamed(&thread("").target.id, "Confirmed title");
        assert!(cache
            .finish_fresh(in_flight, Some(vec![thread("Old title")]))
            .is_none());
        assert_eq!(cache.retained()[0].title, "Confirmed title");
        assert!(cache.finish_fresh(cache.revision, None).is_none());
        assert_eq!(cache.retained()[0].title, "Confirmed title");
        let fresh = cache
            .finish_fresh(cache.revision, Some(vec![thread("External title")]))
            .unwrap();
        assert_eq!(fresh[0].title, "External title");
        assert_eq!(cache.retained()[0].title, "External title");
    }

    #[test]
    fn rows_kept_while_codex_cannot_be_read_stop_counting_as_running() {
        let mut cache = CodexDiscoveryCache::default();
        let mut running = thread("Running");
        running.live = true;
        cache.finish(0, Some(vec![running]));
        // A brief miss: the last read still stands for its sessions.
        assert!(cache.finish(0, None)[0].live);
        assert!(cache.retained()[0].live);
        // Past the cap, a session that may have ended is not taken as
        // running, so its agent stops heartbeating; it is still listed.
        let read = cache.read_at.unwrap();
        cache.read_at = Some((read.0, chrono::Utc::now() - RETAINED_LIVE_FOR));
        let stale = cache.retained();
        assert_eq!(stale.len(), 1);
        assert!(!stale[0].live);
        // A clock set back cannot keep them running past the cap either.
        assert!(!still_fresh(RETAINED_LIVE_FOR, Duration::ZERO));
        assert!(!still_fresh(Duration::ZERO, RETAINED_LIVE_FOR));
        assert!(still_fresh(
            RETAINED_LIVE_FOR - Duration::from_secs(1),
            Duration::ZERO
        ));
        // A fresh read is believed again.
        let mut again = thread("Running");
        again.live = true;
        cache.finish(0, Some(vec![again]));
        assert!(cache.retained()[0].live);
    }
}

#[cfg(test)]
#[path = "tests/codex_hook_runtime.rs"]
mod codex_hook_runtime;
