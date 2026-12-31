//! Locating Codex rollout files and inspecting whether durable history exists.

use super::super::threads;
use super::super::CodexConfig;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Codex files rollouts as `sessions/<year>/<month>/<day>/`.
const SESSION_DEPTH: usize = 4;

/// Where Codex keeps `thread`'s rollout: the thread row's `rollout_path`,
/// else the one `sessions/**/rollout-*-<thread>.jsonl` under Codex home
/// (builds whose state database has no rollout column).
pub fn rollout_path(config: &CodexConfig, thread: &str) -> Option<PathBuf> {
    if !crate::relay::store::is_uuid(thread) {
        return None;
    }
    if let Some(path) = threads::rollout_column(config, thread) {
        return Some(PathBuf::from(path));
    }
    let suffix = format!("-{}.jsonl", thread.to_lowercase());
    find_rollout(&config.home.join("sessions"), &suffix, 0)
}

/// What Codex's durable stores establish about writer locks without open
/// rollouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DurableHistory {
    /// Every lock is absent from every inspectable Codex store. This does not
    /// distinguish a never-written chat from deleted history and is not proof
    /// that its runtime shutdown completed.
    Absent,
    /// At least one lock has a database row or rollout.
    Recorded,
    /// Some required store could not be inspected.
    Uninspectable,
}

/// A writer lock can precede a chat's first turn, while deletion can remove all
/// three durable records. This scan reports that store state only: it cannot
/// observe whether deletion submitted and completed the chat runtime's
/// shutdown. Any unreadable state is unknown.
pub(crate) fn durable_history(config: &CodexConfig, threads: &BTreeSet<String>) -> DurableHistory {
    if threads.is_empty()
        || threads
            .iter()
            .any(|thread| !crate::relay::store::is_uuid(thread))
    {
        return DurableHistory::Uninspectable;
    }
    match threads::none_recorded(config, threads) {
        Some(true) => {}
        Some(false) => return DurableHistory::Recorded,
        None => return DurableHistory::Uninspectable,
    }
    let suffixes: BTreeSet<String> = threads
        .iter()
        .map(|thread| format!("-{}", thread.to_lowercase()))
        .collect();
    for (directory, max_depth, missing_ok) in [
        (config.home.join("sessions"), SESSION_DEPTH, false),
        (config.home.join("archived_sessions"), 0, true),
    ] {
        match no_rollout(&directory, &suffixes, 0, max_depth, missing_ok) {
            Some(true) => {}
            Some(false) => return DurableHistory::Recorded,
            None => return DurableHistory::Uninspectable,
        }
    }
    DurableHistory::Absent
}

/// A complete scan of Codex's session tree. Unlike `find_rollout`, this
/// distinguishes no match from a directory that could not be inspected. The
/// archive collection is optional until Codex first archives a session, but an
/// existing collection must be completely readable.
fn no_rollout(
    directory: &Path,
    suffixes: &BTreeSet<String>,
    depth: usize,
    max_depth: usize,
    missing_root_ok: bool,
) -> Option<bool> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error)
            if depth == 0 && missing_root_ok && error.kind() == std::io::ErrorKind::NotFound =>
        {
            return missing_directory_absent(directory);
        }
        Err(_) => return None,
    };
    for entry in entries {
        if !entry_is_absent(entry.ok()?, suffixes, depth, max_depth)? {
            return Some(false);
        }
    }
    Some(true)
}

fn missing_directory_absent(directory: &Path) -> Option<bool> {
    match std::fs::symlink_metadata(directory) {
        Err(metadata) if metadata.kind() == std::io::ErrorKind::NotFound => Some(true),
        _ => None,
    }
}

fn entry_is_absent(
    entry: std::fs::DirEntry,
    suffixes: &BTreeSet<String>,
    depth: usize,
    max_depth: usize,
) -> Option<bool> {
    let kind = entry.file_type().ok()?;
    if kind.is_file() {
        let name = entry.file_name();
        return Some(!is_matching_rollout(&name.to_string_lossy(), suffixes));
    }
    if kind.is_dir() {
        if depth >= max_depth {
            return None;
        }
        return no_rollout(&entry.path(), suffixes, depth + 1, max_depth, false);
    }
    // A symlink or an unknown entry could hide another rollout.
    None
}

fn is_matching_rollout(name: &str, suffixes: &BTreeSet<String>) -> bool {
    if !name.starts_with("rollout-") {
        return false;
    }
    let lower = name.to_lowercase();
    let plain = lower.strip_suffix(".zst").unwrap_or(&lower);
    plain
        .strip_suffix(".jsonl")
        .is_some_and(|stem| suffixes.iter().any(|suffix| stem.ends_with(suffix)))
}

fn find_rollout(directory: &Path, suffix: &str, depth: usize) -> Option<PathBuf> {
    if depth > SESSION_DEPTH {
        return None;
    }
    let entries = std::fs::read_dir(directory).ok()?;
    let mut directories = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind.is_file() && name.starts_with("rollout-") && name.to_lowercase().ends_with(suffix) {
            return Some(entry.path());
        }
        if kind.is_dir() {
            directories.push(entry.path());
        }
    }
    directories.sort();
    directories
        .iter()
        .rev()
        .find_map(|child| find_rollout(child, suffix, depth + 1))
}
