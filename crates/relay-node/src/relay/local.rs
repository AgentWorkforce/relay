//! This computer's sessions, as the core's `SessionDirectory` and
//! `Injector`: Codex threads and Claude Code sessions found from their own
//! state and the kernel's process table, fleet workers left to the fleet,
//! and each session kind's own route in and final answer out.
//!
//! `plugins` builds the daemon with these, Claude Code's direct-delivery
//! setting, and the relay-send socket.

use crate::relay::claude::{self, ClaudeConfig};
use crate::relay::claude_settings::ClaudeSettings;
use crate::relay::codex::rollout;
use crate::relay::codex::{self, CodexConfig, CodexRouter, SystemCodexRoutes};
use crate::relay::cursor_cli::{self, CursorConfig};
use crate::relay::daemon::{Config, Plugins};
use crate::relay::devin::{self, DevinConfig};
use crate::relay::existing_session::enablement;
use crate::relay::existing_session::grok::ExistingLeaderAuthority;
use crate::relay::existing_session::muse_open;
use crate::relay::existing_session::paseo_muse;
use crate::relay::fleet::{Fleet, Worker};
use crate::relay::grok::{GrokConfig, GrokSettings};
use crate::relay::inject::{InjectOutcome, Injector};
use crate::relay::managed_sessions::{
    ManagedAuthority, ManagedBinding, ManagedLaunch, ManagedSessions,
};
use crate::relay::muse::MuseConfig;
use crate::relay::openclaw::OpenClawConfig;
use crate::relay::opencode::{OpenCodeConfig, OpenCodeSettings};
use crate::relay::opencode_existing;
use crate::relay::outbound::{self, RelaySend, ServingPath};
use crate::relay::process::{
    claude_start_matches, codex_locked_threads, codex_process_vouches_for_thread, resume_argument,
    ProcessInfo, ProcessSnapshot, ProcessTable, SystemProcesses, MAX_ANCESTRY,
};
use crate::relay::sessions::{
    CallerMiss, Contest, DiscoveredSession, SessionDirectory, SessionPartition,
    UnreadableSessionFile,
};
use crate::relay::store::{is_uuid, SessionKind, Target};
use crate::relay::workspace;
use opencode_reply::CallerUse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) mod adapters;
mod codex_homes;
pub(crate) use codex_homes::proven_config as proven_codex_config;
pub use codex_homes::CodexHomeIndex;
pub(crate) use codex_homes::{
    same_home as same_codex_home, HomeKey as CodexHomeKey, INDEX_FILE as CODEX_INDEX_FILE,
};
use codex_homes::{CodexRoute, HomeCodexRouter, HomeRoutes};
mod codex_router;
mod directory_trait;
pub(crate) mod messaging;
mod native_continuation;
mod native_read;
mod paths;
use paths::{expand_path, is_under};
mod session_directory;
use session_directory::fleet_key;
mod routes;
mod terminal;

fn held_rollouts_miss(refusal: codex::app_server::transcript::HeldRolloutsRefusal) -> CallerMiss {
    use crate::relay::sessions::CodexWitnessRefusal as Witness;
    use codex::app_server::transcript::HeldRolloutsRefusal as Held;
    match refusal {
        Held::AbsentWithoutShutdownProof => CallerMiss::CodexHistoryUnavailable,
        Held::ConflictingRollouts => CallerMiss::CodexWitness(Witness::ConflictingRollouts),
        Held::RecordedWithoutRollout => CallerMiss::CodexWitness(Witness::RecordedWithoutRollout),
        Held::UninspectableStore => CallerMiss::CodexWitness(Witness::UninspectableStore),
    }
}

/// Where this computer's sessions keep their state, and whose they are.
#[derive(Clone, Debug)]
pub struct LocalConfig {
    pub pi: crate::relay::pi::PiConfig,
    pub omp: crate::relay::pi::PiConfig,
    /// Private records of leaders this core spawned; independent of existing-session discovery.
    pub spawned_grok: Option<PathBuf>,
    pub codex: CodexConfig,
    /// Every Codex home this person signs in to (`codex_dirs`). A thread in
    /// a shared home other than `codex`'s is delivered to and read there
    /// (`codex_homes`); a home that is not shared is never used.
    pub codex_homes: crate::relay::codex_dirs::CodexHomes,
    pub claude: ClaudeConfig,
    pub grok: GrokConfig,
    pub muse: MuseConfig,
    /// Delivery into an open Muse session through a courier. On by default
    /// where Muse is installed; `AGENT_RELAY_ENABLE_MUSE_OPEN=0` turns it off.
    pub muse_open: bool,
    pub fleet: Fleet,
    /// Only this user's processes are sessions.
    pub uid: u32,
    /// Working trees automatic activation must never admit.
    pub auto_activate_excluded_dirs: Vec<PathBuf>,
    /// The already-open Grok route's own registry and journal, under the
    /// app's data directory; `None` while `AGENT_RELAY_ENABLE_EXISTING_GROK`
    /// is off, and until `plugins_with` sets it.
    pub existing_grok: Option<enablement::Paths>,
    /// The courier route's delivery journal, under the app data directory;
    /// `None` while muse-open is off, and until `plugins_with` sets it.
    pub existing_muse_journal: Option<PathBuf>,
    pub opencode: OpenCodeConfig,
    /// Delivery into OpenCode sessions through Agent Relay's OpenCode
    /// plugin. Sessions appear only once the person turns the plugin on in
    /// Settings; `AGENT_RELAY_ENABLE_OPENCODE_OPEN=0` turns the route off.
    pub opencode_open: bool,
    /// The plugin route's delivery journal, under the app data directory;
    /// `None` while the route is off, and until `plugins_with` sets it.
    pub opencode_open_journal: Option<PathBuf>,
    /// Where Devin keeps `session_locks/` and the relay inbox its hooks drain.
    pub devin: DevinConfig,
    /// Where Cursor CLI keeps its conversations, and the inbox Agent Relay's
    /// Cursor hooks drain.
    pub cursor: CursorConfig,
    pub copilot: crate::relay::copilot::CopilotConfig,
    pub antigravity: crate::relay::antigravity::AntigravityConfig,
    /// Aside's state, CLI and daemon, and this core's delivery journal for it.
    pub aside: crate::relay::aside::AsideConfig,
    /// What the build knows about sessions beyond this computer's discovery.
    pub sources: crate::relay::session_sources::SessionSources,
    /// The person's local OpenClaw Gateway and this core's state for it;
    /// `None` until `plugins_with` sets it, and while
    /// `AGENT_RELAY_ENABLE_OPENCLAW=0` turns the route off.
    pub openclaw: Option<OpenClawConfig>,
    /// The person's Hermes home and this core's state for it; `None` until
    /// `plugins_with` sets it, and while `AGENT_RELAY_ENABLE_HERMES=0`.
    pub hermes: Option<crate::relay::hermes::HermesConfig>,
    /// Whether this core is an Agent Relay Dev build; used only for
    /// backwards-compatible lookup of pre-upgrade `spawned-dev` runtimes.
    pub(crate) development_build: bool,
    /// Where daemon-spawned Claude sessions keep their `<session>.input` FIFO
    /// and `<session>.jsonl` output log (`spawn::launch::SPAWN_LOGS`).
    pub spawn_logs: Option<PathBuf>,
}

impl LocalConfig {
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> LocalConfig {
        let auto_activate_excluded_dirs = env("AGENT_RELAY_AUTO_ACTIVATE_EXCLUDED_DIRS")
            .map(|value| {
                value
                    // `PATH`'s separator: `;` on Windows, where `:` is in
                    // every drive path.
                    .split(if cfg!(windows) { ';' } else { ':' })
                    .filter(|part| !part.is_empty())
                    .filter_map(|part| expand_path(part, home))
                    .collect()
            })
            .unwrap_or_else(|| {
                vec![
                    std::env::temp_dir(),
                    PathBuf::from("/tmp"),
                    PathBuf::from("/var/tmp"),
                ]
            });
        LocalConfig {
            pi: crate::relay::pi::PiConfig::from_env(env, home),
            omp: crate::relay::pi::PiConfig::omp_from_env(env, home),
            spawned_grok: None,
            codex: CodexConfig::from_env(env, home),
            codex_homes: crate::relay::codex_dirs::CodexHomes::from_env(
                env,
                home,
                &workspace::relay_home(env, home),
            ),
            claude: ClaudeConfig::from_env(env, home),
            grok: GrokConfig::from_env(env, home),
            muse: MuseConfig::from_env(env, home),
            muse_open: env("AGENT_RELAY_ENABLE_MUSE_OPEN").as_deref() != Some("0"),
            fleet: Fleet::new(workspace::relay_home(env, home)),
            uid: crate::relay::peer::current_uid(),
            auto_activate_excluded_dirs,
            existing_grok: None,
            existing_muse_journal: None,
            opencode: OpenCodeConfig::from_env(env, home),
            opencode_open: env("AGENT_RELAY_ENABLE_OPENCODE_OPEN").as_deref() != Some("0"),
            opencode_open_journal: None,
            devin: DevinConfig::from_env(env, home),
            cursor: CursorConfig::from_env(env, home),
            copilot: crate::relay::copilot::CopilotConfig::from_env(env, home),
            antigravity: crate::relay::antigravity::AntigravityConfig::from_env(env, home),
            aside: crate::relay::aside::AsideConfig::from_env(env, home),
            sources: Default::default(),
            openclaw: None,
            hermes: None,
            development_build: false,
            spawn_logs: None,
        }
    }
}

/// The sessions on this computer, found from their own state.
pub struct LocalSessions {
    config: LocalConfig,
    /// The kernel's process table, read directly: caller identification,
    /// lock and incarnation proofs, and anything acted on at once.
    table: Arc<dyn ProcessTable>,
    /// What discovery scans read: a time-bounded snapshot in the daemon
    /// (`process::ProcessSnapshot`), never used to prove a caller.
    scans: Arc<dyn ProcessTable>,
    /// The fleet's sessions as last read, kept out of the listing while
    /// a broker cannot be read.
    fleet_owned: std::sync::Mutex<HashSet<Target>>,
    /// The repositories the organization makes join the relay by
    /// themselves, read on every check
    /// (`SessionDirectory::forced_repositories_from`).
    forced_repositories: std::sync::Mutex<Option<crate::relay::sessions::ForcedRepositories>>,
    /// Codex's threads as last read, kept while Codex holds its database.
    codex_threads: std::sync::Mutex<session_directory::CodexDiscoveryCache>,
    /// The other shared Codex homes' threads as last read, kept while one
    /// of their databases cannot be read (`codex_homes::discover_others`).
    codex_other_threads: std::sync::Mutex<codex_homes::OtherHomeThreads>,
    /// The app-server's loaded threads as last read.
    codex_loaded: codex::LoadedThreads,
    /// Which shared Codex home each thread was last proven in, shared with
    /// the injector (`codex_homes`).
    codex_home_index: CodexHomeIndex,
    /// The installed, trusted hook reaches runtime-proven Codex user chats.
    codex_hook: Option<Arc<codex::stop_hook::StopHookInbox>>,
    managed: Option<Arc<ManagedSessions>>,
    /// The Gateway's agents as last listed.
    openclaw: crate::relay::openclaw::Listing,
    /// Whether the Hermes API answered, as last checked.
    hermes: crate::relay::hermes::Listing,
}

impl LocalSessions {
    /// Whether a live `grok-open` row can be reached. Never bound, or bound
    /// and proving, it can. A stored binding that no longer proves can be
    /// reached only once its leader is proven dead: delivery then rebinds the
    /// session to the running leader (`rebind_open_grok`), as after Grok
    /// restarts its leader. While that leader is not proven dead, delivery
    /// waits and does not rebind, so the session is not reachable even when
    /// another leader of this user keeps its row live. Fails closed when
    /// either registry cannot be read.
    fn grok_open_reachable(&self, session_id: &str) -> bool {
        let Some(paths) = &self.config.existing_grok else {
            return false;
        };
        let Ok(existing) =
            existing_grok_bindings(&self.config, &self.table, self.managed.as_deref())
        else {
            return false;
        };
        if existing
            .free
            .iter()
            .any(|binding| binding.session_id == session_id)
        {
            return true;
        }
        let stored = match enablement::Registry::open(&paths.bindings)
            .map(|registry| registry.stored(session_id))
        {
            Ok(Ok(stored)) => stored,
            _ => return false,
        };
        match stored {
            None => true,
            Some(binding) => {
                use crate::relay::existing_session::grok::Authority;
                use crate::relay::existing_session::grok::ExistingLeaderAuthority;
                ExistingLeaderAuthority::new(self.table.clone()).dead(&binding)
            }
        }
    }

    pub fn with_managed(mut self, managed: Arc<ManagedSessions>) -> Self {
        self.managed = Some(managed);
        self
    }

    /// The Grok sessions this user has open, from Grok's own live-session
    /// registry and from `grok agent stdio` processes Paseo is driving, as
    /// `grok-open` rows that adding binds. A session already listed from its
    /// binding, or claimed by the managed registry, is not listed again; a
    /// managed registry that cannot be read lists none, as a conflict cannot
    /// be ruled out. A TUI row is live only while an already-open leader of
    /// this user is running. A Paseo row is live only while that stdio client
    /// is attached to a leader that is running: a `--no-leader` client is
    /// listed and is not deliverable.
    fn open_grok_sessions(&self, existing: &ExistingGrokBindings) -> Vec<DiscoveredSession> {
        if self.config.existing_grok.is_none() {
            return Vec::new();
        }
        let Ok(claims) = ManagedGrokClaims::read(self.managed.as_deref()) else {
            return Vec::new();
        };
        let bound: HashSet<&str> = existing
            .free
            .iter()
            .map(|binding| binding.session_id.as_str())
            .collect();
        let leader =
            !crate::relay::existing_session::grok::open_leader_pids(&*self.scans, self.config.uid)
                .is_empty();
        crate::relay::grok::discover(
            &self.config.grok,
            &*self.scans,
            self.config.uid,
            leader,
            &|session| bound.contains(session) || claims.sessions.contains(session),
        )
    }

    /// The Claude Code terminal session or Codex thread the process `pid`
    /// is nearest inside: the first ancestor (itself included) that is a
    /// live Claude Code session with its recorded start time, or a trusted
    /// Codex, which names its thread only by `resume <thread>` together with
    /// that thread's writer lock; the walk
    /// ends at the first Codex either way, so a Codex process never lends a
    /// caller an outer session's identity. A running Claude Code session
    /// whose registry file does not parse also ends the walk, as
    /// `CallerMiss::Unreadable`. A present `CODEX_THREAD_ID`
    /// decides alone after the nearest trusted Codex's writer lock is
    /// checked, including the claimed lock of a shared app-server.
    ///
    /// A walk that stops at an agent process of this user's without naming
    /// one session, and a session tag that names nobody while the caller
    /// runs under such a process, are `CallerMiss::Unattributed`;
    /// `CallerMiss::NotASession` only when no agent process is above the
    /// caller at all.
    /// The Pi or omp session whose live binding `pid` holds itself.
    fn pi_caller(&self, pid: i32) -> Option<Target> {
        [SessionKind::Pi, SessionKind::Omp]
            .into_iter()
            .find_map(|kind| {
                let extension = self.config.extension(kind)?;
                crate::relay::pi::caller(extension, &*self.table, self.config.uid, pid)
                    .map(|binding| Target::new(kind, binding.session_id()))
            })
    }

    #[cfg(test)]
    fn caller_target(&self, pid: i32) -> Result<Target, CallerMiss> {
        self.caller_target_for(pid, CallerUse::Session)
    }

    fn caller_target_for(&self, pid: i32, caller_use: CallerUse) -> Result<Target, CallerMiss> {
        // Agent Relay's Pi and omp extension runs inside the Pi or omp
        // process and speaks to the socket itself: the caller is a process
        // that holds a live session binding (`pi::bindings`: this exact
        // process, by pid and kernel start time, holding its instance's
        // session file open).
        if let Some(target) = self.pi_caller(pid) {
            return Ok(target);
        }
        let table = &*self.table;
        let uid = self.config.uid;
        let claude = claude::registry(&self.config.claude, table);
        // An agent started inside another inherits its session variables,
        // so while OpenCode is the nearest agent above the caller, an
        // inherited `CODEX_THREAD_ID` or `GROK_SESSION_ID` names nobody, and
        // otherwise an inherited OpenCode tag does not.
        let opencode_nearest = self.opencode_is_nearest(pid, &claude);
        // And while Devin or Cursor CLI is the nearest agent — a session
        // nested inside Codex, say — an inherited `CODEX_THREAD_ID` or
        // `GROK_SESSION_ID` names nobody either: the walk below must reach
        // that ancestor and let the file it holds decide.
        let devin_nearest = self.devin_is_nearest(pid, &claude);
        let codex_tag_gate =
            grok_caller::codex_tag_gate(table, pid, uid, opencode_nearest, devin_nearest);
        if codex_tag_gate.is_ok() {
            // An app-server running several chats holds every one of their
            // locks, so the tag alone picks among them unproven. Such a
            // caller is named only when the app-server itself reports the
            // tagged chat running the caller's own command (its
            // `CODEX_TOOL_CALL_ID`), which no other chat can forge; otherwise
            // it is nobody, as under a Grok leader below. One chat per
            // app-server (or a CLI) is unaffected. The gate and the thread's
            // voucher read the app-server's locks once, together
            // (`codex_tagged_caller`).
            return match crate::relay::process::codex_tagged_caller(table, pid, uid) {
                crate::relay::process::CodexTag::Named(id) => {
                    Ok(Target::new(SessionKind::Codex, id))
                }
                crate::relay::process::CodexTag::Shared {
                    thread,
                    executable,
                    app_server,
                    caller,
                } => self
                    .shared_codex_caller(&caller, &app_server, &thread, &executable)
                    .and_then(|vouched| {
                        vouched
                            .then(|| Target::new(SessionKind::Codex, thread))
                            .ok_or(CallerMiss::Unattributed)
                    }),
                crate::relay::process::CodexTag::Ambiguous => Err(CallerMiss::Unattributed),
                crate::relay::process::CodexTag::Nobody => Err(self.tag_miss(pid, &claude)),
            };
        }
        // Grok gives each tool process its session's id as
        // `GROK_SESSION_ID`, the way Codex gives `CODEX_THREAD_ID`. It
        // decides alone, once the process is proven to run under a Grok
        // leader of this user and Grok lists that session.
        if let Some(session_id) = table
            .environment_var(pid, "GROK_SESSION_ID")
            .map(|id| id.trim().to_lowercase())
            .filter(|id| !opencode_nearest && !devin_nearest && is_uuid(id))
        {
            return self
                .grok_target(pid, &session_id)
                .ok_or_else(|| self.tag_miss(pid, &claude))
                .inspect_err(|_| {
                    crate::relay::diagnostics::attribution_refused(pid, "grok_tag_unproven")
                });
        }
        // One Grok leader can hold several sessions, and without
        // `GROK_SESSION_ID` nothing in a tool process says which one started
        // it. So while the already-open route is on, such a process under
        // any Grok leader of this user is nobody: the walk stops there rather
        // than naming one of its sessions, or an outer session, as the
        // sender. It is read from argv alone, so no registry or socket
        // failure can let the walk past a leader.
        let stop_at_grok_leaders =
            self.config.existing_grok.is_some() || self.config.spawned_grok.is_some();
        let found = match self.walk_caller(pid, &claude, stop_at_grok_leaders, caller_use) {
            // A host can exit and leave the caller reparented during the
            // walk. We already saw OpenCode, so losing the host must not
            // turn a session caller into a person caller.
            Err(CallerMiss::NotASession) if opencode_nearest => Err(CallerMiss::Unattributed),
            // Nor may it lend the caller whatever outer session the walk
            // reaches instead (the Claude Code or Codex session OpenCode ran
            // inside, once a subreaper adopts the orphan). A nearer agent the
            // walk recognises is still its own caller: OpenCode stays nearest
            // only when the walk found something OpenCode's check does not
            // list, so refuse only when OpenCode has left the ancestry.
            Ok(target)
                if opencode_nearest
                    && !matches!(
                        target.kind,
                        SessionKind::OpenCode | SessionKind::OpenCodeOpen
                    )
                    && !self.opencode_is_nearest(pid, &claude) =>
            {
                crate::relay::diagnostics::attribution_refused(pid, "opencode_host_lost");
                Err(CallerMiss::Unattributed)
            }
            result => result,
        };
        if matches!(&found, Err(miss) if !matches!(miss, CallerMiss::NotASession)) {
            if let Err(reason) = codex_tag_gate {
                crate::relay::diagnostics::attribution_refused(pid, reason);
            }
        }
        found
    }

    /// Whether the shared Codex app-server's chat `thread` started the
    /// command `caller` belongs to, and the caller's ancestor directly under
    /// `app_server` is the process started for it. The managed daemon
    /// (`--listen unix://`) is asked (`codex::app_server::watch::vouch`): the
    /// caller's `CODEX_TOOL_CALL_ID` must name a command it announced for that
    /// chat. Any other app-server (one the ChatGPT desktop app runs over
    /// stdio, say) accepts no second client, so the transcripts of the chats
    /// it holds decide instead (`codex::app_server::transcript::vouch`).
    /// Every process read is the same one after the wait.
    fn shared_codex_caller(
        &self,
        caller: &crate::relay::process::ProcessInfo,
        app_server: &crate::relay::process::ProcessInfo,
        thread: &str,
        executable: &Path,
    ) -> Result<bool, CallerMiss> {
        let table = &*self.table;
        let pid = caller.pid;
        let refused = |code| {
            crate::relay::diagnostics::attribution_refused(pid, code);
            Ok(false)
        };
        if table.process(pid) != Some(*caller) {
            return refused("codex_shared_caller_changed");
        }
        // The caller's ancestor whose parent is the app-server: the process
        // the app-server started for a command.
        let mut spawned = *caller;
        let mut steps = 0;
        while spawned.parent != app_server.pid {
            steps += 1;
            match table.process(spawned.parent) {
                Some(parent) if steps < MAX_ANCESTRY && parent.pid > 1 => spawned = parent,
                _ => return refused("codex_shared_ancestry_unproven"),
            }
        }
        let Some(start_ms) =
            crate::relay::claude::clear::start_epoch_ms(table.start_clock(), &spawned)
        else {
            return refused("codex_shared_start_time_unavailable");
        };
        let witness = codex::app_server::watch::Spawned {
            pid: spawned.pid,
            start: spawned.start,
            start_ms,
            argv: table.arguments(spawned.pid),
        };
        let vouched = if codex::processes::is_proxied_app_server(table, app_server.pid) {
            let Some(call) = table
                .environment_var(pid, "CODEX_TOOL_CALL_ID")
                .map(|call| call.trim().to_string())
            else {
                return refused("codex_shared_tool_call_id_unreadable");
            };
            // The one command watcher follows the default home's app-server
            // (`watch::ensure` reconnects on another target), so a chat
            // proven in another Codex home, or not proven in one, is not
            // vouched for here.
            if !self.codex_in_default_home(thread) {
                return refused("codex_shared_non_default_home");
            }
            codex::app_server::watch::ensure(
                executable,
                &self.config.codex.home,
                &self.config.codex.sqlite_home,
            );
            match codex::app_server::watch::vouch_diagnostic(
                thread,
                &call,
                &witness,
                codex::app_server::watch::ANNOUNCE_WAIT,
            ) {
                Ok(()) => Ok(true),
                Err(reason) => refused(reason),
            }
        } else {
            self.transcript_vouches(app_server, thread, &witness)
        };
        // The recovery reason, like a positive identity, must describe the
        // same native caller and host inspected above.
        if table.process(pid) != Some(*caller) {
            return refused("codex_shared_caller_changed_after_witness");
        }
        if table.process(spawned.pid) != Some(spawned) {
            return refused("codex_shared_child_changed_after_witness");
        }
        if table.process(app_server.pid) != Some(*app_server) {
            return refused("codex_shared_host_changed_after_witness");
        }
        vouched
    }

    /// Whether the transcripts of the chats an app-server that cannot be
    /// watched holds name `thread` as the chat that started `spawned`
    /// (`codex::app_server::transcript`). The rollouts read are the ones the
    /// app-server itself has open, one for each writer lock it holds.
    fn transcript_vouches(
        &self,
        app_server: &crate::relay::process::ProcessInfo,
        thread: &str,
        spawned: &codex::app_server::watch::Spawned,
    ) -> Result<bool, CallerMiss> {
        use codex::app_server::transcript;
        let table = &*self.table;
        let open = table.opened_files(app_server.pid);
        let locks: std::collections::BTreeSet<String> = open
            .iter()
            .filter_map(|file| crate::relay::process::codex_thread_of_lock(&file.path))
            .collect();
        if !locks.contains(thread) {
            crate::relay::diagnostics::attribution_refused(
                spawned.pid,
                "codex_transcript_thread_lock_missing",
            );
            return Ok(false);
        }
        let history = |threads: &BTreeSet<String>| {
            // The app-server may use a different CODEX_HOME or
            // CODEX_SQLITE_HOME from the relay. Only its own inspectable
            // stores can prove that these locked chats have no durable
            // history requiring another pending-call check.
            let Ok(home) = codex::stop_hook::trust::live::process_home(table, app_server.pid, None)
            else {
                return codex::rollout::DurableHistory::Uninspectable;
            };
            let Ok(sqlite_home) =
                codex::stop_hook::trust::live::sqlite_home(table, app_server.pid, &home)
            else {
                return codex::rollout::DurableHistory::Uninspectable;
            };
            let config = CodexConfig {
                home,
                sqlite_home,
                ..self.config.codex.clone()
            };
            codex::rollout::durable_history(&config, threads)
        };
        let held = match transcript::held_rollouts(&locks, &open, history) {
            Ok(held) => held,
            Err(refusal) => {
                let detail = match refusal {
                    transcript::HeldRolloutsRefusal::ConflictingRollouts => {
                        "the open rollouts disagree"
                    }
                    transcript::HeldRolloutsRefusal::AbsentWithoutShutdownProof => {
                        "a held chat has no rollout and store absence cannot prove shutdown"
                    }
                    transcript::HeldRolloutsRefusal::RecordedWithoutRollout => {
                        "a recorded held chat has no open rollout"
                    }
                    transcript::HeldRolloutsRefusal::UninspectableStore => {
                        "a held chat has no rollout and its Codex stores cannot prove it empty"
                    }
                };
                crate::relay::diagnostics::write(format_args!(
                    "codex transcript witness: refused {thread}: {refusal:?}: {detail}"
                ));
                return Err(held_rollouts_miss(refusal));
            }
        };
        // Linux reads its boot time in whole seconds, so a process's start
        // there can show up to a second early or late.
        let slack_ms = match table.start_clock() {
            crate::relay::process::StartClock::Ticks => 1_100,
            crate::relay::process::StartClock::Micros
            | crate::relay::process::StartClock::Windows => 50,
        };
        let reread = |open: &[crate::relay::process::OpenedFile]| {
            let locks: std::collections::BTreeSet<String> = open
                .iter()
                .filter_map(|file| crate::relay::process::codex_thread_of_lock(&file.path))
                .collect();
            transcript::held_rollouts(&locks, open, history)
        };
        match transcript::vouch(
            held.rollouts(),
            thread,
            spawned,
            slack_ms,
            codex::app_server::watch::ANNOUNCE_WAIT,
        ) {
            // The chats the app-server holds must be the ones read: a chat
            // that opened meanwhile was never checked.
            Ok(()) => match reread(&table.opened_files(app_server.pid)) {
                Ok(current) if current == held => Ok(true),
                Err(refusal) => {
                    crate::relay::diagnostics::write(format_args!(
                        "codex transcript witness: refused {thread} on reread: {refusal:?}"
                    ));
                    Err(held_rollouts_miss(refusal))
                }
                _ => {
                    crate::relay::diagnostics::write(format_args!(
                        "codex transcript witness: refused {thread}: the held chats changed while reading"
                    ));
                    Err(CallerMiss::CodexWitness(
                        crate::relay::sessions::CodexWitnessRefusal::HeldChatsChanged,
                    ))
                }
            },
            Err(refusal) => {
                crate::relay::diagnostics::write(format_args!(
                    "codex transcript witness: refused {thread} for pid {}: {refusal:?}",
                    spawned.pid
                ));
                use crate::relay::sessions::CodexWitnessRefusal as Witness;
                Err(CallerMiss::CodexWitness(match refusal {
                    transcript::Refusal::NoOpenRollout => Witness::NoOpenRollout,
                    transcript::Refusal::Unknown(_) => Witness::UnreadableTranscript,
                    transcript::Refusal::NotSeen => Witness::CommandNotSeen,
                    transcript::Refusal::OtherChats(_) => Witness::OtherChats,
                    transcript::Refusal::AlreadyBound => Witness::AlreadyBound,
                }))
            }
        }
    }

    /// Why a session tag in the caller's environment named nobody: the
    /// caller is still under an agent process of this user's when the walk
    /// up from it would stop at one (a Grok leader included, whether or not
    /// its route is on), and outside every agent only when it would not.
    fn tag_miss(&self, pid: i32, claude: &claude::Registry) -> CallerMiss {
        match self.walk_caller(pid, claude, true, CallerUse::Session) {
            Err(CallerMiss::NotASession) => CallerMiss::NotASession,
            _ => CallerMiss::Unattributed,
        }
    }

    /// The Antigravity chat that started `child`, which `caller` is or runs
    /// under, in the runtime `host`. `contested` as in
    /// `antigravity::caller::name`.
    fn antigravity_caller(
        &self,
        caller: ProcessInfo,
        host: ProcessInfo,
        child: Option<ProcessInfo>,
        contested: &[String],
    ) -> Result<Target, CallerMiss> {
        use crate::relay::antigravity::caller::{name, Miss};
        let (config, uid) = (&self.config.antigravity, self.config.uid);
        name(config, &*self.table, uid, host, child, contested)
            .map(|id| Target::new(SessionKind::Antigravity, id))
            .map_err(|miss| match (miss, child) {
                (Miss::Contested(sessions), Some(child)) => {
                    CallerMiss::Contested(Box::new(Contest {
                        caller,
                        host,
                        child,
                        sessions,
                    }))
                }
                _ => CallerMiss::Unattributed,
            })
    }

    /// The walk up the caller's ancestry that `caller_target` ends with when
    /// no session tag decides: the nearest agent process of this user's
    /// names the session, or the caller is `CallerMiss::Unattributed`.
    fn walk_caller(
        &self,
        pid: i32,
        claude: &claude::Registry,
        stop_at_grok_leaders: bool,
        caller_use: CallerUse,
    ) -> Result<Target, CallerMiss> {
        let table = &*self.table;
        let uid = self.config.uid;
        let mut current = pid;
        // The caller itself, as the walk first saw it.
        let mut caller = None;
        // The process the walk came up from: the session's own child once
        // the walk reaches a session.
        let mut below = None;
        // A process of this user's running an executable named `codex` that
        // is not trusted names no session, and the walk goes on past it; but
        // a caller under one is never outside every agent: it is
        // unattributed, not `NotASession` (`person_guard` would serve it as
        // the person).
        let mut under_codex = false;
        let outside = |under_codex: bool, reason| {
            // An ordinary caller outside every session is the person at the
            // bridge, not a rejected agent. Only agent-bound refusals log.
            if under_codex {
                crate::relay::diagnostics::attribution_refused(pid, reason);
                crate::relay::diagnostics::attribution_refused(
                    pid,
                    "codex_walk_executable_untrusted",
                );
            }
            match under_codex {
                true => CallerMiss::Unattributed,
                false => CallerMiss::NotASession,
            }
        };
        for _ in 0..MAX_ANCESTRY {
            if current <= 1 {
                return Err(outside(under_codex, "caller_walk_no_session_ancestor"));
            }
            // An intermediate of another user (a `sudo`, say) is walked
            // past; only a session of this user's can be the caller's.
            let process = table
                .process(current)
                .ok_or_else(|| outside(under_codex, "caller_walk_process_unreadable"))?;
            let caller = *caller.get_or_insert(process);
            #[cfg(test)]
            if current == pid {
                table.after_first_caller_read();
            }
            let own = process.uid == uid;
            if let Some(found) = own
                .then(|| self.claude_caller(claude, process, below.as_ref()))
                .flatten()
            {
                return found.inspect_err(|_| {
                    crate::relay::diagnostics::attribution_refused(
                        pid,
                        "caller_walk_claude_refused",
                    )
                });
            }
            // This process is a running Claude Code session whose own
            // registry file does not parse. It is the caller's nearest
            // session, so the walk ends here rather than naming an outer
            // one, and the caller learns which file to look at.
            if let Some(file) = claude.unreadable.iter().find(|f| own && f.pid == current) {
                return Err(CallerMiss::Unreadable(file.clone()));
            }
            // Aside's daemon runs every chat of the person's, so nothing in
            // the kernel says which one a process under it serves: it is no
            // one chat, and never the person.
            if own && crate::relay::aside::is_daemon(table, current) {
                return Err(CallerMiss::Unattributed);
            }
            if own && lock_held::unattributed_runtime(table, current, stop_at_grok_leaders) {
                crate::relay::diagnostics::attribution_refused(
                    pid,
                    "caller_walk_unattributed_runtime",
                );
                return Err(CallerMiss::Unattributed);
            }
            // The nearest OpenCode process must vouch for the shell's
            // session. The walk stops here even if no session can be named.
            if own && crate::relay::opencode::is_opencode_process(table, current) {
                return self
                    .opencode_caller(caller, process, caller_use)
                    .ok_or(CallerMiss::Unattributed)
                    .inspect_err(|_| {
                        crate::relay::diagnostics::attribution_refused(
                            pid,
                            "caller_walk_opencode_unproven",
                        )
                    });
            }
            // Muse gives a tool process no session id, only a call id, but
            // its runtime registry records each open TUI's pid, and a Paseo
            // `muse serve` is itself the session. So the nearest Muse process
            // of this user's decides: the caller is the session listed for
            // that exact pid, still the same process after the lookup, or
            // nobody. Stopping at any Muse means a courier's tools are the
            // courier, which is never registered, and never the person's
            // session or an outer one.
            if own && self.config.muse_open && crate::relay::muse::is_muse_process(table, current) {
                let session =
                    crate::relay::muse::session_for_pid(&self.config.muse, table, uid, current);
                let same = table.process(current) == Some(process);
                return session
                    .filter(|_| same)
                    .map(|session| Target::new(SessionKind::MuseOpen, session.session_id))
                    .ok_or(CallerMiss::Unattributed)
                    .inspect_err(|_| {
                        crate::relay::diagnostics::attribution_refused(
                            pid,
                            "caller_walk_muse_unproven",
                        )
                    });
            }
            // A Pi or Oh My Pi harness running Agent Relay's extension: the
            // one binding it is the proven live holder of, or nobody.
            if let Some(caller) =
                pi_caller::caller(&self.config, table, current, process, below.as_ref())
            {
                return caller.inspect_err(|_| {
                    crate::relay::diagnostics::attribution_refused(pid, "caller_walk_pi_unproven")
                });
            }
            if own && crate::relay::antigravity::proof::is_antigravity_process(table, current, uid)
            {
                return self
                    .antigravity_caller(caller, process, below, &[])
                    .inspect_err(|_| {
                        crate::relay::diagnostics::attribution_refused(
                            pid,
                            "caller_walk_antigravity_unproven",
                        )
                    });
            }
            if let Some(caller) = lock_held::caller(&self.config, table, pid, current, process) {
                return caller.inspect_err(|_| {
                    crate::relay::diagnostics::attribution_refused(
                        pid,
                        "caller_walk_lock_holder_unproven",
                    )
                });
            }
            let trusted = own
                && table
                    .executable(current)
                    .is_some_and(|exe| table.is_trusted_codex(&exe));
            if trusted {
                // `resume <thread>` is the process's own argv; the writer lock
                // it holds for that thread is what the kernel vouches for.
                let arguments = table.arguments(current);
                let thread = resume_argument(&arguments)
                    .map(str::to_lowercase)
                    .filter(|id| is_uuid(id))
                    .filter(|id| codex_process_vouches_for_thread(table, current, id));
                let same = table.process(current) == Some(process);
                if !same {
                    crate::relay::diagnostics::attribution_refused(pid, "codex_walk_host_changed");
                } else if thread.is_none() {
                    crate::relay::diagnostics::attribution_refused(
                        pid,
                        "codex_walk_resume_unproven",
                    );
                }
                return thread
                    .filter(|_| same)
                    .map(|id| Target::new(SessionKind::Codex, id))
                    .ok_or(CallerMiss::Unattributed);
            }
            under_codex |= own
                && table
                    .executable(current)
                    .is_some_and(|exe| exe.file_stem().is_some_and(|name| name == "codex"));
            current = process.parent;
            below = Some(process);
        }
        Err(outside(under_codex, "caller_walk_ancestry_limit"))
    }
}

/// Grok 1.0.46 can take this long to initialize an ACP client against a
/// resident leader; the managed route allows the same at launch.
const EXISTING_GROK_INSPECT_TIMEOUT: Duration = Duration::from_secs(20);

