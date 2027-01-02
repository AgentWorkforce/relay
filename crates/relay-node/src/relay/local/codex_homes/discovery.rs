//! Discovery and presentation caching across shared Codex homes.

use super::proof::catalog_missing;
use super::*;

/// Presence can reuse a freshly collected runtime proof for standard hosts.
/// Admission and the catalog merge always revalidate it.
pub(in crate::relay::local) enum RuntimeCheck {
    Presence,
    Current,
}

/// The other shared homes' threads as last listed, each with its home,
/// kept while one of their catalogs cannot be read (`codex_sessions`).
#[derive(Default)]
pub(in crate::relay::local) struct OtherHomeThreads {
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
    pub(in crate::relay::local) fn renamed(&mut self, id: &str, title: &str) {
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
    pub(in crate::relay::local) fn codex_homes_sessions(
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
        let (revision, kept_ids) = self.kept_snapshot();
        let found = self.discover_other_homes(&homes);
        let ids = candidate_thread_ids(&default, &kept_ids, found.as_deref());
        let held = query_held_by_home(&homes, &ids);
        let held_elsewhere = threads_held_elsewhere(&held);
        let all_read = held.iter().all(|(_, held)| held.is_some());
        let others = match found {
            Some(found) if all_read => self.commit_found_other_homes(found, &held, revision),
            _ => self.retain_checked_other_homes(&homes, &held),
        };
        let default = default.map(|rows| self.listed_default(&homes, rows, &held_elsewhere))?;
        Some(
            default
                .into_iter()
                .chain(others.into_iter().map(|(_, row)| row))
                .collect(),
        )
    }

    fn kept_snapshot(&self) -> (u64, Vec<String>) {
        let kept = self
            .codex_other_threads
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let ids = kept.rows.iter().map(|(_, row)| row.target.id.clone());
        (kept.revision, ids.collect())
    }

    fn commit_found_other_homes(
        &self,
        found: Vec<(PathBuf, DiscoveredSession)>,
        held: &[(HomeKey, Option<HashSet<String>>)],
        revision: u64,
    ) -> Vec<(PathBuf, DiscoveredSession)> {
        let mut listed: Vec<(PathBuf, DiscoveredSession)> = found
            .into_iter()
            .filter(|(home, row)| {
                solely_held_in(&row.target.id, home, held)
                    && self.codex_home_index.bind_found(&row.target.id, home)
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

    fn retain_checked_other_homes(
        &self,
        homes: &HomeSet,
        held: &[(HomeKey, Option<HashSet<String>>)],
    ) -> Vec<(PathBuf, DiscoveredSession)> {
        // Positive evidence still counts: a thread a readable
        // catalog shows in another counted home is not kept.
        let mut kept = self.retained_other_homes(homes);
        kept.retain(|(home, row)| {
            !held.iter().any(|(key, held)| {
                !matches!(key, HomeKey::Home(k) if same_home(k, home))
                    && held.as_ref().is_some_and(|h| h.contains(&row.target.id))
            })
        });
        kept
    }

    /// The rows kept from the last pass, for presentation while Codex
    /// cannot be read: the default home's as `retained` gives them, and
    /// every other home's, none live; each still filtered by sharing and
    /// home as a pass would.
    pub(in crate::relay::local) fn retained_codex_sessions(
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
            self.merge_runtime_other_home(config, &mut rows);
            found.extend(rows.into_iter().map(|row| (home.clone(), row)));
        }
        Some(found)
    }

    fn merge_runtime_other_home(&self, config: &CodexConfig, rows: &mut Vec<DiscoveredSession>) {
        for (mut session, proof) in self.codex_runtime_sessions_in(config) {
            // Another home has no hook yet: its runtime-only chats are
            // live only while their runtime drains the queue.
            session.live = self.other_home_runtime(&proof, config, RuntimeCheck::Current);
            if let Some(row) = rows.iter_mut().find(|row| row.target == session.target) {
                row.live |= session.live;
            } else {
                rows.push(session);
            }
        }
    }

    /// The shared homes whose runtime-held chats may be listed: the default
    /// while shared, and every other shared home.
    pub(in crate::relay::local) fn listed_codex_configs(&self) -> Vec<CodexConfig> {
        HomeSet::read(&self.config)
            .counted()
            .into_iter()
            .map(|(_, config)| config.clone())
            .collect()
    }

    fn other_home_runtime(
        &self,
        proof: &crate::relay::process::CodexRuntimeProof,
        config: &CodexConfig,
        check: RuntimeCheck,
    ) -> bool {
        let table = &*self.table;
        let uid = self.config.uid;
        if codex::processes::drains_queue(table, uid, proof.process_id()) {
            return matches!(check, RuntimeCheck::Presence)
                || proof.current(table, uid, &config.home);
        }
        // The task may have released the writer during the profile scan.
        codex::processes::openidea_runtime_writer(table, uid, proof, config)
            && proof.current(table, uid, &config.home)
    }

    /// The configuration of the shared home a runtime proof holds its chat
    /// in, when that is the one home the chat is proven in now: the
    /// default home's only while it is shared.
    pub(in crate::relay::local) fn runtime_home(
        &self,
        proof: &crate::relay::process::CodexRuntimeProof,
        check: RuntimeCheck,
    ) -> Option<CodexConfig> {
        let homes = HomeSet::read(&self.config);
        match homes.prove(&self.codex_home_index, proof.thread()) {
            HomeProof::Default if homes.default_shared => {
                let config = &self.config.codex;
                let valid = match check {
                    RuntimeCheck::Presence => proof.in_home(&config.home),
                    RuntimeCheck::Current => {
                        proof.current(&*self.table, self.config.uid, &config.home)
                    }
                };
                valid.then(|| config.clone())
            }
            HomeProof::Home(_, config)
                if proof.in_home(&config.home)
                    && self.other_home_runtime(proof, &config, check) =>
            {
                Some(config)
            }
            _ => None,
        }
    }

    /// Whether a Codex candidate without a runtime proof may be admitted
    /// now: proven in the default home while it is shared (whose liveness
    /// is checked as before), or in one other shared home while a trusted
    /// Codex of this user that drains the queue still holds its writer
    /// lock there (`codex::processes::queue_drained_in_profile`).
    pub(in crate::relay::local) fn codex_candidate_current(&self, thread: &str) -> bool {
        let homes = HomeSet::read(&self.config);
        match homes.prove(&self.codex_home_index, thread) {
            HomeProof::Default => homes.default_shared,
            HomeProof::Home(_, config) => codex::processes::queue_drained_in_profile(
                &*self.table,
                self.config.uid,
                &config.home,
                &config.sqlite_home,
            )
            .iter()
            .any(|held| held.eq_ignore_ascii_case(thread)),
            HomeProof::Unavailable(_) | HomeProof::Refused(_) => false,
        }
    }

    /// Whether `target` is a Codex thread of a home not shared at the last
    /// discovery pass. Cached only: no file is read.
    pub(in crate::relay::local) fn codex_unshared(&self, target: &Target) -> bool {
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
    pub(in crate::relay::local) fn without_unshared_codex(
        &self,
        mut sessions: Vec<DiscoveredSession>,
    ) -> Vec<DiscoveredSession> {
        sessions.retain(|row| !self.codex_unshared(&row.target));
        sessions
    }
}

fn candidate_thread_ids<'a>(
    default: &'a Option<Vec<DiscoveredSession>>,
    kept_ids: &'a [String],
    found: Option<&'a [(PathBuf, DiscoveredSession)]>,
) -> Vec<&'a str> {
    // The kept rows are asked about too: a readable catalog's copy
    // still drops one when this pass cannot list the other homes.
    let mut ids: Vec<&str> = default
        .iter()
        .flatten()
        .map(|row| row.target.id.as_str())
        .chain(kept_ids.iter().map(String::as_str))
        .collect();
    if let Some(found) = found {
        ids.extend(found.iter().map(|(_, row)| row.target.id.as_str()));
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn query_held_by_home(homes: &HomeSet, ids: &[&str]) -> Vec<(HomeKey, Option<HashSet<String>>)> {
    // Who holds each thread unarchived, per counted home: `None` for a
    // catalog that cannot be read now.
    homes
        .counted()
        .into_iter()
        .map(|(key, config)| {
            let held = match catalog_missing(config) {
                Some(true) => Some(HashSet::new()),
                Some(false) => codex::threads::unarchived_ids_checked(config, ids.iter().copied()),
                None => None,
            };
            (key, held)
        })
        .collect()
}

fn threads_held_elsewhere(held: &[(HomeKey, Option<HashSet<String>>)]) -> HashSet<String> {
    held.iter()
        .filter(|(key, _)| *key != HomeKey::Default)
        .filter_map(|(_, held)| held.as_ref())
        .flatten()
        .cloned()
        .collect()
}

fn solely_held_in(id: &str, home: &Path, held: &[(HomeKey, Option<HashSet<String>>)]) -> bool {
    let holders: Vec<&HomeKey> = held
        .iter()
        .filter(|(_, held)| held.as_ref().is_some_and(|h| h.contains(id)))
        .map(|(key, _)| key)
        .collect();
    matches!(holders.as_slice(), [HomeKey::Home(only)] if same_home(only, home))
}
