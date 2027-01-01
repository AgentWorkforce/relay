//! Codex uses a shared delivery router across local runtimes. Its existing
//! fleet, home, hook, queue and IPC checks remain authoritative.
use crate::relay::{
    codex::{
        app_server::drive,
        processes::{self, CodexProcessSession},
        rollout::RolloutSummary,
    },
    contract::agents::SessionNavigation,
    harness::{
        messaging::{MessagePayload, MessagingHarness},
        runtime::{ApprovalChannel, Runtime},
    },
    local::{messaging::sessions::CodexHarness, LocalInjector, LocalSessions},
    process::{is_codex_tui, ProcessInfo, ProcessTable},
    session_status::{SessionWorkSource, WorkObservation},
    store::{SessionKind, Target},
};
use std::sync::Arc;

type Adapter = Runtime<RolloutSummary>;

fn messages(local: Arc<LocalInjector>, runtime: &'static str) -> Arc<dyn MessagingHarness> {
    Arc::new(CodexHarness::new(local, runtime))
}

fn status(summary: &RolloutSummary) -> WorkObservation {
    WorkObservation::new(summary.work_state(), SessionWorkSource::CodexRollout)
        .asking(summary.has_open_question())
}

// Keep the original id for the shared router when only a hook, fleet or
// non-desktop server is known. A route alone proves no focusable owner.
static SHARED: Adapter = Adapter {
    id: "codex",
    messaging: messages,
    status: Some(status),
    approvals: None,
    navigation: None,
};
static TERMINAL: Adapter = Adapter {
    id: "codex-terminal",
    navigation: Some(|_, _, p| SessionNavigation::terminal(p)),
    ..SHARED
};
static DESKTOP: Adapter = Adapter {
    id: "codex-desktop",
    navigation: Some(|_, t, p| SessionNavigation::link(p, format!("codex://threads/{}", t.id))),
    ..SHARED
};
pub(super) static MANAGED: Adapter = Adapter {
    id: "codex-spawned",
    approvals: Some(&ApprovalChannel {
        watch: crate::relay::daemon::Core::watch_spawned_codex,
        recover_on_restart: false,
        label: "Codex",
        pending: drive::work_requests,
        open: drive::pending_approvable,
        answer: drive::answer,
        choose: drive::answer_choice,
        requires_native_input: false,
        check_process: false,
    }),
    ..SHARED
};
pub(super) const ALL: &[&Adapter] = &[&MANAGED, &DESKTOP, &TERMINAL, &SHARED];

/// A vouched-for reader can be a child tool. Only the trusted Codex process
/// itself can be a navigation target. Deduplicate resume + writer evidence.
pub(super) fn owner(
    table: &dyn ProcessTable,
    uid: u32,
    records: &[CodexProcessSession],
) -> Option<(&'static Adapter, ProcessInfo)> {
    let mut found: Option<(&Adapter, ProcessInfo)> = None;
    for record in records {
        let pid = record.pid;
        let Some(p) = table
            .process(pid)
            .filter(|p| p.start == record.start && p.uid == uid && !table.zombie(pid))
        else {
            continue;
        };
        if !table
            .executable(pid)
            .is_some_and(|exe| table.is_trusted_codex(&exe))
        {
            continue;
        }
        // A child carrying CODEX_THREAD_ID is liveness evidence only.
        // Require a held writer lock or this process's exact resume argv.
        if record.authorizes_callers
            && !crate::relay::process::resume_argument(&table.arguments(pid))
                .is_some_and(|thread| thread.eq_ignore_ascii_case(&record.thread))
        {
            continue;
        }
        let adapter =
            if !record.authorizes_callers && processes::is_codex_app_codex(table, uid, pid) {
                &DESKTOP
            } else if table.has_terminal(pid)
                && !table.arguments(pid).is_empty()
                && is_codex_tui(table, pid)
            {
                &TERMINAL
            } else {
                &SHARED
            };
        if let Some((previous, existing)) = &found {
            if existing != &p {
                return None;
            }
            if previous.id != SHARED.id {
                continue;
            }
        }
        found = Some((adapter, p));
    }
    found
}

pub(super) fn observing(
    table: &dyn ProcessTable,
    uid: u32,
    records: &[CodexProcessSession],
    thread: &str,
) -> &'static Adapter {
    if drive::driving(thread) {
        return &MANAGED;
    }
    owner(table, uid, records).map_or(&SHARED, |(adapter, _)| adapter)
}

fn resolve(
    table: &dyn ProcessTable,
    uid: u32,
    target: &Target,
    config: Option<crate::relay::codex::CodexConfig>,
) -> Option<(&'static Adapter, ProcessInfo)> {
    let records =
        processes::sessions_in_homes(table, uid, &[(target.id.to_lowercase(), config?)].into());
    owner(table, uid, &records)
}

pub(crate) fn managed_message(runtime: &str, target: &Target, payload: &MessagePayload) -> bool {
    runtime == MANAGED.id
        && payload.registration().is_some_and(|r| {
            r.target == *target
                && r.spawn
                    .as_ref()
                    .is_some_and(|s| s.harness == super::ID.name() && s.taken_over_at.is_none())
        })
}

pub(crate) fn message_runtime(
    local: &LocalInjector,
    target: &Target,
    payload: Option<&MessagePayload>,
) -> Option<&'static Adapter> {
    if target.kind != SessionKind::Codex {
        return None;
    }
    if let Some(payload) = payload {
        if managed_message(MANAGED.id, target, payload) {
            return Some(&MANAGED);
        }
    }
    let (config, table) = local.runtime_context();
    Some(
        resolve(
            table,
            config.uid,
            target,
            local.runtime_codex_home(&target.id),
        )
        .map_or(&SHARED, |(adapter, _)| adapter),
    )
}

pub(super) fn navigate(local: &LocalSessions, target: &Target) -> SessionNavigation {
    let table = local.processes();
    if let Some((adapter, p)) = resolve(
        table,
        local.configuration().uid,
        target,
        local.rollout_homes()(&target.id),
    ) {
        if table.process(p.pid).as_ref() == Some(&p) {
            return adapter.plan(local, target, &p);
        }
    }
    SessionNavigation::unavailable()
}
