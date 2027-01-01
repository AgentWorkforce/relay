//! Fleet-managed Codex worker discovery and process-binding verification.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FleetCodexBinding {
    pub(super) worker_name: String,
    pub(super) pid: i32,
    pub(super) start: u64,
    pub(super) config: CodexConfig,
}

pub(super) struct FleetCodexRouter {
    pub(super) binding: FleetCodexBinding,
    pub(super) router: Arc<CodexRouter>,
}

pub(super) enum FleetCodexResolution {
    NotManaged,
    Bound(FleetCodexBinding),
    Unavailable(String),
    Refused(String),
}

pub(super) enum FleetCodexResolutionRouter {
    NotManaged,
    Bound(Arc<CodexRouter>),
    Unavailable(String),
    Refused(String),
}

#[derive(Debug)]
pub(super) enum FleetCodexBindingError {
    Unavailable(String),
    Refused(String),
}

impl FleetCodexBindingError {
    #[cfg(test)]
    pub(super) fn reason(&self) -> &str {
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

fn live_worker_roots(
    table: &dyn ProcessTable,
    worker: &Worker,
    uid: u32,
) -> Result<Vec<(i32, ProcessInfo)>, FleetCodexBindingError> {
    let hinted_roots: Vec<i32> = [worker.pid, worker.worker_pid]
        .into_iter()
        .flatten()
        .filter_map(|pid| i32::try_from(pid).ok())
        .collect();
    let roots: Vec<(i32, ProcessInfo)> = hinted_roots
        .iter()
        .copied()
        .filter_map(|pid| {
            table
                .process(pid)
                .filter(|process| process.uid == uid)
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
    Ok(roots)
}

fn fleet_codex_candidates(
    table: &dyn ProcessTable,
    roots: &[(i32, ProcessInfo)],
    uid: u32,
    target_id: &str,
) -> (Vec<(i32, ProcessInfo, PathBuf)>, bool) {
    let mut candidates = Vec::new();
    let mut saw_terminal_codex = false;
    for pid in table.all_pids() {
        let Some(process) = table.process(pid).filter(|process| process.uid == uid) else {
            continue;
        };
        if !roots
            .iter()
            .any(|(root, _)| descends_from(table, pid, *root, uid))
            || !codex::processes::is_terminal_codex(table, pid)
        {
            continue;
        }
        saw_terminal_codex = true;
        let locked = codex_locked_threads(table, pid);
        if locked.len() != 1 || !locked.contains(target_id) || table.process(pid) != Some(process) {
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
    (candidates, saw_terminal_codex)
}

fn select_fleet_candidate<'a>(
    candidates: &'a [(i32, ProcessInfo, PathBuf)],
    saw_terminal_codex: bool,
) -> Result<&'a (i32, ProcessInfo, PathBuf), FleetCodexBindingError> {
    let [candidate] = candidates else {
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
    Ok(candidate)
}

fn codex_home_from_env(
    table: &dyn ProcessTable,
    pid: i32,
    default_home: &Path,
) -> Result<PathBuf, FleetCodexBindingError> {
    match table.environment_var(pid, "CODEX_HOME") {
        Some(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            if !path.is_absolute() {
                return Err(FleetCodexBindingError::Refused(
                    "The fleet Codex process has an invalid CODEX_HOME.".into(),
                ));
            }
            Ok(path)
        }
        _ => Ok(default_home.to_path_buf()),
    }
}

fn codex_sqlite_home_from_env(
    table: &dyn ProcessTable,
    pid: i32,
    worker_name: &str,
) -> Result<PathBuf, FleetCodexBindingError> {
    match table.environment_var(pid, "CODEX_SQLITE_HOME") {
        Some(raw) if !raw.trim().is_empty() => {
            let path = PathBuf::from(raw.trim());
            if !path.is_absolute() || fleet_worker_name(table, pid).as_deref() != Some(worker_name)
            {
                return Err(FleetCodexBindingError::Refused(
                    "The fleet Codex process has an invalid CODEX_SQLITE_HOME.".into(),
                ));
            }
            Ok(path)
        }
        _ => Err(FleetCodexBindingError::Unavailable(
            "The fleet Codex process has no isolated SQLite home yet.".into(),
        )),
    }
}

pub(super) fn verified_fleet_codex_binding(
    config: &LocalConfig,
    table: &dyn ProcessTable,
    worker: &Worker,
    target: &Target,
) -> Result<FleetCodexBinding, FleetCodexBindingError> {
    let roots = live_worker_roots(table, worker, config.uid)?;
    let (candidates, saw_terminal_codex) =
        fleet_codex_candidates(table, &roots, config.uid, &target.id);
    if roots
        .iter()
        .any(|(pid, process)| table.process(*pid) != Some(*process))
    {
        return Err(FleetCodexBindingError::Unavailable(
            "The fleet Codex worker process changed during verification.".into(),
        ));
    }
    let (pid, process, executable) = select_fleet_candidate(&candidates, saw_terminal_codex)?;
    if worker
        .session_id
        .as_deref()
        .is_some_and(|session| !session.eq_ignore_ascii_case(&target.id))
    {
        return Err(FleetCodexBindingError::Refused(
            "The fleet worker reports a different Codex thread.".into(),
        ));
    }
    let home = codex_home_from_env(table, *pid, &config.codex.home)?;
    let sqlite_home = codex_sqlite_home_from_env(table, *pid, &worker.name)?;
    Ok(FleetCodexBinding {
        worker_name: worker.name.clone(),
        pid: *pid,
        start: process.start,
        config: CodexConfig {
            startup_executable: None,
            ipc_socket: home.join("ipc/ipc.sock"),
            home,
            sqlite_home,
            executable: Some(executable.clone()),
        },
    })
}

fn worker_matches_target(
    worker: &Worker,
    target: &Target,
    exact_names: &HashSet<String>,
    catalog_names: &HashSet<String>,
    cached: Option<&FleetCodexBinding>,
) -> bool {
    worker.managed_target().as_ref() == Some(target)
        || exact_names.contains(&worker.name)
        || catalog_names.contains(&worker.name)
        || cached.is_some_and(|binding| binding.worker_name == worker.name)
}

fn cached_binding_resolution(
    table: &dyn ProcessTable,
    uid: u32,
    binding: &FleetCodexBinding,
    catalog_names: &HashSet<String>,
) -> FleetCodexResolution {
    if catalog_names.contains(&binding.worker_name) {
        return FleetCodexResolution::Unavailable(
            "The fleet Codex worker is restarting its provider process.".into(),
        );
    }
    match table.process(binding.pid) {
        Some(process) if process.start == binding.start && process.uid == uid => {
            FleetCodexResolution::Unavailable(
                "The fleet worker registration is temporarily unavailable.".into(),
            )
        }
        Some(_) => FleetCodexResolution::Refused("The fleet Codex process was replaced.".into()),
        None if table.process_gone(binding.pid) => {
            FleetCodexResolution::Refused("The fleet Codex process ended.".into())
        }
        None => FleetCodexResolution::Unavailable(
            "The fleet Codex process could not be verified.".into(),
        ),
    }
}

fn resolve_fleet_outcome(
    table: &dyn ProcessTable,
    uid: u32,
    bound: &[FleetCodexBinding],
    unavailable: Option<String>,
    refused: Option<String>,
    cached: Option<FleetCodexBinding>,
    catalog_names: &HashSet<String>,
) -> FleetCodexResolution {
    match (bound, unavailable, refused, cached) {
        ([binding], _, _, _) => FleetCodexResolution::Bound(binding.clone()),
        ([], Some(reason), _, _) => FleetCodexResolution::Unavailable(reason),
        ([], None, Some(reason), _) => FleetCodexResolution::Refused(reason),
        ([], None, None, Some(binding)) => {
            cached_binding_resolution(table, uid, &binding, catalog_names)
        }
        ([], None, None, None) if !catalog_names.is_empty() => FleetCodexResolution::Unavailable(
            "The fleet broker has not published this local Codex worker yet.".into(),
        ),
        ([], None, None, None) => FleetCodexResolution::NotManaged,
        _ => FleetCodexResolution::Refused(
            "More than one fleet worker claims this Codex thread.".into(),
        ),
    }
}

impl LocalInjector {
    /// Resolves a broker-owned Codex target to the exact provider process
    /// and that process's isolated SQLite home. Broker I/O is attempted only
    /// after trusted local fleet SQLite-home evidence or a cached binding.
    /// An exact writer lock binds immediately; a still-starting provider stays
    /// unavailable instead of falling through to the desktop Codex queue.
    pub(super) fn fleet_codex_binding(&self, target: &Target) -> FleetCodexResolution {
        let exact_names = local_fleet_codex_names(&self.config, &*self.table, target);
        let catalog_names = local_fleet_codex_catalog_names(&self.config, &*self.table, target);
        let cached = self
            .fleet_codex
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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
            if !worker_matches_target(
                &worker,
                target,
                &exact_names,
                &catalog_names,
                cached.as_ref(),
            ) {
                continue;
            }
            match verified_fleet_codex_binding(&self.config, &*self.table, &worker, target) {
                Ok(binding) => bound.push(binding),
                Err(FleetCodexBindingError::Unavailable(reason)) => unavailable = Some(reason),
                Err(FleetCodexBindingError::Refused(reason)) => refused = Some(reason),
            }
        }
        resolve_fleet_outcome(
            &*self.table,
            self.config.uid,
            &bound,
            unavailable,
            refused,
            cached,
            &catalog_names,
        )
    }
}
