//! Delivery into, and reading from, Codex threads in any shared Codex home
//! (`docs/design/codex-multiple-homes.md`, section 3).
//!
//! A thread's home is proven by catalog membership: it must hold an
//! unarchived row (`threads::contains_unarchived`) in exactly one shared
//! home, the desktop's default home counted. Two homes refuse; none falls
//! back to the default, as before there were other homes. Liveness stays the
//! kernel's to prove (the writer lock under `<home>/thread-writer-locks/`),
//! and a process's `CODEX_HOME` never authorizes anything: it only nominates
//! a home to watch (`codex_dirs`). Once a thread was proven in another home
//! it never falls back to the default home's queue: losing that proof is
//! unavailable or refused. A home that is not shared is never used.
//!
//! Which home a thread was last proven in is kept in a [`CodexHomeIndex`],
//! shared by `LocalSessions` and `LocalInjector`. It is only a hint: every
//! delivery proves membership again.
//!
//! Each other home gets its own `CodexRouter`, built on first use with that
//! home's `CodexConfig` (`CodexHomes::shared_configs`) and that home's own
//! hook inbox (`stop_hook::HomeHooks`). Once Agent Relay's Codex hook is
//! installed and trusted in the home, its threads take the hook route as the
//! default home's do; until then they take the queue route. A turn in
//! another home is never steered or interrupted (`CodexRouter::for_home`),
//! and a Relay Connect handoff there takes the queue alone
//! (`CodexRouter::inject_queue_only`).

use super::*;
use crate::relay::codex::router::CodexRoutes;

/// A thread is in more than one shared Codex home.
pub(super) const IN_SEVERAL_HOMES: &str =
    "This Codex thread is in more than one Codex home, so Agent Relay cannot tell which one to use.";
/// A thread proven in a home that is no longer watched and shared.
pub(super) const HOME_NOT_SHARED: &str = "This Codex thread's Codex home is no longer shared.";
/// A thread proven in one home is now found in another.
pub(super) const HOME_CHANGED: &str = "This Codex thread moved to another Codex home.";
/// A thread proven in a home is no longer in that home's catalog.
pub(super) const LEFT_HOME: &str = "This Codex thread is no longer in its Codex home.";
/// The catalog of the home a thread was proven in cannot be read.
pub(super) const HOME_UNREADABLE: &str = "Waiting — this Codex thread's Codex home cannot be read";
/// Another shared home's catalog cannot be read, so the thread cannot be
/// proven to be in one home only.
pub(super) const HOMES_UNREADABLE: &str =
    "Waiting — a shared Codex home cannot be read, so Agent Relay cannot tell which home holds this thread";

/// The most threads remembered in the default home; those in another home
/// are always kept, as they must never fall back to the default.
const DEFAULT_ENTRIES: usize = 4096;

/// The Codex home a thread was last proven in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HomeKey {
    /// The desktop's own Codex home (`LocalConfig::codex`).
    Default,
    /// Another shared home, by its watched path.
    Home(PathBuf),
}

/// Thread id → the Codex home it was last proven in. A hint, never proof.
///
/// Bindings to a home other than the default are kept in [`INDEX_FILE`] in
/// the relay home once the index is attached to it ([`Self::attach`]), so a
/// restart does not forget which home a thread was proven in: a thread that
/// has since left every catalog is still observed, withdrawn from and
/// refused in that home, never in the default's. The file only ever narrows
/// what is allowed, as every hint does: delivery proves membership again.
/// Cores sharing a relay home (a release and a Dev build) merge into the
/// file under its lock, so neither erases the other's bindings. A binding
/// keeps the home's real path, so a link retargeted later cannot carry a
/// thread to another home.
#[derive(Clone, Debug, Default)]
pub struct CodexHomeIndex(Arc<Mutex<IndexState>>);

#[derive(Debug, Default)]
struct IndexState {
    homes: HashMap<String, HomeKey>,
    /// Where the bindings to other homes are kept; `None` keeps nothing.
    file: Option<PathBuf>,
    /// This core's default home: a saved binding to it is no binding to
    /// another home (the core now runs with that home as its default).
    default_home: Option<PathBuf>,
    /// A binding is not yet on disk: the last write failed.
    dirty: bool,
}

/// Whether `left` and `right` configure the same home: the same `codex`,
/// with the same homes and socket by path or real path.
fn same_config(left: &CodexConfig, right: &CodexConfig) -> bool {
    left == right
        || (left.executable() == right.executable()
            && same_home(&left.home, &right.home)
            && same_home(&left.sqlite_home, &right.sqlite_home)
            && same_home(&left.ipc_socket, &right.ipc_socket))
}

/// The file in the relay home that keeps each thread's other home.
pub const INDEX_FILE: &str = "codex-thread-homes.json";

/// How long a save waits for another core to release [`INDEX_FILE`]'s
/// lock before it gives up and stays pending.
const SAVE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Whether `left` and `right` name the same home: the same path, or the
/// same folder by real path (a link and its target). A link retargeted to
/// another folder is another home.
pub(crate) fn same_home(left: &Path, right: &Path) -> bool {
    left == right || crate::relay::config_dirs::real(left) == crate::relay::config_dirs::real(right)
}

impl CodexHomeIndex {
    /// An index kept beside `config`'s Codex home choices, when they are
    /// kept in a file.
    pub(crate) fn for_config(config: &LocalConfig) -> CodexHomeIndex {
        let index = CodexHomeIndex::default();
        index.attach_to(config);
        index
    }

    /// [`Self::attach`] to the relay home `config`'s Codex home choices are
    /// kept in; nothing when they are kept nowhere (tests).
    pub(crate) fn attach_to(&self, config: &LocalConfig) {
        if let Some(dir) = config.codex_homes.file().and_then(Path::parent) {
            self.attach(dir.join(INDEX_FILE), &config.codex.home);
        }
    }

