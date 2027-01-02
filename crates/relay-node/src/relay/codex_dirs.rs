//! Every Codex home (`CODEX_HOME`) this person signs in to, so someone with
//! several Codex subscriptions (`~/.codex`, `~/.codex-2`, `~/.codex-work`)
//! can have each home's sessions found as the default home's are
//! (`docs/design/codex-multiple-homes.md`).
//!
//! A home is watched for one of these reasons (`Origin`):
//! - the desktop's own: `CODEX_HOME`, else `~/.codex`
//!   (`codex::default_home`, as `CodexConfig::from_env` reads it);
//! - a sibling `.codex` or `.codex-<name>` folder beside it;
//! - named in `AGENT_RELAY_CODEX_HOMES` (colon-separated);
//! - added in Settings (`codex_homes`);
//! - the `CODEX_HOME` of a trusted `codex` process of this user seen
//!   running, kept after it exits. Fleet workers (a `CODEX_SQLITE_HOME`
//!   under `relay-agents/`) and any process with a separate
//!   `CODEX_SQLITE_HOME` are skipped.
//!
//! A sibling or running folder counts only when it holds `state_5.sqlite` or
//! `auth.json`, so `~/.codex-backup` is not a home. Each home is shared
//! unless the person turns it off in Settings (`codex_home`), except a home
//! known only from a running process: that is the process's own claim, so
//! it is listed in Settings but stays unshared until the person turns it
//! on. The added and seen homes and each home's choice are kept in
//! `codex-homes.json` in the relay home.
//!
//! Discovery, delivery and reading use the shared homes
//! (`local::codex_homes`): every shared home's threads are listed, and a
//! thread proven in another shared home is delivered to and read there.
//! Discovery records running homes ([`CodexHomes::remember_running`]). The
//! hook still uses the default home.

use crate::relay::codex::CodexConfig;
use crate::relay::config_dirs::{self, ConfigDirs, Recorded, Spec};
pub use crate::relay::config_dirs::{FolderChoice, Origin, WatchedDir};
use crate::relay::process::ProcessTable;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Extra Codex homes, colon-separated.
pub const HOMES_ENV: &str = "AGENT_RELAY_CODEX_HOMES";
/// The `settings.get`/`settings.set` key: the watched homes (get) and the
/// homes added in Settings (set).
pub const SETTING: &str = "codex_homes";
/// The `settings.set` key that changes one home's choice, such as whether
/// it is shared: `{"path": …, "shared": …}`.
pub const CHOICE_SETTING: &str = "codex_home";
/// The file of added and seen homes, in the relay home.
pub const FILE: &str = "codex-homes.json";
/// A sibling or running folder is a Codex home only with one of these.
pub const MARKERS: [&str; 2] = ["state_5.sqlite", "auth.json"];
/// How often running processes are looked at for a new home.
const SCAN_INTERVAL: Duration = Duration::from_secs(30);

/// The settings that are not true or false: the home list and one home's
/// choice. `settings.set` hands them to the extension unchecked.
pub fn is_home_setting(key: &str) -> bool {
    key == SETTING || key == CHOICE_SETTING
}

/// Codex homes: `.codex` and `.codex-<name>` siblings,
/// `AGENT_RELAY_CODEX_HOMES`, running processes' `CODEX_HOME`.
pub static SPEC: Spec = Spec {
    env_var: HOMES_ENV,
    file: FILE,
    sibling_prefix: ".codex",
    process_env: "CODEX_HOME",
    markers: &MARKERS,
    noun: "Codex home",
    plural: "Codex homes",
    choices: "Codex home choices",
    // A running process's `CODEX_HOME` only nominates a home.
    running_shared: false,
};

/// Where the extra homes come from: the environment's list and the file of
/// added and seen homes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexHomes {
    dirs: ConfigDirs,
}

impl Default for CodexHomes {
    /// No extra home and nothing kept (tests).
    fn default() -> CodexHomes {
        CodexHomes::at(None, Vec::new())
    }
}

impl CodexHomes {
    /// Reads `AGENT_RELAY_CODEX_HOMES`; the file is in `relay_home`.
    pub fn from_env(
        env: &dyn Fn(&str) -> Option<String>,
        home: &Path,
        relay_home: &Path,
    ) -> CodexHomes {
        CodexHomes {
            dirs: ConfigDirs::from_env(&SPEC, env, home, relay_home),
        }
    }

    /// Homes kept in `file` (`None` keeps nothing), with `environment` as
    /// the environment's list.
    pub fn at(file: Option<PathBuf>, environment: Vec<PathBuf>) -> CodexHomes {
        CodexHomes {
            dirs: ConfigDirs {
                spec: &SPEC,
                environment,
                file,
                refusal: None,
            },
        }
    }

