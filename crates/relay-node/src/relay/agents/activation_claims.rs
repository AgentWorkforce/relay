//! Which build on this computer puts a session on the relay by itself.
//!
//! Several builds of one app (a desktop and its site profile builds) each
//! discover the same sessions. Without a claim each of them would put the
//! same chat on the relay under an agent of its own, and the workspace would
//! see one chat as several identities. The builds share a folder the account
//! names ([`AccountPlugin::auto_activation_claims_dir`]); the first build to
//! claim a session there is the only one that activates it automatically.
//!
//! A claim is a small file per session, written and read under one
//! exclusive lock on the folder. Its owner refreshes it while it keeps the
//! session on the relay (or still means to), so a build that stops running
//! loses its claims after [`STALE_AFTER_SECS`] and another build may take
//! the session over. A folder that cannot be used leaves activation as it
//! was without one: each build decides alone.
//!
//! [`AccountPlugin::auto_activation_claims_dir`]: crate::relay::daemon::AccountPlugin::auto_activation_claims_dir

use crate::relay::daemon::Core;
use crate::relay::store::Target;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

/// How long a claim its owner stopped refreshing still holds the session.
/// The same as the grace an automatic agent gets before it leaves.
pub(crate) const STALE_AFTER_SECS: i64 = 5 * 60;
/// How old an owner's own claim gets before a pass writes it again.
const REFRESH_AFTER_SECS: i64 = 60;
/// How old a claim gets before it is deleted outright: its session ended.
const PRUNE_AFTER_SECS: i64 = 24 * 60 * 60;
/// How often the folder is swept for claims past [`PRUNE_AFTER_SECS`].
const PRUNE_EVERY_SECS: i64 = 60 * 60;
const LOCK_FILE: &str = ".lock";
const PRUNED_FILE: &str = ".pruned";

/// Who holds a session's claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Claim {
    /// This build: it may put the session on the relay by itself.
    Ours,
    /// Another build, named by its data folder, which refreshed the claim
    /// within [`STALE_AFTER_SECS`].
    Theirs(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    owner: String,
    session: String,
    at: i64,
}

/// The claims folder shared by every build on this computer, seen from one
/// build (`owner`, its data folder).
#[derive(Clone, Debug)]
pub(crate) struct ActivationClaims {
    dir: PathBuf,
    owner: String,
}

impl ActivationClaims {
    pub(crate) fn new(dir: PathBuf, owner: &Path) -> Self {
        Self {
            dir,
            owner: owner.display().to_string(),
        }
    }

    fn path(&self, target: &Target) -> PathBuf {
        let digest = Sha256::digest(target.key().as_bytes());
        let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        self.dir.join(format!("{name}.json"))
    }

    /// Runs `f` while holding the folder's exclusive lock.
    fn locked<T>(&self, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        std::fs::create_dir_all(&self.dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(LOCK_FILE))?;
        lock.lock_exclusive()?;
        let result = f();
        let _ = FileExt::unlock(&lock);
        result
    }

