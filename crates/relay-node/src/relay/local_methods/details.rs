//! `sessions.details`: what is too long, or changes too often, for a
//! session's `sessions.list` row. Read-only, and read when asked.

use super::discovered_sessions;
use crate::relay::activity;
use crate::relay::contract::agents::{SessionDetail, SessionDetails, SessionDetailsParams};
use crate::relay::daemon::Core;
use crate::relay::session_facts;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// How long one part may take before it is not known, so a slow one does not
/// hold back the others. Clients give up after 10 seconds.
const PART_WITHIN: Duration = Duration::from_secs(6);

pub(super) async fn details(core: &Arc<Core>, params: SessionDetailsParams) -> SessionDetails {
    let SessionDetailsParams { target, include } = params;
    let listed = discovered_sessions(core)
        .into_iter()
        .find(|row| row.target == target);
    let known = || {
        core.store.read(|store| {
            store
                .registration_for(&target)
                .is_some_and(|registration| registration.archived_at.is_none())
        })
    };
    if !super::runs_here(&target) || (listed.is_none() && !known()) {
        return SessionDetails::default();
    }
    let wants = |part| include.contains(&part);
    let directory = listed
        .and_then(|row| row.directory)
        .filter(|directory| !directory.is_empty() && wants(SessionDetail::Uncommitted));
    let uncommitted = async {
        let directory = PathBuf::from(directory?);
        let root = blocking(move || activity::checkout(&directory)).await??;
        let path = core.config.env.get("PATH").map(String::as_str);
        session_facts::uncommitted(Path::new(&root.git.root), path).await
    };
    let records = async {
        if !session_facts::adapter_reads(&include) {
            return None;
        }
        let sessions = core.plugins.sessions.clone();
        let (target, include) = (target.clone(), include.clone());
        blocking(move || sessions.details(&target, &include)).await
    };
    let history = |part| {
        let history = core.plugins.history.clone().filter(|_| wants(part));
        history.map(|history| (history, target.clone()))
    };
    let edits = async {
        let (history, target) = history(SessionDetail::Edits)?;
        blocking(move || history.edits(&target)).await?
    };
    let usage = async {
        let (history, target) = history(SessionDetail::Usage)?;
        blocking(move || history.usage(&target)).await?
    };
    let (uncommitted, records, edits, usage) = tokio::join!(
        within(uncommitted),
        within(records),
        within(edits),
        within(usage)
    );
    let records = records.unwrap_or_default();
    SessionDetails {
        edits,
        uncommitted,
        tasks: records.tasks,
        usage,
        permissions: records.permissions,
    }
}

async fn within<T>(part: impl std::future::Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(PART_WITHIN, part).await.ok()?
}

/// `read` off the async threads; `None` when it panicked.
async fn blocking<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(read).await.ok()
}

#[cfg(test)]
mod tests;