    /// `codex-homes.json`, when kept.
    pub fn file(&self) -> Option<&Path> {
        self.dirs.file.as_deref()
    }

    /// `AGENT_RELAY_CODEX_HOMES`, resolved.
    pub fn environment(&self) -> &[PathBuf] {
        &self.dirs.environment
    }

    /// The added and seen homes; an absent or unreadable file is none.
    pub fn recorded(&self) -> Recorded {
        self.dirs.recorded()
    }

    /// Whether `folder`, as a change to the added homes names it, is added
    /// already, deleted since included.
    pub fn is_added(&self, folder: &str, home: &Path) -> bool {
        self.dirs.is_added::<Recorded>(folder, home)
    }

    /// Replaces the homes added in Settings. Each new one must be an
    /// existing folder, given by an absolute or `~` path.
    pub fn set_added(&self, folders: &[String], home: &Path) -> Result<(), String> {
        self.dirs.set_added::<Recorded>(folders, home)
    }

    /// Shares a watched home's sessions, or stops sharing them.
    pub fn set_shared(&self, folder: &str, shared: bool, default: &Path) -> Result<(), String> {
        self.dirs.set_shared::<Recorded>(folder, shared, default)
    }

    /// [`Self::set_added`] for an agent, which may only narrow the list:
    /// `narrow_only` refuses a home the locked saved list lacks.
    pub fn set_added_as(
        &self,
        folders: &[String],
        home: &Path,
        narrow_only: Option<&str>,
    ) -> Result<(), String> {
        self.dirs
            .set_added_as::<Recorded>(folders, home, narrow_only)
    }

    /// [`Self::set_shared`] for an agent, which may only stop sharing:
    /// `narrow_only` refuses sharing a home the locked choices leave
    /// unshared.
    pub fn set_shared_as(
        &self,
        folder: &str,
        shared: bool,
        default: &Path,
        narrow_only: Option<&str>,
    ) -> Result<(), String> {
        self.dirs
            .set_shared_as::<Recorded>(folder, shared, default, narrow_only)
    }

    /// The added homes and choices as saved, not as `watched` shows them.
    pub fn saved_folders(
        &self,
    ) -> (
        Vec<PathBuf>,
        std::collections::BTreeMap<PathBuf, FolderChoice>,
    ) {
        self.dirs.saved_folders::<Recorded>()
    }

    /// Undoes this thread's journaled writes, under the lock
    /// ([`ConfigDirs::restore_folders`]).
    pub fn restore_folders(&self) -> Result<(), String> {
        self.dirs.restore_folders::<Recorded>()
    }