    fn read(&self, target: &Target) -> Option<Record> {
        let bytes = std::fs::read(self.path(target)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Another build's live claim on `record`, if that is what it is.
    fn foreign(&self, record: Option<&Record>, now: i64) -> Option<String> {
        record
            .filter(|r| r.owner != self.owner && now - r.at < STALE_AFTER_SECS)
            .map(|r| r.owner.clone())
    }

    /// Claims each of `targets` for this build where no other build holds
    /// it, refreshing the claims this build already has, and answers who
    /// holds each one.
    pub(crate) fn claim<'a>(
        &self,
        targets: impl IntoIterator<Item = &'a Target>,
        now: i64,
    ) -> io::Result<HashMap<Target, Claim>> {
        self.locked(|| {
            self.prune_if_due(now);
            let mut held = HashMap::new();
            for target in targets {
                let record = self.read(target);
                if let Some(owner) = self.foreign(record.as_ref(), now) {
                    held.insert(target.clone(), Claim::Theirs(owner));
                    continue;
                }
                let fresh = record
                    .as_ref()
                    .is_some_and(|r| r.owner == self.owner && now - r.at < REFRESH_AFTER_SECS);
                if !fresh {
                    let record = Record {
                        owner: self.owner.clone(),
                        session: target.key(),
                        at: now,
                    };
                    std::fs::write(self.path(target), serde_json::to_vec(&record)?)?;
                }
                held.insert(target.clone(), Claim::Ours);
            }
            Ok(held)
        })
    }

    /// The other build that holds `target`'s claim, without claiming it.
    pub(crate) fn holder(&self, target: &Target, now: i64) -> io::Result<Option<String>> {
        self.locked(|| Ok(self.foreign(self.read(target).as_ref(), now)))
    }

    /// Deletes claims nobody refreshed for [`PRUNE_AFTER_SECS`], at most
    /// once per [`PRUNE_EVERY_SECS`] across every build.
    fn prune_if_due(&self, now: i64) {
        let marker = self.dir.join(PRUNED_FILE);
        let last = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok());
        if last.is_some_and(|last| now - last < PRUNE_EVERY_SECS) {
            return;
        }
        let _ = std::fs::write(&marker, now.to_string());
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let expired = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
                .is_none_or(|record| now - record.at >= PRUNE_AFTER_SECS);
            if expired {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Core {
    /// The claims folder this build shares with the others on the computer,
    /// when its account names one.
    pub(crate) fn activation_claims(&self) -> Option<ActivationClaims> {
        let dir = self
            .plugins
            .account
            .as_ref()?
            .auto_activation_claims_dir(&self.config.home)?;
        Some(ActivationClaims::new(dir, &self.config.app_data_dir))
    }

    /// Claims the sessions this build keeps on the relay: its automatic
    /// agents still `eligible` and its other agents whose session is `live`.
    /// An automatic agent whose session another build holds is no longer
    /// eligible, so it leaves after the usual grace and that build's agent
    /// is the chat's only one; an agent the person added stays.
    pub(super) fn yield_held_sessions(
        &self,
        eligible: &mut HashSet<Target>,
        live: &HashSet<Target>,
    ) {
        let Some(claims) = self.activation_claims() else {
            return;
        };
        let (automatic, kept): (HashSet<Target>, Vec<Target>) = self.store.read(|store| {
            let active = store
                .registrations
                .iter()
                .filter(|r| r.archived_at.is_none() && r.spawn.is_none());
            let automatic = active
                .clone()
                .filter(|r| r.auto_activated == Some(true) && eligible.contains(&r.target))
                .map(|r| r.target.clone())
                .collect::<HashSet<_>>();
            let manual = active
                .filter(|r| r.auto_activated != Some(true) && live.contains(&r.target))
                .map(|r| r.target.clone());
            let kept = automatic.iter().cloned().chain(manual).collect();
            (automatic, kept)
        });
        if kept.is_empty() {
            return;
        }
        let Ok(held) = claims.claim(&kept, now()) else {
            return;
        };
        for (target, claim) in held {
            if matches!(claim, Claim::Theirs(_)) && automatic.contains(&target) {
                eligible.remove(&target);
            }
        }
    }

    /// Keeps in `found` only the sessions this build may put on the relay
    /// itself: those it has no agent for are claimed first, and one another
    /// build holds is left to that build.
    pub(super) fn claim_new_sessions<T>(&self, found: &mut HashMap<Target, T>) {
        let Some(claims) = self.activation_claims() else {
            return;
        };
        let new: Vec<Target> = self.store.read(|store| {
            found
                .keys()
                .filter(|target| store.registration_for(target).is_none())
                .cloned()
                .collect()
        });
        if new.is_empty() {
            return;
        }
        let Ok(held) = claims.claim(&new, now()) else {
            return;
        };
        found.retain(|target, _| !matches!(held.get(target), Some(Claim::Theirs(_))));
    }

    /// Whether another build on this computer puts `target` on the relay by
    /// itself. With `claim`, this build claims it when nobody holds it, as
    /// the SessionStart hook's status read does, so only one build's hook
    /// tells the chat it joins.
    pub(crate) fn activated_elsewhere(&self, target: &Target, claim: bool) -> bool {
        let Some(claims) = self.activation_claims() else {
            return false;
        };
        if claim {
            claims
                .claim([target], now())
                .is_ok_and(|held| matches!(held.get(target), Some(Claim::Theirs(_))))
        } else {
            claims
                .holder(target, now())
                .is_ok_and(|holder| holder.is_some())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::SessionKind;

    fn builds(dir: &Path) -> (ActivationClaims, ActivationClaims) {
        (
            ActivationClaims::new(dir.to_path_buf(), Path::new("/data/com.agentrelay.desktop")),
            ActivationClaims::new(
                dir.to_path_buf(),
                Path::new("/data/com.agentrelay.desktop.skip"),
            ),
        )
    }

    #[test]
    fn the_first_build_to_claim_a_session_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let (main, skip) = builds(dir.path());
        let chat = Target::new(SessionKind::ClaudeTerminal, "11a9ad2a");
        let codex = Target::new(SessionKind::Codex, "019a");

        assert_eq!(main.claim([&chat], 1_000).unwrap()[&chat], Claim::Ours);
        let held = skip.claim([&chat, &codex], 1_010).unwrap();
        assert_eq!(
            held[&chat],
            Claim::Theirs("/data/com.agentrelay.desktop".into())
        );
        // A session nobody held is the asking build's.
        assert_eq!(held[&codex], Claim::Ours);
        assert_eq!(
            main.claim([&codex], 1_020).unwrap()[&codex],
            Claim::Theirs("/data/com.agentrelay.desktop.skip".into())
        );
        // Claiming again is idempotent for the owner.
        assert_eq!(main.claim([&chat], 1_030).unwrap()[&chat], Claim::Ours);
        assert_eq!(
            skip.holder(&chat, 1_030).unwrap().as_deref(),
            Some("/data/com.agentrelay.desktop")
        );
        assert_eq!(main.holder(&chat, 1_030).unwrap(), None);
    }

    #[test]
    fn a_claim_its_owner_stops_refreshing_passes_to_another_build() {
        let dir = tempfile::tempdir().unwrap();
        let (main, skip) = builds(dir.path());
        let chat = Target::new(SessionKind::ClaudeTerminal, "11a9ad2a");
        main.claim([&chat], 1_000).unwrap();
        // Refreshed every pass, the claim holds as long as the owner runs.
        let mut now = 1_000;
        for _ in 0..20 {
            now += 30;
            assert_eq!(main.claim([&chat], now).unwrap()[&chat], Claim::Ours);
            assert!(matches!(
                skip.claim([&chat], now).unwrap()[&chat],
                Claim::Theirs(_)
            ));
        }
        // The owner stopped: after the stale window the other build takes
        // it, and the old owner yields when it comes back.
        let later = now + STALE_AFTER_SECS;
        assert_eq!(skip.claim([&chat], later).unwrap()[&chat], Claim::Ours);
        assert!(matches!(
            main.claim([&chat], later + 1).unwrap()[&chat],
            Claim::Theirs(_)
        ));
    }

    #[test]
    fn an_unreadable_claim_is_free_and_old_claims_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let (main, skip) = builds(dir.path());
        let chat = Target::new(SessionKind::ClaudeTerminal, "a");
        let ended = Target::new(SessionKind::Codex, "b");
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(main.path(&chat), b"not json").unwrap();
        assert_eq!(skip.claim([&chat], 10).unwrap()[&chat], Claim::Ours);

        main.claim([&ended], 100).unwrap();
        assert!(main.path(&ended).exists());
        // A day later the next sweep deletes the ended session's claim and
        // keeps the one still refreshed.
        let day = 100 + PRUNE_AFTER_SECS;
        skip.claim([&chat], day - 10).unwrap();
        std::fs::remove_file(dir.path().join(PRUNED_FILE)).unwrap();
        skip.claim([&chat], day).unwrap();
        assert!(!main.path(&ended).exists());
        assert!(main.path(&chat).exists());
    }
}