    /// Keeps the bindings to other homes in `file` from now on, first
    /// reading those it already keeps. Bindings learned in this process
    /// win over saved ones, and a saved binding to `default` (this core's
    /// default home) is left out. Attaching again changes nothing.
    pub(crate) fn attach(&self, file: PathBuf, default: &Path) {
        let mut state = self.lock();
        if state.file.is_some() {
            return;
        }
        state.default_home = Some(default.to_path_buf());
        // Unreadable now: nothing is loaded, and the first save, which
        // must read it, fails and stays pending rather than replacing it.
        state.merge(read_saved(&file).unwrap_or_default());
        state.file = Some(file);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, IndexState> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn get(&self, thread: &str) -> Option<HomeKey> {
        self.lock().homes.get(&thread.to_ascii_lowercase()).cloned()
    }

    /// Records that `thread` was proven in `home`. True unless the binding
    /// another core saved first now stands instead (the save merges it in),
    /// which the caller must treat as [`HOME_CHANGED`].
    pub(crate) fn record(&self, thread: &str, home: HomeKey) -> bool {
        let key = thread.to_ascii_lowercase();
        if self.lock().insert(key.clone(), home.clone()) {
            self.save();
        }
        self.agrees(&key, &home)
    }

    /// Whether `key`'s binding, if any, is `home`.
    fn agrees(&self, key: &str, home: &HomeKey) -> bool {
        match (self.lock().homes.get(key), home) {
            (None, _) | (Some(HomeKey::Default), HomeKey::Default) => true,
            (Some(HomeKey::Home(bound)), HomeKey::Home(home)) => same_home(bound, home),
            _ => false,
        }
    }

    /// Records that discovery found `thread` in `home` alone, unless it
    /// was proven in another home before, which only delivery's proof may
    /// settle (it refuses: [`HOME_CHANGED`]). Checked and recorded in one
    /// step, so a proof delivery records meanwhile is never overwritten.
    /// True when `thread` is bound to `home`.
    pub(crate) fn bind_found(&self, thread: &str, home: &Path) -> bool {
        let key = thread.to_ascii_lowercase();
        let path = home;
        let home = HomeKey::Home(path.to_path_buf());
        let save = {
            let mut state = self.lock();
            match state.homes.get(&key) {
                Some(HomeKey::Home(known)) if !same_home(known, path) => return false,
                Some(HomeKey::Home(_)) => state.dirty,
                _ => state.insert(key.clone(), home.clone()),
            }
        };
        if save {
            self.save();
        }
        // Another core may have bound it first: its binding, merged in by
        // the save, stands.
        self.agrees(&key, &home)
    }

    /// Writes the bindings to other homes, privately, merged under the
    /// file's lock with those another core saved meanwhile. The index's own
    /// lock is held only to merge and copy, never while waiting on the
    /// file, and the file's lock is waited on for [`SAVE_LOCK_WAIT`] at
    /// most. A failed save keeps the bindings in memory and is tried again
    /// on the next binding; an unreadable file is never replaced.
    fn save(&self) {
        let Some(file) = self.lock().file.clone() else {
            return;
        };
        let written = (|| -> std::io::Result<()> {
            let _lock = crate::platform::fs::lock_exclusive_bounded(
                &crate::relay::config_dirs::lock_path(&file),
                SAVE_LOCK_WAIT,
            )?;
            let saved = read_saved(&file)?;
            let threads = {
                let mut state = self.lock();
                state.merge(saved.clone());
                // Saved bindings this core leaves out (to its own default
                // home) are another core's: they are written back unchanged.
                let mut threads: std::collections::BTreeMap<String, PathBuf> =
                    saved.into_iter().collect();
                for (thread, home) in &state.homes {
                    if let HomeKey::Home(path) = home {
                        threads.insert(thread.clone(), path.clone());
                    }
                }
                threads
            };
            crate::relay::config_dirs::write_private(
                &file,
                &serde_json::json!({ "threads": threads }),
            )
        })();
        self.lock().dirty = written.is_err();
        if let Err(error) = written {
            crate::relay::diagnostics::write(format_args!(
                "codex homes: could not save which home each thread is in: {}",
                error.kind()
            ));
        }
    }
}

/// The bindings `file` keeps, each entry read on its own: a malformed one
/// (or a file that is not JSON at all) is left out without losing the
/// others. No file is none; a file that cannot be read is an error.
fn read_saved(file: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let Ok(saved) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Ok(Vec::new());
    };
    Ok(saved["threads"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(thread, home)| {
            let thread = thread.to_ascii_lowercase();
            let home = PathBuf::from(home.as_str()?);
            (is_uuid(&thread) && home.is_absolute()).then_some((thread, home))
        })
        .collect())
}

impl IndexState {
    /// Inserts a binding, writing the file when a binding to another home
    /// changed (or an earlier write failed): true when it must be saved
    /// ([`CodexHomeIndex::save`], outside this lock).
    fn insert(&mut self, key: String, home: HomeKey) -> bool {
        let home = match home {
            HomeKey::Home(path) => HomeKey::Home(crate::relay::config_dirs::real(&path)),
            HomeKey::Default => HomeKey::Default,
        };
        let index = &mut self.homes;
        if index.len() >= DEFAULT_ENTRIES && !index.contains_key(&key) {
            index.retain(|_, home| *home != HomeKey::Default);
            if home == HomeKey::Default && index.len() >= DEFAULT_ENTRIES {
                return self.dirty;
            }
        }
        let other = matches!(home, HomeKey::Home(_));
        let before = index.insert(key, home.clone());
        ((other || matches!(before, Some(HomeKey::Home(_)))) && before.as_ref() != Some(&home))
            || self.dirty
    }

    /// Saved bindings, except any to the default home. A thread's first
    /// binding to another home stands, as it does within one process
    /// ([`HOME_CHANGED`]): a saved one replaces a default hint or a
    /// different home this process bound it to without knowing it.
    fn merge(&mut self, saved: Vec<(String, PathBuf)>) {
        for (thread, home) in saved {
            if self
                .default_home
                .as_deref()
                .is_some_and(|default| same_home(default, &home))
            {
                continue;
            }
            match self.homes.get(&thread) {
                Some(HomeKey::Home(known)) if same_home(known, &home) => {}
                _ => {
                    self.homes.insert(thread, HomeKey::Home(home));
                }
            }
        }
    }
}

