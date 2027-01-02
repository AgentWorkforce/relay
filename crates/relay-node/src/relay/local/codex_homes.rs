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

mod discovery;
mod proof;
mod routing;

pub(super) use discovery::{OtherHomeThreads, RuntimeCheck};
pub(super) use proof::{HomeProof, HomeSet};
pub(crate) use routing::proven_config;
pub(super) use routing::{system_home_routes, CodexRoute, HomeCodexRouter, HomeRoutes};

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
    /// Only changes to bindings kept on disk advance the revision.
    revision: u64,
    /// The revision included in the last successful write.
    saved_revision: u64,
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
                Some(HomeKey::Home(_)) => state.pending(),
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
        self.save_with(crate::relay::config_dirs::write_private);
    }

    fn save_with(&self, write: impl FnOnce(&Path, &serde_json::Value) -> std::io::Result<()>) {
        let Some(file) = self.lock().file.clone() else {
            return;
        };
        let written = (|| -> std::io::Result<()> {
            let _lock = crate::platform::fs::lock_exclusive_bounded(
                &crate::relay::config_dirs::lock_path(&file),
                SAVE_LOCK_WAIT,
            )?;
            let saved = read_saved(&file)?;
            let (threads, revision) = {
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
                (threads, state.revision)
            };
            write(&file, &serde_json::json!({ "threads": threads }))?;
            // Still under the file lock. Bindings added after the snapshot
            // remain pending even if their own save timed out.
            self.lock().saved_revision = revision;
            Ok(())
        })();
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
    fn pending(&self) -> bool {
        self.revision != self.saved_revision
    }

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
                return self.pending();
            }
        }
        let other = matches!(home, HomeKey::Home(_));
        let before = index.insert(key, home.clone());
        if (other || matches!(before, Some(HomeKey::Home(_)))) && before.as_ref() != Some(&home) {
            self.revision += 1;
        }
        self.pending()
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

#[cfg(test)]
mod save_tests {
    use super::*;

    #[test]
    fn finishing_an_older_save_keeps_a_later_binding_pending() {
        const FIRST: &str = "019a0000-0000-7000-8000-000000000001";
        const SECOND: &str = "019a0000-0000-7000-8000-000000000002";
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(INDEX_FILE);
        let default = temp.path().join(".codex");
        let other = temp.path().join(".codex-2");
        let index = CodexHomeIndex::default();
        index.attach(file.clone(), &default);
        assert!(index
            .lock()
            .insert(FIRST.into(), HomeKey::Home(other.clone())));

        // The first save holds the file lock and has already copied its
        // snapshot. The second save must time out before that write finishes.
        index.save_with(|path, snapshot| {
            assert!(index.bind_found(SECOND, &other));
            crate::relay::config_dirs::write_private(path, snapshot)
        });
        let reopened = || {
            let copy = CodexHomeIndex::default();
            copy.attach(file.clone(), &default);
            copy
        };
        let before = reopened();
        assert!(before.get(FIRST).is_some());
        assert_eq!(before.get(SECOND), None);

        // Rediscovering the same binding must retry the omitted write.
        assert!(index.bind_found(SECOND, &other));
        let after = reopened();
        assert_eq!(after.get(SECOND), before.get(FIRST));
        assert_eq!(after.get(FIRST), before.get(FIRST));
    }
}