    /// Records the `CODEX_HOME` of each trusted running Codex of this user
    /// ([`running_homes`]), at most once every `SCAN_INTERVAL` in this
    /// process for each recorded file; nothing is kept without a file. A
    /// home known only this way is written down as unshared in the same
    /// write ([`ConfigDirs::record_running_pinned`]). Open Settings are told when the
    /// list changed ([`CodexHomeSettings`]'s `attach`). True when it did.
    pub fn remember_running(&self, table: &dyn ProcessTable, default: &Path) -> bool {
        static LAST: Mutex<Vec<(PathBuf, Instant)>> = Mutex::new(Vec::new());
        let Some(file) = self.file() else {
            return false;
        };
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            last.retain(|(_, at)| at.elapsed() < SCAN_INTERVAL);
            if last.iter().any(|(known, _)| known == file) {
                return false;
            }
            last.push((file.to_path_buf(), Instant::now()));
        }
        let changed = self
            .dirs
            .record_running_pinned::<Recorded>(&running_homes(table), Some(default));
        if changed {
            settings_changed(file);
        }
        changed
    }

    /// Adds `seen` to the running homes, dropping those gone or no longer
    /// homes. Only folders with a marker are kept. True when the file was
    /// rewritten.
    pub fn record_running(&self, seen: &[PathBuf]) -> bool {
        self.dirs.record_running::<Recorded>(seen)
    }

    /// Every watched home, the default first, each once by real path. While
    /// the choices file cannot be read or decoded, no home but the default
    /// is shared: a lost Off must not read as the origin's On.
    pub fn watched(&self, default: &Path) -> Vec<WatchedDir> {
        match self.dirs.recorded_checked::<Recorded>() {
            Some(recorded) => self.dirs.watched_recorded(default, &recorded),
            None => {
                let mut watched = self.dirs.watched_recorded(default, &Recorded::default());
                for dir in &mut watched {
                    dir.shared &= dir.origin == Origin::Default;
                }
                watched
            }
        }
    }

    /// [`Self::watched`] from choices that were read: `None` while the
    /// saved choices cannot be read, so no home is taken as shared by
    /// default then (`ConfigDirs::recorded_checked`).
    pub fn watched_checked(&self, default: &Path) -> Option<Vec<WatchedDir>> {
        let recorded = self.dirs.recorded_checked::<Recorded>()?;
        Some(self.dirs.watched_recorded(default, &recorded))
    }

    /// Every shared watched home, the default first when shared.
    pub fn shared(&self, default: &Path) -> Vec<PathBuf> {
        self.watched(default)
            .into_iter()
            .filter(|dir| dir.shared)
            .map(|dir| dir.path)
            .collect()
    }

    /// The watched homes, shared or not, whose own `packages/` and
    /// `bin/codex` may hold a trusted `codex` (`process::linux`): every
    /// origin but [`Origin::Running`]. A home known only from a running
    /// process's `CODEX_HOME` is a hint that process gave, so it never
    /// makes the program that named it trusted.
    pub fn install_homes(&self, default: &Path) -> Vec<PathBuf> {
        self.watched(default)
            .into_iter()
            .filter(|dir| dir.origin != Origin::Running)
            .map(|dir| dir.path)
            .collect()
    }

    /// A `CodexConfig` for each shared home, with the home it is for: the
    /// default home's is `default` itself; another's keeps its SQLite state
    /// in the home, runs the same `codex` and names the home's own
    /// `ipc/ipc.sock`.
    pub fn shared_configs(&self, default: &CodexConfig) -> Vec<(PathBuf, CodexConfig)> {
        self.watched(&default.home)
            .into_iter()
            .filter(|dir| dir.shared)
            .map(|dir| (dir.path.clone(), home_config(&dir, default)))
            .collect()
    }

    /// The `CodexConfig` of `home` while it is a watched home other than
    /// the default, shared or not: for withdrawing the relay's own handoff
    /// from a home turned off, which reads and delivers nothing.
    pub fn watched_config(&self, home: &Path, default: &CodexConfig) -> Option<CodexConfig> {
        self.watched(&default.home)
            .into_iter()
            .find(|dir| {
                dir.origin != Origin::Default
                    && (dir.path == home || config_dirs::real(&dir.path) == config_dirs::real(home))
            })
            .map(|dir| home_config(&dir, default))
    }
}

/// A watched home's `CodexConfig`: the default home's is `default` itself;
/// another's keeps its SQLite state in the home, runs the same `codex` and
/// names the home's own `ipc/ipc.sock`.
fn home_config(dir: &WatchedDir, default: &CodexConfig) -> CodexConfig {
    if dir.origin == Origin::Default {
        return default.clone();
    }
    CodexConfig {
        home: dir.path.clone(),
        sqlite_home: dir.path.clone(),
        startup_executable: default.startup_executable.clone(),
        executable: default.executable.clone(),
        ipc_socket: dir.path.join("ipc/ipc.sock"),
    }
}

/// Who to tell that a recorded file changed on its own: each Settings
/// extension attached to the core, by the file it reads.
type Watchers = Vec<(PathBuf, crate::relay::settings_watch::SettingsChanged)>;
static WATCHERS: Mutex<Watchers> = Mutex::new(Vec::new());

/// Publishes a Settings invalidation to every extension reading `file`.
fn settings_changed(file: &Path) {
    let watchers: Vec<_> = WATCHERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(watched, _)| watched == file)
        .map(|(_, changed)| changed.clone())
        .collect();
    for changed in watchers {
        changed();
    }
}

/// [`CodexHomes::install_homes`] for this process's environment, read again
/// at most every few seconds: Linux asks it for each process it vets.
pub fn install_homes_here() -> Vec<PathBuf> {
    const FRESH: Duration = Duration::from_secs(5);
    static CACHE: Mutex<Option<(Instant, Vec<PathBuf>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, homes)) = cache.as_ref() {
        if at.elapsed() < FRESH {
            return homes.clone();
        }
    }
    let env = |key: &str| std::env::var(key).ok();
    let homes = crate::relay::paths::home()
        .map(|home| {
            let relay_home = crate::relay::workspace::relay_home(&env, &home);
            CodexHomes::from_env(&env, &home, &relay_home)
                .install_homes(&crate::relay::codex::default_home(&env, &home))
        })
        .unwrap_or_default();
    *cache = Some((Instant::now(), homes.clone()));
    homes
}

/// `CODEX_HOME` of each running Codex of this user whose executable is a
/// trusted `codex`. A fleet worker's (its `CODEX_SQLITE_HOME` under
/// `relay-agents/`) and one whose `CODEX_SQLITE_HOME` is not its
/// `CODEX_HOME` are skipped: their state is not in the home.
pub fn running_homes(table: &dyn ProcessTable) -> Vec<PathBuf> {
    config_dirs::running_dirs(table, SPEC.process_env, |table, pid| {
        table
            .executable(pid)
            .is_some_and(|exe| table.is_trusted_codex(&exe))
            && crate::relay::local::fleet_worker_home(table, pid).is_none()
            && !separate_sqlite_home(table, pid)
    })
}

