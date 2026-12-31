//! Paseo-hosted `muse serve` discovery and remembered session store paths.

use super::{
    active_sessions, is_muse_process, session_log, MuseConfig, RegistrySession, COURIER_MARKER,
};
use crate::relay::existing_session::platform;
use crate::relay::process::ProcessTable;
use crate::relay::store::is_uuid;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// A `muse serve` host. Paseo starts one per agent; a TUI does not say `serve`.
fn is_serve(arguments: &[String]) -> bool {
    arguments.iter().any(|argument| argument == "serve")
}

/// The Muse store of `pid`: `XDG_DATA_HOME/muse` when that path is absolute,
/// else `~/.local/share/muse` of that process's own `HOME`. A relative path
/// names nothing. The probe's environment decides no store.
fn store_of(table: &dyn ProcessTable, pid: i32) -> Option<MuseConfig> {
    if let Some(root) = table.environment_var(pid, "XDG_DATA_HOME") {
        let root = PathBuf::from(root.trim());
        return root.is_absolute().then(|| MuseConfig {
            data_dir: root.join("muse"),
        });
    }
    let home = PathBuf::from(table.environment_var(pid, "HOME")?.trim());
    home.is_absolute().then(|| MuseConfig {
        data_dir: home.join(".local").join("share").join("muse"),
    })
}

/// One `muse serve` session Paseo is driving.
pub(super) struct PaseoSession {
    pub(super) session_id: String,
    /// `PASEO_AGENT_ID`. Paseo's daemon addresses the agent by this id;
    /// the Muse session id is not an agent id.
    agent_id: String,
    pid: i32,
    title: Option<String>,
    /// The store `store_of` proved the session log in. Delivery reads and
    /// writes this store, which can differ from the probe's.
    store: MuseConfig,
}

impl From<PaseoSession> for RegistrySession {
    fn from(session: PaseoSession) -> Self {
        RegistrySession {
            session_id: session.session_id,
            pid: session.pid,
            workspace_label: None,
            session_name: session.title,
            // Paseo is driving this session as a person's chat. The TUI
            // registry, which would say `message_capable`, does not record it.
            message_capable: true,
        }
    }
}

/// Muse sessions Paseo is driving. Each is a `muse serve` of this user under
/// the packaged Paseo helper, with no other Muse process between it and that
/// helper, and the session id is the one that helper's agent record names
/// for `PASEO_AGENT_ID`, accepted only when that process's own Muse session
/// log for the id exists. The store is the process's `XDG_DATA_HOME` or
/// `~/.local/share` of its `HOME`, never the probe's. A courier the probe
/// launched is not one. The pid is the serve process.
pub(super) fn paseo_sessions(table: &dyn ProcessTable, uid: u32) -> Vec<PaseoSession> {
    paseo_candidates(table, uid, true)
}

