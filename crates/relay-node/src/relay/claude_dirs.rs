//! Every Claude Code config folder (`CLAUDE_CONFIG_DIR`) this person's
//! sessions use, so a login kept apart from `~/.claude` (a tool or a company
//! setup that runs Claude Code with `CLAUDE_CONFIG_DIR=~/.seclaude`) has its
//! sessions found, its messages delivered and its transcripts uploaded.
//!
//! A folder is watched for one of these reasons (`Origin`):
//! - the desktop's own: its `CLAUDE_CONFIG_DIR`, else `~/.claude`;
//! - a sibling `.claude` or `.claude-<name>` folder beside it, as account
//!   switchers keep;
//! - named in `AGENT_RELAY_CLAUDE_CONFIG_DIRS` (colon-separated);
//! - added in Settings (`claude_config_dirs`);
//! - the `CLAUDE_CONFIG_DIR` of a Claude Code process seen running, kept
//!   after it exits so its transcripts are still uploaded.
//!
//! Each folder is shared unless the person turns it off in Settings
//! (`claude_config_dir`): an unshared folder's sessions are not listed, so
//! they are never put on the relay or messaged, and its transcripts are never
//! uploaded (the upload's consent check refuses a Claude session whose
//! transcript is in one). A team that uploads only `~/.seclaude` turns the
//! others off.
//!
//! Claude Code cloud sessions on claude.ai are listed and uploaded only once
//! the person turns them on (`claude_cloud_sessions`), and only while the
//! `~/.claude` folder is shared: reading them takes Claude Code's own login,
//! which on macOS means a Keychain prompt the setting explains.
//!
//! The added and seen folders, each folder's choice and the cloud-session
//! opt-in are kept in
//! `claude-config-dirs.json` in the relay home, which the core and the probe
//! both read. Each folder is listed once, by its real path.
//!
//! The provider-neutral machinery (the recorded file and its lock, change
//! detection, siblings, shared choices) is `config_dirs`; this module is
//! Claude Code's [`SPEC`] and what only Claude has.

use crate::relay::config_dirs::{self, ConfigDirs, Spec};
pub(crate) use crate::relay::config_dirs::{expand_tilde, file_stamp, lock_path, real};
pub use crate::relay::config_dirs::{parse_list, FolderChoice, Origin, WatchedDir};
use crate::relay::process::ProcessTable;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Extra Claude config folders, colon-separated.
pub const DIRS_ENV: &str = "AGENT_RELAY_CLAUDE_CONFIG_DIRS";
/// The `settings.get`/`settings.set` key: the watched folders (get) and the
/// folders added in Settings (set).
pub const SETTING: &str = "claude_config_dirs";
/// The `settings.set` key that changes one folder's choice, such as whether
/// it is shared: `{"path": …, "shared": …}`.
pub const CHOICE_SETTING: &str = "claude_config_dir";
/// The settings that are not true or false: the folder list and one
/// folder's choice. `settings.set` hands them to the extension unchecked.
pub fn is_folder_setting(key: &str) -> bool {
    key == SETTING || key == CHOICE_SETTING
}

/// The `settings.get`/`settings.set` key: whether Claude Code cloud sessions
/// on claude.ai are listed and uploaded. Off until the person turns it on.
pub const CLOUD_SETTING: &str = "claude_cloud_sessions";

/// The file of added and seen folders, in the relay home.
pub const FILE: &str = "claude-config-dirs.json";
/// How often running processes are looked at for a new folder.
const SCAN_INTERVAL: Duration = Duration::from_secs(30);

/// Claude Code's config folders: `.claude` and `.claude-<name>` siblings,
/// `AGENT_RELAY_CLAUDE_CONFIG_DIRS`, running sessions' `CLAUDE_CONFIG_DIR`.
pub static SPEC: Spec = Spec {
    env_var: DIRS_ENV,
    file: FILE,
    sibling_prefix: ".claude",
    process_env: "CLAUDE_CONFIG_DIR",
    markers: &[],
    noun: "Claude Code folder",
    plural: "Claude folders",
    choices: "Claude folder choices",
    running_shared: true,
};