/// Which home a thread is proven in, now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HomeProof {
    /// The default home, or no shared home at all, as before other homes.
    Default,
    /// Exactly one other shared home: its path and configuration.
    Home(PathBuf, CodexConfig),
    /// The proven home's catalog cannot be read now.
    Unavailable(String),
    Refused(String),
}

impl HomeProof {
    /// The configuration to read the thread with; `None` while it cannot
    /// be proven.
    pub(super) fn config(self, default: &CodexConfig) -> Option<CodexConfig> {
        match self {
            HomeProof::Default => Some(default.clone()),
            HomeProof::Home(_, config) => Some(config),
            HomeProof::Unavailable(_) | HomeProof::Refused(_) => None,
        }
    }
}

/// The shared Codex homes as read now: the default and the others.
pub(super) struct HomeSet<'a> {
    default: &'a CodexConfig,
    /// Whether the person shares the default home. Delivery to it does not
    /// change either way (as before other homes), but an unshared default
    /// home's catalog is not read to prove another home.
    default_shared: bool,
    /// Every other shared home, by absolute path.
    others: Vec<(PathBuf, CodexConfig)>,
}

/// Whether `config`'s catalog holds `thread` unarchived: `None` while the
/// catalog cannot be read. A home with no catalog at all (only `auth.json`)
/// holds nothing.
fn holds(config: &CodexConfig, thread: &str) -> Option<bool> {
    if catalog_missing(config)? {
        return Some(false);
    }
    codex::threads::contains_unarchived(config, thread)
}

/// Whether `config` has no catalog file at all: `None` when that cannot be
/// told (a folder that cannot be searched), which is never absence.
fn catalog_missing(config: &CodexConfig) -> Option<bool> {
    match config.sqlite_home.join("state_5.sqlite").try_exists() {
        Ok(exists) => Some(!exists),
        Err(_) => None,
    }
}

impl<'a> HomeSet<'a> {
    /// Read again on every call, so a home turned off is not used again.
    pub(super) fn read(config: &'a LocalConfig) -> HomeSet<'a> {
        let shared = config.codex_homes.shared_configs(&config.codex);
        let default_shared = shared.iter().any(|(path, _)| path == &config.codex.home);
        let others = shared
            .into_iter()
            .filter(|(path, home)| {
                path != &config.codex.home
                    && path.is_absolute()
                    && home.home.is_absolute()
                    && home.sqlite_home.is_absolute()
            })
            .collect();
        HomeSet {
            default: &config.codex,
            default_shared,
            others,
        }
    }

    /// The homes whose catalogs count toward a proof: the default while it
    /// is shared, and every other shared home.
    fn counted(&self) -> Vec<(HomeKey, &CodexConfig)> {
        let mut counted = Vec::new();
        if self.default_shared {
            counted.push((HomeKey::Default, self.default));
        }
        counted.extend(
            self.others
                .iter()
                .map(|(path, config)| (HomeKey::Home(path.clone()), config)),
        );
        counted
    }

    /// Another shared home's configuration, by its watched path.
    pub(super) fn other(&self, home: &Path) -> Option<&CodexConfig> {
        self.others
            .iter()
            .find(|(path, _)| same_home(path, home))
            .map(|(_, config)| config)
    }

    /// Whether `store` is the input store of a shared home other than the
    /// default: its `CODEX_HOME` and SQLite home are that home.
    pub(super) fn other_with_store(&self, home: &Path, sqlite_home: &Path) -> Option<&PathBuf> {
        self.others
            .iter()
            .find(|(_, config)| config.home == home && config.sqlite_home == sqlite_home)
            .map(|(path, _)| path)
    }

    /// Proves which shared home holds `thread`, recording it in `index`.
    pub(super) fn prove(&self, index: &CodexHomeIndex, thread: &str) -> HomeProof {
        let hint = index.get(thread);
        if let Some(HomeKey::Home(home)) = &hint {
            if self.other(home).is_none() {
                return HomeProof::Refused(HOME_NOT_SHARED.into());
            }
        }
        if self.others.is_empty() || !is_uuid(thread) {
            // Only the default home: unchanged from before other homes.
            return HomeProof::Default;
        }
        // An unreadable catalog is not absence: it may hold a second copy.
        let mut found = Vec::new();
        let mut unreadable = Vec::new();
        for (key, config) in self.counted() {
            match holds(config, thread) {
                Some(true) => found.push((key, config)),
                Some(false) => {}
                None => unreadable.push(key),
            }
        }
        match found.as_slice() {
            [_, _, ..] => HomeProof::Refused(IN_SEVERAL_HOMES.into()),
            [_] if !unreadable.is_empty() => HomeProof::Unavailable(HOMES_UNREADABLE.into()),
            [(HomeKey::Home(path), config)] => {
                if matches!(&hint, Some(HomeKey::Home(home)) if !same_home(home, path)) {
                    return HomeProof::Refused(HOME_CHANGED.into());
                }
                // Another core's saved first binding, merged in by the
                // save, wins: refused, as within one process.
                if !index.record(thread, HomeKey::Home(path.clone())) {
                    return HomeProof::Refused(HOME_CHANGED.into());
                }
                HomeProof::Home(path.clone(), (*config).clone())
            }
            [(HomeKey::Default, _)] => {
                if matches!(hint, Some(HomeKey::Home(_))) {
                    return HomeProof::Refused(HOME_CHANGED.into());
                }
                if !index.record(thread, HomeKey::Default) {
                    return HomeProof::Refused(HOME_CHANGED.into());
                }
                HomeProof::Default
            }
            [] => match hint {
                Some(HomeKey::Home(home))
                    if unreadable
                        .iter()
                        .any(|key| matches!(key, HomeKey::Home(k) if same_home(k, &home))) =>
                {
                    HomeProof::Unavailable(HOME_UNREADABLE.into())
                }
                Some(HomeKey::Home(_)) => HomeProof::Refused(LEFT_HOME.into()),
                _ if !unreadable.is_empty() => HomeProof::Unavailable(HOMES_UNREADABLE.into()),
                // In no shared catalog: the default, as before other homes.
                _ => HomeProof::Default,
            },
        }
    }

    /// Those of `targets` whose catalog row is archived, each read in its
    /// own home. A thread with no recorded home (after a restart, say) is
    /// archived only when exactly one counted home has its row archived
    /// and none holds it unarchived or cannot be read: archiving releases
    /// the agent, so an uncertain thread is never archived.
    pub(super) fn archived<'t>(
        &self,
        index: &CodexHomeIndex,
        targets: impl IntoIterator<Item = &'t Target>,
    ) -> HashSet<String> {
        let targets: Vec<&Target> = targets.into_iter().collect();
        if self.others.is_empty() {
            // A thread proven in another home, now unshared, is never read
            // here: a default copy says nothing about it.
            return codex::threads::archived_ids(
                self.default,
                targets
                    .iter()
                    .filter(|t| !matches!(index.get(&t.id), Some(HomeKey::Home(_))))
                    .map(|t| t.id.as_str()),
            );
        }
        let (hinted, unhinted): (Vec<&Target>, Vec<&Target>) = targets
            .into_iter()
            .partition(|target| index.get(&target.id).is_some());
        let mut archived = HashSet::new();
        for (config, members) in self.group(index, hinted) {
            archived.extend(codex::threads::archived_ids(
                &config,
                members.iter().map(|t| t.id.as_str()),
            ));
        }
        if unhinted.is_empty() {
            return archived;
        }
        let counted = self.counted();
        let mut homes_of: HashMap<String, Vec<HomeKey>> = HashMap::new();
        for (key, config) in &counted {
            // Every counted home must answer: a failed read could hide a
            // second archived copy, so no thread without a home is retired.
            let found = match catalog_missing(config) {
                Some(true) => HashSet::new(),
                Some(false) => match codex::threads::archived_ids_checked(
                    config,
                    unhinted.iter().map(|t| t.id.as_str()),
                ) {
                    Some(found) => found,
                    None => return archived,
                },
                None => return archived,
            };
            for id in found {
                homes_of.entry(id).or_default().push(key.clone());
            }
        }
        for (id, homes) in homes_of {
            let [home] = homes.as_slice() else {
                continue;
            };
            if counted
                .iter()
                .any(|(_, config)| holds(config, &id) != Some(false))
            {
                continue;
            }
            if let HomeKey::Home(_) = home {
                index.record(&id, home.clone());
            }
            archived.insert(id);
        }
        archived
    }

