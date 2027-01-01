//! Runtime presence is sufficient for admission, never for caller identity
//! or deciding which chat receives hook output.
use super::*;

#[derive(Clone, Debug)]
pub struct CodexRuntimeProof {
    process: ProcessInfo,
    executable: PathBuf,
    thread: String,
    rollout: PathBuf,
    birth: i128,
    rollout_key: Option<(u64, u64)>,
    lock: PathBuf,
    lock_birth: Option<i128>,
    lock_key: Option<(u64, u64)>,
}

impl CodexRuntimeProof {
    /// Canonical thread id bound to the held rollout and writer lock.
    pub(crate) fn thread(&self) -> &str {
        &self.thread
    }

    pub(crate) fn process_id(&self) -> i32 {
        self.process.pid
    }

    fn is_interactive_terminal(&self, table: &dyn ProcessTable) -> bool {
        let pid = self.process.pid;
        table.has_terminal(pid) && is_codex_tui(table, pid)
    }

    /// A terminal that owns this root chat drains its own queue. Only return
    /// the executable bound to the proof, after rechecking the live writer.
    pub(crate) fn terminal_executable(
        &self,
        table: &dyn ProcessTable,
        uid: u32,
        home: &Path,
    ) -> Option<&Path> {
        (self.is_interactive_terminal(table) && self.current(table, uid, home))
            .then_some(&self.executable)
    }

    /// Codex can leave `has_user_event` unset for a real composer, Android
    /// Remote Control, or terminal turn. Read its attribution in the held
    /// root rollout. The `user` trigger requires an interactive terminal.
    pub(crate) fn has_native_user_turn(&self, table: &dyn ProcessTable) -> bool {
        const MAX_SCAN: u64 = 512 * 1024;
        if file_birth_ns(&self.rollout) != Some(self.birth)
            || file_key(&self.rollout) != self.rollout_key
            || rollout_proof(&self.rollout, &self.thread) != Some(RolloutProof::Root)
        {
            return false;
        }
        let Ok(file) = std::fs::File::open(&self.rollout) else {
            return false;
        };
        let mut reader = std::io::BufReader::new(std::io::Read::take(file, MAX_SCAN));
        let mut line = String::new();
        for _ in 0..64 {
            line.clear();
            if reader.read_line(&mut line).ok().is_none_or(|n| n == 0) || !line.ends_with('\n') {
                return false;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                return false;
            };
            if value["type"] != "event_msg" || value["payload"]["type"] != "task_started" {
                continue;
            }
            let payload = &value["payload"];
            let attribution = &payload["turn_attribution"];
            let Some(turn) = payload["turn_id"].as_str() else {
                continue;
            };
            let user_trigger = match attribution["turn_trigger"].as_str() {
                Some("composer" | "remote_android") => true,
                Some("user") => self.is_interactive_terminal(table),
                _ => false,
            };
            if crate::relay::store::is_uuid(turn)
                && user_trigger
                && attribution["turn_id"].as_str() == Some(turn)
                && attribution["root_turn_id"].as_str() == Some(turn)
                && attribution
                    .get("parent_turn_id")
                    .is_some_and(serde_json::Value::is_null)
                && attribution
                    .get("initiating_agent_path")
                    .is_some_and(serde_json::Value::is_null)
            {
                return file_birth_ns(&self.rollout) == Some(self.birth)
                    && file_key(&self.rollout) == self.rollout_key;
            }
        }
        false
    }

    /// Whether this proof's writer lock is under `home`'s
    /// `thread-writer-locks/`: the Codex home the runtime holds the chat in.
    pub(crate) fn in_home(&self, home: &Path) -> bool {
        home.canonicalize()
            .is_ok_and(|home| lock_in_home(&self.lock, &home))
    }

    /// Revalidate process incarnation, executable, held lock and rollout.
    pub(crate) fn current(&self, table: &dyn ProcessTable, uid: u32, home: &Path) -> bool {
        let Ok(home) = home.canonicalize() else {
            return false;
        };
        if !self.rollout.starts_with(&home)
            || !lock_in_home(&self.lock, &home)
            || file_key(&self.rollout) != self.rollout_key
            || file_key(&self.lock) != self.lock_key
            || self.process.uid != uid
            || table.process(self.process.pid) != Some(self.process)
            || table.zombie(self.process.pid)
            || table.executable(self.process.pid).as_ref() != Some(&self.executable)
            || !table.is_trusted_codex(&self.executable)
        {
            return false;
        }
        let matches = |files: &[OpenedFile]| {
            files
                .iter()
                .any(|f| f.path == self.lock && f.birth_ns == self.lock_birth)
                && files.iter().any(|f| {
                    f.birth_ns == Some(self.birth)
                        && f.path.canonicalize().ok().as_ref() == Some(&self.rollout)
                })
        };
        let before = table.opened_files(self.process.pid);
        if !matches(&before)
            || file_birth_ns(&self.rollout) != Some(self.birth)
            || rollout_proof(&self.rollout, &self.thread) != Some(RolloutProof::Root)
        {
            return false;
        }
        matches(&table.opened_files(self.process.pid))
            && table.process(self.process.pid) == Some(self.process)
            && file_birth_ns(&self.rollout) == Some(self.birth)
            && file_key(&self.rollout) == self.rollout_key
            && file_key(&self.lock) == self.lock_key
    }
}