/// What `claude-config-dirs.json` keeps.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    /// Added in Settings, in the order added.
    #[serde(default)]
    pub added: Vec<PathBuf>,
    /// Seen on a running Claude Code process.
    #[serde(default)]
    pub running: Vec<PathBuf>,
    /// The person's choices, by folder; a folder not here has the defaults.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folders: BTreeMap<PathBuf, FolderChoice>,
    /// The person turned Claude Code cloud sessions on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cloud_sessions: bool,
}

impl Recorded {
    /// The choices for `path`, matched by its real path too.
    pub fn choice(&self, path: &Path) -> FolderChoice {
        config_dirs::choice(&self.folders, path)
    }
}

impl config_dirs::Record for Recorded {
    fn added(&self) -> &Vec<PathBuf> {
        &self.added
    }
    fn added_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.added
    }
    fn running(&self) -> &Vec<PathBuf> {
        &self.running
    }
    fn running_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.running
    }
    fn folders(&self) -> &BTreeMap<PathBuf, FolderChoice> {
        &self.folders
    }
    fn folders_mut(&mut self) -> &mut BTreeMap<PathBuf, FolderChoice> {
        &mut self.folders
    }
}

/// Where the extra folders come from: the environment's list and the file
/// of added and seen folders. `None` everywhere is no extra folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeDirs {
    /// `AGENT_RELAY_CLAUDE_CONFIG_DIRS`, resolved.
    pub environment: Vec<PathBuf>,
    /// `claude-config-dirs.json`; `None` keeps nothing (tests).
    pub file: Option<PathBuf>,
    /// A Dev-only private settings root; normal discovery uses no restriction.
    pub private_root: Option<PathBuf>,
}

mod development;
mod process;
pub use process::running_config_dirs;
pub(crate) use process::{is_claude_code, is_claude_name, is_npm_native_claude};

impl ClaudeDirs {
    /// Reads `AGENT_RELAY_CLAUDE_CONFIG_DIRS`; the file is in `relay_home`.
    pub fn from_env(
        env: &dyn Fn(&str) -> Option<String>,
        home: &Path,
        relay_home: &Path,
    ) -> ClaudeDirs {
        let dirs = ConfigDirs::from_env(&SPEC, env, home, relay_home);
        ClaudeDirs {
            environment: dirs.environment,
            file: dirs.file,
            private_root: None,
        }
    }

    /// These folders as `config_dirs` reads and writes them. A Dev build's
    /// private file that fails its checks is neither read nor written.
    fn generic(&self) -> ConfigDirs {
        ConfigDirs {
            spec: &SPEC,
            environment: self.environment.clone(),
            file: self.file.clone(),
            refusal: (!self.valid_private_state()).then(|| {
                "Development Claude settings must use a private owned file without symbolic links."
                    .to_string()
            }),
        }
    }

    /// The added and seen folders; an absent or unreadable file is none.
    pub fn recorded(&self) -> Recorded {
        self.generic().recorded()
    }

    /// Whether `folder`, as a change to the added folders names it, is
    /// added already: saved in Settings, deleted since or also found
    /// another way included.
    pub fn is_added(&self, folder: &str, home: &Path) -> bool {
        self.generic().is_added::<Recorded>(folder, home)
    }

    /// Replaces the folders added in Settings. Each new one must be an
    /// existing folder, given by an absolute or `~` path.
    pub fn set_added(&self, folders: &[String], home: &Path) -> Result<(), String> {
        self.generic().set_added::<Recorded>(folders, home)
    }

    /// Shares a watched folder's sessions, or stops sharing them.
    pub fn set_shared(&self, folder: &str, shared: bool, default: &Path) -> Result<(), String> {
        self.generic()
            .set_shared::<Recorded>(folder, shared, default)
    }

