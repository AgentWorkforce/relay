//! Resolves the isolated Codex router owned by a fleet worker.
use super::*;

/// The fleet worker name encoded by the broker's isolated SQLite home.
pub(super) fn fleet_worker_name(table: &dyn ProcessTable, pid: i32) -> Option<String> {
    fleet_worker_home(table, pid).map(|(name, _)| name)
}

pub(crate) fn fleet_worker_home(table: &dyn ProcessTable, pid: i32) -> Option<(String, PathBuf)> {
    let raw = table.environment_var(pid, "CODEX_SQLITE_HOME")?;
    let path = PathBuf::from(raw.trim());
    if !path.is_absolute() || path.parent()?.file_name()? != "relay-agents" {
        return None;
    }
    let name = path
        .file_name()?
        .to_str()
        .filter(|name| !name.is_empty())
        .map(str::to_string)?;
    Some((name, path))
}


impl LocalInjector {
    pub(super) fn pin_codex_input_router(
        &self,
        target: &Target,
        message: &str,
        router: &CodexRouter,
    ) -> crate::relay::inject::InputStore {
        use crate::relay::inject::InputStore;
        let selected = router
            .input_store()
            .unwrap_or(InputStore::Unavailable)
            .checked();
        self.remember_input_store(target, message, selected);
        if self
            .input_stores
            .lock()
            .expect("input store lock holder panicked")
            .iter()
            .any(|(key, _)| *key == (target.key(), message.into()))
        {
            self.input_route_pins
                .lock()
                .expect("route pin lock holder panicked")
                .insert((target.key(), message.into()));
        }
        self.input_stores
            .lock()
            .expect("input store lock holder panicked")
            .iter()
            .find(|(key, _)| *key == (target.key(), message.into()))
            .map(|(_, store)| store.clone())
            .unwrap_or(InputStore::Unavailable)
    }

    pub(super) fn codex_input_router_matches(
        &self,
        target: &Target,
        message: &str,
        router: &CodexRouter,
    ) -> bool {
        if !self
            .input_route_pins
            .lock()
            .expect("route pin lock holder panicked")
            .contains(&(target.key(), message.into()))
        {
            return true;
        }
        use crate::relay::inject::InputStore;
        let original = self
            .input_stores
            .lock()
            .expect("input store lock holder panicked")
            .iter()
            .find(|(key, _)| *key == (target.key(), message.into()))
            .map(|(_, store)| store.clone());
        !matches!(original, Some(InputStore::Codex { .. })) || original == router.input_store()
    }

    pub(super) fn original_input_router(
        &self,
        store: Option<&crate::relay::inject::InputStore>,
    ) -> Option<Arc<CodexRouter>> {
        use crate::relay::inject::InputStore;
        let Some(InputStore::Codex { home, sqlite_home }) = store else {
            return None;
        };
        if !home.is_absolute() || !sqlite_home.is_absolute() {
            return None;
        }
        if self.codex.input_store().as_ref() == store {
            return Some(self.codex.clone());
        }
        // Another shared Codex home's router first. A store of a home that
        // is no longer watched and shared, or of no known home, is refused.
        if let Some(router) = self.home_router_for_store(home, sqlite_home) {
            return Some(router);
        }
        if !self.input_store_allowed(home, sqlite_home) {
            return None;
        }
        if let Some(router) = self
            .fleet_codex
            .lock()
            .expect("fleet router lock holder panicked")
            .values()
            .map(|cached| cached.router.clone())
            .find(|r| r.input_store().as_ref() == store)
        {
            return Some(router);
        }
        Some(Arc::new(CodexRouter::new(Arc::new(
            SystemCodexRoutes::new(
                CodexConfig {
                    home: home.clone(),
                    sqlite_home: sqlite_home.clone(),
                    startup_executable: None,
                    executable: None,
                    ipc_socket: home.join("ipc/ipc.sock"),
                },
                self.table.clone(),
                self.config.uid,
            ),
        ))))
    }

    pub(super) fn remember_input_store(
        &self,
        target: &Target,
        message: &str,
        store: crate::relay::inject::InputStore,
    ) {
        let key = (target.key(), message.into());
        let mut pending = self.input_stores.lock().unwrap_or_else(|p| p.into_inner());
        if pending.iter().any(|(original, _)| *original == key) {
            return;
        }
        if pending.len() >= 1_000 {
            // An unfinished original cannot become a replacement worker's
            // store after eviction. Untracked fleet inputs stay unknown.
            return;
        }
        pending.push_back((key, store));
    }
    pub(super) fn fleet_codex_router(&self, target: &Target) -> FleetCodexResolutionRouter {
        match self.fleet_codex_binding(target) {
            FleetCodexResolution::NotManaged => {
                let cached = self
                    .fleet_codex
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&target.key())
                    .map(|cached| cached.binding.clone());
                let Some(binding) = cached else {
                    return FleetCodexResolutionRouter::NotManaged;
                };
                match self.table.process(binding.pid) {
                    Some(process)
                        if process.start == binding.start && process.uid == self.config.uid =>
                    {
                        FleetCodexResolutionRouter::Unavailable(
                            "The fleet worker registration is temporarily unavailable.".into(),
                        )
                    }
                    Some(_) => FleetCodexResolutionRouter::Refused(
                        "The fleet Codex process was replaced.".into(),
                    ),
                    None if self.table.process_gone(binding.pid) => {
                        FleetCodexResolutionRouter::Refused("The fleet Codex process ended.".into())
                    }
                    None => FleetCodexResolutionRouter::Unavailable(
                        "The fleet Codex process could not be verified.".into(),
                    ),
                }
            }
            FleetCodexResolution::Unavailable(reason) => {
                FleetCodexResolutionRouter::Unavailable(reason)
            }
            FleetCodexResolution::Refused(reason) => FleetCodexResolutionRouter::Refused(reason),
            FleetCodexResolution::Bound(binding) => {
                let mut routes = self.fleet_codex.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(cached) = routes.get(&target.key()) {
                    if cached.binding == binding {
                        return FleetCodexResolutionRouter::Bound(cached.router.clone());
                    }
                }
                let router = Arc::new(CodexRouter::new(Arc::new(SystemCodexRoutes::new(
                    binding.config.clone(),
                    self.table.clone(),
                    self.config.uid,
                ))));
                routes.insert(
                    target.key(),
                    FleetCodexRouter {
                        binding,
                        router: router.clone(),
                    },
                );
                FleetCodexResolutionRouter::Bound(router)
            }
        }
    }

    /// A fleet router exists only once a delivery went through it, so a
    /// thread no router is watching needs no fleet lookup: that would scan
    /// processes for every idle Codex registration on every pass.
    pub(super) fn codex_stall(
        &self,
        target: &Target,
    ) -> Option<crate::relay::claude::inbox::InboxStall> {
        let fleet = self
            .fleet_codex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&target.key())
            .map(|cached| cached.router.clone());
        match fleet {
            None => self.hinted_router(target).inbox_stall(&target.id),
            Some(router) if !router.watching(&target.id) => None,
            Some(_) => match self.fleet_codex_router(target) {
                FleetCodexResolutionRouter::Bound(router) => router.inbox_stall(&target.id),
                _ => None,
            },
        }
    }
}