/// Whether `pid` keeps Codex's SQLite state outside its `CODEX_HOME`.
fn separate_sqlite_home(table: &dyn ProcessTable, pid: i32) -> bool {
    let set = |key: &str| {
        table
            .environment_var(pid, key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    set("CODEX_SQLITE_HOME").is_some_and(|sqlite| {
        set(SPEC.process_env).is_none_or(|home| Path::new(&sqlite) != Path::new(&home))
    })
}

/// The `codex_homes` and `codex_home` settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexHomeSettings {
    pub homes: CodexHomes,
    /// The desktop's own Codex home, listed first.
    pub default: PathBuf,
    /// The person's home folder, which `~` names in an added home.
    pub home: PathBuf,
}

impl CodexHomeSettings {
    /// For this environment: the default home is `codex::default_home`'s,
    /// the file in the relay home.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> CodexHomeSettings {
        let relay_home = crate::relay::workspace::relay_home(env, home);
        CodexHomeSettings {
            homes: CodexHomes::from_env(env, home, &relay_home),
            default: crate::relay::codex::default_home(env, home),
            home: home.to_path_buf(),
        }
    }
}

/// The homes a `codex_homes` value lists, if it is a list of them.
fn home_list(value: &Value) -> Option<Vec<String>> {
    value.as_array().and_then(|homes| {
        homes
            .iter()
            .map(|home| home.as_str().map(str::to_string))
            .collect()
    })
}

impl crate::relay::agents::SettingsExtension for CodexHomeSettings {
    fn get(&self) -> Map<String, Value> {
        let mut settings = Map::new();
        settings.insert(
            SETTING.into(),
            serde_json::to_value(self.homes.watched(&self.default)).unwrap_or(Value::Null),
        );
        settings
    }

    fn refuse(&self, key: &str, value: &Value) -> Option<String> {
        // `shared` may be left out, which changes nothing
        // (`CodexHomeChange`); given, it is true or false.
        if key == CHOICE_SETTING
            && (value["path"].as_str().is_none()
                || value
                    .get("shared")
                    .is_some_and(|shared| !shared.is_boolean()))
        {
            return Some(format!(
                "{CHOICE_SETTING} must name a home's path, and whether it is shared if that changes."
            ));
        }
        if key == SETTING && home_list(value).is_none() {
            return Some(format!("{SETTING} must be a list of folders."));
        }
        None
    }

    fn set(&self, key: &str, value: &Value) -> Option<Result<(), String>> {
        if !is_home_setting(key) {
            return None;
        }
        if let Some(refused) = self.refuse(key, value) {
            return Some(Err(refused));
        }
        if key == CHOICE_SETTING {
            let (Some(path), Some(shared)) = (value["path"].as_str(), value["shared"].as_bool())
            else {
                // Only the path: nothing to change.
                return Some(Ok(()));
            };
            let refusal = crate::relay::settings_registry::agent_refusal(CHOICE_SETTING);
            return Some(
                self.homes
                    .set_shared_as(path, shared, &self.default, refusal.as_deref()),
            );
        }
        let Some(homes) = home_list(value) else {
            return Some(Err(format!("{SETTING} must be a list of folders.")));
        };
        let refusal = crate::relay::settings_registry::agent_refusal(SETTING);
        Some(
            self.homes
                .set_added_as(&homes, &self.home, refusal.as_deref()),
        )
    }

