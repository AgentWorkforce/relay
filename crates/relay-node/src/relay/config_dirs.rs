//! The provider-neutral part of watching several config folders of one tool
//! (Claude Code's `CLAUDE_CONFIG_DIR`s in `claude_dirs`, Codex's
//! `CODEX_HOME`s in `codex_dirs`), driven by a [`Spec`].
//!
//! A folder is watched for one of these reasons ([`Origin`]): it is the
//! tool's default; it is a sibling (`<prefix>` or `<prefix>-<name>` beside the
//! default); it is named in an environment list; it was added in Settings; or
//! a running process of the tool named it, kept after the process exits.
//! Each folder is shared unless the person turns it off, except that a
//! spec may keep a folder known only from a running process unshared until
//! the person turns it on ([`Spec::running_shared`]).
//!
//! The added and seen folders and each folder's choice are kept in one JSON
//! file in the relay home, read and written under an exclusive lock so two
//! writers (the core and the probe) never lose each other's change. Each
//! folder is listed once, by its real path.

use crate::relay::process::ProcessTable;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

/// What one tool's folders are called and where they come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    /// The environment variable that lists extra folders, colon-separated
    /// (semicolons on Windows).
    pub env_var: &'static str,
    /// The file of added and seen folders, in the relay home.
    pub file: &'static str,
    /// A sibling is a folder named this, or this and `-<name>`, beside the
    /// default.
    pub sibling_prefix: &'static str,
    /// The variable a running process names its folder in.
    pub process_env: &'static str,
    /// A sibling or a running folder counts only when it holds one of these
    /// files; none means any folder counts.
    pub markers: &'static [&'static str],
    /// One folder, as messages name it ("Claude Code folder").
    pub noun: &'static str,
    /// The folders, as a failed save names them ("Claude folders").
    pub plural: &'static str,
    /// The choices, as a failed read names them ("Claude folder choices").
    pub choices: &'static str,
    /// Whether a folder known only from a running process is shared before
    /// the person chooses. Every other origin is.
    pub running_shared: bool,
}

impl Spec {
    /// Whether `path` is a folder a sibling or a running process may name:
    /// it exists and holds a marker, when the spec names any.
    pub fn counts(&self, path: &Path) -> bool {
        path.is_dir()
            && (self.markers.is_empty()
                || self.markers.iter().any(|marker| path.join(marker).exists()))
    }
}

/// Why a folder is watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The tool's own default folder.
    Default,
    /// A `<prefix>` or `<prefix>-<name>` folder beside the default.
    Sibling,
    /// Named in the spec's environment list.
    Environment,
    /// Added in Settings.
    Added,
    /// Named by a running process of the tool.
    Running,
}

/// One watched folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedDir {
    pub path: PathBuf,
    pub origin: Origin,
    /// Its sessions may be put on the relay and uploaded.
    pub shared: bool,
}

/// The person's choices for one folder. Missing means the defaults; a later
/// field (the workspace the folder's sessions go to) fits beside `shared`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderChoice {
    #[serde(default = "yes")]
    pub shared: bool,
}

impl Default for FolderChoice {
    fn default() -> FolderChoice {
        FolderChoice { shared: true }
    }
}

fn yes() -> bool {
    true
}

/// What a recorded file keeps that this module reads and changes. A tool
/// may keep more beside it (Claude's cloud-session opt-in).
pub trait Record: Default + Serialize + DeserializeOwned {
    /// Added in Settings, in the order added.
    fn added(&self) -> &Vec<PathBuf>;
    fn added_mut(&mut self) -> &mut Vec<PathBuf>;
    /// Seen on a running process.
    fn running(&self) -> &Vec<PathBuf>;
    fn running_mut(&mut self) -> &mut Vec<PathBuf>;
    /// The person's choices, by folder; a folder not here has the defaults.
    fn folders(&self) -> &BTreeMap<PathBuf, FolderChoice>;
    fn folders_mut(&mut self) -> &mut BTreeMap<PathBuf, FolderChoice>;
}

/// The choices for `path` in `folders`, matched by its real path too.
pub fn choice(folders: &BTreeMap<PathBuf, FolderChoice>, path: &Path) -> FolderChoice {
    folders
        .get(path)
        .or_else(|| {
            let path = real(path);
            folders
                .iter()
                .find(|(folder, _)| real(folder) == path)
                .map(|(_, choice)| choice)
        })
        .cloned()
        .unwrap_or_default()
}

