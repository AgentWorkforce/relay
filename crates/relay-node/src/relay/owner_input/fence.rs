//! Immutable write-ahead selections, independent of the transactional store.
//! A fence is never authority. Interrupted classification requires re-verification.
use super::Intent;
use crate::platform::fs;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
fn directory(data: &Path, base: &str, recipient: &str) -> PathBuf {
    data.join("owner-native-required")
        .join(digest(&format!("{base}\0{recipient}")))
}
fn prefix(id: &str) -> String {
    format!("{}_", digest(id))
}

pub(super) fn snapshot(data: &Path, base: &str, recipient: &str) -> Result<Vec<PathBuf>, String> {
    let entries = match std::fs::read_dir(directory(data, base, recipient)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("Waiting to read the native selection journal.".into()),
    };
    entries
        .map(|entry| {
            entry
                .map(|e| e.path())
                .map_err(|_| "Waiting to read the native selection journal.".into())
        })
        .filter(|entry: &Result<PathBuf, String>| {
            entry.as_ref().map_or(true, |path| {
                path.extension().is_some_and(|ext| ext == "json")
            })
        })
        .collect()
}

pub(super) fn load(data: &Path, intent: &Intent) -> Result<Vec<(Intent, bool)>, String> {
    let prefix = prefix(&intent.delivery_id);
    snapshot(data, &intent.base_url, &intent.recipient_id)?
        .into_iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
        })
        .filter_map(|path| match std::fs::read(&path) {
            Ok(bytes) => Some(
                serde_json::from_slice(&bytes)
                    .map(|intent| {
                        (
                            intent,
                            path.file_name().is_some_and(|name| {
                                name.to_string_lossy().ends_with(".verified.json")
                            }),
                        )
                    })
                    .map_err(|_| "Waiting to recover the native selection journal.".into()),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => Some(Err("Waiting to read the native selection journal.".into())),
        })
        .collect()
}

/// Called before the first verification lookup. If persistence fails, the
/// lookup never happens; a positive verdict cannot exist only in memory.
pub(super) fn begin(data: &Path, intent: &Intent, verified: bool) -> Result<PathBuf, String> {
    let directory = directory(data, &intent.base_url, &intent.recipient_id);
    fs::create_private_dir_all(&directory)
        .map_err(|_| "Waiting to open the native selection journal.")?;
    // A durable file also needs durable entries for both journal directories.
    fs::sync_dir(data)
        .and_then(|()| fs::sync_dir(&data.join("owner-native-required")))
        .map_err(|_| "Waiting to persist the native selection journal directories.")?;
    let path = directory.join(format!(
        "{}{}{}.json",
        prefix(&intent.delivery_id),
        crate::relay::store::random_uuid(),
        if verified { ".verified" } else { "" },
    ));
    let bytes = serde_json::to_vec(intent).map_err(|_| "Could not encode native selection.")?;
    fs::write_atomic(&path, &bytes)
        .map_err(|_| "Waiting to persist native selection before verification.")?;
    Ok(path)
}

pub(super) fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Waiting to retire native selection.".into()),
    }
    let mut parent = path.parent();
    while let Some(directory) = parent {
        match fs::sync_dir(directory) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parent = directory.parent()
            }
            Err(_) => return Err("Waiting to confirm native selection retirement.".into()),
        }
    }
    Ok(())
}

pub(super) fn clear(data: &Path, intent: &Intent) -> Result<(), String> {
    let prefix = prefix(&intent.delivery_id);
    for path in snapshot(data, &intent.base_url, &intent.recipient_id)? {
        if path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
        {
            remove(&path)?;
        }
    }
    Ok(())
}

/// Only immutable files observed before this complete raw-ID snapshot may
/// leave. A record created during the HTTP read has a different random path.
pub(super) fn reconcile(before: &[PathBuf], queued: &HashSet<&str>) {
    let keep: HashSet<_> = queued.iter().map(|id| digest(id)).collect();
    for path in before {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((id, _)) = name.split_once('_') else {
            continue;
        };
        if !keep.contains(id) {
            let _ = remove(path);
        }
    }
}
