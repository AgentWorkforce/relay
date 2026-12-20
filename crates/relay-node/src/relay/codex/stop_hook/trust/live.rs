//! Reconcile approved disk state with the existing daemon, never a fresh server.

use crate::relay::codex::{
    app_server, processes,
    runner::{CodexRunner, SystemRunner},
};
use crate::relay::process::{ProcessInfo, ProcessTable, StartClock, SystemProcesses};
use std::path::{Path, PathBuf};

struct Owner {
    process: ProcessInfo,
    executable: PathBuf,
    home: PathBuf,
    sqlite_home: PathBuf,
}

/// Run only a connect-only proxy of the trusted, existing owner for this home.
/// A standalone CLI with no matching shared daemon needs no runtime refresh.
pub(in crate::relay::codex::stop_hook) fn refresh(
    home: &Path,
    command: &str,
) -> Result<(), String> {
    refresh_with(
        home,
        command,
        &SystemProcesses::default(),
        &SystemRunner,
        crate::relay::peer::current_uid(),
        crate::platform::home_dir().as_deref(),
    )
}

/// Reconcile with explicit process/proxy providers, preserving owner checks.
pub(in crate::relay::codex::stop_hook) fn refresh_with(
    home: &Path,
    command: &str,
    table: &dyn ProcessTable,
    runner: &dyn CodexRunner,
    uid: u32,
    default_user_home: Option<&Path>,
) -> Result<(), String> {
    let Some(owner) = owner(home, table, uid, default_user_home)? else {
        return Ok(());
    };
    if !owner.current(table) {
        return Err("Codex's hook owner changed before refresh".into());
    }
    // `app-server proxy` connects to the current socket; it does not bootstrap a daemon.
    let mut stream = runner
        .proxy_in_home(&owner.executable, &owner.home, &owner.sqlite_home)
        .map_err(|_| "Could not connect to the existing Codex hook owner".to_string())?;
    if !owner.current(table) {
        return Err("Codex's hook owner changed while connecting".into());
    }
    app_server::refresh_hook_trust(
        stream.as_mut(),
        &owner.home,
        command,
        &super::EVENTS,
        &super::OPTIONAL_EVENTS,
        super::APP_SERVER_TIMEOUT,
    )
    .map_err(|error| format!("Codex's running hook state is not ready: {error}"))?;
    if !owner.current(table) {
        return Err("Codex's hook owner changed during refresh".into());
    }
    Ok(())
}

impl Owner {
    /// A recycled pid or replaced executable is no longer the selected owner.
    fn current(&self, table: &dyn ProcessTable) -> bool {
        !table.zombie(self.process.pid)
            && table.process(self.process.pid) == Some(self.process)
            && table.executable(self.process.pid).as_deref() == Some(&self.executable)
            && table.is_trusted_codex(&self.executable)
            && processes::is_proxied_app_server(table, self.process.pid)
    }
}

/// Relative or unresolved home values provide no ownership proof.
fn absolute(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("A running Codex has an unverifiable home".into());
    }
    path.canonicalize()
        .map_err(|_| "A running Codex home cannot be resolved".into())
}

/// Match a queue-draining terminal's home against its verified writer home.
pub(crate) fn terminal_home_matches(
    table: &dyn ProcessTable,
    pid: i32,
    writer_home: &Path,
    system_home: Option<&Path>,
) -> bool {
    inspect_home(table, pid, || {
        let user_home = |key| {
            table
                .environment_var(pid, key)
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
        };
        let shell_home = user_home("HOME");
        let profile = user_home("USERPROFILE");
        let profile_home = profile.as_deref().or(system_home);
        let primary = codex_home_under(shell_home.as_deref().or(profile_home));
        // Native Windows Codex can keep its state in the profile even
        // when Git Bash gives it a separate HOME. The writer fixes which
        // account is eligible, so the profile must also match that home.
        if table.start_clock() == StartClock::Windows
            && shell_home.is_some()
            && primary.as_deref().ok() != Some(writer_home)
        {
            return codex_home_under(profile_home);
        }
        primary
    })
    .is_ok_and(|home| home == writer_home)
}

/// Match paths::home for a shared daemon. A Git Bash HOME can differ
/// from the profile where the daemon keeps its default files.
pub(crate) fn process_home(
    table: &dyn ProcessTable,
    pid: i32,
    default_user_home: Option<&Path>,
) -> Result<PathBuf, String> {
    inspect_home(table, pid, || {
        let profile = match table.start_clock() {
            StartClock::Windows => table.environment_var(pid, "USERPROFILE"),
            _ => None,
        };
        let user_home = profile
            .filter(|value| !value.trim().is_empty())
            .or_else(|| table.environment_var(pid, "HOME"))
            .map(PathBuf::from);
        codex_home_under(user_home.as_deref().or(default_user_home))
    })
}

/// Resolve a Codex home from the inspectable kernel environment.
fn inspect_home(
    table: &dyn ProcessTable,
    pid: i32,
    default_home: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    if !table.environment_readable(pid) {
        return Err("The running Codex's home cannot be inspected".into());
    }
    if let Some(home) = table
        .environment_var(pid, "CODEX_HOME")
        .filter(|value| !value.trim().is_empty())
    {
        return absolute(Path::new(&home));
    }
    default_home()
}

fn codex_home_under(user_home: Option<&Path>) -> Result<PathBuf, String> {
    let user_home = user_home.ok_or("The running Codex's default home is unknown")?;
    absolute(&user_home.join(".codex"))
}

/// Resolve SQLite state only for the matching owner, never an unrelated home.
pub(crate) fn sqlite_home(
    table: &dyn ProcessTable,
    pid: i32,
    home: &Path,
) -> Result<PathBuf, String> {
    match table
        .environment_var(pid, "CODEX_SQLITE_HOME")
        .filter(|v| !v.trim().is_empty())
    {
        Some(sqlite) => absolute(Path::new(&sqlite)),
        None => Ok(home.to_path_buf()),
    }
}

/// Select one trusted owner for this home; uncertainty is not absence.
fn owner(
    home: &Path,
    table: &dyn ProcessTable,
    uid: u32,
    default_user_home: Option<&Path>,
) -> Result<Option<Owner>, String> {
    let wanted = home
        .canonicalize()
        .map_err(|_| "Codex's hook home cannot be resolved")?;
    let mut found = None;
    for pid in table.all_pids() {
        let Some(process) = table.process(pid).filter(|p| p.uid == uid) else {
            continue;
        };
        if table.zombie(pid) || !processes::is_proxied_app_server(table, pid) {
            continue;
        }
        let Some(executable) = table.executable(pid).filter(|p| table.is_trusted_codex(p)) else {
            continue;
        };
        let home = process_home(table, pid, default_user_home)?;
        if home != wanted {
            continue;
        }
        let candidate = Owner {
            process,
            executable,
            sqlite_home: sqlite_home(table, pid, &home)?,
            home,
        };
        if !candidate.current(table) {
            return Err("Codex's hook owner changed during discovery".into());
        }
        if found.is_some() {
            return Err("Multiple live Codex owners claim this hook home".into());
        }
        found = Some(candidate);
    }
    Ok(found)
}

#[cfg(test)]
#[path = "live/cleanup.rs"]
mod cleanup;