/// Whether a folder of `origin` is shared before the person chooses.
pub fn origin_shared(spec: &Spec, origin: Origin) -> bool {
    origin != Origin::Running || spec.running_shared
}

/// Whether `path`, watched for `origin`, is shared: the person's choice,
/// else the origin's default ([`origin_shared`]).
pub fn shared_as_chosen(
    spec: &Spec,
    folders: &BTreeMap<PathBuf, FolderChoice>,
    path: &Path,
    origin: Origin,
) -> bool {
    let real_path = real(path);
    folders
        .get(path)
        .or_else(|| {
            folders
                .iter()
                .find(|(folder, _)| real(folder) == real_path)
                .map(|(_, choice)| choice)
        })
        .map_or_else(|| origin_shared(spec, origin), |choice| choice.shared)
}

/// Whether the person's choices name `path`, by its own path or its real
/// one.
pub fn has_choice(folders: &BTreeMap<PathBuf, FolderChoice>, path: &Path) -> bool {
    let real_path = real(path);
    folders.contains_key(path) || folders.keys().any(|folder| real(folder) == real_path)
}

/// A recorded file with nothing beyond the folders.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    /// Added in Settings, in the order added.
    #[serde(default)]
    pub added: Vec<PathBuf>,
    /// Seen on a running process.
    #[serde(default)]
    pub running: Vec<PathBuf>,
    /// The person's choices, by folder; a folder not here has the defaults.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folders: BTreeMap<PathBuf, FolderChoice>,
}

impl Recorded {
    /// The choices for `path`, matched by its real path too.
    pub fn choice(&self, path: &Path) -> FolderChoice {
        choice(&self.folders, path)
    }
}

impl Record for Recorded {
    fn added(&self) -> &Vec<PathBuf> {
        &self.added
    }
    fn added_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.added
    }
    fn running(&self) -> &Vec<PathBuf> {
        &self.running
    }
    fn running_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.running
    }
    fn folders(&self) -> &BTreeMap<PathBuf, FolderChoice> {
        &self.folders
    }
    fn folders_mut(&mut self) -> &mut BTreeMap<PathBuf, FolderChoice> {
        &mut self.folders
    }
}

/// Where one tool's extra folders come from: the environment's list and the
/// file of added and seen folders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigDirs {
    pub spec: &'static Spec,
    /// The spec's environment list, resolved.
    pub environment: Vec<PathBuf>,
    /// The recorded file; `None` keeps nothing (tests).
    pub file: Option<PathBuf>,
    /// Why the file may be neither read nor written now (a Dev build's
    /// private file failed its checks); `None` allows both. Read as empty
    /// and refused as a write while set.
    pub refusal: Option<String>,
}

/// Set for good by [`leave_running_unrecorded`].
static UNRECORDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This process records no folder seen running: it only observes sessions,
/// and the record belongs to the core that owns messaging. Folders already
/// recorded are still read.
pub(crate) fn leave_running_unrecorded() {
    UNRECORDED.store(true, std::sync::atomic::Ordering::SeqCst);
}

impl ConfigDirs {
    /// Reads the spec's environment list; the file is in `relay_home`.
    pub fn from_env(
        spec: &'static Spec,
        env: &dyn Fn(&str) -> Option<String>,
        home: &Path,
        relay_home: &Path,
    ) -> ConfigDirs {
        ConfigDirs {
            spec,
            environment: env(spec.env_var)
                .map(|value| parse_list(&value, home))
                .unwrap_or_default(),
            file: Some(relay_home.join(spec.file)),
            refusal: None,
        }
    }

