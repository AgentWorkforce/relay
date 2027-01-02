//! Which login a spawned agent runs under (`SpawnRequest::account`).
//!
//! One login lives in one config folder: Claude Code's `CLAUDE_CONFIG_DIR`
//! (`~/.claude`, `~/.claude-<name>`, …) and Codex's `CODEX_HOME`
//! (`~/.codex`, `~/.codex-<name>`, …). The core already watches these
//! (`claude_dirs`, `codex_dirs`), and the person who owns this computer
//! decides which are shared. A spawn may name one of the shared folders;
//! anything else is refused before a place is taken or anything starts.
//!
//! - A spawn names a folder by its bare name directly under the user's
//!   home (`.claude-work`), as the listings publish it, resolved against
//!   this computer's own home; a caller that knows a folder's absolute
//!   path (a local one, usually) may give that instead. The node cannot
//!   tell where a spawn came from, so an absolute path from any caller is
//!   still held to the same watched and shared check.
//!   Anything else (a separator, `..`, a relative path) is refused
//!   (`wire::invoke`).
//! - It is matched by its real path against the folders the harness
//!   watches, so a link or a `..` cannot name a folder that is not listed.
//! - The listings publish only those bare names, never a path with the
//!   user's home in it; a watched folder elsewhere is not listed.
//! - A watched folder that is not shared is refused, as is one the core
//!   does not watch at all: a spawn caller never chooses an arbitrary folder.
//!
//! What the agent then runs with is the harness's own business: Claude's
//! adapter sets `CLAUDE_CONFIG_DIR` and drops the variables that would sign
//! it in some other way; Codex's starts its app-server in that `CODEX_HOME`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

/// A spawn names a login this computer does not offer.
pub const REFUSED: &str = "spawn_account_refused";

/// A spawn's `account` is neither a bare folder name nor an absolute path.
pub const INVALID: &str = "spawn_invalid_input: account must be a login folder's name under the home folder, such as .claude-work, or an absolute folder path";

/// One login a harness can run under here: a config folder the core
/// watches, as `claude_dirs`/`codex_dirs` list it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnAccount {
    /// The folder, absolute, as the core watches it; in a listing
    /// ([`usable`]), its bare name under the user's home.
    pub path: PathBuf,
    /// What a picker shows: the folder's own name (`.claude-work`).
    pub label: String,
    /// The harness's default login: a spawn without `account` runs here.
    pub default: bool,
    /// The person shares it. Only shared folders are offered or accepted.
    pub shared: bool,
}

impl SpawnAccount {
    /// `path`, labelled by its own folder name.
    pub fn new(path: PathBuf, default: bool, shared: bool) -> SpawnAccount {
        let label = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        SpawnAccount {
            path,
            label,
            default,
            shared,
        }
    }

    /// How a spawn capability lists it (`metadata.configured.accounts`),
    /// from [`usable`]: its bare name as both `path` and `label`.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path.to_string_lossy(),
            "label": self.label,
            "default": self.default,
        })
    }
}

/// Whether `name` is a bare folder name a spawn may give for a login folder
/// directly under the user's home: one path component, not `.` or `..`, no
/// separator of any platform, no drive (`:`), no NUL.
pub fn bare_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
}

/// What a spawn may name in `account`: a bare folder name, or an absolute
/// path. Nothing else.
pub fn valid_request(account: &str) -> bool {
    bare_name(account) || (!account.contains('\0') && Path::new(account).is_absolute())
}

/// The folders a spawn may name, of all a harness watches, as they are
/// published: the shared ones that exist directly under `home`, each by its
/// bare name (`.claude-work`) as `path` and `label`, so no listing carries
/// the user's home folder. A default folder is watched before it exists,
/// but holds no login until it does, and [`resolve`] would refuse it. A
/// watched folder elsewhere is not listed (a caller may still name it by
/// its absolute path).
pub fn usable(accounts: Vec<SpawnAccount>, home: Option<&Path>) -> Vec<SpawnAccount> {
    let Some(home) = home else {
        return Vec::new();
    };
    let real_home = std::fs::canonicalize(home).ok();
    accounts
        .into_iter()
        .filter(|account| account.shared && account.path.is_dir())
        .filter_map(|account| {
            let name = account.path.file_name()?.to_str()?.to_string();
            let parent = account.path.parent()?;
            let under = parent == home
                || real_home.is_some() && std::fs::canonicalize(parent).ok() == real_home;
            (under && bare_name(&name)).then(|| SpawnAccount {
                path: PathBuf::from(&name),
                label: name,
                default: account.default,
                shared: true,
            })
        })
        .collect()
}

