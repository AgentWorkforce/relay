//! Lifecycle hooks supply dated, non-authoritative phase evidence. Each
//! runtime separately proves the session is still held by that incarnation.
use super::*;
use crate::relay::{antigravity as agy, session_status::hook::Phase};

fn work(phase: Phase) -> WorkObservation {
    observed(match phase {
        Phase::InProgress => State::InProgress,
        Phase::Idle => State::Idle,
        Phase::Unknown => State::Unknown,
    })
}

fn samples<E>(
    local: &LocalSessions,
    targets: &[&Target],
    wrap: fn(Phase) -> E,
    mut read: impl FnMut(&str) -> Option<(ProcessInfo, (i64, Phase))>,
) -> HashMap<Target, (i64, E)> {
    let table = local.processes();
    targets
        .iter()
        .copied()
        .filter_map(|t| {
            let (p, (at, phase)) = read(&t.id)?;
            (p.uid == local.config.uid && !table.zombie(p.pid) && table.process(p.pid) == Some(p))
                .then(|| (t.clone(), (at, wrap(phase))))
        })
        .collect()
}

// Headless commands can inherit a terminal device from a calling shell.
fn interactive(table: &dyn ProcessTable, pid: i32) -> bool {
    let args = table.arguments(pid);
    table.has_terminal(pid)
        && !args.is_empty()
        && !args.iter().any(|arg| {
            matches!(
                arg.split('=').next(),
                Some(
                    "-p" | "--print"
                        | "--prompt"
                        | "--headless"
                        | "--input-format"
                        | "--non-interactive"
                )
            )
        })
}

pub(crate) struct Cursor(Phase);
impl Cursor {
    pub(super) fn map(&self) -> WorkObservation {
        work(self.0)
    }
    fn holder(
        local: &LocalSessions,
        rows: &[cursor_cli::HeldSession],
        sid: &str,
        cli_only: bool,
    ) -> Option<ProcessInfo> {
        let config = &local.config.cursor;
        let table = local.processes();
        let cli = rows.iter().find(|r| r.session_id == sid);
        let editor = cursor_cli::editor::live(config, table, local.config.uid, sid);
        let pid = match (cli, editor) {
            (Some(row), None)
                if cursor_cli::held_session(config, table, row.pid).as_deref() == Some(sid) =>
            {
                row.pid
            }
            (None, Some(editor))
                if !cli_only && !cursor_cli::held_anywhere(table, local.config.uid, sid) =>
            {
                editor.host_pid
            }
            _ => return None,
        };
        table
            .process(pid)
            .filter(|p| p.uid == local.config.uid && !table.zombie(pid))
    }
}

impl KindEvidence for Cursor {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        let config = &local.config.cursor;
        let rows = cursor_cli::held_sessions(config, local.processes(), local.config.uid);
        samples(local, targets, Self, |sid| {
            let p = Self::holder(local, &rows, sid, false)?;
            Some((p, cursor_cli::wait::activity(config, sid, p)?))
        })
    }
    fn owner(local: &LocalSessions, t: &Target) -> Option<ProcessInfo> {
        let table = local.processes();
        let rows = cursor_cli::held_sessions(&local.config.cursor, table, local.config.uid);
        let p = Self::holder(local, &rows, &t.id, true)?;
        (interactive(table, p.pid) && !cursor_cli::editor::is_editor_worker(table, p.pid))
            .then_some(p)
    }
}

pub(crate) struct Devin(Phase);
impl Devin {
    pub(super) fn map(&self) -> WorkObservation {
        work(self.0)
    }
    fn holder(
        local: &LocalSessions,
        rows: &[devin::HeldSession],
        sid: &str,
    ) -> Option<ProcessInfo> {
        let pid = rows.iter().find(|r| r.session_id == sid)?.pid;
        let table = local.processes();
        let p = table.process(pid)?;
        (p.uid == local.config.uid
            && !table.zombie(pid)
            && devin::held_session(&local.config.devin, table, pid).as_deref() == Some(sid))
        .then_some(p)
    }
}
impl KindEvidence for Devin {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        let config = &local.config.devin;
        let rows = devin::held_sessions(config, local.processes(), local.config.uid);
        samples(local, targets, Self, |sid| {
            let p = Self::holder(local, &rows, sid)?;
            Some((p, devin::activity::sample(config, sid, p)?))
        })
    }
    fn owner(local: &LocalSessions, t: &Target) -> Option<ProcessInfo> {
        let table = local.processes();
        let rows = devin::held_sessions(&local.config.devin, table, local.config.uid);
        let p = Self::holder(local, &rows, &t.id)?;
        let args = table.arguments(p.pid);
        if !interactive(table, p.pid) {
            return None;
        }
        if args.iter().any(|a| a == "acp") {
            // A desktop/managed ACP server has no proven CLI terminal.
            let parent = table.process(p.parent)?;
            if parent.uid != p.uid
                || !devin::is_devin_process(table, parent.pid)
                || table.zombie(parent.pid)
                || !interactive(table, parent.pid)
                || table.terminal_path(parent.pid) != table.terminal_path(p.pid)
                || rows.iter().any(|r| {
                    r.pid != p.pid
                        && table.process(r.pid).is_some_and(|other| {
                            other.parent == parent.pid || other.pid == parent.pid
                        })
                })
            {
                return None;
            }
        }
        Some(p)
    }
}

pub(crate) struct Antigravity(Phase);
impl Antigravity {
    pub(super) fn map(&self) -> WorkObservation {
        work(self.0)
    }
}
impl KindEvidence for Antigravity {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        let config = &local.config.antigravity;
        if !config.enabled() {
            return HashMap::new();
        }
        let Some(rows) = agy::owners(config, local.processes(), local.config.uid) else {
            return HashMap::new();
        };
        samples(local, targets, Self, |sid| {
            let (p, _) = *rows.get(sid)?;
            Some((p, agy::activity(config, sid, p)?))
        })
    }
    fn owner(local: &LocalSessions, t: &Target) -> Option<ProcessInfo> {
        let table = local.processes();
        let config = &local.config.antigravity;
        let uid = local.config.uid;
        let (p, host) = *agy::owners(config, table, uid)?.get(&t.id)?;
        if host != agy::Host::Cli || !interactive(table, p.pid) || table.zombie(p.pid) {
            return None;
        }
        let held = agy::proof::held_by(config, table, p, host, uid);
        (held.len() == 1 && held[0] == t.id).then_some(p)
    }
}
