//! The agent sessions on this computer that can be put on the relay.
//!
//! Discovery (Codex threads, Claude Code terminal sessions, Claude app
//! sessions, process trees, liveness, fleet-managed exclusion) is a
//! `SessionDirectory`. The daemon is built with one; until discovery is in,
//! `NoSessions` finds nothing, and registered sessions are offline.

use crate::relay::contract::agents::SessionHolder;
use crate::relay::managed_sessions::{ManagedAuthority, ManagedLaunch};
use crate::relay::process::ProcessInfo;
use crate::relay::store::{SessionKind, Target};
use serde::Serialize;
use std::collections::HashSet;
use std::path::PathBuf;

/// Internal admission evidence. A loaded Codex chat can join without an
/// idle delivery route; this authority can never arrive through an RPC.
#[derive(Clone, Debug)]
pub struct AutomaticCandidate {
    pub session: DiscoveredSession,
    pub(crate) runtime: Option<crate::relay::process::CodexRuntimeProof>,
    /// A source admitted this row; registration must obtain its current yes.
    pub(crate) source_admitted: bool,
}

impl AutomaticCandidate {
    /// Existing providers admit only sessions with an established live route.
    pub fn live(session: DiscoveredSession) -> Option<Self> {
        session.live.then_some(Self {
            session,
            runtime: None,
            source_admitted: false,
        })
    }
}

/// A session found on this computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiscoveredSession {
    pub target: Target,
    pub title: String,
    /// The working directory, when known.
    pub directory: Option<String>,
    pub updated_at_ms: Option<i64>,
    /// The app hosting the session, when it is not the provider's own.
    pub host: Option<String>,
    /// Whether the session can take a message right now.
    pub live: bool,
    /// What holds the session's transcript, where a provider has the
    /// notion. Only Claude Code does: its sessions are held by exactly one
    /// process, which is why a second one cannot resume them.
    pub holder: Option<SessionHolder>,
}

/// Private-to-discovery process identity. Never sent to session clients.
/// The start token is provider-native and compared only for equality.
pub type SessionOwners = std::collections::HashMap<Target, (i32, Option<String>)>;

/// What one discovery pass proved about its rows, beyond the rows.
#[derive(Debug, Default)]
pub struct DiscoveryProof {
    pub owners: SessionOwners,
    /// Rows listed from a provider's history that a complete look at the
    /// processes shows none holds. Empty when the look was incomplete: not
    /// finding a process is no proof. A provider that lists only what runs
    /// has none; one that lists a session it cannot reach yet leaves it out.
    pub ended: HashSet<Target>,
}

impl DiscoveredSession {
    /// The directory's last component, retained for names and Cloud records
    /// whose meaning predates the desktop's filesystem-aware presentation.
    /// A Claude app chat's generated scratch folder is no project, so such a
    /// chat is named by its title.
    pub fn project(&self) -> Option<String> {
        let directory = self.directory.as_deref()?.trim_end_matches('/');
        if crate::relay::claude::app::is_scratch_workspace(directory) {
            return None;
        }
        let name = directory.rsplit('/').next()?;
        (!name.is_empty()).then(|| name.to_string())
    }
}

/// A session's own registry file that exists but cannot be parsed, so the
/// running session it names cannot be identified from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnreadableSessionFile {
    pub path: PathBuf,
    /// The process the file is named after.
    pub pid: i32,
    /// Why it does not parse.
    pub error: String,
}

/// Why no session is named for a caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallerMiss {
    /// No supported live session is among the caller's ancestors, and no
    /// agent process of this user's is either.
    NotASession,
    /// The caller runs under an agent process of this user's, but no one
    /// session can be named for it: the agent holds several sessions or
    /// none, or the tag it set names none of them. Anything that sends as
    /// the person must treat it as a session, not as the person.
    Unattributed,
    /// `Unattributed`, but only because several of the agent's sessions were
    /// starting a command when the caller started.
    /// `SessionDirectory::caller_again` can name the session a moment later,
    /// while the caller still runs.
    Contested(Box<Contest>),
    /// A trusted shared Codex host holds a chat without a rollout or a
    /// durable record. It is still an agent caller, never the person; no
    /// chat can be named without proof that the missing runtime stopped.
    CodexHistoryUnavailable,
    /// A shared Codex transcript witness refused to attribute this caller.
    /// Keep its reason through the socket boundary; it grants no identity.
    CodexWitness(CodexWitnessRefusal),
    /// The nearest session around the caller is running, but its own
    /// registry file does not parse.
    Unreadable(UnreadableSessionFile),
}