/// The logins `harness` offers on `spawner`, as published ([`usable`]):
/// every shared one while its default login can host an agent
/// (`Spawner::is_available`, which asks no other harness); otherwise only
/// the shared ones it can still start an agent under
/// (`Spawner::available_in`), so no login is listed that a spawn would
/// then be refused for. Blocking: it reads the folders.
pub fn offered(
    spawner: &dyn super::launch::Spawner,
    harness: crate::relay::harness::HarnessId,
    home: Option<&Path>,
) -> Vec<SpawnAccount> {
    let accounts = spawner.accounts(harness).unwrap_or_default();
    let hosting = if spawner.is_available(harness) {
        accounts
    } else {
        accounts
            .into_iter()
            .filter(|account| account.shared && spawner.available_in(harness, &account.path))
            .collect()
    };
    usable(hosting, home)
}

/// A network path (`\\server\share`, `\\?\UNC\…`) or device path: never
/// touched for a spawn caller, since looking one up can reach out to
/// another computer. No watched login folder is one.
fn remote(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(
            prefix.kind(),
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..)
        )
    )
}

/// The watched folder `requested` names, when the spawn may use it.
/// `accounts` is everything `harness` watches, shared or not; `None` when
/// the harness has no logins to choose between. The answer is the folder as
/// the core watches it (not the caller's spelling), so the agent's
/// environment names a path the person listed.
/// A bare name (`.claude-work`) is the folder of that name directly under
/// `home`, this computer's own home; an absolute path is itself.
pub fn resolve(
    harness: &str,
    accounts: Option<Vec<SpawnAccount>>,
    requested: &Path,
    home: Option<&Path>,
) -> Result<SpawnAccount, String> {
    let Some(accounts) = accounts else {
        return Err(format!(
            "{REFUSED}: {harness} has no login to choose on this computer"
        ));
    };
    let named;
    let requested = if requested.is_absolute() {
        requested
    } else if let (Some(home), Some(name)) = (home, requested.to_str().filter(|n| bare_name(n))) {
        named = home.join(name);
        named.as_path()
    } else {
        return Err(format!(
            "{REFUSED}: the account must be a login folder's name under the home folder, or an absolute folder path"
        ));
    };
    let unwatched = || {
        format!(
            "{REFUSED}: {} is not a {harness} login folder Agent Relay watches on this computer",
            requested.display()
        )
    };
    if remote(requested) {
        return Err(unwatched());
    }
    // A folder that does not exist has no login and no real path: refused,
    // never compared by its spelling alone.
    let real = std::fs::canonicalize(requested)
        .ok()
        .filter(|real| real.is_dir())
        .ok_or_else(unwatched)?;
    let found = accounts
        .into_iter()
        .find(|account| std::fs::canonicalize(&account.path).is_ok_and(|watched| watched == real));
    match found {
        None => Err(unwatched()),
        Some(account) if !account.shared => Err(format!(
            "{REFUSED}: {} is a {harness} login folder its owner has not shared with Agent Relay",
            requested.display()
        )),
        Some(account) => Ok(account),
    }
}

/// The longest a spawn without `account` waits for the host's
/// [`AccountChooser`]; past it, the spawn runs under the default login.
pub const CHOOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// Picks the login a spawn that names no `account` runs under, for a build
/// of the core whose host knows something the core does not (how much of
/// each login's plan is left, say). An unsupported internal seam, like the
/// other plugins (`daemon::Plugins::spawn_account_chooser`).
///
/// The core asks only for a Claude or Codex spawn without `account` and
/// without `fork_from` (a fork keeps its source's login), and only when the
/// harness offers more than one login ([`offered`]). The answer is one of
/// the offered labels; anything else, no answer, a panic or an answer later
/// than [`CHOOSE_TIMEOUT`] leaves the spawn on the default login, as
/// without a chooser. A chosen login is checked like a named one
/// ([`resolve`]); a refused choice also falls back to the default login
/// rather than failing the spawn. An explicit `account` always wins.
pub trait AccountChooser: Send + Sync + 'static {
    /// The label of the login to use, of `accounts` (each a bare folder
    /// name directly under the user's home, as [`offered`] lists them), or
    /// `None` for the default login. Must not block the async runtime.
    fn choose(
        &self,
        harness: crate::relay::harness::HarnessId,
        accounts: Vec<SpawnAccount>,
    ) -> futures_util::future::BoxFuture<'static, Option<String>>;
}

