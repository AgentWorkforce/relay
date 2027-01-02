//! Agent Relay's Codex hook in every shared Codex home, not only the
//! default one (`docs/design/codex-multiple-homes.md`, section 4).
//!
//! Each other shared home gets the same hook the default home does, by the
//! same code (`CodexStopHookSettings` for that home): its `hooks.json`
//! entries, their trust in its `config.toml` and the sandbox rules in its
//! `rules`. It follows the default home's On/Off choice. A home the hook was
//! put in is recorded in the core's data folder, and once that home is no
//! longer shared (or the hook is turned off) Agent Relay's own entries are
//! taken out of it again. A home the hook was never put in is never
//! touched, shared or not.
//!
//! Each such home also has a hook inbox of its own ([`HomeHooks`]), with its
//! running-turn claims kept apart from the default home's, so a claim one
//! home's hook takes can never settle a message for a thread in another.
//! Its readiness is that home's alone: its threads take the hook route once
//! the hook is installed and trusted there, and the queue route until then.

use super::{CodexStopHookSettings, StopHookInbox};
use crate::relay::codex::turn_hook::{TurnInbox, RECORD};
use crate::relay::codex_dirs::{CodexHomes, Origin};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};

/// The folder, in the core's data, that keeps one folder per other Codex
/// home: its running-turn claims, whether trusting the hook created its
/// `config.toml`, and the record that the hook was put in it.
const HOMES_DIR: &str = "codex-home-hooks";

/// The file, in a home's folder, that records the hook was put in that home
/// (its path), so it is taken out again once the home is no longer shared.
const INSTALLED: &str = "installed-home";

/// The folder in `state_dir` kept for the Codex home `home`.
fn home_dir(state_dir: &Path, home: &Path) -> PathBuf {
    let digest = format!("{:x}", Sha256::digest(home.as_os_str().as_encoded_bytes()));
    state_dir.join(HOMES_DIR).join(&digest[..32])
}

fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.into())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// One other home's inbox, and whether that home was shared when the hook
/// settings last looked.
struct Entry {
    inbox: Arc<StopHookInbox>,
    shared: bool,
}

/// The hook inbox of every Codex home: the default home's, and one per other
/// shared home, made on first use. A home's inbox is kept for the core's
/// life, so a router built for it and the hook settings always share it.
pub struct HomeHooks {
    default_home: PathBuf,
    default: Arc<StopHookInbox>,
    /// The core's data folder, which keeps each home's running-turn claims;
    /// `None` keeps none (nothing is offered to a running turn then).
    state_dir: Option<PathBuf>,
    homes: Mutex<HashMap<PathBuf, Entry>>,
}

impl HomeHooks {
    pub(crate) fn new(
        default_home: PathBuf,
        default: Arc<StopHookInbox>,
        state_dir: Option<PathBuf>,
    ) -> HomeHooks {
        HomeHooks {
            default_home,
            default,
            state_dir,
            homes: Mutex::default(),
        }
    }

    /// The default home's inbox.
    #[cfg(test)]
    pub(crate) fn default_inbox(&self) -> &Arc<StopHookInbox> {
        &self.default
    }

    /// The inbox of the other Codex home `home` (by its watched path), made
    /// on first use: not ready until the hook is in that home.
    pub(crate) fn inbox(&self, home: &Path) -> Arc<StopHookInbox> {
        lock(&self.homes)
            .entry(home.to_path_buf())
            .or_insert_with(|| {
                let turns = match &self.state_dir {
                    Some(state_dir) => TurnInbox::open(home_dir(state_dir, home).join(RECORD)),
                    None => TurnInbox::default(),
                };
                Entry {
                    inbox: Arc::new(StopHookInbox::for_home(home.to_path_buf(), turns)),
                    shared: false,
                }
            })
            .inbox
            .clone()
    }

    /// Notes which other homes are shared now: every other one is not, and
    /// its hook is no longer ready.
    pub(crate) fn set_shared(&self, shared: &[PathBuf]) {
        for home in shared {
            self.inbox(home);
        }
        for (home, entry) in lock(&self.homes).iter_mut() {
            entry.shared = shared.contains(home);
            if !entry.shared {
                entry.inbox.set_ready(false);
            }
        }
    }

    /// The inbox for a hook call that names `claim` as its Codex home (the
    /// hook's own `CODEX_HOME`): the default home's when it names none or
    /// the default home, else that of the shared home it names. `None`
    /// refuses the call: a relative path, or a home that is not shared or
    /// not watched at all. The name is only the call's claim; the thread
    /// must still be proven in that home before anything is handed over.
    pub(crate) fn for_claim(&self, claim: Option<&Path>) -> Option<Arc<StopHookInbox>> {
        let Some(claim) = claim else {
            return Some(self.default.clone());
        };
        if !claim.is_absolute() {
            return None;
        }
        let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
        let claim = real(claim);
        if claim == real(&self.default_home) {
            return Some(self.default.clone());
        }
        lock(&self.homes)
            .iter()
            .find(|(home, entry)| entry.shared && (**home == claim || real(home) == claim))
            .map(|(_, entry)| entry.inbox.clone())
    }
}