    /// The configuration to read `thread` with in bulk reads (presence,
    /// archive, activity): the home it was last proven in while that home
    /// is still shared, else proven now.
    pub(super) fn hinted(&self, index: &CodexHomeIndex, thread: &str) -> Option<CodexConfig> {
        match index.get(thread) {
            Some(HomeKey::Default) => self.default_shared.then(|| self.default.clone()),
            Some(HomeKey::Home(home)) => self.other(&home).cloned(),
            None if self.others.is_empty() => self.default_shared.then(|| self.default.clone()),
            None => match self.prove(index, thread) {
                // Delivery can fall back to the default when no catalog
                // matched. This read-only hint must respect sharing.
                HomeProof::Default if !self.default_shared => None,
                proof => proof.config(self.default),
            },
        }
    }

    /// `targets` grouped by the configuration each is read with, by
    /// [`Self::hinted`]; targets that cannot be read are left out.
    pub(super) fn group<'t>(
        &self,
        index: &CodexHomeIndex,
        targets: impl IntoIterator<Item = &'t Target>,
    ) -> Vec<(CodexConfig, Vec<&'t Target>)> {
        let mut groups: Vec<(CodexConfig, Vec<&'t Target>)> = Vec::new();
        for target in targets {
            let Some(config) = self.hinted(index, &target.id) else {
                continue;
            };
            match groups.iter_mut().find(|(c, _)| *c == config) {
                Some((_, members)) => members.push(target),
                None => groups.push((config, vec![target])),
            }
        }
        groups
    }
}

/// The other shared homes' threads as last listed, each with its home,
/// kept while one of their catalogs cannot be read (`codex_sessions`).
#[derive(Default)]
pub(super) struct OtherHomeThreads {
    /// Bumped by every confirmed rename, so a read that began before one
    /// cannot bring the old title back.
    revision: u64,
    rows: Vec<(PathBuf, DiscoveredSession)>,
    /// The revision the last committed pass started at: an older pass
    /// still in flight never replaces its rows.
    committed: u64,
    /// Confirmed renames by thread, with the revision each was made at:
    /// a pass that began before one keeps its title, even for a thread
    /// no earlier pass listed.
    renames: HashMap<String, (u64, String)>,
    /// Which homes were shared at the last discovery pass, for the cached
    /// presentation filter ([`LocalSessions::without_unshared_codex`]).
    sharing: Option<Sharing>,
}

/// The sharing of the default home and the other shared homes, by real
/// path, as the last discovery pass read them.
#[derive(Clone, Debug)]
struct Sharing {
    default_shared: bool,
    others: Vec<PathBuf>,
}

impl Sharing {
    fn of(homes: &HomeSet) -> Sharing {
        Sharing {
            default_shared: homes.default_shared,
            others: homes
                .others
                .iter()
                .map(|(path, _)| crate::relay::config_dirs::real(path))
                .collect(),
        }
    }

    /// Whether a thread with `hint` is in a home shared now. No file is
    /// touched: bindings and `others` both keep real paths.
    fn allows(&self, hint: Option<HomeKey>) -> bool {
        match hint {
            Some(HomeKey::Home(home)) => self.others.contains(&home),
            _ => self.default_shared,
        }
    }
}