    /// The added and seen folders as saved: an absent file is none, an
    /// unreadable or undecodable one is `None`.
    pub fn recorded_checked<R: Record>(&self) -> Option<R> {
        if self.refusal.is_some() {
            return None;
        }
        let Some(file) = self.file.as_deref() else {
            return Some(R::default());
        };
        match std::fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes).ok(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(R::default()),
            Err(_) => None,
        }
    }

    /// The added and seen folders; an absent or unreadable file is none.
    pub fn recorded<R: Record>(&self) -> R {
        if self.refusal.is_some() {
            return R::default();
        }
        self.file
            .as_deref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    /// Whether `folder`, as a change to the added folders names it, is
    /// added already: saved in Settings, deleted since or also found
    /// another way included.
    pub fn is_added<R: Record>(&self, folder: &str, home: &Path) -> bool {
        let path = expand_tilde(folder.trim(), home);
        self.recorded::<R>().added().contains(&path)
    }

    /// Replaces the folders added in Settings. Each new one must be an
    /// existing folder, given by an absolute or `~` path.
    pub fn set_added<R: Record>(&self, folders: &[String], home: &Path) -> Result<(), String> {
        self.set_added_as::<R>(folders, home, None)
    }

    /// [`Self::set_added`] for a caller that may only narrow the list (an
    /// agent): `narrow_only` is the refusal of a folder the saved list, as
    /// read under the file's lock, does not already have.
    pub fn set_added_as<R: Record>(
        &self,
        folders: &[String],
        home: &Path,
        narrow_only: Option<&str>,
    ) -> Result<(), String> {
        let known = self.recorded::<R>().added().clone();
        let mut added = Vec::new();
        for folder in folders {
            let path = expand_tilde(folder.trim(), home);
            if !path.is_absolute() {
                return Err(format!("{} is not a full path.", folder.trim()));
            }
            // A folder added before and since deleted is kept as it was, so
            // it never blocks removing another.
            if !path.is_dir() && !known.contains(&path) {
                return Err(format!("{} is not a folder.", path.display()));
            }
            if !added.contains(&path) {
                added.push(path);
            }
        }
        self.try_update(|recorded: &mut R| {
            if let Some(refusal) = narrow_only {
                if added.iter().any(|path| !recorded.added().contains(path)) {
                    return Err(refusal.to_string());
                }
            }
            *recorded.added_mut() = added;
            Ok(true)
        })
    }

    /// Shares a watched folder's sessions, or stops sharing them.
    pub fn set_shared<R: Record>(
        &self,
        folder: &str,
        shared: bool,
        default: &Path,
    ) -> Result<(), String> {
        self.set_shared_as::<R>(folder, shared, default, None)
    }

    /// [`Self::set_shared`] for a caller that may only stop sharing (an
    /// agent): `narrow_only` is the refusal of sharing a folder the saved
    /// choices, as read under the file's lock, leave unshared.
    pub fn set_shared_as<R: Record>(
        &self,
        folder: &str,
        shared: bool,
        default: &Path,
        narrow_only: Option<&str>,
    ) -> Result<(), String> {
        let path = PathBuf::from(folder.trim());
        let spec = self.spec;
        let not_watched = || format!("{} is not a watched {}.", path.display(), spec.noun);
        if !self
            .watched::<R>(default)
            .iter()
            .any(|dir| dir.path == path || real(&dir.path) == real(&path))
        {
            return Err(not_watched());
        }
        self.try_update(|recorded: &mut R| {
            // The origin as the locked record names it: another writer may
            // have changed the added folders since.
            let Some(watched) = self
                .watched_recorded(default, recorded)
                .into_iter()
                .find(|dir| dir.path == path || real(&dir.path) == real(&path))
            else {
                return Err(not_watched());
            };
            if let Some(refusal) = narrow_only {
                if shared
                    && !shared_as_chosen(spec, recorded.folders(), &watched.path, watched.origin)
                {
                    return Err(refusal.to_string());
                }
            }
            let real_path = real(&watched.path);
            let folders = recorded.folders_mut();
            folders.retain(|known, _| known != &watched.path && real(known) != real_path);
            // Off is always written down, so an older core that reads every
            // missing choice as shared still sees it; on only where the
            // origin's default is off.
            if !shared || shared != origin_shared(spec, watched.origin) {
                folders.insert(watched.path.clone(), FolderChoice { shared });
            }
            Ok(true)
        })
    }

    /// The added folders and the choices as saved, not as `watched` shows
    /// them (which leaves out missing folders and names each by one
    /// origin), so a refused settings batch can tell what it changed.
    pub fn saved_folders<R: Record>(&self) -> (Vec<PathBuf>, BTreeMap<PathBuf, FolderChoice>) {
        let recorded = self.recorded::<R>();
        (recorded.added().clone(), recorded.folders().clone())
    }

    /// Undoes this thread's own writes to the file since its [`Journal`]
    /// began (a refused settings batch's), newest first, under the file's
    /// lock, against the record as it is now, so another writer's change in
    /// the meantime (the probe's, the other app's) is kept. While no other
    /// writer has written the file since a write (its revision is still
    /// the one that write stamped), the folders still listed go back in
    /// the order that write read them. A folder this thread added comes
    /// out, and no folder ever comes back: a removal stays, this thread's
    /// own too, since a folder back on the list may be shared again.
    /// A choice goes back only while
    /// it is still the one written, and never so that a folder is shared
    /// again: an Off stays, whoever wrote it. The running folders are left
    /// as they are. Nothing is undone without a journal.
    pub fn restore_folders<R: Record>(&self) -> Result<(), String> {
        let Some(file) = self.file.as_deref() else {
            return Ok(());
        };
        let written = JOURNAL.with(|journal| {
            let mut journal = journal.borrow_mut();
            let Some(writes) = journal.as_mut() else {
                return Vec::new();
            };
            let (own, other) = std::mem::take(writes)
                .into_iter()
                .partition(|write| write.file == file);
            *writes = other;
            own
        });
        if written.is_empty() {
            return Ok(());
        }
        self.locked_update(
            |recorded: &mut R, revision| {
                let mut changed = false;
                // The revision each write found is the one the write before
                // it stamped, and the file's now is the last one's, while
                // no other writer came in between.
                let mut next = revision;
                let mut exact = true;
                for write in written.iter().rev() {
                    exact &= next.as_deref() == Some(write.revision.as_str());
                    changed |= undo(recorded, write, exact);
                    next = write.found.clone();
                }
                Ok(changed)
            },
            false,
        )
    }

    /// Adds `seen` to the running folders, dropping those gone from disk.
    /// The file is rewritten only when that changes it; true when it was.
    pub fn record_running<R: Record>(&self, seen: &[PathBuf]) -> bool {
        self.record_running_pinned::<R>(seen, None)
    }

    /// [`Self::record_running`], and, given the default folder and where a
    /// running folder is unshared by default ([`Spec::running_shared`]),
    /// writes down "not shared" for each folder known only as running that
    /// has no choice yet, in the same locked write: an older core reads a
    /// missing choice as shared, so the nomination never reaches the file
    /// without its Off. Origins are judged against the locked record, and
    /// a choice already made is kept.
    pub fn record_running_pinned<R: Record>(
        &self,
        seen: &[PathBuf],
        default: Option<&Path>,
    ) -> bool {
        if UNRECORDED.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let spec = self.spec;
        let mut changed = false;
        let saved = self.update(|recorded: &mut R| {
            let mut running: Vec<PathBuf> = recorded
                .running()
                .iter()
                .filter(|path| spec.counts(path))
                .cloned()
                .collect();
            for path in seen {
                if spec.counts(path) && !running.contains(path) {
                    running.push(path.clone());
                }
            }
            changed = running != *recorded.running();
            *recorded.running_mut() = running;
            if let Some(default) = default.filter(|_| !spec.running_shared) {
                let unchosen: Vec<PathBuf> = self
                    .watched_recorded(default, &*recorded)
                    .into_iter()
                    .filter(|dir| dir.origin == Origin::Running)
                    .filter(|dir| !has_choice(recorded.folders(), &dir.path))
                    .map(|dir| dir.path)
                    .collect();
                for path in unchosen {
                    recorded
                        .folders_mut()
                        .insert(path, FolderChoice { shared: false });
                    changed = true;
                }
            }
            changed
        });
        // True only once the change is on disk: a failed write saved nothing.
        changed && saved.is_ok()
    }

    /// Reads, changes and writes the file under an exclusive lock, so the
    /// core and the probe never overwrite each other's change (an unshared
    /// folder must never come back shared). `change` says whether it
    /// changed anything; nothing is written when it did not.
    pub fn update<R: Record>(&self, change: impl FnOnce(&mut R) -> bool) -> Result<(), String> {
        self.try_update(|recorded: &mut R| Ok(change(recorded)))
    }

    /// [`Self::update`] whose `change` may refuse, judged against the record
    /// read under the lock; a refusal writes nothing.
    pub fn try_update<R: Record>(
        &self,
        change: impl FnOnce(&mut R) -> Result<bool, String>,
    ) -> Result<(), String> {
        self.locked_update(|recorded: &mut R, _| change(recorded), true)
    }

    /// [`Self::try_update`], whose `change` is also given the revision the
    /// file has (the one a journaled write stamped, if no other write came
    /// since); `noted` puts the write in this thread's [`Journal`], when one
    /// is kept, stamped with a new revision. Any other write leaves none.
    fn locked_update<R: Record>(
        &self,
        change: impl FnOnce(&mut R, Option<String>) -> Result<bool, String>,
        noted: bool,
    ) -> Result<(), String> {
        if let Some(refusal) = &self.refusal {
            return Err(refusal.clone());
        }
        let Some(file) = self.file.as_deref() else {
            return Ok(());
        };
        let failed = |error: std::io::Error| {
            format!(
                "Could not save the {} to {}: {error}",
                self.spec.plural,
                file.display()
            )
        };
        let _lock = FileLock::exclusive(&lock_path(file)).map_err(failed)?;
        // Discovery must not overwrite unreadable consent choices with the
        // permissive read-only fallback while recording a newly seen login.
        let (mut recorded, found): (R, _) = match std::fs::read(file) {
            Ok(bytes) => (
                serde_json::from_slice(&bytes).map_err(|error| {
                    format!(
                        "Could not decode {} at {}: {error}",
                        self.spec.choices,
                        file.display()
                    )
                })?,
                serde_json::from_slice::<Revision>(&bytes)
                    .ok()
                    .and_then(|stamp| stamp.revision),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (R::default(), None),
            Err(error) => return Err(failed(error)),
        };
        let journaled = noted && JOURNAL.with(|journal| journal.borrow().is_some());
        let before = journaled.then(|| folders_of(&recorded));
        if !change(&mut recorded, found.clone())? {
            return Ok(());
        }
        let Some(before) = before else {
            return write_private(file, &recorded).map_err(failed);
        };
        let revision = new_revision();
        let stamped = Revised {
            recorded: &recorded,
            revision: &revision,
        };
        write_private(file, &stamped).map_err(failed)?;
        {
            let write = Written {
                file: file.to_path_buf(),
                found,
                revision,
                before,
                after: folders_of(&recorded),
            };
            JOURNAL.with(|journal| {
                if let Some(writes) = journal.borrow_mut().as_mut() {
                    writes.push(write);
                }
            });
        }
        Ok(())
    }

    /// Every watched folder, the default first, each once by real path.
    /// Only folders that exist are listed, except the default.
    pub fn watched<R: Record>(&self, default: &Path) -> Vec<WatchedDir> {
        self.watched_recorded(default, &self.recorded::<R>())
    }

    /// Uses a caller-validated consent snapshot for mutation-sensitive work.
    pub fn watched_recorded<R: Record>(&self, default: &Path, recorded: &R) -> Vec<WatchedDir> {
        let spec = self.spec;
        let dir = |path: PathBuf, origin| WatchedDir {
            shared: shared_as_chosen(spec, recorded.folders(), &path, origin),
            path,
            origin,
        };
        let mut found = vec![dir(default.to_path_buf(), Origin::Default)];
        found.extend(
            siblings(spec, default)
                .into_iter()
                .map(|path| dir(path, Origin::Sibling)),
        );
        for (paths, origin) in [
            (&self.environment, Origin::Environment),
            (recorded.added(), Origin::Added),
        ] {
            found.extend(
                paths
                    .iter()
                    .filter(|path| path.is_dir())
                    .map(|path| dir(path.clone(), origin)),
            );
        }
        found.extend(
            recorded
                .running()
                .iter()
                .filter(|path| spec.counts(path))
                .map(|path| dir(path.clone(), Origin::Running)),
        );
        let mut seen = HashSet::new();
        found.retain(|dir| seen.insert(real(&dir.path)));
        found
    }
}

/// The saved added folders and choices (`ConfigDirs::saved_folders`) as a
/// settings extension's `saved` state: the added list under `list_key`, the
/// choices under `choice_key`.
pub fn saved_state(
    list_key: &str,
    choice_key: &str,
    (added, folders): (Vec<PathBuf>, BTreeMap<PathBuf, FolderChoice>),
) -> serde_json::Map<String, serde_json::Value> {
    let mut saved = serde_json::Map::new();
    saved.insert(
        list_key.into(),
        serde_json::to_value(added).unwrap_or_default(),
    );
    saved.insert(
        choice_key.into(),
        serde_json::to_value(folders).unwrap_or_default(),
    );
    saved
}

/// The added folders and the choices of one record.
type Folders = (Vec<PathBuf>, BTreeMap<PathBuf, FolderChoice>);

fn folders_of<R: Record>(recorded: &R) -> Folders {
    (recorded.added().clone(), recorded.folders().clone())
}

/// One write this thread made to a recorded file: the folders as read under
/// the lock and as written, and the file's revision then and as stamped.
struct Written {
    file: PathBuf,
    found: Option<String>,
    revision: String,
    before: Folders,
    after: Folders,
}

/// The revision a journaled write stamps beside the record. Every other
/// write, an older core's included, leaves none, so a put-back can tell
/// whether another writer wrote the file since.
#[derive(Deserialize)]
struct Revision {
    #[serde(default)]
    revision: Option<String>,
}

#[derive(Serialize)]
struct Revised<'a, R: Serialize> {
    #[serde(flatten)]
    recorded: &'a R,
    revision: &'a str,
}

