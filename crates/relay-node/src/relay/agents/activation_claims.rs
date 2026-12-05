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
use crate::relay::workspace::Workspace;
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
/// How long a claim waits for another build to let go of the folder.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(10);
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
/// build (`owner`, its data folder) signed in to one workspace (`scope`).
/// Claims are per workspace: builds signed in to different workspaces each
/// put the chat on their own.
#[derive(Clone, Debug)]
pub(crate) struct ActivationClaims {
    dir: PathBuf,
    owner: String,
    scope: String,
}

impl ActivationClaims {
    pub(crate) fn new(dir: PathBuf, owner: &Path, scope: impl Into<String>) -> Self {
        Self {
            dir,
            owner: owner.display().to_string(),
            scope: scope.into(),
        }
    }

    fn path(&self, target: &Target) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(self.scope.as_bytes());
        hasher.update(b"\n");
        hasher.update(target.key().as_bytes());
        let digest = hasher.finalize();
        let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        self.dir.join(format!("{name}.json"))
    }

    /// Runs `f` while holding the folder's exclusive lock. A lock another
    /// build holds for longer than [`LOCK_WAIT`] is an error, which the
    /// callers treat as no claims folder at all.
    fn locked<T>(&self, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        std::fs::create_dir_all(&self.dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(LOCK_FILE))?;
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        while let Err(error) = lock.try_lock_exclusive() {
            if std::time::Instant::now() >= deadline {
                return Err(error);
            }
            std::thread::sleep(LOCK_RETRY);
        }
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

    /// Lets `target` go when this build holds it, so another build may
    /// activate it at once.
    pub(crate) fn release(&self, target: &Target) -> io::Result<()> {
        self.locked(|| {
            if self.read(target).is_some_and(|r| r.owner == self.owner) {
                std::fs::remove_file(self.path(target))?;
            }
            Ok(())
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

/// The workspace a claim is for: its Relaycast origin and workspace id, or
/// a digest of its key when sign-in recorded no id. Never the key itself.
fn workspace_scope(workspace: &Workspace) -> String {
    let id = workspace.workspace_id.clone().unwrap_or_else(|| {
        let digest = Sha256::digest(workspace.key.expose().as_bytes());
        digest[..16].iter().map(|b| format!("{b:02x}")).collect()
    });
    format!("{}#{id}", workspace.base_url)
}

impl Core {
    /// The claims folder this build shares with the others on the computer,
    /// for its current workspace, when its account names one.
    pub(crate) fn activation_claims(&self) -> Option<ActivationClaims> {
        let dir = self
            .plugins
            .account
            .as_ref()?
            .auto_activation_claims_dir(&self.config.home)?;
        let workspace = self.workspace()?;
        Some(ActivationClaims::new(
            dir,
            &self.config.app_data_dir,
            workspace_scope(&workspace),
        ))
    }

    /// Runs `f` over the claims folder off the async threads. `None` when
    /// there is no folder or it could not be used: activation then goes on as
    /// if there were none.
    async fn with_claims<T: Send + 'static>(
        &self,
        f: impl FnOnce(&ActivationClaims) -> io::Result<T> + Send + 'static,
    ) -> Option<T> {
        let claims = self.activation_claims()?;
        tokio::task::spawn_blocking(move || f(&claims))
            .await
            .ok()?
            .ok()
    }

    /// Claims the sessions this build keeps on the relay in its current
    /// workspace: its automatic agents still `eligible` and its other agents
    /// whose session is `live`. An automatic agent whose session another
    /// build holds is no longer eligible, so it leaves after the usual grace
    /// and that build's agent is the chat's only one. An agent the person
    /// added stays, and so does one with a webhook or integration
    /// subscriptions, which leaving would delete rather than hand over.
    pub(super) async fn yield_held_sessions(
        &self,
        eligible: &mut HashSet<Target>,
        live: &HashSet<Target>,
    ) {
        let Some(base_url) = self.workspace().map(|workspace| workspace.base_url) else {
            return;
        };
        let (yielding, kept): (HashSet<Target>, Vec<Target>) = self.store.read(|store| {
            let active = store
                .registrations
                .iter()
                .filter(|r| r.archived_at.is_none() && r.spawn.is_none() && r.base_url == base_url);
            let automatic = |r: &&crate::relay::store::Registration| {
                r.auto_activated == Some(true) && eligible.contains(&r.target)
            };
            let yielding = active
                .clone()
                .filter(automatic)
                .filter(|r| {
                    r.webhook.is_none() && r.integrations.as_ref().is_none_or(Vec::is_empty)
                })
                .map(|r| r.target.clone())
                .collect::<HashSet<_>>();
            let kept = active
                .filter(|r| {
                    automatic(r) || (r.auto_activated != Some(true) && live.contains(&r.target))
                })
                .map(|r| r.target.clone())
                .collect();
            (yielding, kept)
        });
        if kept.is_empty() {
            return;
        }
        let now = now();
        let Some(held) = self
            .with_claims(move |claims| claims.claim(&kept, now))
            .await
        else {
            return;
        };
        for (target, claim) in held {
            if matches!(claim, Claim::Theirs(_)) && yielding.contains(&target) {
                eligible.remove(&target);
            }
        }
    }

    /// Claims `target` right before this build tries to put it on the relay:
    /// false when another build holds it. Without a usable folder, true.
    pub(super) async fn claim_for_activation(&self, target: &Target) -> bool {
        let target = target.clone();
        let now = now();
        self.with_claims(move |claims| claims.claim([&target], now))
            .await
            .is_none_or(|held| held.values().all(|claim| *claim == Claim::Ours))
    }

    /// Lets `target` go after an activation that did not happen (writes
    /// paused, or registration failed), so a build that can put it on the
    /// relay is not kept waiting.
    pub(super) async fn release_activation_claim(&self, target: &Target) {
        let target = target.clone();
        self.with_claims(move |claims| claims.release(&target))
            .await;
    }

    /// Whether another build on this computer puts `target` on the relay by
    /// itself. With `claim`, this build claims it when nobody holds it, as
    /// the SessionStart hook's status read does for a session this build
    /// admits, so only one build's hook tells the chat it joins.
    pub(crate) async fn activated_elsewhere(&self, target: &Target, claim: bool) -> bool {
        let target = target.clone();
        let now = now();
        self.with_claims(move |claims| {
            if claim {
                Ok(matches!(
                    claims.claim([&target], now)?.get(&target),
                    Some(Claim::Theirs(_))
                ))
            } else {
                Ok(claims.holder(&target, now)?.is_some())
            }
        })
        .await
        .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::SessionKind;

    const SCOPE: &str = "https://api.relaycast.dev#rw_one";

    fn builds(dir: &Path) -> (ActivationClaims, ActivationClaims) {
        (
            ActivationClaims::new(
                dir.to_path_buf(),
                Path::new("/data/com.agentrelay.desktop"),
                SCOPE,
            ),
            ActivationClaims::new(
                dir.to_path_buf(),
                Path::new("/data/com.agentrelay.desktop.skip"),
                SCOPE,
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

    #[test]
    fn a_released_claim_is_free_at_once_and_only_its_owner_releases_it() {
        let dir = tempfile::tempdir().unwrap();
        let (main, skip) = builds(dir.path());
        let chat = Target::new(SessionKind::ClaudeTerminal, "11a9ad2a");
        main.claim([&chat], 1_000).unwrap();
        skip.release(&chat).unwrap();
        assert!(matches!(
            skip.claim([&chat], 1_001).unwrap()[&chat],
            Claim::Theirs(_)
        ));
        main.release(&chat).unwrap();
        assert_eq!(skip.claim([&chat], 1_002).unwrap()[&chat], Claim::Ours);
    }

    // Builds signed in to different workspaces each keep the chat in their
    // own: a claim in one never stops another workspace's agent.
    #[test]
    fn claims_are_per_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let main = ActivationClaims::new(
            dir.path().to_path_buf(),
            Path::new("/data/com.agentrelay.desktop"),
            SCOPE,
        );
        let other = ActivationClaims::new(
            dir.path().to_path_buf(),
            Path::new("/data/com.agentrelay.desktop.skip"),
            "https://api.relaycast.dev#rw_two",
        );
        let chat = Target::new(SessionKind::ClaudeTerminal, "11a9ad2a");
        assert_eq!(main.claim([&chat], 1_000).unwrap()[&chat], Claim::Ours);
        assert_eq!(other.claim([&chat], 1_000).unwrap()[&chat], Claim::Ours);
    }

    // A build that holds the folder's lock too long makes the others give up
    // rather than wait: they then decide as if there were no folder.
    #[test]
    fn a_lock_held_too_long_is_an_error_not_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let (main, _) = builds(dir.path());
        let chat = Target::new(SessionKind::ClaudeTerminal, "a");
        main.claim([&chat], 1).unwrap();
        let held = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join(LOCK_FILE))
            .unwrap();
        held.lock_exclusive().unwrap();
        let started = std::time::Instant::now();
        assert!(main.claim([&chat], 2).is_err());
        assert!(started.elapsed() < LOCK_WAIT * 4);
        FileExt::unlock(&held).unwrap();
        assert!(main.claim([&chat], 3).is_ok());
    }
}