    /// [`Self::set_added`] for an agent, which may only narrow the list:
    /// `narrow_only` refuses a folder the locked saved list lacks.
    pub fn set_added_as(
        &self,
        folders: &[String],
        home: &Path,
        narrow_only: Option<&str>,
    ) -> Result<(), String> {
        self.generic()
            .set_added_as::<Recorded>(folders, home, narrow_only)
    }

    /// [`Self::set_shared`] for an agent, which may only stop sharing:
    /// `narrow_only` refuses sharing a folder the locked choices leave
    /// unshared.
    pub fn set_shared_as(
        &self,
        folder: &str,
        shared: bool,
        default: &Path,
        narrow_only: Option<&str>,
    ) -> Result<(), String> {
        self.generic()
            .set_shared_as::<Recorded>(folder, shared, default, narrow_only)
    }

    /// The added folders and choices as saved (`ConfigDirs::saved_folders`).
    pub fn saved_folders(&self) -> (Vec<PathBuf>, BTreeMap<PathBuf, FolderChoice>) {
        self.generic().saved_folders::<Recorded>()
    }

    /// Puts back what [`Self::saved_folders`] returned, under the lock.
    pub fn restore_folders(
        &self,
        added: Vec<PathBuf>,
        folders: BTreeMap<PathBuf, FolderChoice>,
    ) -> Result<(), String> {
        self.generic().restore_folders::<Recorded>(added, folders)
    }

    /// Whether the person turned Claude Code cloud sessions on.
    pub fn cloud_sessions(&self) -> bool {
        self.recorded().cloud_sessions
    }

    /// Turns Claude Code cloud sessions on or off.
    pub fn set_cloud_sessions(&self, on: bool) -> Result<(), String> {
        self.update(|recorded| {
            let changed = recorded.cloud_sessions != on;
            recorded.cloud_sessions = on;
            changed
        })
    }

    /// Records the `CLAUDE_CONFIG_DIR` of each running Claude Code process
    /// of this user, at most once every `SCAN_INTERVAL` in this process.
    pub fn remember_running(&self, table: &dyn ProcessTable) -> bool {
        if self.private_root.is_some() {
            return false;
        }
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|at| at.elapsed() < SCAN_INTERVAL) {
                return false;
            }
            *last = Some(Instant::now());
        }
        self.record_running(&running_config_dirs(table))
    }

    /// Adds `seen` to the running folders, dropping those gone from disk.
    /// The file is rewritten only when that changes it; true when it was.
    pub fn record_running(&self, seen: &[PathBuf]) -> bool {
        if self.private_root.is_some() {
            return false;
        }
        self.generic().record_running::<Recorded>(seen)
    }

    /// Reads, changes and writes the file under an exclusive lock, so the
    /// core and the probe never overwrite each other's change (an unshared
    /// folder must never come back shared). `change` says whether it
    /// changed anything; nothing is written when it did not.
    fn update(&self, change: impl FnOnce(&mut Recorded) -> bool) -> Result<(), String> {
        self.generic().update(change)
    }

    /// Every watched folder, the default first, each once by real path.
    /// Only folders that exist are listed, except the default.
    pub fn watched(&self, default: &Path) -> Vec<WatchedDir> {
        self.watched_recorded(default, &self.recorded())
    }

    /// Uses a caller-validated consent snapshot for mutation-sensitive work.
    pub fn watched_recorded(&self, default: &Path, recorded: &Recorded) -> Vec<WatchedDir> {
        self.generic().watched_recorded(default, recorded)
    }

    /// Every shared watched folder but the default.
    pub fn extra_homes(&self, default: &Path) -> Vec<PathBuf> {
        self.watched(default)
            .into_iter()
            .skip(1)
            .filter(|dir| dir.shared)
            .map(|dir| dir.path)
            .collect()
    }

    /// Whether the default folder is shared.
    pub fn default_shared(&self, default: &Path) -> bool {
        self.recorded().choice(default).shared
    }

    /// Every watched folder that is not shared.
    pub fn unshared(&self, default: &Path) -> Vec<PathBuf> {
        self.watched(default)
            .into_iter()
            .filter(|dir| !dir.shared)
            .map(|dir| dir.path)
            .collect()
    }
}

