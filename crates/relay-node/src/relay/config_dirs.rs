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
    /// origin), so a refused settings batch can put them back exactly.
    pub fn saved_folders<R: Record>(&self) -> (Vec<PathBuf>, BTreeMap<PathBuf, FolderChoice>) {
        let recorded = self.recorded::<R>();
        (recorded.added().clone(), recorded.folders().clone())
    }

    /// Undoes `writes` (a refused settings batch's own, [`journaled`]) to
    /// this file, newest first, in one write under the file's lock. Each
    /// added folder and each choice goes back only while the file still
    /// holds what that write left: a change another writer made since (a
    /// folder another core stopped sharing) is kept, never undone. The
    /// running folders are left as they are.
    pub fn undo<R: Record>(&self, writes: &[FolderWrite]) -> Result<(), String> {
        let Some(file) = self.file.as_deref() else {
            return Ok(());
        };
        let mine: Vec<&FolderWrite> = writes.iter().filter(|write| write.file == file).collect();
        if mine.is_empty() {
            return Ok(());
        }
        self.update(|recorded: &mut R| {
            let mut changed = false;
            for write in mine.into_iter().rev() {
                changed |= write.undo_added(recorded.added_mut());
                changed |= write.undo_choices(recorded.folders_mut());
            }
            changed
        })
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
        let mut recorded: R = match std::fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                format!(
                    "Could not decode {} at {}: {error}",
                    self.spec.choices,
                    file.display()
                )
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => R::default(),
            Err(error) => return Err(failed(error)),
        };
        let journal = journaling().then(|| (recorded.added().clone(), recorded.folders().clone()));
        if !change(&mut recorded)? {
            return Ok(());
        }
        write_private(file, &recorded).map_err(failed)?;
        if let Some((added, folders)) = journal {
            journal_write(FolderWrite {
                file: file.to_path_buf(),
                added: (added, recorded.added().clone()),
                folders: (folders, recorded.folders().clone()),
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

/// One write to a recorded file, as read and written under its lock: the
/// added folders and the choices before and after it. A refused settings
/// batch undoes only its own writes ([`ConfigDirs::undo`]), never the whole
/// file as it read it first: another core sharing the file may have changed
/// it since, and its change must stand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderWrite {
    pub file: PathBuf,
    pub added: (Vec<PathBuf>, Vec<PathBuf>),
    pub folders: (
        BTreeMap<PathBuf, FolderChoice>,
        BTreeMap<PathBuf, FolderChoice>,
    ),
}

impl FolderWrite {
    /// Undoes this write's change to the added folders in `now`: the whole
    /// list (its order included) when it is still what this write left;
    /// otherwise each folder this write added that is still there is
    /// removed, and each it removed that is still gone comes back where it
    /// was. True when `now` changed.
    fn undo_added(&self, now: &mut Vec<PathBuf>) -> bool {
        let (before, after) = &self.added;
        if before == after {
            return false;
        }
        if now == after {
            *now = before.clone();
            return true;
        }
        let mut changed = false;
        for path in after.iter().filter(|path| !before.contains(path)) {
            if let Some(at) = now.iter().position(|known| known == path) {
                now.remove(at);
                changed = true;
            }
        }
        for (at, path) in before.iter().enumerate() {
            if !after.contains(path) && !now.contains(path) {
                now.insert(at.min(now.len()), path.clone());
                changed = true;
            }
        }
        changed
    }

    /// Undoes this write's change to each folder's choice in `now`, for
    /// each choice still as this write left it. True when `now` changed.
    fn undo_choices(&self, now: &mut BTreeMap<PathBuf, FolderChoice>) -> bool {
        let (before, after) = &self.folders;
        let paths: std::collections::BTreeSet<&PathBuf> =
            before.keys().chain(after.keys()).collect();
        let mut changed = false;
        for path in paths {
            let (was, wrote) = (before.get(path), after.get(path));
            if was == wrote || now.get(path) != wrote {
                continue;
            }
            match was {
                Some(choice) => now.insert(path.clone(), choice.clone()),
                None => now.remove(path),
            };
            changed = true;
        }
        changed
    }
}

thread_local! {
    /// The writes [`journaled`] collects on this thread; `None` outside it.
    static JOURNAL: std::cell::RefCell<Option<Vec<FolderWrite>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `change` and returns, beside its result, every write it made to a
/// recorded file on this thread, in order, so a refused settings batch can
/// undo exactly its own ([`ConfigDirs::undo`]).
pub fn journaled<T>(change: impl FnOnce() -> T) -> (T, Vec<FolderWrite>) {
    struct Reset(Option<Vec<FolderWrite>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let outer = self.0.take();
            JOURNAL.with(|journal| *journal.borrow_mut() = outer);
        }
    }
    let reset = Reset(JOURNAL.with(|journal| journal.borrow_mut().replace(Vec::new())));
    let result = change();
    let writes = JOURNAL.with(|journal| journal.borrow_mut().take().unwrap_or_default());
    drop(reset);
    (result, writes)
}

fn journaling() -> bool {
    JOURNAL.with(|journal| journal.borrow().is_some())
}

fn journal_write(write: FolderWrite) {
    JOURNAL.with(|journal| {
        if let Some(writes) = journal.borrow_mut().as_mut() {
            writes.push(write);
        }
    });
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

    /// Three added folders, each shared, and the default.
    fn three_added(root: &Path) -> (ConfigDirs, PathBuf, [PathBuf; 3]) {
        let dirs = dirs(root);
        let default = root.join(".tool");
        let folders = [root.join("a"), root.join("b"), root.join("c")];
        for dir in std::iter::once(&default).chain(&folders) {
            std::fs::create_dir_all(dir).unwrap();
        }
        let names: Vec<String> = folders.iter().map(|f| f.display().to_string()).collect();
        dirs.set_added::<Recorded>(&names, root).unwrap();
        (dirs, default, folders)
    }

    /// Another writer (another core sharing the file) stops sharing a
    /// folder after the batch wrote and before it is undone: undoing the
    /// batch's own writes never shares that folder again.
    #[test]
    fn undoing_a_batch_keeps_another_writers_unsharing() {
        let temp = tempfile::tempdir().unwrap();
        let (dirs, default, [a, b, _]) = three_added(temp.path());
        let (wrote, writes) = journaled(|| {
            dirs.set_shared::<Recorded>(&a.display().to_string(), false, &default)?;
            // Another writer, while the batch runs, on another thread as
            // another process would be: not this batch's write.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        dirs.set_shared::<Recorded>(&b.display().to_string(), false, &default)
                    })
                    .join()
                    .unwrap()
            })
        });
        wrote.unwrap();
        assert_eq!(writes.len(), 1, "{writes:?}");
        dirs.undo::<Recorded>(&writes).unwrap();
        let recorded = dirs.recorded::<Recorded>();
        assert_eq!(
            recorded.choice(&a),
            FolderChoice { shared: true },
            "own write undone"
        );
        assert_eq!(
            recorded.choice(&b),
            FolderChoice { shared: false },
            "kept unshared"
        );
    }

    /// A batch's own change is undone whole, the list's order included.
    #[test]
    fn undoing_a_batch_puts_back_its_own_change() {
        let temp = tempfile::tempdir().unwrap();
        let (dirs, default, [a, b, c]) = three_added(temp.path());
        let before = dirs.recorded::<Recorded>();
        let ((), writes) = journaled(|| {
            let order = [c.display().to_string(), a.display().to_string()];
            dirs.set_added::<Recorded>(&order, temp.path()).unwrap();
            dirs.set_shared::<Recorded>(&a.display().to_string(), false, &default)
                .unwrap();
        });
        assert_eq!(writes.len(), 2);
        assert_ne!(dirs.recorded::<Recorded>(), before);
        dirs.undo::<Recorded>(&writes).unwrap();
        assert_eq!(dirs.recorded::<Recorded>(), before);
        assert_eq!(dirs.recorded::<Recorded>().added, vec![a, b, c]);
        // Undoing again changes nothing.
        let unchanged = dirs.recorded::<Recorded>();
        dirs.undo::<Recorded>(&writes).unwrap();
        assert_eq!(dirs.recorded::<Recorded>(), unchanged);
    }

    /// The batch and another writer each changed some folders, in the
    /// list and in the choices: only the batch's keys still as it left
    /// them go back.
    #[test]
    fn undoing_a_batch_touches_only_its_own_keys() {
        let temp = tempfile::tempdir().unwrap();
        let (dirs, default, [a, b, c]) = three_added(temp.path());
        let d = temp.path().join("d");
        std::fs::create_dir(&d).unwrap();
        let name = |path: &Path| path.display().to_string();
        // The batch: removes b, stops sharing a and c.
        let ((), writes) = journaled(|| {
            dirs.set_added::<Recorded>(&[name(&a), name(&c)], temp.path())
                .unwrap();
            dirs.set_shared::<Recorded>(&name(&a), false, &default)
                .unwrap();
            dirs.set_shared::<Recorded>(&name(&c), false, &default)
                .unwrap();
        });
        // Another writer since: stops sharing b (no longer added; the
        // default still watched), adds d, shares c again and unshares the
        // default.
        dirs.update(|recorded: &mut Recorded| {
            recorded
                .folders
                .insert(b.clone(), FolderChoice { shared: false });
            recorded.added.push(d.clone());
            true
        })
        .unwrap();
        dirs.set_shared::<Recorded>(&name(&c), true, &default)
            .unwrap();
        dirs.set_shared::<Recorded>(&name(&default), false, &default)
            .unwrap();
        dirs.undo::<Recorded>(&writes).unwrap();
        let recorded = dirs.recorded::<Recorded>();
        assert_eq!(
            recorded.added,
            vec![a.clone(), b.clone(), c.clone(), d],
            "b back, d kept"
        );
        assert_eq!(
            recorded.choice(&a),
            FolderChoice { shared: true },
            "own unsharing undone"
        );
        assert_eq!(
            recorded.choice(&b),
            FolderChoice { shared: false },
            "b back, still unshared"
        );
        assert_eq!(
            recorded.choice(&c),
            FolderChoice { shared: true },
            "the other writer's"
        );
        assert_eq!(
            recorded.choice(&default),
            FolderChoice { shared: false },
            "never the batch's"
        );
        let shared = |path: &Path| {
            dirs.watched::<Recorded>(&default)
                .into_iter()
                .find(|dir| dir.path == path)
                .map(|dir| dir.shared)
        };
        assert_eq!(shared(&b), Some(false), "b is watched again, unshared");
    }
}
