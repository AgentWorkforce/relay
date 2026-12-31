//! Open Codex rollout proofs, inode birth time queries, and writer-lock
//! vouching rules.

use super::{codex_thread_of_lock, OpenedFile, ProcessTable};
use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// One open rollout, as evidence about a writer lock the same process holds.
///
/// A descendant can set `CODEX_THREAD_ID` to any lock its ancestor holds, so
/// holding the lock is not enough when there are several. The rollout the
/// trusted Codex itself has open is the evidence: a root session may be
/// claimed, and a subagent session may not, unless a nearer ancestor vouches
/// for that subagent on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RolloutProof {
    /// `session_meta` for this thread with no parent and no subagent spawn.
    Root,
    /// A subagent or guardian review with consistent parent metadata.
    Subagent(String),
}

/// The thread id at the end of `rollout-…-<uuid>.jsonl`.
pub(crate) fn rollout_thread_of_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    let split = stem.len().checked_sub(36)?;
    if !stem.is_char_boundary(split) {
        return None;
    }
    let (prefix, id) = stem.split_at(split);
    if !prefix.ends_with('-') {
        return None;
    }
    let id = id.to_lowercase();
    crate::relay::store::is_uuid(&id).then_some(id)
}

/// How the first record of an open rollout describes `thread`.
///
/// Anything that is not a small `session_meta` for that exact thread is
/// `None`. A child record with inconsistent parent or source metadata is
/// `None`, so it cannot explain an extra lock. The conversation after the
/// first record is never read.
pub(super) fn rollout_proof(path: &Path, thread: &str) -> Option<RolloutProof> {
    const MAX_HEADER: u64 = 128 * 1024;
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(std::io::Read::take(file, MAX_HEADER));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    if line.len() as u64 >= MAX_HEADER || !line.ends_with('\n') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).ok()?;
    if value.get("type")?.as_str()? != "session_meta" {
        return None;
    }
    let payload = value.get("payload")?;
    let id = payload.get("id")?.as_str()?.to_lowercase();
    if id != thread || !crate::relay::store::is_uuid(&id) {
        return None;
    }
    let recorded_parent = payload
        .get("parent_thread_id")
        .and_then(|value| value.as_str())
        .map(|value| value.to_lowercase());
    let spawn_parent = payload
        .pointer("/source/subagent/thread_spawn/parent_thread_id")
        .and_then(|value| value.as_str())
        .map(|value| value.to_lowercase());
    let thread_source = payload
        .get("thread_source")
        .and_then(|value| value.as_str());
    if matches!(thread_source, Some("subagent" | "guardian_review")) {
        let parent = recorded_parent.filter(|parent| crate::relay::store::is_uuid(parent))?;
        // Codex records a guardian review's parent only in session_meta.
        let consistent_source = if thread_source == Some("guardian_review") {
            payload.get("source") == Some(&serde_json::json!({"subagent": {"other": "guardian"}}))
        } else {
            spawn_parent.as_ref() == Some(&parent)
        };
        if !consistent_source || parent == thread {
            return None;
        }
        return Some(RolloutProof::Subagent(parent));
    }
    if recorded_parent.is_some() || spawn_parent.is_some() {
        return None;
    }
    Some(RolloutProof::Root)
}

/// Proofs from rollouts this process has open, keyed by the thread the
/// filename names. Two open rollouts that disagree about one thread leave no
/// proof for it.
pub(super) fn open_rollout_proofs(files: &[PathBuf]) -> BTreeMap<String, RolloutProof> {
    let mut proofs = BTreeMap::new();
    let mut conflicts = BTreeSet::new();
    for path in files {
        let Some(thread) = rollout_thread_of_path(path) else {
            continue;
        };
        let Some(proof) = rollout_proof(path, &thread) else {
            continue;
        };
        if conflicts.contains(&thread) {
            continue;
        }
        match proofs.get(&thread) {
            Some(existing) if existing != &proof => {
                proofs.remove(&thread);
                conflicts.insert(thread);
            }
            Some(_) => {}
            None => {
                proofs.insert(thread, proof);
            }
        }
    }
    proofs
}