/// The folders this process's environment watches that are not shared:
/// the default is `CLAUDE_CONFIG_DIR`, else `~/.claude`. Kept while the file
/// is unchanged (its size, modification time and inode), so a folder turned
/// off is refused by the next consent check.
pub fn unshared_folders() -> Vec<PathBuf> {
    type Stamp = Option<config_dirs::Stamp>;
    static CACHE: Mutex<Option<(Stamp, Vec<PathBuf>)>> = Mutex::new(None);
    let env = |key: &str| std::env::var(key).ok();
    let Ok(home) = crate::relay::paths::home() else {
        return Vec::new();
    };
    let relay_home = crate::relay::workspace::relay_home(&env, &home);
    let dirs = ClaudeDirs::from_env(&env, &home, &relay_home);
    let stamp: Stamp = dirs.file.as_deref().and_then(file_stamp);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((known, folders)) = cache.as_ref() {
        if *known == stamp {
            return folders.clone();
        }
    }
    let folders = dirs.unshared(&default_home(&env, &home));
    *cache = Some((stamp, folders.clone()));
    folders
}

/// The desktop's own Claude Code folder: `CLAUDE_CONFIG_DIR`, else
/// `~/.claude`.
pub fn default_home(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    env("CLAUDE_CONFIG_DIR")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|dir| expand_tilde(&dir, home))
        .unwrap_or_else(|| home.join(".claude"))
}

/// Whether `session_id` names a Claude Code cloud session on claude.ai
/// (`cse_…`, `session_…`); a local session's id is a UUID.
pub fn is_cloud_session(session_id: &str) -> bool {
    session_id.starts_with("cse_") || session_id.starts_with("session_")
}