/// What the default home's settings need to bring the hook to every other
/// shared Codex home (`CodexStopHookSettings::with_other_homes`).
pub(super) struct OtherHomes {
    homes: CodexHomes,
    hooks: Arc<HomeHooks>,
    /// Homes the hook was installed in (or tried) since they were last
    /// shared, so a hook that is current there is not trusted again on
    /// every pass.
    tried: Mutex<HashSet<PathBuf>>,
    /// One pass at a time: the start-up refresh runs beside the ticks.
    pass: Mutex<()>,
}

impl CodexStopHookSettings {
    /// Also puts the hook in every other Codex home `homes` shares, each
    /// with its own inbox from `hooks`. Needs [`Self::with_state_dir`],
    /// which records the homes the hook was put in.
    pub(crate) fn with_other_homes(mut self, homes: CodexHomes, hooks: Arc<HomeHooks>) -> Self {
        self.others = Some(OtherHomes {
            homes,
            hooks,
            tried: Mutex::default(),
            pass: Mutex::default(),
        });
        self
    }

    /// The same hook, by the same command and trust, in the Codex home
    /// `home`, with `inbox` and its own folder `state_dir` for the
    /// `config.toml` marker. It leaves the probe's link to the default
    /// home's settings.
    fn in_home(
        &self,
        home: &Path,
        inbox: Arc<StopHookInbox>,
        state_dir: PathBuf,
    ) -> CodexStopHookSettings {
        CodexStopHookSettings {
            codex_home: home.to_path_buf(),
            command: self.command.clone(),
            inbox,
            trust: self.trust.clone(),
            live_refresh: self.live_refresh.clone(),
            untrust: self.untrust.clone(),
            sandbox: self.sandbox.clone(),
            state_dir: Some(state_dir),
            alias: self.alias.clone(),
            checked: AtomicBool::new(false),
            mutation: Mutex::new(()),
            startup_discovery: self.startup_discovery.clone(),
            owns_alias: false,
            others: None,
            mcp_server: self.mcp_server.clone(),
        }
    }

    /// Brings every other Codex home in line with the hook's choice here:
    /// installed and trusted in each shared home while the hook is wanted
    /// (again in all of them with `again`, else only where it is not
    /// current or not tried yet), and taken out of each home it was put in
    /// that is no longer shared, or of all of them once the hook is off.
    /// A home never recorded as having the hook is never written.
    pub(super) fn reconcile_other_homes(&self, again: bool) {
        let (Some(others), Some(state_dir)) = (&self.others, &self.state_dir) else {
            return;
        };
        let _pass = lock(&others.pass);
        let wanted = self.wanted();
        // Saved choices that cannot be read are not consent: nothing is
        // installed until they can be. Off still applies: then no home
        // counts as shared, and every recorded home is taken out.
        let shared = match self.other_shared(others) {
            Some(shared) => shared,
            None if !wanted => Vec::new(),
            None => {
                crate::relay::diagnostics::write(format_args!(
                    "codex: Codex home choices unreadable; no hook installed"
                ));
                return;
            }
        };
        others.hooks.set_shared(&shared);
        let mut tried = lock(&others.tried);
        tried.retain(|home| shared.contains(home));
        if again {
            tried.clear();
        }
        for home in &shared {
            self.reconcile_shared_home(state_dir, others, home, wanted, &mut tried);
        }
        self.prune_unshared_homes(state_dir, others, &shared, wanted);
    }

    fn reconcile_shared_home(
        &self,
        state_dir: &Path,
        others: &OtherHomes,
        home: &Path,
        wanted: bool,
        tried: &mut HashSet<PathBuf>,
    ) {
        let folder = home_dir(state_dir, home);
        let inbox = others.hooks.inbox(home);
        // Its record must name it exactly, or it could not be taken out
        // again: a path that is not Unicode gets no hook.
        if home.to_str().is_none() {
            inbox.set_ready(false);
            return;
        }
        let settings = self.in_home(home, inbox.clone(), folder.clone());
        if !wanted {
            inbox.set_ready(false);
            if installed_in(&folder).is_some() {
                settings.take_out_of_home(&folder);
            }
            return;
        }
        if !settings.applies() {
            inbox.set_ready(false);
            return;
        }
        if tried.contains(home) && settings.current() {
            return;
        }
        tried.insert(home.to_path_buf());
        // Recorded before anything is written, so a hook half put in is
        // still taken out once the home is no longer shared.
        if let Err(error) = record_installed(&folder, home) {
            inbox.set_ready(false);
            crate::relay::diagnostics::write(format_args!(
                "codex: hook not installed in {}: {error}",
                home.display()
            ));
            return;
        }
        let outcome = settings.install();
        if let Err(error) = &outcome {
            crate::relay::diagnostics::write(format_args!(
                "codex: hook not installed in {}: {error}",
                home.display()
            ));
        }
        inbox.set_ready(outcome.is_ok());
    }

