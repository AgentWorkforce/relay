//! Catalog membership proof across shared Codex homes.

use super::*;

/// Which home a thread is proven in, now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::relay::local) enum HomeProof {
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
    pub(in crate::relay::local) fn config(self, default: &CodexConfig) -> Option<CodexConfig> {
        match self {
            HomeProof::Default => Some(default.clone()),
            HomeProof::Home(_, config) => Some(config),
            HomeProof::Unavailable(_) | HomeProof::Refused(_) => None,
        }
    }
}

/// The shared Codex homes as read now: the default and the others.
pub(in crate::relay::local) struct HomeSet<'a> {
    pub(super) default: &'a CodexConfig,
    /// Whether the person shares the default home. Delivery to it does not
    /// change either way (as before other homes), but an unshared default
    /// home's catalog is not read to prove another home.
    pub(super) default_shared: bool,
    /// Every other shared home, by absolute path.
    pub(super) others: Vec<(PathBuf, CodexConfig)>,
}

/// Whether `config`'s catalog holds `thread` unarchived: `None` while the
/// catalog cannot be read. A home with no catalog at all (only `auth.json`)
/// holds nothing.
pub(super) fn holds(config: &CodexConfig, thread: &str) -> Option<bool> {
    if catalog_missing(config)? {
        return Some(false);
    }
    codex::threads::contains_unarchived(config, thread)
}

/// Whether `config` has no catalog file at all: `None` when that cannot be
/// told (a folder that cannot be searched), which is never absence.
pub(super) fn catalog_missing(config: &CodexConfig) -> Option<bool> {
    match config.sqlite_home.join("state_5.sqlite").try_exists() {
        Ok(exists) => Some(!exists),
        Err(_) => None,
    }
}

impl<'a> HomeSet<'a> {
    /// Read again on every call, so a home turned off is not used again.
    pub(in crate::relay::local) fn read(config: &'a LocalConfig) -> HomeSet<'a> {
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
    pub(super) fn counted(&self) -> Vec<(HomeKey, &CodexConfig)> {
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
    pub(in crate::relay::local) fn other(&self, home: &Path) -> Option<&CodexConfig> {
        self.others
            .iter()
            .find(|(path, _)| same_home(path, home))
            .map(|(_, config)| config)
    }

    /// Whether `store` is the input store of a shared home other than the
    /// default: its `CODEX_HOME` and SQLite home are that home.
    pub(in crate::relay::local) fn other_with_store(
        &self,
        home: &Path,
        sqlite_home: &Path,
    ) -> Option<&PathBuf> {
        self.others
            .iter()
            .find(|(_, config)| config.home == home && config.sqlite_home == sqlite_home)
            .map(|(path, _)| path)
    }

    /// Proves which shared home holds `thread`, recording it in `index`.
    pub(in crate::relay::local) fn prove(
        &self,
        index: &CodexHomeIndex,
        thread: &str,
    ) -> HomeProof {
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
            [(key, config)] => prove_one_found(index, thread, hint, key, config),
            [] => prove_none_found(hint, &unreadable),
        }
    }

    /// Those of `targets` whose catalog row is archived, each read in its
    /// own home. A thread with no recorded home (after a restart, say) is
    /// archived only when exactly one counted home has its row archived
    /// and none holds it unarchived or cannot be read: archiving releases
    /// the agent, so an uncertain thread is never archived.
    pub(in crate::relay::local) fn archived<'t>(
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
        if !unhinted.is_empty() {
            self.archived_unhinted(index, &unhinted, &mut archived);
        }
        archived
    }

    fn archived_unhinted(
        &self,
        index: &CodexHomeIndex,
        unhinted: &[&Target],
        archived: &mut HashSet<String>,
    ) {
        let counted = self.counted();
        let mut homes_of: HashMap<String, Vec<HomeKey>> = HashMap::new();
        for (key, config) in &counted {
            // Every counted home must answer: a failed read could hide a
            // second archived copy, so no thread without a home is retired.
            let Some(found) = archived_ids_in_home(config, unhinted) else {
                return;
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
    }

    /// The configuration to read `thread` with in bulk reads (presence,
    /// archive, activity): the home it was last proven in while that home
    /// is still shared, else proven now.
    pub(in crate::relay::local) fn hinted(
        &self,
        index: &CodexHomeIndex,
        thread: &str,
    ) -> Option<CodexConfig> {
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
    pub(in crate::relay::local) fn group<'t>(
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

fn prove_one_found(
    index: &CodexHomeIndex,
    thread: &str,
    hint: Option<HomeKey>,
    key: &HomeKey,
    config: &CodexConfig,
) -> HomeProof {
    let target_home = match key {
        HomeKey::Home(path) => HomeKey::Home(path.clone()),
        HomeKey::Default => HomeKey::Default,
    };
    if hint_conflicts(&hint, &target_home) {
        return HomeProof::Refused(HOME_CHANGED.into());
    }
    // Another core's saved first binding, merged in by the
    // save, wins: refused, as within one process.
    if !index.record(thread, target_home.clone()) {
        return HomeProof::Refused(HOME_CHANGED.into());
    }
    match target_home {
        HomeKey::Home(path) => HomeProof::Home(path, config.clone()),
        HomeKey::Default => HomeProof::Default,
    }
}

fn hint_conflicts(hint: &Option<HomeKey>, found: &HomeKey) -> bool {
    match (hint, found) {
        (Some(HomeKey::Home(known)), HomeKey::Home(path)) => !same_home(known, path),
        (Some(HomeKey::Home(_)), HomeKey::Default) => true,
        _ => false,
    }
}

fn prove_none_found(hint: Option<HomeKey>, unreadable: &[HomeKey]) -> HomeProof {
    match hint {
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
    }
}

fn archived_ids_in_home(config: &CodexConfig, unhinted: &[&Target]) -> Option<HashSet<String>> {
    match catalog_missing(config)? {
        true => Some(HashSet::new()),
        false => codex::threads::archived_ids_checked(config, unhinted.iter().map(|t| t.id.as_str())),
    }
}