impl LocalSessions {
    /// `register_existing` with the provider readback supplied, so tests need
    /// no Grok CLI. A session or leader the managed registry claims is
    /// refused, and so is any session while that registry is unreadable.
    fn register_existing_with(
        &self,
        request: enablement::OpenLeaderRequest,
        inspect: &dyn Fn(
            &crate::relay::existing_session::Binding,
            Arc<dyn crate::relay::existing_session::grok::Authority>,
        )
            -> Result<(String, String), crate::relay::existing_session::Failure>,
    ) -> Result<DiscoveredSession, String> {
        let Some(paths) = &self.config.existing_grok else {
            return Err("Already-open Grok registration is turned off.".into());
        };
        let claims = ManagedGrokClaims::read(self.managed.as_deref())
            .map_err(|_| "Managed session registry is unavailable.".to_string())?;
        if claims.sessions.contains(&request.session_id) {
            return Err("This Grok session already has a probe-managed binding.".into());
        }
        let registry = enablement::Registry::open(&paths.bindings)
            .map_err(|_| "The registered Grok binding store is unavailable.".to_string())?;
        if let Some(reason) = crate::relay::grok::paseo_unbindable(
            &self.config.grok,
            &*self.table,
            self.config.uid,
            &request.session_id,
        ) {
            return Err(reason);
        }
        let preferred = self.session_leader_socket(&request.session_id);
        let binding = enablement::register_open_leader_preferring(
            &registry,
            self.table.clone(),
            &request,
            &claims.leaders,
            inspect,
            preferred.as_deref(),
        )?;
        let mut session = enablement::session(&binding);
        if let Some(title) = crate::relay::grok::binding_title(&binding, &*self.table) {
            session.title = title;
        }
        Ok(session)
    }
}

impl LocalSessions {
    /// The leader socket the client of `session_id` is attached to, from the
    /// process Grok lists for it (the TUI, or a Paseo stdio client that
    /// shares a running leader) and that process's own argv and environment.
    /// `None` when Grok does not list the session as deliverable, including
    /// a Paseo client started with `--no-leader`.
    fn session_leader_socket(&self, session_id: &str) -> Option<PathBuf> {
        let tui =
            crate::relay::grok::open_sessions(&self.config.grok, &*self.table, self.config.uid)
                .into_iter()
                .find(|session| session.session_id == session_id)?
                .pid;
        session_leader_socket_of(&*self.table, tui)
    }
}

/// The leader socket registration prefers for a listed Grok client. See
/// [`crate::relay::grok::preferred_leader_socket`]. A Paseo client started
/// with `--no-leader` is not listed, so this is not asked for it.
pub(crate) fn session_leader_socket_of(table: &dyn ProcessTable, tui: i32) -> Option<PathBuf> {
    crate::relay::grok::preferred_leader_socket(table, tui)
}

/// The target a fleet worker would own for `target`. A fleet Grok worker is
/// listed as `grok`, and an already-open registration of that same session
/// must not become its second identity.
/// Which Grok route may carry a delivery to one session. The probe-managed
/// and already-open routes have separate registries and journals; a session
/// both claim is refused rather than resolved by preference.
enum GrokRoute {
    Managed(ManagedBinding),
    Existing(crate::relay::existing_session::Binding),
    Ambiguous,
    /// A registry could not be read, so a conflicting claim cannot be ruled
    /// out.
    Unavailable,
    None,
}

fn grok_route(
    config: &LocalConfig,
    table: &Arc<dyn ProcessTable>,
    managed: Option<&ManagedSessions>,
    target: &Target,
) -> GrokRoute {
    // The target's kind names its one route; a registration can never be
    // carried by the other route, even after its own binding is gone.
    let managed_binding = || managed.and_then(|managed| managed.binding(target));
    match target.kind {
        SessionKind::Grok if config.existing_grok.is_none() => {
            // The other route is off: exactly main's managed lookup.
            managed_binding().map_or(GrokRoute::None, GrokRoute::Managed)
        }
        SessionKind::Grok => match existing_grok_claim(config, table, managed, &target.id) {
            Err(()) => GrokRoute::Unavailable,
            // The same session also has an already-open binding.
            Ok(ExistingClaim::Free(_) | ExistingClaim::Conflicted) => GrokRoute::Ambiguous,
            Ok(ExistingClaim::Absent) => {
                managed_binding().map_or(GrokRoute::None, GrokRoute::Managed)
            }
        },
        SessionKind::GrokOpen => match existing_grok_claim(config, table, managed, &target.id) {
            Err(()) => GrokRoute::Unavailable,
            Ok(ExistingClaim::Conflicted) => GrokRoute::Ambiguous,
            Ok(ExistingClaim::Free(binding)) => GrokRoute::Existing(binding),
            Ok(ExistingClaim::Absent) => GrokRoute::None,
        },
        _ => GrokRoute::None,
    }
}

/// Every Grok binding in the managed registry, live or not, as claims on a
/// session and on a leader process.
#[derive(Default)]
struct ManagedGrokClaims {
    sessions: HashSet<String>,
    leaders: HashSet<(i32, u64)>,
}

impl ManagedGrokClaims {
    fn read(managed: Option<&ManagedSessions>) -> Result<Self, ()> {
        let Some(managed) = managed else {
            return Ok(Self::default());
        };
        let bindings = managed.grok_claims().map_err(|_| ())?;
        Ok(Self {
            sessions: bindings.iter().map(|b| b.session_id.clone()).collect(),
            leaders: bindings
                .iter()
                .map(|b| (b.leader_pid, b.leader_start))
                .collect(),
        })
    }

    fn covers(&self, binding: &crate::relay::existing_session::Binding) -> bool {
        self.sessions.contains(&binding.session_id)
            || self
                .leaders
                .contains(&(binding.leader_pid, binding.leader_start))
    }
}

enum ExistingClaim {
    Free(crate::relay::existing_session::Binding),
    /// Proved, but the managed registry claims its session or its leader.
    Conflicted,
    Absent,
}

/// The already-open binding of one session, judged against the managed
/// registry. `Err` when either registry cannot be read: a conflict cannot
/// then be ruled out. `Absent` while the route is off.
fn existing_grok_claim(
    config: &LocalConfig,
    table: &Arc<dyn ProcessTable>,
    managed: Option<&ManagedSessions>,
    session_id: &str,
) -> Result<ExistingClaim, ()> {
    let Some(paths) = &config.existing_grok else {
        return Ok(ExistingClaim::Absent);
    };
    let claims = ManagedGrokClaims::read(managed)?;
    let registry = enablement::Registry::open(&paths.bindings).map_err(|_| ())?;
    let binding = registry
        .proved_binding(session_id, &ExistingLeaderAuthority::new(table.clone()))
        .map_err(|_| ())?;
    Ok(match binding {
        Some(binding) if claims.covers(&binding) => ExistingClaim::Conflicted,
        Some(binding) => ExistingClaim::Free(binding),
        None => ExistingClaim::Absent,
    })
}

/// Every proved already-open binding no managed claim covers. Empty while
/// the route is off. `Err` when either registry cannot be read, so no
/// conflict can be ruled out.
#[derive(Default)]
struct ExistingGrokBindings {
    free: Vec<crate::relay::existing_session::Binding>,
}

fn existing_grok_bindings(
    config: &LocalConfig,
    table: &Arc<dyn ProcessTable>,
    managed: Option<&ManagedSessions>,
) -> Result<ExistingGrokBindings, ()> {
    let Some(paths) = &config.existing_grok else {
        return Ok(ExistingGrokBindings::default());
    };
    let claims = ManagedGrokClaims::read(managed)?;
    let registry = enablement::Registry::open(&paths.bindings).map_err(|_| ())?;
    let authority = ExistingLeaderAuthority::new(table.clone());
    let mut found = ExistingGrokBindings::default();
    for binding in registry.proved(&authority).map_err(|_| ())? {
        if !claims.covers(&binding) {
            found.free.push(binding);
        }
    }
    Ok(found)
}

/// Reads back a Grok session's model and version through its leader, as
/// `grok::inspect_session` does; tests supply one that starts no Grok.
type GrokInspect = Arc<
    dyn Fn(
            &crate::relay::existing_session::Binding,
            Arc<dyn crate::relay::existing_session::grok::Authority>,
        ) -> Result<(String, String), crate::relay::existing_session::Failure>
        + Send
        + Sync,
>;

/// Each session kind's route in, reply command and final answer.
#[derive(Clone)]
pub struct LocalInjector {
    config: Arc<LocalConfig>,
    table: Arc<dyn ProcessTable>,
    codex: Arc<CodexRouter>,
    grok_inspect: GrokInspect,
    /// Fleet PTY Codex workers carry an isolated `CODEX_SQLITE_HOME`.
    /// Routers are retained by their kernel-proven process binding so a
    /// Waiting handoff keeps its duplicate fence across Connect polls.
    fleet_codex: Arc<Mutex<HashMap<String, FleetCodexRouter>>>,
    /// Which shared Codex home each thread was last proven in, shared with
    /// `LocalSessions` (`codex_homes`).
    home_index: CodexHomeIndex,
    /// A router for each other shared Codex home, built on first use.
    home_codex: Arc<Mutex<HashMap<PathBuf, HomeCodexRouter>>>,
    home_routes: HomeRoutes,
    /// Each other shared home's hook inbox, which its router holds
    /// (`codex::stop_hook::HomeHooks`); none without Agent Relay's hook.
    home_hooks: Option<Arc<codex::stop_hook::HomeHooks>>,
    input_route_pins: Arc<Mutex<HashSet<(String, String)>>>,
    input_stores: Arc<
        Mutex<std::collections::VecDeque<((String, String), crate::relay::inject::InputStore)>>,
    >,
    serving: ServingPath,
    /// Runs `claude --cloud`, with the agents' environment.
    claude: claude::SystemRunner,
    managed: Option<Arc<ManagedSessions>>,
    opencode: Option<Arc<opencode_existing::OpenCodeInjector>>,
    managed_cancellations: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FleetCodexBinding {
    worker_name: String,
    pid: i32,
    start: u64,
    config: CodexConfig,
}

struct FleetCodexRouter {
    binding: FleetCodexBinding,
    router: Arc<CodexRouter>,
}

enum FleetCodexResolution {
    NotManaged,
    Bound(FleetCodexBinding),
    Unavailable(String),
    Refused(String),
}

#[derive(Debug)]
enum FleetCodexBindingError {
    Unavailable(String),
    Refused(String),
}

impl FleetCodexBindingError {
    #[cfg(test)]
    fn reason(&self) -> &str {
        match self {
            FleetCodexBindingError::Unavailable(reason)
            | FleetCodexBindingError::Refused(reason) => reason,
        }
    }
}

fn descends_from(table: &dyn ProcessTable, mut pid: i32, root: i32, uid: u32) -> bool {
    for _ in 0..MAX_ANCESTRY {
        if pid == root {
            return true;
        }
        let Some(process) = table.process(pid).filter(|process| process.uid == uid) else {
            return false;
        };
        if process.parent <= 1 || process.parent == pid {
            return false;
        }
        pid = process.parent;
    }
    false
}

/// The fleet worker name encoded by the broker's isolated SQLite home.
fn fleet_worker_name(table: &dyn ProcessTable, pid: i32) -> Option<String> {
    fleet_worker_home(table, pid).map(|(name, _)| name)
}

pub(crate) fn fleet_worker_home(table: &dyn ProcessTable, pid: i32) -> Option<(String, PathBuf)> {
    let raw = table.environment_var(pid, "CODEX_SQLITE_HOME")?;
    let path = PathBuf::from(raw.trim());
    if !path.is_absolute() || path.parent()?.file_name()? != "relay-agents" {
        return None;
    }
    let name = path
        .file_name()?
        .to_str()
        .filter(|name| !name.is_empty())
        .map(str::to_string)?;
    Some((name, path))
}

fn local_fleet_codex_names(
    config: &LocalConfig,
    table: &dyn ProcessTable,
    target: &Target,
) -> HashSet<String> {
    table
        .all_pids()
        .into_iter()
        .filter(|pid| {
            table
                .process(*pid)
                .is_some_and(|process| process.uid == config.uid)
                && codex::processes::is_terminal_codex(table, *pid)
                && {
                    let locked = codex_locked_threads(table, *pid);
                    locked.len() == 1 && locked.contains(&target.id)
                }
        })
        .filter_map(|pid| fleet_worker_name(table, pid))
        .collect()
}

/// Same-user fleet SQLite homes whose own Codex catalog contains `target`.
/// Inherited environment alone is not authority: shells and MCP servers below
/// an unrelated fleet worker carry the same home. The catalog tie is what
/// permits a broker lookup while that target's Codex process is still starting.
fn local_fleet_codex_catalog_names(
    config: &LocalConfig,
    table: &dyn ProcessTable,
    target: &Target,
) -> HashSet<String> {
    let homes: HashSet<(String, PathBuf)> = table
        .all_pids()
        .into_iter()
        .filter(|pid| {
            table
                .process(*pid)
                .is_some_and(|process| process.uid == config.uid)
        })
        .filter_map(|pid| fleet_worker_home(table, pid))
        .collect();
    homes
        .into_iter()
        .filter_map(|(name, sqlite_home)| {
            let candidate = CodexConfig {
                sqlite_home,
                ..config.codex.clone()
            };
            codex::threads::contains_unarchived(&candidate, &target.id)
                .is_some_and(|found| found)
                .then_some(name)
        })
        .collect()
}

fn verified_fleet_codex_binding(
    config: &LocalConfig,
    table: &dyn ProcessTable,
    worker: &Worker,
    target: &Target,
) -> Result<FleetCodexBinding, FleetCodexBindingError> {
    let hinted_roots: Vec<i32> = [worker.pid, worker.worker_pid]
        .into_iter()
        .flatten()
        .filter_map(|pid| i32::try_from(pid).ok())
        .collect();
    let roots: Vec<(i32, crate::relay::process::ProcessInfo)> = hinted_roots
        .iter()
        .copied()
        .filter_map(|pid| {
            table
                .process(pid)
                .filter(|process| process.uid == config.uid)
                .map(|process| (pid, process))
        })
        .collect();
    if roots.is_empty() {
        let reason = "The fleet Codex worker has no live provider process.".into();
        return Err(
            if !hinted_roots.is_empty() && hinted_roots.iter().all(|pid| table.process_gone(*pid)) {
                FleetCodexBindingError::Refused(reason)
            } else {
                FleetCodexBindingError::Unavailable(reason)
            },
        );
    }

    let mut candidates = Vec::new();
    let mut saw_terminal_codex = false;
    for pid in table.all_pids() {
        let Some(process) = table
            .process(pid)
            .filter(|process| process.uid == config.uid)
        else {
            continue;
        };
        if !roots
            .iter()
            .any(|(root, _)| descends_from(table, pid, *root, config.uid))
        {
            continue;
        }
        if !codex::processes::is_terminal_codex(table, pid) {
            continue;
        }
        saw_terminal_codex = true;
        let locked = codex_locked_threads(table, pid);
        if locked.len() != 1 || !locked.contains(&target.id) || table.process(pid) != Some(process)
        {
            continue;
        }
        let Some(executable) = table
            .executable(pid)
            .filter(|path| table.is_trusted_codex(path))
        else {
            continue;
        };
        candidates.push((pid, process, executable));
    }
    if roots
        .iter()
        .any(|(pid, process)| table.process(*pid) != Some(*process))
    {
        return Err(FleetCodexBindingError::Unavailable(
            "The fleet Codex worker process changed during verification.".into(),
        ));
    }
    let [(pid, process, executable)] = candidates.as_slice() else {
        return Err(if candidates.is_empty() && !saw_terminal_codex {
            FleetCodexBindingError::Unavailable(
                "The fleet worker has not started an injectable Codex process.".into(),
            )
        } else {
            FleetCodexBindingError::Refused(if candidates.is_empty() {
                "The fleet Codex process does not own this thread.".into()
            } else {
                "More than one fleet Codex process claims this thread.".into()
            })
        });
    };
    if worker
        .session_id
        .as_deref()
        .is_some_and(|session| !session.eq_ignore_ascii_case(&target.id))
    {
        return Err(FleetCodexBindingError::Refused(
            "The fleet worker reports a different Codex thread.".into(),
        ));
    }
    let home = match table.environment_var(*pid, "CODEX_HOME") {
        Some(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            if !path.is_absolute() {
                return Err(FleetCodexBindingError::Refused(
                    "The fleet Codex process has an invalid CODEX_HOME.".into(),
                ));
            }
            path
        }
        _ => config.codex.home.clone(),
    };
    let sqlite_home = match table.environment_var(*pid, "CODEX_SQLITE_HOME") {
        Some(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            if !path.is_absolute()
                || fleet_worker_name(table, *pid).as_deref() != Some(&worker.name)
            {
                return Err(FleetCodexBindingError::Refused(
                    "The fleet Codex process has an invalid CODEX_SQLITE_HOME.".into(),
                ));
            }
            path
        }
        _ => {
            return Err(FleetCodexBindingError::Unavailable(
                "The fleet Codex process has no isolated SQLite home yet.".into(),
            ))
        }
    };
    Ok(FleetCodexBinding {
        worker_name: worker.name.clone(),
        pid: *pid,
        start: process.start,
        config: CodexConfig {
            ipc_socket: home.join("ipc/ipc.sock"),
            home,
            sqlite_home,
            executable: Some(executable.clone()),
        },
    })
}

impl LocalInjector {
    pub fn new(
        config: LocalConfig,
        table: Arc<dyn ProcessTable>,
        codex: CodexRouter,
        serving: ServingPath,
    ) -> LocalInjector {
        let home_index = CodexHomeIndex::for_config(&config);
        LocalInjector {
            home_index,
            config: Arc::new(config),
            table,
            codex: Arc::new(codex),
            grok_inspect: Arc::new(|binding, authority| {
                crate::relay::existing_session::grok::inspect_session(
                    binding,
                    authority,
                    EXISTING_GROK_INSPECT_TIMEOUT,
                )
            }),
            fleet_codex: Arc::new(Mutex::default()),
            home_codex: Arc::new(Mutex::default()),
            home_routes: codex_homes::system_home_routes(),
            home_hooks: None,
            input_stores: Arc::new(Mutex::default()),
            input_route_pins: Arc::new(Mutex::default()),
            serving,
            claude: claude::SystemRunner::default(),
            managed: None,
            opencode: None,
            managed_cancellations: Arc::new(Mutex::default()),
        }
    }

    /// `new` with the Grok readback supplied, so tests need no Grok CLI.
    #[cfg(test)]
    fn with_grok_inspect(mut self, inspect: GrokInspect) -> LocalInjector {
        self.grok_inspect = inspect;
        self
    }

    /// Whether Grok still lists `session_id` as deliverable in `directory`:
    /// its TUI registry, or a Paseo `grok agent stdio` of this user that is
    /// attached to a leader that is running.
    fn grok_session_open(&self, session_id: &str, directory: Option<&Path>) -> bool {
        crate::relay::grok::open_sessions(&self.config.grok, &*self.table, self.config.uid)
            .iter()
            .any(|session| {
                session.session_id == session_id
                    && directory.is_none_or(|wanted| {
                        session.cwd.as_deref().is_some_and(|cwd| {
                            let recorded = Path::new(cwd);
                            recorded == wanted
                                || std::fs::canonicalize(recorded).ok()
                                    == std::fs::canonicalize(wanted).ok()
                        })
                    })
            })
    }

    /// Rebinds an already-open Grok session whose leader Grok replaced (as it
    /// does on update) to the leader now running, under the stored
    /// workspace, owner and uid. `Ok(None)` when there is nothing to rebind.
    fn rebind_open_grok(
        &self,
        target: &Target,
    ) -> Result<Option<crate::relay::existing_session::Binding>, String> {
        let Some(paths) = &self.config.existing_grok else {
            return Ok(None);
        };
        let claims = ManagedGrokClaims::read(self.managed.as_deref())
            .map_err(|_| "Managed session registry is unavailable.".to_string())?;
        let registry = enablement::Registry::open(&paths.bindings)
            .map_err(|_| "The registered Grok binding store is unavailable.".to_string())?;
        let inspect = self.grok_inspect.clone();
        let preferred =
            crate::relay::grok::open_sessions(&self.config.grok, &*self.table, self.config.uid)
                .into_iter()
                .find(|session| session.session_id == target.id)
                .and_then(|session| session_leader_socket_of(&*self.table, session.pid));
        enablement::rebind_replaced_leader(
            &registry,
            self.table.clone(),
            &target.id,
            &|stored| self.grok_session_open(&stored.session_id, Some(&stored.cwd)),
            &claims.leaders,
            &move |binding, authority| inspect(binding, authority),
            preferred.as_deref(),
        )
    }

    /// The directory the session's stored binding was made in, proven or not.
    fn stored_grok_directory(&self, target: &Target) -> Option<PathBuf> {
        let paths = self.config.existing_grok.as_ref()?;
        let registry = enablement::Registry::open(&paths.bindings).ok()?;
        registry.stored(&target.id).ok().flatten().map(|b| b.cwd)
    }

    /// Whether `pinned` names `binding` or a binding it replaced after its
    /// leader was proven gone. `Err` when the registry cannot be read.
    fn existing_pin_accepts(
        &self,
        binding: &crate::relay::existing_session::Binding,
        pinned: &str,
    ) -> Result<bool, ()> {
        let paths = self.config.existing_grok.as_ref().ok_or(())?;
        let registry = enablement::Registry::open(&paths.bindings).map_err(|_| ())?;
        registry.pin_accepts(binding, pinned).map_err(|_| ())
    }

    /// Resolves a broker-owned Codex target to the exact provider process
    /// and that process's isolated SQLite home. Broker I/O is attempted only
    /// after trusted local fleet SQLite-home evidence or a cached binding.
    /// An exact writer lock binds immediately; a still-starting provider stays
    /// unavailable instead of falling through to the desktop Codex queue.
    fn fleet_codex_binding(&self, target: &Target) -> FleetCodexResolution {
        let exact_names = local_fleet_codex_names(&self.config, &*self.table, target);
        let catalog_names = local_fleet_codex_catalog_names(&self.config, &*self.table, target);
        let cached = self
            .fleet_codex
            .lock()
            .unwrap()
            .get(&target.key())
            .map(|cached| cached.binding.clone());
        if exact_names.is_empty() && catalog_names.is_empty() && cached.is_none() {
            return FleetCodexResolution::NotManaged;
        }
        let workers = match self.config.fleet.workers_blocking() {
            Ok(workers) => workers,
            Err(error) => return FleetCodexResolution::Unavailable(error.message),
        };
        let mut bound = Vec::new();
        let mut unavailable = None;
        let mut refused = None;
        for worker in workers
            .into_iter()
            .filter(|worker| worker.provider_key() == "codex")
        {
            let broker_target = worker.managed_target();
            let exact = exact_names.contains(&worker.name);
            let cached_worker = cached
                .as_ref()
                .is_some_and(|binding| binding.worker_name == worker.name);
            let catalog = catalog_names.contains(&worker.name);
            if broker_target.as_ref() != Some(target) && !exact && !catalog && !cached_worker {
                continue;
            }
            match verified_fleet_codex_binding(&self.config, &*self.table, &worker, target) {
                Ok(binding) => bound.push(binding),
                Err(FleetCodexBindingError::Unavailable(reason)) => unavailable = Some(reason),
                Err(FleetCodexBindingError::Refused(reason)) => refused = Some(reason),
            }
        }
        match bound.as_slice() {
            [binding] => FleetCodexResolution::Bound(binding.clone()),
            [] if unavailable.is_some() => FleetCodexResolution::Unavailable(unavailable.unwrap()),
            [] if refused.is_some() => FleetCodexResolution::Refused(refused.unwrap()),
            [] if cached.is_some() => {
                let binding = cached.unwrap();
                if catalog_names.contains(&binding.worker_name) {
                    FleetCodexResolution::Unavailable(
                        "The fleet Codex worker is restarting its provider process.".into(),
                    )
                } else {
                    match self.table.process(binding.pid) {
                        Some(process)
                            if process.start == binding.start && process.uid == self.config.uid =>
                        {
                            FleetCodexResolution::Unavailable(
                                "The fleet worker registration is temporarily unavailable.".into(),
                            )
                        }
                        Some(_) => FleetCodexResolution::Refused(
                            "The fleet Codex process was replaced.".into(),
                        ),
                        None if self.table.process_gone(binding.pid) => {
                            FleetCodexResolution::Refused("The fleet Codex process ended.".into())
                        }
                        None => FleetCodexResolution::Unavailable(
                            "The fleet Codex process could not be verified.".into(),
                        ),
                    }
                }
            }
            [] if !catalog_names.is_empty() => FleetCodexResolution::Unavailable(
                "The fleet broker has not published this local Codex worker yet.".into(),
            ),
            [] => FleetCodexResolution::NotManaged,
            _ => FleetCodexResolution::Refused(
                "More than one fleet worker claims this Codex thread.".into(),
            ),
        }
    }

    /// Launches agent CLIs with the supplied `environment` hook.
    pub fn with_agent_environment(mut self, environment: Option<claude::AgentEnvironment>) -> Self {
        self.claude = claude::SystemRunner { environment };
        self
    }

    fn can_reply(&self, target: &Target) -> bool {
        match target.kind {
            // T3 reopens its exact thread before the reply command can run.
            // When it runs, the socket still rechecks the caller's writer proof.
            SessionKind::Codex => self.codex_config_for(target).is_some_and(|config| {
                !codex::live_threads(&config, &*self.table, self.config.uid, [target.id.as_str()])
                    .is_empty()
            }),
            SessionKind::ClaudeTerminal => {
                claude::terminal_session(&self.config.claude, &*self.table, &target.id)
                    .is_some_and(|session| session.can_reply())
            }
            SessionKind::External | SessionKind::ClaudeCloud | SessionKind::Copilot => false,
            // An Aside chat's own shell is sandboxed away from the socket;
            // its final answer is read back instead (`final_answer`).
            SessionKind::Aside => false,
            SessionKind::Antigravity => crate::relay::antigravity::session(
                &self.config.antigravity,
                &*self.table,
                self.config.uid,
                &target.id,
            )
            .is_some(),
            SessionKind::OpenCode => self.managed.as_ref().is_some_and(|managed| {
                crate::relay::opencode::managed::can_reply(
                    managed,
                    &self.config.opencode,
                    &*self.table,
                    target,
                )
            }),
            // A Grok tool process names its session through
            // `GROK_SESSION_ID`, so an open session can answer on the socket.
            // The managed route's sessions run under a probe-launched leader
            // with no such registry entry, so no reply command is offered.
            SessionKind::GrokOpen => {
                self.config.existing_grok.is_some()
                    && crate::relay::grok::open_sessions(
                        &self.config.grok,
                        &*self.table,
                        self.config.uid,
                    )
                    .iter()
                    .any(|session| session.session_id == target.id)
            }
            SessionKind::Grok => {
                grok_caller::bound(&self.config, &self.table, &target.id).is_some()
            }
            // A Muse tool is identified by its nearest Muse ancestor: the
            // pid the registry records, or the `muse serve` process Paseo
            // is driving. While that session is open it gets the same reply
            // command as the other CLIs. The walk still stops at the first
            // Muse process, so a courier's tools are never this session.
            SessionKind::MuseOpen => {
                self.config.muse_open
                    && crate::relay::muse::open_session(
                        &self.config.muse,
                        &*self.table,
                        self.config.uid,
                        &target.id,
                    )
                    .is_some()
            }
            // Agent Relay's plugin tags each of the session's shells, so a
            // session one live plugin process holds can answer on the socket,
            // when that process holds no other session (the socket refuses a
            // tag that could name either) or the session's send token picks
            // it (`session_send_tokens`).
            SessionKind::OpenCodeOpen => {
                self.config.opencode_open
                    && crate::relay::opencode::holder(
                        &self.config.opencode,
                        &*self.table,
                        self.config.uid,
                        &target.id,
                    )
                    .is_ok_and(|(process, _)| {
                        process.sessions.len() == 1 || crate::relay::session_tokens::enabled()
                    })
            }
            SessionKind::Droid | SessionKind::Devin | SessionKind::CursorCli => {
                lock_held::can_reply(&self.config, &*self.table, target)
            }
            // A Pi or Oh My Pi session's tools run under the process holding
            // its binding, which names the caller on the socket
            // (`pi_caller`), so while that binding is live it can answer.
            // Offered only where the caller rule names the session: its
            // holder holds this one binding, across both flavors.
            SessionKind::Pi | SessionKind::Omp => {
                pi_caller::sole_binding(&self.config, &*self.table, target)
            }
            // OpenClaw's tools never run under this core's socket: its
            // answer is read back from the Gateway (`final_answer`).
            SessionKind::OpenClaw | SessionKind::Hermes => false,
        }
    }

    /// One delivery to a Grok session through the single route that claims
    /// it. A session both routes claim is refused before either is asked.
    pub(super) fn inject_grok(
        &self,
        target: &Target,
        delivery_id: &str,
        message_id: &str,
        text: &str,
        pinned: Option<&str>,
    ) -> InjectOutcome {
        match grok_route(&self.config, &self.table, self.managed.as_deref(), target) {
            GrokRoute::Managed(binding) => match &self.managed {
                Some(manager) => {
                    self.deliver_managed(manager, target, binding, delivery_id, message_id, text)
                }
                None => InjectOutcome::Refused(
                    "No verified probe-managed route for this session.".into(),
                ),
            },
            GrokRoute::Existing(binding) => {
                // An agent is pinned to the binding it registered against,
                // or to one that binding replaced after its leader was
                // proven gone under the same workspace, owner and uid.
                let accepted = match pinned {
                    Some(pinned) => self.existing_pin_accepts(&binding, pinned),
                    None => Ok(false),
                };
                match accepted {
                    Ok(true) => {
                        if let Some(reason) = crate::relay::grok::paseo_delivery_block(
                            &self.config.grok,
                            &*self.table,
                            self.config.uid,
                            &target.id,
                            &binding.socket_path,
                        ) {
                            return InjectOutcome::Refused(reason);
                        }
                        self.deliver_existing_grok(target, delivery_id, message_id, text, pinned)
                    }
                    Ok(false) => InjectOutcome::Refused(
                        "This agent's Grok binding changed; turn this agent off, then add the session again.".into(),
                    ),
                    Err(()) => {
                        InjectOutcome::Retry("A Grok binding store is unavailable.".into())
                    }
                }
            }
            GrokRoute::Ambiguous => InjectOutcome::Refused(
                "Both Grok routes claim this session; neither binding is used.".into(),
            ),
            GrokRoute::Unavailable => {
                InjectOutcome::Retry("A Grok binding store is unavailable.".into())
            }
            // With the already-open route off, main's managed refusal.
            GrokRoute::None
                if target.kind == SessionKind::Grok && self.config.existing_grok.is_none() =>
            {
                InjectOutcome::Refused("No verified probe-managed route for this session.".into())
            }
            // Grok replaces its own leader on update; a pinned session it
            // still runs is rebound to the new leader and delivered, or waits
            // while the new leader comes up.
            GrokRoute::None if target.kind == SessionKind::GrokOpen && pinned.is_some() => {
                // Waiting is right only while a rebind can still happen: Grok
                // lists the session in the directory the binding was made in.
                let still_open = || {
                    self.stored_grok_directory(target)
                        .is_some_and(|cwd| self.grok_session_open(&target.id, Some(&cwd)))
                };
                match self.rebind_open_grok(target) {
                    Ok(Some(_)) => {
                        self.deliver_existing_grok(target, delivery_id, message_id, text, pinned)
                    }
                    Ok(None) if still_open() => InjectOutcome::Waiting(
                        "Grok's leader was replaced; waiting to rebind this session.".into(),
                    ),
                    Ok(None) => {
                        InjectOutcome::Refused("No verified Grok route for this session.".into())
                    }
                    Err(message) if still_open() => InjectOutcome::Waiting(message),
                    Err(message) => InjectOutcome::Refused(message),
                }
            }
            GrokRoute::None => {
                InjectOutcome::Refused("No verified Grok route for this session.".into())
            }
        }
    }

    /// One Agent Relay message into an already-open Grok session through the
    /// proved ACP adapter. The binding is proved again from the registry, so
    /// a missing or stale one never reaches the transport.
    fn deliver_existing_grok(
        &self,
        target: &Target,
        delivery_id: &str,
        message_id: &str,
        text: &str,
        pinned: Option<&str>,
    ) -> InjectOutcome {
        use crate::relay::existing_session::{grok, Outcome};
        let Some(paths) = &self.config.existing_grok else {
            return InjectOutcome::Refused("No verified Grok route for this session.".into());
        };
        let Ok(registry) = enablement::Registry::open(&paths.bindings) else {
            return InjectOutcome::Retry(
                "The registered Grok binding store is unavailable.".into(),
            );
        };
        let authority = Arc::new(ExistingLeaderAuthority::new(self.table.clone()));
        let outcome = enablement::deliver(
            &registry,
            &paths.journal,
            authority.clone(),
            Arc::new(grok::SystemAcpTransport::new(authority)),
            &target.id,
            delivery_id,
            message_id,
            text,
            Duration::from_secs(30),
            pinned,
        );
        match outcome {
            Outcome::Delivered { .. } => InjectOutcome::Delivered,
            Outcome::Retry(_) => {
                InjectOutcome::Retry("The registered Grok endpoint is unavailable.".into())
            }
            Outcome::Waiting(_) => {
                InjectOutcome::Waiting("The registered Grok session is not ready.".into())
            }
            Outcome::InDoubt(_) => InjectOutcome::InDoubt(
                "Grok may have accepted this message; operator reconciliation is required.".into(),
            ),
            Outcome::Refused(_) => {
                InjectOutcome::Refused("The registered Grok binding was refused.".into())
            }
        }
    }

    fn deliver_managed(
        &self,
        manager: &ManagedSessions,
        target: &Target,
        binding: ManagedBinding,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        match binding {
            ManagedBinding::OpenCode(binding) => {
                let Some(injector) = &self.opencode else {
                    return InjectOutcome::Refused(
                        "The managed OpenCode route is unavailable.".into(),
                    );
                };
                let key = format!("{}\0{message_id}", target.key());
                let cancelled = Arc::new(AtomicBool::new(false));
                self.managed_cancellations
                    .lock()
                    .unwrap()
                    .insert(key.clone(), cancelled.clone());
                let request = opencode_existing::Request {
                    binding: &binding,
                    relay_workspace_id: &binding.relay_workspace_id,
                    delivery_id,
                    message_id,
                    text,
                    timeout: Duration::from_secs(120),
                    cancelled: &cancelled,
                };
                let outcome = injector.inject(&request);
                self.managed_cancellations.lock().unwrap().remove(&key);
                match outcome {
                    opencode_existing::Outcome::Completed { .. } => InjectOutcome::Delivered,
                    opencode_existing::Outcome::Waiting(_) => {
                        InjectOutcome::Waiting("The managed OpenCode session is not ready.".into())
                    }
                    opencode_existing::Outcome::InDoubt(_) => InjectOutcome::InDoubt(
                        "OpenCode may have accepted this message; operator reconciliation is required."
                            .into(),
                    ),
                    opencode_existing::Outcome::Refused(_) => {
                        InjectOutcome::Refused("The managed OpenCode binding was refused.".into())
                    }
                }
            }
            ManagedBinding::Grok(binding) => {
                use crate::relay::existing_session::{self, grok, Provider};
                let authority = Arc::new(grok::SystemAuthority::new(self.table.clone()));
                let adapter = Arc::new(grok::GrokAdapter::new(
                    binding.workspace_id.clone(),
                    binding.owner_id.clone(),
                    binding.owner_uid,
                    authority.clone(),
                    Arc::new(grok::SystemAcpTransport::new(authority)),
                ));
                let journal = match existing_session::Journal::new(manager.journal("grok")) {
                    Ok(journal) => journal,
                    // Nothing has been sent yet.
                    Err(_) => {
                        return InjectOutcome::Retry(
                            "The managed Grok delivery journal is unavailable.".into(),
                        )
                    }
                };
                let Some(coordinator) = existing_session::Coordinator::new(
                    existing_session::Gate::enabled([Provider::Grok]),
                    journal,
                    vec![adapter],
                ) else {
                    return InjectOutcome::Refused("The managed Grok route is unavailable.".into());
                };
                let request = existing_session::Request {
                    binding: &binding,
                    delivery_id,
                    message_id,
                    text,
                    timeout: Duration::from_secs(30),
                };
                match coordinator.inject(&request) {
                    existing_session::Outcome::Delivered { .. } => InjectOutcome::Delivered,
                    existing_session::Outcome::Retry(_) => {
                        InjectOutcome::Retry("The managed Grok endpoint is unavailable.".into())
                    }
                    existing_session::Outcome::Waiting(_) => {
                        InjectOutcome::Waiting("The managed Grok session is not ready.".into())
                    }
                    existing_session::Outcome::InDoubt(_) => InjectOutcome::InDoubt(
                        "Grok may have accepted this message; operator reconciliation is required."
                            .into(),
                    ),
                    existing_session::Outcome::Refused(_) => {
                        InjectOutcome::Refused("The managed Grok binding was refused.".into())
                    }
                }
            }
        }
    }
}

enum FleetCodexResolutionRouter {
    NotManaged,
    Bound(Arc<CodexRouter>),
    Unavailable(String),
    Refused(String),
}

impl LocalInjector {
    /// One relay message into an open Muse session through a probe-owned
    /// courier. The session is proved live in Muse's own registry and its
    /// workspace is read from the kernel; the courier launches there and the
    /// The binding for an open OpenCode agent's session: the one live
    /// process whose plugin holds it, proven and read back over its socket.
    fn opencode_open_binding(
        &self,
        registration: &crate::relay::store::Registration,
    ) -> Result<opencode_existing::Binding, InjectOutcome> {
        if !self.config.opencode_open {
            return Err(InjectOutcome::Refused(
                "The OpenCode plugin route is turned off.".into(),
            ));
        }
        let (process, session) = crate::relay::opencode::holder(
            &self.config.opencode,
            &*self.table,
            self.config.uid,
            &registration.target.id,
        )
        .map_err(|miss| match miss {
            crate::relay::opencode::Miss::NotOpen => InjectOutcome::Waiting(
                "This OpenCode session is not open with the Agent Relay plugin right now; it will be delivered when it is."
                    .into(),
            ),
            crate::relay::opencode::Miss::Ambiguous => InjectOutcome::Waiting(
                "This OpenCode session is open in more than one OpenCode window; close all but one."
                    .into(),
            ),
        })?;
        crate::relay::opencode::binding(
            &*self.table,
            &opencode_existing::SystemHttp,
            &process,
            &session,
            &registration.agent_id,
            &registration.name,
        )
        .map_err(|_| InjectOutcome::Retry("This OpenCode session could not be verified.".into()))
    }