/// Whether claude.ai cloud sessions may be listed and uploaded: the person
/// turned them on, and `~/.claude` is shared. They are read with Claude
/// Code's login in `~/.claude`, so they follow that folder's Shared switch,
/// and only while `~/.claude` is a watched folder whose switch Settings
/// shows: otherwise nobody could turn them off.
pub fn cloud_sessions_shared(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> bool {
    let login = real(&home.join(".claude"));
    let dirs = ClaudeDirs::from_env(env, home, &crate::relay::workspace::relay_home(env, home));
    dirs.cloud_sessions()
        && dirs
            .watched(&default_home(env, home))
            .into_iter()
            .any(|dir| dir.shared && real(&dir.path) == login)
}

/// Whether the person turned Claude Code cloud sessions on, for an explicit
/// home. Unlike [`cloud_sessions_shared`], this does not fold in the
/// `~/.claude` folder's Shared switch, so diagnostics can explain which
/// choice is blocking the source.
pub fn cloud_sessions_on(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> bool {
    ClaudeDirs::from_env(env, home, &crate::relay::workspace::relay_home(env, home))
        .cloud_sessions()
}

/// Whether the person turned Claude Code cloud sessions on, in this
/// process's environment, whatever the `~/.claude` folder's Shared switch.
pub fn cloud_sessions_on_here() -> bool {
    let env = |key: &str| std::env::var(key).ok();
    crate::relay::paths::home().is_ok_and(|home| cloud_sessions_on(&env, &home))
}

/// [`cloud_sessions_shared`] for this process's environment.
pub fn cloud_sessions_shared_here() -> bool {
    let env = |key: &str| std::env::var(key).ok();
    crate::relay::paths::home().is_ok_and(|home| cloud_sessions_shared(&env, &home))
}

/// Whether `transcript` is in one of `folders`, by path as written or real.
pub fn in_folders(transcript: &Path, folders: &[PathBuf]) -> bool {
    let real_transcript = real(transcript);
    folders.iter().any(|folder| {
        transcript.starts_with(folder)
            || real_transcript.starts_with(folder)
            || real_transcript.starts_with(real(folder))
    })
}

/// The `.claude` and `.claude-<name>` folders beside `default`, sorted.
pub fn siblings(default: &Path) -> Vec<PathBuf> {
    config_dirs::siblings(&SPEC, default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    fn dirs(root: &Path) -> ClaudeDirs {
        ClaudeDirs {
            private_root: None,
            environment: Vec::new(),
            file: Some(root.join("relay").join(FILE)),
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_environment_list_is_semicolon_separated_on_windows() {
        let home = Path::new(r"C:\Users\m");
        assert_eq!(
            parse_list(r" ~/.seclaude;;D:\claude;relative;~/.seclaude", home),
            vec![
                PathBuf::from(r"C:\Users\m").join(".seclaude"),
                PathBuf::from(r"D:\claude")
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_environment_list_is_colon_separated_with_tilde() {
        let home = Path::new("/Users/m");
        assert_eq!(
            parse_list(" ~/.seclaude::/opt/claude:relative:~/.seclaude", home),
            vec![
                PathBuf::from("/Users/m/.seclaude"),
                PathBuf::from("/opt/claude")
            ]
        );
        let env = |key: &str| (key == DIRS_ENV).then(|| "~/.seclaude".to_string());
        let dirs = ClaudeDirs::from_env(&env, home, Path::new("/Users/m/.agentworkforce/relay"));
        assert_eq!(dirs.environment, vec![PathBuf::from("/Users/m/.seclaude")]);
        assert_eq!(
            dirs.file,
            Some(PathBuf::from("/Users/m/.agentworkforce/relay").join(FILE))
        );
    }

    #[test]
    fn cloud_sessions_follow_the_watched_home_claude_folder() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let relay = home.join("relay");
        std::fs::create_dir_all(&relay).unwrap();
        let env_with = |config_dir: Option<PathBuf>| {
            let relay = relay.clone();
            move |key: &str| match key {
                "AGENT_RELAY_HOME" => Some(relay.display().to_string()),
                "CLAUDE_CONFIG_DIR" => config_dir.as_ref().map(|d| d.display().to_string()),
                _ => None,
            }
        };
        assert!(is_cloud_session("cse_01A") && is_cloud_session("session_01A"));
        assert!(!is_cloud_session("0b6f2d0e-8a51-4a5c-9c3e-5d1f0a2b3c4d"));
        // Off until the person turns them on.
        assert!(!cloud_sessions_shared(&env_with(None), home));
        let dirs = ClaudeDirs::from_env(&env_with(None), home, &relay);
        dirs.set_cloud_sessions(true).unwrap();
        // `~/.claude` is the watched default and shared.
        assert!(cloud_sessions_shared(&env_with(None), home));
        // Claude Code runs from another folder: `~/.claude` has no switch.
        let elsewhere = home.join("work").join(".seclaude");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert!(!cloud_sessions_shared(&env_with(Some(elsewhere)), home));
        // Turned off in Settings.
        let mut recorded = Recorded {
            cloud_sessions: true,
            ..Recorded::default()
        };
        recorded
            .folders
            .insert(home.join(".claude"), FolderChoice { shared: false });
        std::fs::write(relay.join(FILE), serde_json::to_vec(&recorded).unwrap()).unwrap();
        assert!(!cloud_sessions_shared(&env_with(None), home));
        // Turned back off.
        recorded.folders.clear();
        std::fs::write(relay.join(FILE), serde_json::to_vec(&recorded).unwrap()).unwrap();
        assert!(cloud_sessions_shared(&env_with(None), home));
        dirs.set_cloud_sessions(false).unwrap();
        assert!(!cloud_sessions_shared(&env_with(None), home));
    }

    #[test]
    #[cfg(unix)]
    fn watched_lists_each_folder_once_with_why() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".claude");
        let sibling = root.join(".claude-work");
        let seclaude = root.join(".seclaude");
        let added = root.join("added-claude");
        let running = root.join("running-claude");
        for dir in [&default, &sibling, &seclaude, &added, &running] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&seclaude, root.join("link-to-seclaude")).unwrap();
        let mut dirs = dirs(root);
        dirs.environment = vec![seclaude.clone(), root.join("missing")];
        dirs.set_added(
            &[
                added.display().to_string(),
                root.join("link-to-seclaude").display().to_string(),
            ],
            root,
        )
        .unwrap();
        dirs.record_running(&[running.clone(), default.clone()]);
        let watched = dirs.watched(&default);
        let dir = |path: &PathBuf, origin| WatchedDir {
            path: path.clone(),
            origin,
            shared: true,
        };
        assert_eq!(
            watched,
            vec![
                dir(&default, Origin::Default),
                dir(&sibling, Origin::Sibling),
                dir(&seclaude, Origin::Environment),
                dir(&added, Origin::Added),
                dir(&running, Origin::Running),
            ]
        );
        assert_eq!(
            dirs.extra_homes(&default),
            vec![
                sibling.clone(),
                seclaude.clone(),
                added.clone(),
                running.clone()
            ]
        );

        // Only ~/.seclaude is shared: every other folder stays out.
        for folder in [&default, &sibling, &added, &running] {
            dirs.set_shared(&folder.display().to_string(), false, &default)
                .unwrap();
        }
        assert!(!dirs.default_shared(&default));
        assert_eq!(dirs.extra_homes(&default), vec![seclaude.clone()]);
        let unshared = dirs.unshared(&default);
        assert_eq!(
            unshared,
            vec![
                default.clone(),
                sibling.clone(),
                added.clone(),
                running.clone()
            ]
        );
        assert!(in_folders(&default.join("projects/p/s.jsonl"), &unshared));
        assert!(!in_folders(&seclaude.join("projects/p/s.jsonl"), &unshared));
        // A link names the folder it links to.
        let link = root.join("link-to-seclaude").display().to_string();
        dirs.set_shared(&link, false, &default).unwrap();
        assert!(dirs.extra_homes(&default).is_empty());
        dirs.set_shared(&seclaude.display().to_string(), true, &default)
            .unwrap();
        assert_eq!(dirs.extra_homes(&default), vec![seclaude.clone()]);
        dirs.set_shared(&default.display().to_string(), true, &default)
            .unwrap();
        assert!(dirs.default_shared(&default));
        assert!(dirs
            .set_shared(&root.join("missing").display().to_string(), false, &default)
            .is_err());
        // Shared is the default and is not written down.
        assert!(!dirs.recorded().folders.contains_key(&default));
    }

    // Review on #426: the core and the probe both write the file; neither
    // may lose the other's change.
    #[test]
    fn concurrent_changes_are_all_kept() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let default = root.join(".claude");
        std::fs::create_dir(&default).unwrap();
        let folders: Vec<PathBuf> = (0..16).map(|i| root.join(format!("seen-{i}"))).collect();
        for folder in &folders {
            std::fs::create_dir(folder).unwrap();
        }
        let threads: Vec<_> = folders
            .iter()
            .cloned()
            .map(|folder| {
                let dirs = dirs(&root);
                std::thread::spawn(move || {
                    dirs.record_running(&[folder]);
                })
            })
            .chain(std::iter::once({
                let dirs = dirs(&root);
                let default = default.clone();
                std::thread::spawn(move || {
                    dirs.set_shared(&default.display().to_string(), false, &default)
                        .unwrap()
                })
            }))
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let recorded = dirs(&root).recorded();
        assert_eq!(recorded.running.len(), folders.len());
        assert!(!recorded.choice(&default).shared);
    }

    #[test]
    fn added_folders_must_exist_and_replace_the_last_list() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let one = root.join("one");
        std::fs::create_dir(&one).unwrap();
        let dirs = dirs(root);
        assert!(dirs.set_added(&["relative".into()], root).is_err());
        assert!(dirs
            .set_added(&[root.join("nope").display().to_string()], root)
            .is_err());
        dirs.set_added(&[one.display().to_string()], root).unwrap();
        assert_eq!(dirs.recorded().added, vec![one]);
        dirs.set_added(&[], root).unwrap();
        assert!(dirs.recorded().added.is_empty());
    }

    /// A folder saved as added stays added once deleted, by its `~` path
    /// too; one never added is not.
    #[test]
    fn an_added_folder_is_known_by_its_saved_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let one = root.join("one");
        std::fs::create_dir(&one).unwrap();
        let dirs = dirs(root);
        dirs.set_added(&[one.display().to_string()], root).unwrap();
        std::fs::remove_dir(&one).unwrap();
        assert!(dirs.is_added(&format!(" {} ", one.display()), root));
        assert!(dirs.is_added("~/one", root));
        assert!(!dirs.is_added(&root.join("two").display().to_string(), root));
    }

    #[test]
    fn remembering_running_folders_never_overwrites_malformed_choices() {
        let temp = tempfile::tempdir().unwrap();
        let dirs = dirs(temp.path());
        let seen = temp.path().join(".claude-work");
        std::fs::create_dir(&seen).unwrap();
        let file = dirs.file.as_ref().unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"{").unwrap();
        assert!(!dirs.record_running(&[seen]));
        assert_eq!(std::fs::read(file).unwrap(), b"{");
    }

    #[test]
    fn running_folders_are_kept_until_they_are_gone() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let seen = root.join(".seclaude");
        std::fs::create_dir(&seen).unwrap();
        let dirs = dirs(root);
        dirs.record_running(std::slice::from_ref(&seen));
        dirs.record_running(&[]);
        assert_eq!(dirs.recorded().running, vec![seen.clone()]);
        std::fs::remove_dir(&seen).unwrap();
        dirs.record_running(&[]);
        assert!(dirs.recorded().running.is_empty());
    }

    // Unix process fixtures: `/Users/…` folders are not absolute on Windows.
    #[cfg(unix)]
    #[test]
    fn running_claude_processes_name_their_config_folder() {
        let table = FakeProcesses::default();
        let uid = crate::relay::peer::current_uid();
        let process = |uid: u32| FakeProcess {
            parent: 1,
            uid,
            ..FakeProcess::default()
        };
        let mut claude = process(uid);
        claude.arguments = vec!["claude".into(), "--resume".into()];
        claude
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/Users/m/.seclaude".into());
        table.insert(10, claude);
        let mut node = process(uid);
        node.arguments = vec![
            "node".into(),
            "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js".into(),
        ];
        node.environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/Users/m/.other".into());
        table.insert(11, node);
        let mut shell = process(uid);
        shell.arguments = vec!["zsh".into()];
        shell
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/Users/m/.shell".into());
        table.insert(12, shell);
        let mut plain = process(uid);
        plain.arguments = vec!["/home/m/.local/bin/claude".into()];
        table.insert(13, plain);
        let mut theirs = process(uid + 1);
        theirs.arguments = vec!["claude".into()];
        theirs
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/Users/x/.claude".into());
        table.insert(14, theirs);
        let mut found = running_config_dirs(&table);
        found.sort();
        assert_eq!(
            found,
            vec![
                PathBuf::from("/Users/m/.other"),
                PathBuf::from("/Users/m/.seclaude")
            ]
        );
    }
}
