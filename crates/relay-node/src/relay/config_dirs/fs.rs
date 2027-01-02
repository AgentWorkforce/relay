//! Filesystem discovery, path normalization, locking, and atomic private writes.

use super::Spec;
use crate::relay::process::ProcessTable;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The `<prefix>` and `<prefix>-<name>` folders beside `default` that count
/// ([`Spec::counts`]), sorted.
pub fn siblings(spec: &Spec, default: &Path) -> Vec<PathBuf> {
    let Some(parent) = default.parent() else {
        return Vec::new();
    };
    let dashed = format!("{}-", spec.sibling_prefix);
    let mut found: Vec<PathBuf> = std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name == spec.sibling_prefix || name.starts_with(&dashed)
        })
        .map(|entry| entry.path())
        .filter(|path| spec.counts(path))
        .collect();
    found.sort();
    found
}

/// The folder each running process of this user that `is_program` accepts
/// names in `variable`: absolute paths only, each once.
pub fn running_dirs(
    table: &dyn ProcessTable,
    variable: &str,
    is_program: impl Fn(&dyn ProcessTable, i32) -> bool,
) -> Vec<PathBuf> {
    let uid = crate::relay::peer::current_uid();
    let mut found = Vec::new();
    for pid in table.all_pids() {
        if table.process(pid).is_none_or(|p| p.uid != uid) {
            continue;
        }
        if !is_program(table, pid) {
            continue;
        }
        let Some(dir) = table
            .environment_var(pid, variable)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        let path = PathBuf::from(dir);
        if path.is_absolute() && !found.contains(&path) {
            found.push(path);
        }
    }
    found
}

/// A colon-separated list of folders (semicolons on Windows, where a drive
/// letter takes the colon); `~` is the home folder.
pub fn parse_list(value: &str, home: &Path) -> Vec<PathBuf> {
    let separator = if cfg!(windows) { ';' } else { ':' };
    let mut found = Vec::new();
    for part in value
        .split(separator)
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let path = expand_tilde(part, home);
        if path.is_absolute() && !found.contains(&path) {
            found.push(path);
        }
    }
    found
}

pub(crate) fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(path),
    }
}

pub(crate) fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `<file>.lock`, beside the file.
pub(crate) fn lock_path(file: &Path) -> PathBuf {
    let mut path = file.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

/// Length, modification time (seconds, nanoseconds) and inode of a file.
pub(crate) type Stamp = (u64, i64, i64, u64);

/// Length, modification time (seconds, nanoseconds) and inode of `file`,
/// which change whenever it is rewritten.
#[cfg(unix)]
pub(crate) fn file_stamp(file: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(file).ok()?;
    Some((m.len(), m.mtime(), m.mtime_nsec(), m.ino()))
}

/// Windows has no inode in std; the length and the modification time,
/// which `write_private`'s rename carries over from the new file, tell a
/// rewrite apart.
#[cfg(windows)]
pub(crate) fn file_stamp(file: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(file).ok()?;
    let modified = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some((
        m.len(),
        i64::try_from(modified.as_secs()).ok()?,
        i64::from(modified.subsec_nanos()),
        0,
    ))
}

/// An exclusive `flock` held until dropped (closing the file releases it).
pub(super) struct FileLock {
    // Never read: holding the file open is what keeps the lock.
    _file: std::fs::File,
}

impl FileLock {
    pub(super) fn exclusive(path: &Path) -> std::io::Result<FileLock> {
        let file = crate::platform::fs::lock_exclusive(path)?;
        Ok(FileLock { _file: file })
    }
}

pub(crate) fn write_private(file: &Path, recorded: &impl Serialize) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut bytes = serde_json::to_vec_pretty(recorded)?;
    bytes.push(b'\n');
    let mut temporary = file.as_os_str().to_owned();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    temporary.push(format!(".{}.{next}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let mut out = crate::platform::fs::private(
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true),
    )
    .open(&temporary)?;
    out.write_all(&bytes)?;
    out.sync_all()?;
    // Closed before the rename, so no handle of this core outlives it.
    drop(out);
    std::fs::rename(&temporary, file)
}
