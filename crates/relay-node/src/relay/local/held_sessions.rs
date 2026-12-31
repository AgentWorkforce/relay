//! The sessions a multi-session host above a caller holds, for a send token
//! (`relay::session_tokens`) to pick among. Only the nearest agent process
//! above the caller counts, and only when it is one of the hosts whose
//! callers are otherwise unattributed for holding several sessions: a Codex
//! app-server, an OpenCode process or managed OpenCode server, or a Cursor
//! window's extension host.
use super::*;

impl LocalSessions {
    /// The sessions the nearest agent process of this user's above `pid`
    /// (itself included) holds, when it is such a host and holds more than
    /// one; empty otherwise, and empty when the nearest agent is any other
    /// (a Claude Code session, a CLI Codex, Grok, Muse, Devin, Cursor CLI,
    /// Factory Droid, Copilot, or a Pi or Oh My Pi extension holder).
    pub(super) fn held_by_host(&self, pid: i32) -> Vec<Target> {
        let table = &*self.table;
        let uid = self.config.uid;
        let claude = claude::registry(&self.config.claude, table);
        let mut current = pid;
        for _ in 0..MAX_ANCESTRY {
            if current <= 1 {
                return Vec::new();
            }
            let Some(process) = table.process(current) else {
                return Vec::new();
            };
            if process.uid == uid {
                if let Some(held) = self.held_at_process(table, &claude, current, uid) {
                    return held;
                }
            }
            current = process.parent;
        }
        Vec::new()
    }

    fn held_at_process(
        &self,
        table: &dyn ProcessTable,
        claude: &claude::Registry,
        current: i32,
        uid: u32,
    ) -> Option<Vec<Target>> {
        if claude.sessions.iter().any(|s| s.pid == current)
            || claude.unreadable.iter().any(|f| f.pid == current)
        {
            return Some(Vec::new());
        }
        if crate::relay::antigravity::proof::is_antigravity_process(table, current, uid) {
            return Some(several_targets(self.antigravity_held(table, current, uid)));
        }
        if cursor_cli::editor::is_editor_host(table, current) {
            return Some(several_targets(
                self.cursor_editor_held(table, current, uid),
            ));
        }
        if crate::relay::opencode::is_opencode_process(table, current) {
            return Some(several_targets(self.opencode_held(current)));
        }
        if let Some(held) = codex_app_server_held(table, current) {
            return Some(several_targets(held));
        }
        if self.is_non_host_agent(table, current) {
            return Some(Vec::new());
        }
        None
    }

    fn antigravity_held(&self, table: &dyn ProcessTable, current: i32, uid: u32) -> Vec<Target> {
        crate::relay::antigravity::proof::attributable(
            &self.config.antigravity,
            table,
            current,
            uid,
        )
        .into_iter()
        .map(|sid| Target::new(SessionKind::Antigravity, sid))
        .collect()
    }

    fn cursor_editor_held(&self, table: &dyn ProcessTable, current: i32, uid: u32) -> Vec<Target> {
        cursor_cli::editor::sessions(&self.config.cursor, table, uid)
            .into_iter()
            .filter(|session| session.host_pid == current)
            .map(|session| Target::new(SessionKind::CursorCli, session.session_id))
            .collect()
    }

    fn is_non_host_agent(&self, table: &dyn ProcessTable, current: i32) -> bool {
        if cursor_cli::editor::is_editor_worker(table, current) {
            return false;
        }
        grok_caller::is_verified_leader(table, current)
            || crate::relay::existing_session::grok::is_leader(&table.arguments(current))
            || crate::relay::muse::is_muse_process(table, current)
            || devin::is_devin_process(table, current)
            || crate::relay::aside::is_daemon(table, current)
            || cursor_cli::is_cursor_process(table, current)
            || crate::relay::hook_agents::is_copilot_process(table, current)
            || super::pi_caller::is_holder(&self.config, table, current)
            || crate::relay::droid::caller(
                &crate::relay::droid::DroidConfig::from_local(&self.config),
                table,
                current,
            )
            .is_some()
    }

    /// The sessions the OpenCode process `holder` holds: a managed server's
    /// managed sessions, or an open OpenCode's plugin record while that
    /// route is on.
    fn opencode_held(&self, holder: i32) -> Vec<Target> {
        let table = &*self.table;
        if table
            .environment_var(holder, crate::relay::opencode_serve::MARKER)
            .is_some()
        {
            return self
                .managed
                .as_deref()
                .map(|managed| crate::relay::opencode::managed::served_by(managed, table, holder))
                .unwrap_or_default()
                .into_iter()
                .map(|binding| Target::new(SessionKind::OpenCode, binding.session_id))
                .collect();
        }
        if !self.config.opencode_open {
            return Vec::new();
        }
        crate::relay::opencode::open_processes(&self.config.opencode, table, self.config.uid)
            .into_iter()
            .filter(|process| process.pid == holder)
            .flat_map(|process| process.sessions)
            .map(|session| Target::new(SessionKind::OpenCodeOpen, session.session_id))
            .collect()
    }
}

fn several_targets(held: Vec<Target>) -> Vec<Target> {
    if held.len() > 1 {
        held
    } else {
        Vec::new()
    }
}

fn codex_app_server_held(table: &dyn ProcessTable, current: i32) -> Option<Vec<Target>> {
    let codex = table
        .executable(current)
        .is_some_and(|exe| table.is_trusted_codex(&exe));
    if !codex {
        return None;
    }
    let app_server = table
        .arguments(current)
        .iter()
        .any(|argument| argument == "app-server");
    if !app_server {
        return Some(Vec::new());
    }
    let held = codex_locked_threads(table, current)
        .into_iter()
        .map(|thread| Target::new(SessionKind::Codex, thread))
        .collect();
    Some(held)
}