impl OtherHomeThreads {
    /// A confirmed native rename (`LocalSessions::set_codex_title`).
    pub(super) fn renamed(&mut self, id: &str, title: &str) {
        self.revision = self.revision.wrapping_add(1);
        self.renames
            .insert(id.to_ascii_lowercase(), (self.revision, title.to_owned()));
        for (_, row) in &mut self.rows {
            if row.target.id.eq_ignore_ascii_case(id) {
                row.title = title.to_owned();
            }
        }
    }
}

impl LocalSessions {
    /// Immediately after discovery every non-default row already has a
    /// binding. Avoid per-row catalog queries and implicit default bindings.
    pub(crate) fn just_listed_homes(&self) -> impl Fn(&str) -> Option<CodexConfig> + '_ {
        let homes = HomeSet::read(&self.config);
        move |thread| match self.codex_home_index.get(thread) {
            Some(HomeKey::Home(path)) => homes.other(&path).cloned(),
            Some(HomeKey::Default) | None => homes.default_shared.then(|| homes.default.clone()),
        }
    }

    /// Resolve only against this directory's currently shared homes.
    pub(crate) fn rollout_homes(&self) -> impl Fn(&str) -> Option<CodexConfig> + '_ {
        let homes = HomeSet::read(&self.config);
        move |thread| homes.hinted(&self.codex_home_index, thread)
    }

    /// One discovery pass over every shared Codex home
    /// (`docs/design/codex-multiple-homes.md`, section 2), given the
    /// default home's rows as `codex::try_discover` read them (`None` when
    /// its catalog cannot be read, as before other homes).
    ///
    /// - An unshared home is never listed, the default included.
    /// - Another home's thread is listed only when it is proven in that
    ///   home alone: every counted catalog was read, and only this home's
    ///   holds it unarchived. A thread in two homes is listed in neither.
    ///   Each one listed is bound to its home in the index, which keeps the
    ///   binding across restarts. A thread proven in another home before is
    ///   left out: delivery refuses it there ([`HOME_CHANGED`]).
    /// - The default home's thread is left out when a readable other home
    ///   holds it too, or it was proven in another home, as delivery
    ///   refuses both. With no other shared home nothing else is read.
    ///
    /// The other homes' rows go with the default's: `None` (its catalog
    /// cannot be read) stays `None`, so a caller keeps its last list. When
    /// the other homes cannot all be read, their last rows are listed, none
    /// of them live.
    pub(super) fn codex_homes_sessions(
        &self,
        default: Option<Vec<DiscoveredSession>>,
    ) -> Option<Vec<DiscoveredSession>> {
        let homes = HomeSet::read(&self.config);
        self.codex_other_threads
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sharing = Some(Sharing::of(&homes));
        if homes.others.is_empty() {
            self.codex_other_threads
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .rows
                .clear();
            // A default home turned off lists nothing, even while its
            // catalog cannot be read.
            return default
                .or_else(|| (!homes.default_shared).then(Vec::new))
                .map(|rows| self.listed_default(&homes, rows, &HashSet::new()));
        }
        // A default home that is not shared, or has no catalog at all (a
        // person who uses only `.codex-2`), lists nothing, rather than
        // keeping every home's list as an unreadable one does.
        let default = default.or_else(|| {
            (!homes.default_shared || catalog_missing(homes.default) == Some(true)).then(Vec::new)
        });
        let (revision, kept_ids): (u64, Vec<String>) = {
            let kept = self
                .codex_other_threads
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let ids = kept.rows.iter().map(|(_, row)| row.target.id.clone());
            (kept.revision, ids.collect())
        };
        let found = self.discover_other_homes(&homes);
        // The kept rows are asked about too: a readable catalog's copy
        // still drops one when this pass cannot list the other homes.
        let mut ids: Vec<&str> = default
            .iter()
            .flatten()
            .map(|row| row.target.id.as_str())
            .chain(kept_ids.iter().map(String::as_str))
            .collect();
        if let Some(found) = &found {
            ids.extend(found.iter().map(|(_, row)| row.target.id.as_str()));
        }
        ids.sort_unstable();
        ids.dedup();
        // Who holds each thread unarchived, per counted home: `None` for a
        // catalog that cannot be read now.
        let held: Vec<(HomeKey, Option<HashSet<String>>)> = homes
            .counted()
            .into_iter()
            .map(|(key, config)| {
                let held = match catalog_missing(config) {
                    Some(true) => Some(HashSet::new()),
                    Some(false) => {
                        codex::threads::unarchived_ids_checked(config, ids.iter().copied())
                    }
                    None => None,
                };
                (key, held)
            })
            .collect();
        let held_elsewhere: HashSet<String> = held
            .iter()
            .filter(|(key, _)| *key != HomeKey::Default)
            .filter_map(|(_, held)| held.as_ref())
            .flatten()
            .cloned()
            .collect();
        let all_read = held.iter().all(|(_, held)| held.is_some());
        let others: Vec<(PathBuf, DiscoveredSession)> = match found {
            Some(found) if all_read => {
                let mut listed: Vec<(PathBuf, DiscoveredSession)> = found
                    .into_iter()
                    .filter(|(home, row)| {
                        let id = &row.target.id;
                        let holders: Vec<&HomeKey> = held
                            .iter()
                            .filter(|(_, held)| held.as_ref().is_some_and(|h| h.contains(id)))
                            .map(|(key, _)| key)
                            .collect();
                        matches!(holders.as_slice(), [HomeKey::Home(only)] if same_home(only, home))
                            && self.codex_home_index.bind_found(id, home)
                    })
                    .collect();
                let mut kept = self
                    .codex_other_threads
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                // Renamed while this pass read: the confirmed title stands
                // until a later read sees it. Renames this pass began after
                // are seen in what it read, and are forgotten.
                for (_, row) in &mut listed {
                    if let Some((_, title)) = kept
                        .renames
                        .get(&row.target.id.to_ascii_lowercase())
                        .filter(|(at, _)| *at > revision)
                    {
                        row.title = title.clone();
                    }
                }
                if revision >= kept.committed {
                    kept.renames.retain(|_, (at, _)| *at > revision);
                    kept.committed = revision;
                    kept.rows = listed.clone();
                }
                listed
            }
            _ => {
                // Positive evidence still counts: a thread a readable
                // catalog shows in another counted home is not kept.
                let mut kept = self.retained_other_homes(&homes);
                kept.retain(|(home, row)| {
                    !held.iter().any(|(key, held)| {
                        !matches!(key, HomeKey::Home(k) if same_home(k, home))
                            && held.as_ref().is_some_and(|h| h.contains(&row.target.id))
                    })
                });
                kept
            }
        };
        let default = default.map(|rows| self.listed_default(&homes, rows, &held_elsewhere))?;
        Some(
            default
                .into_iter()
                .chain(others.into_iter().map(|(_, row)| row))
                .collect(),
        )
    }

    /// The rows kept from the last pass, for presentation while Codex
    /// cannot be read: the default home's as `retained` gives them, and
    /// every other home's, none live; each still filtered by sharing and
    /// home as a pass would.
    pub(super) fn retained_codex_sessions(
        &self,
        default: Vec<DiscoveredSession>,
    ) -> Vec<DiscoveredSession> {
        let homes = HomeSet::read(&self.config);
        let mut rows = self.listed_default(&homes, default, &HashSet::new());
        rows.extend(
            self.retained_other_homes(&homes)
                .into_iter()
                .map(|(_, row)| row),
        );
        rows
    }

    /// The default home's `rows` that may be listed: none while it is not
    /// shared, and none proven in another home or held by one
    /// (`held_elsewhere`).
    fn listed_default(
        &self,
        homes: &HomeSet,
        mut rows: Vec<DiscoveredSession>,
        held_elsewhere: &HashSet<String>,
    ) -> Vec<DiscoveredSession> {
        if !homes.default_shared {
            return Vec::new();
        }
        rows.retain(|row| {
            !held_elsewhere.contains(&row.target.id)
                && !matches!(
                    self.codex_home_index.get(&row.target.id),
                    Some(HomeKey::Home(_))
                )
        });
        rows
    }

    /// The other homes' rows from the last pass that listed them, none
    /// live, in homes still shared and still bound there.
    fn retained_other_homes(&self, homes: &HomeSet) -> Vec<(PathBuf, DiscoveredSession)> {
        self.codex_other_threads
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .rows
            .iter()
            .filter(|(home, row)| {
                homes.other(home).is_some()
                    && matches!(
                        self.codex_home_index.get(&row.target.id),
                        Some(HomeKey::Home(bound)) if same_home(&bound, home)
                    )
            })
            .map(|(home, row)| {
                (
                    home.clone(),
                    DiscoveredSession {
                        live: false,
                        ..row.clone()
                    },
                )
            })
            .collect()
    }

    /// Each other shared home's recent threads and its runtime-held user
    /// chats, before the one-home proof; `None` when a catalog that exists
    /// cannot be read.
    fn discover_other_homes(&self, homes: &HomeSet) -> Option<Vec<(PathBuf, DiscoveredSession)>> {
        let mut found = Vec::new();
        for (home, config) in &homes.others {
            if catalog_missing(config)? {
                // Signed in, never run: no threads.
                continue;
            }
            let mut rows = codex::try_discover_other_home(config, &*self.scans, self.config.uid)?;
            for (mut session, proof) in self.codex_runtime_sessions_in(config) {
                // Another home has no hook yet: its runtime-only chats are
                // live only while their runtime drains the queue.
                session.live = codex::processes::drains_queue(
                    &*self.table,
                    self.config.uid,
                    proof.process_id(),
                ) && proof.current(&*self.table, self.config.uid, &config.home);
                if let Some(row) = rows.iter_mut().find(|row| row.target == session.target) {
                    row.live |= session.live;
                } else {
                    rows.push(session);
                }
            }
            found.extend(rows.into_iter().map(|row| (home.clone(), row)));
        }
        Some(found)
    }

    /// The shared homes whose runtime-held chats may be listed: the default
    /// while shared, and every other shared home.
    pub(super) fn listed_codex_configs(&self) -> Vec<CodexConfig> {
        HomeSet::read(&self.config)
            .counted()
            .into_iter()
            .map(|(_, config)| config.clone())
            .collect()
    }

    /// The configuration of the shared home a runtime proof holds its chat
    /// in, when that is the one home the chat is proven in now: the
    /// default home's only while it is shared.
    pub(super) fn runtime_home(
        &self,
        proof: &crate::relay::process::CodexRuntimeProof,
    ) -> Option<CodexConfig> {
        let homes = HomeSet::read(&self.config);
        let config = match homes.prove(&self.codex_home_index, proof.thread()) {
            HomeProof::Default if homes.default_shared => self.config.codex.clone(),
            // Another home is reached only through its queue: a runtime
            // that does not drain it (a T3 app-server, say) cannot be sent
            // to, so it is no candidate.
            HomeProof::Home(_, config)
                if codex::processes::drains_queue(
                    &*self.table,
                    self.config.uid,
                    proof.process_id(),
                ) =>
            {
                config
            }
            _ => return None,
        };
        proof.in_home(&config.home).then_some(config)
    }

    /// Whether a Codex candidate without a runtime proof may be admitted
    /// now: proven in the default home while it is shared (whose liveness
    /// is checked as before), or in one other shared home while a trusted
    /// Codex of this user that drains the queue still holds its writer
    /// lock there (`codex::processes::queue_drained_in_home`).
    pub(super) fn codex_candidate_current(&self, thread: &str) -> bool {
        let homes = HomeSet::read(&self.config);
        match homes.prove(&self.codex_home_index, thread) {
            HomeProof::Default => homes.default_shared,
            HomeProof::Home(_, config) => {
                codex::processes::queue_drained_in_home(&*self.table, self.config.uid, &config.home)
                    .iter()
                    .any(|held| held.eq_ignore_ascii_case(thread))
            }
            HomeProof::Unavailable(_) | HomeProof::Refused(_) => false,
        }
    }

    /// Whether `target` is a Codex thread of a home not shared at the last
    /// discovery pass. Cached only: no file is read.
    pub(super) fn codex_unshared(&self, target: &Target) -> bool {
        if target.kind != SessionKind::Codex {
            return false;
        }
        let sharing = self
            .codex_other_threads
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sharing
            .clone();
        sharing.is_some_and(|sharing| !sharing.allows(self.codex_home_index.get(&target.id)))
    }

    /// `sessions` without the Codex rows of a home not shared at the last
    /// discovery pass, for the published listing
    /// (`SessionDirectory::filter_presentation`), which keeps a partition's
    /// last rows while its read fails. Cached only: no file is read.
    pub(super) fn without_unshared_codex(
        &self,
        mut sessions: Vec<DiscoveredSession>,
    ) -> Vec<DiscoveredSession> {
        sessions.retain(|row| !self.codex_unshared(&row.target));
        sessions
    }
}