    fn write_only(&self) -> &'static [&'static str] {
        &[CHOICE_SETTING]
    }

    /// Discovery records running homes on its own: the apps are told.
    fn attach(&self, changed: crate::relay::settings_watch::SettingsChanged) {
        if let Some(file) = self.homes.file() {
            WATCHERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((file.to_path_buf(), changed));
        }
    }

    fn saved(&self) -> Map<String, Value> {
        config_dirs::saved_state(SETTING, CHOICE_SETTING, self.homes.saved_folders())
    }

    fn restore_saved(&self, _saved: &Map<String, Value>) -> Result<(), String> {
        self.homes.restore_folders()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::agents::SettingsExtension;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    fn homes(root: &Path) -> CodexHomes {
        CodexHomes::at(Some(root.join("relay").join(FILE)), Vec::new())
    }

    /// A Codex home with `marker` in it.
    fn home(path: &Path, marker: &str) -> PathBuf {
        std::fs::create_dir_all(path).unwrap();
        std::fs::write(path.join(marker), "").unwrap();
        path.to_path_buf()
    }

    #[test]
    fn siblings_count_only_with_codex_state_or_a_login() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".codex");
        std::fs::create_dir(&default).unwrap();
        let two = home(&root.join(".codex-2"), "auth.json");
        let work = home(&root.join(".codex-work"), "state_5.sqlite");
        std::fs::create_dir(root.join(".codex-backup")).unwrap();
        home(&root.join(".codexes"), "auth.json");
        home(&root.join(".claude-work"), "auth.json");
        let watched = homes(root).watched(&default);
        let dir = |path: &PathBuf, origin| WatchedDir {
            path: path.clone(),
            origin,
            shared: true,
        };
        // The default is listed with or without a marker.
        assert_eq!(
            watched,
            vec![
                dir(&default, Origin::Default),
                dir(&two, Origin::Sibling),
                dir(&work, Origin::Sibling),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_environment_list_names_homes_with_tilde() {
        let home = Path::new("/Users/m");
        let env = |key: &str| (key == HOMES_ENV).then(|| " ~/.codex-2:/opt/codex::rel".to_string());
        let homes = CodexHomes::from_env(&env, home, Path::new("/Users/m/.agentworkforce/relay"));
        assert_eq!(
            homes.environment(),
            [
                PathBuf::from("/Users/m/.codex-2"),
                PathBuf::from("/opt/codex")
            ]
        );
        assert_eq!(
            homes.file(),
            Some(Path::new("/Users/m/.agentworkforce/relay/codex-homes.json"))
        );
    }

    #[test]
    fn environment_and_added_homes_are_watched_without_a_marker() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".codex");
        let named = root.join("named");
        let added = root.join("added");
        for dir in [&default, &named, &added] {
            std::fs::create_dir(dir).unwrap();
        }
        let homes = CodexHomes::at(
            Some(root.join("relay").join(FILE)),
            vec![named.clone(), root.join("missing")],
        );
        homes
            .set_added(&[added.display().to_string()], root)
            .unwrap();
        let origins: Vec<(PathBuf, Origin)> = homes
            .watched(&default)
            .into_iter()
            .map(|dir| (dir.path, dir.origin))
            .collect();
        assert_eq!(
            origins,
            vec![
                (default.clone(), Origin::Default),
                (named, Origin::Environment),
                (added.clone(), Origin::Added),
            ]
        );
        assert!(homes.is_added(&added.display().to_string(), root));
        assert!(homes.set_added(&["relative".into()], root).is_err());
    }

    #[test]
    fn running_homes_are_remembered_only_with_a_marker_until_gone() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".codex");
        std::fs::create_dir(&default).unwrap();
        let signed_in = home(&root.join("work-codex"), "auth.json");
        let empty = root.join("empty-codex");
        std::fs::create_dir(&empty).unwrap();
        let homes = homes(root);
        assert!(homes.record_running(&[signed_in.clone(), empty]));
        assert_eq!(homes.recorded().running, vec![signed_in.clone()]);
        // Kept after the process exits.
        assert!(!homes.record_running(&[]));
        assert_eq!(
            homes.watched(&default).last().map(|d| (&d.path, d.origin)),
            Some((&signed_in, Origin::Running))
        );
        std::fs::remove_file(signed_in.join("auth.json")).unwrap();
        assert!(homes.record_running(&[]));
        assert!(homes.recorded().running.is_empty());
    }

    #[test]
    fn a_home_known_only_from_a_running_process_is_unshared_until_turned_on() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".codex");
        std::fs::create_dir(&default).unwrap();
        let running = home(&root.join("work-codex"), "auth.json");
        let homes = homes(root);
        homes.record_running(std::slice::from_ref(&running));
        let watched = |homes: &CodexHomes| {
            homes
                .watched(&default)
                .into_iter()
                .find(|dir| dir.path == running)
                .unwrap()
        };
        assert_eq!(watched(&homes).origin, Origin::Running);
        assert!(!watched(&homes).shared);
        assert_eq!(homes.shared(&default), vec![default.clone()]);
        // An agent may not turn it on; the person may.
        let path = running.display().to_string();
        assert_eq!(
            homes.set_shared_as(&path, true, &default, Some("people only")),
            Err("people only".into())
        );
        homes.set_shared(&path, true, &default).unwrap();
        assert!(watched(&homes).shared);
        assert!(homes.recorded().choice(&running).shared);
        assert_eq!(
            homes.shared(&default),
            vec![default.clone(), running.clone()]
        );
        // Turned off again, off is written down, so an older core that
        // reads a missing choice as shared keeps it off.
        homes.set_shared(&path, false, &default).unwrap();
        assert!(!watched(&homes).shared);
        assert!(!homes.recorded().choice(&running).shared);
        // Added in Settings too, the person's off still stands.
        homes.set_added(std::slice::from_ref(&path), root).unwrap();
        assert_eq!(watched(&homes).origin, Origin::Added);
        assert!(!watched(&homes).shared);
    }

    #[test]
    fn a_running_home_is_pinned_unshared_and_settings_are_told() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".codex");
        std::fs::create_dir(&default).unwrap();
        let sibling = home(&root.join(".codex-2"), "auth.json");
        let running = home(&root.join("work-codex"), "auth.json");
        let homes = homes(root);
        let told = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let settings = CodexHomeSettings {
            homes: homes.clone(),
            default: default.clone(),
            home: root.to_path_buf(),
        };
        let counter = told.clone();
        settings.attach(std::sync::Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let table = FakeProcesses::default();
        let codex = PathBuf::from("/opt/codex/bin/codex");
        table.trust(codex.clone());
        for (pid, home) in [(10, &running), (11, &sibling)] {
            table.insert(
                pid,
                FakeProcess {
                    parent: 1,
                    uid: crate::relay::peer::current_uid(),
                    executable: Some(codex.clone()),
                    environment: [("CODEX_HOME".to_string(), home.display().to_string())].into(),
                    ..FakeProcess::default()
                },
            );
        }
        assert!(homes.remember_running(&table, &default));
        assert_eq!(told.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Off is written down for the running-only home alone: the sibling,
        // seen running too, keeps its own default.
        let recorded = homes.recorded();
        assert!(!recorded.choice(&running).shared);
        assert!(!recorded.folders.contains_key(&sibling));
        assert_eq!(
            homes.shared(&default),
            vec![default.clone(), sibling.clone()]
        );
        // Throttled: no second look, and nobody told again.
        assert!(!homes.remember_running(&table, &default));
        assert_eq!(told.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The person's on is kept, never pinned back off.
        homes
            .set_shared(&running.display().to_string(), true, &default)
            .unwrap();
        assert!(!homes.dirs.record_running_pinned::<Recorded>(
            &[running.clone(), sibling.clone()],
            Some(&default)
        ));
        assert!(homes.shared(&default).contains(&running));
    }

    #[test]
    fn an_unreadable_choices_file_shares_no_home_but_the_default() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".codex");
        std::fs::create_dir(&default).unwrap();
        let sibling = home(&root.join(".codex-2"), "auth.json");
        let homes = homes(root);
        assert_eq!(
            homes.shared(&default),
            vec![default.clone(), sibling.clone()]
        );
        homes
            .set_shared(&sibling.display().to_string(), false, &default)
            .unwrap();
        // The Off cannot be read back: the sibling is not shared again.
        std::fs::write(homes.file().unwrap(), b"{ not json").unwrap();
        assert_eq!(homes.shared(&default), vec![default.clone()]);
        let watched = homes.watched(&default);
        assert!(watched.iter().any(|dir| dir.path == sibling && !dir.shared));
    }

    #[test]
    fn shared_choices_are_kept_and_shared_configs_follow_them() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default_home = root.join(".codex");
        std::fs::create_dir(&default_home).unwrap();
        let two = home(&root.join(".codex-2"), "auth.json");
        let default = CodexConfig {
            home: default_home.clone(),
            sqlite_home: root.join("sqlite"),
            startup_executable: None,
            executable: Some(PathBuf::from("/opt/codex/bin/codex")),
            ipc_socket: default_home.join("ipc/ipc.sock"),
        };
        let homes = homes(root);
        let configs = homes.shared_configs(&default);
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0], (default_home.clone(), default.clone()));
        assert_eq!(
            configs[1],
            (
                two.clone(),
                CodexConfig {
                    home: two.clone(),
                    sqlite_home: two.clone(),
                    startup_executable: default.startup_executable.clone(),
                    executable: default.executable.clone(),
                    ipc_socket: two.join("ipc/ipc.sock"),
                }
            )
        );
        homes
            .set_shared(&default_home.display().to_string(), false, &default_home)
            .unwrap();
        // Persisted: a new reader of the same file sees the choice.
        let again = super::tests::homes(root);
        assert_eq!(again.shared(&default_home), vec![two.clone()]);
        assert_eq!(
            again
                .shared_configs(&default)
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>(),
            vec![two.clone()]
        );
        assert!(!again.recorded().choice(&default_home).shared);
        again
            .set_shared(&default_home.display().to_string(), true, &default_home)
            .unwrap();
        // Shared is the default and is not written down.
        assert!(again.recorded().folders.is_empty());
        assert!(again
            .set_shared(
                &root.join("nope").display().to_string(),
                false,
                &default_home
            )
            .is_err_and(|e| e.ends_with("is not a watched Codex home.")));
    }

    #[test]
    fn install_homes_leave_out_homes_known_only_from_a_running_process() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let default = root.join(".codex");
        std::fs::create_dir(&default).unwrap();
        let sibling = home(&root.join(".codex-2"), "auth.json");
        let named = home(&root.join("named"), "auth.json");
        let added = home(&root.join("added"), "auth.json");
        let running = home(&root.join("running"), "auth.json");
        let homes = CodexHomes::at(Some(root.join("relay").join(FILE)), vec![named.clone()]);
        homes
            .set_added(&[added.display().to_string()], root)
            .unwrap();
        // Seen running too: a sibling stays trusted as a sibling.
        homes.record_running(&[running.clone(), sibling.clone()]);
        assert_eq!(
            homes.install_homes(&default),
            vec![default.clone(), sibling.clone(), named, added]
        );
        // Unshared homes still count: trust is about the program.
        homes
            .set_shared(&sibling.display().to_string(), false, &default)
            .unwrap();
        assert!(homes.install_homes(&default).contains(&sibling));
        assert!(!homes.install_homes(&default).contains(&running));
    }

    // Unix process fixtures: `/Users/…` folders are not absolute on Windows.
    #[cfg(unix)]
    #[test]
    fn running_codex_processes_name_their_home_but_fleet_workers_and_others_do_not() {
        let table = FakeProcesses::default();
        let codex = PathBuf::from("/opt/codex/bin/codex");
        table.trust(codex.clone());
        let uid = crate::relay::peer::current_uid();
        let process = |uid: u32, executable: &Path, env: &[(&str, &str)]| FakeProcess {
            parent: 1,
            uid,
            executable: Some(executable.to_path_buf()),
            arguments: vec!["codex".into()],
            environment: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..FakeProcess::default()
        };
        table.insert(
            10,
            process(uid, &codex, &[("CODEX_HOME", "/Users/m/.codex-2")]),
        );
        // Same SQLite home as its home: still the home's state.
        table.insert(
            11,
            process(
                uid,
                &codex,
                &[
                    ("CODEX_HOME", "/Users/m/.codex-work"),
                    ("CODEX_SQLITE_HOME", "/Users/m/.codex-work"),
                ],
            ),
        );
        // A fleet worker.
        table.insert(
            12,
            process(
                uid,
                &codex,
                &[
                    ("CODEX_HOME", "/Users/m/.codex"),
                    ("CODEX_SQLITE_HOME", "/Users/m/.relay/relay-agents/w1"),
                ],
            ),
        );
        // A separate SQLite home.
        table.insert(
            13,
            process(
                uid,
                &codex,
                &[
                    ("CODEX_HOME", "/Users/m/.codex-split"),
                    ("CODEX_SQLITE_HOME", "/Users/m/sqlite"),
                ],
            ),
        );
        // Another user's.
        table.insert(
            14,
            process(uid + 1, &codex, &[("CODEX_HOME", "/Users/x/.codex-2")]),
        );
        // Not a trusted codex.
        table.insert(
            15,
            process(
                uid,
                Path::new("/tmp/codex"),
                &[("CODEX_HOME", "/Users/m/.codex-fake")],
            ),
        );
        // A relative home and none at all.
        table.insert(16, process(uid, &codex, &[("CODEX_HOME", "rel")]));
        table.insert(17, process(uid, &codex, &[]));
        let mut found = running_homes(&table);
        found.sort();
        assert_eq!(
            found,
            vec![
                PathBuf::from("/Users/m/.codex-2"),
                PathBuf::from("/Users/m/.codex-work")
            ]
        );
    }

    fn settings(root: &Path) -> CodexHomeSettings {
        let default = root.join(".codex");
        std::fs::create_dir_all(&default).unwrap();
        CodexHomeSettings {
            homes: homes(root),
            default,
            home: root.to_path_buf(),
        }
    }

    #[test]
    fn the_settings_list_homes_and_set_added_and_shared() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let settings = settings(root);
        let path = |name: &str| root.join(name).display().to_string();
        let listed = |settings: &CodexHomeSettings| {
            settings.get()[SETTING]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| {
                    (
                        d["path"].as_str().unwrap().to_string(),
                        d["origin"].as_str().unwrap().to_string(),
                        d["shared"].as_bool().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed(&settings),
            [(path(".codex"), "default".into(), true)]
        );
        std::fs::create_dir(root.join("work")).unwrap();
        assert_eq!(
            settings.set(SETTING, &serde_json::json!([path("work")])),
            Some(Ok(()))
        );
        assert_eq!(
            settings.set(
                CHOICE_SETTING,
                &serde_json::json!({"path": path("work"), "shared": false})
            ),
            Some(Ok(()))
        );
        assert_eq!(
            listed(&settings),
            [
                (path(".codex"), "default".into(), true),
                (path("work"), "added".into(), false)
            ]
        );
        // Another tool's keys are not this extension's.
        assert_eq!(settings.set("claude_config_dirs", &Value::Bool(true)), None);
        assert_eq!(settings.write_only(), &[CHOICE_SETTING]);
        assert!(!settings.get().contains_key(CHOICE_SETTING));
    }

    #[test]
    fn the_settings_refuse_bad_values_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let settings = settings(root);
        let path = root.join("work").display().to_string();
        for (key, value) in [
            (SETTING, Value::Bool(true)),
            (SETTING, serde_json::json!([1])),
            (CHOICE_SETTING, serde_json::json!({"shared": true})),
            (
                CHOICE_SETTING,
                serde_json::json!({"path": path, "shared": "no"}),
            ),
        ] {
            assert!(settings.refuse(key, &value).is_some(), "{key} {value}");
            assert!(
                matches!(settings.set(key, &value), Some(Err(_))),
                "{key} {value}"
            );
        }
        assert_eq!(settings.refuse(SETTING, &serde_json::json!([path])), None);
        // Only the path, as `CodexHomeChange` allows: nothing changes.
        let path_only = serde_json::json!({"path": path});
        assert_eq!(settings.refuse(CHOICE_SETTING, &path_only), None);
        assert_eq!(settings.set(CHOICE_SETTING, &path_only), Some(Ok(())));
        // A missing folder, a relative path and an unwatched home are refused
        // when set; nothing is written.
        assert!(matches!(
            settings.set(SETTING, &serde_json::json!([path])),
            Some(Err(_))
        ));
        assert!(matches!(
            settings.set(SETTING, &serde_json::json!(["relative"])),
            Some(Err(_))
        ));
        assert!(matches!(
            settings.set(
                CHOICE_SETTING,
                &serde_json::json!({"path": path, "shared": false})
            ),
            Some(Err(_))
        ));
        assert!(!settings.homes.file().unwrap().exists());
    }

    /// An agent's change is judged again against the record read under the
    /// file's lock: a home the person removed, or unshared, in another
    /// process since the agent's request was checked is not widened back.
    #[test]
    fn an_agent_may_not_widen_what_the_locked_record_narrowed() {
        use crate::relay::settings_registry::as_agent;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let settings = settings(root);
        let work = root.join("work");
        std::fs::create_dir(&work).unwrap();
        let path = work.display().to_string();
        let list = serde_json::json!([path]);
        // Not saved: an agent may not add it, the person may.
        assert!(matches!(
            as_agent(|| settings.set(SETTING, &list)),
            Some(Err(e)) if e.starts_with("Only the person can add to codex_homes")
        ));
        assert_eq!(settings.set(SETTING, &list), Some(Ok(())));
        // Saved: an agent may keep it or remove it.
        assert_eq!(as_agent(|| settings.set(SETTING, &list)), Some(Ok(())));
        let share = |shared: bool| serde_json::json!({"path": path, "shared": shared});
        assert_eq!(settings.set(CHOICE_SETTING, &share(false)), Some(Ok(())));
        assert!(matches!(
            as_agent(|| settings.set(CHOICE_SETTING, &share(true))),
            Some(Err(e)) if e.starts_with("Only the person can turn shared on in codex_home")
        ));
        assert!(!settings.homes.recorded().choice(&work).shared);
        assert_eq!(
            as_agent(|| settings.set(CHOICE_SETTING, &share(false))),
            Some(Ok(()))
        );
        assert_eq!(
            as_agent(|| settings.set(SETTING, &serde_json::json!([]))),
            Some(Ok(()))
        );
        assert!(settings.homes.recorded().added.is_empty());
    }

    /// A refused batch's own removal is never undone (a home back on the
    /// list may be shared again): a home whose folder is gone (so `get`
    /// does not list it) stays removed with the rest.
    #[test]
    fn a_put_back_keeps_hidden_homes_the_batch_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let settings = settings(root);
        let kept = root.join("kept");
        let gone = root.join("gone");
        for dir in [&kept, &gone] {
            std::fs::create_dir(dir).unwrap();
        }
        let paths = serde_json::json!([kept.display().to_string(), gone.display().to_string()]);
        assert_eq!(settings.set(SETTING, &paths), Some(Ok(())));
        std::fs::remove_dir(&gone).unwrap();
        let before = settings.saved();
        let _journal = config_dirs::Journal::start();
        assert_eq!(settings.set(SETTING, &serde_json::json!([])), Some(Ok(())));
        assert_ne!(settings.saved(), before);
        settings.restore_saved(&before).unwrap();
        assert!(settings.homes.recorded().added.is_empty());
        assert_ne!(settings.saved(), before);
    }
}