    /// Homes the hook was put in that are no longer shared. While the
    /// hook is on, one that is the default home now, or another shared
    /// home by another path, is still in use: only its record goes. A
    /// distinct home whose `hooks.json` is one of theirs by a link keeps
    /// its record, and is taken out once that file is no longer in use.
    fn prune_unshared_homes(
        &self,
        state_dir: &Path,
        others: &OtherHomes,
        shared: &[PathBuf],
        wanted: bool,
    ) {
        let active: Vec<&Path> = if wanted {
            shared
                .iter()
                .map(PathBuf::as_path)
                .chain(std::iter::once(self.codex_home.as_path()))
                .collect()
        } else {
            Vec::new()
        };
        let in_use: Vec<PathBuf> = active.iter().map(|home| real_path(home)).collect();
        let hooks_in_use: Vec<PathBuf> = active
            .iter()
            .map(|home| real_path(&home.join("hooks.json")))
            .collect();
        for (folder, home) in installed_homes(state_dir) {
            if shared.contains(&home) {
                continue;
            }
            if in_use.contains(&real_path(&home)) {
                forget_installed(&folder);
                continue;
            }
            if hooks_in_use.contains(&real_path(&home.join("hooks.json"))) {
                continue;
            }
            let settings = self.in_home(&home, others.hooks.inbox(&home), folder.clone());
            settings.take_out_of_home(&folder);
        }
    }

    /// Every other watched Codex home that is shared now; `None` while the
    /// saved choices cannot be read.
    fn other_shared(&self, others: &OtherHomes) -> Option<Vec<PathBuf>> {
        let watched = others.homes.watched_checked(&self.codex_home)?;
        Some(
            watched
                .into_iter()
                .filter(|dir| {
                    dir.shared
                        && dir.origin != Origin::Default
                        && dir.path != self.codex_home
                        && dir.path.is_absolute()
                })
                .map(|dir| dir.path)
                .collect(),
        )
    }

    /// Whether another shared Codex home could take the hook: then the
    /// setting is shown and offered even when the default home does not
    /// exist (Codex used only with `CODEX_HOME=~/.codex-work`, say).
    pub(super) fn other_homes_apply(&self) -> bool {
        self.others
            .as_ref()
            .and_then(|others| self.other_shared(others))
            .is_some_and(|shared| shared.iter().any(|home| home.is_dir()))
    }

    /// Whether the hook is ready in another shared Codex home.
    pub(super) fn other_homes_ready(&self) -> bool {
        self.others.as_ref().is_some_and(|others| {
            self.other_shared(others)
                .unwrap_or_default()
                .iter()
                .any(|home| others.hooks.inbox(home).is_ready())
        })
    }

    /// Takes the hook out of this home, and forgets that it was put in once
    /// that worked or the home is gone; a failure is tried again next pass.
    fn take_out_of_home(&self, folder: &Path) {
        self.inbox.set_ready(false);
        // Only a home that is gone is forgotten: one that cannot be looked
        // at now keeps its record for a later pass.
        match std::fs::metadata(&self.codex_home) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                forget_installed(folder);
                return;
            }
            Ok(metadata) if !metadata.is_dir() => {
                forget_installed(folder);
                return;
            }
            Err(error) => {
                crate::relay::diagnostics::write(format_args!(
                    "codex: hook not taken out of {}: {error}",
                    self.codex_home.display()
                ));
                return;
            }
            Ok(_) => {}
        }
        match self.remove() {
            Ok(()) => forget_installed(folder),
            Err(error) => crate::relay::diagnostics::write(format_args!(
                "codex: hook not taken out of {}: {error}",
                self.codex_home.display()
            )),
        }
    }
}

/// The home recorded in `folder` as having the hook put in it.
fn installed_in(folder: &Path) -> Option<PathBuf> {
    std::fs::read_to_string(folder.join(INSTALLED))
        .ok()
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

fn record_installed(folder: &Path, home: &Path) -> Result<(), String> {
    if installed_in(folder).as_deref() == Some(home) {
        return Ok(());
    }
    crate::platform::fs::create_private_dir_all(folder).map_err(|error| error.to_string())?;
    crate::platform::fs::write_private(&folder.join(INSTALLED), home.as_os_str().as_encoded_bytes())
}

fn forget_installed(folder: &Path) {
    let _ = std::fs::remove_file(folder.join(INSTALLED));
}

/// Every home recorded as having the hook put in it, with its folder; only
/// a folder named for that home counts.
fn installed_homes(state_dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(state_dir.join(HOMES_DIR)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter_map(|folder| {
            let home = installed_in(&folder)?;
            (home_dir(state_dir, &home) == folder).then_some((folder, home))
        })
        .collect()
}

#[cfg(test)]
#[path = "homes/tests.rs"]
mod tests;
