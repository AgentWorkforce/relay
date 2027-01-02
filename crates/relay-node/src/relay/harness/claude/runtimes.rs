//! One process registry serves several Claude Code runtimes. The input
//! channel wins over host classification, as in the original delivery order.
use super::{channel, requests};
use crate::relay::{
    claude::{self, Registry, TerminalSession},
    contract::agents::SessionNavigation,
    harness::{
        messaging::MessagePayload,
        runtime::{ApprovalChannel, Runtime},
    },
    local::{messaging::claude::*, LocalConfig, LocalInjector, LocalSessions},
    process::{claude_start_matches, ProcessTable},
    session_status::{SessionWorkSource, WorkObservation},
    store::{SessionKind, Target},
};
use std::{path::Path, sync::Arc};

type Adapter = Runtime<TerminalSession>;
pub(super) static MANAGED: Adapter = Adapter {
    id: "claude-spawned",
    messaging: |local, _| Arc::new(ClaudeSpawnedHarness::new(local)),
    status: Some(status),
    approvals: Some(&ApprovalChannel {
        watch: crate::relay::daemon::Core::watch_spawned_claude,
        recover_on_restart: true,
        label: "Claude",
        pending: requests::work_requests,
        open: requests::pending_approvable,
        answer: requests::answer,
        choose: requests::answer_choice,
        requires_native_input: true,
        check_process: true,
    }),
    // Handover is explicit. A focus request may never take over a process.
    navigation: None,
};

static DESKTOP: Adapter = Adapter {
    id: "claude-desktop-local",
    messaging: |local, _| Arc::new(ClaudeDesktopLocalHarness::new(local)),
    status: Some(status),
    approvals: None,
    navigation: Some(|local, target, process| {
        let root = local
            .configuration()
            .claude
            .app_sessions
            .as_deref()
            .and_then(Path::parent);
        root.and_then(|p| desktop_id(&p.join("claude-code-sessions"), &target.id))
            .map(|id| {
                SessionNavigation::link(process, format!("claude://code/continue?session={id}"))
            })
            .unwrap_or_else(SessionNavigation::unavailable)
    }),
};

static TERMINAL: Adapter = Adapter {
    id: "claude-terminal",
    messaging: |local, _| Arc::new(ClaudeTerminalHarness::new(local)),
    status: Some(status),
    approvals: None,
    navigation: Some(|_, _, p| SessionNavigation::terminal(p)),
};

static CLOUD: Adapter = Adapter {
    id: "claude-cloud",
    messaging: |local, _| Arc::new(ClaudeCloudHarness::new(local)),
    status: None,
    approvals: None,
    navigation: None,
};

pub(super) const ALL: &[&Adapter] = &[&MANAGED, &DESKTOP, &TERMINAL, &CLOUD];

fn status(session: &TerminalSession) -> WorkObservation {
    WorkObservation {
        state: super::sessions::registry(session.status.as_deref()),
        source: SessionWorkSource::ClaudeRegistry,
    }
}

fn managed(config: &LocalConfig, id: &str) -> bool {
    config
        .spawn_logs
        .as_deref()
        .is_some_and(|logs| channel::has_input(logs, id))
}

pub(super) fn classify(
    config: &LocalConfig,
    table: &dyn ProcessTable,
    registry: &Registry,
    session: &TerminalSession,
) -> &'static Adapter {
    if managed(config, &session.session_id) {
        &MANAGED
    } else if claude::is_app_hosted_chat(table, session, registry)
        || claude::is_conductor_chat(table, config.uid, session, &registry.sessions)
    {
        &DESKTOP
    } else {
        &TERMINAL
    }
}

