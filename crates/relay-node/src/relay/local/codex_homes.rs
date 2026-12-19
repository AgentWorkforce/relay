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
#[derive(Clone, Debug, Default)]
pub struct CodexHomeIndex(Arc<Mutex<HashMap<String, HomeKey>>>);

impl CodexHomeIndex {
    pub(crate) fn get(&self, thread: &str) -> Option<HomeKey> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&thread.to_ascii_lowercase())
            .cloned()
    }

    pub(crate) fn record(&self, thread: &str, home: HomeKey) {
        let key = thread.to_ascii_lowercase();
        let mut index = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if index.len() >= DEFAULT_ENTRIES && !index.contains_key(&key) {
            index.retain(|_, home| *home != HomeKey::Default);
            if home == HomeKey::Default && index.len() >= DEFAULT_ENTRIES {
                return;
            }
        }
        index.insert(key, home);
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
            .find(|(path, _)| path == home)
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
                if matches!(&hint, Some(HomeKey::Home(home)) if home != path) {
                    return HomeProof::Refused(HOME_CHANGED.into());
                }
                index.record(thread, HomeKey::Home(path.clone()));
                HomeProof::Home(path.clone(), (*config).clone())
            }
            [(HomeKey::Default, _)] => {
                if matches!(hint, Some(HomeKey::Home(_))) {
                    return HomeProof::Refused(HOME_CHANGED.into());
                }
                index.record(thread, HomeKey::Default);
                HomeProof::Default
            }
            [] => match hint {
                Some(HomeKey::Home(home)) if unreadable.contains(&HomeKey::Home(home.clone())) => {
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
            Some(HomeKey::Default) => Some(self.default.clone()),
            Some(HomeKey::Home(home)) => self.other(&home).cloned(),
            None if self.others.is_empty() => Some(self.default.clone()),
            None => self.prove(index, thread).config(self.default),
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
    /// Shares `index` with the injector (`LocalInjector::with_codex_home_index`).
    pub fn with_codex_home_index(mut self, index: CodexHomeIndex) -> Self {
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
    /// Shares `index` with the session directory.
    pub fn with_codex_home_index(mut self, index: CodexHomeIndex) -> Self {
        self.home_index = index;
        self
    }

    /// Gives each other home's router its own hook inbox from `hooks`.
    pub fn with_codex_home_hooks(mut self, hooks: Arc<codex::stop_hook::HomeHooks>) -> Self {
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
        if let Some(cached) = routers.get(home) {
            if cached.config == *config {
                return cached.router.clone();
            }
        }
        let routes = (self.home_routes)(config.clone(), self.table.clone(), self.config.uid);
        let inbox = self.home_hooks.as_ref().map(|hooks| hooks.inbox(home));
        let router = Arc::new(self.codex.for_home(routes, home.to_path_buf(), inbox));
        routers.insert(
            home.to_path_buf(),
            HomeCodexRouter {
                config: config.clone(),
                router: router.clone(),
            },
        );
        router
    }

    /// The router of the other home `target` was last proven in, if one
    /// was built and that home is still shared: never the default router.
    /// Reads (observing a handoff, a notice, a stall) go through this.
    pub(super) fn hinted_home_router(&self, target: &Target) -> Option<Arc<CodexRouter>> {
        let Some(HomeKey::Home(home)) = self.home_index.get(&target.id) else {
            return None;
        };
        HomeSet::read(&self.config).other(&home)?;
        self.cached_home_router(&home)
    }

    /// [`Self::hinted_home_router`] even for a home no longer shared, for
    /// cleanup alone: withdrawing the relay's own handoff from that home's
    /// queue reads and delivers nothing.
    pub(super) fn cleanup_home_router(&self, target: &Target) -> Option<Arc<CodexRouter>> {
        let Some(HomeKey::Home(home)) = self.home_index.get(&target.id) else {
            return None;
        };
        self.cached_home_router(&home)
    }

    fn cached_home_router(&self, home: &Path) -> Option<Arc<CodexRouter>> {
        self.home_codex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(home)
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