/// The configuration of the one shared home that holds `thread`, proven
/// now with the session directory's `index` (`session_titles`): a thread
/// proven in another home is never renamed in the default home.
pub(crate) fn proven_config(
    config: &LocalConfig,
    index: &CodexHomeIndex,
    thread: &str,
) -> Option<CodexConfig> {
    HomeSet::read(config)
        .prove(index, thread)
        .config(&config.codex)
}

/// Builds the routes of another home's router; tests supply their own.
pub(super) type HomeRoutes =
    Arc<dyn Fn(CodexConfig, Arc<dyn ProcessTable>, u32) -> Arc<dyn CodexRoutes> + Send + Sync>;

pub(super) fn system_home_routes() -> HomeRoutes {
    Arc::new(|config, table, uid| Arc::new(SystemCodexRoutes::new(config, table, uid)))
}

/// Another home's router, kept with the configuration it was built for.
pub(super) struct HomeCodexRouter {
    pub(super) config: CodexConfig,
    pub(super) router: Arc<CodexRouter>,
}

/// Where a message to a Codex thread goes (`LocalInjector::codex_route`).
pub(super) enum CodexRoute {
    /// The default home's router.
    Default,
    /// Another shared home's router, and that home's configuration.
    Home(Arc<CodexRouter>, CodexConfig),
    /// A fleet worker's isolated router.
    Fleet(Arc<CodexRouter>),
    Unavailable(String),
    Refused(String),
}

