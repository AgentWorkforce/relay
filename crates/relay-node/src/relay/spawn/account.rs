//! Which login a spawned agent runs under (`SpawnRequest::account`).
//!
//! One login lives in one config folder: Claude Code's `CLAUDE_CONFIG_DIR`
//! (`~/.claude`, `~/.claude-<name>`, …) and Codex's `CODEX_HOME`
//! (`~/.codex`, `~/.codex-<name>`, …). The core already watches these
//! (`claude_dirs`, `codex_dirs`), and the person who owns this computer
//! decides which are shared. A spawn may name one of the shared folders;
//! anything else is refused before a place is taken or anything starts.
//!
//! - A folder must be absolute (`wire::invoke` refuses a relative one).
//! - It is matched by its real path against the folders the harness
//!   watches, so a link or a `..` cannot name a folder that is not listed.
//! - A watched folder that is not shared is refused, as is one the core
//!   does not watch at all: a spawn caller never chooses an arbitrary folder.
//!
//! What the agent then runs with is the harness's own business: Claude's
//! adapter sets `CLAUDE_CONFIG_DIR` and drops the variables that would sign
//! it in some other way; Codex's starts its app-server in that `CODEX_HOME`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A spawn names a login this computer does not offer.
pub const REFUSED: &str = "spawn_account_refused";

/// One login a harness can run under here: a config folder the core
/// watches, as `claude_dirs`/`codex_dirs` list it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnAccount {
    /// The folder, absolute, as the core watches it.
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

    /// How a spawn capability lists it (`metadata.configured.accounts`).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path.to_string_lossy(),
            "label": self.label,
            "default": self.default,
        })
    }
}

/// The folders a spawn may name, of all a harness watches: the shared ones
/// that exist. A default folder is watched before it exists, but holds no
/// login until it does, and [`resolve`] would refuse it.
pub fn usable(accounts: Vec<SpawnAccount>) -> Vec<SpawnAccount> {
    accounts
        .into_iter()
        .filter(|account| account.shared && account.path.is_dir())
        .collect()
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
pub fn resolve(
    harness: &str,
    accounts: Option<Vec<SpawnAccount>>,
    requested: &Path,
) -> Result<SpawnAccount, String> {
    let Some(accounts) = accounts else {
        return Err(format!(
            "{REFUSED}: {harness} has no login to choose on this computer"
        ));
    };
    if !requested.is_absolute() {
        return Err(format!(
            "{REFUSED}: the account must be an absolute folder path"
        ));
    }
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
    let real = std::fs::canonicalize(requested).map_err(|_| unwatched())?;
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
        let account = resolve("Claude", Some(accounts.clone()), &requested).unwrap();
        assert_eq!(account.path, requested);
        assert_eq!(account.label, ".claude-work");
        assert!(!account.default);
        // Spelled another way, the same folder by its real path.
        let dotted = home.path().join(".claude").join("..").join(".claude-work");
        assert_eq!(
            resolve("Claude", Some(accounts), &dotted).unwrap().path,
            requested
        );
    }

    #[test]
    fn unwatched_unshared_missing_and_relative_folders_are_refused() {
        let (home, accounts) = folders();
        let refused = |path: &Path| resolve("Claude", Some(accounts.clone()), path).unwrap_err();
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
        let missing = refused(&home.path().join(".claude-gone"));
        assert!(missing.contains("not a Claude login folder"), "{missing}");
        let relative = refused(Path::new(".claude-work"));
        assert!(relative.contains("absolute"), "{relative}");
        // A harness with no logins to choose refuses any folder.
        let none = resolve("Grok", None, &home.path().join(".claude-work")).unwrap_err();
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
        assert!(resolve("Claude", Some(accounts.clone()), &to_private)
            .unwrap_err()
            .contains("has not shared"));
        let to_work = home.path().join("work-link");
        std::os::unix::fs::symlink(home.path().join(".claude-work"), &to_work).unwrap();
        assert_eq!(
            resolve("Claude", Some(accounts), &to_work).unwrap().path,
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
        let labels: Vec<String> = usable(accounts).into_iter().map(|a| a.label).collect();
        assert_eq!(labels, [".claude", ".claude-work"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_network_path_is_refused_without_being_looked_up() {
        let (_home, accounts) = folders();
        for path in [r"\\server\share\.claude", r"\\?\UNC\server\share\.claude"] {
            assert!(resolve("Claude", Some(accounts.clone()), Path::new(path))
                .unwrap_err()
                .starts_with("spawn_account_refused: "));
        }
    }
}