fn trusted_codex_process(
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    trusted: &mut BTreeMap<PathBuf, bool>,
) -> Option<(ProcessInfo, PathBuf)> {
    let process = table.process(pid).filter(|p| p.uid == uid)?;
    if table.zombie(pid) {
        return None;
    }
    let executable = table.executable(pid)?;
    let is_trusted = *trusted
        .entry(executable.clone())
        .or_insert_with(|| table.is_trusted_codex(&executable));
    is_trusted.then_some((process, executable))
}

struct PidEvidence<'a> {
    process: ProcessInfo,
    executable: &'a Path,
    locks: &'a BTreeMap<String, &'a OpenedFile>,
    headers: &'a BTreeMap<String, RolloutProof>,
    before: &'a [OpenedFile],
    after: &'a [OpenedFile],
}

fn held_path(files: &[OpenedFile], path: &Path, birth: Option<i128>) -> bool {
    files
        .iter()
        .any(|f| f.path.as_path() == path && f.birth_ns == birth)
}

fn proof_for_rollout(evidence: &PidEvidence<'_>, path: PathBuf) -> Option<CodexRuntimeProof> {
    let thread = rollout_thread_of_path(&path)?;
    if evidence.headers.get(&thread) != Some(&RolloutProof::Root) {
        return None;
    }
    let rollout = path.canonicalize().ok()?;
    let birth = file_birth_ns(&rollout)?;
    let lock = evidence.locks.get(&thread)?;
    if !held_path(evidence.after, &lock.path, lock.birth_ns)
        || !held_path(evidence.after, &path, Some(birth))
        || !held_path(evidence.before, &path, Some(birth))
    {
        return None;
    }
    let rollout_key = file_key(&rollout);
    let lock_key = file_key(&lock.path);
    #[cfg(unix)]
    if rollout_key.is_none() || lock_key.is_none() {
        return None;
    }
    Some(CodexRuntimeProof {
        process: evidence.process,
        executable: evidence.executable.to_path_buf(),
        thread,
        rollout_key,
        rollout,
        birth,
        lock: lock.path.clone(),
        lock_birth: lock.birth_ns,
        lock_key,
    })
}

fn proofs_for_process(
    table: &dyn ProcessTable,
    process: ProcessInfo,
    executable: &Path,
    home: &Path,
) -> Vec<CodexRuntimeProof> {
    let before = table.opened_files(process.pid);
    let locks: BTreeMap<_, _> = before
        .iter()
        .filter(|f| lock_in_home(&f.path, home))
        .filter_map(|f| Some((codex_thread_of_lock(&f.path)?, f)))
        .collect();
    if locks.is_empty() {
        return Vec::new();
    }
    let mut paths: Vec<_> = before
        .iter()
        .filter_map(|f| {
            let thread = rollout_thread_of_path(&f.path)?;
            let birth = f.birth_ns?;
            (locks.contains_key(&thread)
                && f.path.canonicalize().ok()?.starts_with(home)
                && file_birth_ns(&f.path) == Some(birth))
            .then(|| f.path.clone())
        })
        .collect();
    paths.sort();
    paths.dedup();
    let headers = open_rollout_proofs(&paths);
    let after = table.opened_files(process.pid);
    if table.process(process.pid) != Some(process) {
        return Vec::new();
    }
    let evidence = PidEvidence {
        process,
        executable,
        locks: &locks,
        headers: &headers,
        before: &before,
        after: &after,
    };
    paths
        .into_iter()
        .filter_map(|path| proof_for_rollout(&evidence, path))
        .collect()
}

/// Enumerate hosts, not shell descendants bearing inherited thread tags.
pub(crate) fn codex_runtime_proofs(
    table: &dyn ProcessTable,
    uid: u32,
    home: &Path,
) -> Vec<CodexRuntimeProof> {
    let Ok(home) = home.canonicalize() else {
        return Vec::new();
    };
    let mut found: BTreeMap<String, CodexRuntimeProof> = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();
    let mut trusted = BTreeMap::new();
    for pid in table.all_pids() {
        let Some((process, executable)) = trusted_codex_process(table, pid, uid, &mut trusted)
        else {
            continue;
        };
        for proof in proofs_for_process(table, process, &executable, &home) {
            let thread = proof.thread.clone();
            if found.insert(thread.clone(), proof).is_some() {
                ambiguous.insert(thread);
            }
        }
    }
    found
        .into_iter()
        .filter(|(id, _)| !ambiguous.contains(id))
        .map(|(_, p)| p)
        .collect()
}

/// A copied profile's lock cannot confer authority on this catalog.
/// `home` is already canonical.
pub(crate) fn lock_in_home(path: &Path, home: &Path) -> bool {
    path.canonicalize()
        .ok()
        .is_some_and(|lock| lock.parent() == Some(home.join("thread-writer-locks").as_path()))
}

/// Unix replacements can share a creation timestamp when they happen
/// rapidly; device and inode bind the exact named file as well. Other
/// platforms retain the existing kernel-held creation-time evidence.
#[cfg(unix)]
fn file_key(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
/// Other platforms retain their existing held-file creation-time proof.
fn file_key(_: &Path) -> Option<(u64, u64)> {
    None
}

/// A SessionStart may nudge global discovery without selecting any chat.
pub(crate) fn trusted_codex_host(table: &dyn ProcessTable, pid: i32, uid: u32) -> bool {
    let mut chain = Vec::new();
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        let Some(process) = table.process(current).filter(|p| p.uid == uid && p.pid > 1) else {
            return false;
        };
        chain.push(process);
        if table
            .executable(current)
            .is_some_and(|exe| table.is_trusted_codex(&exe))
        {
            return chain.iter().all(|p| table.process(p.pid) == Some(*p));
        }
        current = process.parent;
    }
    false
}