/// Distinct failures of the shared stdio Codex transcript witness. These
/// contain no command text, paths or sibling chat identities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexWitnessRefusal {
    ConflictingRollouts,
    RecordedWithoutRollout,
    UninspectableStore,
    HeldChatsChanged,
    NoOpenRollout,
    UnreadableTranscript,
    CommandNotSeen,
    OtherChats,
    AlreadyBound,
}

impl CodexWitnessRefusal {
    /// Internal diagnostic reason, never the public wire error code. Published
    /// clients require HTTP 403 / not_a_relay_session for these refusals.
    pub(crate) fn diagnostic(self) -> (&'static str, &'static str) {
        match self {
            Self::ConflictingRollouts => (
                "codex_rollouts_conflict",
                "The shared Codex host has conflicting open rollouts.",
            ),
            Self::RecordedWithoutRollout => (
                "codex_recorded_rollout_unavailable",
                "A chat held by the shared Codex host has recorded history but no open rollout.",
            ),
            Self::UninspectableStore => (
                "codex_store_uninspectable",
                "A chat held by the shared Codex host has no open rollout and its stores cannot be inspected.",
            ),
            Self::HeldChatsChanged => (
                "codex_held_chats_changed",
                "The shared Codex host changed its held chats while Agent Relay was checking the command. Retry the command.",
            ),
            Self::NoOpenRollout => (
                "codex_rollout_unavailable",
                "The calling Codex chat has no open rollout.",
            ),
            Self::UnreadableTranscript => (
                "codex_transcript_unreadable",
                "A transcript held by the shared Codex host could not be read completely.",
            ),
            Self::CommandNotSeen => (
                "codex_command_not_seen",
                "No pending call in the calling Codex chat proves this command.",
            ),
            Self::OtherChats => (
                "codex_command_ambiguous",
                "Another chat held by the shared Codex host also requested this command; the calling chat cannot be verified.",
            ),
            Self::AlreadyBound => (
                "codex_command_already_bound",
                "The pending Codex command is already bound to another process.",
            ),
        }
    }
}

/// What a lookup proved about a caller that several of an agent's sessions may
/// have started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contest {
    pub caller: ProcessInfo,
    /// The agent process that holds the sessions.
    pub host: ProcessInfo,
    /// What `host` started: the caller, or its ancestor.
    pub child: ProcessInfo,
    /// The ids of the sessions that may have started it.
    pub sessions: Vec<String>,
}

/// Independent presentation discovery domains. A completed domain replaces only
/// its own rows; an unavailable domain keeps its previous rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionPartition {
    Extension(crate::relay::harness::HarnessId),
    Reports,
    Droid,
    All,
    Codex,
    Claude,
    Grok,
    Muse,
    Pi,
    OpenCode,
    Devin,
    CursorCli,
    Copilot,
    Antigravity,
    Aside,
    OpenClaw,
    Hermes,
}