/// Which of `offered` the chooser's `answer` names: the offered entry with
/// that label, or `None` (the default login) for no answer or one that
/// names nothing offered.
pub fn chosen(offered: Vec<SpawnAccount>, answer: Option<String>) -> Option<SpawnAccount> {
    let answer = answer?;
    offered.into_iter().find(|account| account.label == answer)
}

/// How long a spawn waits for its account to be checked.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How many account checks may run at once, stalled ones included.
const LOOKUP_WORKERS: usize = 4;

/// Account checks off the async workers, bounded: a folder on a volume that
/// stalls must neither hold the node nor pile up blocked threads. At most
/// [`LOOKUP_WORKERS`] run at once, and a check of a folder already being
/// checked waits for that one to finish rather than start another; a
/// worker that stalls keeps its place until it returns. Each caller waits
/// at most its timeout, the wait for a place included.
pub struct Lookups {
    pool: Arc<tokio::sync::Semaphore>,
    in_flight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Lookups {
    pub fn new(workers: usize) -> Lookups {
        Lookups {
            pool: Arc::new(tokio::sync::Semaphore::new(workers)),
            in_flight: Mutex::new(HashMap::new()),
        }
    }

    /// The node's own.
    pub fn shared() -> &'static Lookups {
        static LOOKUPS: LazyLock<Lookups> = LazyLock::new(|| Lookups::new(LOOKUP_WORKERS));
        &LOOKUPS
    }