    /// One relayed message into an open Muse session. A TUI is reached by a
    /// probe-owned courier, and the receipt is `inbox_item_drained` in the
    /// target log. A Paseo `muse serve` session is not in Muse's registry, so
    /// that courier's `send_session_message` cannot find it. That host is
    /// reached through Paseo's daemon `send_agent_prompt`, and the receipt
    /// is the serve log's `turn_queue_submit`. Dedupe and never-resend come
    /// from the shared journal.
    pub(super) fn inject_muse_open(
        &self,
        registration: &crate::relay::store::Registration,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        let target_id = &registration.target.id;
        let Some(journal) = &self.config.existing_muse_journal else {
            return InjectOutcome::Refused("The Muse courier route is turned off.".into());
        };
        // Prove the session is still one this user has open — a TUI in
        // Muse's registry, or the `muse serve` Paseo is driving — and read
        // its exact workspace from the kernel. The store is the one that
        // holds the session log: the probe's for a TUI, the serve process's
        // own when Paseo started it somewhere else.
        let Some(open) = crate::relay::muse::open_session(
            &self.config.muse,
            &*self.table,
            self.config.uid,
            target_id,
        ) else {
            return InjectOutcome::Waiting(
                "This Muse session is not open right now; it will be delivered when it is.".into(),
            );
        };
        // Remember the store before the workspace check. The answer is read
        // from it after this process exits, including when delivery retries
        // because the kernel working directory could not be read.
        crate::relay::muse::remember_store(journal, target_id, &open.store);
        let Some(workspace_root) = crate::relay::muse::session_cwd(&*self.table, open.session.pid)
        else {
            return InjectOutcome::Retry("This Muse session's workspace is unavailable.".into());
        };
        let target = muse_open::Target {
            session_id: target_id.clone(),
            workspace_root,
            // Stable, non-empty identity for the delivery journal; the route's
            // real authority is the live-registry and kernel-workspace proof.
            workspace_id: registration.agent_id.clone(),
            owner_id: registration.name.clone(),
            owner_uid: self.config.uid,
        };
        // Muse answers a relayed message only as a request its person passed
        // on; see `muse::framed`.
        let text = crate::relay::muse::framed(text);
        // A Paseo serve session is addressed by `PASEO_AGENT_ID` on the
        // daemon that owns its MSP connection. A TUI still gets one courier
        // pointed at the target's store: a shared courier would look for its
        // registry and the receipt in the probe's store and miss a session
        // Paseo keeps elsewhere.
        let hosted = open.paseo_agent.is_some();
        let (courier, receipts): (Arc<dyn muse_open::Courier>, Arc<dyn muse_open::Receipts>) =
            if let Some(agent_id) = open.paseo_agent.clone() {
                // `PASEO_LISTEN` on the serve process, or on its daemon
                // parent, overrides `daemon.listen`. The URL stays on loopback.
                let endpoint = paseo_muse::agents_endpoint(
                    crate::relay::paseo::home_of(&*self.table, open.session.pid).as_deref(),
                    paseo_muse::listen_of(&*self.table, open.session.pid).as_deref(),
                );
                let (courier, receipts) =
                    paseo_muse::PaseoCourier::system(agent_id, endpoint, open.store.clone());
                (Arc::new(courier), Arc::new(receipts))
            } else {
                (
                    Arc::new(muse_open::SystemCourier::for_open_session(
                        open.store.clone(),
                    )),
                    Arc::new(muse_open::SystemReceipts::new(&open.store)),
                )
            };
        match muse_open::deliver(
            journal,
            courier,
            receipts,
            &target,
            delivery_id,
            message_id,
            &text,
            muse_open::DELIVERY_TIMEOUT,
        ) {
            crate::relay::existing_session::Outcome::Delivered { .. } => InjectOutcome::Delivered,
            crate::relay::existing_session::Outcome::Retry(_) if hosted => {
                InjectOutcome::Retry("Paseo could not take this message.".into())
            }
            crate::relay::existing_session::Outcome::Retry(_) => {
                InjectOutcome::Retry("The Muse courier is unavailable.".into())
            }
            // Only a running turn makes the Paseo route wait. Nothing was
            // handed over, so this is `Waiting`, not `WaitingForTurn`.
            crate::relay::existing_session::Outcome::Waiting(_) if hosted => {
                InjectOutcome::Waiting(paseo_muse::WAITING_FOR_TURN.into())
            }
            crate::relay::existing_session::Outcome::Waiting(_) => {
                InjectOutcome::Waiting("The Muse courier is not ready.".into())
            }
            crate::relay::existing_session::Outcome::InDoubt(_) if hosted => {
                InjectOutcome::InDoubt(
                    "Paseo may have received this message; operator reconciliation is required."
                        .into(),
                )
            }
            crate::relay::existing_session::Outcome::InDoubt(_) => InjectOutcome::InDoubt(
                "Muse may have received this message; operator reconciliation is required.".into(),
            ),
            crate::relay::existing_session::Outcome::Refused(
                crate::relay::existing_session::Failure::AuthenticationUnavailable,
            ) if hosted => InjectOutcome::Refused(paseo_muse::PASSWORD_REFUSAL.into()),
            crate::relay::existing_session::Outcome::Refused(_) if hosted => {
                InjectOutcome::Refused("The Paseo delivery was refused.".into())
            }
            crate::relay::existing_session::Outcome::Refused(_) => {
                InjectOutcome::Refused("The Muse courier binding was refused.".into())
            }
        }
    }
}

impl Injector for LocalInjector {
    fn codex_mobile_control(
        &self,
        registration: &crate::relay::store::Registration,
        message: &str,
    ) -> Option<Box<dyn crate::relay::codex_mobile::provider::Control>> {
        if registration.target.kind != SessionKind::Codex {
            return None;
        }
        match self.codex_home_route(&registration.target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => {
                self.codex
                    .mobile_control(&self.config.codex, &registration.target.id, message)
            }
            CodexRoute::Home(router, config) => {
                router.mobile_control(&config, &registration.target.id, message)
            }
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => None,
        }
    }
    fn native_continuation(&self, registration: &crate::relay::store::Registration) -> bool {
        self.can_continue_native(registration)
    }

    fn native_continuation_reserved(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
    ) -> bool {
        self.has_native_continuation_choice(registration, route)
    }

    fn inject_native(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        self.deliver_native_continuation(registration, route, text, admit)
    }
    fn native_turn_receipts(&self, registration: &crate::relay::store::Registration) -> bool {
        registration.target.kind == SessionKind::Codex
            && crate::relay::native_continuation::eligible(registration)
    }

    fn inject_native_with_receipt(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        accepted: &(dyn Fn(crate::relay::codex::TurnReceipt) + Send + Sync),
    ) -> InjectOutcome {
        if route.native && self.native_turn_receipts(registration) {
            let router = match self.codex_home_route(&registration.target) {
                CodexRoute::Default | CodexRoute::Fleet(_) => self.codex.clone(),
                CodexRoute::Home(router, _) => router,
                CodexRoute::Unavailable(reason) => return InjectOutcome::Waiting(reason),
                CodexRoute::Refused(reason) => return InjectOutcome::Refused(reason),
            };
            if let Some(deadline) = route.voice_fast_until {
                return router.inject_native_existing_fast_guarded_until_with_receipt(
                    &registration.target.id,
                    route.message_id,
                    text,
                    admit,
                    deadline,
                    accepted,
                );
            }
            return router.inject_native_existing_guarded_with_receipt(
                &registration.target.id,
                route.message_id,
                text,
                admit,
                accepted,
            );
        }
        self.inject_native(registration, route, text, admit)
    }

    fn consumed_input(&self, target: &Target, message_id: &str, text: &str) -> Option<String> {
        self.consumed_input_in_store(target, message_id, text, None)
    }

