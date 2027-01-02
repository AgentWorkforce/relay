//! Router resolution and config lookup for shared Codex homes.

use super::proof::holds;
use super::*;
use crate::relay::codex::router::CodexRoutes;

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
pub(in crate::relay::local) type HomeRoutes =
    Arc<dyn Fn(CodexConfig, Arc<dyn ProcessTable>, u32) -> Arc<dyn CodexRoutes> + Send + Sync>;

pub(in crate::relay::local) fn system_home_routes() -> HomeRoutes {
    Arc::new(|config, table, uid| Arc::new(SystemCodexRoutes::new(config, table, uid)))
}

/// Another home's router, kept with the configuration it was built for.
pub(in crate::relay::local) struct HomeCodexRouter {
    pub(super) config: CodexConfig,
    pub(super) router: Arc<CodexRouter>,
}

/// Where a message to a Codex thread goes (`LocalInjector::codex_route`).
pub(in crate::relay::local) enum CodexRoute {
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
    pub(in crate::relay::local) fn codex_config_for(&self, thread: &str) -> Option<CodexConfig> {
        HomeSet::read(&self.config)
            .prove(&self.codex_home_index, thread)
            .config(&self.config.codex)
    }

    /// The home `thread` is proven in: `None` for the default home, the
    /// other home's watched path for another; the outer `None` while it
    /// cannot be proven (`SessionDirectory::codex_hook_home`).
    pub(in crate::relay::local) fn codex_thread_home(
        &self,
        thread: &str,
    ) -> Option<Option<PathBuf>> {
        match HomeSet::read(&self.config).prove(&self.codex_home_index, thread) {
            HomeProof::Default => Some(None),
            HomeProof::Home(home, _) => Some(Some(home)),
            HomeProof::Unavailable(_) | HomeProof::Refused(_) => None,
        }
    }

    /// Whether no home, the default included, has ever proved `thread` or
    /// holds it in a readable catalog now (`SessionDirectory::
    /// codex_hook_thread_is_new`).
    pub(in crate::relay::local) fn codex_thread_is_new(&self, thread: &str) -> bool {
        if self.codex_home_index.get(thread).is_some() {
            return false;
        }
        let set = HomeSet::read(&self.config);
        std::iter::once(set.default)
            .chain(set.others.iter().map(|(_, config)| config))
            .all(|config| holds(config, thread) == Some(false))
    }

    /// Whether `thread` is proven in the default home (or there is no other).
    pub(in crate::relay::local) fn codex_in_default_home(&self, thread: &str) -> bool {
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
    pub(in crate::relay::local) fn with_home_routes(mut self, routes: HomeRoutes) -> Self {
        self.home_routes = routes;
        self
    }

    /// The one resolver for a message's route: a fleet worker's binding
    /// first, exactly as before, then the shared home proven to hold the
    /// thread.
    pub(in crate::relay::local) fn codex_route(&self, target: &Target) -> CodexRoute {
        match self.fleet_codex_router(target) {
            FleetCodexResolutionRouter::Bound(router) => CodexRoute::Fleet(router),
            FleetCodexResolutionRouter::Unavailable(reason) => CodexRoute::Unavailable(reason),
            FleetCodexResolutionRouter::Refused(reason) => CodexRoute::Refused(reason),
            FleetCodexResolutionRouter::NotManaged => self.codex_home_route(target),
        }
    }

    /// [`Self::codex_route`] without the fleet lookup, for the calls that
    /// never consulted a fleet binding: they used the default router.
    pub(in crate::relay::local) fn codex_home_route(&self, target: &Target) -> CodexRoute {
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
    pub(in crate::relay::local) fn codex_config_for(&self, target: &Target) -> Option<CodexConfig> {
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
    pub(in crate::relay::local) fn hinted_home_router(
        &self,
        target: &Target,
    ) -> Option<Arc<CodexRouter>> {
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
    pub(in crate::relay::local) fn cleanup_home_router(
        &self,
        target: &Target,
    ) -> Option<Arc<CodexRouter>> {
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
    pub(in crate::relay::local) fn bookkeeping_router(
        &self,
        target: &Target,
    ) -> Option<Arc<CodexRouter>> {
        match self.codex_home_route(target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => Some(self.codex.clone()),
            CodexRoute::Home(router, _) => Some(router),
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => self.hinted_home_router(target),
        }
    }

    /// [`Self::bookkeeping_router`] for cancelling and forgetting a wait:
    /// it may reach a home no longer shared (`cleanup_home_router`).
    pub(in crate::relay::local) fn cleanup_router(
        &self,
        target: &Target,
    ) -> Option<Arc<CodexRouter>> {
        match self.codex_home_route(target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => Some(self.codex.clone()),
            CodexRoute::Home(router, _) => Some(router),
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => self.cleanup_home_router(target),
        }
    }

    /// The router a read-only capability check asks, with no proof: the
    /// other home the thread was last proven in, else the default.
    pub(in crate::relay::local) fn hinted_router(&self, target: &Target) -> Arc<CodexRouter> {
        self.hinted_home_router(target)
            .unwrap_or_else(|| self.codex.clone())
    }

    /// Whether a pinned input store may still be used: the default home's,
    /// a shared home's, or a fleet worker's isolated SQLite home. A store
    /// shaped like a Codex home's own (its SQLite state in the home) that is
    /// neither the default nor a shared home is refused: an unknown home, or
    /// one no longer watched and shared.
    pub(in crate::relay::local) fn input_store_allowed(
        &self,
        home: &Path,
        sqlite_home: &Path,
    ) -> bool {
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
    pub(in crate::relay::local) fn home_router_for_store(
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
