//! The owner-inbox items of questions still open, kept on disk under the
//! app's data directory (owner-only) so that a core that restarts, and so
//! lost the questions they answer, cancels them: none is left answerable
//! with nothing to read its answer.

use super::Bound;
use crate::platform::fs as private_fs;
use crate::relay::store::Registration;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub(in crate::relay::question) const FILE: &str = "owner-inbox-open-items.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub site_url: String,
    pub workspace_id: String,
    pub user_id: Option<String>,
    /// The asking agent, by name and immutable id: its token cancels.
    pub agent: String,
    pub agent_id: String,
    pub items: Vec<String>,
    /// When the items expire in the inbox anyway (ms since the epoch).
    pub expires_ms: u64,
}

impl Entry {
    pub(in crate::relay::question) fn new(
        bound: &Bound,
        registration: &Registration,
        items: Vec<String>,
    ) -> Entry {
        Entry {
            site_url: bound.account.site_url.clone(),
            workspace_id: bound.account.workspace_id.clone(),
            user_id: bound.account.user_id.clone(),
            agent: registration.name.clone(),
            agent_id: registration.agent_id.clone(),
            items,
            expires_ms: super::super::now_ms() + super::TTL.as_millis() as u64,
        }
    }
}

static FILE_LOCK: Mutex<()> = Mutex::new(());

fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

pub(in crate::relay::question) fn read(dir: &Path) -> BTreeMap<String, Entry> {
    std::fs::read(path(dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write(dir: &Path, entries: &BTreeMap<String, Entry>) -> std::io::Result<()> {
    let path = path(dir);
    if entries.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    private_fs::create_private_dir_all(dir)?;
    let temporary = path.with_extension("json.new");
    let bytes = serde_json::to_vec(entries).map_err(std::io::Error::other)?;
    let mut file = private_fs::private(
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true),
    )
    .open(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, &path)?;
    private_fs::set_mode(&path, 0o600)
}

/// Changes the file under its lock; a failure is logged, never fatal.
pub(in crate::relay::question) fn change(
    dir: &Path,
    body: impl FnOnce(&mut BTreeMap<String, Entry>),
) {
    let _held = FILE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entries = read(dir);
    body(&mut entries);
    let now = super::super::now_ms();
    entries.retain(|_, entry| entry.expires_ms > now);
    if let Err(error) = write(dir, &entries) {
        crate::relay::diagnostics::write(format_args!(
            "relay: the open owner-inbox items could not be saved ({error})"
        ));
    }
}

pub(in crate::relay::question) fn remember(dir: &Path, reference: &str, entry: Entry) {
    change(dir, |entries| {
        entries.insert(reference.to_string(), entry);
    });
}

pub(in crate::relay::question) fn forget(dir: &Path, reference: &str) {
    change(dir, |entries| {
        entries.remove(reference);
    });
}

/// Keeps only `items` of `reference`'s entry, the ones still open in
/// the inbox; with none left, the entry goes.
pub(in crate::relay::question) fn keep_only(dir: &Path, reference: &str, items: Vec<String>) {
    change(dir, |entries| {
        if items.is_empty() {
            entries.remove(reference);
        } else if let Some(entry) = entries.get_mut(reference) {
            entry.items = items;
        }
    });
}
