//! Per-thread write journal and selective rollback for refused settings batches.

use super::{FolderChoice, Record};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The added folders and the choices of one record.
pub(super) type Folders = (Vec<PathBuf>, BTreeMap<PathBuf, FolderChoice>);

pub(super) fn folders_of<R: Record>(recorded: &R) -> Folders {
    (recorded.added().clone(), recorded.folders().clone())
}

/// One write this thread made to a recorded file: the folders as read under
/// the lock and as written, and the file's revision then and as stamped.
pub(super) struct Written {
    pub(super) file: PathBuf,
    pub(super) found: Option<String>,
    pub(super) revision: String,
    pub(super) before: Folders,
    pub(super) after: Folders,
}

/// The revision a journaled write stamps beside the record. Every other
/// write, an older core's included, leaves none, so a put-back can tell
/// whether another writer wrote the file since.
#[derive(Deserialize)]
pub(super) struct Revision {
    #[serde(default)]
    pub(super) revision: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Revised<'a, R: Serialize> {
    #[serde(flatten)]
    pub(super) recorded: &'a R,
    pub(super) revision: &'a str,
}

/// A revision no other write has: this process, a count and the time.
pub(super) fn new_revision() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!("{}-{next}-{nanos}", std::process::id())
}

thread_local! {
    /// This thread's writes since its [`Journal`] began; `None` keeps none.
    static JOURNAL: std::cell::RefCell<Option<Vec<Written>>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn is_active() -> bool {
    JOURNAL.with(|journal| journal.borrow().is_some())
}

pub(super) fn record_write(write: Written) {
    JOURNAL.with(|journal| {
        if let Some(writes) = journal.borrow_mut().as_mut() {
            writes.push(write);
        }
    });
}

pub(super) fn take_writes_for(file: &Path) -> Vec<Written> {
    JOURNAL.with(|journal| {
        let mut journal = journal.borrow_mut();
        let Some(writes) = journal.as_mut() else {
            return Vec::new();
        };
        let (own, other) = std::mem::take(writes)
            .into_iter()
            .partition(|write| write.file == file);
        *writes = other;
        own
    })
}

/// Notes this thread's writes to the recorded files while it lives, so a
/// refused settings batch undoes only its own
/// ([`super::ConfigDirs::restore_folders`]), not another writer's.
pub struct Journal(());

impl Journal {
    pub fn start() -> Journal {
        JOURNAL.with(|journal| *journal.borrow_mut() = Some(Vec::new()));
        Journal(())
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        JOURNAL.with(|journal| *journal.borrow_mut() = None);
    }
}

/// Undoes `write` in `recorded`, as it is now; true when that changed it.
/// A folder the write added comes out; no folder ever comes back, since a
/// folder back on the list is watched and may be shared again: the write's
/// own removals stay, like its own Offs. `exact` (no other writer wrote
/// since) also puts the folders still listed back in the order the write
/// read them. A choice the write changed goes back only while it is still
/// the one written, and never to one that may share more: an Off it wrote
/// stays.
pub(super) fn undo<R: Record>(recorded: &mut R, write: &Written, exact: bool) -> bool {
    let ((added_before, choices_before), (added_after, choices_after)) =
        (&write.before, &write.after);
    let added = recorded.added_mut();
    let was = added.clone();
    added.retain(|path| added_before.contains(path) || !added_after.contains(path));
    if exact {
        // Stable: a folder the write did not find keeps its place after
        // those it did.
        added.sort_by_key(|path| {
            added_before
                .iter()
                .position(|known| known == path)
                .unwrap_or(usize::MAX)
        });
    }
    let mut changed = *added != was;
    let folders = recorded.folders_mut();
    let paths: std::collections::BTreeSet<&PathBuf> =
        choices_before.keys().chain(choices_after.keys()).collect();
    for path in paths {
        let (was, wrote) = (choices_before.get(path), choices_after.get(path));
        if was == wrote || folders.get(path) != wrote {
            continue;
        }
        // Back to `was` only when it shares no more than what was written:
        // it is Off, or what was written is On.
        let narrower =
            was.is_some_and(|choice| !choice.shared) || wrote.is_some_and(|choice| choice.shared);
        if !narrower {
            continue;
        }
        match was {
            Some(choice) => folders.insert(path.clone(), choice.clone()),
            None => folders.remove(path),
        };
        changed = true;
    }
    changed
}