/// A revision no other write has: this process, a count and the time.
fn new_revision() -> String {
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

/// Notes this thread's writes to the recorded files while it lives, so a
/// refused settings batch undoes only its own
/// ([`ConfigDirs::restore_folders`]), not another writer's.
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
fn undo<R: Record>(recorded: &mut R, write: &Written, exact: bool) -> bool {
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
struct FileLock {
    // Never read: holding the file open is what keeps the lock.
    _file: std::fs::File,
}

impl FileLock {
    fn exclusive(path: &Path) -> std::io::Result<FileLock> {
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

#[cfg(test)]
mod tests {
    use super::*;

    static MARKED: Spec = Spec {
        env_var: "TEST_TOOL_DIRS",
        file: "tool-dirs.json",
        sibling_prefix: ".tool",
        process_env: "TOOL_HOME",
        markers: &["auth.json"],
        noun: "tool folder",
        plural: "tool folders",
        choices: "tool folder choices",
        running_shared: true,
    };

    fn dirs(root: &Path) -> ConfigDirs {
        ConfigDirs {
            spec: &MARKED,
            environment: Vec::new(),
            file: Some(root.join("relay").join(MARKED.file)),
            refusal: None,
        }
    }

    /// A put-back undoes this thread's own writes since its journal began
    /// (an addition, a share), and keeps what another writer did meanwhile
    /// (its addition, its Off), against the record as it is now.
    #[test]
    fn a_put_back_undoes_only_this_threads_own_writes() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let default = root.join(".tool");
        let [a, b, c] = ["a", "b", "c"].map(|name| root.join(name));
        for dir in [&default, &a, &b, &c] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let name = |path: &Path| path.display().to_string();
        let dirs = dirs(&root);
        dirs.set_added::<Recorded>(&[name(&a)], &root).unwrap();
        dirs.set_shared::<Recorded>(&name(&a), false, &default)
            .unwrap();
        let journal = Journal::start();
        dirs.set_added::<Recorded>(&[name(&a), name(&b)], &root)
            .unwrap();
        dirs.set_shared::<Recorded>(&name(&a), true, &default)
            .unwrap();
        let other = dirs.clone();
        let (root_, default_) = (root.clone(), default.clone());
        let names = [name(&a), name(&b), name(&c)];
        let b_ = name(&b);
        std::thread::spawn(move || {
            other.set_added::<Recorded>(&names, &root_).unwrap();
            other.set_shared::<Recorded>(&b_, false, &default_).unwrap();
        })
        .join()
        .unwrap();
        dirs.restore_folders::<Recorded>().unwrap();
        drop(journal);
        let recorded = dirs.recorded::<Recorded>();
        assert_eq!(recorded.added, vec![a.clone(), c.clone()]);
        assert!(!recorded.choice(&a).shared, "{recorded:?}");
        assert!(!recorded.choice(&b).shared, "{recorded:?}");
        assert!(recorded.choice(&c).shared, "{recorded:?}");
    }

    /// A put-back never shares a folder again: an Off written since by
    /// another writer, or by this thread, stays.
    #[test]
    fn a_put_back_never_shares_a_folder_again() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let default = root.join(".tool");
        let [a, b] = ["a", "b"].map(|name| root.join(name));
        for dir in [&default, &a, &b] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let name = |path: &Path| path.display().to_string();
        let dirs = dirs(&root);
        dirs.set_added::<Recorded>(&[name(&a), name(&b)], &root)
            .unwrap();
        let journal = Journal::start();
        // This thread shares nothing new but unshares `b`; another writer
        // unshares `a`.
        dirs.set_shared::<Recorded>(&name(&b), false, &default)
            .unwrap();
        let other = dirs.clone();
        let (a_, default_) = (name(&a), default.clone());
        std::thread::spawn(move || other.set_shared::<Recorded>(&a_, false, &default_).unwrap())
            .join()
            .unwrap();
        dirs.restore_folders::<Recorded>().unwrap();
        drop(journal);
        let recorded = dirs.recorded::<Recorded>();
        assert!(!recorded.choice(&a).shared, "{recorded:?}");
        assert!(!recorded.choice(&b).shared, "{recorded:?}");
        assert_eq!(recorded.added, vec![a, b]);
    }

    #[test]
    fn siblings_and_running_folders_count_only_with_a_marker() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".tool");
        let marked = root.join(".tool-work");
        let unmarked = root.join(".tool-backup");
        let other = root.join(".toolbox");
        for dir in [&default, &marked, &unmarked, &other] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("auth.json"), "{}").unwrap();
        }
        std::fs::remove_file(unmarked.join("auth.json")).unwrap();
        assert_eq!(siblings(&MARKED, &default), vec![default.clone(), marked]);
        let dirs = dirs(root);
        assert!(!dirs.record_running::<Recorded>(std::slice::from_ref(&unmarked)));
        assert!(dirs.record_running::<Recorded>(std::slice::from_ref(&other)));
        assert_eq!(dirs.recorded::<Recorded>().running, vec![other.clone()]);
        // The marker gone, the folder is no longer one.
        std::fs::remove_file(other.join("auth.json")).unwrap();
        assert!(dirs
            .watched::<Recorded>(&default)
            .iter()
            .all(|dir| dir.path != other));
        assert!(dirs.record_running::<Recorded>(&[]));
        assert!(dirs.recorded::<Recorded>().running.is_empty());
    }

    #[test]
    fn a_refusal_reads_nothing_and_writes_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let mut dirs = dirs(temp.path());
        let added = temp.path().join("added");
        std::fs::create_dir(&added).unwrap();
        dirs.set_added::<Recorded>(&[added.display().to_string()], temp.path())
            .unwrap();
        dirs.refusal = Some("no".into());
        assert!(dirs.recorded::<Recorded>().added.is_empty());
        assert_eq!(
            dirs.set_added::<Recorded>(&[], temp.path()),
            Err("no".into())
        );
        dirs.refusal = None;
        assert_eq!(dirs.recorded::<Recorded>().added, vec![added]);
    }

    #[test]
    fn messages_name_the_spec_folders() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = dirs(temp.path());
        let error = dirs
            .set_shared::<Recorded>("/nowhere", false, &temp.path().join(".tool"))
            .unwrap_err();
        assert_eq!(error, "/nowhere is not a watched tool folder.");
        let file = dirs.file.as_ref().unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"{").unwrap();
        let error = dirs.set_added::<Recorded>(&[], temp.path()).unwrap_err();
        assert!(
            error.starts_with("Could not decode tool folder choices"),
            "{error}"
        );
    }

    /// True only once the running folders are on disk: a write that fails
    /// reports nothing saved.
    #[cfg(unix)]
    #[test]
    fn recording_running_folders_is_true_only_when_saved() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let dirs = dirs(temp.path());
        let home = temp.path().join(".tool-work");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("auth.json"), "{}").unwrap();
        // The file and its lock exist; then the folder cannot take a new file.
        dirs.set_added::<Recorded>(&[], temp.path()).unwrap();
        let relay = dirs.file.as_ref().unwrap().parent().unwrap().to_path_buf();
        std::fs::set_permissions(&relay, std::fs::Permissions::from_mode(0o555)).unwrap();
        let wrote = dirs.record_running::<Recorded>(std::slice::from_ref(&home));
        std::fs::set_permissions(&relay, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Root writes anyway; then the write did happen.
        let saved = dirs.recorded::<Recorded>().running.contains(&home);
        assert_eq!(wrote, saved);
        if crate::relay::peer::current_uid() != 0 {
            assert!(!wrote);
        }
    }
}