    fn input_store(
        &self,
        target: &Target,
        message_id: &str,
    ) -> Option<crate::relay::inject::InputStore> {
        if target.kind != SessionKind::Codex {
            return None;
        }
        let key = (target.key(), message_id.into());
        let original = self
            .input_stores
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|(original, _)| *original == key)
            .map(|(_, store)| store.clone());
        if original.is_some() {
            return original;
        }
        if self
            .fleet_codex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&target.key())
        {
            return Some(crate::relay::inject::InputStore::Unavailable);
        }
        // Direct desktop/native routes use the default router, or the router
        // of the shared Codex home the thread is proven in.
        let router = match self.codex_home_route(target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => self.codex.clone(),
            CodexRoute::Home(router, _) => router,
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => {
                return Some(crate::relay::inject::InputStore::Unavailable)
            }
        };
        Some(
            router
                .input_store()
                .unwrap_or(crate::relay::inject::InputStore::Unavailable),
        )
    }

    fn prepare_input_store(
        &self,
        target: &Target,
        message_id: &str,
    ) -> Option<crate::relay::inject::InputStore> {
        use crate::relay::inject::InputStore;
        if target.kind != SessionKind::Codex {
            return None;
        }
        let router = match self.codex_route(target) {
            CodexRoute::Fleet(router) | CodexRoute::Home(router, _) => router,
            CodexRoute::Default => self.codex.clone(),
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => {
                return Some(InputStore::Unavailable)
            }
        };
        Some(self.pin_codex_input_router(target, message_id, &router))
    }

    fn abandon_input_store_preparation(
        &self,
        target: &Target,
        message_id: &str,
        not_submitted: bool,
    ) {
        let key = (target.key(), message_id.into());
        let pinned = self
            .input_route_pins
            .lock()
            .expect("route pin lock holder panicked")
            .remove(&key);
        if pinned && not_submitted {
            self.input_stores
                .lock()
                .expect("input store lock holder panicked")
                .retain(|(original, _)| *original != key);
        }
    }

    fn input_store_persisted(&self, target: &Target, message_id: &str) {
        let key = (target.key(), message_id.into());
        self.input_route_pins
            .lock()
            .expect("route pin lock holder panicked")
            .remove(&key);
        self.input_stores
            .lock()
            .expect("input store lock holder panicked")
            .retain(|(original, _)| *original != key);
    }

    fn progress_input_handoff(
        &self,
        target: &Target,
        message_id: &str,
        text: &str,
        store: Option<&crate::relay::inject::InputStore>,
        resume_untaken_offer: bool,
    ) -> Option<InjectOutcome> {
        if target.kind != SessionKind::Codex {
            return None;
        }
        let router = self.original_input_router(store)?;
        Some(router.continue_input_handoff(
            &target.id,
            message_id,
            text,
            &|| self.terminal_pointer(target, message_id, text, false),
            resume_untaken_offer,
        ))
    }

    fn consumed_input_in_store(
        &self,
        target: &Target,
        message_id: &str,
        text: &str,
        store: Option<&crate::relay::inject::InputStore>,
    ) -> Option<String> {
        if target.kind != SessionKind::Codex {
            return None;
        }
        let config = match store {
            Some(crate::relay::inject::InputStore::Codex { home, sqlite_home })
                if self.input_store_allowed(home, sqlite_home) =>
            {
                CodexConfig {
                    home: home.clone(),
                    sqlite_home: sqlite_home.clone(),
                    executable: None,
                    ipc_socket: home.join("ipc/ipc.sock"),
                }
            }
            Some(_) => return None,
            None => self.codex_config_for(target)?,
        };
        rollout::consumed_input(&config, &target.id, message_id, text)
    }

    fn inject(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.deliver_via_messaging(
            target,
            crate::relay::harness::messaging::MessagePayload::new(message_id, text),
        )
    }

    fn inject_routed(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
        text: &str,
    ) -> InjectOutcome {
        self.deliver_via_messaging(
            &registration.target,
            crate::relay::harness::messaging::MessagePayload::new(route.message_id, text)
                .with_route(registration.clone(), route),
        )
    }

    fn inject_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.connect_inject(target, message_id, text)
    }

    fn waiting_codex_turn(
        &self,
        registration: &crate::relay::store::Registration,
        message_id: &str,
        text: &str,
    ) -> Option<InjectOutcome> {
        let spawned = registration
            .spawn
            .as_ref()
            .is_some_and(|s| s.harness == "codex" && s.taken_over_at.is_none());
        if registration.target.kind != SessionKind::Codex {
            return None;
        }
        Some(match self.codex_home_route(&registration.target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => {
                self.codex
                    .wait_for_turn(&registration.target.id, message_id, text, spawned)
            }
            // Another home's thread takes the queue route alone: no stalled
            // turn is steered or interrupted there.
            CodexRoute::Home(router, _) => {
                router.wait_for_turn_with(&registration.target.id, message_id, text, spawned, false)
            }
            CodexRoute::Unavailable(reason) => InjectOutcome::Waiting(reason),
            CodexRoute::Refused(reason) => InjectOutcome::Refused(reason),
        })
    }

    fn waiting_codex_turn_checked(
        &self,
        registration: &crate::relay::store::Registration,
        message_id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        let spawned = registration
            .spawn
            .as_ref()
            .is_some_and(|s| s.harness == "codex" && s.taken_over_at.is_none());
        if registration.target.kind != SessionKind::Codex {
            return None;
        }
        Some(match self.codex_home_route(&registration.target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => self.codex.wait_for_turn_checked(
                &registration.target.id,
                message_id,
                text,
                spawned,
                Some(admit),
            ),
            // As `waiting_codex_turn`: nothing is submitted, so there is
            // nothing to admit.
            CodexRoute::Home(router, _) => {
                router.wait_for_turn_with(&registration.target.id, message_id, text, spawned, false)
            }
            CodexRoute::Unavailable(reason) => InjectOutcome::Waiting(reason),
            CodexRoute::Refused(reason) => InjectOutcome::Refused(reason),
        })
    }

    fn forget_codex_wait(&self, target: &Target, message_id: &str) {
        if target.kind == SessionKind::Codex {
            if let Some(router) = self.cleanup_router(target) {
                router.forget_waiting(&target.id, message_id);
            }
        }
    }

    fn codex_inbox_stall(
        &self,
        target: &Target,
    ) -> Option<crate::relay::claude::inbox::InboxStall> {
        (target.kind == SessionKind::Codex)
            .then(|| self.codex_stall(target))
            .flatten()
    }

    fn observe_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.connect_observe(target, message_id, text)
    }

    fn cancel_connect(&self, target: &Target, message_id: &str) {
        self.connect_cancel(target, message_id);
    }

    fn observe_local_notice(
        &self,
        registration: &crate::relay::store::Registration,
        message_id: &str,
    ) -> crate::relay::local_notices::NoticeObservation {
        self.observe_notice(registration, message_id)
    }

    fn inject_registered(
        &self,
        registration: &crate::relay::store::Registration,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        self.deliver_via_messaging(
            &registration.target,
            crate::relay::harness::messaging::MessagePayload::new(message_id, text)
                .with_registration(registration.clone(), delivery_id),
        )
    }
    fn note_pending(&self, target: &Target, from: &str, all: &[String], ids: Option<&[String]>) {
        if target.kind == SessionKind::Codex {
            if let Some(router) = self.bookkeeping_router(target) {
                router.note_pending(&target.id, from, all, ids);
            }
        }
    }

    fn cancel(&self, target: &Target, message_id: &str) {
        if target.kind == SessionKind::Codex {
            if let Some(router) = self.cleanup_router(target) {
                router.cancel(&target.id, message_id);
            }
        } else if matches!(
            target.kind,
            SessionKind::OpenCode | SessionKind::OpenCodeOpen
        ) {
            let key = format!("{}\0{message_id}", target.key());
            if let Some(cancelled) = self.managed_cancellations.lock().unwrap().get(&key) {
                cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    fn relay_socket(&self, target: &Target) -> Option<(PathBuf, bool)> {
        let socket = self.serving.get()?;
        (self.can_reply(target)).then(|| (socket, self.needs_probe_client(target)))
    }

    fn codex_recorded(&self, target: &Target, message_ref: &str) -> bool {
        target.kind == SessionKind::Codex
            && self
                .codex_config_for(target)
                .is_some_and(|config| codex::rollout::recorded(&config, &target.id, message_ref))
    }

    fn relay_started_turn(&self, target: &Target, turn: &str) -> bool {
        target.kind == SessionKind::Codex
            && self
                .codex_config_for(target)
                .is_some_and(|config| codex::rollout::started_by_relay(&config, &target.id, turn))
    }

    fn host_note(&self, target: &Target) -> Option<String> {
        self.claude_host_note(target)
    }

    fn native_pointer(&self, target: &Target, message_id: &str, text: &str) -> Option<String> {
        self.claude_native_pointer(target, message_id, text)
    }

    fn held_for_approval(&self, target: &Target) -> Option<String> {
        self.claude_held(target)
    }

    fn inbox_transcript_tail(&self, target: &Target, max: u64) -> Option<claude::inbox::Tail> {
        self.claude_inbox_tail(target, max)
    }

    fn final_answer(&self, target: &Target, message_ref: &str) -> Option<String> {
        match target.kind {
            SessionKind::Copilot => {
                crate::relay::copilot::final_answer(&self.config.copilot, &target.id, message_ref)
            }
            SessionKind::Aside => {
                crate::relay::aside::final_answer(&self.config.aside, &target.id, message_ref)
            }
            SessionKind::Antigravity => crate::relay::antigravity::final_answer(
                &self.config.antigravity,
                &target.id,
                message_ref,
            ),
            SessionKind::OpenClaw | SessionKind::Hermes => self.gateway_answer(target, message_ref),
            SessionKind::Codex if is_uuid(&target.id) => {
                codex::final_answer(&self.codex_config_for(target)?, &target.id, message_ref)
            }
            SessionKind::ClaudeTerminal => {
                claude::final_answer(&self.config.claude, &*self.table, &target.id, message_ref)
            }
            // Muse answers the courier that delivered the message; its reply,
            // or its final text, is read from its session log. A Paseo serve
            // keeps that log in its own store. Remember the store while the
            // process is open. After it exits, a remembered log is the only
            // one read, including when its turn has not ended yet.
            SessionKind::MuseOpen if self.config.muse_open => {
                let open = crate::relay::muse::open_session(
                    &self.config.muse,
                    &*self.table,
                    self.config.uid,
                    &target.id,
                );
                if let (Some(journal), Some(open)) = (&self.config.existing_muse_journal, &open) {
                    crate::relay::muse::remember_store(journal, &target.id, &open.store);
                }
                let store = match open {
                    Some(open) => open.store,
                    None => self
                        .config
                        .existing_muse_journal
                        .as_deref()
                        .and_then(|journal| {
                            crate::relay::muse::remembered_store(journal, &target.id)
                        })
                        .filter(|store| {
                            crate::relay::muse::session_log(store, &target.id).is_some()
                        })
                        .unwrap_or_else(|| self.config.muse.clone()),
                };
                crate::relay::muse::final_answer(&store, &target.id, message_ref)
            }
            _ => None,
        }
    }

    fn final_answer_registered(
        &self,
        registration: &crate::relay::store::Registration,
        message_ref: &str,
    ) -> Option<String> {
        if let Some(extension) = self.config.extension(registration.target.kind) {
            return crate::relay::pi::final_answer(
                extension,
                self.config.uid,
                registration,
                message_ref,
            );
        }
        if registration.target.kind == SessionKind::OpenCodeOpen {
            let pinned = registration.route_binding.as_deref()?;
            if !crate::relay::opencode::is_route_reference(pinned, &registration.target.id) {
                return None;
            }
            let binding = self.opencode_open_binding(registration).ok()?;
            let journal = self.config.opencode_open_journal.as_ref()?;
            return opencode_existing::OpenCodeInjector::system(self.table.clone(), journal)
                .ok()?
                .final_answer(&binding, message_ref);
        }
        if registration.target.kind != SessionKind::OpenCode {
            return self.final_answer(&registration.target, message_ref);
        }
        let ManagedBinding::OpenCode(binding) =
            self.managed.as_ref()?.binding(&registration.target)?
        else {
            return None;
        };
        self.opencode.as_ref()?.final_answer(&binding, message_ref)
    }

    fn opencode_questions(
        &self,
        registration: &crate::relay::store::Registration,
    ) -> Option<Vec<serde_json::Value>> {
        if registration.target.kind != SessionKind::OpenCode {
            return None;
        }
        let ManagedBinding::OpenCode(binding) =
            self.managed.as_ref()?.binding(&registration.target)?
        else {
            return None;
        };
        self.opencode.as_ref()?.pending_questions(&binding).ok()
    }

    fn opencode_reply(
        &self,
        registration: &crate::relay::store::Registration,
        request_id: &str,
        answers: &serde_json::Value,
        proceed: &(dyn Fn() -> bool + Send + Sync),
    ) -> opencode_existing::ReplyOutcome {
        let binding = (registration.target.kind == SessionKind::OpenCode)
            .then(|| self.managed.as_ref()?.binding(&registration.target))
            .flatten();
        let (Some(ManagedBinding::OpenCode(binding)), Some(injector)) =
            (binding, self.opencode.as_ref())
        else {
            return opencode_existing::ReplyOutcome::Unavailable;
        };
        injector.reply_question(&binding, request_id, answers, proceed)
    }
}

mod connect_codex;
mod gateways;
mod grok_caller;
mod held_sessions;
mod lock_held;
mod nearest;
mod notice_observe;
#[cfg(test)]
pub(crate) use notice_observe::observe_codex_notice;
mod opencode_reply;
mod pi_caller;
mod plugins;
pub use plugins::{
    discovery_plugins, is_development, local_config, plugins, plugins_for, plugins_with, plugins_with_options,
    ClientProfile,
};

// Codex runtime admission uses portable process and file fixtures. Keep it
// outside the Unix-only provider tests so Windows exercises this path too.
#[cfg(test)]
#[path = "local/tests/runtime_registration.rs"]
mod runtime_registration;

// The fixtures are Unix sockets, shell scripts, file modes and `/tmp`, for
// the Grok, Muse and OpenCode routes Windows does not have.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    mod aside;
    mod automatic_admission;
    mod codex_homes;
    mod pi_caller;
    mod retired_threads;

    mod spawned_delivery;
    use super::*;
    use crate::relay::codex::app_server::TurnError;
    use crate::relay::codex::router::{CodexRoutes, QueueError};
    use crate::relay::opencode_existing::{Clock, HttpResponse, HttpTransport};
    use crate::relay::process::{FakeProcess, FakeProcesses, StartClock};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    const UID: u32 = 501;
    const CLAUDE: &str = "727cce8d-8074-4ea3-94a0-dea144bf8747";
    const THREAD: &str = "019a0000-0000-7000-8000-000000000001";
    const OTHER_THREAD: &str = "019a0000-0000-7000-8000-000000000002";

    #[derive(Default)]
    struct UnusedCodexRoutes;

    impl CodexRoutes for UnusedCodexRoutes {
        fn recorded(&self, _: &str, _: &str) -> bool {
            false
        }
        fn queue_waiting(&self, _: &str, _: &str) -> Option<bool> {
            None
        }
        fn relay_waiting(&self, _: &str) -> Option<bool> {
            None
        }
        fn idle(&self, _: &str) -> bool {
            true
        }
        fn app_server(&self, _: &str, _: &str, _: &str) -> Result<bool, TurnError> {
            Ok(false)
        }
        fn window(&self, _: &str, _: &str, _: &str) -> Result<bool, TurnError> {
            Ok(false)
        }
        fn terminal_live(&self, _: &str) -> bool {
            false
        }
        fn queue_send(&self, _: &str, _: &str) -> Result<(), QueueError> {
            Ok(())
        }
        fn cleanup(&self, _: &str, _: &str) {}
    }

    #[derive(Default)]
    struct ObservingCodexRoutes {
        recorded: AtomicBool,
        terminal_live: bool,
        queue_texts: Mutex<Vec<String>>,
    }

    impl CodexRoutes for ObservingCodexRoutes {
        fn recorded(&self, _: &str, _: &str) -> bool {
            self.recorded.load(Ordering::SeqCst)
        }
        fn queue_waiting(&self, _: &str, _: &str) -> Option<bool> {
            Some(false)
        }
        fn relay_waiting(&self, _: &str) -> Option<bool> {
            Some(false)
        }
        fn idle(&self, _: &str) -> bool {
            true
        }
        fn app_server(&self, _: &str, _: &str, _: &str) -> Result<bool, TurnError> {
            Ok(false)
        }
        fn window(&self, _: &str, _: &str, _: &str) -> Result<bool, TurnError> {
            Ok(false)
        }
        fn terminal_live(&self, _: &str) -> bool {
            self.terminal_live
        }
        fn queue_send(&self, _: &str, text: &str) -> Result<(), QueueError> {
            self.queue_texts.lock().unwrap().push(text.to_string());
            Ok(())
        }
        fn cleanup(&self, _: &str, _: &str) {}
    }

    struct FixedManagedRuntime(ManagedBinding);

    impl crate::relay::managed_sessions::ManagedRuntime for FixedManagedRuntime {
        fn launch(&self, _: &ManagedLaunch, _: &Path) -> Result<ManagedBinding, ()> {
            Ok(self.0.clone())
        }

        fn verify(&self, binding: &ManagedBinding) -> bool {
            binding == &self.0
        }
    }

    #[derive(Default)]
    struct CompletingOpenCode {
        prompts: Mutex<Vec<(String, String)>>,
        calls: AtomicUsize,
    }

    impl HttpTransport for CompletingOpenCode {
        fn request(
            &self,
            method: &str,
            url: &str,
            _: &str,
            _: &Path,
            body: Option<&[u8]>,
            _: Duration,
        ) -> Option<HttpResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let response = if method == "GET" && url.ends_with("/session/ses_exact") {
                serde_json::json!({
                    "id": "ses_exact",
                    "projectID": "prj_exact",
                    "workspaceID": "wrk_exact",
                    "directory": "/work/project",
                    "time": {"created": 1, "updated": 2}
                })
            } else if method == "GET" && url.ends_with("/session/status") {
                serde_json::json!({})
            } else if method == "POST" && url.ends_with("/session/ses_exact/prompt_async") {
                let body: serde_json::Value = serde_json::from_slice(body?).ok()?;
                let id = body["messageID"].as_str()?.to_string();
                let text = body["parts"][0]["text"].as_str()?.to_string();
                self.prompts.lock().unwrap().push((id, text));
                return Some(HttpResponse {
                    status: 204,
                    body: Vec::new(),
                });
            } else if method == "GET" && url.contains("/message/msg_relay_") {
                let (id, text) = self.prompts.lock().unwrap().last()?.clone();
                serde_json::json!({
                    "info": {"id": id, "sessionID": "ses_exact", "role": "user"},
                    "parts": [{"type": "text", "text": text}]
                })
            } else if method == "GET" && url.ends_with("/session/ses_exact/message") {
                let prompts = self.prompts.lock().unwrap();
                let (id, text) = prompts.last()?;
                let assistant = format!("msg_assistant_{}", prompts.len());
                serde_json::json!([
                    {
                        "info": {"id": id, "sessionID": "ses_exact", "role": "user"},
                        "parts": [{"type": "text", "text": text}]
                    },
                    {
                        "info": {"id": assistant, "sessionID": "ses_exact", "role": "assistant", "parentID": id, "finish": "stop", "time": {"created": 1, "completed": 2}},
                        "parts": [
                            {"id": "prt_text", "sessionID": "ses_exact", "messageID": assistant, "type": "text", "text": "final answer"},
                            {"id": "prt_finish", "sessionID": "ses_exact", "messageID": assistant, "type": "step-finish", "reason": "stop"}
                        ]
                    }
                ])
            } else {
                return None;
            };
            Some(HttpResponse {
                status: 200,
                body: serde_json::to_vec(&response).unwrap(),
            })
        }
    }

    struct ImmediateClock(Mutex<Instant>);

    impl Clock for ImmediateClock {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }

        fn sleep(&self, duration: Duration) {
            *self.0.lock().unwrap() += duration;
        }
    }

    struct World {
        _temp: tempfile::TempDir,
        sessions: LocalSessions,
        table: Arc<FakeProcesses>,
    }

    fn codex_exe() -> PathBuf {
        PathBuf::from("/opt/codex/bin/codex")
    }

    fn process(parent: i32, start: u64) -> FakeProcess {
        FakeProcess {
            parent,
            uid: UID,
            start,
            executable: Some("/bin/zsh".into()),
            ..FakeProcess::default()
        }
    }

    fn seed_codex_thread_with_source(home: &Path, thread: &str, source: &str) {
        std::fs::create_dir_all(home).unwrap();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "create table threads (id text, title text, archived integer, source text)",
        )
        .unwrap();
        db.execute(
            "insert into threads values (?1, 'Codex thread', 0, ?2)",
            [thread, source],
        )
        .unwrap();
    }

    fn seed_codex_thread(home: &Path, thread: &str) {
        seed_codex_thread_with_source(home, thread, "cli");
    }

    #[test]
    fn ordinary_person_lookups_are_quiet_but_agent_refusals_remain_visible() {
        for kind in ["person", "agent"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "relay::local::tests::emit_plain_person_lookup",
                    "--nocapture",
                ])
                .env("RELAY_TEST_CALLER_LOG_KIND", kind)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{kind}: {stderr}");
            if kind == "person" {
                assert!(!stderr.contains("session attribution:"), "{stderr}");
            } else {
                assert!(stderr.contains("codex_walk_resume_unproven"), "{stderr}");
            }
        }
    }

    #[test]
    fn emit_plain_person_lookup() {
        let Ok(kind) = std::env::var("RELAY_TEST_CALLER_LOG_KIND") else {
            return;
        };
        let world = world();
        let executable = if kind == "agent" {
            codex_exe()
        } else {
            PathBuf::from("/bin/bash")
        };
        world.table.insert(
            500,
            FakeProcess {
                executable: Some(executable),
                ..process(1, 900)
            },
        );
        let found = world.sessions.caller(500);
        if kind == "person" {
            assert!(matches!(found, Err(CallerMiss::NotASession)));
        } else {
            assert!(matches!(found, Err(CallerMiss::Unattributed)));
        }
    }

    #[test]
    fn registry_work_requires_the_same_claude_process() {
        use crate::relay::session_status::SessionWorkState as State;
        let world = world();
        let path = world._temp.path().join(".claude/sessions/300.json");
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let target = Target::new(SessionKind::ClaudeTerminal, CLAUDE);
        let read = || {
            world
                .sessions
                .work_observations(std::slice::from_ref(&target))
        };
        for (status, expected) in [
            ("busy", State::Working),
            ("waiting_for_approval", State::WaitingForApproval),
            ("waiting", State::Unknown),
            ("idle", State::Idle),
        ] {
            record["status"] = status.into();
            std::fs::write(&path, record.to_string()).unwrap();
            assert_eq!(read()[&target].state, expected);
        }
        world.table.insert(300, process(1, 200));
        assert!(read().is_empty());
        record.as_object_mut().unwrap().remove("procStart");
        record["status"] = "busy".into();
        std::fs::write(&path, record.to_string()).unwrap();
        assert!(
            claude::registry(&world.sessions.config.claude, &*world.table)
                .sessions
                .iter()
                .any(|s| s.session_id == target.id)
        );
        assert!(read().is_empty());
        assert!(world.sessions.navigation(&target).pid.is_none());
    }

    /// A Claude Code session (pid 300, started at tick 100) with a shell
    /// (310) and a command (320) inside it.
    fn world() -> World {
        world_with_clock(StartClock::Ticks)
    }

    fn world_with_clock(clock: StartClock) -> World {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let registry = home.join(".claude/sessions");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            registry.join("300.json"),
            serde_json::json!({
                "sessionId": CLAUDE, "pid": 300, "procStart": "100", "peerProtocol": 1,
                "messagingSocketPath": home.join("peer.sock"), "cwd": "/Users/me/api", "name": "API work",
            })
            .to_string(),
        )
        .unwrap();
        let table = Arc::new(FakeProcesses {
            clock: Some(clock),
            ..FakeProcesses::default()
        });
        table.trust(codex_exe());
        table.insert(300, process(1, 100));
        table.insert(310, process(300, 110));
        table.insert(320, process(310, 120));
        let config = LocalConfig {
            pi: crate::relay::pi::PiConfig::from_env(&|_| None, home),
            omp: crate::relay::pi::PiConfig::omp_from_env(&|_| None, home),
            spawned_grok: None,
            codex: CodexConfig {
                home: home.join(".codex"),
                sqlite_home: home.join(".codex"),
                executable: None,
                ipc_socket: home.join("ipc.sock"),
            },
            codex_homes: Default::default(),
            claude: ClaudeConfig {
                home: home.join(".claude"),
                executable: None,
                app_sessions: None,
                dirs: Default::default(),
            },
            grok: GrokConfig {
                home: home.join(".grok"),
            },
            muse: MuseConfig {
                data_dir: home.join(".local").join("share").join("muse"),
            },
            muse_open: true,
            fleet: Fleet::new(home.join("relay")),
            uid: UID,
            auto_activate_excluded_dirs: vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")],
            existing_grok: None,
            existing_muse_journal: None,
            opencode: OpenCodeConfig::from_env(&|_| None, home),
            opencode_open: true,
            opencode_open_journal: None,
            devin: DevinConfig::from_env(&|_| None, home),
            cursor: CursorConfig::from_env(&|_| None, home),
            aside: crate::relay::aside::AsideConfig::from_env(&|_| None, home),
            copilot: crate::relay::copilot::CopilotConfig::from_env(&|_| None, home),
            antigravity: crate::relay::antigravity::AntigravityConfig::from_env(&|_| None, home),
            sources: Default::default(),
            openclaw: None,
            hermes: None,
            development_build: false,
            spawn_logs: None,
        };
        World {
            sessions: LocalSessions::new(config, table.clone()),
            table,
            _temp: temp,
        }
    }

    fn target_of(world: &World, pid: i32) -> Option<Target> {
        world
            .sessions
            .caller(pid)
            .ok()
            .map(|session| session.target)
    }

    #[test]
    fn native_consumption_original_fleet_store_survives_worker_exit_and_replacement() {
        use crate::relay::inject::InputStore;
        let world = world();
        let original = world._temp.path().join("original-worker");
        let replacement = world._temp.path().join("replacement-worker");
        let message = "fleet-message";
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nbody",
            crate::relay::delivery::policy::MessageRef::of(message)
        );
        let write = |home: &Path, session: &str, turn: &str| {
            let directory = home.join("sessions/2026/12/16");
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join(format!("rollout-2026-12-16T08-00-00-{THREAD}.jsonl")), format!("{}\n{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":session}}),
                serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":session,"turn_id":turn,
                    "item":{"type":"UserMessage","content":[{"type":"text","text":text}]}}}))).unwrap();
        };
        write(&original, THREAD, "original-turn");
        write(&replacement, THREAD, "replacement-turn");
        let original_config = CodexConfig {
            home: original.clone(),
            sqlite_home: world._temp.path().join("original-sqlite"),
            executable: None,
            ipc_socket: original.join("unused.sock"),
        };
        let route = CodexRouter::new(Arc::new(SystemCodexRoutes::new(
            original_config,
            Arc::new(UnreadProcesses),
            UID,
        )));
        let snapshot = route.input_store().unwrap();
        let target = Target::new(SessionKind::Codex, THREAD);
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            Arc::new(UnreadProcesses),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        injector.remember_input_store(&target, message, snapshot.clone());
        // Crossing the tracking limit must not evict an unfinished original.
        for n in 0..1_001 {
            injector.remember_input_store(&target, &format!("later-{n}"), snapshot.clone());
        }
        assert_eq!(injector.input_stores.lock().unwrap().len(), 1_000);
        assert_eq!(
            injector.input_store(&target, "later-1000"),
            Some(InputStore::Unavailable)
        );
        // A later route for the same message cannot replace the first store.
        injector.remember_input_store(
            &target,
            message,
            InputStore::Codex {
                home: replacement.clone(),
                sqlite_home: replacement.clone(),
            },
        );
        assert_eq!(
            injector.input_store(&target, message),
            Some(snapshot.clone())
        );
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        injector.input_store_persisted(&target, message);
        injector.remember_input_store(&target, "admitted-after-persistence", snapshot.clone());
        assert_eq!(
            injector.input_store(&target, "admitted-after-persistence"),
            Some(snapshot.clone())
        );
        assert_eq!(injector.input_stores.lock().unwrap().len(), 1_000);
        drop(injector);
        let restored: InputStore = serde_json::from_slice(&bytes).unwrap();
        // No process or broker lookup is permitted after restart/worker exit.
        let restarted = LocalInjector::new(
            world.sessions.config.clone(),
            Arc::new(UnreadProcesses),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert_eq!(
            restarted.input_store(&target, message),
            Some(InputStore::Unavailable)
        );
        assert_eq!(
            restarted
                .consumed_input_in_store(&target, message, &text, Some(&restored))
                .as_deref(),
            Some("original-turn")
        );
        write(
            &original,
            "11111111-2222-3333-4444-555555555556",
            "foreign-turn",
        );
        assert!(
            restarted
                .consumed_input_in_store(&target, message, &text, Some(&restored))
                .is_none(),
            "an invalid original must never fall back to the replacement worker"
        );
    }

    #[test]
    fn native_consumption_route_store_is_pinned_before_dispatch_and_replacement_is_rejected() {
        use crate::relay::inject::InputStore;
        let world = world();
        let config = |name: &str| {
            let home = world._temp.path().join(name);
            CodexConfig {
                home: home.clone(),
                sqlite_home: home.join("sqlite"),
                executable: None,
                ipc_socket: home.join("ipc.sock"),
            }
        };
        let original = CodexRouter::new(Arc::new(SystemCodexRoutes::new(
            config("original-worker"),
            Arc::new(UnreadProcesses),
            UID,
        )));
        let replacement = CodexRouter::new(Arc::new(SystemCodexRoutes::new(
            config("replacement-worker"),
            Arc::new(UnreadProcesses),
            UID,
        )));
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            Arc::new(UnreadProcesses),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        let target = Target::new(SessionKind::Codex, THREAD);
        let expected = original.input_store().unwrap();
        assert_eq!(
            injector.pin_codex_input_router(&target, "first", &original),
            expected
        );
        assert_eq!(
            injector.input_store(&target, "first"),
            Some(expected.clone())
        );
        assert!(injector.codex_input_router_matches(&target, "first", &original));
        assert!(!injector.codex_input_router_matches(&target, "first", &replacement));
        assert_eq!(
            injector.pin_codex_input_router(&target, "first", &replacement),
            expected
        );
        // This is pre-dispatch state: no provider/process call was permitted.
        let frozen: InputStore =
            serde_json::from_slice(&serde_json::to_vec(&expected).unwrap()).unwrap();
        assert!(matches!(frozen,InputStore::Codex {home,..} if home.ends_with("original-worker")));
        // Ordinary fallback is free of receipt-only route pins.
        injector.abandon_input_store_preparation(&target, "first", false);
        assert!(injector.codex_input_router_matches(&target, "first", &replacement));
    }

    #[test]
    fn native_consumption_changed_worker_before_handover_can_reprepare_and_deliver_once() {
        use crate::relay::inject::InputStore;
        struct Routes {
            store: InputStore,
            sends: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl crate::relay::codex::router::CodexRoutes for Routes {
            fn input_store(&self) -> Option<InputStore> {
                Some(self.store.clone())
            }
            fn recorded(&self, _: &str, _: &str) -> bool {
                false
            }
            fn queue_waiting(&self, _: &str, _: &str) -> Option<bool> {
                Some(false)
            }
            fn relay_waiting(&self, _: &str) -> Option<bool> {
                Some(false)
            }
            fn idle(&self, _: &str) -> bool {
                true
            }
            fn app_server(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<bool, crate::relay::codex::app_server::TurnError> {
                self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(true)
            }
            fn window(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<bool, crate::relay::codex::app_server::TurnError> {
                Ok(false)
            }
            fn terminal_live(&self, _: &str) -> bool {
                false
            }
            fn queue_send(
                &self,
                _: &str,
                _: &str,
            ) -> Result<(), crate::relay::codex::router::QueueError> {
                panic!("unexpected queue write")
            }
            fn cleanup(&self, _: &str, _: &str) {}
        }
        let world = world();
        let source = |name: &str| InputStore::Codex {
            home: world._temp.path().join(name),
            sqlite_home: world._temp.path().join(name).join("sqlite"),
        };
        let sends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let original = CodexRouter::new(Arc::new(Routes {
            store: source("original"),
            sends: sends.clone(),
        }));
        let replacement = CodexRouter::new(Arc::new(Routes {
            store: source("replacement"),
            sends: sends.clone(),
        }));
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            replacement,
            ServingPath::default(),
        );
        let target = Target::new(SessionKind::Codex, THREAD);
        let message = "changed-before-first-handover";
        assert_eq!(
            injector.pin_codex_input_router(&target, message, &original),
            source("original")
        );
        assert!(matches!(
            injector.inject(&target, message, "body"),
            InjectOutcome::Waiting(_)
        ));
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!injector
            .input_route_pins
            .lock()
            .unwrap()
            .contains(&(target.key(), message.into())));
        assert!(!injector
            .input_stores
            .lock()
            .unwrap()
            .iter()
            .any(|(key, _)| *key == (target.key(), message.into())));
        assert_eq!(
            injector.prepare_input_store(&target, message),
            Some(source("replacement"))
        );
        assert_eq!(
            injector.inject(&target, message, "body"),
            InjectOutcome::Delivered
        );
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn fleet_codex_binding_finds_the_kernel_proven_descendant_and_home() {
        let world = world();
        world.table.insert(500, process(1, 50));
        world.table.insert(510, process(500, 51));
        world.table.insert(
            520,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec![
                    "codex".into(),
                    "--dangerously-bypass-approvals-and-sandbox".into(),
                ],
                environment: [(
                    "CODEX_SQLITE_HOME".into(),
                    "/private/.codex/relay-agents/fleet-codex".into(),
                )]
                .into(),
                open_files: vec![PathBuf::from(format!(
                    "/private/.codex/thread-writer-locks/{THREAD}.lock"
                ))],
                has_terminal: true,
                ..process(510, 52)
            },
        );
        // The same thread outside the broker-owned tree is not authority for
        // this worker and must not make its binding ambiguous.
        world.table.insert(
            900,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "resume".into(), THREAD.into()],
                has_terminal: true,
                ..process(1, 90)
            },
        );
        let worker = Worker {
            name: "fleet-codex".into(),
            cli: Some("codex".into()),
            // A starting broker may not have published sessionId yet. The
            // exact descendant's single writer lock remains authoritative.
            session_id: None,
            pid: Some(510),
            worker_pid: Some(500),
            ..Worker::default()
        };
        let binding = verified_fleet_codex_binding(
            &world.sessions.config,
            &*world.table,
            &worker,
            &Target::new(SessionKind::Codex, THREAD),
        )
        .unwrap();
        assert_eq!(binding.pid, 520);
        assert_eq!(binding.start, 52);
        assert_eq!(binding.config.home, world.sessions.config.codex.home);
        assert_eq!(
            binding.config.sqlite_home,
            PathBuf::from("/private/.codex/relay-agents/fleet-codex")
        );
        assert_eq!(binding.config.executable, Some(codex_exe()));
    }

    #[test]
    fn an_ordinary_codex_target_ignores_an_unrelated_fleet_worker_and_stale_broker() {
        let world = world();
        let relay_home = world._temp.path().join("relay");
        std::fs::create_dir_all(relay_home.join("node-claims")).unwrap();
        std::fs::write(
            relay_home.join("connection.json"),
            r#"{"url":"http://127.0.0.1:9","api_key":"never-send"}"#,
        )
        .unwrap();
        let fleet_home = world
            ._temp
            .path()
            .join(".codex/relay-agents/unrelated-fleet-codex");
        seed_codex_thread(&fleet_home, OTHER_THREAD);
        world.table.insert(
            500,
            FakeProcess {
                environment: [(
                    "CODEX_SQLITE_HOME".into(),
                    fleet_home.to_string_lossy().into_owned(),
                )]
                .into(),
                ..process(1, 50)
            },
        );
        world.table.insert(
            520,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "resume".into(), THREAD.into()],
                open_files: vec![PathBuf::from(format!(
                    "/private/.codex/thread-writer-locks/{THREAD}.lock"
                ))],
                has_terminal: true,
                ..process(1, 52)
            },
        );
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );

        assert!(matches!(
            injector.fleet_codex_binding(&Target::new(SessionKind::Codex, THREAD)),
            FleetCodexResolution::NotManaged
        ));
        assert!(matches!(
            injector.inject_connect(
                &Target::new(SessionKind::Codex, THREAD),
                "ordinary-message",
                "hello",
            ),
            InjectOutcome::Waiting(_)
        ));
    }

    #[test]
    fn a_starting_fleet_sqlite_home_never_falls_through_to_the_default_codex_router() {
        let world = world();
        let fleet_home = world._temp.path().join(".codex/relay-agents/fleet-codex");
        seed_codex_thread_with_source(&fleet_home, THREAD, "future-fleet-source");
        world.table.insert(
            500,
            FakeProcess {
                environment: [(
                    "CODEX_SQLITE_HOME".into(),
                    fleet_home.to_string_lossy().into_owned(),
                )]
                .into(),
                ..process(1, 50)
            },
        );
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );

        assert!(matches!(
            injector.inject_connect(
                &Target::new(SessionKind::Codex, THREAD),
                "starting-message",
                "hello",
            ),
            InjectOutcome::Retry(reason) if reason.contains("not published")
        ));
    }

    #[test]
    fn a_lost_fleet_binding_checks_its_cached_rollout_before_reporting_in_doubt() {
        let world = world();
        // The cached provider PID has been replaced, which makes the current
        // fleet binding a refusal without erasing its isolated router.
        world.table.insert(520, process(1, 99));
        let recorded = Arc::new(ObservingCodexRoutes::default());
        recorded.recorded.store(true, Ordering::SeqCst);
        let cached_router = Arc::new(CodexRouter::new(recorded.clone()));
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        let target = Target::new(SessionKind::Codex, THREAD);
        injector.fleet_codex.lock().unwrap().insert(
            target.key(),
            FleetCodexRouter {
                binding: FleetCodexBinding {
                    worker_name: "fleet-codex".into(),
                    pid: 520,
                    start: 52,
                    config: world.sessions.config.codex.clone(),
                },
                router: cached_router,
            },
        );

        assert_eq!(
            injector.observe_connect(&target, "recorded-message", "hello"),
            InjectOutcome::Delivered
        );
        recorded.recorded.store(false, Ordering::SeqCst);
        assert!(matches!(
            injector.observe_connect(&target, "missing-message", "hello"),
            InjectOutcome::InDoubt(reason) if reason.contains("binding was lost")
        ));
    }

    #[test]
    fn terminal_codex_queues_a_pointer_only_with_reader_proof() {
        use crate::relay::delivery::policy::MessageRef;
        use crate::relay::message_pointer::DeliveredTexts;
        use crate::relay::process::{OpenFilesError, ProcessSnapshot};

        let _flag = codex::compact::FLAG_LOCK.lock().unwrap();
        let hidden = codex::compact::enabled();
        codex::compact::set_enabled(true);
        let cases = [
            (
                "timed out",
                Some(OpenFilesError::TimedOut),
                false,
                false,
                false,
            ),
            (
                "saturated",
                Some(OpenFilesError::Saturated),
                false,
                false,
                false,
            ),
            ("unproven root", None, true, false, false),
            ("shared app-server", None, true, true, false),
            ("verified reader", None, false, false, true),
        ];
        for (index, (case, error, several_locks, app_server, pointer)) in
            cases.into_iter().enumerate()
        {
            let world = world();
            let root = world._temp.path();
            let lock = |id| root.join("thread-writer-locks").join(format!("{id}.lock"));
            let mut open_files = vec![lock(THREAD)];
            if several_locks {
                open_files.push(lock(OTHER_THREAD));
            }
            let arguments = if app_server {
                vec!["codex", "app-server"]
            } else {
                vec!["codex", "resume", THREAD]
            };
            world.table.insert(
                500,
                FakeProcess {
                    executable: Some(codex_exe()),
                    arguments: arguments.into_iter().map(str::to_string).collect(),
                    open_files,
                    ..process(1, 500)
                },
            );
            if let Some(error) = error {
                world
                    .table
                    .open_files_errors
                    .lock()
                    .unwrap()
                    .insert(500, error);
            }
            if several_locks {
                assert!(
                    codex::processes::thread_is_live(&*world.table, UID, THREAD),
                    "{case}"
                );
            }
            // The queue already accepts this recipient, even if proof for a
            // separate read command is unavailable at the handoff.
            let routes = Arc::new(ObservingCodexRoutes {
                terminal_live: true,
                ..Default::default()
            });
            let injector = LocalInjector::new(
                world.sessions.config.clone(),
                Arc::new(ProcessSnapshot::new(world.table.clone())),
                CodexRouter::new(routes.clone()),
                ServingPath::default(),
            );
            let target = Target::new(SessionKind::Codex, THREAD);
            let id = format!("reader-proof-{index}");
            let reference = MessageRef::of(&id);
            let text = format!(
                "[via Agent Relay — from @peer · ref {reference}]\n\nA complete relayed message."
            );
            let prepare = || {
                injector.prepare_terminal_pointer(&target, &id, &text, true, || {
                    Some((DeliveredTexts::under(root), "probe read".to_string()))
                })
            };
            assert!(
                matches!(
                    injector.codex.inject_with(THREAD, &id, &text, &prepare),
                    InjectOutcome::Accepted(_)
                ),
                "{case}"
            );
            let queued = routes.queue_texts.lock().unwrap();
            assert_eq!(queued.len(), 1, "{case}");
            let stored = DeliveredTexts::under(root).read(
                &target.key(),
                &reference,
                crate::relay::state::now_ms(),
            );
            if pointer {
                assert!(
                    queued[0].ends_with(&format!("probe read {reference}]")),
                    "{case}"
                );
                assert_eq!(stored.unwrap().text, text, "{case}");
            } else {
                assert_eq!(queued[0], text, "{case}");
                assert!(stored.is_none(), "{case}");
            }
        }
        codex::compact::set_enabled(hidden);
    }

    #[test]
    fn fleet_codex_binding_refuses_a_mismatched_or_ambiguous_process_tree() {
        let world = world();
        world.table.insert(500, process(1, 50));
        let worker = Worker {
            name: "fleet-codex".into(),
            cli: Some("codex".into()),
            session_id: Some(THREAD.into()),
            worker_pid: Some(500),
            ..Worker::default()
        };
        assert!(matches!(
            verified_fleet_codex_binding(
                &world.sessions.config,
                &*world.table,
                &worker,
                &Target::new(SessionKind::Codex, THREAD),
            ),
            Err(FleetCodexBindingError::Unavailable(reason))
                if reason.contains("has not started")
        ));

        let codex = || FakeProcess {
            executable: Some(codex_exe()),
            arguments: vec!["codex".into(), "--dangerously-bypass".into()],
            environment: [(
                "CODEX_SQLITE_HOME".into(),
                "/private/.codex/relay-agents/fleet-codex".into(),
            )]
            .into(),
            open_files: vec![PathBuf::from(format!(
                "/private/.codex/thread-writer-locks/{THREAD}.lock"
            ))],
            has_terminal: true,
            ..process(500, 52)
        };
        world.table.insert(520, codex());
        assert!(verified_fleet_codex_binding(
            &world.sessions.config,
            &*world.table,
            &worker,
            &Target::new(SessionKind::Codex, "11111111-2222-3333-4444-555555555556"),
        )
        .unwrap_err()
        .reason()
        .contains("does not own"));

        world.table.insert(521, codex());
        assert!(verified_fleet_codex_binding(
            &world.sessions.config,
            &*world.table,
            &worker,
            &Target::new(SessionKind::Codex, THREAD),
        )
        .unwrap_err()
        .reason()
        .contains("More than one"));
    }

    /// End-to-end proof against a worker created solely for this test. The
    /// caller must name both the broker state directory and the exact thread;
    /// there is intentionally no ambient-session fallback.
    #[test]
    #[ignore = "requires an isolated fleet-spawned Codex worker"]
    fn real_fleet_codex_connect_handoff_uses_the_broker_owned_thread() {
        let relay_home = std::env::var("RELAY_DESKTOP_TEST_FLEET_HOME")
            .expect("RELAY_DESKTOP_TEST_FLEET_HOME must name the isolated broker state");
        let thread = std::env::var("RELAY_DESKTOP_TEST_FLEET_THREAD")
            .expect("RELAY_DESKTOP_TEST_FLEET_THREAD must name the isolated Codex thread");
        let message_id = std::env::var("RELAY_DESKTOP_TEST_FLEET_MESSAGE_ID")
            .expect("RELAY_DESKTOP_TEST_FLEET_MESSAGE_ID must be unique to this proof");
        let proof = std::env::var("RELAY_DESKTOP_TEST_FLEET_PROOF")
            .expect("RELAY_DESKTOP_TEST_FLEET_PROOF must name the expected proof token");
        let home = PathBuf::from(std::env::var("HOME").expect("HOME is required"));
        let env = |key: &str| match key {
            "AGENT_RELAY_HOME" => Some(relay_home.clone()),
            _ => std::env::var(key).ok(),
        };
        let config = LocalConfig::from_env(&env, &home);
        let table: Arc<dyn ProcessTable> = Arc::new(SystemProcesses::default());
        let routes = Arc::new(SystemCodexRoutes::new(
            config.codex.clone(),
            table.clone(),
            config.uid,
        ));
        let injector = LocalInjector::new(
            config,
            table,
            CodexRouter::new(routes),
            ServingPath::default(),
        );
        let reference = crate::relay::delivery::policy::MessageRef::of(&message_id);
        let text = format!(
            "[Relay Connect real fleet proof · ref {reference}]\n\n\
             Send a DM to codex-test-mini-node-848f43 containing exactly this token: {proof}"
        );
        let target = Target::new(SessionKind::Codex, thread);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let outcome = injector.inject_connect(&target, &message_id, &text);
            match outcome {
                InjectOutcome::Delivered => break,
                InjectOutcome::Accepted(_) | InjectOutcome::WaitingForTurn(_)
                    if Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(250));
                }
                outcome => panic!("isolated fleet handoff did not settle: {outcome:?}"),
            }
        }
    }
    /// A managed OpenCode session `ses_exact` on a verified server, and the
    /// HTTP fake that records its prompts.
    fn managed_opencode(temp: &Path) -> (LocalInjector, Arc<CompletingOpenCode>) {
        let executable = std::env::current_exe().unwrap();
        let marker = "probe-marker";
        let table = Arc::new(FakeProcesses::default());
        table.insert(
            42,
            FakeProcess {
                parent: 1,
                uid: crate::relay::peer::current_uid(),
                start: 777,
                executable: Some(executable.clone()),
                arguments: vec![
                    "opencode".into(),
                    "serve".into(),
                    "--hostname".into(),
                    "127.0.0.1".into(),
                    "--port".into(),
                    "4096".into(),
                ],
                environment: [
                    ("OPENCODE_SERVER_USERNAME".into(), "relay".into()),
                    ("OPENCODE_SERVER_PASSWORD".into(), "super-secret".into()),
                    ("AGENT_RELAY_MANAGED_SESSION_MARKER".into(), marker.into()),
                ]
                .into(),
                tcp_listeners: vec![("127.0.0.1".into(), 4096)],
                ..FakeProcess::default()
            },
        );
        let mut binding = opencode_existing::Binding {
            relay_workspace_id: "rw_exact".into(),
            owner_id: "owner-exact".into(),
            session_id: "ses_exact".into(),
            endpoint: "http://127.0.0.1:4096/".into(),
            server_pid: 42,
            server_start: 777,
            server_uid: crate::relay::peer::current_uid(),
            executable: executable.clone(),
            directory: PathBuf::from("/work/project"),
            project_id: "prj_exact".into(),
            model_options: Default::default(),
            opencode_workspace_id: Some("wrk_exact".into()),
            api: Default::default(),
            credential_reference: String::new(),
        };
        binding.credential_reference = opencode_existing::credential_reference(&binding, marker);
        let managed_binding = ManagedBinding::OpenCode(binding.clone());
        let manager = Arc::new(ManagedSessions::new(
            temp.join("managed"),
            HashSet::from([SessionKind::OpenCode]),
            Arc::new(FixedManagedRuntime(managed_binding)),
        ));
        manager
            .launch(ManagedLaunch {
                kind: SessionKind::OpenCode,
                executable,
                directory: binding.directory.clone(),
                session_id: binding.session_id.clone(),
                authority: crate::relay::managed_sessions::ManagedAuthority {
                    workspace_id: binding.relay_workspace_id.clone(),
                    owner_id: binding.owner_id.clone(),
                    owner_uid: binding.server_uid,
                },
            })
            .unwrap();

        let http = Arc::new(CompletingOpenCode::default());
        let clock = Arc::new(ImmediateClock(Mutex::new(Instant::now())));
        let config = LocalConfig::from_env(&|_| None, temp);
        let mut injector = LocalInjector::new(
            config,
            table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .with_managed(manager.clone());
        injector.opencode = Some(Arc::new(
            opencode_existing::OpenCodeInjector::new(
                table,
                http.clone(),
                clock,
                &manager.journal("opencode"),
            )
            .unwrap(),
        ));
        (injector, http)
    }

    #[test]
    fn recipient_delivery_ids_isolate_managed_journal_entries_with_one_message_id() {
        let temp = tempfile::tempdir().unwrap();
        let (injector, http) = managed_opencode(temp.path());

        let registration = |name: &str, agent_id: &str| -> crate::relay::store::Registration {
            serde_json::from_value(serde_json::json!({
                "name": name,
                "agentID": agent_id,
                "target": {"kind": "opencode", "id": "ses_exact"},
                "baseURL": "https://cast.agentrelay.com",
                "registeredAt": "2026-10-04T00:00:00Z"
            }))
            .unwrap()
        };
        let first = registration("recipient-one", "agent-one");
        let second = registration("recipient-two", "agent-two");
        let reference = crate::relay::delivery::policy::MessageRef::of("shared-message");
        let first_text = format!(
            "[via Agent Relay — from @sender to @recipient-one · message shared-message · ref {reference}]\n\nfirst text"
        );

        assert_eq!(
            injector.inject_registered(&first, "delivery-one", "shared-message", &first_text),
            InjectOutcome::Delivered
        );
        assert_eq!(
            injector.inject_registered(&first, "delivery-one", "shared-message", &first_text),
            InjectOutcome::Delivered
        );
        assert_eq!(http.prompts.lock().unwrap().len(), 1);
        assert_eq!(
            injector.final_answer_registered(&first, &reference),
            Some("final answer".into())
        );
        assert_eq!(
            injector.inject_registered(&second, "delivery-two", "shared-message", "second text"),
            InjectOutcome::Delivered
        );
        assert_eq!(http.prompts.lock().unwrap().len(), 2);
    }

    // A spawned OpenCode takes a later message through its managed route:
    // its prompt is the core's text as handed over, owner line included.
    #[test]
    fn a_spawned_opencode_is_prompted_with_the_owner_framing() {
        use crate::relay::delivery::policy::{owner_framed, with_owner_line, Delivery};
        use crate::relay::spawn::launch::{NoSpawner, Spawner};
        let temp = tempfile::tempdir().unwrap();
        let (injector, http) = managed_opencode(temp.path());
        let registration: crate::relay::store::Registration =
            serde_json::from_value(serde_json::json!({
                "name": "o1", "agentID": "agent_o1",
                "target": {"kind": "opencode", "id": "ses_exact"},
                "baseURL": "https://cast.agentrelay.com",
                "registeredAt": "2026-10-04T00:00:00Z",
                "spawn": {"nodeID": "node-1", "nodeName": "desk",
                    "invocationID": "inv_o1", "harness": "opencode"}
            }))
            .unwrap();
        let reference = crate::relay::delivery::policy::MessageRef::of("m-owner");
        let owner = with_owner_line(&format!(
            "[via Agent Relay — from @ada to @o1 · message m-owner · ref {reference}]\n\nNext step"
        ));
        let delivery = Delivery {
            id: "d-owner".into(),
            message_id: "m-owner".into(),
            ..Delivery::default()
        };
        let route = crate::relay::inject::DeliveryRoute::of(&delivery);
        assert_eq!(
            NoSpawner.deliver_registered(&injector, &registration, &route, &owner),
            InjectOutcome::Delivered
        );
        let prompts = http.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].1, owner);
        assert!(owner_framed(&prompts[0].1));
    }

    // A Claude Code session in Conductor is asked to quote a relayed
    // message, which Conductor's chat does not show; others are not.
    #[test]
    fn only_a_claude_code_session_in_conductor_gets_the_quote_note() {
        let world = world();
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        let claude = Target::new(SessionKind::ClaudeTerminal, CLAUDE);
        assert_eq!(
            injector.host_note(&claude),
            None,
            "/Users/me/api is not Conductor's"
        );
        let home = world._temp.path();
        std::fs::write(
            home.join(".claude/sessions/300.json"),
            serde_json::json!({
                "sessionId": CLAUDE, "pid": 300, "procStart": "100", "peerProtocol": 1,
                "messagingSocketPath": home.join("peer.sock"),
                "cwd": "/Users/me/conductor/workspaces/api/amarillo", "name": "amarillo",
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            injector.host_note(&claude).as_deref(),
            Some(crate::relay::conductor::QUOTE_NOTE)
        );
        assert_eq!(
            injector.host_note(&Target::new(SessionKind::Codex, THREAD)),
            None
        );
    }

    // OutboundTests.testFindsNearestRegisteredAncestor,
    // testDirectClaudeResolutionRequiresRegistryStartTime and
    // test_finds_the_nearest_registered_ancestor.
    #[test]
    fn a_command_inside_claude_code_is_that_session() {
        let world = world();
        let claude = Target::new(SessionKind::ClaudeTerminal, CLAUDE);
        assert_eq!(target_of(&world, 320), Some(claude.clone()));
        assert_eq!(target_of(&world, 300), Some(claude));
        let found = world.sessions.caller(320).unwrap();
        assert_eq!(found.title, "API work");
        assert!(found.live);
    }

    #[test]
    fn a_claude_record_names_no_caller_unless_its_process_is_claude_code() {
        let world = world();
        world.table.untrusted_claude.lock().unwrap().insert(300);
        // The record's pid and start time match, but the kernel does not
        // show Claude Code there: nobody, and never an outer session.
        assert!(matches!(
            world.sessions.caller(320),
            Err(CallerMiss::Unattributed)
        ));
        assert!(matches!(
            world.sessions.caller(300),
            Err(CallerMiss::Unattributed)
        ));
        world.table.untrusted_claude.lock().unwrap().clear();
        assert_eq!(
            target_of(&world, 320),
            Some(Target::new(SessionKind::ClaudeTerminal, CLAUDE))
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_npm_native_claude_session_names_its_caller() {
        use std::os::unix::fs::PermissionsExt;
        let world = world();
        world
            .table
            .kernel_claude
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let install = tempfile::tempdir().unwrap();
        let place = |relative: &str| {
            let path = install.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::canonicalize(path).unwrap()
        };
        // `npm i -g @anthropic-ai/claude-code`: the kernel reports the
        // package's native `bin/claude.exe`, and an SDK run's arguments
        // need not name Claude at all.
        let native = place("lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe");
        let elsewhere = place("bin/claude.exe");
        let run = |executable: &Path| {
            let mut claude = world.table.process_record(300).unwrap();
            claude.executable = Some(executable.to_path_buf());
            claude.arguments = vec!["claude.exe".into(), "--resume".into()];
            world.table.insert(300, claude);
        };
        run(&native);
        let claude = Target::new(SessionKind::ClaudeTerminal, CLAUDE);
        assert_eq!(target_of(&world, 320), Some(claude.clone()));
        assert_eq!(target_of(&world, 300), Some(claude));
        // Writable by its group, or a `claude.exe` outside the package: the
        // record names nobody.
        std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(matches!(
            world.sessions.caller(320),
            Err(CallerMiss::Unattributed)
        ));
        run(&elsewhere);
        assert!(matches!(
            world.sessions.caller(320),
            Err(CallerMiss::Unattributed)
        ));
    }

    #[test]
    fn a_send_token_may_pick_only_among_its_app_servers_own_chats() {
        let world = world();
        let second = "019a0000-0000-7000-8000-0000000000b2";
        let lock = |thread: &str| {
            PathBuf::from(format!(
                "/Users/me/.codex/thread-writer-locks/{thread}.lock"
            ))
        };
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "app-server".into()],
                open_files: vec![lock(THREAD), lock(second)],
                ..process(1, 130)
            },
        );
        world.table.insert(410, process(400, 140));
        let held = |id: &str| Target::new(SessionKind::Codex, id);
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::Unattributed)
        ));
        assert_eq!(
            world
                .sessions
                .caller_among_held(world.table.process(410).unwrap(), &held(THREAD))
                .map(|row| row.target),
            Some(held(THREAD))
        );
        assert_eq!(
            world
                .sessions
                .caller_among_held(world.table.process(410).unwrap(), &held(second))
                .map(|row| row.target),
            Some(held(second))
        );
        let original = world.table.process(410).unwrap();
        world.table.insert(410, process(400, 141));
        assert!(world
            .sessions
            .caller_among_held(original, &held(THREAD))
            .is_none());
        world.table.insert(410, process(400, 140));
        // A chat this app-server does not hold, or a session of another kind.
        let elsewhere = "019a0000-0000-7000-8000-0000000000b3";
        assert!(world
            .sessions
            .caller_among_held(world.table.process(410).unwrap(), &held(elsewhere))
            .is_none());
        assert!(world
            .sessions
            .caller_among_held(
                world.table.process(410).unwrap(),
                &Target::new(SessionKind::ClaudeTerminal, CLAUDE)
            )
            .is_none());
        // One chat: not a host of several sessions, so a token picks
        // nothing (its tools carry `CODEX_THREAD_ID`, which the lock proves).
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "app-server".into()],
                open_files: vec![lock(THREAD)],
                ..process(1, 130)
            },
        );
        assert!(world
            .sessions
            .caller_among_held(world.table.process(410).unwrap(), &held(THREAD))
            .is_none());
        // A CLI Codex is not a multi-session host.
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into()],
                open_files: vec![lock(THREAD), lock(second)],
                ..process(1, 130)
            },
        );
        assert!(world
            .sessions
            .caller_among_held(world.table.process(410).unwrap(), &held(second))
            .is_none());
    }

    // Codex's app-server daemon runs every terminal chat's commands, so it
    // holds several chats' locks and a command's tags alone name nobody: a
    // caller is named only when the app-server reports the tagged chat
    // running the caller's command (`CODEX_TOOL_CALL_ID`) and the caller's
    // ancestor directly under it is the process started for that command.
    #[test]
    fn a_shared_app_server_caller_is_named_by_the_command_its_chat_runs() {
        let world = world_with_clock(StartClock::Micros);
        let second = "019a0000-0000-7000-8000-0000000000c2";
        let lock = |thread: &str| {
            PathBuf::from(format!(
                "/Users/me/.codex/thread-writer-locks/{thread}.lock"
            ))
        };
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec![
                    "codex".into(),
                    "app-server".into(),
                    "--listen".into(),
                    "unix://".into(),
                ],
                open_files: vec![lock(THREAD), lock(second)],
                ..process(1, 130)
            },
        );
        // Started at 5 s past the epoch, in the kernel's microseconds.
        const STARTED_MS: i64 = 5_000;
        let script = "agent-relay-probe whoami";
        let shell_argv = || vec!["/bin/zsh".to_string(), "-c".into(), script.into()];
        let tool = |parent: i32, thread: &str, call: &str, argv: Vec<String>| FakeProcess {
            environment: [
                ("CODEX_THREAD_ID".to_string(), thread.to_string()),
                ("CODEX_TOOL_CALL_ID".to_string(), call.to_string()),
            ]
            .into(),
            arguments: argv,
            ..process(parent, (STARTED_MS as u64 + 20) * 1_000)
        };
        let announced = ["/bin/zsh", "-lc", script];
        let codex = |id: &str| Target::new(SessionKind::Codex, id);
        // The app-server reports nothing yet: nobody.
        world.table.insert(
            410,
            tool(400, THREAD, "exec-shared-caller-unseen", shell_argv()),
        );
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::Unattributed)
        ));
        // It reports the tagged chat running this command, and the caller's
        // shell is the process it started for it: that chat. The probe the
        // shell runs (411) is vouched for through the same shell.
        let own = "exec-shared-caller-own";
        codex::app_server::watch::seed(THREAD, own, &announced, STARTED_MS);
        world
            .table
            .insert(410, tool(400, THREAD, own, shell_argv()));
        world.table.insert(
            411,
            tool(
                410,
                THREAD,
                own,
                vec!["agent-relay-probe".into(), "whoami".into()],
            ),
        );
        assert_eq!(
            world.sessions.caller(411).map(|row| row.target).ok(),
            Some(codex(THREAD))
        );
        assert_eq!(
            world.sessions.caller(410).map(|row| row.target).ok(),
            Some(codex(THREAD))
        );
        // Another chat on the same app-server claiming that command: nobody.
        world.table.insert(412, tool(410, second, own, Vec::new()));
        assert!(matches!(
            world.sessions.caller(412),
            Err(CallerMiss::Unattributed)
        ));
        // A process of another command that copied both tags: its shell is
        // not the one the app-server started for this command.
        world.table.insert(
            420,
            tool(
                400,
                THREAD,
                own,
                vec!["/bin/zsh".into(), "-c".into(), "sleep 60".into()],
            ),
        );
        world.table.insert(421, tool(420, THREAD, own, Vec::new()));
        assert!(matches!(
            world.sessions.caller(421),
            Err(CallerMiss::Unattributed)
        ));
        // Not even one running the same command line: the command already
        // vouched for its own shell.
        world
            .table
            .insert(430, tool(400, THREAD, own, shell_argv()));
        assert!(matches!(
            world.sessions.caller(430),
            Err(CallerMiss::Unattributed)
        ));
        // A chat this app-server does not hold, even with a running command.
        let elsewhere = "019a0000-0000-7000-8000-0000000000c3";
        let theirs = "exec-shared-caller-elsewhere";
        codex::app_server::watch::seed(elsewhere, theirs, &announced, STARTED_MS);
        world
            .table
            .insert(440, tool(400, elsewhere, theirs, shell_argv()));
        assert!(world.sessions.caller(440).is_err());

        // A Python child can use the command witness only if the launching
        // process still carries the whole script, including the heredoc.
        let wrapped = "python3 - <<'PY'\nimport subprocess\nsubprocess.run(['agent-relay-probe', 'settings'])\nPY";
        let call = "exec-shared-caller-python-settings";
        codex::app_server::watch::seed(THREAD, call, &["/bin/zsh", "-lc", wrapped], STARTED_MS);
        let python = |parent| FakeProcess {
            executable: Some("/usr/bin/python3".into()),
            ..tool(parent, THREAD, call, vec!["python3".into(), "-".into()])
        };
        let settings = |parent| FakeProcess {
            executable: Some("/opt/relay/agent-relay-probe".into()),
            ..tool(
                parent,
                THREAD,
                call,
                vec!["agent-relay-probe".into(), "settings".into()],
            )
        };
        world.table.insert(450, python(400));
        world.table.insert(451, settings(450));
        assert!(matches!(
            world.sessions.caller(451),
            Err(CallerMiss::Unattributed)
        ));
        // Under the same complete announcement, the retained shell can
        // establish caller identity for its ordinary descendant.
        world.table.insert(
            460,
            tool(
                400,
                THREAD,
                call,
                vec!["/bin/zsh".into(), "-c".into(), wrapped.into()],
            ),
        );
        world.table.insert(461, python(460));
        world.table.insert(462, settings(461));
        assert_eq!(target_of(&world, 462), Some(codex(THREAD)));
        world.table.insert(
            463,
            FakeProcess {
                uid: 0,
                ..settings(461)
            },
        );
        assert!(matches!(
            world.sessions.caller(463),
            Err(CallerMiss::Unattributed)
        ));
    }

    #[test]
    fn native_read_turn_requires_a_trusted_read_helper_and_provider_turn() {
        let world = world_with_clock(StartClock::Micros);
        let helper = PathBuf::from("/opt/relay/agent-relay-probe");
        let message_ref = "0123456789ab";
        let call = "exec-native-explicit-read-proof";
        let turn = "019a0000-0000-7000-8000-0000000000c2";
        let script = "/opt/relay/agent-relay-probe read 0123456789ab --socket /socket";
        let target = Target::new(SessionKind::Codex, THREAD);
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec![
                    "codex".into(),
                    "app-server".into(),
                    "--listen".into(),
                    "unix://".into(),
                ],
                ..process(1, 130)
            },
        );
        let tool = |parent, argv: Vec<String>| FakeProcess {
            environment: [
                ("CODEX_THREAD_ID".into(), THREAD.into()),
                ("CODEX_TOOL_CALL_ID".into(), call.into()),
            ]
            .into(),
            arguments: argv,
            ..process(parent, 5_020_000)
        };
        world.table.insert(
            410,
            tool(400, vec!["/bin/zsh".into(), "-c".into(), script.into()]),
        );
        let helper_process = || FakeProcess {
            executable: Some(helper.clone()),
            ..tool(
                410,
                vec![
                    helper.to_string_lossy().into(),
                    "read".into(),
                    message_ref.into(),
                    "--socket".into(),
                    "/socket".into(),
                ],
            )
        };
        world.table.insert(411, helper_process());
        codex::app_server::watch::seed_turn(
            THREAD,
            call,
            &["/bin/zsh", "-lc", script],
            5_000,
            turn,
        );
        assert!(world
            .sessions
            .native_read_turn(411, &target, message_ref, &helper)
            .is_none());
        world
            .table
            .trusted_relay_helpers
            .lock()
            .unwrap()
            .insert(helper.clone());
        assert!(world
            .sessions
            .native_read_turn(411, &target, message_ref, &helper)
            .is_none());
        world
            .table
            .trusted_native_read_helpers
            .lock()
            .unwrap()
            .insert(helper.clone());
        let proven = world
            .sessions
            .native_read_turn(411, &target, message_ref, &helper)
            .unwrap();
        assert_eq!(proven.turn_id, turn);
        assert_eq!(proven.session_id, THREAD);
        assert_eq!(proven.pid, 411);
        world.table.executable_sequence.lock().unwrap().insert(
            400,
            vec![codex_exe(), PathBuf::from("/usr/bin/replaced-server")],
        );
        assert!(
            world
                .sessions
                .native_read_turn(411, &target, message_ref, &helper)
                .is_none(),
            "an exec keeps PID/start but must invalidate provider proof"
        );
        world.table.executable_sequence.lock().unwrap().remove(&400);
        assert!(world
            .sessions
            .native_read_turn(411, &target, "aaaaaaaaaaaa", &helper)
            .is_none());
        assert!(world
            .sessions
            .native_read_turn(
                411,
                &Target::new(SessionKind::Codex, turn),
                message_ref,
                &helper
            )
            .is_none());
        let mut other = helper_process();
        other.arguments = vec!["probe".into(), "relay".into(), "socket-request".into()];
        world.table.insert(411, other);
        assert!(world
            .sessions
            .native_read_turn(411, &target, message_ref, &helper)
            .is_none());
        world.table.insert(411, helper_process());
        codex::app_server::watch::seed(THREAD, call, &["/bin/zsh", "-lc", script], 5_000);
        assert!(world
            .sessions
            .native_read_turn(411, &target, message_ref, &helper)
            .is_none());
    }

    // An app-server another program runs over stdio (the ChatGPT desktop
    // app's) cannot be watched, so the transcripts of the chats it holds
    // decide: the caller is named only when the tagged chat, and no other,
    // has a pending tool call that asked for the caller's command.
    #[test]
    fn a_stdio_app_server_caller_is_named_by_its_chats_pending_call() {
        use crate::relay::sessions::CodexWitnessRefusal as Witness;
        let world = world_with_clock(StartClock::Micros);
        let home = world.sessions.config.codex.home.clone();
        let second = "019a0000-0000-7000-8000-0000000000d2";
        let lock = |thread: &str| home.join(format!("thread-writer-locks/{thread}.lock"));
        let sessions = home.join("sessions/2026/11/25");
        std::fs::create_dir_all(&sessions).unwrap();
        let rollout =
            |thread: &str| sessions.join(format!("rollout-2026-11-25T16-29-28-{thread}.jsonl"));
        // Started at 5 s past the epoch, in the kernel's microseconds.
        const STARTED_MS: i64 = 5_000;
        let stamp = |ms: i64| {
            chrono::DateTime::from_timestamp_millis(ms)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let write = |thread: &str, calls: &[(&str, &str)]| {
            let mut text = serde_json::json!({"timestamp": stamp(0), "type": "event_msg",
                "payload": {"type": "task_started"}})
            .to_string()
                + "\n";
            for (call, script) in calls {
                let input = format!(
                    "const r=await tools.exec_command({{cmd:{}}}); text(r.output)",
                    serde_json::to_string(script).unwrap()
                );
                text += &(serde_json::json!({"timestamp": stamp(STARTED_MS - 40),
                    "type": "response_item", "payload": {"type": "custom_tool_call",
                    "call_id": call, "name": "exec", "input": input}})
                .to_string()
                    + "\n");
            }
            std::fs::write(rollout(thread), text).unwrap();
        };
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec![
                    "codex".into(),
                    "-c".into(),
                    "features.code_mode_host=true".into(),
                    "app-server".into(),
                ],
                open_files: vec![lock(THREAD), rollout(THREAD), lock(second), rollout(second)],
                ..process(1, 130)
            },
        );
        let script = "agent-relay-probe whoami";
        let shell_argv = |script: &str| vec!["/bin/zsh".to_string(), "-c".into(), script.into()];
        let tool = |parent: i32, thread: &str, argv: Vec<String>| FakeProcess {
            environment: [("CODEX_THREAD_ID".to_string(), thread.to_string())].into(),
            arguments: argv,
            ..process(parent, (STARTED_MS as u64 + 20) * 1_000)
        };
        let codex = |id: &str| Target::new(SessionKind::Codex, id);
        // No chat has asked for the command yet: nobody.
        write(THREAD, &[]);
        write(second, &[]);
        world
            .table
            .insert(410, tool(400, THREAD, shell_argv(script)));
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::CodexWitness(Witness::CommandNotSeen))
        ));
        // The tagged chat's pending call asked for it: that chat, for the
        // shell and the probe it runs.
        write(THREAD, &[("call_stdio_own", script)]);
        world.table.insert(
            411,
            tool(
                410,
                THREAD,
                vec!["agent-relay-probe".into(), "whoami".into()],
            ),
        );
        assert_eq!(
            world.sessions.caller(411).map(|row| row.target).ok(),
            Some(codex(THREAD))
        );
        assert_eq!(
            world.sessions.caller(410).map(|row| row.target).ok(),
            Some(codex(THREAD))
        );
        // Another chat's command copying the tagged chat's thread: the
        // copying chat asked for its command itself, so two chats did.
        let copied = "agent-relay-probe send --to lead --body hi";
        write(
            THREAD,
            &[("call_stdio_own", script), ("call_stdio_a", copied)],
        );
        write(second, &[("call_stdio_b", copied)]);
        world
            .table
            .insert(420, tool(400, THREAD, shell_argv(copied)));
        assert!(matches!(
            world.sessions.caller(420),
            Err(CallerMiss::CodexWitness(Witness::OtherChats))
        ));
        // Only the other chat asked for it: the copied tag names nobody.
        let theirs = "agent-relay-probe register --name impostor";
        write(second, &[("call_stdio_c", theirs)]);
        world
            .table
            .insert(430, tool(400, THREAD, shell_argv(theirs)));
        assert!(matches!(
            world.sessions.caller(430),
            Err(CallerMiss::CodexWitness(Witness::OtherChats))
        ));
        // A second process running the tagged chat's command line: the call
        // already vouched for its own shell.
        world
            .table
            .insert(440, tool(400, THREAD, shell_argv(script)));
        assert!(matches!(
            world.sessions.caller(440),
            Err(CallerMiss::CodexWitness(Witness::AlreadyBound))
        ));
        // A held chat without an open rollout leaves every caller refused.
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "app-server".into()],
                open_files: vec![lock(THREAD), rollout(THREAD), lock(second)],
                ..process(1, 130)
            },
        );
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::CodexWitness(Witness::UninspectableStore))
        ));

        // A different app-server CODEX_HOME cannot borrow the relay's store
        // verdict. Even once every durable record is absent, that does not
        // prove whether this is a never-written chat or a delete whose
        // runtime shutdown timed out or failed to submit.
        let ghost = "019a0000-0000-7000-8000-0000000000d3";
        let relay_db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        relay_db
            .execute_batch("create table if not exists threads (id text primary key)")
            .unwrap();
        assert_eq!(
            codex::rollout::durable_history(
                &world.sessions.config.codex,
                &BTreeSet::from([ghost.to_string()]),
            ),
            codex::rollout::DurableHistory::Absent
        );
        let other_home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(other_home.path().join("sessions")).unwrap();
        let other_db =
            rusqlite::Connection::open(other_home.path().join("state_5.sqlite")).unwrap();
        other_db
            .execute_batch("create table threads (id text primary key)")
            .unwrap();
        other_db
            .execute("insert into threads (id) values (?1)", [ghost])
            .unwrap();
        world.table.remove(411);
        world.table.remove(420);
        world.table.remove(430);
        world.table.remove(440);
        write(THREAD, &[("call_stdio_own", script)]);
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "app-server".into()],
                environment: [(
                    "CODEX_HOME".to_string(),
                    other_home.path().to_string_lossy().into_owned(),
                )]
                .into(),
                open_files: vec![lock(THREAD), rollout(THREAD), lock(ghost)],
                ..process(1, 130)
            },
        );
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::CodexWitness(Witness::RecordedWithoutRollout))
        ));
        other_db.execute("delete from threads", []).unwrap();
        let archive = other_home.path().join("archived_sessions");
        std::fs::create_dir(&archive).unwrap();
        let archived = archive.join(format!("rollout-2026-11-25T16-29-28-{ghost}.jsonl"));
        std::fs::write(&archived, b"{}\n").unwrap();
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::CodexWitness(Witness::RecordedWithoutRollout))
        ));
        std::fs::remove_file(&archived).unwrap();
        std::fs::remove_dir(&archive).unwrap();
        std::fs::write(&archive, b"not a directory").unwrap();
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::CodexWitness(Witness::UninspectableStore))
        ));
        std::fs::remove_file(&archive).unwrap();
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::CodexHistoryUnavailable)
        ));
        assert_eq!(
            world
                .sessions
                .caller_among_held(world.table.process(410).unwrap(), &codex(THREAD))
                .unwrap()
                .target,
            codex(THREAD),
            "the existing opt-in token fallback still checks this caller's own host"
        );
        assert!(world
            .sessions
            .caller_among_held(
                world.table.process(410).unwrap(),
                &codex("019a0000-0000-7000-8000-0000000000ff")
            )
            .is_none());
        // A sibling lock appearing during vouch's wait must produce the
        // same actionable refusal as one present at the first observation.
        let after = world.table.opened_files(400);
        let before = after
            .iter()
            .filter(|file| file.path != lock(ghost))
            .cloned()
            .collect();
        world
            .table
            .opened_files_sequence
            .lock()
            .unwrap()
            .insert(400, vec![before, after]);
        let app_server = world.table.process(400).unwrap();
        let spawned = world.table.process(410).unwrap();
        assert!(matches!(
            world.sessions.transcript_vouches(
                &app_server,
                THREAD,
                &codex::app_server::watch::Spawned {
                    pid: spawned.pid,
                    start: spawned.start,
                    start_ms: STARTED_MS + 20,
                    argv: world.table.arguments(410),
                }
            ),
            Err(CallerMiss::CodexHistoryUnavailable)
        ));
        world.table.opened_files_sequence.lock().unwrap().clear();
        world
            .table
            .unreadable_environment
            .lock()
            .unwrap()
            .insert(400);
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::CodexWitness(Witness::UninspectableStore))
        ));
    }

    /// A `devin` process (pid 400) holding its session lock open, with a
    /// tool shell (410) and a command (420) inside it.
    fn devin_session_process(world: &World, session: &str) {
        let locks = world.sessions.config.devin.session_locks();
        std::fs::create_dir_all(&locks).unwrap();
        let lock = locks.join(format!("{session}.lock"));
        std::fs::write(&lock, "400").unwrap();
        world.table.insert(
            400,
            FakeProcess {
                executable: Some("/opt/devin/bin/devin".into()),
                open_files: vec![lock],
                ..process(1, 100)
            },
        );
        world.table.insert(410, process(400, 110));
        world.table.insert(420, process(410, 120));
    }

    /// An OpenClaw Gateway (600) of this user, its Codex runtime (610,
    /// carrying a Codex thread tag), a tool shell (620) and `curl` (630).
    fn openclaw_gateway_process(world: &mut World, agents: &[&str]) {
        let state = world._temp.path().join(".openclaw");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("openclaw.json"),
            "{ gateway: { auth: { token: 't' } } }",
        )
        .unwrap();
        let env = std::collections::BTreeMap::from([(
            "OPENCLAW_STATE_DIR".to_string(),
            state.display().to_string(),
        )]);
        world.sessions.config.openclaw = Some(OpenClawConfig::new(
            &env,
            world._temp.path(),
            &world._temp.path().join("app"),
        ));
        world.sessions.openclaw = crate::relay::openclaw::Listing::seeded(
            agents
                .iter()
                .map(|id| DiscoveredSession {
                    target: Target::new(SessionKind::OpenClaw, *id),
                    title: format!("OpenClaw · {id}"),
                    directory: None,
                    updated_at_ms: None,
                    host: None,
                    live: true,
                    holder: None,
                })
                .collect(),
        );
        world.table.insert(
            600,
            FakeProcess {
                executable: Some("/opt/homebrew/opt/node/bin/node".into()),
                arguments: vec![
                    "/opt/homebrew/opt/node/bin/node".into(),
                    "/opt/homebrew/lib/node_modules/openclaw/dist/index.js".into(),
                    "gateway".into(),
                    "--port".into(),
                    "18789".into(),
                ],
                ..process(1, 600)
            },
        );
        world.table.insert(
            610,
            FakeProcess {
                executable: Some(codex_exe()),
                ..process(600, 610)
            },
        );
        let mut shell = process(610, 620);
        shell.environment.insert(
            "CODEX_THREAD_ID".into(),
            "11111111-2222-3333-4444-555555555555".into(),
        );
        world.table.insert(620, shell);
        world.table.insert(630, process(620, 630));
    }

    #[test]
    fn a_command_under_the_openclaw_gateway_is_its_agent() {
        let mut world = world();
        openclaw_gateway_process(&mut world, &["main"]);
        let agent = Target::new(SessionKind::OpenClaw, "main");
        // Its inherited Codex thread tag names nobody.
        assert_eq!(target_of(&world, 630), Some(agent.clone()));
        assert_eq!(target_of(&world, 620), Some(agent));
        // Outside the Gateway nothing changes.
        assert_eq!(
            target_of(&world, 320),
            Some(Target::new(SessionKind::ClaudeTerminal, CLAUDE))
        );
    }

    #[test]
    fn a_gateway_with_several_agents_names_no_caller() {
        let mut world = world();
        openclaw_gateway_process(&mut world, &["main", "work"]);
        assert_eq!(target_of(&world, 630), None);
        // Its Codex runtime is an app-server holding two threads: a send
        // token for either still names nobody under the Gateway.
        let thread = "11111111-2222-3333-4444-555555555555";
        let other = "11111111-2222-3333-4444-666666666666";
        let lock =
            |id: &str| PathBuf::from(format!("/Users/me/.codex/thread-writer-locks/{id}.lock"));
        world.table.insert(
            610,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "app-server".into()],
                open_files: vec![lock(thread), lock(other)],
                ..process(600, 610)
            },
        );
        for id in [thread, other] {
            assert!(world
                .sessions
                .caller_among_held(
                    world.table.process(630).unwrap(),
                    &Target::new(SessionKind::Codex, id)
                )
                .is_none());
        }
    }

    #[test]
    fn a_command_inside_devin_is_that_session() {
        let world = world();
        devin_session_process(&world, "real-gallium");
        let devin = Target::new(SessionKind::Devin, "real-gallium");
        assert_eq!(target_of(&world, 420), Some(devin.clone()));
        assert_eq!(target_of(&world, 400), Some(devin));
        let found = world.sessions.caller(420).unwrap();
        assert_eq!(found.title, "real-gallium");
        assert!(found.live);
    }

    /// A remote source listing Devin Cloud rows, hiding `hidden`, letting
    /// the rows join by themselves while `joins`, and delivering every send.
    struct FakeRemote {
        pub rows: Vec<(&'static str, &'static str)>,
        pub hidden: Vec<&'static str>,
        pub joins: std::sync::atomic::AtomicBool,
        pub sent: std::sync::Mutex<Vec<(Target, String)>>,
    }

    impl FakeRemote {
        fn new(rows: &[(&'static str, &'static str)]) -> FakeRemote {
            FakeRemote {
                rows: rows.to_vec(),
                hidden: Vec::new(),
                joins: std::sync::atomic::AtomicBool::new(true),
                sent: Default::default(),
            }
        }
    }

    impl crate::relay::session_sources::RemoteSessions for FakeRemote {
        fn sessions(&self, _config: &LocalConfig, kind: SessionKind) -> Vec<DiscoveredSession> {
            if kind != SessionKind::Devin {
                return Vec::new();
            }
            self.rows
                .iter()
                .filter(|(id, _)| !self.hidden.contains(id))
                .map(|(id, title)| DiscoveredSession {
                    target: Target::new(SessionKind::Devin, *id),
                    title: (*title).into(),
                    directory: None,
                    updated_at_ms: None,
                    host: Some(crate::relay::devin_cloud::CLOUD_HOST.into()),
                    live: true,
                    holder: None,
                })
                .collect()
        }

        fn hidden(&self, _config: &LocalConfig) -> HashSet<Target> {
            self.hidden
                .iter()
                .map(|id| Target::new(SessionKind::Devin, *id))
                .collect()
        }

        fn may_join(&self, session: &DiscoveredSession) -> Option<bool> {
            (session.host.as_deref() == Some(crate::relay::devin_cloud::CLOUD_HOST))
                .then(|| self.joins.load(std::sync::atomic::Ordering::SeqCst))
        }

        fn send(
            &self,
            _config: &LocalConfig,
            target: &Target,
            text: &str,
        ) -> Option<InjectOutcome> {
            self.sent
                .lock()
                .unwrap()
                .push((target.clone(), text.into()));
            Some(InjectOutcome::Delivered)
        }
    }

    /// `world`'s directory with `remote` as its only remote source.
    fn with_remote(world: &mut World, remote: Arc<FakeRemote>) {
        world.sessions.config.sources.remote.0 = vec![remote];
    }

    /// A Devin Cloud session no lock or process holds is listed from the
    /// remote source, hosted by the service that runs it. A session a
    /// local lock also holds keeps only its local row.
    #[test]
    fn discovery_lists_remote_devin_cloud_sessions() {
        let mut world = world();
        let cloud = "4b50574f40324da6bd88e9cbd30501cf";
        let held = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        with_remote(
            &mut world,
            Arc::new(FakeRemote::new(&[
                (cloud, "Cloud-only task"),
                (held, "Cloud title"),
            ])),
        );
        devin_session_process(&world, held);
        let found = world.sessions.sessions();
        let cloud_row = found
            .iter()
            .find(|session| session.target.id == cloud)
            .expect("the remote row is listed");
        assert_eq!(cloud_row.target, Target::new(SessionKind::Devin, cloud));
        assert_eq!(cloud_row.title, "Cloud-only task");
        assert_eq!(cloud_row.host.as_deref(), Some("Devin Cloud"));
        let held_rows: Vec<_> = found
            .iter()
            .filter(|session| session.target.id == held)
            .collect();
        assert_eq!(held_rows.len(), 1);
        assert!(held_rows[0].host.is_none());
        assert_eq!(
            world
                .sessions
                .find_session(&Target::new(SessionKind::Devin, held)),
            Some((*held_rows[0]).clone()),
            "fresh lookup keeps the same local-over-cloud preference"
        );
        assert_eq!(
            world
                .sessions
                .find_session(&Target::new(SessionKind::Devin, cloud)),
            Some((*cloud_row).clone()),
        );
    }

    /// A remote row joins by itself only while its source says it may.
    #[test]
    fn a_remote_devin_cloud_session_auto_activates_as_its_source_allows() {
        let mut world = world();
        let cloud = "4b50574f40324da6bd88e9cbd30501cf";
        let remote = Arc::new(FakeRemote::new(&[(cloud, "Cloud-only task")]));
        with_remote(&mut world, remote.clone());
        let activated = |world: &World| {
            world
                .sessions
                .auto_activation_sessions()
                .iter()
                .any(|session| session.target.id == cloud)
        };
        assert!(activated(&world));
        remote
            .joins
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!activated(&world));
    }

    /// A send no local session takes goes to the remote source.
    #[test]
    fn a_devin_send_nothing_local_holds_goes_to_the_remote_source() {
        let mut world = world();
        let cloud = "4b50574f40324da6bd88e9cbd30501cf";
        let remote = Arc::new(FakeRemote::new(&[(cloud, "Cloud-only task")]));
        with_remote(&mut world, remote.clone());
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        let target = Target::new(SessionKind::Devin, cloud);
        let outcome = injector.inject(&target, "m-1", "relay message");
        assert!(matches!(outcome, InjectOutcome::Delivered), "{outcome:?}");
        assert_eq!(
            remote.sent.lock().unwrap().as_slice(),
            [(target, "relay message".to_string())]
        );
    }

    #[test]
    fn claude_cloud_delivery_uses_the_builds_remote_source() {
        let mut world = world();
        let remote = Arc::new(FakeRemote::new(&[]));
        with_remote(&mut world, remote.clone());
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        let target = Target::new(SessionKind::ClaudeCloud, "cse_01AbCdEfGhIjKlMn");
        let outcome = injector.inject(&target, "chat-message-1", "test message");
        assert!(matches!(outcome, InjectOutcome::Delivered), "{outcome:?}");
        assert_eq!(
            remote.sent.lock().unwrap().as_slice(),
            [(target, "test message".into())]
        );
    }

    #[test]
    fn valid_devin_cloud_ids_cannot_shadow_another_earlier_provider_kind() {
        // Devin Cloud records use 32hex or devin-32hex IDs. Every other
        // provider discovered before Devin requires a UUID or a distinct tag.
        // Gateways permit opaque IDs but are appended after Devin.
        for id in [
            "4b50574f40324da6bd88e9cbd30501cf",
            "devin-4b50574f40324da6bd88e9cbd30501cf",
        ] {
            assert!(crate::relay::devin_cloud::is_cloud_session_id(id));
            assert!(Target::new(SessionKind::Devin, id).is_valid());
            for kind in [
                SessionKind::Codex,
                SessionKind::ClaudeTerminal,
                SessionKind::ClaudeCloud,
                SessionKind::Grok,
                SessionKind::GrokOpen,
                SessionKind::MuseOpen,
                SessionKind::Pi,
                SessionKind::Omp,
                SessionKind::OpenCode,
                SessionKind::OpenCodeOpen,
            ] {
                assert!(
                    !Target::new(kind, id).is_valid(),
                    "{kind:?} cannot claim a valid Devin Cloud ID"
                );
            }
        }
    }

    /// A stopped local Devin session can have a cloud-shaped id. With no
    /// remote source to reach Devin Cloud, a send to it waits for the
    /// session rather than failing for good.
    #[test]
    fn a_stopped_devin_session_with_a_cloud_shaped_id_waits() {
        let world = world();
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        for id in [
            "4b50574f40324da6bd88e9cbd30501cf",
            "devin-4b50574f40324da6bd88e9cbd30501cf",
        ] {
            let outcome =
                injector.inject(&Target::new(SessionKind::Devin, id), "m-1", "relay message");
            assert!(
                matches!(outcome, InjectOutcome::Waiting(_)),
                "{id}: {outcome:?}"
            );
        }
    }

    // A `devin` command that is not a session — `devin plugins`, say — holds
    // no lock and ends the walk, so a tool it runs inside a Claude Code
    // session is never named that session.
    #[test]
    fn a_devin_command_without_a_lock_ends_the_walk() {
        let world = world();
        world.table.insert(
            500,
            FakeProcess {
                executable: Some("/opt/devin/bin/devin".into()),
                ..process(310, 130)
            },
        );
        world.table.insert(510, process(500, 140));
        assert_eq!(target_of(&world, 510), None);
    }

    // A Devin session nested inside Codex inherits `CODEX_THREAD_ID`, but
    // the nearer `devin` ancestor — the lock it holds — decides who the
    // caller is; the enclosing thread's tag names nobody.
    #[test]
    fn a_devin_nested_inside_codex_is_devin_not_the_enclosing_thread() {
        let world = world();
        // An outer trusted Codex holding the thread's writer lock.
        world.table.insert(
            600,
            FakeProcess {
                executable: Some(codex_exe()),
                open_files: vec![PathBuf::from(format!(
                    "/private/.codex/thread-writer-locks/{THREAD}.lock"
                ))],
                ..process(1, 100)
            },
        );
        // A Devin session (pid 610) running inside it.
        let locks = world.sessions.config.devin.session_locks();
        std::fs::create_dir_all(&locks).unwrap();
        let lock = locks.join("nested-devin.lock");
        std::fs::write(&lock, "610").unwrap();
        world.table.insert(
            610,
            FakeProcess {
                executable: Some("/opt/devin/bin/devin".into()),
                open_files: vec![lock],
                ..process(600, 110)
            },
        );
        // Its tool shell inherited the enclosing session's thread id.
        world.table.insert(
            620,
            FakeProcess {
                environment: [(
                    "CODEX_THREAD_ID".into(),
                    "5f7c1f64-8f53-4c33-9d2f-7c1d2f1f0a11".into(),
                )]
                .into(),
                ..process(610, 120)
            },
        );
        assert_eq!(
            target_of(&world, 620),
            Some(Target::new(SessionKind::Devin, "nested-devin"))
        );
    }

    // A command inside a running Claude Code session whose registry file no
    // longer parses learns which file it is. The walk ends at that session
    // instead of naming an outer one.
    #[test]
    fn a_command_inside_a_session_with_an_unparseable_file_names_that_file() {
        let world = world();
        let registry = world._temp.path().join(".claude/sessions");
        // An outer Claude Code session (200) around the broken one (300).
        std::fs::write(
            registry.join("200.json"),
            serde_json::json!({
                "sessionId": "11111111-2222-3333-4444-555555555555", "pid": 200,
                "procStart": "90", "peerProtocol": 1, "messagingSocketPath": "/s",
            })
            .to_string(),
        )
        .unwrap();
        world.table.insert(200, process(1, 90));
        world.table.insert(300, process(200, 100));
        let file = registry.join("300.json");
        std::fs::write(&file, r#"{"sessionId": "#).unwrap();
        // Without a key recording this process's start, the file is not tied
        // to it, and the walk goes on as before.
        assert_eq!(
            target_of(&world, 320),
            Some(Target::new(
                SessionKind::ClaudeTerminal,
                "11111111-2222-3333-4444-555555555555"
            ))
        );

        std::fs::write(
            registry.join("300.abc.key"),
            serde_json::json!({"peerToken": "tok", "procStart": "100"}).to_string(),
        )
        .unwrap();
        let Err(CallerMiss::Unreadable(found)) = world.sessions.caller(320) else {
            panic!("expected an unreadable session file");
        };
        assert_eq!(found.path, file);
        assert_eq!(found.pid, 300);
        assert_eq!(world.sessions.unreadable_session_files(), vec![found]);
    }

    // testRejectsProcessOutsideSession, testRejectsRecycledPIDStartTime,
    // test_a_process_outside_every_session_is_nobody and
    // test_a_recycled_pid_is_not_the_session.
    #[test]
    fn a_recycled_pid_or_an_outside_process_is_nobody() {
        let world = world();
        world.table.insert(900, process(1, 5));
        assert_eq!(target_of(&world, 900), None);
        world.table.insert(300, process(1, 101));
        assert_eq!(target_of(&world, 320), None);
    }

    // test_a_session_without_a_start_time_never_matches.
    #[test]
    fn a_session_without_a_recorded_start_never_matches() {
        let world = world();
        let registry = world.sessions.config.claude.registry();
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(registry.join("300.json")).unwrap()).unwrap();
        record.as_object_mut().unwrap().remove("procStart");
        std::fs::write(registry.join("300.json"), record.to_string()).unwrap();
        assert_eq!(target_of(&world, 320), None);
    }

    // OutboundTests.testDirectResolutionWalksPastDifferentUIDIntermediate.
    #[test]
    fn another_users_intermediate_is_walked_past() {
        let world = world();
        world.table.insert(
            310,
            FakeProcess {
                uid: 0,
                ..process(300, 110)
            },
        );
        assert_eq!(
            target_of(&world, 320),
            Some(Target::new(SessionKind::ClaudeTerminal, CLAUDE))
        );
        // But the session itself must be this user's.
        world.table.insert(
            300,
            FakeProcess {
                uid: 0,
                ..process(1, 100)
            },
        );
        assert_eq!(target_of(&world, 320), None);
    }

    /// Caller identification and lock proofs read the kernel, never the
    /// snapshot discovery scans share: a lock released or a pid reused
    /// inside the snapshot's window proves nothing.
    #[test]
    fn caller_proofs_never_read_the_discovery_snapshot() {
        use crate::relay::process::ProcessSnapshot;
        let world = world();
        let lock = PathBuf::from(format!(
            "/Users/me/.codex/thread-writer-locks/{THREAD}.lock"
        ));
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                open_files: vec![lock.clone()],
                ..process(310, 130)
            },
        );
        let tool = FakeProcess {
            environment: [("CODEX_THREAD_ID".to_string(), THREAD.to_string())].into(),
            ..process(400, 140)
        };
        world.table.insert(410, tool.clone());
        let snapshot = Arc::new(ProcessSnapshot::with_window(
            world.table.clone(),
            std::time::Duration::from_secs(3600),
        ));
        let sessions = LocalSessions::new(world.sessions.config.clone(), world.table.clone())
            .with_scans(snapshot.clone());
        let codex = Some(Target::new(SessionKind::Codex, THREAD));
        let target = |pid| sessions.caller(pid).ok().map(|found| found.target);
        assert_eq!(target(410), codex);
        assert!(sessions.holds_codex_thread(410, THREAD));
        // Discovery's snapshot has seen both processes.
        assert_eq!(snapshot.open_files(400), vec![lock]);
        assert!(snapshot.environment_var(410, "CODEX_THREAD_ID").is_some());

        // Codex released the thread's lock.
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                ..process(310, 130)
            },
        );
        assert!(!snapshot.open_files(400).is_empty(), "kept for the window");
        assert!(!sessions.holds_codex_thread(410, THREAD));
        assert_ne!(target(410), codex);

        // The lock is back, but the tool exited and its pid now names
        // another process.
        world.table.insert(
            400,
            FakeProcess {
                open_files: vec![PathBuf::from(format!(
                    "/Users/me/.codex/thread-writer-locks/{THREAD}.lock"
                ))],
                executable: Some(codex_exe()),
                ..process(310, 130)
            },
        );
        world.table.insert(
            410,
            FakeProcess {
                start: 150,
                environment: Default::default(),
                ..tool
            },
        );
        assert!(snapshot.environment_var(410, "CODEX_THREAD_ID").is_some());
        assert_ne!(target(410), codex);
    }

    // testDirectCodexResolutionUsesThePeerThreadEnvironment and
    // test_codex_caller_resolves_from_environment_below_trusted_ancestor.
    #[test]
    fn a_codex_command_is_its_thread_even_inside_claude() {
        let world = world();
        // Codex runs inside the Claude session's shell and holds its lock.
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                open_files: vec![PathBuf::from(format!(
                    "/Users/me/.codex/thread-writer-locks/{THREAD}.lock"
                ))],
                ..process(310, 130)
            },
        );
        world.table.insert(
            410,
            FakeProcess {
                environment: [("CODEX_THREAD_ID".to_string(), THREAD.to_string())].into(),
                ..process(400, 140)
            },
        );
        assert_eq!(
            target_of(&world, 410),
            Some(Target::new(SessionKind::Codex, THREAD))
        );
        assert_eq!(world.sessions.caller(410).unwrap().title, "Codex session");
        // A forged thread id is refused, never resolved to the outer
        // Claude session.
        world.table.insert(
            410,
            FakeProcess {
                environment: [(
                    "CODEX_THREAD_ID".to_string(),
                    "019a0000-0000-7000-8000-00000000ffff".to_string(),
                )]
                .into(),
                ..process(400, 140)
            },
        );
        assert_eq!(target_of(&world, 410), None);
    }

    // testCodexPeerResolutionFindsOnlyATrustedResumeAncestor and the
    // nearest-session rule: a Codex never lends a caller an outer identity.
    #[test]
    fn the_walk_ends_at_the_first_codex() {
        let world = world();
        let held = PathBuf::from(format!(
            "/Users/me/.codex/thread-writer-locks/{THREAD}.lock"
        ));
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "resume".into(), THREAD.into()],
                open_files: vec![held.clone()],
                ..process(310, 130)
            },
        );
        world.table.insert(410, process(400, 140));
        assert_eq!(
            target_of(&world, 410),
            Some(Target::new(SessionKind::Codex, THREAD))
        );
        // `resume <thread>` without that thread's writer lock names nobody,
        // and the walk still never passes on to the outer session.
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "resume".into(), THREAD.into()],
                ..process(310, 130)
            },
        );
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::Unattributed)
        ));
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "resume".into(), THREAD.into()],
                open_files: vec![PathBuf::from(
                    "/Users/me/.codex/thread-writer-locks/22222222-2222-4222-8222-222222222222.lock",
                )],
                ..process(310, 130)
            },
        );
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::Unattributed)
        ));
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into()],
                ..process(310, 130)
            },
        );
        assert_eq!(target_of(&world, 410), None);
        // An untrusted binary named codex is just a process.
        world.table.trusted_codex.lock().unwrap().clear();
        assert_eq!(
            target_of(&world, 410),
            Some(Target::new(SessionKind::ClaudeTerminal, CLAUDE))
        );
        // Outside every other agent, its tools are still under an agent:
        // unattributed, never served as the person.
        world.table.insert(
            400,
            FakeProcess {
                executable: Some(codex_exe()),
                arguments: vec!["codex".into()],
                ..process(1, 130)
            },
        );
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::Unattributed)
        ));
        world.table.insert(
            400,
            FakeProcess {
                executable: Some("/usr/bin/bash".into()),
                ..process(1, 130)
            },
        );
        assert!(matches!(
            world.sessions.caller(410),
            Err(CallerMiss::NotASession)
        ));
    }

    // OutboundTests.testCallerResolutionStaysUnderOneHundredMillisecondsWithLargeFakeTable,
    // testCallerResolutionDoesNotScanUnrelatedProcesses and
    // test_resolution_ignores_a_large_unrelated_process_table_and_is_fast.
    #[test]
    fn resolution_reads_only_the_callers_ancestry() {
        let world = world();
        for pid in 10_000..30_000 {
            world.table.insert(pid, process(1, pid as u64));
        }
        let started = std::time::Instant::now();
        assert!(target_of(&world, 320).is_some());
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn discovery_lists_the_live_claude_session() {
        let world = world();
        let found = world.sessions.sessions();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].target,
            Target::new(SessionKind::ClaudeTerminal, CLAUDE)
        );
        assert_eq!(world.sessions.fleet_owned(&found[0].target), Ok(false));
    }

    /// `/setup/status`'s `auto_activates` is activation's own check: an
    /// `sdk-` Claude session, which activation skips, is never told it joins.
    #[test]
    fn auto_activates_matches_activation_for_an_sdk_session() {
        let world = world();
        {
            let mut processes = world.table.processes.lock().unwrap();
            let claude = processes.get_mut(&300).unwrap();
            claude.arguments = vec!["claude".into()];
            claude.has_terminal = true;
        }
        let session = world.sessions.sessions().remove(0);
        assert!(world.sessions.auto_activates(&session));
        assert_eq!(world.sessions.auto_activation_sessions().len(), 1);

        let registry = world._temp.path().join(".claude/sessions/300.json");
        let mut record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&registry).unwrap()).unwrap();
        record["name"] = "sdk-pipeline".into();
        std::fs::write(&registry, record.to_string()).unwrap();
        assert!(world.sessions.auto_activation_sessions().is_empty());
        assert!(!world.sessions.auto_activates(&session));
    }

    #[test]
    fn auto_activation_only_lists_interactive_non_temporary_sessions() {
        let mut world = world();
        {
            let mut processes = world.table.processes.lock().unwrap();
            let claude = processes.get_mut(&300).unwrap();
            claude.arguments = vec!["claude".into()];
            claude.has_terminal = true;
        }
        assert_eq!(world.sessions.auto_activation_sessions().len(), 1);

        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .arguments = vec!["claude".into(), "-p".into(), "run tests".into()];
        assert!(world.sessions.auto_activation_sessions().is_empty());

        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .arguments = vec!["claude".into(), "--output-format=stream-json".into()];
        assert!(world.sessions.auto_activation_sessions().is_empty());

        {
            let claude = world
                .table
                .processes
                .lock()
                .unwrap()
                .get_mut(&300)
                .unwrap()
                .clone();
            world.table.insert(
                300,
                FakeProcess {
                    arguments: vec!["claude".into()],
                    has_terminal: false,
                    ..claude
                },
            );
        }
        assert!(world.sessions.auto_activation_sessions().is_empty());

        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .has_terminal = true;
        world.sessions.config.auto_activate_excluded_dirs = vec![PathBuf::from("/Users/me")];
        assert!(world.sessions.auto_activation_sessions().is_empty());
    }

    /// A session in a repository the organization makes join is eligible
    /// even in an excluded directory; another repository is not.
    #[test]
    fn a_forced_repository_overrides_the_excluded_directories() {
        let mut world = world();
        {
            let mut processes = world.table.processes.lock().unwrap();
            let claude = processes.get_mut(&300).unwrap();
            claude.arguments = vec!["claude".into()];
            claude.has_terminal = true;
        }
        let repo = world._temp.path().join("work/web");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(
            repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:Acme/Web.git\n",
        )
        .unwrap();
        let registry = world._temp.path().join(".claude/sessions/300.json");
        let mut record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&registry).unwrap()).unwrap();
        record["cwd"] = repo.to_str().unwrap().into();
        std::fs::write(&registry, record.to_string()).unwrap();
        world.sessions.config.auto_activate_excluded_dirs = vec![world._temp.path().join("work")];
        assert!(world.sessions.auto_activation_sessions().is_empty());
        world
            .sessions
            .forced_repositories_from(std::sync::Arc::new(|| vec!["acme/api".into()]));
        assert!(world.sessions.auto_activation_sessions().is_empty());
        world
            .sessions
            .forced_repositories_from(std::sync::Arc::new(|| vec!["acme/*".into()]));
        assert_eq!(world.sessions.auto_activation_sessions().len(), 1);
    }

    // An open Muse session goes on the relay by itself, like a Codex one:
    // discovery already admits only live message-capable sessions, and
    // delivery re-proves each one on every send.
    #[test]
    fn an_open_muse_session_is_auto_activated() {
        let mut world = world();
        let registry = world.sessions.config.muse.registry_dir();
        std::fs::create_dir_all(&registry).unwrap();
        let session = "0199c0de-0000-7000-8000-000000000001";
        std::fs::write(
            registry.join(format!("{session}.json")),
            serde_json::json!({
                "session_id": session,
                "target_eligibility": "message_capable",
                "workspace_label": "proj",
                "process_generation_hint": "pid=510",
            })
            .to_string(),
        )
        .unwrap();
        world.table.insert(
            510,
            FakeProcess {
                parent: 1,
                uid: UID,
                start: 500,
                executable: Some(PathBuf::from("/opt/muse/bin/muse")),
                cwd: Some(PathBuf::from("/Users/me/proj")),
                ..FakeProcess::default()
            },
        );
        let found = world.sessions.auto_activation_sessions();
        assert!(found
            .iter()
            .any(|row| row.target == Target::new(SessionKind::MuseOpen, session)));
        // With the route off, the session is not listed, so there is
        // nothing to activate.
        world.sessions.config.muse_open = false;
        assert!(world
            .sessions
            .auto_activation_sessions()
            .iter()
            .all(|row| row.target.kind != SessionKind::MuseOpen));
    }

    // Paseo starts `muse serve`, which writes no TUI registry record. The
    // session is still a person's chat, so it is auto-activated and named
    // as hosted by Paseo.
    #[test]
    fn a_paseo_muse_serve_is_auto_activated() {
        let world = world();
        let home = world._temp.path();
        let session = "0199c0de-0000-7000-8000-000000000002";
        let agent = "b90723ba-d4a3-4a9e-986d-a08ee7400fc4";
        // Outside the temp roots auto-activation excludes. A temp directory
        // is `/tmp` on Linux and would hide this session.
        let cwd = "/Users/me/proj".to_string();
        let log = home
            .join(".local/share/muse/sessions/2026/10/11")
            .join(session);
        std::fs::create_dir_all(&log).unwrap();
        std::fs::write(log.join("session.jsonl"), "{}\n").unwrap();
        let record = home.join("paseo/agents/proj").join(format!("{agent}.json"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(
            &record,
            serde_json::json!({
                "provider": "muse",
                "cwd": cwd,
                "title": "paseo muse",
                "runtimeInfo": {"sessionId": session},
                "persistence": {"sessionId": session},
            })
            .to_string(),
        )
        .unwrap();
        let helper = "/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper";
        world.table.insert(
            10,
            FakeProcess {
                parent: 1,
                uid: UID,
                start: 1,
                executable: Some(helper.into()),
                ..FakeProcess::default()
            },
        );
        world.table.insert(
            520,
            FakeProcess {
                parent: 10,
                uid: UID,
                start: 2,
                executable: Some(PathBuf::from("/opt/muse/bin/muse")),
                arguments: vec!["muse".into(), "serve".into(), "--trust-workspace".into()],
                cwd: Some(PathBuf::from(&cwd)),
                environment: HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        home.join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), cwd.clone()),
                    ("HOME".into(), home.display().to_string()),
                ]),
                ..FakeProcess::default()
            },
        );
        let found = world.sessions.auto_activation_sessions();
        let row = found
            .iter()
            .find(|row| row.target == Target::new(SessionKind::MuseOpen, session))
            .expect("paseo muse session");
        assert_eq!(row.host.as_deref(), Some("paseo"));
        assert_eq!(row.title, "paseo muse");
        assert_eq!(row.directory.as_deref(), Some(cwd.as_str()));
        assert!(row.live);
    }

    // The serve process's own store is enough. The probe's Muse directory
    // does not exist here. The answer is read from the process store while
    // the process is open and after it exits.
    #[test]
    fn a_paseo_muse_serve_in_another_store_is_listed_and_answered_from_there() {
        let world = world();
        let session = "0199c0de-0000-7000-8000-000000000003";
        let data = tempfile::tempdir().unwrap();
        host_paseo_muse(&world, session, data.path(), Some("/Users/me/proj"));
        assert!(!world.sessions.config.muse.data_dir.exists());
        let target = Target::new(SessionKind::MuseOpen, session);
        let row = world
            .sessions
            .auto_activation_sessions()
            .into_iter()
            .find(|row| row.target == target)
            .expect("paseo muse session");
        assert!(row.live);
        assert_eq!(row.host.as_deref(), Some("paseo"));
        assert_eq!(row.directory.as_deref(), Some("/Users/me/proj"));
        let open = crate::relay::muse::open_session(
            &world.sessions.config.muse,
            &*world.table,
            UID,
            session,
        )
        .expect("open");
        assert_eq!(open.store.data_dir, data.path().join("muse"));
        let body = "[via Agent Relay — from @a to @b · message 1 · ref 0123456789ab]\nhello";
        let log = open
            .store
            .data_dir
            .join("sessions/2026/10/11")
            .join(session);
        std::fs::create_dir_all(&log).unwrap();
        let line = |event: serde_json::Value| {
            serde_json::json!({
                "record_type": "event",
                "payload": {"kind": "run", "run_id": "run-1", "event": event}
            })
            .to_string()
        };
        std::fs::write(
            log.join("session.jsonl"),
            [
                line(serde_json::json!({
                    "kind": "inbox_item_drained",
                    "drain_target_run_stream": {"kind": "run", "id": "run-1"},
                    "delivery_snapshot": {
                        "body": body,
                        "source": {"sender_session_id": "courier-1", "message_id": "muse-msg-1"}
                    }
                })),
                line(serde_json::json!({
                    "kind": "assistant_message_committed",
                    "text": "42"
                })),
                line(serde_json::json!({"kind": "terminal", "terminal": "completed"})),
            ]
            .join("\n"),
        )
        .unwrap();
        assert!(crate::relay::muse::final_answer(
            &world.sessions.config.muse,
            session,
            "0123456789ab"
        )
        .is_none());
        let mut config = world.sessions.config.clone();
        let journal = world
            ._temp
            .path()
            .join("existing-muse-sessions")
            .join("journal");
        config.existing_muse_journal = Some(journal.clone());
        let injector = LocalInjector::new(
            config,
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert_eq!(
            injector.final_answer(&target, "0123456789ab").as_deref(),
            Some("42")
        );
        let remembered = journal.with_file_name("stores").join(session);
        assert_eq!(
            std::fs::read_to_string(&remembered).unwrap(),
            open.store.data_dir.display().to_string()
        );
        world.table.remove(521);
        assert_eq!(
            injector.final_answer(&target, "0123456789ab").as_deref(),
            Some("42")
        );
        // Without the remembered store, the probe store has no log.
        std::fs::remove_file(&remembered).unwrap();
        assert!(injector.final_answer(&target, "0123456789ab").is_none());
        // A delivery remembers the store the same way. The first answer
        // read can be after the serve process has exited.
        crate::relay::muse::remember_store(&journal, session, &open.store);
        assert_eq!(
            injector.final_answer(&target, "0123456789ab").as_deref(),
            Some("42")
        );
        // The process log exists but its turn has not ended, so the probe
        // store's finished answer is not used.
        std::fs::write(
            log.join("session.jsonl"),
            [
                line(serde_json::json!({
                    "kind": "inbox_item_drained",
                    "drain_target_run_stream": {"kind": "run", "id": "run-1"},
                    "delivery_snapshot": {
                        "body": body,
                        "source": {"sender_session_id": "courier-1", "message_id": "muse-msg-1"}
                    }
                })),
                line(serde_json::json!({
                    "kind": "assistant_message_committed",
                    "text": "42"
                })),
            ]
            .join("\n"),
        )
        .unwrap();
        let probe_log = world
            .sessions
            .config
            .muse
            .data_dir
            .join("sessions/2026/10/11")
            .join(session);
        std::fs::create_dir_all(&probe_log).unwrap();
        std::fs::write(
            probe_log.join("session.jsonl"),
            [
                line(serde_json::json!({
                    "kind": "inbox_item_drained",
                    "drain_target_run_stream": {"kind": "run", "id": "run-1"},
                    "delivery_snapshot": {
                        "body": body,
                        "source": {"sender_session_id": "courier-1", "message_id": "muse-msg-1"}
                    }
                })),
                line(serde_json::json!({
                    "kind": "assistant_message_committed",
                    "text": "from-probe"
                })),
                line(serde_json::json!({"kind": "terminal", "terminal": "completed"})),
            ]
            .join("\n"),
        )
        .unwrap();
        assert!(injector.final_answer(&target, "0123456789ab").is_none());
    }

    // No kernel working directory: the row is not live, so it is not added
    // on its own, and a message already addressed to it retries.
    #[test]
    fn a_paseo_muse_serve_without_a_kernel_workspace_is_not_activated() {
        let world = world();
        let session = "0199c0de-0000-7000-8000-000000000004";
        let data = tempfile::tempdir().unwrap();
        host_paseo_muse(&world, session, data.path(), None);
        let target = Target::new(SessionKind::MuseOpen, session);
        let row = world
            .sessions
            .sessions()
            .into_iter()
            .find(|row| row.target == target)
            .expect("listed");
        assert!(!row.live);
        assert_eq!(row.directory, None);
        assert!(world
            .sessions
            .auto_activation_sessions()
            .iter()
            .all(|row| row.target != target));
        let mut config = world.sessions.config.clone();
        config.existing_muse_journal = Some(world._temp.path().join("journal"));
        let injector = LocalInjector::new(
            config,
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert_eq!(
            injector.inject_registered(&muse_registration(session), "d-1", "m-1", "hi"),
            InjectOutcome::Retry("This Muse session's workspace is unavailable.".into())
        );
    }

    fn host_paseo_muse(world: &World, session: &str, data_home: &Path, cwd: Option<&str>) {
        let agent = "b90723ba-d4a3-4a9e-986d-a08ee7400fc4";
        let recorded = "/Users/me/proj";
        let log = data_home.join("muse/sessions/2026/10/11").join(session);
        std::fs::create_dir_all(&log).unwrap();
        std::fs::write(log.join("session.jsonl"), "{}\n").unwrap();
        let home = world._temp.path();
        let record = home.join("paseo/agents/proj").join(format!("{agent}.json"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(
            &record,
            serde_json::json!({
                "provider": "muse",
                "cwd": recorded,
                "title": "paseo muse",
                "runtimeInfo": {"sessionId": session},
            })
            .to_string(),
        )
        .unwrap();
        let helper = "/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper";
        world.table.insert(
            10,
            FakeProcess {
                parent: 1,
                uid: UID,
                start: 1,
                executable: Some(helper.into()),
                ..FakeProcess::default()
            },
        );
        world.table.insert(
            521,
            FakeProcess {
                parent: 10,
                uid: UID,
                start: 2,
                executable: Some(PathBuf::from("/opt/muse/bin/muse")),
                arguments: vec!["muse".into(), "serve".into()],
                cwd: cwd.map(PathBuf::from),
                environment: HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        home.join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), recorded.into()),
                    ("XDG_DATA_HOME".into(), data_home.display().to_string()),
                    ("HOME".into(), home.display().to_string()),
                ]),
                ..FakeProcess::default()
            },
        );
    }

    fn muse_registration(session: &str) -> crate::relay::store::Registration {
        serde_json::from_value(serde_json::json!({
            "name": "muse-agent",
            "agentID": "agent-muse",
            "target": {"kind": "muse-open", "id": session},
            "baseURL": "https://cast.agentrelay.com",
            "registeredAt": "2026-10-11T00:00:00Z",
            "routeBinding": format!("muse-open:{session}")
        }))
        .unwrap()
    }

    // A Conductor chat is a stream-json Agent SDK run with no terminal, like
    // automation, but a person types in it: it is auto-activated when it is
    // in a Conductor workspace and Conductor's sidecar started it.
    #[test]
    fn a_claude_chat_conductor_runs_is_auto_activated() {
        let world = world();
        let home = world._temp.path();
        std::fs::write(
            home.join(".claude/sessions/300.json"),
            serde_json::json!({
                "sessionId": CLAUDE, "pid": 300, "procStart": "100", "peerProtocol": 1,
                "messagingSocketPath": home.join("peer.sock"),
                "cwd": "/Users/me/conductor/workspaces/api/ankara", "name": "ankara-01",
            })
            .to_string(),
        )
        .unwrap();
        let runtime = PathBuf::from(
            "/Users/me/Library/Application Support/com.conductor.app/bin/.internal/conductor-runtime",
        );
        let sdk_run = |parent| FakeProcess {
            arguments: vec![
                "claude".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--input-format".into(),
                "stream-json".into(),
            ],
            has_terminal: false,
            ..process(parent, 100)
        };
        // The same run outside Conductor is automation.
        world.table.insert(300, sdk_run(1));
        assert!(world.sessions.auto_activation_sessions().is_empty());
        // Below Conductor's runtime, but not its sidecar.
        world.table.insert(
            290,
            FakeProcess {
                executable: Some(runtime.clone()),
                arguments: vec![runtime.display().to_string(), "logger".into()],
                ..process(1, 90)
            },
        );
        world.table.insert(300, sdk_run(290));
        assert!(world.sessions.auto_activation_sessions().is_empty());
        // Started by the sidecar, through a launcher script that exec'd.
        world.table.insert(
            290,
            FakeProcess {
                executable: Some(runtime.clone()),
                arguments: vec![runtime.display().to_string(), "sidecar".into()],
                ..process(1, 90)
            },
        );
        let found = world.sessions.auto_activation_sessions();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].target,
            Target::new(SessionKind::ClaudeTerminal, CLAUDE)
        );
        // Review on #382: a `claude -p` the chat runs from its shell has the
        // same workspace and reaches the sidecar only through the chat.
        let nested = "22222222-3333-4444-5555-666666666666";
        std::fs::write(
            home.join(".claude/sessions/400.json"),
            serde_json::json!({
                "sessionId": nested, "pid": 400, "procStart": "140", "peerProtocol": 1,
                "messagingSocketPath": home.join("nested.sock"),
                "cwd": "/Users/me/conductor/workspaces/api/ankara",
            })
            .to_string(),
        )
        .unwrap();
        world.table.insert(390, process(300, 130));
        world.table.insert(
            400,
            FakeProcess {
                arguments: vec!["claude".into(), "-p".into(), "summarize".into()],
                ..process(390, 140)
            },
        );
        let found = world.sessions.auto_activation_sessions();
        assert_eq!(
            found
                .iter()
                .map(|s| s.target.id.as_str())
                .collect::<Vec<_>>(),
            [CLAUDE],
            "only the chat, not the run it started"
        );
        std::fs::remove_file(home.join(".claude/sessions/400.json")).unwrap();
        // A sidecar run outside a Conductor workspace is not a chat.
        std::fs::write(
            home.join(".claude/sessions/300.json"),
            serde_json::json!({
                "sessionId": CLAUDE, "pid": 300, "procStart": "100", "peerProtocol": 1,
                "messagingSocketPath": home.join("peer.sock"), "cwd": "/Users/me/api",
            })
            .to_string(),
        )
        .unwrap();
        assert!(world.sessions.auto_activation_sessions().is_empty());
    }

    #[test]
    fn a_top_level_claude_chat_paseo_runs_is_hosted_and_auto_activated() {
        let world = world();
        let home = world._temp.path();
        std::fs::write(
            home.join(".claude/sessions/300.json"),
            serde_json::json!({
                "sessionId": CLAUDE, "pid": 300, "procStart": "100", "peerProtocol": 1,
                "messagingSocketPath": home.join("peer.sock"),
                "cwd": "/Users/me/api", "name": "api",
            })
            .to_string(),
        )
        .unwrap();
        let helper = PathBuf::from(
            "/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper",
        );
        world.table.insert(
            280,
            FakeProcess {
                executable: Some(helper),
                ..process(1, 80)
            },
        );
        world.table.insert(290, process(280, 90));
        world.table.insert(
            300,
            FakeProcess {
                arguments: vec![
                    "claude".into(),
                    "--output-format".into(),
                    "stream-json".into(),
                    "--input-format".into(),
                    "stream-json".into(),
                ],
                has_terminal: false,
                ..process(290, 100)
            },
        );

        let listed = world.sessions.sessions();
        let chat = listed
            .iter()
            .find(|session| session.target.id == CLAUDE)
            .unwrap();
        assert_eq!(chat.host.as_deref(), Some("paseo"));
        let activated = world.sessions.auto_activation_sessions();
        assert_eq!(activated.len(), 1);
        assert_eq!(activated[0].target.id, CLAUDE);

        // A structured Claude run below the chat is the chat's automation,
        // not another Paseo chat.
        let nested = "22222222-3333-4444-5555-666666666666";
        std::fs::write(
            home.join(".claude/sessions/400.json"),
            serde_json::json!({
                "sessionId": nested, "pid": 400, "procStart": "140", "peerProtocol": 1,
                "messagingSocketPath": home.join("nested.sock"), "cwd": "/Users/me/api",
            })
            .to_string(),
        )
        .unwrap();
        world.table.insert(390, process(300, 130));
        world.table.insert(
            400,
            FakeProcess {
                arguments: vec!["claude".into(), "-p".into(), "summarize".into()],
                ..process(390, 140)
            },
        );
        let activated = world.sessions.auto_activation_sessions();
        assert_eq!(
            activated
                .iter()
                .map(|session| session.target.id.as_str())
                .collect::<Vec<_>>(),
            [CLAUDE]
        );
        let listed = world.sessions.sessions();
        assert_eq!(
            listed
                .iter()
                .find(|session| session.target.id == nested)
                .and_then(|session| session.host.as_deref()),
            None
        );
    }

    #[test]
    fn a_claude_app_chat_is_auto_activated_like_a_terminal() {
        let world = world();
        let home = world._temp.path();
        let record = |entrypoint: &str| {
            serde_json::json!({
                "sessionId": CLAUDE, "pid": 300, "procStart": "100", "peerProtocol": 1,
                "messagingSocketPath": home.join("peer.sock"),
                "cwd": "/Users/me/api", "name": "Ping",
                "kind": "interactive", "entrypoint": entrypoint,
            })
            .to_string()
        };
        let app = PathBuf::from("/Applications/Claude.app/Contents/MacOS/Claude");
        world.table.insert(
            280,
            FakeProcess {
                executable: Some(app),
                ..process(1, 80)
            },
        );
        world.table.insert(290, process(280, 90));
        world.table.insert(
            300,
            FakeProcess {
                arguments: vec![
                    "claude".into(),
                    "--output-format".into(),
                    "stream-json".into(),
                    "--input-format".into(),
                    "stream-json".into(),
                ],
                has_terminal: false,
                ..process(290, 100)
            },
        );

        // Another structured run under the app is not a chat.
        std::fs::write(home.join(".claude/sessions/300.json"), record("sdk-ts")).unwrap();
        assert!(world.sessions.auto_activation_sessions().is_empty());

        std::fs::write(
            home.join(".claude/sessions/300.json"),
            record(crate::relay::claude::app::ENTRYPOINT),
        )
        .unwrap();
        let activated = world.sessions.auto_activation_sessions();
        assert_eq!(activated.len(), 1);
        assert_eq!(activated[0].target.id, CLAUDE);

        // A `claude -p` the chat runs from its tools stays automation.
        let nested = "22222222-3333-4444-5555-666666666666";
        std::fs::write(
            home.join(".claude/sessions/400.json"),
            serde_json::json!({
                "sessionId": nested, "pid": 400, "procStart": "140", "peerProtocol": 1,
                "messagingSocketPath": home.join("nested.sock"), "cwd": "/Users/me/api",
                "kind": "interactive", "entrypoint": crate::relay::claude::app::ENTRYPOINT,
            })
            .to_string(),
        )
        .unwrap();
        world.table.insert(390, process(300, 130));
        world.table.insert(
            400,
            FakeProcess {
                arguments: vec!["claude".into(), "-p".into(), "summarize".into()],
                ..process(390, 140)
            },
        );
        let activated = world.sessions.auto_activation_sessions();
        assert_eq!(
            activated
                .iter()
                .map(|session| session.target.id.as_str())
                .collect::<Vec<_>>(),
            [CLAUDE]
        );
    }

    #[test]
    fn configured_auto_activation_roots_replace_the_temp_defaults() {
        let env = |key: &str| {
            (key == "AGENT_RELAY_AUTO_ACTIVATE_EXCLUDED_DIRS")
                .then(|| "/builds:/scratch".to_string())
        };
        let config = LocalConfig::from_env(&env, Path::new("/Users/me"));
        assert_eq!(
            config.auto_activate_excluded_dirs,
            [PathBuf::from("/builds"), PathBuf::from("/scratch")]
        );
        assert!(is_under(
            Path::new("/builds/team/project"),
            &config.auto_activate_excluded_dirs
        ));
        assert!(!is_under(
            Path::new("/tmp/project"),
            &config.auto_activate_excluded_dirs
        ));
    }

    #[test]
    fn a_confirmed_codex_rename_survives_discovery_database_failure() {
        let world = world();
        let home = &world.sessions.config.codex.home;
        std::fs::create_dir_all(home).unwrap();
        let path = home.join("state_5.sqlite");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(&format!(
            "create table threads (id text, title text, cwd text, archived integer, source text, updated_at integer);
             insert into threads values ('{THREAD}', 'Old title', '/p', 0, 'cli', 1790000000);"
        )).unwrap();
        drop(db);
        let title = || {
            world
                .sessions
                .sessions()
                .into_iter()
                .find(|session| session.target == Target::new(SessionKind::Codex, THREAD))
                .unwrap()
                .title
        };
        assert_eq!(title(), "Old title");
        assert!(world
            .sessions
            .set_codex_title(THREAD, || Err("Provider refused".into()))
            .is_err());
        assert_eq!(
            title(),
            "Old title",
            "a refused native write changes no cache"
        );
        world
            .sessions
            .set_codex_title(THREAD, || {
                let db = rusqlite::Connection::open(&path).unwrap();
                db.execute(
                    "update threads set title = 'Confirmed title' where id = ?1",
                    [THREAD],
                )
                .unwrap();
                Ok("Confirmed title".into())
            })
            .unwrap();
        // No discovery pass refreshed the cache between acknowledgement and
        // the database becoming unreadable; fallback must retain the rename.
        std::fs::write(&path, b"not a database").unwrap();
        assert_eq!(title(), "Confirmed title");
        assert!(world
            .sessions
            .discover_partition(SessionPartition::Codex)
            .is_none());
        assert!(
            world
                .sessions
                .find_session(&Target::new(SessionKind::Codex, THREAD))
                .is_none(),
            "a retained renamed row is not fresh registration authority"
        );
        assert_eq!(
            title(),
            "Confirmed title",
            "failed fresh lookups retain presentation"
        );
    }

    // Review: while Codex holds its database, its threads stay listed.
    #[test]
    fn codex_threads_survive_an_unreadable_database() {
        let world = world();
        let codex_home = world.sessions.config.codex.home.clone();
        std::fs::create_dir_all(&codex_home).unwrap();
        let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        db.execute_batch(&format!(
            "create table threads (id text, title text, cwd text, archived integer, source text, updated_at integer);
             insert into threads values ('{THREAD}', 'Fix tests', '/p', 0, 'cli', 1790000000);"
        ))
        .unwrap();
        drop(db);
        let listed = |world: &World| {
            world
                .sessions
                .sessions()
                .into_iter()
                .filter(|s| s.target.kind == SessionKind::Codex)
                .count()
        };
        assert_eq!(listed(&world), 1);
        assert_eq!(
            world
                .sessions
                .discover_partition(SessionPartition::Codex)
                .unwrap()
                .len(),
            1
        );
        std::fs::write(codex_home.join("state_5.sqlite"), b"not a database").unwrap();
        assert_eq!(listed(&world), 1, "the last list stands");
        assert_eq!(
            world.sessions.discover_partition(SessionPartition::Codex),
            None,
            "presentation distinguishes unavailable from an authoritative empty provider"
        );
        assert!(
            world
                .sessions
                .find_session(&Target::new(SessionKind::Codex, THREAD))
                .is_none(),
            "explicit registration cannot reuse the retained Codex authority"
        );
    }

    #[test]
    fn provider_partitions_preserve_the_full_discoverys_rows_and_filters() {
        let world = world();
        seed_codex_thread(&world.sessions.config.codex.home, THREAD);
        let mut whole = world.sessions.sessions();
        world.sessions.refresh_presentation_authority();
        let mut partitioned = world.sessions.filter_presentation(
            world
                .sessions
                .presentation_partitions()
                .into_iter()
                .flat_map(|partition| world.sessions.discover_partition(partition).unwrap())
                .collect(),
        );
        whole.sort_by_key(|row| row.target.key());
        partitioned.sort_by_key(|row| row.target.key());
        assert_eq!(partitioned, whole);
        assert!(partitioned
            .iter()
            .any(|row| row.target == Target::new(SessionKind::ClaudeTerminal, CLAUDE)));
        assert!(partitioned
            .iter()
            .any(|row| row.target == Target::new(SessionKind::Codex, THREAD)));
    }

    // Review: a Codex thread has one spelling, whatever the database holds.
    #[test]
    fn codex_thread_ids_are_lowercase_in_targets() {
        let world = world();
        let codex_home = world.sessions.config.codex.home.clone();
        std::fs::create_dir_all(&codex_home).unwrap();
        let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        db.execute_batch(&format!(
            "create table threads (id text, title text, cwd text, archived integer, source text, updated_at integer);
             insert into threads values ('{}', 'Fix tests', '/p', 0, 'cli', 1790000000);",
            THREAD.to_uppercase()
        ))
        .unwrap();
        drop(db);
        let codex: Vec<Target> = world
            .sessions
            .sessions()
            .into_iter()
            .map(|s| s.target)
            .filter(|t| t.kind == SessionKind::Codex)
            .collect();
        assert_eq!(codex, vec![Target::new(SessionKind::Codex, THREAD)]);
    }

    /// `world()` with the already-open Grok route on, as
    /// `AGENT_RELAY_ENABLE_EXISTING_GROK=1` sets it.
    fn grok_world() -> World {
        let mut world = world();
        let relay = world._temp.path().join("relay");
        world.sessions.config.existing_grok = Some(enablement::Paths {
            bindings: relay.join("grok-bindings"),
            journal: relay.join("grok-journal"),
        });
        world
    }

    fn existing_grok_paths(world: &World) -> enablement::Paths {
        world
            .sessions
            .config
            .existing_grok
            .clone()
            .expect("route on in tests")
    }

    fn grok_binding(session: &str) -> crate::relay::existing_session::Binding {
        use crate::relay::existing_session::{grok, Binding, Provider, Transport};
        let mut binding = Binding {
            provider: Provider::Grok,
            transport: Transport::Acp,
            workspace_id: "workspace-1".into(),
            session_id: session.into(),
            endpoint_id: String::new(),
            owner_id: "owner-1".into(),
            credential_reference: String::new(),
            owner_uid: UID,
            auth_id: String::new(),
            protocol_id: String::new(),
            cwd: PathBuf::from("/tmp/grok-enable/workdir"),
            model_id: "grok-4.7".into(),
            agent_version: "1.0.46".into(),
            executable: PathBuf::from("/tmp/grok-enable/grok"),
            leader_pid: 4242,
            leader_start: 100,
            socket_path: PathBuf::from("/tmp/grok-enable/leader.sock"),
            socket_device: 1,
            socket_inode: 7,
        };
        binding.credential_reference = grok::existing_reference(&binding);
        binding
    }

    /// An already-open Grok leader the kernel checks can prove: this test
    /// process holds a real listening socket and is listed as the leader.
    fn open_grok_leader(
        world: &World,
        session: &str,
    ) -> (
        std::os::unix::net::UnixListener,
        crate::relay::existing_session::Binding,
    ) {
        open_grok_leader_running(world, session, std::env::current_exe().unwrap())
    }

    fn open_grok_leader_running(
        world: &World,
        session: &str,
        executable: PathBuf,
    ) -> (
        std::os::unix::net::UnixListener,
        crate::relay::existing_session::Binding,
    ) {
        use std::os::unix::fs::MetadataExt;
        let root = world._temp.path().join("open-grok");
        std::fs::create_dir_all(&root).unwrap();
        // The test binary stands in for Grok's executable.
        world
            .table
            .trusted_grok
            .lock()
            .unwrap()
            .insert(executable.clone());
        let socket_path = root.join("leader.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        let socket = std::fs::symlink_metadata(&socket_path).unwrap();
        let pid = std::process::id() as i32;
        world.table.insert(
            pid,
            FakeProcess {
                parent: 1,
                uid: crate::relay::peer::current_uid(),
                start: 900,
                executable: Some(executable.clone()),
                arguments: vec![
                    "grok".into(),
                    "agent".into(),
                    "leader".into(),
                    "--leader-socket".into(),
                    socket_path.to_string_lossy().into_owned(),
                ],
                ..FakeProcess::default()
            },
        );
        let mut binding = grok_binding(session);
        binding.owner_uid = crate::relay::peer::current_uid();
        binding.cwd = root;
        binding.executable = executable;
        binding.leader_pid = pid;
        binding.leader_start = 900;
        binding.socket_device = socket.dev();
        binding.socket_inode = socket.ino();
        binding.socket_path = socket_path;
        binding.credential_reference =
            crate::relay::existing_session::grok::existing_reference(&binding);
        (listener, binding)
    }

    /// A `grok-open` agent pinned to the binding whose reference is `pinned`.
    fn grok_registration(session: &str, pinned: &str) -> crate::relay::store::Registration {
        serde_json::from_value(serde_json::json!({
            "name": "grok-agent",
            "agentID": "agent-grok",
            "target": {"kind": "grok-open", "id": session},
            "baseURL": "https://cast.agentrelay.com",
            "registeredAt": "2026-10-05T00:00:00Z",
            "routeBinding": pinned
        }))
        .unwrap()
    }

    #[test]
    fn the_already_open_grok_route_is_on_unless_its_own_flag_is_zero() {
        let app = Path::new("/Users/me/Library/Application Support/Agent Relay");
        // `from_env` leaves the route to `plugins_with`, which has the app
        // data directory.
        assert_eq!(
            LocalConfig::from_env(&|_| None, Path::new("/Users/me")).existing_grok,
            None
        );
        // Only an exact `0` turns the route off; the managed route's flag
        // does not touch it.
        let off = |key: &str| (key == enablement::ENABLE).then(|| "0".into());
        assert_eq!(enablement::Paths::from_env(&off, app), None);
        let managed_off =
            |key: &str| (key == "AGENT_RELAY_ENABLE_MANAGED_GROK").then(|| "0".into());
        assert!(enablement::Paths::from_env(&managed_off, app).is_some());
        let truthy = |key: &str| (key == enablement::ENABLE).then(|| "true".into());
        assert!(enablement::Paths::from_env(&truthy, app).is_some());
        let on = |key: &str| (key == enablement::ENABLE).then(|| "1".into());
        assert_eq!(
            enablement::Paths::from_env(&|_| None, app),
            enablement::Paths::from_env(&on, app)
        );
        // Never under the agent-relay CLI's own home, which is read-only here.
        assert_eq!(
            enablement::Paths::from_env(&on, app),
            Some(enablement::Paths {
                bindings: app.join("existing-grok-sessions/bindings"),
                journal: app.join("existing-grok-sessions/journal"),
            })
        );
    }

    #[test]
    fn bound_grok_discovery_rereads_native_titles_from_the_leaders_home() {
        use crate::relay::existing_session::grok::ExistingLeaderAuthority;
        let mut world = grok_world();
        world.sessions.config.uid = crate::relay::peer::current_uid();
        let id = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let (_listener, binding) = open_grok_leader(&world, id);
        let native = crate::relay::grok::GrokConfig {
            home: world._temp.path().join("custom-grok-home"),
        };
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&binding.leader_pid)
            .unwrap()
            .environment
            .insert("GROK_HOME".into(), native.home.display().to_string());
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        registry
            .register(&binding, &ExistingLeaderAuthority::new(world.table.clone()))
            .unwrap();
        let dir = native.session_dir(binding.cwd.to_str().unwrap(), id);
        std::fs::create_dir_all(&dir).unwrap();
        // Relay's default store must not supply a different session's title.
        let wrong = world
            .sessions
            .config
            .grok
            .session_dir(binding.cwd.to_str().unwrap(), id);
        std::fs::create_dir_all(&wrong).unwrap();
        std::fs::write(
            wrong.join("summary.json"),
            r#"{"generated_title":"Wrong home"}"#,
        )
        .unwrap();
        for title in [
            "Renamed in Relay".to_string(),
            "x".repeat(200),
            "Changed in Grok".into(),
        ] {
            std::fs::write(
                dir.join("summary.json"),
                serde_json::json!({
                    "info":{"id":id,"cwd":binding.cwd}, "generated_title":title,
                })
                .to_string(),
            )
            .unwrap();
            let found = world
                .sessions
                .sessions()
                .into_iter()
                .find(|row| row.target.id == id)
                .unwrap();
            assert_eq!(found.title, title);
        }
        std::fs::remove_file(dir.join("summary.json")).unwrap();
        let found = world
            .sessions
            .sessions()
            .into_iter()
            .find(|row| row.target.id == id)
            .unwrap();
        assert_eq!(found.title, format!("Grok {}", binding.model_id));
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&binding.leader_pid)
            .unwrap()
            .start += 1;
        assert!(crate::relay::grok::binding_title(&binding, &*world.table).is_none());
    }

    #[test]
    fn an_unproved_grok_binding_is_hidden_and_kept_while_its_leader_may_live() {
        use crate::relay::existing_session::grok::Authority;
        use crate::relay::existing_session::Binding;
        struct Yes;
        impl Authority for Yes {
            fn verify(&self, _: &Binding) -> bool {
                true
            }
        }
        let world = grok_world();
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        registry.register(&grok_binding(session), &Yes).unwrap();
        let listed = world
            .sessions
            .sessions()
            .into_iter()
            .any(|found| found.target.kind == SessionKind::GrokOpen);
        assert!(!listed);
        // Its leader is not proven gone, so the binding is kept, not deleted.
        assert!(registry.proved_binding(session, &Yes).unwrap().is_some());
    }

    // A session whose own leader stopped keeps its stored binding, which no
    // longer proves. Another leader of this user makes its row live, but
    // delivery rebinds only once the old leader is proven dead; until then it
    // waits, so the session is not activated. Once that leader is proven dead
    // (as after Grok restarts it), delivery rebinds and it is activated again.
    #[test]
    fn a_grok_session_whose_bound_leader_stopped_is_auto_activated_only_once_it_can_rebind() {
        use crate::relay::existing_session::grok::Authority;
        use crate::relay::existing_session::Binding;
        use crate::relay::process::FakeProcess;
        struct Yes;
        impl Authority for Yes {
            fn verify(&self, _: &Binding) -> bool {
                true
            }
        }
        let world = grok_world();
        let session = "01a1136e-00f9-7d10-ba21-5579ce7a4d08";
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        // Bound to leader 4242, which is not running, so the binding no
        // longer proves.
        registry.register(&grok_binding(session), &Yes).unwrap();
        let grok_home = &world.sessions.config.grok.home;
        std::fs::create_dir_all(grok_home).unwrap();
        std::fs::write(
            grok_home.join("active_sessions.json"),
            serde_json::json!([{"session_id": session, "pid": 400, "cwd": "/Users/me/api"}])
                .to_string(),
        )
        .unwrap();
        world.table.insert(
            400,
            FakeProcess {
                uid: UID,
                start: 400,
                executable: Some("/Users/me/.grok/bin/grok".into()),
                ..FakeProcess::default()
            },
        );
        // An unrelated leader of this user runs.
        world.table.insert(
            500,
            FakeProcess {
                uid: UID,
                start: 500,
                arguments: ["grok", "agent", "leader", "--no-exit-on-disconnect"]
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                environment: [("HOME".to_string(), "/Users/me".to_string())]
                    .into_iter()
                    .collect(),
                ..FakeProcess::default()
            },
        );
        let row = world
            .sessions
            .sessions()
            .into_iter()
            .find(|found| found.target.kind == SessionKind::GrokOpen && found.target.id == session)
            .expect("listed from Grok's registry");
        assert!(row.live, "another leader makes the row live");
        let activated = world
            .sessions
            .auto_activation_sessions()
            .into_iter()
            .any(|found| found.target.kind == SessionKind::GrokOpen);
        assert!(
            !activated,
            "its leader is not proven dead, so delivery cannot rebind"
        );
        // Grok restarted its leader: pid 4242 now runs another process, so the
        // bound leader is proven dead and delivery rebinds to the running one.
        world.table.insert(
            4242,
            FakeProcess {
                uid: UID,
                start: 999,
                ..FakeProcess::default()
            },
        );
        let activated = world
            .sessions
            .auto_activation_sessions()
            .into_iter()
            .any(|found| found.target.kind == SessionKind::GrokOpen);
        assert!(activated, "its leader is proven dead, so delivery rebinds");
    }

    // An open Grok TUI is auto-activated only while a leader of this user
    // runs, the one route into it; with no leader it is listed but left off.
    #[test]
    fn an_open_grok_session_is_auto_activated_only_while_its_leader_runs() {
        use crate::relay::process::FakeProcess;
        let world = grok_world();
        let grok_home = &world.sessions.config.grok.home;
        std::fs::create_dir_all(grok_home).unwrap();
        let session = "01a1136e-00f9-7d10-ba21-5579ce7a4d08";
        std::fs::write(
            grok_home.join("active_sessions.json"),
            serde_json::json!([{"session_id": session, "pid": 400, "cwd": "/Users/me/api"}])
                .to_string(),
        )
        .unwrap();
        world.table.insert(
            400,
            FakeProcess {
                uid: UID,
                start: 400,
                executable: Some("/Users/me/.grok/bin/grok".into()),
                ..FakeProcess::default()
            },
        );
        let grok_rows = |world: &World| {
            world
                .sessions
                .auto_activation_sessions()
                .into_iter()
                .filter(|found| found.target.kind == SessionKind::GrokOpen)
                .count()
        };
        assert_eq!(
            grok_rows(&world),
            0,
            "no leader runs, so nothing can reach it"
        );
        world.table.insert(
            500,
            FakeProcess {
                uid: UID,
                start: 500,
                arguments: ["grok", "agent", "leader", "--no-exit-on-disconnect"]
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                environment: [("HOME".to_string(), "/Users/me".to_string())]
                    .into_iter()
                    .collect(),
                ..FakeProcess::default()
            },
        );
        assert_eq!(grok_rows(&world), 1, "its leader runs, so it is activated");
    }

    #[test]
    fn open_grok_tui_sessions_are_listed_from_groks_registry_and_live_only_with_a_leader() {
        use crate::relay::process::FakeProcess;
        let world = grok_world();
        let grok_home = &world.sessions.config.grok.home;
        std::fs::create_dir_all(grok_home).unwrap();
        let session = "01a1136e-00f9-7d10-ba21-5579ce7a4d08";
        let other = "01a1136e-3958-7fe2-ab01-1db35ad55f8f";
        std::fs::write(
            grok_home.join("active_sessions.json"),
            serde_json::json!([
                {"session_id": session, "pid": 400, "cwd": "/Users/me/api"},
                {"session_id": other, "pid": 401, "cwd": "/Users/me/gone"},
            ])
            .to_string(),
        )
        .unwrap();
        world.table.insert(
            400,
            FakeProcess {
                uid: UID,
                start: 400,
                executable: Some("/Users/me/.grok/bin/grok".into()),
                ..FakeProcess::default()
            },
        );
        let rows = |world: &World| -> Vec<DiscoveredSession> {
            world
                .sessions
                .sessions()
                .into_iter()
                .filter(|found| found.target.kind == SessionKind::GrokOpen)
                .collect()
        };
        // No leader runs: the TUI is listed, as unreachable.
        let listed = rows(&world);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].target.id, session);
        assert_eq!(listed[0].title, "api");
        assert_eq!(listed[0].directory.as_deref(), Some("/Users/me/api"));
        assert!(!listed[0].live);
        // The leader Grok spawns for a `--leader` TUI names no socket; it
        // still counts as this user's open leader.
        world.table.insert(
            500,
            FakeProcess {
                uid: UID,
                start: 500,
                arguments: ["grok", "agent", "leader", "--no-exit-on-disconnect"]
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                environment: [("HOME".to_string(), "/Users/me".to_string())]
                    .into_iter()
                    .collect(),
                ..FakeProcess::default()
            },
        );
        assert!(rows(&world)[0].live);
        // A probe-launched leader carries the marker and is not an open one.
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&500)
            .unwrap()
            .environment
            .insert(
                "AGENT_RELAY_MANAGED_SESSION_MARKER".to_string(),
                "x".to_string(),
            );
        assert!(!rows(&world)[0].live);
        // With the route off, Grok's registry is not read at all.
        let mut off = World {
            sessions: LocalSessions::new(world.sessions.config.clone(), world.table.clone()),
            table: world.table.clone(),
            _temp: world._temp,
        };
        off.sessions.config.existing_grok = None;
        assert!(rows(&off).is_empty());
    }

    #[test]
    fn a_pinned_grok_agent_waits_for_a_replaced_leader_while_grok_still_runs_the_session() {
        use crate::relay::existing_session::grok::Authority;
        use crate::relay::existing_session::Binding;
        use crate::relay::process::FakeProcess;
        struct Yes;
        impl Authority for Yes {
            fn verify(&self, _: &Binding) -> bool {
                true
            }
        }
        let world = grok_world();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let binding = grok_binding(session);
        // The leader the binding names was replaced: same pid, new start.
        world.table.insert(
            binding.leader_pid,
            FakeProcess {
                uid: UID,
                start: binding.leader_start + 1,
                ..FakeProcess::default()
            },
        );
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        registry.register(&binding, &Yes).unwrap();
        let grok_home = &world.sessions.config.grok.home;
        std::fs::create_dir_all(grok_home).unwrap();
        let tui = 777;
        world.table.insert(
            tui,
            FakeProcess {
                uid: UID,
                start: 7,
                executable: Some("/Users/me/.grok/bin/grok-1.0.46".into()),
                ..FakeProcess::default()
            },
        );
        let listing = |open: bool| {
            let records = if open {
                serde_json::json!([{"session_id": session, "pid": tui, "cwd": binding.cwd}])
            } else {
                serde_json::json!([])
            };
            std::fs::write(grok_home.join("active_sessions.json"), records.to_string()).unwrap();
        };
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .with_grok_inspect(Arc::new(|_, _| Ok(("grok-4.7".into(), "1.0.46".into()))));
        let target = Target::new(SessionKind::GrokOpen, session);
        let pinned = grok_registration(&target.id, &binding.credential_reference);
        // No new leader yet (and, under the test uid, none that could be
        // proven): the message waits rather than failing for good.
        listing(true);
        assert!(matches!(
            injector.inject_registered(&pinned, "d-1", "m-1", "relay message do-not-log"),
            InjectOutcome::Waiting(_)
        ));
        // Grok no longer runs the session: nothing will rebind it.
        listing(false);
        assert!(matches!(
            injector.inject_registered(&pinned, "d-1", "m-1", "relay message do-not-log"),
            InjectOutcome::Refused(_)
        ));
        // Without a registration there is no pin to follow.
        listing(true);
        assert!(matches!(
            injector.inject(&target, "m-1", "relay message do-not-log"),
            InjectOutcome::Refused(_)
        ));
        // The stored binding was kept for the rebinding, not replaced.
        assert_eq!(registry.stored(session).unwrap(), Some(binding));
    }

    #[test]
    fn the_daemon_refuses_an_unregistered_grok_session() {
        let world = grok_world();
        let routes = Arc::new(SystemCodexRoutes::new(
            world.sessions.config.codex.clone(),
            world.table.clone(),
            UID,
        ));
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(routes),
            ServingPath::default(),
        );
        let target = Target::new(SessionKind::Grok, "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4");
        assert_eq!(
            injector.inject(&target, "m-1", "relay message do-not-log"),
            InjectOutcome::Refused("No verified Grok route for this session.".into())
        );
        // With the route off, main's refusal stands.
        let mut off = world.sessions.config.clone();
        off.existing_grok = None;
        let injector = LocalInjector::new(
            off,
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert_eq!(
            injector.inject(&target, "m-1", "relay message do-not-log"),
            InjectOutcome::Refused("No verified probe-managed route for this session.".into())
        );
        let open = grok_registration(&target.id, "existing:grok:unbound");
        assert_eq!(
            injector.inject_registered(&open, "d-1", "m-1", "relay message do-not-log"),
            InjectOutcome::Refused("No verified Grok route for this session.".into())
        );
    }

    #[test]
    fn an_unreadable_open_registry_hides_managed_grok_rows_like_delivery_refuses_them() {
        use std::os::unix::fs::PermissionsExt;
        let world = grok_world();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let target = Target::new(SessionKind::Grok, session);
        let mut launched = grok_binding(session);
        launched.owner_uid = crate::relay::peer::current_uid();
        launched.credential_reference = format!("probe:grok:{}", "a".repeat(64));
        let manager = managed_grok(&world, &launched);
        let sessions = LocalSessions::new(world.sessions.config.clone(), world.table.clone())
            .with_managed(manager.clone());
        assert!(sessions.sessions().iter().any(|row| row.target == target));

        let bindings = existing_grok_paths(&world).bindings;
        std::fs::create_dir_all(&bindings).unwrap();
        std::fs::set_permissions(&bindings, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!sessions.sessions().iter().any(|row| row.target == target));
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .with_managed(manager.clone());
        assert_eq!(
            injector.inject(&target, "m-1", "relay message"),
            InjectOutcome::Retry("A Grok binding store is unavailable.".into())
        );
        // Discovery and registered delivery agree: hidden, and retried.
        let managed_agent: crate::relay::store::Registration =
            serde_json::from_value(serde_json::json!({
                "name": "grok-managed",
                "agentID": "agent-managed",
                "target": {"kind": "grok", "id": session},
                "baseURL": "https://cast.agentrelay.com",
                "registeredAt": "2026-10-05T00:00:00Z"
            }))
            .unwrap();
        assert_eq!(
            injector.inject_registered(&managed_agent, "d-1", "m-1", "relay message"),
            InjectOutcome::Retry("A Grok binding store is unavailable.".into())
        );
        assert!(std::fs::read_dir(manager.journal("grok"))
            .map_or(true, |mut entries| entries.next().is_none()));
        // Other providers stay listed.
        assert!(sessions
            .sessions()
            .iter()
            .any(|row| row.target.kind == SessionKind::ClaudeTerminal));
        // With the route off, main's managed listing is untouched.
        let mut off = world.sessions.config.clone();
        off.existing_grok = None;
        assert!(LocalSessions::new(off, world.table.clone())
            .with_managed(manager)
            .sessions()
            .iter()
            .any(|row| row.target == target));
        std::fs::set_permissions(&bindings, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn one_unreadable_binding_hides_only_its_own_session_and_listing_matches_delivery() {
        use std::os::unix::fs::PermissionsExt;
        let world = grok_world();
        // A managed session, healthy.
        let managed_session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let mut launched = grok_binding(managed_session);
        launched.owner_uid = crate::relay::peer::current_uid();
        launched.credential_reference = format!("probe:grok:{}", "a".repeat(64));
        let manager = managed_grok(&world, &launched);
        // An already-open session, healthy.
        let open_session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f5";
        let (_listener, open) = open_grok_leader(&world, open_session);
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        registry
            .register(&open, &ExistingLeaderAuthority::new(world.table.clone()))
            .unwrap();
        // A third session whose binding file is no longer private.
        let broken = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f6";
        let mut other = open.clone();
        other.session_id = broken.into();
        other.credential_reference =
            crate::relay::existing_session::grok::existing_reference(&other);
        registry
            .register(&other, &ExistingLeaderAuthority::new(world.table.clone()))
            .unwrap();
        std::fs::set_permissions(
            registry.path_for(broken),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        let sessions = LocalSessions::new(world.sessions.config.clone(), world.table.clone())
            .with_managed(manager.clone());
        let listed: HashSet<Target> = sessions
            .sessions()
            .into_iter()
            .map(|row| row.target)
            .collect();
        let managed_target = Target::new(SessionKind::Grok, managed_session);
        let open_target = Target::new(SessionKind::GrokOpen, open_session);
        let broken_target = Target::new(SessionKind::GrokOpen, broken);
        assert!(listed.contains(&managed_target));
        assert!(listed.contains(&open_target));
        assert!(!listed.contains(&broken_target));
        // Delivery agrees row by row.
        assert!(matches!(
            grok_route(
                &sessions.config,
                &sessions.table,
                Some(&manager),
                &managed_target
            ),
            GrokRoute::Managed(_)
        ));
        assert!(matches!(
            grok_route(
                &sessions.config,
                &sessions.table,
                Some(&manager),
                &open_target
            ),
            GrokRoute::Existing(_)
        ));
        assert!(matches!(
            grok_route(
                &sessions.config,
                &sessions.table,
                Some(&manager),
                &broken_target
            ),
            GrokRoute::Unavailable
        ));
    }

    #[test]
    fn a_registration_never_switches_grok_routes_after_its_binding_is_lost() {
        let world = grok_world();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let (_listener, open) = open_grok_leader(&world, session);
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        registry
            .register(&open, &ExistingLeaderAuthority::new(world.table.clone()))
            .unwrap();
        let open_agent = grok_registration(session, &open.credential_reference);
        assert_eq!(open_agent.target.kind, SessionKind::GrokOpen);

        // The already-open leader dies, and its binding is deleted.
        let pid = std::process::id() as i32;
        let leader = world
            .table
            .processes
            .lock()
            .unwrap()
            .get(&pid)
            .cloned()
            .unwrap();
        world.table.insert(
            pid,
            FakeProcess {
                start: leader.start + 1,
                ..leader
            },
        );
        assert!(world
            .sessions
            .sessions()
            .iter()
            .all(|row| row.target.id != session));

        // A managed launch of the same session id then succeeds.
        let mut launched = grok_binding(session);
        launched.owner_uid = crate::relay::peer::current_uid();
        launched.credential_reference = format!("probe:grok:{}", "a".repeat(64));
        let manager = managed_grok(&world, &launched);
        let managed_target = Target::new(SessionKind::Grok, session);
        assert!(manager.binding(&managed_target).is_some());
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .with_managed(manager.clone());

        // The already-open registration is refused; it is never carried by
        // the managed leader, and nothing reaches the managed journal.
        assert_eq!(
            injector.inject_registered(&open_agent, "d-1", "m-1", "relay message"),
            InjectOutcome::Refused("No verified Grok route for this session.".into())
        );
        assert!(std::fs::read_dir(manager.journal("grok"))
            .map_or(true, |mut entries| entries.next().is_none()));
        let sessions = LocalSessions::new(world.sessions.config.clone(), world.table.clone())
            .with_managed(manager.clone());
        assert_eq!(
            sessions.managed_authority(&open_agent.target),
            None,
            "the old registration has no authority to re-register"
        );

        // The reverse: a managed registration is never carried by an
        // already-open binding of its session.
        let other = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f5";
        let w = grok_world();
        let (_listener, open) = open_grok_leader(&w, other);
        enablement::Registry::open(&existing_grok_paths(&w).bindings)
            .unwrap()
            .register(&open, &ExistingLeaderAuthority::new(w.table.clone()))
            .unwrap();
        let managed_agent: crate::relay::store::Registration =
            serde_json::from_value(serde_json::json!({
                "name": "grok-managed",
                "agentID": "agent-managed",
                "target": {"kind": "grok", "id": other},
                "baseURL": "https://cast.agentrelay.com",
                "registeredAt": "2026-10-05T00:00:00Z"
            }))
            .unwrap();
        let injector = LocalInjector::new(
            w.sessions.config.clone(),
            w.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert_eq!(
            injector.inject_registered(&managed_agent, "d-1", "m-1", "relay message"),
            InjectOutcome::Refused(
                "Both Grok routes claim this session; neither binding is used.".into()
            )
        );
        assert!(std::fs::read_dir(existing_grok_paths(&w).journal)
            .map_or(true, |mut entries| entries.next().is_none()));
    }

    #[test]
    fn a_proved_already_open_grok_session_is_listed_registrable_and_named_by_its_tools() {
        let world = grok_world();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let (_listener, binding) = open_grok_leader(&world, session);
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        let authority = ExistingLeaderAuthority::new(world.table.clone());
        registry.register(&binding, &authority).unwrap();

        let target = Target::new(SessionKind::GrokOpen, session);
        let rows: Vec<_> = world
            .sessions
            .sessions()
            .into_iter()
            .filter(|found| found.target == target)
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Grok grok-4.7");
        // Bound, but Grok's registry does not list the TUI: not live.
        assert!(!rows[0].live);
        assert_eq!(
            world.sessions.managed_authority(&target),
            Some(ManagedAuthority {
                workspace_id: "workspace-1".into(),
                owner_id: "owner-1".into(),
                owner_uid: crate::relay::peer::current_uid(),
            })
        );
        // A tool under the leader is nobody on the relay-send socket: the
        // leader may hold other sessions. Callers are matched against the
        // configured uid, which production sets to the current one.
        let mut config = world.sessions.config.clone();
        config.uid = crate::relay::peer::current_uid();
        let mine = LocalSessions::new(config, world.table.clone());
        let tool = std::process::id() as i32 + 100_000;
        world.table.insert(
            tool,
            FakeProcess {
                parent: std::process::id() as i32,
                uid: crate::relay::peer::current_uid(),
                start: 901,
                ..FakeProcess::default()
            },
        );
        // It runs under this user's Grok leader all the same, so it is not
        // outside every agent either: nothing may send for it as the person.
        assert!(matches!(mine.caller(tool), Err(CallerMiss::Unattributed)));

        // With `GROK_SESSION_ID`, as Grok sets it for every tool process,
        // the tool names its session, once Grok's registry lists it for a
        // process of this user's.
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&tool)
            .unwrap()
            .environment
            .insert("GROK_SESSION_ID".to_string(), session.to_uppercase());
        // Before Grok lists it, the tag names nobody, under a leader.
        assert!(matches!(mine.caller(tool), Err(CallerMiss::Unattributed)));
        let grok_home = &mine.config.grok.home;
        std::fs::create_dir_all(grok_home).unwrap();
        let tui = tool + 1;
        let tui_on = |socket: &Path| FakeProcess {
            uid: crate::relay::peer::current_uid(),
            start: 902,
            executable: Some("/Users/me/.grok/bin/grok".into()),
            arguments: vec![
                "grok".into(),
                "--leader-socket".into(),
                socket.to_string_lossy().into_owned(),
            ],
            ..FakeProcess::default()
        };
        // Listed, but its TUI is attached to another leader's socket: the
        // session is not this leader's, so the tag names nobody.
        world.table.insert(
            tui,
            tui_on(&binding.socket_path.with_file_name("other.sock")),
        );
        std::fs::write(
            grok_home.join("active_sessions.json"),
            serde_json::json!([{"session_id": session, "pid": tui, "cwd": binding.cwd}])
                .to_string(),
        )
        .unwrap();
        assert!(matches!(mine.caller(tool), Err(CallerMiss::Unattributed)));
        world.table.insert(tui, tui_on(&binding.socket_path));
        let caller = mine.caller(tool).unwrap();
        assert_eq!(caller.target, target);
        assert!(caller.live);
        assert_eq!(
            caller.directory.as_deref(),
            Some(binding.cwd.to_str().unwrap())
        );
        // A tool of this user's that is not under a Grok leader is still
        // nobody, whatever its environment claims.
        let stray = tool + 2;
        world.table.insert(
            stray,
            FakeProcess {
                parent: 1,
                uid: crate::relay::peer::current_uid(),
                start: 903,
                environment: [("GROK_SESSION_ID".to_string(), session.to_string())]
                    .into_iter()
                    .collect(),
                ..FakeProcess::default()
            },
        );
        assert!(matches!(mine.caller(stray), Err(CallerMiss::NotASession)));

        // With the route off, the same stored binding is invisible.
        let mut off = mine.config.clone();
        off.existing_grok = None;
        let sessions = LocalSessions::new(off, world.table.clone());
        assert!(!sessions
            .sessions()
            .iter()
            .any(|found| found.target == target));
        assert_eq!(sessions.managed_authority(&target), None);
        assert_ne!(
            sessions.caller(tool).ok().map(|found| found.target),
            Some(target)
        );
    }

    #[test]
    fn a_grok_session_claimed_by_both_routes_is_hidden_and_refused() {
        let world = grok_world();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let target = Target::new(SessionKind::Grok, session);
        let (_listener, open) = open_grok_leader(&world, session);
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        registry
            .register(&open, &ExistingLeaderAuthority::new(world.table.clone()))
            .unwrap();

        let mut launched = grok_binding(session);
        launched.owner_uid = crate::relay::peer::current_uid();
        launched.workspace_id = "workspace-managed".into();
        launched.credential_reference = format!("probe:grok:{}", "a".repeat(64));
        let managed_binding = ManagedBinding::Grok(launched.clone());
        let manager = Arc::new(ManagedSessions::new(
            world._temp.path().join("managed"),
            HashSet::from([SessionKind::Grok]),
            Arc::new(FixedManagedRuntime(managed_binding.clone())),
        ));
        manager
            .launch(ManagedLaunch {
                kind: SessionKind::Grok,
                executable: launched.executable.clone(),
                directory: launched.cwd.clone(),
                session_id: session.into(),
                authority: managed_binding.authority(),
            })
            .unwrap();

        let both = LocalSessions::new(world.sessions.config.clone(), world.table.clone())
            .with_managed(manager.clone());
        assert!(!both.sessions().iter().any(|found| found.target == target));
        assert_eq!(both.managed_authority(&target), None);

        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .with_managed(manager.clone());
        let refused = InjectOutcome::Refused(
            "Both Grok routes claim this session; neither binding is used.".into(),
        );
        assert_eq!(injector.inject(&target, "m-1", "relay message"), refused);
        let open_target = Target::new(SessionKind::GrokOpen, session);
        assert!(!both
            .sessions()
            .iter()
            .any(|found| found.target == open_target));
        assert_eq!(both.managed_authority(&open_target), None);
        assert_eq!(
            injector.inject_registered(
                &grok_registration(session, &open.credential_reference),
                "d-1",
                "m-1",
                "relay message"
            ),
            refused
        );
        assert_eq!(
            injector.inject_registered(
                &grok_registration(session, &open.credential_reference),
                "d-1",
                "m-1",
                "relay message"
            ),
            refused
        );
        // Neither route wrote a pending receipt it could later send from.
        let journal = existing_grok_paths(&world).journal;
        assert!(std::fs::read_dir(&journal).map_or(true, |mut entries| entries.next().is_none()));
        assert!(std::fs::read_dir(manager.journal("grok"))
            .map_or(true, |mut entries| entries.next().is_none()));
        // Neither binding was rewritten to resolve the conflict.
        assert_eq!(
            registry
                .proved_binding(session, &ExistingLeaderAuthority::new(world.table.clone()))
                .unwrap(),
            Some(open)
        );
        assert_eq!(manager.binding(&target), Some(managed_binding.clone()));

        // With the already-open route off, the managed route is exactly
        // main's: listed under its own authority.
        let mut off = world.sessions.config.clone();
        off.existing_grok = None;
        let managed_only =
            LocalSessions::new(off, world.table.clone()).with_managed(manager.clone());
        let rows: Vec<_> = managed_only
            .sessions()
            .into_iter()
            .filter(|found| found.target == target)
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            managed_only.managed_authority(&target),
            Some(managed_binding.authority())
        );
    }

    /// A stand-in Grok CLI that speaks the ACP the transport and readback
    /// use: initialize, `session/load` of `session`, and one prompt. Each
    /// prompt it receives is appended to `prompts`.
    fn fake_acp_grok(world: &World, session: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let directory = world._temp.path().join("fake-grok");
        std::fs::create_dir_all(&directory).unwrap();
        let prompts = directory.join("prompts");
        let executable = directory.join("grok");
        let script = format!(
            r#"#!/bin/sh
id() {{ printf '%s' "$1" | sed -E 's/.*"id":"([^"]+)".*/\1/'; }}
read -r initialize || exit 0
printf '{{"jsonrpc":"2.0","id":"%s","result":{{"protocolVersion":1,"_meta":{{"modelState":{{"currentModelId":"grok-4.7"}},"agentVersion":"1.0.46"}}}}}}\n' "$(id "$initialize")"
read -r load || exit 0
printf '{{"jsonrpc":"2.0","id":"%s","result":{{"sessionId":"{session}"}}}}\n' "$(id "$load")"
read -r prompt || exit 0
printf '%s\n' "$prompt" >> '{prompts}'
printf '{{"jsonrpc":"2.0","method":"session/update","params":{{"_meta":{{"promptId":"server-1"}},"update":{{"sessionUpdate":"agent_message_chunk"}}}}}}\n'
printf '{{"jsonrpc":"2.0","method":"_x.ai/session/prompt_complete","params":{{"promptId":"server-1","stopReason":"end_turn","modelId":"grok-4.7"}}}}\n'
printf '{{"jsonrpc":"2.0","id":"%s","result":{{"stopReason":"end_turn","outputTokens":1,"modelId":"grok-4.7","_meta":{{"promptId":"server-1"}}}}}}\n' "$(id "$prompt")"
"#,
            prompts = prompts.display(),
        );
        std::fs::write(&executable, script).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        (executable, prompts)
    }

    fn open_leader_request(world: &World, session: &str) -> enablement::OpenLeaderRequest {
        enablement::OpenLeaderRequest {
            session_id: session.into(),
            directory: world._temp.path().join("open-grok"),
            workspace_id: "workspace-1".into(),
            owner_id: "owner-1".into(),
            owner_uid: crate::relay::peer::current_uid(),
        }
    }

    fn prompts_sent(prompts: &Path) -> usize {
        std::fs::read_to_string(prompts).map_or(0, |text| text.lines().count())
    }

    fn managed_grok(
        world: &World,
        binding: &crate::relay::existing_session::Binding,
    ) -> Arc<ManagedSessions> {
        let managed_binding = ManagedBinding::Grok(binding.clone());
        let manager = Arc::new(ManagedSessions::new(
            world._temp.path().join("managed"),
            HashSet::from([SessionKind::Grok]),
            Arc::new(FixedManagedRuntime(managed_binding.clone())),
        ));
        manager
            .launch(ManagedLaunch {
                kind: SessionKind::Grok,
                executable: binding.executable.clone(),
                directory: binding.cwd.clone(),
                session_id: binding.session_id.clone(),
                authority: managed_binding.authority(),
            })
            .unwrap();
        manager
    }

    /// A managed binding for `session` held by `open`'s own leader process.
    fn managed_on_leader(
        session: &str,
        open: &crate::relay::existing_session::Binding,
    ) -> crate::relay::existing_session::Binding {
        let mut launched = grok_binding(session);
        launched.owner_uid = crate::relay::peer::current_uid();
        launched.leader_pid = open.leader_pid;
        launched.leader_start = open.leader_start;
        launched.credential_reference = format!("probe:grok:{}", "a".repeat(64));
        launched
    }

    #[test]
    fn sessions_existing_register_proves_the_open_leader_and_delivers_once_end_to_end() {
        let world = grok_world();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let target = Target::new(SessionKind::GrokOpen, session);
        let (executable, prompts) = fake_acp_grok(&world, session);
        let (_listener, _) = open_grok_leader_running(&world, session, executable);

        // The production producer, with the real ACP readback.
        let registered = world
            .sessions
            .register_existing(open_leader_request(&world, session))
            .unwrap();
        assert_eq!(registered.target, target);
        assert_eq!(registered.title, "Grok grok-4.7");
        assert_eq!(prompts_sent(&prompts), 0, "registration never prompts");
        assert!(world
            .sessions
            .sessions()
            .iter()
            .any(|row| row.target == target));
        // Registering again is the same immutable binding.
        assert!(world
            .sessions
            .register_existing(open_leader_request(&world, session))
            .is_ok());

        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        // `agents.register` pins the agent to the live binding it found.
        let pinned = world.sessions.route_binding(&target).unwrap();
        assert!(pinned.starts_with("existing:grok:"));
        let registration = grok_registration(session, &pinned);
        // Without a registration, or with no pin, nothing is sent.
        assert_eq!(
            injector.inject(&target, "m-0", "hello"),
            InjectOutcome::Refused(
                "An already-open Grok session takes messages only for its registered agent.".into()
            )
        );
        let mut unpinned = registration.clone();
        unpinned.route_binding = None;
        assert_eq!(
            injector.inject_registered(&unpinned, "d-0", "m-0", "hello"),
            InjectOutcome::Refused(
                "This agent is not pinned to a Grok binding; turn this agent off, then add the session again.".into()
            )
        );
        let text =
            "[via Agent Relay — from @owner to @grok-agent · message m-1 · ref e2e00001]\n\nhello";
        assert_eq!(
            injector.inject_registered(&registration, "d-1", "m-1", text),
            InjectOutcome::Delivered
        );
        // The receipt is replayed without prompting Grok again.
        assert_eq!(
            injector.inject_registered(&registration, "d-1", "m-1", text),
            InjectOutcome::Delivered
        );
        assert_eq!(prompts_sent(&prompts), 1);
        assert!(std::fs::read_to_string(&prompts).unwrap().contains("hello"));

        // A leader that fails a check for now keeps its binding, hidden.
        let pid = std::process::id() as i32;
        let leader = world
            .table
            .processes
            .lock()
            .unwrap()
            .get(&pid)
            .cloned()
            .unwrap();
        world.table.remove(pid);
        assert!(!world
            .sessions
            .sessions()
            .iter()
            .any(|row| row.target == target));
        assert_eq!(
            injector.inject_registered(&registration, "d-2", "m-2", text),
            InjectOutcome::Refused("No verified Grok route for this session.".into())
        );
        world.table.insert(pid, leader.clone());
        assert!(world
            .sessions
            .sessions()
            .iter()
            .any(|row| row.target == target));

        // A replaced leader process is dead: nothing more is sent, and its
        // binding stays to pin the session's workspace and owner.
        world.table.insert(
            pid,
            FakeProcess {
                start: leader.start + 1,
                ..leader
            },
        );
        assert!(!world
            .sessions
            .sessions()
            .iter()
            .any(|row| row.target == target));
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        assert_eq!(
            registry
                .proved_binding(session, &ExistingLeaderAuthority::new(world.table.clone()))
                .unwrap(),
            None
        );
        assert_eq!(
            injector.inject_registered(&registration, "d-3", "m-3", text),
            InjectOutcome::Refused("No verified Grok route for this session.".into())
        );
        assert_eq!(prompts_sent(&prompts), 1);

        // The leader now running there can rebind the session only under
        // the workspace and owner it had.
        let mut elsewhere = open_leader_request(&world, session);
        elsewhere.workspace_id = "workspace-2".into();
        assert!(world.sessions.register_existing(elsewhere).is_err());
        assert!(world
            .sessions
            .sessions()
            .iter()
            .all(|row| row.target != target));
        world
            .sessions
            .register_existing(open_leader_request(&world, session))
            .unwrap();
        assert!(world
            .sessions
            .sessions()
            .iter()
            .any(|row| row.target == target));

        // The old agent's pin names the dead leader's binding, which the
        // new binding replaced under the same workspace, owner and uid: the
        // agent follows its session to the new leader.
        let rebound = world.sessions.route_binding(&target).unwrap();
        assert_ne!(rebound, pinned);
        assert_eq!(
            injector.inject_registered(&registration, "d-4", "m-4", text),
            InjectOutcome::Delivered
        );
        assert_eq!(prompts_sent(&prompts), 2);
        // A pin from nowhere in the session's lineage is still refused.
        let stranger = grok_registration(session, "existing:grok:stranger");
        assert_eq!(
            injector.inject_registered(&stranger, "d-5", "m-5", text),
            InjectOutcome::Refused(
                "This agent's Grok binding changed; turn this agent off, then add the session again.".into()
            )
        );
        assert_eq!(prompts_sent(&prompts), 2);
        // An agent registered against the new binding is delivered.
        let fresh = grok_registration(session, &rebound);
        assert_eq!(
            injector.inject_registered(&fresh, "d-6", "m-6", text),
            InjectOutcome::Delivered
        );
        assert_eq!(prompts_sent(&prompts), 3);
    }

    #[test]
    fn sessions_existing_register_refuses_marked_unreadable_unproved_and_claimed_leaders() {
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let accept =
            |_: &crate::relay::existing_session::Binding,
             _: Arc<dyn crate::relay::existing_session::grok::Authority>| {
                Ok(("grok-4.7".to_string(), "1.0.46".to_string()))
            };
        let pid = std::process::id() as i32;
        let no_grok_rows = |sessions: &LocalSessions| {
            sessions
                .sessions()
                .iter()
                .all(|row| !matches!(row.target.kind, SessionKind::Grok | SessionKind::GrokOpen))
        };

        // Off: the producer refuses before looking.
        let w = grok_world();
        let (_listener, _) = open_grok_leader(&w, session);
        let mut off = w.sessions.config.clone();
        off.existing_grok = None;
        assert!(LocalSessions::new(off, w.table.clone())
            .register_existing_with(open_leader_request(&w, session), &accept)
            .is_err());

        // A leader carrying the managed marker is never a candidate.
        let w = grok_world();
        let (_listener, _) = open_grok_leader(&w, session);
        w.table
            .processes
            .lock()
            .unwrap()
            .get_mut(&pid)
            .unwrap()
            .environment
            .insert("AGENT_RELAY_MANAGED_SESSION_MARKER".into(), "m".into());
        assert!(w
            .sessions
            .register_existing_with(open_leader_request(&w, session), &accept)
            .is_err());
        assert!(no_grok_rows(&w.sessions));

        // An unreadable environment is not read as "no marker".
        let w = grok_world();
        let (_listener, _) = open_grok_leader(&w, session);
        w.table.unreadable_environment.lock().unwrap().insert(pid);
        assert!(w
            .sessions
            .register_existing_with(open_leader_request(&w, session), &accept)
            .is_err());

        // A failed readback stores nothing.
        let w = grok_world();
        let (_listener, _) = open_grok_leader(&w, session);
        let refuse =
            |_: &crate::relay::existing_session::Binding,
             _: Arc<dyn crate::relay::existing_session::grok::Authority>| {
                Err(crate::relay::existing_session::Failure::IdentityMismatch)
            };
        assert!(w
            .sessions
            .register_existing_with(open_leader_request(&w, session), &refuse)
            .is_err());
        assert!(no_grok_rows(&w.sessions));

        // A session, or a leader, the managed registry holds is refused,
        // live or not, and so is everything while it cannot be read.
        let w = grok_world();
        let (_listener, open) = open_grok_leader(&w, session);
        let other = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f5";
        let manager = managed_grok(&w, &managed_on_leader(other, &open));
        let claimed = LocalSessions::new(w.sessions.config.clone(), w.table.clone())
            .with_managed(manager.clone());
        assert!(claimed
            .register_existing_with(open_leader_request(&w, session), &accept)
            .is_err());
        assert!(claimed
            .register_existing_with(open_leader_request(&w, other), &accept)
            .is_err());
        use std::os::unix::fs::PermissionsExt;
        let registry_file = w._temp.path().join("managed/bindings.json");
        std::fs::set_permissions(&registry_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            claimed
                .register_existing_with(open_leader_request(&w, session), &accept)
                .map(|row| row.target),
            Err("Managed session registry is unavailable.".into())
        );
        assert!(no_grok_rows(&claimed));
    }

    #[test]
    fn an_open_binding_naming_a_managed_leader_is_hidden_refused_and_cannot_speak() {
        let world = grok_world();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let target = Target::new(SessionKind::GrokOpen, session);
        let (_listener, open) = open_grok_leader(&world, session);
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        registry
            .register(&open, &ExistingLeaderAuthority::new(world.table.clone()))
            .unwrap();
        // The managed registry holds that same leader for another session.
        let manager = managed_grok(
            &world,
            &managed_on_leader("01a0fe0c-8b26-7ec2-ad2f-bab882c091f5", &open),
        );
        let mut config = world.sessions.config.clone();
        config.uid = crate::relay::peer::current_uid();
        let sessions =
            LocalSessions::new(config.clone(), world.table.clone()).with_managed(manager.clone());
        assert!(!sessions.sessions().iter().any(|row| row.target == target));
        assert_eq!(sessions.managed_authority(&target), None);
        let tool = std::process::id() as i32 + 100_000;
        world.table.insert(
            tool,
            FakeProcess {
                parent: std::process::id() as i32,
                uid: crate::relay::peer::current_uid(),
                start: 901,
                ..FakeProcess::default()
            },
        );
        assert_ne!(
            sessions.caller(tool).ok().map(|row| row.target),
            Some(target.clone())
        );
        let injector = LocalInjector::new(
            config,
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .with_managed(manager);
        assert_eq!(
            injector.inject_registered(
                &grok_registration(session, &open.credential_reference),
                "d-1",
                "m-1",
                "hi"
            ),
            InjectOutcome::Refused(
                "Both Grok routes claim this session; neither binding is used.".into()
            )
        );
    }

    #[test]
    fn the_nearest_session_wins_over_an_enclosing_grok_leader() {
        let world = grok_world();
        let session = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let (_listener, open) = open_grok_leader(&world, session);
        enablement::Registry::open(&existing_grok_paths(&world).bindings)
            .unwrap()
            .register(&open, &ExistingLeaderAuthority::new(world.table.clone()))
            .unwrap();
        // Claude Code (pid 300) now runs under the Grok leader.
        let uid = crate::relay::peer::current_uid();
        for pid in [300, 310, 320] {
            let mut process = world
                .table
                .processes
                .lock()
                .unwrap()
                .get(&pid)
                .cloned()
                .unwrap();
            process.uid = uid;
            if pid == 300 {
                process.parent = std::process::id() as i32;
            }
            world.table.insert(pid, process);
        }
        let mut config = world.sessions.config.clone();
        config.uid = uid;
        let sessions = LocalSessions::new(config, world.table.clone());
        assert_eq!(
            sessions.caller(320).ok().map(|row| row.target),
            Some(Target::new(SessionKind::ClaudeTerminal, CLAUDE))
        );
        // The leader's own tools are nobody, not the enclosing session.
        let tool = std::process::id() as i32 + 100_000;
        world.table.insert(
            tool,
            FakeProcess {
                parent: std::process::id() as i32,
                uid,
                start: 901,
                ..FakeProcess::default()
            },
        );
        assert_eq!(sessions.caller(tool).ok(), None);
    }

    #[test]
    fn a_muse_tool_is_identified_by_its_nearest_registered_muse_session() {
        let world = world();
        let uid = crate::relay::peer::current_uid();
        let mut config = world.sessions.config.clone();
        config.uid = uid;
        config.muse_open = true;
        let registry = config.muse.registry_dir();
        std::fs::create_dir_all(&registry).unwrap();
        let session = "0199c0de-0000-7000-8000-000000000001";
        std::fs::write(
            registry.join(format!("{session}.json")),
            serde_json::json!({
                "session_id": session,
                "target_eligibility": "message_capable",
                "workspace_label": "proj",
                "process_generation_hint": "pid=510",
            })
            .to_string(),
        )
        .unwrap();
        let muse = |parent: i32, start: u64| FakeProcess {
            parent,
            uid,
            start,
            executable: Some(PathBuf::from("/opt/muse/bin/muse")),
            cwd: Some(world._temp.path().to_path_buf()),
            ..FakeProcess::default()
        };
        let plain = |parent: i32, start: u64| FakeProcess {
            parent,
            uid,
            start,
            ..FakeProcess::default()
        };
        // The person's Muse session (510) runs a shell (515) and a tool (520).
        world
            .table
            .insert(510, muse(std::process::id() as i32, 500));
        world.table.insert(515, plain(510, 501));
        world.table.insert(520, plain(515, 502));
        // A courier Muse (530), which the registry does not list, runs a tool.
        world.table.insert(530, muse(510, 503));
        world.table.insert(540, plain(530, 504));
        let sessions = LocalSessions::new(config.clone(), world.table.clone());
        let muse_target = Target::new(SessionKind::MuseOpen, session);
        assert_eq!(sessions.caller_target(520).ok(), Some(muse_target.clone()));
        // An open Muse session is shown the same reply command as the other CLIs.
        assert!(LocalInjector::new(
            config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .can_reply(&muse_target));
        // The courier's tools are nobody, not the session that started it.
        assert_eq!(sessions.caller_target(540).ok(), None);
        // With the route off, Muse is not a caller and cannot reply.
        config.muse_open = false;
        let off = LocalSessions::new(config.clone(), world.table.clone());
        assert_eq!(off.caller_target(520).ok(), None);
        assert!(!LocalInjector::new(
            config,
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .can_reply(&muse_target));
    }

    #[cfg(unix)]
    #[test]
    fn a_cursor_editor_tool_is_its_conversation_never_the_session_that_started_cursor() {
        // A Cursor window (main process 690, extension host 700) started
        // from the Claude Code session at pid 300; the tools of its agent
        // inherit the outer ids.
        let world = world();
        let uid = crate::relay::peer::current_uid();
        for pid in [300, 310, 320] {
            let mut process = world.table.processes.lock().unwrap()[&pid].clone();
            process.uid = uid;
            world.table.insert(pid, process);
        }
        let helper = "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper (Plugin).app/Contents/MacOS/Cursor Helper (Plugin)";
        let main = "/Applications/Cursor.app/Contents/MacOS/Cursor";
        world.table.trust_cursor(helper);
        world.table.trust_cursor(main);
        world.table.insert(
            690,
            FakeProcess {
                parent: 320,
                uid,
                start: 690,
                executable: Some(main.into()),
                ..FakeProcess::default()
            },
        );
        let host = |start: u64| FakeProcess {
            parent: 690,
            uid,
            start,
            executable: Some(helper.into()),
            arguments: vec!["Cursor Helper (Plugin): extension-host api [1-2]".into()],
            ..FakeProcess::default()
        };
        world.table.insert(700, host(700));
        let conversation = "9daab59d-0f1f-4c29-9f5d-717d3ecca68f";
        let codex_thread = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        let tool = |pid: i32, environment: &[(&str, &str)]| FakeProcess {
            parent: 700,
            uid,
            start: pid as u64,
            environment: environment
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            ..FakeProcess::default()
        };
        world.table.insert(
            710,
            tool(
                710,
                &[
                    (cursor_cli::editor::CONVERSATION_VAR, conversation),
                    ("CODEX_THREAD_ID", codex_thread),
                ],
            ),
        );
        world
            .table
            .insert(720, tool(720, &[("CODEX_THREAD_ID", codex_thread)]));
        let mut config = world.sessions.config.clone();
        config.uid = uid;
        let sessions = LocalSessions::new(config.clone(), world.table.clone());
        let target = Target::new(SessionKind::CursorCli, conversation);
        // Before Cursor wrote the conversation's transcript and before any
        // hook recorded it, its tool naming it puts it on this window.
        assert_eq!(sessions.caller_target(710).ok(), Some(target.clone()));
        // Without the conversation's own id, an inherited Codex thread or
        // the Claude Code session above names nobody, and the tool is still
        // under the window's extension host.
        assert!(matches!(
            sessions.caller_target(720),
            Err(CallerMiss::Unattributed)
        ));
        let injector = LocalInjector::new(
            config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert!(injector.can_reply(&target));
        // Apple's curl hides the variable naming it: its replies take the probe.
        assert!(injector.needs_probe_client(&target));
        // A tool under the window's session-less `cursor-agent … worker
        // start` is walked past the worker to the host.
        let worker = |pid: i32, parent: i32| FakeProcess {
            parent,
            uid,
            start: pid as u64,
            executable: Some("/opt/cursor/bin/cursor-agent".into()),
            arguments: ["cursor-agent", "worker", "start"]
                .iter()
                .map(|argument| argument.to_string())
                .collect(),
            ..FakeProcess::default()
        };
        world.table.insert(730, worker(730, 700));
        world.table.insert(
            731,
            FakeProcess {
                parent: 730,
                ..tool(731, &[(cursor_cli::editor::CONVERSATION_VAR, conversation)])
            },
        );
        assert_eq!(sessions.caller_target(731).ok(), Some(target.clone()));
        // A session-less worker under anything else ends the walk: its
        // tools are nobody, never the Claude Code session that started it.
        world.table.insert(740, tool(740, &[]));
        world.table.insert(741, worker(741, 740));
        world.table.insert(
            742,
            FakeProcess {
                parent: 741,
                ..tool(742, &[(cursor_cli::editor::CONVERSATION_VAR, conversation)])
            },
        );
        assert!(matches!(
            sessions.caller_target(742),
            Err(CallerMiss::Unattributed)
        ));
        // A reloaded window is another extension host.
        world.table.insert(700, host(701));
        assert!(!injector.can_reply(&target));
    }

    /// Agent Relay's OpenCode plugin asks from the OpenCode process itself:
    /// the session it names is taken only when that process's plugin record
    /// holds it, whichever of its sessions it is. A shell under OpenCode
    /// cannot speak as its OpenCode, a server Agent Relay runs is reached by
    /// its own route, and nothing is named with the route off.
    #[test]
    fn the_opencode_plugin_speaks_for_the_sessions_its_own_process_holds() {
        use std::os::unix::fs::PermissionsExt;
        let world = world();
        let uid = crate::relay::peer::current_uid();
        let runtime = tempfile::tempdir_in("/tmp").unwrap();
        let mut config = world.sessions.config.clone();
        config.uid = uid;
        config.opencode_open = true;
        config.opencode.runtime = runtime.path().join("rt");
        std::fs::create_dir_all(&config.opencode.runtime).unwrap();
        std::fs::set_permissions(
            &config.opencode.runtime,
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let (held, other) = ("ses_held0000000000", "ses_other000000000");
        let socket = config.opencode.runtime.join("600.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let record = config.opencode.runtime.join("600.json");
        std::fs::write(
            &record,
            serde_json::json!({"version": 1, "pid": 600, "socket": socket, "directory": "/w",
                "sessions": [{"id": held, "title": "Held", "directory": "/w", "updated": 2},
                             {"id": other, "title": "Other", "directory": "/w", "updated": 1}]})
            .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        let opencode = FakeProcess {
            parent: 1,
            uid,
            start: 600,
            executable: Some(PathBuf::from("/opt/opencode/bin/opencode")),
            ..FakeProcess::default()
        };
        world.table.insert(600, opencode.clone());
        world.table.insert(
            610,
            FakeProcess {
                parent: 600,
                uid,
                start: 610,
                ..FakeProcess::default()
            },
        );
        let sessions = LocalSessions::new(config.clone(), world.table.clone());
        let named = |sessions: &LocalSessions, pid: i32, id: &str| {
            sessions
                .opencode_plugin_caller(pid, id)
                .map(|row| row.target)
        };
        // Two sessions: the process alone names neither...
        assert!(matches!(
            sessions.caller_target(600),
            Err(CallerMiss::Unattributed)
        ));
        // ...and the plugin speaks for either, but nothing else.
        for id in [held, other] {
            assert_eq!(
                named(&sessions, 600, id),
                Some(Target::new(SessionKind::OpenCodeOpen, id))
            );
        }
        assert_eq!(named(&sessions, 600, "ses_notheld00000000"), None);
        assert_eq!(named(&sessions, 600, "not-a-session"), None);
        // A shell under that OpenCode is not its plugin.
        assert_eq!(named(&sessions, 610, held), None);
        // A server Agent Relay runs is reached by its own route.
        let mut served = opencode.clone();
        served
            .environment
            .insert(crate::relay::opencode_serve::MARKER.into(), "marker".into());
        world.table.insert(600, served);
        assert_eq!(named(&sessions, 600, held), None);
        world.table.insert(600, opencode);
        assert!(named(&sessions, 600, held).is_some());
        // The route off names nobody.
        let mut off = config.clone();
        off.opencode_open = false;
        let off = LocalSessions::new(off, world.table.clone());
        assert_eq!(named(&off, 600, held), None);
    }

    #[test]
    fn an_opencode_shell_answers_as_the_session_its_opencode_holds() {
        use std::os::unix::fs::PermissionsExt;
        // OpenCode (pid 600) runs inside the Claude Code terminal at pid 300.
        let world = world();
        let uid = crate::relay::peer::current_uid();
        for pid in [300, 310, 320] {
            let mut process = world
                .table
                .processes
                .lock()
                .unwrap()
                .get(&pid)
                .cloned()
                .unwrap();
            process.uid = uid;
            world.table.insert(pid, process);
        }
        let runtime = tempfile::tempdir_in("/tmp").unwrap();
        let mut config = world.sessions.config.clone();
        config.uid = uid;
        config.opencode_open = true;
        config.opencode.runtime = runtime.path().join("rt");
        std::fs::create_dir_all(&config.opencode.runtime).unwrap();
        std::fs::set_permissions(
            &config.opencode.runtime,
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let held = "ses_held0000000000";
        let socket = config.opencode.runtime.join("600.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let record = config.opencode.runtime.join("600.json");
        std::fs::write(
            &record,
            serde_json::json!({"version": 1, "pid": 600, "socket": socket, "directory": "/w",
                "sessions": [{"id": held, "title": "Held", "directory": "/w", "updated": 1}]})
            .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        let outer = "ses_outer00000000";
        world.table.insert(
            600,
            FakeProcess {
                parent: 320,
                uid,
                start: 600,
                executable: Some(PathBuf::from("/opt/opencode/bin/opencode")),
                environment: [("AGENT_RELAY_OPENCODE_SESSION".into(), outer.into())].into(),
                ..FakeProcess::default()
            },
        );
        let shell = |pid: i32, session: Option<&str>| FakeProcess {
            parent: 600,
            uid,
            start: pid as u64,
            environment: session
                .map(|id| [("AGENT_RELAY_OPENCODE_SESSION".to_string(), id.to_string())].into())
                .unwrap_or_default(),
            ..FakeProcess::default()
        };
        world.table.insert(610, shell(610, Some(held)));
        world
            .table
            .insert(620, shell(620, Some("ses_notheld00000000")));
        world.table.insert(630, shell(630, None));
        let sessions = LocalSessions::new(config.clone(), world.table.clone());
        assert_eq!(
            sessions.caller_target(610).ok(),
            Some(Target::new(SessionKind::OpenCodeOpen, held))
        );
        // A session that OpenCode does not hold is nobody's claim, from a
        // shell that is under OpenCode all the same.
        assert!(matches!(
            sessions.caller_target(620),
            Err(CallerMiss::Unattributed)
        ));
        // A shell whose tag cannot be read (an Apple binary on macOS) is the
        // one session its OpenCode holds, never the Claude Code session
        // OpenCode runs inside.
        assert_eq!(
            sessions.caller_target(630).ok(),
            Some(Target::new(SessionKind::OpenCodeOpen, held))
        );
        let injector = LocalInjector::new(
            config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert!(injector.can_reply(&Target::new(SessionKind::OpenCodeOpen, held)));
        assert!(!injector.can_reply(&Target::new(
            SessionKind::OpenCodeOpen,
            "ses_notheld00000000"
        )));
        // Started from a Codex tool, OpenCode's shells inherit its thread
        // id; OpenCode is nearer, so its tag decides.
        let codex_thread = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        let mut inherited = shell(640, Some(held));
        inherited
            .environment
            .insert("CODEX_THREAD_ID".into(), codex_thread.into());
        world.table.insert(640, inherited);
        assert_eq!(
            sessions.caller_target(640).ok(),
            Some(Target::new(SessionKind::OpenCodeOpen, held))
        );
        // A Codex started from an OpenCode shell inherits the tag; Codex is
        // nearer, so its tools are its own thread, not the OpenCode session.
        world.table.insert(
            650,
            FakeProcess {
                parent: 610,
                uid,
                start: 650,
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "resume".into(), codex_thread.into()],
                environment: [("AGENT_RELAY_OPENCODE_SESSION".to_string(), held.to_string())]
                    .into(),
                open_files: vec![PathBuf::from(format!(
                    "/Users/me/.codex/thread-writer-locks/{codex_thread}.lock"
                ))],
                ..FakeProcess::default()
            },
        );
        let mut tool = shell(660, Some(held));
        tool.parent = 650;
        world.table.insert(660, tool);
        assert_eq!(
            sessions.caller_target(660).ok(),
            Some(Target::new(SessionKind::Codex, codex_thread))
        );
        let mut nested = shell(670, Some(outer));
        nested
            .environment
            .insert("OPENCODE_SESSION_ID".into(), held.into());
        world.table.insert(670, nested);
        assert_eq!(
            sessions.caller(670).unwrap().target,
            Target::new(SessionKind::OpenCodeOpen, held)
        );
        assert!(matches!(
            sessions.caller_for_person_guard(670),
            Err(CallerMiss::Unattributed)
        ));
        // The walk captured the holder before its PID was reused. The
        // old registry and caller still exist when we check the binding.
        let caller = world.table.process(670).unwrap();
        let holder = world.table.process(600).unwrap();
        let original = world.table.process_record(600).unwrap();
        let mut restarted = original.clone();
        restarted.start += 1;
        world.table.insert(600, restarted);
        assert!(
            sessions
                .opencode_caller(caller, holder, CallerUse::Session)
                .is_none(),
            "a plugin record cannot vouch for a reused holder PID"
        );
        world.table.insert(600, original);
        world.table.insert(671, shell(671, Some(outer)));
        assert!(matches!(
            sessions.caller(671),
            Err(CallerMiss::Unattributed)
        ));
        // The preliminary check sees OpenCode. Its child is reparented
        // before the next walk reaches that child, so the host disappears
        // from the ancestry of the still-running caller.
        world.table.insert(672, shell(672, Some(held)));
        let mut caller = shell(673, Some(held));
        caller.parent = 672;
        world.table.insert(673, caller);
        let mut reparented = shell(672, Some(held));
        reparented.parent = 1;
        *world.table.replace_after_first_caller_read.lock().unwrap() = Some((672, reparented));
        assert!(matches!(
            sessions.caller_for_person_guard(673),
            Err(CallerMiss::Unattributed)
        ));
        // Reparented instead under the Claude Code session OpenCode ran
        // inside (a subreaper, say), the caller is still nobody: losing the
        // OpenCode host must not lend it the outer session.
        world.table.insert(672, shell(672, Some(held)));
        let mut under_claude = shell(672, Some(held));
        under_claude.parent = 300;
        *world.table.replace_after_first_caller_read.lock().unwrap() =
            Some((672, under_claude.clone()));
        assert!(matches!(
            sessions.caller(673),
            Err(CallerMiss::Unattributed)
        ));
        world.table.insert(672, shell(672, Some(held)));
        *world.table.replace_after_first_caller_read.lock().unwrap() = Some((672, under_claude));
        assert!(matches!(
            sessions.caller_for_person_guard(673),
            Err(CallerMiss::Unattributed)
        ));
        // The same under a live outer Codex session, outside OpenCode.
        let outer_thread = "0199a213-81c0-7800-8aa1-bbab2a035a54";
        world.table.insert(
            680,
            FakeProcess {
                parent: 1,
                uid,
                start: 680,
                executable: Some(codex_exe()),
                arguments: vec!["codex".into(), "resume".into(), outer_thread.into()],
                open_files: vec![PathBuf::from(format!(
                    "/Users/me/.codex/thread-writer-locks/{outer_thread}.lock"
                ))],
                ..FakeProcess::default()
            },
        );
        let mut under_codex = shell(672, Some(held));
        under_codex.parent = 680;
        for person in [false, true] {
            world.table.insert(672, shell(672, Some(held)));
            *world.table.replace_after_first_caller_read.lock().unwrap() =
                Some((672, under_codex.clone()));
            let found = if person {
                sessions.caller_for_person_guard(673)
            } else {
                sessions.caller(673)
            };
            assert!(
                matches!(found, Err(CallerMiss::Unattributed)),
                "a caller orphaned under an outer Codex is nobody (person guard: {person})"
            );
        }
        // Without the race, a shell under that Codex is its thread.
        world.table.insert(681, {
            let mut tool = shell(681, None);
            tool.parent = 680;
            tool
        });
        assert_eq!(
            sessions.caller_target(681).ok(),
            Some(Target::new(SessionKind::Codex, outer_thread))
        );
        world.table.insert(672, shell(672, Some(held)));
        // Holding two sessions, the tag cannot be told from one another
        // shell under the same OpenCode set: it names neither.
        let other = "ses_other000000000";
        std::fs::write(
            &record,
            serde_json::json!({"version": 1, "pid": 600, "socket": socket, "directory": "/w",
                "sessions": [{"id": held, "title": "Held", "directory": "/w", "updated": 2},
                             {"id": other, "title": "Other", "directory": "/w", "updated": 1}]})
            .to_string(),
        )
        .unwrap();
        let two = LocalSessions::new(config.clone(), world.table.clone());
        assert!(matches!(
            two.caller_target(610),
            Err(CallerMiss::Unattributed)
        ));
        assert!(matches!(two.caller(670), Err(CallerMiss::Unattributed)));
        // And no reply command is offered for either while the send-token
        // setting is off: the socket would refuse it.
        let injector = LocalInjector::new(
            config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert!(!injector.can_reply(&Target::new(SessionKind::OpenCodeOpen, held)));
        // Nor does a tag naming the other session.
        world.table.insert(680, shell(680, Some(other)));
        assert!(matches!(
            two.caller_target(680),
            Err(CallerMiss::Unattributed)
        ));
        // A send token may still pick either of the sessions that OpenCode
        // holds, and nothing else.
        for id in [held, other] {
            assert_eq!(
                two.caller_among_held(
                    world.table.process(680).unwrap(),
                    &Target::new(SessionKind::OpenCodeOpen, id)
                )
                .map(|row| row.target),
                Some(Target::new(SessionKind::OpenCodeOpen, id))
            );
        }
        assert!(two
            .caller_among_held(
                world.table.process(680).unwrap(),
                &Target::new(SessionKind::OpenCodeOpen, "ses_notheld00000000")
            )
            .is_none());
        // Without one, the shell names neither, but it is under OpenCode:
        // never outside every agent, so nothing sends for it as the person.
        assert!(matches!(
            two.caller_target(630),
            Err(CallerMiss::Unattributed)
        ));
        // A process of this user's under no agent at all is outside every
        // session, whatever OpenCode holds.
        world.table.insert(
            670,
            FakeProcess {
                parent: 1,
                uid,
                start: 670,
                ..FakeProcess::default()
            },
        );
        assert!(matches!(
            two.caller_target(670),
            Err(CallerMiss::NotASession)
        ));
        // With the route off, OpenCode is not a caller: its tag is ignored
        // and the walk goes on as it did before the route existed.
        config.opencode_open = false;
        let off = LocalSessions::new(config, world.table.clone());
        assert_ne!(
            off.caller_target(610).ok().map(|target| target.kind),
            Some(SessionKind::OpenCodeOpen)
        );
    }

    #[test]
    fn any_grok_leader_stops_the_caller_walk_while_the_route_is_on() {
        // An unregistered leader with no binding at all, run from inside the
        // Claude Code terminal at pid 300.
        let world = grok_world();
        let uid = crate::relay::peer::current_uid();
        for pid in [300, 310, 320] {
            let mut process = world
                .table
                .processes
                .lock()
                .unwrap()
                .get(&pid)
                .cloned()
                .unwrap();
            process.uid = uid;
            world.table.insert(pid, process);
        }
        world.table.insert(
            330,
            FakeProcess {
                parent: 320,
                uid,
                start: 130,
                arguments: ["grok", "agent", "leader", "--leader-socket", "/tmp/s"]
                    .map(String::from)
                    .to_vec(),
                ..FakeProcess::default()
            },
        );
        world.table.insert(
            340,
            FakeProcess {
                parent: 330,
                uid,
                start: 140,
                ..FakeProcess::default()
            },
        );
        let mut config = world.sessions.config.clone();
        config.uid = uid;
        assert_eq!(
            LocalSessions::new(config.clone(), world.table.clone())
                .caller(340)
                .ok(),
            None
        );
        // With the route off, main's walk names the enclosing Claude session.
        config.existing_grok = None;
        assert_eq!(
            LocalSessions::new(config, world.table.clone())
                .caller(340)
                .ok()
                .map(|row| row.target),
            Some(Target::new(SessionKind::ClaudeTerminal, CLAUDE))
        );
    }

    #[test]
    fn two_sessions_on_one_leader_are_each_delivered_and_neither_can_reply() {
        let world = grok_world();
        let first = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let second = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f5";
        let (_listener, open) = open_grok_leader(&world, first);
        let registry = enablement::Registry::open(&existing_grok_paths(&world).bindings).unwrap();
        let authority = ExistingLeaderAuthority::new(world.table.clone());
        registry.register(&open, &authority).unwrap();
        let mut other = open.clone();
        other.session_id = second.into();
        other.credential_reference =
            crate::relay::existing_session::grok::existing_reference(&other);
        registry.register(&other, &authority).unwrap();

        let uid = crate::relay::peer::current_uid();
        let mut config = world.sessions.config.clone();
        config.uid = uid;
        let sessions = LocalSessions::new(config.clone(), world.table.clone());
        let rows: Vec<_> = sessions
            .sessions()
            .into_iter()
            .filter(|row| row.target.kind == SessionKind::GrokOpen)
            .map(|row| row.target.id)
            .collect();
        assert_eq!(rows.len(), 2);
        for pid in [100_000, 100_001] {
            let tool = std::process::id() as i32 + pid;
            world.table.insert(
                tool,
                FakeProcess {
                    parent: std::process::id() as i32,
                    uid,
                    start: 901,
                    ..FakeProcess::default()
                },
            );
            assert_eq!(sessions.caller(tool).ok(), None);
        }
        let injector = LocalInjector::new(
            config,
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        for session in [first, second] {
            assert!(!injector.can_reply(&Target::new(SessionKind::GrokOpen, session)));
        }
    }
    #[test]
    fn spawned_grok_tools_reply_only_through_their_exact_proven_leader() {
        use crate::relay::existing_session::grok::{credential_reference, MANAGED_MARKER};
        use std::os::unix::fs::DirBuilderExt;
        let mut world = world();
        let id = "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4";
        let (_listener, mut binding) = open_grok_leader(&world, id);
        let uid = crate::relay::peer::current_uid();
        let pid = binding.leader_pid;
        let marker = "test-spawn-leader-marker";
        binding.credential_reference = credential_reference(&binding, marker);
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&pid)
            .unwrap()
            .environment
            .insert(MANAGED_MARKER.into(), marker.into());
        let folder = world._temp.path().join("spawned-grok");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&folder)
            .unwrap();
        let record = crate::relay::harness::grok::SpawnedGrok {
            binding,
            grok_home: world.sessions.config.grok.home.clone(),
        };
        std::fs::write(
            folder.join(format!("{id}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        world.sessions.config.spawned_grok = Some(folder);
        world.sessions.config.uid = uid;
        assert!(world.sessions.config.existing_grok.is_none());
        let tool = 999_000_001;
        let mut child = FakeProcess {
            parent: pid,
            uid,
            start: 1001,
            ..FakeProcess::default()
        };
        child
            .environment
            .insert("GROK_SESSION_ID".into(), id.into());
        // A spawned leader may inherit an outer Codex's variables. Its own
        // exact leader and session must decide instead.
        child.environment.insert(
            "CODEX_THREAD_ID".into(),
            "5f7c1f64-8f53-4c33-9d2f-7c1d2f1f0a11".into(),
        );
        world.table.insert(tool, child.clone());
        let target = Target::new(SessionKind::Grok, id);
        assert_eq!(world.sessions.caller(tool).unwrap().target, target);
        let native = crate::relay::grok::GrokConfig {
            home: record.grok_home.clone(),
        };
        let dir = native.session_dir(record.binding.cwd.to_str().unwrap(), id);
        std::fs::create_dir_all(&dir).unwrap();
        for title in ["Renamed spawned Grok", "Changed externally"] {
            std::fs::write(
                dir.join("summary.json"),
                serde_json::json!({
                    "info":{"id":id,"cwd":record.binding.cwd}, "generated_title":title,
                })
                .to_string(),
            )
            .unwrap();
            assert_eq!(world.sessions.caller(tool).unwrap().title, title);
        }
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        assert!(injector.can_reply(&target));
        assert!(injector.needs_probe_client(&target));
        // A claim alone, a nested agent, or another leader cannot borrow it.
        let other = 999_000_002;
        let mut unrelated = child.clone();
        unrelated.parent = 1;
        world.table.insert(other, unrelated);
        assert!(world.sessions.caller(other).is_err());
        let mut nested = child.clone();
        nested.executable = Some(PathBuf::from("/tmp/codex"));
        world.table.insert(tool, nested);
        assert!(world.sessions.caller(tool).is_err());
        world.table.insert(tool, child);
        world
            .table
            .unreadable_environment
            .lock()
            .unwrap()
            .insert(tool);
        assert!(world.sessions.caller(tool).is_err());
        world
            .table
            .unreadable_environment
            .lock()
            .unwrap()
            .remove(&tool);
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&pid)
            .unwrap()
            .environment
            .insert(MANAGED_MARKER.into(), "other-marker".into());
        assert!(world.sessions.caller(tool).is_err());
        assert!(!injector.can_reply(&target));
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&pid)
            .unwrap()
            .environment
            .insert(MANAGED_MARKER.into(), marker.into());
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&pid)
            .unwrap()
            .start += 1;
        assert!(world.sessions.caller(tool).is_err());
        assert!(!injector.can_reply(&target));
    }

    #[test]
    fn spawned_opencode_reply_tags_need_the_nearest_verified_private_server() {
        let world = world();
        let mut config = world.sessions.config.clone();
        config.uid = crate::relay::peer::current_uid();
        config.opencode_open = false; // Spawned bindings do not depend on the TUI discovery flag.
        let cli = world._temp.path().join("opencode");
        std::fs::write(&cli, "").unwrap();
        let marker = "synthetic-private-server";
        let mut server = FakeProcess {
            uid: config.uid,
            parent: 300,
            start: 600,
            executable: Some(cli.clone()),
            arguments: vec!["opencode".into(), "serve".into()],
            environment: [(crate::relay::opencode_serve::MARKER.into(), marker.into())].into(),
            ..Default::default()
        };
        world.table.insert(600, server.clone());
        let tool = |session: Option<&str>| FakeProcess {
            uid: config.uid,
            parent: 600,
            start: 610,
            environment: session
                .map(|id| ("AGENT_RELAY_OPENCODE_SESSION".into(), id.into()))
                .into_iter()
                .chain(Some(("CODEX_THREAD_ID".into(), THREAD.into())))
                .collect(),
            ..Default::default()
        };
        world.table.insert(610, tool(Some("ses_exact")));
        world.table.insert(611, tool(Some("ses_wrong")));
        world.table.insert(612, tool(None));
        // OpenCode 2.6.7 sets its native ID after the plugin's shell hook.
        let mut v2_tool = tool(None);
        v2_tool
            .environment
            .insert("OPENCODE_SESSION_ID".into(), "ses_exact".into());
        world.table.insert(613, v2_tool.clone());
        let mut wrong = tool(None);
        wrong
            .environment
            .insert("OPENCODE_SESSION_ID".into(), "ses_wrong".into());
        world.table.insert(614, wrong);
        let mut binding = opencode_existing::Binding {
            relay_workspace_id: "test-workspace".into(),
            owner_id: "test-owner".into(),
            session_id: "ses_exact".into(),
            endpoint: "http://127.0.0.1:10001".into(),
            server_pid: 600,
            server_start: 600,
            server_uid: config.uid,
            executable: cli,
            directory: world._temp.path().to_path_buf(),
            project_id: "test-project".into(),
            model_options: Default::default(),
            api: Default::default(),
            opencode_workspace_id: None,
            credential_reference: String::new(),
        };
        binding.credential_reference = opencode_existing::credential_reference(&binding, marker);
        let managed_binding = ManagedBinding::OpenCode(binding);
        let manager = Arc::new(ManagedSessions::new(
            world._temp.path().join("managed-reply"),
            Default::default(),
            Arc::new(FixedManagedRuntime(managed_binding.clone())),
        ));
        manager.adopt(managed_binding).unwrap();
        crate::relay::paths::socket_directory(&config.opencode.runtime).unwrap();
        let attestation = config.opencode.runtime.join("600.managed.json");
        use sha2::{Digest, Sha256};
        std::fs::write(&attestation,serde_json::json!({"version":crate::relay::opencode::PLUGIN_VERSION,"pid":600,"marker_sha256":format!("{:x}",Sha256::digest(marker.as_bytes()))}).to_string()).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&attestation, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sessions =
            LocalSessions::new(config.clone(), world.table.clone()).with_managed(manager.clone());
        let target = Target::new(SessionKind::OpenCode, "ses_exact");
        assert_eq!(sessions.caller_target(610).ok(), Some(target.clone()));
        assert!(sessions.caller_target(611).is_err());
        assert!(sessions.caller_target(612).is_err());
        assert_eq!(sessions.caller(610).unwrap().target, target);
        assert_eq!(sessions.caller(613).unwrap().target, target);
        assert_eq!(
            sessions.caller_for_person_guard(610).unwrap().target,
            target
        );
        assert!(matches!(
            sessions.caller_for_person_guard(613),
            Err(CallerMiss::Unattributed)
        ));
        assert!(sessions.caller_target(614).is_err());
        // A clean OpenCode 2.x agent Relay spawned: its plugin loads but cannot
        // tag the shell, so the command the shell tool runs (here `node`)
        // carries only the native ID it inherited from that shell. It still
        // names the session for a reply, and never acts as the person.
        let mut command = tool(None);
        command.parent = 613;
        command.start = 619;
        command.executable = Some(PathBuf::from("/usr/local/bin/node"));
        command.arguments = vec!["node".into(), "-e".into(), "0".into()];
        command
            .environment
            .insert("OPENCODE_SESSION_ID".into(), "ses_exact".into());
        world.table.insert(619, command);
        assert_eq!(sessions.caller(619).unwrap().target, target);
        assert!(matches!(
            sessions.caller_for_person_guard(619),
            Err(CallerMiss::Unattributed)
        ));
        // A nested OpenCode can inherit the native ID from its parent. The
        // unchanged value does not identify a tool of this server.
        server
            .environment
            .insert("OPENCODE_SESSION_ID".into(), "ses_exact".into());
        world.table.insert(600, server.clone());
        assert!(sessions.caller_target(613).is_err());
        let mut v1_tool = tool(Some("ses_exact"));
        v1_tool
            .environment
            .insert("OPENCODE_SESSION_ID".into(), "ses_wrong".into());
        server
            .environment
            .insert("OPENCODE_SESSION_ID".into(), "ses_wrong".into());
        world.table.insert(600, server);
        world.table.insert(615, v1_tool);
        assert_eq!(sessions.caller(615).unwrap().target, target);
        v2_tool
            .environment
            .insert("AGENT_RELAY_OPENCODE_SESSION".into(), "ses_wrong".into());
        world.table.insert(616, v2_tool.clone());
        assert_eq!(sessions.caller(616).unwrap().target, target);
        assert!(matches!(
            sessions.caller_for_person_guard(616),
            Err(CallerMiss::Unattributed)
        ));
        v2_tool
            .environment
            .insert("AGENT_RELAY_OPENCODE_SESSION".into(), "ses_unknown".into());
        world.table.insert(617, v2_tool);
        assert!(matches!(
            sessions.caller_target(617),
            Err(CallerMiss::Unattributed)
        ));
        // Even a Relay tag that matches the binding cannot win an
        // unexplained conflict with a fresh, different native ID.
        let mut conflicting = tool(Some("ses_exact"));
        conflicting
            .environment
            .insert("OPENCODE_SESSION_ID".into(), "ses_unknown".into());
        world.table.insert(618, conflicting);
        assert!(matches!(
            sessions.caller(618),
            Err(CallerMiss::Unattributed)
        ));
        let injector = LocalInjector::new(
            config,
            world.table.clone(),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        )
        .with_managed(manager);
        assert!(injector.can_reply(&target));
        assert!(injector.needs_probe_client(&target));
        std::fs::remove_file(attestation).unwrap();
        assert!(!injector.can_reply(&target));
        assert!(sessions.caller_target(610).is_err());
        assert!(sessions.caller_target(613).is_err());
    }
    #[test]
    fn mobile_native_runtime_requires_exact_native_process_and_rejects_tool_descendants() {
        let world = world();
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .arguments = vec!["claude".into()];
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .has_terminal = true;
        let path = world.sessions.config.claude.registry().join("300.json");
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["kind"] = serde_json::json!("interactive");
        record["status"] = serde_json::json!("idle");
        std::fs::write(&path, record.to_string()).unwrap();
        let target = Target::new(SessionKind::ClaudeTerminal, CLAUDE);
        let runtime = world.sessions.mobile_claude_runtime(&target, 300).unwrap();
        assert!(
            world.sessions.mobile_claude_runtime(&target, 320).is_none(),
            "tool children cannot invoke the private native bridge"
        );
        assert!(
            world.sessions.caller(320).is_ok(),
            "ordinary Relay descendant identification stays available"
        );
        assert_eq!((runtime.pid, runtime.start, runtime.idle), (300, 100, true));
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .arguments = vec!["claude".into(), "--input-format=stream-json".into()];
        assert!(
            world.sessions.mobile_claude_runtime(&target, 300).is_none(),
            "a running SDK host cannot submit mobile input even with an interactive registry record",
        );
        assert!(
            world.sessions.caller(320).is_ok(),
            "the ordinary session route stays available"
        );
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .arguments = vec!["claude".into()];
        assert_eq!(
            world.sessions.mobile_claude_runtime(&target, 300),
            Some(runtime.clone())
        );
        let recorded_start = record["procStart"].clone();
        record.as_object_mut().unwrap().remove("procStart");
        std::fs::write(&path, record.to_string()).unwrap();
        assert!(
            world.sessions.mobile_claude_runtime(&target, 300).is_none(),
            "native PID alone cannot prove a session without a start time"
        );
        record["procStart"] = recorded_start;
        std::fs::write(&path, record.to_string()).unwrap();
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .uid = world.sessions.config.uid + 1;
        assert!(
            world.sessions.mobile_claude_runtime(&target, 300).is_none(),
            "another user cannot own this native bridge"
        );
        world
            .table
            .processes
            .lock()
            .unwrap()
            .get_mut(&300)
            .unwrap()
            .uid = world.sessions.config.uid;
        std::fs::write(&path, "{partially-written").unwrap();
        assert!(world.sessions.mobile_claude_runtime(&target, 300).is_none());
        assert_eq!(
            world.sessions.mobile_claude_incarnation(&runtime),
            Some(true),
            "an unreadable registry does not prove that the native process ended"
        );
        std::fs::write(&path, record.to_string()).unwrap();
        world.table.insert(700, process(1, 10));
        assert!(world.sessions.mobile_claude_runtime(&target, 700).is_none());
        record["status"] = serde_json::json!("busy");
        std::fs::write(&path, record.to_string()).unwrap();
        assert!(
            !world
                .sessions
                .mobile_claude_runtime(&target, 300)
                .unwrap()
                .idle
        );
        record["kind"] = serde_json::json!("unknown");
        std::fs::write(&path, record.to_string()).unwrap();
        assert!(world.sessions.mobile_claude_runtime(&target, 300).is_none());
        record["kind"] = serde_json::json!("interactive");
        std::fs::write(&path, record.to_string()).unwrap();
        world.table.insert(300, process(1, 101));
        assert!(
            world.sessions.mobile_claude_runtime(&target, 300).is_none(),
            "recycled PID never inherits the old session"
        );
    }

    /// Any process read: an idle Codex registration must not cause one.
    struct UnreadProcesses;

    impl crate::relay::process::ProcessTable for UnreadProcesses {
        fn process(&self, _: i32) -> Option<crate::relay::process::ProcessInfo> {
            panic!("process read")
        }
        fn all_pids(&self) -> Vec<i32> {
            panic!("process scan")
        }
        fn executable(&self, _: i32) -> Option<PathBuf> {
            panic!("process read")
        }
        fn is_trusted_codex(&self, _: &Path) -> bool {
            panic!("process read")
        }
        fn command_line(&self, _: i32) -> crate::relay::process::CommandLine {
            panic!("process read")
        }
        fn open_files(&self, _: i32) -> Vec<PathBuf> {
            panic!("process read")
        }
        fn cwd(&self, _: i32) -> Option<PathBuf> {
            panic!("process read")
        }
        fn start_clock(&self) -> StartClock {
            StartClock::Ticks
        }
    }

    #[test]
    fn an_idle_codex_registration_reports_no_stall_without_reading_processes() {
        let world = world();
        let injector = LocalInjector::new(
            world.sessions.config.clone(),
            Arc::new(UnreadProcesses),
            CodexRouter::new(Arc::new(UnusedCodexRoutes)),
            ServingPath::default(),
        );
        let target = Target::new(SessionKind::Codex, THREAD);
        assert!(injector.codex_inbox_stall(&target).is_none());
        // A fleet router seen before, with nothing waiting, is not resolved.
        injector.fleet_codex.lock().unwrap().insert(
            target.key(),
            FleetCodexRouter {
                binding: FleetCodexBinding {
                    worker_name: "fleet-codex".into(),
                    pid: 520,
                    start: 52,
                    config: world.sessions.config.codex.clone(),
                },
                router: Arc::new(CodexRouter::new(Arc::new(UnusedCodexRoutes))),
            },
        );
    }
}