impl SessionPartition {
    pub fn for_target(target: &Target) -> Self {
        match target.kind {
            SessionKind::External => crate::relay::harness::extension::owner(target)
                .map(Self::Extension)
                .unwrap_or(Self::Reports),
            SessionKind::Droid => Self::Droid,
            SessionKind::Codex => Self::Codex,
            SessionKind::ClaudeTerminal | SessionKind::ClaudeCloud => Self::Claude,
            SessionKind::Grok | SessionKind::GrokOpen => Self::Grok,
            SessionKind::MuseOpen => Self::Muse,
            SessionKind::Pi | SessionKind::Omp => Self::Pi,
            SessionKind::OpenCode | SessionKind::OpenCodeOpen => Self::OpenCode,
            SessionKind::Devin => Self::Devin,
            SessionKind::CursorCli => Self::CursorCli,
            SessionKind::Copilot => Self::Copilot,
            SessionKind::Antigravity => Self::Antigravity,
            SessionKind::Aside => Self::Aside,
            SessionKind::OpenClaw => Self::OpenClaw,
            SessionKind::Hermes => Self::Hermes,
        }
    }

    pub fn contains(self, target: &Target) -> bool {
        let owner = Self::for_target(target);
        self == owner || (self == Self::All && owner != Self::Reports)
    }
}

/// Where a session directory reads the organization's forced repositories
/// (`SessionDirectory::forced_repositories_from`).
pub type ForcedRepositories = std::sync::Arc<dyn Fn() -> Vec<String> + Send + Sync>;

pub use crate::relay::native_consumption::ReadTurn as NativeReadTurn;

