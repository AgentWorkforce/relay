//! Cross-process locked persistence for `super::Journal`.

use super::Journal;
use crate::platform::fs::{create_private_dir, write_atomic};
use std::path::{Path, PathBuf};

/// Cross-process lock and synced atomic replacement: no payload is returned
/// unless its non-replayable lease reached disk first.
pub(crate) fn edit<T>(
    data: &Path,
    action: impl FnOnce(&mut Journal) -> Result<T, String>,
) -> Result<T, String> {
    edit_with_commit(data, action, |_, commit| commit.write().map(Ok)).and_then(|result| result)
}

pub(crate) struct Commit<'a> {
    path: &'a Path,
    changed: Option<&'a [u8]>,
}

impl Commit<'_> {
    pub(crate) fn write(self) -> Result<(), String> {
        if let Some(bytes) = self.changed {
            write_atomic(self.path, bytes)
                .map_err(|_| "Could not save the mobile message queue.".to_string())?;
        }
        Ok(())
    }
}

/// Gives the caller a prepared commit while the journal lock is held.
/// The caller can deny it or commit under an additional admission lock.
pub(crate) fn edit_with_commit<T, E>(
    data: &Path,
    action: impl FnOnce(&mut Journal) -> Result<T, String>,
    save: impl FnOnce(&T, Commit<'_>) -> Result<Result<(), E>, String>,
) -> Result<Result<T, E>, String> {
    let directory = data.join("mobile-claude-handoff");
    create_private_dir(&directory)
        .map_err(|_| "Could not open the mobile message queue.".to_string())?;
    let path = directory.join("queue.json");
    let lock_path: PathBuf = directory.join("queue.lock");
    let _lock = crate::platform::fs::lock_exclusive(&lock_path)
        .map_err(|_| "Could not lock the mobile message queue.".to_string())?;
    let mut journal = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| "The mobile message queue could not be read.".to_string())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Journal::default(),
        Err(_) => return Err("The mobile message queue could not be read.".into()),
    };
    let before = serde_json::to_vec(&journal)
        .map_err(|_| "Could not encode the mobile message queue.".to_string())?;
    let result = action(&mut journal)?;
    let bytes = serde_json::to_vec(&journal)
        .map_err(|_| "Could not encode the mobile message queue.".to_string())?;
    let commit = Commit {
        path: &path,
        changed: (bytes != before).then_some(bytes.as_slice()),
    };
    Ok(save(&result, commit)?.map(|()| result))
}