/// Preserve ambiguous owners for live evidence, even when discovery collapses them.
pub(crate) fn status_candidates(
    config: &MuseConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<OpenSession> {
    active_sessions(config, table, uid)
        .into_iter()
        .map(|session| OpenSession {
            session,
            store: config.clone(),
            paseo_agent: None,
        })
        .chain(
            paseo_candidates(table, uid, false)
                .into_iter()
                .map(|p| OpenSession {
                    store: p.store.clone(),
                    paseo_agent: Some(p.agent_id.clone()),
                    session: p.into(),
                }),
        )
        .collect()
}

fn paseo_candidates(table: &dyn ProcessTable, uid: u32, dedup: bool) -> Vec<PaseoSession> {
    // As `active_sessions`: none on Windows.
    if !platform::SUPPORTED {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for pid in table.all_pids() {
        let Some(process) = table.process(pid).filter(|process| process.uid == uid) else {
            continue;
        };
        if !is_muse_process(table, pid)
            || !is_serve(&table.arguments(pid))
            || !crate::relay::paseo::under_daemon_excluding(table, uid, pid, &|ancestor| {
                is_muse_process(table, ancestor)
            })
            || !table.environment_readable(pid)
            || table.environment_var(pid, COURIER_MARKER).is_some()
        {
            continue;
        }
        let Some(agent_id) = table.environment_var(pid, "PASEO_AGENT_ID") else {
            continue;
        };
        let Some(cwd) = table.environment_var(pid, "PASEO_AGENT_CWD") else {
            continue;
        };
        let cwd = crate::relay::paseo::normalize_directory(&cwd);
        if !Path::new(&cwd).is_absolute() {
            continue;
        }
        let Some(paseo_home) = crate::relay::paseo::home_of(table, pid) else {
            continue;
        };
        let Some(recorded) = crate::relay::paseo::muse_agent(&paseo_home, &agent_id, &cwd) else {
            continue;
        };
        let Some(store) = store_of(table, pid) else {
            continue;
        };
        if session_log(&store, &recorded.session_id).is_none()
            || (dedup && !seen.insert(recorded.session_id.clone()))
        {
            continue;
        }
        // A pid recycled while this was read is not the session.
        if table.process(pid) != Some(process) {
            continue;
        }
        found.push(PaseoSession {
            session_id: recorded.session_id,
            agent_id,
            pid,
            title: recorded.title,
            store,
        });
    }
    found.sort_by(|left, right| left.session_id.cmp(&right.session_id));
    found
}

/// A session that is open, plus the Muse store its log lives in. A TUI's
/// store is the config the registry was read from. A Paseo `muse serve`
/// session's store is that process's own, which the receipt and the answer
/// read. `paseo_agent` is set only for that serve process: Paseo's daemon
/// injects by agent id, and a TUI still uses the courier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenSession {
    pub session: RegistrySession,
    pub store: MuseConfig,
    pub paseo_agent: Option<String>,
}

/// The registry session `session_id`, or the Paseo `muse serve` session of
/// that id when the registry does not name it.
pub fn open_session(
    config: &MuseConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Option<OpenSession> {
    active_sessions(config, table, uid)
        .into_iter()
        .find(|session| session.session_id == session_id)
        .map(|session| OpenSession {
            session,
            store: config.clone(),
            paseo_agent: None,
        })
        .or_else(|| {
            paseo_sessions(table, uid)
                .into_iter()
                .find(|session| session.session_id == session_id)
                .map(|session| OpenSession {
                    paseo_agent: Some(session.agent_id.clone()),
                    store: session.store.clone(),
                    session: RegistrySession::from(session),
                })
        })
}

/// The registry session whose process is `pid`, or the Paseo `muse serve`
/// process of that pid when the registry does not name it.
pub fn session_for_pid(
    config: &MuseConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
) -> Option<RegistrySession> {
    active_sessions(config, table, uid)
        .into_iter()
        .find(|session| session.pid == pid)
        .or_else(|| {
            paseo_sessions(table, uid)
                .into_iter()
                .find(|session| session.pid == pid)
                .map(RegistrySession::from)
        })
}

/// Remember the absolute Muse data directory a live session's log lives in,
/// beside the delivery journal (`…/existing-muse-sessions/journal` →
/// `…/stores/<session>`). A Paseo `muse serve` can exit before its reply is
/// read; the process store is only visible while that process is alive.
/// A session id that is not a UUID, or a data directory that is not
/// absolute, is not recorded. IO errors are ignored.
pub fn remember_store(journal_dir: &Path, session_id: &str, store: &MuseConfig) {
    let Some(path) = store_memory_file(journal_dir, session_id) else {
        return;
    };
    if !store.data_dir.is_absolute() {
        return;
    }
    let Some(data_dir) = store.data_dir.to_str() else {
        return;
    };
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let _ = std::fs::write(path, data_dir);
}

/// The store `remember_store` wrote for `session_id`, when the file names an
/// absolute data directory. A relative path is ignored.
pub fn remembered_store(journal_dir: &Path, session_id: &str) -> Option<MuseConfig> {
    let path = store_memory_file(journal_dir, session_id)?;
    let text = std::fs::read_to_string(path).ok()?;
    let data_dir = PathBuf::from(text.trim());
    if !data_dir.is_absolute() {
        return None;
    }
    Some(MuseConfig { data_dir })
}

fn store_memory_file(journal_dir: &Path, session_id: &str) -> Option<PathBuf> {
    if !is_uuid(session_id) {
        return None;
    }
    Some(journal_dir.with_file_name("stores").join(session_id))
}