impl LocalSessions {
    /// Shares `index` with the injector (`LocalInjector::with_codex_home_index`),
    /// keeping it beside this config's Codex home choices.
    pub fn with_codex_home_index(mut self, index: CodexHomeIndex) -> Self {
        index.attach_to(&self.config);
        self.codex_home_index = index;
        self
    }

    /// The configuration of the shared Codex home proven to hold `thread`;
    /// `None` while that cannot be proven.
    pub(super) fn codex_config_for(&self, thread: &str) -> Option<CodexConfig> {
        HomeSet::read(&self.config)
            .prove(&self.codex_home_index, thread)
            .config(&self.config.codex)
    }

    /// The home `thread` is proven in: `None` for the default home, the
    /// other home's watched path for another; the outer `None` while it
    /// cannot be proven (`SessionDirectory::codex_hook_home`).
    pub(super) fn codex_thread_home(&self, thread: &str) -> Option<Option<PathBuf>> {
        match HomeSet::read(&self.config).prove(&self.codex_home_index, thread) {
            HomeProof::Default => Some(None),
            HomeProof::Home(home, _) => Some(Some(home)),
            HomeProof::Unavailable(_) | HomeProof::Refused(_) => None,
        }
    }

    /// Whether no home, the default included, has ever proved `thread` or
    /// holds it in a readable catalog now (`SessionDirectory::
    /// codex_hook_thread_is_new`).
    pub(super) fn codex_thread_is_new(&self, thread: &str) -> bool {
        if self.codex_home_index.get(thread).is_some() {
            return false;
        }
        let set = HomeSet::read(&self.config);
        std::iter::once(set.default)
            .chain(set.others.iter().map(|(_, config)| config))
            .all(|config| holds(config, thread) == Some(false))
    }

    /// Whether `thread` is proven in the default home (or there is no other).
    pub(super) fn codex_in_default_home(&self, thread: &str) -> bool {
        HomeSet::read(&self.config).prove(&self.codex_home_index, thread) == HomeProof::Default
    }
}

impl LocalInjector {
    pub(crate) fn runtime_codex_home(&self, thread: &str) -> Option<CodexConfig> {
        HomeSet::read(&self.config).hinted(&self.home_index, thread)
    }

    /// Shares `index` with the session directory, keeping it beside this
    /// config's Codex home choices.
    pub fn with_codex_home_index(mut self, index: CodexHomeIndex) -> Self {
        index.attach_to(&self.config);
        self.home_index = index;
        self
    }

    /// Gives each other home's router its own hook inbox from `hooks`.
    pub(crate) fn with_codex_home_hooks(mut self, hooks: Arc<codex::stop_hook::HomeHooks>) -> Self {
        self.home_hooks = Some(hooks);
        self
    }

    /// Builds other homes' routes with `routes` (tests).
    #[cfg(test)]
    pub(super) fn with_home_routes(mut self, routes: HomeRoutes) -> Self {
        self.home_routes = routes;
        self
    }

    /// The one resolver for a message's route: a fleet worker's binding
    /// first, exactly as before, then the shared home proven to hold the
    /// thread.
    pub(super) fn codex_route(&self, target: &Target) -> CodexRoute {
        match self.fleet_codex_router(target) {
            FleetCodexResolutionRouter::Bound(router) => CodexRoute::Fleet(router),
            FleetCodexResolutionRouter::Unavailable(reason) => CodexRoute::Unavailable(reason),
            FleetCodexResolutionRouter::Refused(reason) => CodexRoute::Refused(reason),
            FleetCodexResolutionRouter::NotManaged => self.codex_home_route(target),
        }
    }