pub trait SessionDirectory: Send + Sync + 'static {
    /// Trusted helper read in an exact provider-announced turn. Default is
    /// unknown; session tags or a successful GET alone cannot establish it.
    fn native_read_turn(
        &self,
        _pid: i32,
        _target: &Target,
        _message_ref: &str,
        _helper: &std::path::Path,
    ) -> Option<NativeReadTurn> {
        None
    }
    /// Whether this native chat acknowledged the current identity context.
    fn copilot_context_accepted(&self, _sid: &str, _context: &str) -> bool {
        false
    }

    /// The trusted command-line helper selected by the embedding application.
    fn configure_copilot_helper(&self, _executable: std::path::PathBuf) {}

    /// A peer-authenticated Copilot hook; ordinary callers cannot name chats
    /// held by a multiplexing runtime.
    fn copilot_hook(&self, _pid: i32, _payload: &serde_json::Value) -> Option<serde_json::Value> {
        None
    }

    /// The trusted command-line helper for Antigravity hooks.
    fn configure_antigravity_helper(&self, _executable: std::path::PathBuf) {}

    /// A peer-authenticated Antigravity lifecycle hook request. `still_current`
    /// fences workspace/identity-generation changes immediately before claiming
    /// an inbox message.
    fn antigravity_hook(
        &self,
        _pid: i32,
        _payload: &serde_json::Value,
        _still_current: &(dyn Fn() -> bool + Sync),
    ) -> Option<serde_json::Value> {
        None
    }

    /// Binds the Antigravity ticket the helper process `pid` presents
    /// (`antigravity::call`).
    fn antigravity_present(&self, _pid: i32) -> bool {
        false
    }

    /// Resolve the actual advisory after proof, before committing idle.
    fn antigravity_hook_with_advisory(
        &self,
        pid: i32,
        payload: &serde_json::Value,
        still_current: &(dyn Fn() -> bool + Sync),
        take: &mut dyn FnMut() -> bool,
    ) -> Option<serde_json::Value> {
        let answer = self.antigravity_hook(pid, payload, still_current)?;
        take();
        Some(answer)
    }

    /// An Antigravity-owned sidecar may nudge an idle desktop chat whose
    /// current workspace still has an offered hook message.
    fn antigravity_wake_candidate(
        &self,
        _pid: i32,
        _allowed: &(dyn Fn(&str, &str) -> bool + Sync),
        _still_current: &(dyn Fn() -> bool + Sync),
    ) -> Option<String> {
        None
    }

    /// Unique live Claude session config roots, refreshed during discovery.
    /// Ambiguous IDs must be absent. Capability checks use the core's cache.
    fn mobile_claude_config_roots(&self) -> std::collections::BTreeMap<Target, std::path::PathBuf> {
        Default::default()
    }

    /// Provider registry plus kernel identity; never supplied by an incoming message.
    fn mobile_claude_runtime(
        &self,
        _target: &Target,
        _caller_pid: i32,
    ) -> Option<crate::relay::mobile_handoff::Runtime> {
        None
    }

    /// Whether the one live Claude Code session for `target` runs in a host
    /// that owns its input (`claude::host_owns_input`), so no native owner
    /// route can reach it in this process. `None` when that cannot be told.
    /// Grants nothing; it only keeps a fresh owner message off a dead route.
    fn claude_host_owns_input(&self, _target: &Target) -> Option<bool> {
        None
    }

    /// A verified ChatGPT app Codex server holds this exact thread and drains
    /// its queue, but offers no native window-owner route. `None` is unknown.
    /// This is only used before a fresh owner's route is selected.
    fn codex_app_host_owns_input(&self, _target: &Target) -> Option<bool> {
        None
    }

    /// Whether the Claude Code session for `target` waits at its prompt, by
    /// its own registry; `None` when that cannot be told. Unlike
    /// `mobile_claude_runtime` it names no process and grants nothing.
    fn mobile_claude_idle(&self, _target: &Target) -> Option<bool> {
        None
    }

    /// Kernel evidence independent of a provider's registry rewrite.
    /// `None` is unknown and must not revoke a durable native generation.
    fn mobile_claude_incarnation(
        &self,
        _expected: &crate::relay::mobile_handoff::Runtime,
    ) -> Option<bool> {
        None
    }

    /// The sessions on this computer now, without those a fleet worker
    /// already owns. May block; called on a blocking thread.
    fn sessions(&self) -> Vec<DiscoveredSession>;

    /// Blocking. Re-resolve an exact live owner, never start a process.
    fn navigation(&self, _target: &Target) -> crate::relay::contract::agents::SessionNavigation {
        crate::relay::contract::agents::SessionNavigation::unavailable()
    }

    /// Sessions intentionally hidden even when a stored registration exists.
    /// May block; called on a blocking thread.
    fn hidden_sessions(&self) -> std::collections::HashSet<Target> {
        Default::default()
    }

    /// Fixed, disjoint discovery domains. At most one presentation task is
    /// in flight per domain. Legacy directories retain their whole-list pass.
    fn presentation_partitions(&self) -> Vec<SessionPartition> {
        vec![SessionPartition::All]
    }

    /// `None` means unavailable, never an authoritative empty listing.
    fn discover_partition(&self, _partition: SessionPartition) -> Option<Vec<DiscoveredSession>> {
        Some(self.sessions())
    }

    /// Capture owner changes in the same pass as the displayed rows.
    fn discover_with_proof(
        &self,
        partition: SessionPartition,
        _proof: &mut DiscoveryProof,
    ) -> Option<Vec<DiscoveredSession>> {
        self.discover_partition(partition)
    }

    /// Shared fleet ownership refresh, once per cadence rather than per domain.
    fn refresh_presentation_authority(&self) {}

    /// Whether a registered session missing from the listing is still left
    /// out of it, as [`Self::filter_presentation`] leaves its row out.
    /// Must use cached data only.
    fn presentation_hides(&self, _target: &Target) -> bool {
        false
    }

    /// Facts for the rows of `partition`, each with its directory, where
    /// `previous` stands in for what could not be read. May block; called on a background worker.
    fn facts(
        &self,
        _partition: SessionPartition,
        _sessions: &[(Target, Option<String>)],
        _previous: std::collections::HashMap<Target, crate::relay::session_facts::SessionFacts>,
    ) -> std::collections::HashMap<Target, crate::relay::session_facts::SessionFacts> {
        Default::default()
    }

    /// What its provider's records say of one session. May block.
    fn details(
        &self,
        _target: &Target,
        _include: &[crate::relay::contract::agents::SessionDetail],
    ) -> crate::relay::session_facts::AdapterDetails {
        Default::default()
    }

    /// Apply the latest shared authority to both fresh and retained rows.
    /// Must use cached data only; called on the presentation task.
    fn filter_presentation(&self, sessions: Vec<DiscoveredSession>) -> Vec<DiscoveredSession> {
        sessions
    }

    /// Fresh lookup for explicit registration. Never use presentation cache as
    /// authority; platform directories restrict discovery to this provider.
    fn find_session(&self, target: &Target) -> Option<DiscoveredSession> {
        self.sessions()
            .into_iter()
            .find(|row| &row.target == target)
    }

    /// Native title support for this exact session. May block on a provider.
    fn title_capability(
        &self,
        _source: &str,
        _session_id: &str,
    ) -> crate::relay::contract::agents::SessionTitleCapability {
        crate::relay::session_titles::unsupported("Session title editing is unavailable.")
    }

    /// Update provider metadata without starting an agent turn. May block.
    fn set_title(&self, _source: &str, _session_id: &str, _title: &str) -> Result<String, String> {
        Err("Session title editing is unavailable.".into())
    }

    /// Live sessions safe to register without an explicit request. The
    /// default suits synthetic directories; platform discovery overrides it
    /// to reject SDK/print commands and temporary working directories.
    fn auto_activation_sessions(&self) -> Vec<DiscoveredSession> {
        self.sessions()
            .into_iter()
            .filter(|session| session.live)
            .collect()
    }

    /// Internal admission evidence; public discovery is not caller authority.
    fn automatic_candidates(&self) -> Vec<AutomaticCandidate> {
        self.auto_activation_sessions()
            .into_iter()
            .filter_map(AutomaticCandidate::live)
            .collect()
    }

    /// Freshly revalidate internal authority immediately before admission.
    fn automatic_candidate_current(&self, candidate: &AutomaticCandidate) -> bool {
        candidate.runtime.is_none() && candidate.session.live
    }

    /// Runtime presence and deliverability are deliberately distinct.
    fn present_targets(&self, discovered: &[DiscoveredSession]) -> HashSet<Target> {
        discovered
            .iter()
            .filter(|s| s.live)
            .map(|s| s.target.clone())
            .collect()
    }

    /// Of these hand-registered targets, the ones still held by the evidence
    /// their registration accepted. Presence only: never admits or delivers.
    fn registered_present(&self, _targets: &[Target]) -> HashSet<Target> {
        HashSet::new()
    }

    /// This only schedules global discovery and grants no chat identity.
    fn trusted_codex_discovery_signal(&self, _pid: i32) -> bool {
        false
    }

    /// Local-only work signals. Runs off the RPC path; do not read task text or
    /// publish observations. Unknown providers can omit a target.
    fn work_observations(
        &self,
        _targets: &[Target],
    ) -> std::collections::HashMap<Target, crate::relay::session_status::WorkObservation> {
        Default::default()
    }
    /// Called on a bounded discovery worker, outside presentation locks.
    fn timed_work_observations(
        &self,
        targets: &[Target],
        started: i64,
    ) -> std::collections::HashMap<Target, (i64, crate::relay::session_status::WorkObservation)>
    {
        self.work_observations(targets)
            .into_iter()
            .map(|(t, v)| (t, (started, v)))
            .collect()
    }

    /// What each of `sessions` (with its working directory, when known) is
    /// doing, from its own records (`relay::activity`). May block.
    fn activity(
        &self,
        _sessions: &[(Target, Option<String>)],
    ) -> std::collections::HashMap<Target, crate::relay::activity::SessionActivity> {
        std::collections::HashMap::new()
    }

    /// Those of `targets` their own provider records as archived: a
    /// definite yes from the provider, never inferred from a session being
    /// absent, so an ended or unreadable session is not archived. May block.
    /// Told on every reconcile pass whether open Pi sessions join the relay
    /// by themselves, so the Pi extension's banner can say so. May block.
    fn pi_auto_join(&self, _auto_join: bool) {}

    /// Given once, when the core starts, where to read the repositories the
    /// organization makes join the relay by themselves (`relay::repositories`):
    /// a live session in one of them is eligible even in a directory
    /// automatic activation leaves out. It is read on every check, so no
    /// caller can leave an older list in place.
    fn forced_repositories_from(&self, _source: ForcedRepositories) {}

    fn archived(&self, _targets: &[Target]) -> HashSet<Target> {
        HashSet::new()
    }

    /// Those of `targets` whose conversation its own process replaced with
    /// a new one (Claude Code's `/clear`): each with the session running
    /// there now and when it was cleared, in milliseconds since the epoch.
    /// May block.
    fn cleared(&self, _targets: &[Target]) -> Vec<(Target, Target, i64)> {
        Vec::new()
    }

    /// The supported live session the process `pid` runs inside, from the
    /// kernel's evidence alone (its own and its ancestors' pids, start
    /// times, executables, a Codex thread bound to its Codex), whether or
    /// not it is registered or a fleet worker owns it. Never what the
    /// process says about itself. May block.
    fn caller(&self, _pid: i32) -> Result<DiscoveredSession, CallerMiss> {
        Err(CallerMiss::NotASession)
    }

    /// Caller attribution when admitting an action as the signed-in
    /// person. Conflicting evidence can be `Unattributed` here even when
    /// the session socket can name the exact session. May block.
    fn caller_for_person_guard(&self, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
        self.caller(pid)
    }

    /// The session of a caller that was `CallerMiss::Contested`, looked up
    /// again. The sessions it was contested between still count, even closed
    /// since, and a caller that has ended names none, though its pid may by
    /// then be another's. May block.
    fn caller_again(&self, _contest: &Contest) -> Result<DiscoveredSession, CallerMiss> {
        Err(CallerMiss::Unattributed)
    }

    /// The kernel identity of the socket peer before caller attribution
    /// begins. A token fallback must still belong to this process.
    fn caller_process(&self, _pid: i32) -> Option<ProcessInfo> {
        None
    }

    /// The session `claimed`, when `caller(original.pid)` names none only
    /// because the nearest agent process holds several sessions, and
    /// `claimed` is one that very process holds. The process at that pid
    /// must still be `original` before and after the check. A session held
    /// by any other process is never named. The claim itself (a send token)
    /// is checked by the caller of this. May block.
    fn caller_among_held(
        &self,
        _original: ProcessInfo,
        _claimed: &Target,
    ) -> Option<DiscoveredSession> {
        None
    }

    /// The Aside chat `session_id`, when `pid` is a direct child of this
    /// user's Aside daemon and that chat has a turn running
    /// (`relay::aside::bridge_session`, which says what this cannot show).
    /// May block.
    fn aside_bridge_caller(&self, _pid: i32, _session_id: &str) -> Option<DiscoveredSession> {
        None
    }

    /// Whether a turn of the Aside chat `session_id` carries the message or
    /// channel thread `parent`: one still in its queue it has not seen, and
    /// may not answer. May block.
    fn aside_was_shown(&self, _session_id: &str, _parent: &str) -> bool {
        false
    }

    /// Why no Aside chat can call on this platform, where none can.
    fn aside_bridge_unsupported(&self) -> Option<&'static str> {
        None
    }

    /// Sets which Aside chats a waiting message may open Aside for
    /// (`relay::aside::opener`).
    fn aside_opens_for(&self, _may: crate::relay::aside::MayOpen) {}

    /// The OpenCode session `session_id`, when `pid` is itself an OpenCode
    /// process of this user's running Agent Relay's plugin (not a process
    /// under one) whose plugin record holds that session: the plugin asking
    /// for a session of its own process. May block.
    fn opencode_plugin_caller(&self, _pid: i32, _session_id: &str) -> Option<DiscoveredSession> {
        None
    }

    /// Whether this Cursor hook's process ancestry proves the exact
    /// conversation supplied by its payload. Editor hooks need not have
    /// the conversation environment variable that ordinary tools carry.
    /// This is hook authentication only, not generic caller identity.
    fn cursor_hook_matches(&self, pid: i32, conversation: &str) -> bool {
        self.caller(pid).is_ok_and(|session| {
            session.target.kind == crate::relay::store::SessionKind::CursorCli
                && session.target.id == conversation
        })
    }

    /// Whether a hook's nearest trusted writer holds only this Codex thread.
    /// SessionStart lacks a turn id, so a shared writer must defer context.
    /// May block; ordinary caller identity resolution is separate.
    fn holds_codex_thread(&self, _pid: i32, _thread: &str) -> bool {
        false
    }

    /// Whether the requested thread's locally resolved, kernel-held rollout
    /// records this active turn, with trusted writer/uid/start/lock proof.
    /// Consuming hooks cannot use an inherited parent session id alone. May block.
    fn codex_hook_turn_matches(&self, _pid: i32, _thread: &str, _turn: &str) -> bool {
        false
    }

    /// The Codex home `thread` is proven in now, for its hook's inbox
    /// (`codex::stop_hook::HomeHooks`): `Some(None)` for the desktop's
    /// default home, `Some(Some(home))` for another shared home, `None`
    /// while that cannot be proven (in two homes, or its home cannot be
    /// read or is no longer shared). May block.
    fn codex_hook_home(&self, _thread: &str) -> Option<Option<std::path::PathBuf>> {
        Some(None)
    }

    /// Whether no Codex home's catalog holds `thread` yet, and none ever
    /// proved it (a session so new its rollout is not indexed): only then
    /// may its SessionStart name a home before the home is proven. Every
    /// catalog must be readable. May block.
    fn codex_hook_thread_is_new(&self, _thread: &str) -> bool {
        false
    }

    /// Registry files of running sessions that cannot be parsed, so those
    /// sessions are invisible until the file is readable again. May block.
    fn unreadable_session_files(&self) -> Vec<UnreadableSessionFile> {
        Vec::new()
    }

    /// Whether automatic activation would put `session` on the relay, by
    /// the same check `auto_activation_sessions` applies. May block.
    fn auto_activates(&self, _session: &DiscoveredSession) -> bool {
        false
    }

    /// Whether a fleet worker owns `target` now, read fresh from every
    /// broker; an error (safe to show) when any broker cannot be read, so a
    /// second identity is never created on a guess. May block.
    fn fleet_owned(&self, _target: &Target) -> Result<bool, String> {
        Ok(false)
    }

    /// Starts a probe-owned provider endpoint and returns it only after its
    /// immutable kernel/provider binding has been verified and persisted.
    fn launch_managed(&self, _launch: ManagedLaunch) -> Result<DiscoveredSession, String> {
        Err("Managed provider launch is unavailable.".into())
    }

    /// Registers an already-open Grok leader's session with immutable proof.
    /// The directory finds the leader from the kernel; nothing the caller
    /// sends names a process, socket or binding.
    fn register_existing(
        &self,
        _request: crate::relay::existing_session::enablement::OpenLeaderRequest,
    ) -> Result<DiscoveredSession, String> {
        Err("Already-open session registration is unavailable.".into())
    }

    /// The exact binding identity a registration of `target` is pinned to:
    /// for `grok-open`, its live binding's `existing:grok:` reference.
    fn route_binding(&self, _target: &Target) -> Option<String> {
        None
    }

    /// Whether `registration` may speak for its session's live binding: it
    /// is pinned to that binding exactly, or, for a Pi-style extension that
    /// writes a new instance on each `/reload` or resume, the binding follows
    /// its pin's successor chain as delivery does (a pin whose holder still
    /// runs keeps its claim). `false` when there is no live binding.
    fn route_accepts(&self, registration: &crate::relay::store::Registration) -> bool {
        self.route_binding(&registration.target)
            .is_some_and(|live| registration.route_binding.as_deref() == Some(live.as_str()))
    }

    /// The live probe-owned authority for a managed target. Registration
    /// requires an exact match; ordinary discovery cannot manufacture one.
    fn managed_authority(&self, _target: &Target) -> Option<ManagedAuthority> {
        None
    }
}

/// No discovery: no session is found.
pub struct NoSessions;

impl SessionDirectory for NoSessions {
    fn sessions(&self) -> Vec<DiscoveredSession> {
        Vec::new()
    }
}
