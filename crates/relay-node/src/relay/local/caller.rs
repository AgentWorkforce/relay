//! Caller attribution for `LocalSessions`: identifying the nearest live
//! session ancestor of a process speaking to the relay socket.

use super::*;

fn outside_miss(pid: i32, under_codex: bool, reason: &'static str) -> CallerMiss {
    // An ordinary caller outside every session is the person at the
    // bridge, not a rejected agent. Only agent-bound refusals log.
    if under_codex {
        crate::relay::diagnostics::attribution_refused(pid, reason);
        crate::relay::diagnostics::attribution_refused(pid, "codex_walk_executable_untrusted");
        CallerMiss::Unattributed
    } else {
        CallerMiss::NotASession
    }
}

fn is_codex_executable_name(table: &dyn ProcessTable, pid: i32) -> bool {
    table
        .executable(pid)
        .is_some_and(|exe| exe.file_stem().is_some_and(|name| name == "codex"))
}

fn refused_walk(
    pid: i32,
    code: &'static str,
    result: Result<Target, CallerMiss>,
) -> Result<Target, CallerMiss> {
    result.inspect_err(|_| crate::relay::diagnostics::attribution_refused(pid, code))
}

struct WalkFrame<'a> {
    pid: i32,
    caller: ProcessInfo,
    below: Option<ProcessInfo>,
    claude: &'a claude::Registry,
    stop_at_grok_leaders: bool,
    caller_use: CallerUse,
}