    /// [`Self::codex_route`] without the fleet lookup, for the calls that
    /// never consulted a fleet binding: they used the default router.
    pub(super) fn codex_home_route(&self, target: &Target) -> CodexRoute {
        match HomeSet::read(&self.config).prove(&self.home_index, &target.id) {
            HomeProof::Default => CodexRoute::Default,
            HomeProof::Home(home, config) => {
                CodexRoute::Home(self.home_router(&home, &config), config)
            }
            HomeProof::Unavailable(reason) => CodexRoute::Unavailable(reason),
            HomeProof::Refused(reason) => CodexRoute::Refused(reason),
        }
    }

    /// The configuration of the shared Codex home proven to hold the
    /// target's thread; `None` while that cannot be proven.
    pub(super) fn codex_config_for(&self, target: &Target) -> Option<CodexConfig> {
        HomeSet::read(&self.config)
            .prove(&self.home_index, &target.id)
            .config(&self.config.codex)
    }

    /// Another home's router, built on first use.
    fn home_router(&self, home: &Path, config: &CodexConfig) -> Arc<CodexRouter> {
        let mut routers = self.home_codex.lock().unwrap_or_else(|p| p.into_inner());
        // Keyed by real path: one store, one router, however it is named.
        let key = crate::relay::config_dirs::real(home);
        if let Some(cached) = routers.get(&key) {
            // The same home under another spelling keeps its router, and
            // with it the handoffs it holds.
            if same_config(&cached.config, config) {
                return cached.router.clone();
            }
        }
        let routes = (self.home_routes)(config.clone(), self.table.clone(), self.config.uid);
        let inbox = self.home_hooks.as_ref().map(|hooks| hooks.inbox(home));
        let router = Arc::new(self.codex.for_home(routes, home.to_path_buf(), inbox));
        routers.insert(
            key,
            HomeCodexRouter {
                config: config.clone(),
                router: router.clone(),
            },
        );
        router
    }

    /// The router of the other home `target` was last proven in while that
    /// home is still shared, built if this process has not yet (after a
    /// restart, the binding is read back from the index's file): never the
    /// default router. Reads (observing a handoff, a notice, a stall) go
    /// through this.
    pub(super) fn hinted_home_router(&self, target: &Target) -> Option<Arc<CodexRouter>> {
        let Some(HomeKey::Home(home)) = self.home_index.get(&target.id) else {
            return None;
        };
        let config = HomeSet::read(&self.config).other(&home)?.clone();
        // Keyed by the watched path, as delivery's router is.
        Some(self.home_router(&config.home.clone(), &config))
    }

    /// [`Self::hinted_home_router`] even for a home no longer shared, for
    /// cleanup alone: withdrawing the relay's own handoff from that home's
    /// queue reads and delivers nothing. A home no longer watched at all is
    /// reached only through a router this process already built.
    pub(super) fn cleanup_home_router(&self, target: &Target) -> Option<Arc<CodexRouter>> {
        let Some(HomeKey::Home(home)) = self.home_index.get(&target.id) else {
            return None;
        };
        if let Some(router) = self.cached_home_router(&home) {
            return Some(router);
        }
        let config = self
            .config
            .codex_homes
            .watched_config(&home, &self.config.codex)
            .filter(|config| config.home.is_absolute() && config.sqlite_home.is_absolute())?;
        Some(self.home_router(&config.home.clone(), &config))
    }

    fn cached_home_router(&self, home: &Path) -> Option<Arc<CodexRouter>> {
        self.home_codex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&crate::relay::config_dirs::real(home))
            .map(|cached| cached.router.clone())
    }

    /// The router that keeps a thread's pending notes and observes its
    /// notices, for bookkeeping that never delivers: the proven home's,
    /// else the still-shared home it was last proven in. `None` when
    /// neither is known.
    pub(super) fn bookkeeping_router(&self, target: &Target) -> Option<Arc<CodexRouter>> {
        match self.codex_home_route(target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => Some(self.codex.clone()),
            CodexRoute::Home(router, _) => Some(router),
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => self.hinted_home_router(target),
        }
    }

    /// [`Self::bookkeeping_router`] for cancelling and forgetting a wait:
    /// it may reach a home no longer shared (`cleanup_home_router`).
    pub(super) fn cleanup_router(&self, target: &Target) -> Option<Arc<CodexRouter>> {
        match self.codex_home_route(target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => Some(self.codex.clone()),
            CodexRoute::Home(router, _) => Some(router),
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => self.cleanup_home_router(target),
        }
    }

    /// The router a read-only capability check asks, with no proof: the
    /// other home the thread was last proven in, else the default.
    pub(super) fn hinted_router(&self, target: &Target) -> Arc<CodexRouter> {
        self.hinted_home_router(target)
            .unwrap_or_else(|| self.codex.clone())
    }

    /// Whether a pinned input store may still be used: the default home's,
    /// a shared home's, or a fleet worker's isolated SQLite home. A store
    /// shaped like a Codex home's own (its SQLite state in the home) that is
    /// neither the default nor a shared home is refused: an unknown home, or
    /// one no longer watched and shared.
    pub(super) fn input_store_allowed(&self, home: &Path, sqlite_home: &Path) -> bool {
        if !home.is_absolute() || !sqlite_home.is_absolute() {
            return false;
        }
        let default = &self.config.codex;
        if default.home == home && default.sqlite_home == sqlite_home {
            return true;
        }
        if home != sqlite_home {
            // A fleet worker's isolated store, as before.
            return true;
        }
        HomeSet::read(&self.config)
            .other_with_store(home, sqlite_home)
            .is_some()
    }

    /// The router of the shared home whose input store `store` is, built
    /// on first use; `None` when it is no shared home's.
    pub(super) fn home_router_for_store(
        &self,
        home: &Path,
        sqlite_home: &Path,
    ) -> Option<Arc<CodexRouter>> {
        let homes = HomeSet::read(&self.config);
        let path = homes.other_with_store(home, sqlite_home)?.clone();
        let config = homes.other(&path)?.clone();
        Some(self.home_router(&path, &config))
    }
}