/// Birth time of whatever a path lookup finds now, in nanoseconds.
/// Missing birth time fails closed. Callers that have a process fd must use
/// the birth captured with that fd instead of looking the path up again.
pub(crate) fn file_birth_ns(path: &Path) -> Option<i128> {
    #[cfg(target_os = "linux")]
    {
        super::linux_rollout_birth_ns(path)
    }
    #[cfg(target_os = "macos")]
    {
        macos_rollout_birth_ns(path)
    }
    #[cfg(windows)]
    {
        windows_rollout_birth_ns(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = path;
        None
    }
}

/// The creation time NTFS keeps for the path itself (a link is not
/// followed).
#[cfg(windows)]
fn windows_rollout_birth_ns(path: &Path) -> Option<i128> {
    let created = std::fs::symlink_metadata(path).ok()?.created().ok()?;
    let since = created.duration_since(std::time::UNIX_EPOCH).ok()?;
    i128::try_from(since.as_nanos()).ok()
}

#[cfg(target_os = "macos")]
fn macos_rollout_birth_ns(path: &Path) -> Option<i128> {
    // Birth time is on the macOS extension, not `std::os::unix::fs::MetadataExt`.
    use std::os::macos::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(meta.st_birthtime() as i128 * 1_000_000_000 + meta.st_birthtime_nsec() as i128)
}

/// The thread whose open rollout inode is strictly older than every other
/// held thread. Age is `birth_ns` from the open inode, not a fresh lookup
/// of the path. A tie, a lock with no rollout, or a rollout with no birth
/// time is `None`.
pub(super) fn oldest_held_rollout(
    locked: &BTreeSet<String>,
    files: &[OpenedFile],
) -> Option<String> {
    let mut born_at = BTreeMap::<String, i128>::new();
    for file in files {
        let Some(thread) = rollout_thread_of_path(&file.path) else {
            continue;
        };
        if !locked.contains(&thread) {
            continue;
        }
        let born = file.birth_ns?;
        born_at
            .entry(thread)
            .and_modify(|existing| *existing = (*existing).min(born))
            .or_insert(born);
    }
    if born_at.len() != locked.len() {
        return None;
    }
    let mut oldest: Option<(&String, i128)> = None;
    for (thread, born) in &born_at {
        match oldest {
            None => oldest = Some((thread, *born)),
            Some((_, when)) if *born < when => oldest = Some((thread, *born)),
            Some((_, when)) if *born == when => return None,
            _ => {}
        }
    }
    oldest.map(|(thread, _)| thread.clone())
}

/// Whether every lock other than `claimed` is a subagent whose parent chain
/// stays inside `locked` and ends at `claimed`. `claimed` must be the oldest
/// open rollout and that file must be the root session, not a rewritten
/// subagent header. A newer file cannot become the root by editing bytes.
fn cli_multilock_vouches(locked: &BTreeSet<String>, claimed: &str, files: &[OpenedFile]) -> bool {
    if locked.len() < 2 || !locked.contains(claimed) {
        return false;
    }
    if oldest_held_rollout(locked, files).as_deref() != Some(claimed) {
        return false;
    }
    let paths: Vec<PathBuf> = files.iter().map(|file| file.path.clone()).collect();
    let proofs = open_rollout_proofs(&paths);
    if proofs.get(claimed) != Some(&RolloutProof::Root) {
        return false;
    }
    locked
        .iter()
        .filter(|thread| thread.as_str() != claimed)
        .all(|thread| subagent_chain_reaches(thread, claimed, locked, &proofs))
}

/// Whether this Codex process itself vouches for `thread`. An ordinary CLI
/// must hold that lock alone, or hold it as the oldest root rollout while
/// every other lock is a subagent of it. An `app-server` must hold the
/// claimed lock. Callers still decide which process is the ancestor.
pub(crate) fn codex_process_vouches_for_thread(
    table: &dyn ProcessTable,
    pid: i32,
    thread: &str,
) -> bool {
    codex_writer_scope(table, pid, thread, None).is_some()
}

/// A pointer needs proof before its command runs. A shared app-server has
/// to attest the individual tool call, which cannot be checked yet.
pub(crate) fn codex_process_vouches_for_reader(
    table: &dyn ProcessTable,
    pid: i32,
    thread: &str,
    deadline: Option<Instant>,
) -> bool {
    matches!(
        codex_writer_scope(table, pid, thread, deadline),
        Some(CodexWriterScope::Thread)
    )
}

enum CodexWriterScope {
    Thread,
    SharedAppServer,
}

fn codex_writer_scope(
    table: &dyn ProcessTable,
    pid: i32,
    thread: &str,
    deadline: Option<Instant>,
) -> Option<CodexWriterScope> {
    let thread = thread.to_lowercase();
    let files = match deadline {
        Some(deadline) => table.scan_opened_files_before(pid, deadline),
        None => table.scan_opened_files(pid),
    }
    .ok()?;
    let locks = codex_writer_locks(&files);
    let app_server = table.arguments(pid).iter().any(|arg| arg == "app-server");
    if !vouches_from(&files, &locks, app_server, &thread) {
        return None;
    }
    Some(if app_server && locks.len() > 1 {
        CodexWriterScope::SharedAppServer
    } else {
        CodexWriterScope::Thread
    })
}

pub(super) fn codex_writer_locks(files: &[OpenedFile]) -> BTreeSet<String> {
    files
        .iter()
        .filter_map(|file| codex_thread_of_lock(&file.path))
        .collect()
}

/// [`codex_process_vouches_for_thread`] from one observation of the
/// process's open files.
pub(super) fn vouches_from(
    files: &[OpenedFile],
    locked: &BTreeSet<String>,
    app_server: bool,
    thread: &str,
) -> bool {
    if app_server || locked.len() == 1 {
        locked.contains(thread)
    } else {
        cli_multilock_vouches(locked, thread, files)
    }
}

pub(super) fn subagent_chain_reaches(
    start: &str,
    claimed: &str,
    locked: &BTreeSet<String>,
    proofs: &BTreeMap<String, RolloutProof>,
) -> bool {
    let mut current = start.to_string();
    let mut seen = BTreeSet::new();
    while seen.insert(current.clone()) && seen.len() <= locked.len() {
        let Some(RolloutProof::Subagent(parent)) = proofs.get(&current) else {
            return false;
        };
        if !locked.contains(parent) {
            return false;
        }
        if parent == claimed {
            return true;
        }
        current = parent.clone();
    }
    false
}