    /// Runs `check` for `key` on a blocking worker, within `timeout`.
    /// `Err(None)` when it timed out; `Err(Some)` when the worker failed.
    pub async fn run<T: Send + 'static>(
        &self,
        key: String,
        timeout: Duration,
        check: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Option<tokio::task::JoinError>> {
        let same = {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            // Only the map holds them: no check of that folder is running.
            in_flight.retain(|_, lock| Arc::strong_count(lock) > 1);
            in_flight.entry(key).or_default().clone()
        };
        let pool = self.pool.clone();
        let result = tokio::time::timeout(timeout, async move {
            let one = same.lock_owned().await;
            let Ok(place) = pool.acquire_owned().await else {
                return Err(None);
            };
            tokio::task::spawn_blocking(move || {
                // Held until the check returns, however long it stalls.
                let _held = (one, place);
                check()
            })
            .await
            .map_err(Some)
        })
        .await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folders() -> (tempfile::TempDir, Vec<SpawnAccount>) {
        let home = tempfile::tempdir().unwrap();
        for name in [
            ".claude",
            ".claude-work",
            ".claude-private",
            ".claude-elsewhere",
        ] {
            std::fs::create_dir_all(home.path().join(name)).unwrap();
        }
        let accounts = vec![
            SpawnAccount::new(home.path().join(".claude"), true, true),
            SpawnAccount::new(home.path().join(".claude-work"), false, true),
            SpawnAccount::new(home.path().join(".claude-private"), false, false),
        ];
        (home, accounts)
    }

    #[test]
    fn a_shared_watched_folder_resolves_to_the_folder_as_watched() {
        let (home, accounts) = folders();
        let requested = home.path().join(".claude-work");
        let account = resolve("Claude", Some(accounts.clone()), &requested, None).unwrap();
        assert_eq!(account.path, requested);
        assert_eq!(account.label, ".claude-work");
        assert!(!account.default);
        // Spelled another way, the same folder by its real path.
        let dotted = home.path().join(".claude").join("..").join(".claude-work");
        assert_eq!(
            resolve("Claude", Some(accounts), &dotted, None)
                .unwrap()
                .path,
            requested
        );
    }

    #[test]
    fn unwatched_unshared_missing_and_relative_folders_are_refused() {
        let (home, accounts) = folders();
        let refused = |path: &Path| {
            resolve("Claude", Some(accounts.clone()), path, Some(home.path())).unwrap_err()
        };
        let unwatched = refused(&home.path().join(".claude-elsewhere"));
        assert!(
            unwatched.starts_with("spawn_account_refused: "),
            "{unwatched}"
        );
        assert!(unwatched.contains("not a Claude login folder Agent Relay watches"));
        let unshared = refused(&home.path().join(".claude-private"));
        assert!(
            unshared.starts_with("spawn_account_refused: "),
            "{unshared}"
        );
        assert!(unshared.contains("has not shared"), "{unshared}");
        // A file where a watched folder should be holds no login.
        std::fs::write(home.path().join(".claude-file"), "").unwrap();
        let mut with_file = accounts.clone();
        with_file.push(SpawnAccount::new(
            home.path().join(".claude-file"),
            false,
            true,
        ));
        assert!(resolve(
            "Claude",
            Some(with_file),
            &home.path().join(".claude-file"),
            None
        )
        .unwrap_err()
        .contains("not a Claude login folder"));
        let missing = refused(&home.path().join(".claude-gone"));
        assert!(missing.contains("not a Claude login folder"), "{missing}");
        for relative in ["work/.claude-work", "..", ".", "../.claude-work", ""] {
            let refusal = refused(Path::new(relative));
            assert!(
                refusal.contains("name under the home folder"),
                "{relative}: {refusal}"
            );
        }
        // A harness with no logins to choose refuses any folder.
        let none = resolve("Grok", None, &home.path().join(".claude-work"), None).unwrap_err();
        assert!(
            none.starts_with("spawn_account_refused: Grok has no login"),
            "{none}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_an_unshared_folder_is_refused_and_a_link_to_a_shared_one_resolves() {
        let (home, accounts) = folders();
        let to_private = home.path().join("innocent");
        std::os::unix::fs::symlink(home.path().join(".claude-private"), &to_private).unwrap();
        assert!(resolve("Claude", Some(accounts.clone()), &to_private, None)
            .unwrap_err()
            .contains("has not shared"));
        let to_work = home.path().join("work-link");
        std::os::unix::fs::symlink(home.path().join(".claude-work"), &to_work).unwrap();
        assert_eq!(
            resolve("Claude", Some(accounts), &to_work, None)
                .unwrap()
                .path,
            home.path().join(".claude-work")
        );
    }

    #[test]
    fn only_shared_folders_that_exist_are_usable() {
        let (home, mut accounts) = folders();
        // A shared folder not made yet (a default before its first sign-in).
        accounts.push(SpawnAccount::new(
            home.path().join(".claude-new"),
            false,
            true,
        ));
        // A shared folder outside the home is never listed.
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(elsewhere.path().join(".claude-away")).unwrap();
        accounts.push(SpawnAccount::new(
            elsewhere.path().join(".claude-away"),
            false,
            true,
        ));
        let listed = usable(accounts.clone(), Some(home.path()));
        let labels: Vec<&str> = listed.iter().map(|a| a.label.as_str()).collect();
        assert_eq!(labels, [".claude", ".claude-work"]);
        // Published by bare name only: nothing of the home folder.
        for account in &listed {
            assert_eq!(account.path, Path::new(&account.label));
            let json = account.to_json().to_string();
            assert!(!json.contains(&*home.path().to_string_lossy()), "{json}");
        }
        assert_eq!(
            listed[0].to_json(),
            serde_json::json!({"path": ".claude", "label": ".claude", "default": true})
        );
        assert!(usable(accounts, None).is_empty());
    }

    #[test]
    fn a_bare_name_resolves_under_this_computers_home_only() {
        let (home, accounts) = folders();
        let account = resolve(
            "Claude",
            Some(accounts.clone()),
            Path::new(".claude-work"),
            Some(home.path()),
        )
        .unwrap();
        assert_eq!(account.path, home.path().join(".claude-work"));
        // Unshared or unwatched by name, as by path.
        let refused = |name: &str| {
            resolve(
                "Claude",
                Some(accounts.clone()),
                Path::new(name),
                Some(home.path()),
            )
            .unwrap_err()
        };
        assert!(refused(".claude-private").contains("has not shared"));
        assert!(refused(".claude-elsewhere").contains("not a Claude login folder"));
        // No home to resolve against: refused.
        assert!(
            resolve("Claude", Some(accounts), Path::new(".claude-work"), None)
                .unwrap_err()
                .starts_with("spawn_account_refused: ")
        );
    }

    #[test]
    fn a_choice_names_an_offered_login_or_leaves_the_default() {
        let offered = vec![
            SpawnAccount::new(PathBuf::from(".claude"), true, true),
            SpawnAccount::new(PathBuf::from(".claude-2"), false, true),
        ];
        assert_eq!(
            chosen(offered.clone(), Some(".claude-2".into())).map(|a| a.label),
            Some(".claude-2".to_string())
        );
        assert_eq!(chosen(offered.clone(), None), None);
        // Nothing offered by that name: never a folder the host made up.
        for answer in [".claude-9", "/home/me/.claude-2", "", "../.claude-2"] {
            assert_eq!(
                chosen(offered.clone(), Some(answer.into())),
                None,
                "{answer}"
            );
        }
    }

    #[test]
    fn only_a_bare_name_or_an_absolute_path_is_a_valid_request() {
        for ok in [".claude", ".codex-2", ".claude-work"] {
            assert!(bare_name(ok) && valid_request(ok), "{ok}");
        }
        let absolute = if cfg!(windows) {
            r"C:\Users\me\.claude"
        } else {
            "/Users/me/.claude"
        };
        assert!(valid_request(absolute) && !bare_name(absolute));
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            r"a\b",
            "../.claude",
            "./.claude",
            "C:.claude",
            "x\0y",
            "work/.claude",
        ] {
            assert!(!valid_request(bad), "{bad:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_lookup_holds_one_worker_and_a_second_for_its_folder_waits_on_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let lookups = Arc::new(Lookups::new(2));
        let started = Arc::new(AtomicUsize::new(0));
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let stall = {
            let started = started.clone();
            move || {
                started.fetch_add(1, Ordering::SeqCst);
                let _ = stalled.recv();
            }
        };
        let short = Duration::from_millis(200);
        assert!(matches!(
            lookups.run("a".into(), short, stall).await,
            Err(None)
        ));
        assert_eq!(started.load(Ordering::SeqCst), 1);
        // The same folder again: it waits on the stalled one, starting nothing.
        for _ in 0..3 {
            let started = started.clone();
            let again = lookups
                .run("a".into(), short, move || {
                    started.fetch_add(1, Ordering::SeqCst);
                })
                .await;
            assert!(matches!(again, Err(None)));
        }
        assert_eq!(started.load(Ordering::SeqCst), 1);
        // Another folder still has a place.
        assert_eq!(lookups.run("b".into(), short, || 7).await.unwrap(), 7);
        // Once the stalled check returns, its folder is checked again.
        release.send(()).unwrap();
        let started2 = started.clone();
        let after = lookups
            .run("a".into(), Duration::from_secs(5), move || {
                started2.fetch_add(1, Ordering::SeqCst)
            })
            .await;
        assert_eq!(after.unwrap(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_lookups_of_many_folders_hold_no_more_than_the_pool() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let lookups = Lookups::new(2);
        let started = Arc::new(AtomicUsize::new(0));
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let stalled = Arc::new(Mutex::new(stalled));
        let short = Duration::from_millis(200);
        for folder in 0..6 {
            let (started, stalled) = (started.clone(), stalled.clone());
            let _ = lookups
                .run(folder.to_string(), short, move || {
                    started.fetch_add(1, Ordering::SeqCst);
                    let _ = stalled.lock().unwrap().recv();
                })
                .await;
        }
        assert!(
            started.load(Ordering::SeqCst) <= 2,
            "{}",
            started.load(Ordering::SeqCst)
        );
        drop(release);
    }

    #[cfg(windows)]
    #[test]
    fn a_network_path_is_refused_without_being_looked_up() {
        let (_home, accounts) = folders();
        for path in [r"\\server\share\.claude", r"\\?\UNC\server\share\.claude"] {
            assert!(
                resolve("Claude", Some(accounts.clone()), Path::new(path), None)
                    .unwrap_err()
                    .starts_with("spawn_account_refused: ")
            );
        }
    }
}