pub(crate) fn message_runtime(
    local: &LocalInjector,
    target: &Target,
    _: Option<&MessagePayload>,
) -> Option<&'static Adapter> {
    let (config, table) = local.runtime_context();
    match target.kind {
        SessionKind::ClaudeCloud => Some(&CLOUD),
        SessionKind::ClaudeTerminal => {
            if managed(config, &target.id) {
                return Some(&MANAGED);
            }
            let registry = claude::registry(&config.claude, table);
            // Messaging still proves the peer at delivery. Prefer a verified
            // process but retain the legacy route even with duplicate rows.
            let Some(session) = registry
                .sessions
                .iter()
                .filter(|s| s.session_id == target.id)
                .min_by_key(|s| current(config, table, s).is_none())
            else {
                return Some(&TERMINAL);
            };
            Some(classify(config, table, &registry, session))
        }
        _ => None,
    }
}

/// Legacy records without a process start are discoverable, but a reused
/// PID must never refresh stale work or become a focus target.
pub(super) fn current(
    config: &LocalConfig,
    table: &dyn ProcessTable,
    session: &TerminalSession,
) -> Option<crate::relay::process::ProcessInfo> {
    let p = table.process(session.pid)?;
    (p.uid == config.uid
        && !table.zombie(p.pid)
        && claude_start_matches(table.start_clock(), session.proc_start.as_deref()?, &p))
    .then_some(p)
}

pub(super) fn navigate(local: &LocalSessions, target: &Target) -> SessionNavigation {
    fn resolve(local: &LocalSessions, target: &Target) -> Option<SessionNavigation> {
        if target.kind != SessionKind::ClaudeTerminal {
            return None;
        }
        let (config, table) = (local.configuration(), local.processes());
        let registry = claude::read_registry(&config.claude, table);
        let mut matches = registry
            .sessions
            .iter()
            .filter(|s| s.session_id == target.id);
        let session = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let p = current(config, table, session)?;
        let adapter = classify(config, table, &registry, session);
        // A peer-inbox fallback, or a different app using stream-json, is
        // insufficient proof of a navigable TTY or Claude Desktop identity.
        if (adapter.id == TERMINAL.id && !claude::is_interactive_terminal(table, session))
            || (adapter.id == DESKTOP.id && !claude::app::is_app_chat(table, session, &registry))
        {
            return None;
        }
        let plan = adapter.plan(local, target, &p);
        (table.process(p.pid).as_ref() == Some(&p)).then_some(plan)
    }
    resolve(local, target).unwrap_or_else(SessionNavigation::unavailable)
}

/// Claude's Desktop id is different from the CLI id. Match the unarchived
/// metadata across accounts and refuse conflicting or malformed identities.
pub(crate) fn desktop_id(root: &Path, id: &str) -> Option<String> {
    let mut found = None;
    for org in dir_entries(root)?.into_iter().filter(|p| p.is_dir()) {
        for account in dir_entries(&org)?.into_iter().filter(|p| p.is_dir()) {
            for file in dir_entries(&account)?
                .into_iter()
                .filter(|p| p.extension().is_some_and(|s| s == "json"))
            {
                let Some(key) = matching_desktop_session(&file, id)? else {
                    continue;
                };
                if found.as_deref().is_some_and(|old| old != key) {
                    return None;
                }
                found = Some(key);
            }
        }
    }
    found
}

fn dir_entries(dir: &Path) -> Option<Vec<std::path::PathBuf>> {
    if !dir.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    std::fs::read_dir(dir)
        .ok()?
        .map(|entry| entry.ok().map(|value| value.path()))
        .collect()
}

fn matching_desktop_session(file: &Path, id: &str) -> Option<Option<String>> {
    let meta = file.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 1_048_576 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    if value["cliSessionId"].as_str() != Some(id) || value["isArchived"] == true {
        return Some(None);
    }
    let key = value["sessionId"].as_str()?;
    valid_desktop_key(key).then(|| Some(key.to_owned()))
}

pub(super) fn valid_desktop_key(key: &str) -> bool {
    key.strip_prefix("local_").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.len() <= 64
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}