impl LocalSessions {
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
    pub(super) fn caller_target(&self, pid: i32) -> Result<Target, CallerMiss> {
        self.caller_target_for(pid, CallerUse::Session)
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
    pub(super) fn caller_target_for(
        &self,
        pid: i32,
        caller_use: CallerUse,
    ) -> Result<Target, CallerMiss> {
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
            return self.resolve_codex_tag(pid, &claude);
        }
        // Grok gives each tool process its session's id as
        // `GROK_SESSION_ID`, the way Codex gives `CODEX_THREAD_ID`. It
        // decides alone, once the process is proven to run under a Grok
        // leader of this user and Grok lists that session.
        if let Some(result) = self.resolve_grok_tag(pid, opencode_nearest, devin_nearest, &claude) {
            return result;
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
        let found = self.walk_caller(pid, &claude, stop_at_grok_leaders, caller_use);
        self.finish_caller_walk(pid, &claude, opencode_nearest, codex_tag_gate, found)
    }

    fn resolve_codex_tag(&self, pid: i32, claude: &claude::Registry) -> Result<Target, CallerMiss> {
        // An app-server running several chats holds every one of their
        // locks, so the tag alone picks among them unproven. Such a
        // caller is named only when the app-server itself reports the
        // tagged chat running the caller's own command (its
        // `CODEX_TOOL_CALL_ID`), which no other chat can forge; otherwise
        // it is nobody, as under a Grok leader below. One chat per
        // app-server (or a CLI) is unaffected. The gate and the thread's
        // voucher read the app-server's locks once, together
        // (`codex_tagged_caller`).
        match crate::relay::process::codex_tagged_caller(&*self.table, pid, self.config.uid) {
            crate::relay::process::CodexTag::Named(id) => Ok(Target::new(SessionKind::Codex, id)),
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
            crate::relay::process::CodexTag::Nobody => Err(self.tag_miss(pid, claude)),
        }
    }

    fn resolve_grok_tag(
        &self,
        pid: i32,
        opencode_nearest: bool,
        devin_nearest: bool,
        claude: &claude::Registry,
    ) -> Option<Result<Target, CallerMiss>> {
        let session_id = self
            .table
            .environment_var(pid, "GROK_SESSION_ID")
            .map(|id| id.trim().to_lowercase())
            .filter(|id| !opencode_nearest && !devin_nearest && is_uuid(id))?;
        let result = self
            .grok_target(pid, &session_id)
            .ok_or_else(|| self.tag_miss(pid, claude))
            .inspect_err(|_| {
                crate::relay::diagnostics::attribution_refused(pid, "grok_tag_unproven")
            });
        Some(result)
    }

    fn finish_caller_walk(
        &self,
        pid: i32,
        claude: &claude::Registry,
        opencode_nearest: bool,
        codex_tag_gate: Result<(), &'static str>,
        found: Result<Target, CallerMiss>,
    ) -> Result<Target, CallerMiss> {
        let resolved = match found {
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
                    && !self.opencode_is_nearest(pid, claude) =>
            {
                crate::relay::diagnostics::attribution_refused(pid, "opencode_host_lost");
                Err(CallerMiss::Unattributed)
            }
            result => result,
        };
        if matches!(&resolved, Err(miss) if !matches!(miss, CallerMiss::NotASession)) {
            if let Err(reason) = codex_tag_gate {
                crate::relay::diagnostics::attribution_refused(pid, reason);
            }
        }
        resolved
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
    pub(super) fn antigravity_caller(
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
        for _ in 0..MAX_ANCESTRY {
            if current <= 1 {
                return Err(outside_miss(
                    pid,
                    under_codex,
                    "caller_walk_no_session_ancestor",
                ));
            }
            // An intermediate of another user (a `sudo`, say) is walked
            // past; only a session of this user's can be the caller's.
            let Some(process) = table.process(current) else {
                return Err(outside_miss(
                    pid,
                    under_codex,
                    "caller_walk_process_unreadable",
                ));
            };
            let caller = *caller.get_or_insert(process);
            #[cfg(test)]
            if current == pid {
                table.after_first_caller_read();
            }
            if process.uid == uid {
                let frame = WalkFrame {
                    pid,
                    caller,
                    below,
                    claude,
                    stop_at_grok_leaders,
                    caller_use,
                };
                if let Some(found) = self.walk_own_ancestor(&frame, process) {
                    return found;
                }
                under_codex |= is_codex_executable_name(table, current);
            }
            current = process.parent;
            below = Some(process);
        }
        Err(outside_miss(pid, under_codex, "caller_walk_ancestry_limit"))
    }

    fn walk_own_ancestor(
        &self,
        frame: &WalkFrame<'_>,
        process: ProcessInfo,
    ) -> Option<Result<Target, CallerMiss>> {
        let table = &*self.table;
        let current = process.pid;
        if let Some(found) = self.claude_caller(frame.claude, process, frame.below.as_ref()) {
            return Some(refused_walk(frame.pid, "caller_walk_claude_refused", found));
        }
        // This process is a running Claude Code session whose own
        // registry file does not parse. It is the caller's nearest
        // session, so the walk ends here rather than naming an outer
        // one, and the caller learns which file to look at.
        if let Some(file) = frame.claude.unreadable.iter().find(|f| f.pid == current) {
            return Some(Err(CallerMiss::Unreadable(file.clone())));
        }
        if lock_held::unattributed_runtime(table, current, frame.stop_at_grok_leaders) {
            crate::relay::diagnostics::attribution_refused(
                frame.pid,
                "caller_walk_unattributed_runtime",
            );
            return Some(Err(CallerMiss::Unattributed));
        }
        self.walk_non_claude_ancestor(frame, process)
    }

    fn walk_non_claude_ancestor(
        &self,
        frame: &WalkFrame<'_>,
        process: ProcessInfo,
    ) -> Option<Result<Target, CallerMiss>> {
        let table = &*self.table;
        let current = process.pid;
        // The nearest OpenCode process must vouch for the shell's
        // session. The walk stops here even if no session can be named.
        if crate::relay::opencode::is_opencode_process(table, current) {
            let found = self
                .opencode_caller(frame.caller, process, frame.caller_use)
                .ok_or(CallerMiss::Unattributed);
            return Some(refused_walk(
                frame.pid,
                "caller_walk_opencode_unproven",
                found,
            ));
        }
        // Muse gives a tool process no session id, only a call id, but
        // its runtime registry records each open TUI's pid, and a Paseo
        // `muse serve` is itself the session. Stopping at any Muse means a
        // courier's tools are the courier, which is never registered, and
        // never the person's session or an outer one.
        if let Some(found) = self.muse_walk_target(frame.pid, process) {
            return Some(found);
        }
        // A Pi or Oh My Pi harness running Agent Relay's extension: the
        // one binding it is the proven live holder of, or nobody.
        if let Some(found) =
            pi_caller::caller(&self.config, table, current, process, frame.below.as_ref())
        {
            return Some(refused_walk(frame.pid, "caller_walk_pi_unproven", found));
        }
        if crate::relay::antigravity::proof::is_antigravity_process(table, current, self.config.uid)
        {
            let found = self.antigravity_caller(frame.caller, process, frame.below, &[]);
            return Some(refused_walk(
                frame.pid,
                "caller_walk_antigravity_unproven",
                found,
            ));
        }
        if let Some(found) = lock_held::caller(&self.config, table, frame.pid, current, process) {
            return Some(refused_walk(
                frame.pid,
                "caller_walk_lock_holder_unproven",
                found,
            ));
        }
        self.codex_resume_target(frame.pid, process)
    }

    fn muse_walk_target(
        &self,
        pid: i32,
        process: ProcessInfo,
    ) -> Option<Result<Target, CallerMiss>> {
        let table = &*self.table;
        if !self.config.muse_open || !crate::relay::muse::is_muse_process(table, process.pid) {
            return None;
        }
        let session = crate::relay::muse::session_for_pid(
            &self.config.muse,
            table,
            self.config.uid,
            process.pid,
        );
        let same = table.process(process.pid) == Some(process);
        let found = session
            .filter(|_| same)
            .map(|session| Target::new(SessionKind::MuseOpen, session.session_id))
            .ok_or(CallerMiss::Unattributed);
        Some(refused_walk(pid, "caller_walk_muse_unproven", found))
    }

    fn codex_resume_target(
        &self,
        pid: i32,
        process: ProcessInfo,
    ) -> Option<Result<Target, CallerMiss>> {
        let table = &*self.table;
        let current = process.pid;
        let trusted = table
            .executable(current)
            .is_some_and(|exe| table.is_trusted_codex(&exe));
        if !trusted {
            return None;
        }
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
            crate::relay::diagnostics::attribution_refused(pid, "codex_walk_resume_unproven");
        }
        Some(
            thread
                .filter(|_| same)
                .map(|id| Target::new(SessionKind::Codex, id))
                .ok_or(CallerMiss::Unattributed),
        )
    }
}
