//! Grok on this computer: where it keeps its state, the live sessions its
//! TUI records, and its leader-mode setting.
//!
//! - **Discovery.** A running `grok` TUI records itself in
//!   `<grok home>/active_sessions.json` (`session_id`, `pid`, `cwd`,
//!   `opened_at`) and removes the record when it exits. That is the Grok
//!   counterpart of Claude Code's `sessions/<pid>.json`, except that a plain
//!   TUI opens no socket: the record is discovery, not a route. Paseo does
//!   not write that file: it starts `grok agent stdio` under its daemon, and
//!   those sessions are listed from that process plus the session id Paseo
//!   recorded for it, once that process's own Grok session directory exists.
//!   A client started with `--no-leader`, or whose leader is not the one
//!   running, is listed and is not deliverable.
//! - **The route.** The TUI can share a leader with other clients. That
//!   leader loads and prompts the TUI's own session for a second ACP client.
//!   The already-open route in `existing_session` binds and proves it.
//! - **The setting.** `GrokSettings` manages `[cli] use_leader` on legacy
//!   Grok and `[features] shared_daemon` on unified Grok.
//!
//! Processes are read through a `ProcessTable`, so tests never start Grok.

mod attachment;
pub(crate) use attachment::{delivery_attachment, rebind_attachment, ClientAttachment};
mod component;
mod config_toml;
mod paseo;
mod titles;
pub(crate) use component::decode_component;
use component::encode_component;
pub use config_toml::{use_leader, with_use_leader, Ambiguous};
use paseo::client_reaches_leader;
pub(crate) use paseo::{attached_leader_socket, preferred_leader_socket};
pub use paseo::{paseo_delivery_block, paseo_sessions, paseo_unbindable};
use titles::title;
pub(crate) use titles::{binding_title, native_title};

use crate::relay::agents::SettingsExtension;
use crate::relay::claude_settings::{resolve_symlinks, write_keeping_file};
use crate::relay::existing_session::platform;
use crate::relay::process::ProcessTable;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{is_uuid, SessionKind, Target};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The `settings.get` key for `[cli] use_leader`.
pub const SETTING: &str = "grok_leader";

/// Kept beside `config.toml` the first time it is rewritten.
const BACKUP_SUFFIX: &str = ".relay-desktop-backup";

/// Where Grok keeps its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrokConfig {
    /// `GROK_HOME`, else `~/.grok`: the live-session registry, `config.toml`,
    /// the session store and the default `leader.sock`.
    pub home: PathBuf,
}

impl GrokConfig {
    /// Reads `GROK_HOME` from `env`; `home` is the user's home directory.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> GrokConfig {
        let grok_home = env("GROK_HOME")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(|value| expand_tilde(&value, home))
            .unwrap_or_else(|| home.join(".grok"));
        GrokConfig { home: grok_home }
    }

    /// Whether Grok has run for this user: its home exists. Never on
    /// Windows, where its leader's Unix socket, the only route into a
    /// session, does not exist, so its setting is not offered there.
    pub fn installed(&self) -> bool {
        platform::SUPPORTED && self.home.is_dir()
    }

    /// The live-session registry the TUI keeps.
    pub fn active_sessions(&self) -> PathBuf {
        self.home.join("active_sessions.json")
    }

    /// The user's own `config.toml`.
    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    /// The socket a leader with no `--leader-socket` listens on.
    pub fn default_leader_socket(&self) -> PathBuf {
        self.home.join("leader.sock")
    }

    /// One session's directory in Grok's store: the working directory,
    /// percent-encoded as one path component, then the session id.
    pub fn session_dir(&self, cwd: &str, session_id: &str) -> PathBuf {
        self.home
            .join("sessions")
            .join(encode_component(cwd))
            .join(session_id)
    }
}

fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if path == "~" => home.to_path_buf(),
        None => PathBuf::from(path),
    }
}

/// One record of `active_sessions.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveSession {
    pub session_id: String,
    pub pid: i32,
    pub cwd: Option<String>,
    pub opened_at_ms: Option<i64>,
}

/// Decodes `active_sessions.json`. Lenient, since the file is Grok's: a
/// record without a UUID session id or a positive pid is skipped, and a
/// file that is not a list is empty.
pub fn decode_active_sessions(data: &[u8]) -> Vec<ActiveSession> {
    let Ok(Value::Array(records)) = serde_json::from_slice::<Value>(data) else {
        return Vec::new();
    };
    records
        .iter()
        .filter_map(|record| {
            let session_id = record["session_id"].as_str().filter(|id| is_uuid(id))?;
            let pid = record["pid"]
                .as_i64()
                .filter(|pid| *pid > 0)
                .and_then(|pid| i32::try_from(pid).ok())?;
            Some(ActiveSession {
                session_id: session_id.to_string(),
                pid,
                cwd: record["cwd"]
                    .as_str()
                    .filter(|cwd| !cwd.is_empty())
                    .map(str::to_string),
                opened_at_ms: record["opened_at"]
                    .as_str()
                    .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                    .map(|time| time.timestamp_millis()),
            })
        })
        .collect()
}

/// Whether `pid` is a Grok process: the kernel's executable for it is named
/// `grok` or `grok-<version>`, as Grok installs itself. A record whose pid
/// another program now has is a stale record, not a session.
pub(super) fn is_grok_process(table: &dyn ProcessTable, pid: i32) -> bool {
    table
        .executable(pid)
        .is_some_and(|executable| crate::relay::process::is_grok_executable(&executable))
}

/// The sessions the registry names whose process is alive, this user's and
/// a Grok executable. A dead or recycled pid is not a session; a record of
/// another user is not this user's.
pub fn active_sessions(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<ActiveSession> {
    // No Grok session is reachable on Windows (`GrokConfig::installed`).
    if !platform::SUPPORTED {
        return Vec::new();
    }
    let Ok(data) = std::fs::read(config.active_sessions()) else {
        return Vec::new();
    };
    eligible_sessions(decode_active_sessions(&data), table, uid)
}

fn eligible_sessions(
    sessions: Vec<ActiveSession>,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<ActiveSession> {
    sessions
        .into_iter()
        .filter(|session| {
            table
                .process(session.pid)
                .is_some_and(|process| process.uid == uid)
                && is_grok_process(table, session.pid)
        })
        .collect()
}

/// TUI sessions from `active_sessions.json`, plus Paseo-hosted stdio sessions
/// the registry does not name and whose client is attached to a leader that
/// is running. A session both name keeps the registry's pid: that process is
/// the one whose argv names `--leader-socket`. A `--no-leader` client is
/// absent here, so nothing binds or replies through a different leader.
pub fn open_sessions(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<ActiveSession> {
    with_paseo_sessions(
        active_sessions(config, table, uid),
        paseo_sessions(table, uid),
        table,
        uid,
        true,
    )
}

/// A single registry snapshot for rebinding. A failed read is not an absent
/// session, even if a later read would recover before delivery settles.
pub(crate) fn checked_open_sessions(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    binding: &crate::relay::existing_session::Binding,
) -> Result<Vec<ActiveSession>, ()> {
    let uid = binding.owner_uid;
    let session_id = &binding.session_id;
    let records = attachment::read_registry(config)?;
    let missing = records.is_none();
    let mut eligible = Vec::new();
    for session in records
        .unwrap_or_default()
        .into_iter()
        .filter(|row| &row.session_id == session_id)
    {
        let Some(process) = table.process(session.pid) else {
            if table.process_gone(session.pid) {
                continue;
            }
            return Err(());
        };
        if process.uid != uid {
            continue;
        }
        let executable = table.executable(session.pid).ok_or(())?;
        if crate::relay::process::is_grok_executable(&executable) {
            eligible.push(session);
        }
    }
    // Keep listed Paseo clients even while their socket is unavailable. Rebind
    // still proves the candidate socket before accepting any replacement.
    let hosted = paseo_sessions(table, uid);
    let hosted_session_known = hosted.iter().any(|row| &row.session_id == session_id);
    let sessions: Vec<_> = with_paseo_sessions(eligible, hosted, table, uid, false)
        .into_iter()
        .filter(|row| &row.session_id == session_id)
        .collect();
    if missing
        && sessions.is_empty()
        && !hosted_session_known
        && crate::relay::process::unified_grok_version(&binding.executable).is_some()
    {
        Err(())
    } else {
        Ok(sessions)
    }
}

fn with_paseo_sessions(
    mut sessions: Vec<ActiveSession>,
    hosted: Vec<ActiveSession>,
    table: &dyn ProcessTable,
    uid: u32,
    require_attached: bool,
) -> Vec<ActiveSession> {
    let seen: HashSet<String> = sessions
        .iter()
        .map(|session| session.session_id.clone())
        .collect();
    sessions.extend(hosted.into_iter().filter(|session| {
        !seen.contains(&session.session_id)
            && !table
                .arguments(session.pid)
                .iter()
                .any(|arg| arg == "--no-leader")
            && (!require_attached || client_reaches_leader(table, uid, session.pid))
    }));
    sessions
}

/// The Grok sessions, as `sessions.list` rows of kind `grok-open`: the TUI's
/// registry, and Grok sessions Paseo is driving. `live` says whether a leader
/// of this user is running, which is how a TUI row becomes deliverable. A
/// Paseo-only row is live only when that stdio client is attached to a leader
/// that is running, so a `--no-leader` client stays visible and is not
/// offered. Rows whose session is in `skip` (already bound and listed from
/// the binding) are left out. A Paseo-hosted session carries `host` `paseo`.
pub fn discover(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    uid: u32,
    live: bool,
    skip: &dyn Fn(&str) -> bool,
) -> Vec<DiscoveredSession> {
    let registry = active_sessions(config, table, uid);
    let hosted_rows = paseo_sessions(table, uid);
    let registry_ids: HashSet<String> = registry
        .iter()
        .map(|session| session.session_id.clone())
        .collect();
    let hosted: HashSet<String> = hosted_rows
        .iter()
        .map(|session| session.session_id.clone())
        .collect();
    let mut sessions = registry;
    sessions.extend(
        hosted_rows
            .into_iter()
            .filter(|session| !registry_ids.contains(&session.session_id)),
    );
    sessions
        .into_iter()
        .filter(|session| !skip(&session.session_id))
        .map(|session| {
            let from_paseo_only =
                hosted.contains(&session.session_id) && !registry_ids.contains(&session.session_id);
            let store = if from_paseo_only {
                crate::relay::existing_session::grok::grok_home(table, session.pid)
                    .map(|home| GrokConfig { home })
                    .unwrap_or_else(|| config.clone())
            } else {
                config.clone()
            };
            DiscoveredSession {
                target: Target::new(SessionKind::GrokOpen, session.session_id.clone()),
                title: title(&store, &session),
                directory: session.cwd.clone(),
                updated_at_ms: session.opened_at_ms,
                host: hosted
                    .contains(&session.session_id)
                    .then(|| crate::relay::paseo::HOST.to_string()),
                live: if from_paseo_only || is_unified_client(table, session.pid) {
                    client_reaches_leader(table, uid, session.pid)
                } else {
                    live
                },
                holder: None,
            }
        })
        .collect()
}

/// The user's Grok `config.toml`, served as the `grok_leader` setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrokSettings {
    pub config: GrokConfig,
}

impl GrokSettings {
    pub fn new(config: &GrokConfig) -> GrokSettings {
        GrokSettings {
            config: config.clone(),
        }
    }

    fn unified(&self) -> bool {
        crate::relay::harness::grok::find_executable(
            std::env::var("PATH").ok().as_deref(),
            &self.config.home,
        )
        .and_then(|path| std::fs::canonicalize(path).ok())
        .is_some_and(|path| crate::relay::process::unified_grok_version(&path).is_some())
    }

    /// Whether the user's config turns leader mode on.
    pub fn leader_enabled(&self) -> bool {
        if self.unified() {
            return self.shared_daemon_enabled();
        }
        std::fs::read_to_string(self.config.config_file())
            .ok()
            .and_then(|text| use_leader(&text).ok().flatten())
            .unwrap_or(false)
    }

    pub(crate) fn shared_daemon_enabled(&self) -> bool {
        std::fs::read_to_string(self.config.config_file())
            .is_ok_and(|text| shared_daemon_setting(&text) == Ok(Some(true)))
    }

    /// Sets the installed CLI's leader preference for subsequent sessions.
    /// A file already as requested is left alone.
    pub fn set_leader(&self, enabled: bool) -> Result<(), String> {
        let path = resolve_symlinks(&self.config.config_file());
        let existing = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("Could not read your Grok config: {e}")),
        };
        let text = match &existing {
            Some(bytes) => String::from_utf8(bytes.clone()).map_err(|_| Ambiguous.to_string())?,
            None => String::new(),
        };
        let updated = if self.unified() {
            with_shared_daemon(&text, enabled)
        } else if use_leader(&text)
            .map_err(|e| e.to_string())?
            .unwrap_or(false)
            != enabled
        {
            with_use_leader(&text, enabled)
        } else {
            return Ok(());
        }
        .map_err(|e| e.to_string())?;
        if updated == text {
            return Ok(());
        }
        write_keeping_file(
            &path,
            existing.as_deref(),
            updated.as_bytes(),
            // A new config is private: Grok's can come to hold MCP
            // credentials in `[mcp_servers.*.env]`.
            BACKUP_SUFFIX,
            0o600,
        )
        .map_err(|e| format!("Could not save your Grok config: {e}"))
    }
}

/// An explicit legacy disable also disables unified sharing. An explicit
/// legacy enable alone has no effect on the daemon backend.
fn shared_daemon_setting(text: &str) -> Result<Option<bool>, Ambiguous> {
    let document = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| Ambiguous)?;
    if document
        .get("cli")
        .and_then(|cli| cli.get("use_leader"))
        .and_then(|value| value.as_bool())
        == Some(false)
    {
        return Ok(Some(false));
    }
    Ok(document
        .get("features")
        .and_then(|features| features.get("shared_daemon"))
        .and_then(|value| value.as_bool()))
}

fn with_shared_daemon(text: &str, enabled: bool) -> Result<String, Ambiguous> {
    let mut document = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| Ambiguous)?;
    if enabled {
        if let Some(legacy) = document
            .get_mut("cli")
            .and_then(|cli| cli.get_mut("use_leader"))
            .filter(|item| item.as_bool() == Some(false))
        {
            replace_boolean(legacy, true);
        }
    }
    let table = document
        .entry("features")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .ok_or(Ambiguous)?;
    if let Some(item) = table.get_mut("shared_daemon") {
        if item.as_bool().ok_or(Ambiguous)? != enabled {
            replace_boolean(item, enabled);
        }
    } else {
        table.insert("shared_daemon", toml_edit::value(enabled));
    }
    Ok(document.to_string())
}

fn replace_boolean(item: &mut toml_edit::Item, new: bool) {
    let mut updated = toml_edit::Value::from(new);
    if let Some(old) = item.as_value() {
        *updated.decor_mut() = old.decor().clone();
    }
    *item = toml_edit::Item::Value(updated);
}

impl SettingsExtension for GrokSettings {
    /// Leader mode is on by default wherever Grok is installed: only a Grok
    /// session on its shared leader can be listed and messaged. A config that
    /// already sets `use_leader` either way, or cannot be read safely, is the
    /// person's choice and is left alone.
    fn default_on(&self) -> Vec<&'static str> {
        let unset = match std::fs::read_to_string(self.config.config_file()) {
            Ok(text) if self.unified() => matches!(shared_daemon_setting(&text), Ok(None)),
            Ok(text) => matches!(use_leader(&text), Ok(None)),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if self.config.installed() && unset {
            vec![SETTING]
        } else {
            Vec::new()
        }
    }

    fn get(&self) -> Map<String, Value> {
        let mut settings = Map::new();
        if self.config.installed() {
            settings.insert(SETTING.into(), Value::Bool(self.leader_enabled()));
        }
        settings
    }

    fn refuse(&self, key: &str, _value: &Value) -> Option<String> {
        (key == SETTING)
            .then(|| platform::unsupported("Grok"))
            .flatten()
    }

    fn set(&self, key: &str, value: &Value) -> Option<Result<(), String>> {
        if key != SETTING {
            return None;
        }
        if let Some(reason) = self.refuse(key, value) {
            return Some(Err(reason));
        }
        let Some(enabled) = value.as_bool() else {
            return Some(Err(format!("{SETTING} must be true or false.")));
        };
        Some(self.set_leader(enabled))
    }
}

#[cfg(test)]
#[cfg(windows)]
mod windows_tests {
    use super::*;
    use crate::relay::process::FakeProcesses;

    #[test]
    fn grok_is_not_offered_or_listed_on_windows() {
        let root = tempfile::tempdir().unwrap();
        let config = GrokConfig {
            home: root.path().to_path_buf(),
        };
        let settings = GrokSettings::new(&config);
        assert!(settings.get().is_empty());
        assert!(settings.default_on().is_empty());
        assert_eq!(
            settings.set(SETTING, &Value::Bool(true)),
            Some(Err("Grok is not available on Windows.".into()))
        );
        let table = FakeProcesses::default();
        assert!(discover(&config, &table, 0, true, &|_| false).is_empty());
        assert!(open_sessions(&config, &table, 0).is_empty());
    }
}

pub(crate) fn is_unified_client(table: &dyn ProcessTable, pid: i32) -> bool {
    table
        .executable(pid)
        .is_some_and(|path| crate::relay::process::unified_grok_version(&path).is_some())
}

// Its fixtures assume Grok runs here, as it does only on Unix.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    const SESSION: &str = "01a1136e-00f9-7d10-ba21-5579ce7a4d08";
    const OTHER: &str = "01a1136e-3958-7fe2-ab01-1db35ad55f8f";

    fn config(root: &Path) -> GrokConfig {
        GrokConfig {
            home: root.join(".grok"),
        }
    }

    fn install_legacy(settings: &GrokSettings) {
        use std::os::unix::fs::PermissionsExt;
        let executable = settings.config.home.join("bin/grok");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, []).unwrap();
        std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn leader_mode_defaults_on_only_where_grok_has_no_choice_recorded() {
        let temp = tempfile::tempdir().unwrap();
        let settings = GrokSettings::new(&config(temp.path()));
        // Grok not installed: nothing to turn on.
        assert!(settings.default_on().is_empty());
        install_legacy(&settings);
        assert_eq!(settings.default_on(), vec![SETTING]);
        let file = temp.path().join(".grok/config.toml");
        std::fs::write(&file, "[ui]\ntheme = \"dark\"\n").unwrap();
        assert_eq!(settings.default_on(), vec![SETTING]);
        // An explicit choice either way is the person's, as is a file that
        // cannot be read safely.
        for text in [
            "[cli]\nuse_leader = false\n",
            "[cli]\nuse_leader = true\n",
            "[cli]\nuse_leader = true\n[cli]\nuse_leader = false\n",
        ] {
            std::fs::write(&file, text).unwrap();
            assert!(settings.default_on().is_empty(), "{text}");
        }
    }

    fn registry(root: &Path, records: Value) {
        let config = config(root);
        std::fs::create_dir_all(&config.home).unwrap();
        std::fs::write(config.active_sessions(), records.to_string()).unwrap();
    }

    #[test]
    fn grok_home_follows_the_environment() {
        let home = Path::new("/home/me");
        assert_eq!(
            GrokConfig::from_env(&|_| None, home).home,
            PathBuf::from("/home/me/.grok")
        );
        let custom = |key: &str| (key == "GROK_HOME").then(|| " ~/grok-alt ".to_string());
        assert_eq!(
            GrokConfig::from_env(&custom, home).home,
            PathBuf::from("/home/me/grok-alt")
        );
        let blank = |key: &str| (key == "GROK_HOME").then(|| "  ".to_string());
        assert_eq!(
            GrokConfig::from_env(&blank, home).home,
            PathBuf::from("/home/me/.grok")
        );
        assert_eq!(
            config(home).default_leader_socket(),
            PathBuf::from("/home/me/.grok/leader.sock")
        );
    }

    #[test]
    fn session_directories_are_percent_encoded_like_groks() {
        assert_eq!(
            config(Path::new("/home/me")).session_dir("/home/me/Projects/x y", SESSION),
            PathBuf::from(format!(
                "/home/me/.grok/sessions/%2Fhome%2Fme%2FProjects%2Fx%20y/{SESSION}"
            ))
        );
    }

    #[test]
    fn the_registry_is_read_leniently() {
        let records = serde_json::json!([
            {"session_id": SESSION, "pid": 4242, "cwd": "/w/api", "opened_at": "2026-10-06T22:55:38.848904269Z"},
            {"session_id": "not-a-uuid", "pid": 1},
            {"session_id": OTHER, "pid": 0},
            {"session_id": OTHER, "pid": 7, "extra": true},
            "junk"
        ]);
        let decoded = decode_active_sessions(records.to_string().as_bytes());
        assert_eq!(
            decoded,
            vec![
                ActiveSession {
                    session_id: SESSION.into(),
                    pid: 4242,
                    cwd: Some("/w/api".into()),
                    opened_at_ms: Some(1_791_327_338_848),
                },
                ActiveSession {
                    session_id: OTHER.into(),
                    pid: 7,
                    cwd: None,
                    opened_at_ms: None,
                },
            ]
        );
        assert!(decode_active_sessions(b"{}").is_empty());
        assert!(decode_active_sessions(b"garbage").is_empty());
    }

    #[test]
    fn only_this_users_live_processes_are_sessions() {
        let temp = tempfile::tempdir().unwrap();
        registry(
            temp.path(),
            serde_json::json!([
                {"session_id": SESSION, "pid": 100, "cwd": "/w/api"},
                {"session_id": OTHER, "pid": 200, "cwd": "/w/other"},
                {"session_id": "01a1136e-aaaa-7fe2-ab01-1db35ad55f8f", "pid": 300, "cwd": "/w/gone"},
            ]),
        );
        let table = FakeProcesses::default();
        table.insert(
            100,
            FakeProcess {
                uid: 501,
                executable: Some("/home/me/.grok/bin/grok-1.0.46".into()),
                ..FakeProcess::default()
            },
        );
        table.insert(
            200,
            FakeProcess {
                uid: 502,
                executable: Some("/home/me/.grok/bin/grok".into()),
                ..FakeProcess::default()
            },
        );
        // A recycled pid now running something else is a stale record.
        table.insert(
            300,
            FakeProcess {
                uid: 501,
                executable: Some("/usr/bin/sleep".into()),
                ..FakeProcess::default()
            },
        );
        let found = discover(&config(temp.path()), &table, 501, true, &|_| false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].target, Target::new(SessionKind::GrokOpen, SESSION));
        assert_eq!(found[0].title, "api");
        assert_eq!(found[0].directory.as_deref(), Some("/w/api"));
        assert!(found[0].live);
        // Without a leader the row is shown but not deliverable.
        let found = discover(&config(temp.path()), &table, 501, false, &|_| false);
        assert!(!found[0].live);
        // A session already listed from its binding is not listed twice.
        assert!(discover(&config(temp.path()), &table, 501, true, &|id| id == SESSION).is_empty());
    }

    #[test]
    fn unified_installer_sessions_are_discovered_without_guessing_a_leader() {
        let temp = tempfile::tempdir().unwrap();
        registry(
            temp.path(),
            serde_json::json!([
                {"session_id": SESSION, "pid": 100, "cwd": "/w/api"}
            ]),
        );
        let table = FakeProcesses::default();
        for version in ["2.0.25", "2.0.31"] {
            table.insert(
                100,
                FakeProcess {
                    uid: 501,
                    executable: Some(
                        format!("/home/me/.grok/downloads/agent-host-{version}-linux-x86_64")
                            .into(),
                    ),
                    arguments: vec!["grok".into(), "--leader".into()],
                    ..FakeProcess::default()
                },
            );
            let found = discover(&config(temp.path()), &table, 501, true, &|_| false);
            assert_eq!(found.len(), 1, "{version}");
            assert_eq!(found[0].target, Target::new(SessionKind::GrokOpen, SESSION));
            // A leader flag or another live leader is not proof of this route.
            assert!(!found[0].live, "{version}");
            assert!(discover(&config(temp.path()), &table, 502, true, &|_| false).is_empty());
        }
        table.insert(
            100,
            FakeProcess {
                uid: 501,
                executable: Some("/tmp/agent-host-2.0.31-linux-x86_64".into()),
                ..FakeProcess::default()
            },
        );
        assert!(discover(&config(temp.path()), &table, 501, true, &|_| false).is_empty());
    }

    #[test]
    fn a_paseo_stdio_grok_is_listed_and_a_grok_outside_paseo_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let cwd = temp.path().join("cloud");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = cwd.to_string_lossy().to_string();
        let agent = "b90723ba-d4a3-4a9e-986d-a08ee7400fc4";
        std::fs::create_dir_all(config.session_dir(&cwd, SESSION)).unwrap();
        let record = temp
            .path()
            .join("paseo/agents/cloud")
            .join(format!("{agent}.json"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(
            &record,
            serde_json::json!({
                "provider": "grok",
                "cwd": cwd,
                "title": "ping",
                "runtimeInfo": {"provider": "grok", "sessionId": SESSION},
                "persistence": {"provider": "grok", "sessionId": SESSION},
            })
            .to_string(),
        )
        .unwrap();
        let helper = "/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper";
        let table = FakeProcesses::default();
        table.insert(
            10,
            FakeProcess {
                parent: 1,
                uid: 501,
                executable: Some(helper.into()),
                ..FakeProcess::default()
            },
        );
        table.insert(
            30,
            FakeProcess {
                parent: 10,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec![
                    "grok".into(),
                    "agent".into(),
                    "--no-leader".into(),
                    "stdio".into(),
                ],
                environment: std::collections::HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        temp.path().join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), cwd.clone()),
                    ("HOME".into(), temp.path().display().to_string()),
                ]),
                ..FakeProcess::default()
            },
        );
        // The same command outside Paseo is not a hosted session.
        table.insert(
            40,
            FakeProcess {
                parent: 1,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec!["grok".into(), "agent".into(), "stdio".into()],
                environment: std::collections::HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        temp.path().join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), cwd.clone()),
                ]),
                ..FakeProcess::default()
            },
        );
        let found = discover(&config, &table, 501, true, &|_| false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].target, Target::new(SessionKind::GrokOpen, SESSION));
        assert_eq!(found[0].host.as_deref(), Some("paseo"));
        assert_eq!(found[0].directory.as_deref(), Some(cwd.as_str()));
        // `--no-leader` is listed and is not deliverable, even while the
        // caller says a leader of this user is running.
        assert!(!found[0].live);
        assert!(open_sessions(&config, &table, 501).is_empty());
        assert!(paseo_unbindable(&config, &table, 501, SESSION)
            .unwrap()
            .contains("without a shared leader"));
        // A tool that is itself `grok agent stdio` inherits the agent's
        // environment. It must not keep the session after the client exits.
        table.insert(
            32,
            FakeProcess {
                parent: 30,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec!["grok".into(), "agent".into(), "stdio".into()],
                environment: std::collections::HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        temp.path().join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), cwd.clone()),
                    ("HOME".into(), temp.path().display().to_string()),
                ]),
                ..FakeProcess::default()
            },
        );
        table.remove(30);
        assert!(discover(&config, &table, 501, true, &|_| false).is_empty());
        table.insert(
            30,
            FakeProcess {
                parent: 10,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec![
                    "grok".into(),
                    "agent".into(),
                    "--no-leader".into(),
                    "stdio".into(),
                ],
                environment: std::collections::HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        temp.path().join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), cwd.clone()),
                    ("HOME".into(), temp.path().display().to_string()),
                ]),
                ..FakeProcess::default()
            },
        );
        // No session directory means Paseo's record is not a Grok session.
        std::fs::remove_dir_all(config.session_dir(&cwd, SESSION)).unwrap();
        assert!(discover(&config, &table, 501, true, &|_| false).is_empty());
    }

    #[test]
    fn a_paseo_stdio_client_is_deliverable_only_on_the_leader_it_uses() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let cwd = temp.path().join("cloud");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = cwd.to_string_lossy().to_string();
        let agent = "b90723ba-d4a3-4a9e-986d-a08ee7400fc4";
        let other_agent = "0de8f33e-9eb1-482e-843f-99c13d367757";
        std::fs::create_dir_all(config.session_dir(&cwd, SESSION)).unwrap();
        std::fs::create_dir_all(config.session_dir(&cwd, OTHER)).unwrap();
        for (id, session) in [(agent, SESSION), (other_agent, OTHER)] {
            let record = temp
                .path()
                .join("paseo/agents/cloud")
                .join(format!("{id}.json"));
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            std::fs::write(
                &record,
                serde_json::json!({
                    "provider": "grok",
                    "cwd": cwd,
                    "runtimeInfo": {"sessionId": session},
                    "persistence": {"sessionId": session},
                })
                .to_string(),
            )
            .unwrap();
        }
        let helper = "/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper";
        let table = FakeProcesses::default();
        table.insert(
            10,
            FakeProcess {
                parent: 1,
                uid: 501,
                executable: Some(helper.into()),
                ..FakeProcess::default()
            },
        );
        let home = temp.path().display().to_string();
        table.insert(
            20,
            FakeProcess {
                parent: 1,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec!["grok".into(), "agent".into(), "leader".into()],
                environment: std::collections::HashMap::from([("HOME".into(), home.clone())]),
                ..FakeProcess::default()
            },
        );
        // A different home's leader must not make this client deliverable.
        table.insert(
            21,
            FakeProcess {
                parent: 1,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec!["grok".into(), "agent".into(), "leader".into()],
                environment: std::collections::HashMap::from([(
                    "HOME".into(),
                    "/Users/someone-else".into(),
                )]),
                ..FakeProcess::default()
            },
        );
        table.insert(
            30,
            FakeProcess {
                parent: 10,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec!["grok".into(), "agent".into(), "stdio".into()],
                environment: std::collections::HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        temp.path().join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), cwd.clone()),
                    ("HOME".into(), home.clone()),
                ]),
                ..FakeProcess::default()
            },
        );
        table.insert(
            31,
            FakeProcess {
                parent: 10,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec![
                    "grok".into(),
                    "agent".into(),
                    "--no-leader".into(),
                    "stdio".into(),
                ],
                environment: std::collections::HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        temp.path().join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), other_agent.into()),
                    ("PASEO_AGENT_CWD".into(), cwd.clone()),
                    ("HOME".into(), home),
                ]),
                ..FakeProcess::default()
            },
        );
        let found = discover(&config, &table, 501, false, &|_| false);
        let attached = found
            .iter()
            .find(|row| row.target.id == SESSION)
            .expect("attached client");
        assert!(attached.live);
        assert_eq!(attached.host.as_deref(), Some("paseo"));
        let detached = found
            .iter()
            .find(|row| row.target.id == OTHER)
            .expect("detached client");
        assert!(!detached.live);
        let open = open_sessions(&config, &table, 501);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].session_id, SESSION);
        assert_eq!(paseo_unbindable(&config, &table, 501, SESSION), None);
        assert!(paseo_unbindable(&config, &table, 501, OTHER)
            .unwrap()
            .contains("without a shared leader"));
        // The attached client's socket is its own leader.sock, not the
        // other home's.
        let socket = temp.path().join(".grok/leader.sock");
        assert_eq!(attached_leader_socket(&table, 30), Some(socket.clone()));
        assert_eq!(attached_leader_socket(&table, 31), None);
        // A TUI that passes `--no-leader` still prefers its own home. Paseo
        // clients with that flag never reach this preference.
        assert_eq!(preferred_leader_socket(&table, 31), Some(socket.clone()));
        assert_eq!(
            paseo_delivery_block(&config, &table, 501, SESSION, &socket),
            None
        );
        assert!(paseo_delivery_block(&config, &table, 501, OTHER, &socket)
            .unwrap()
            .contains("without a shared leader"));
        assert!(
            paseo_delivery_block(&config, &table, 501, SESSION, Path::new("/other.sock"))
                .unwrap()
                .contains("different leader")
        );
        assert_eq!(
            paseo_delivery_block(
                &config,
                &table,
                501,
                "01a1136e-aaaa-7fe2-ab01-1db35ad55f8f",
                &socket
            ),
            None
        );
        // Both a default and custom leader run. An equals-form option must
        // select the custom leader for registration as well as discovery.
        let custom = temp.path().join("custom.sock");
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&21)
            .unwrap()
            .arguments
            .push(format!("--leader-socket={}", custom.display()));
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&30)
            .unwrap()
            .arguments
            .push(format!("--leader-socket={}", custom.display()));
        assert!(discover(&config, &table, 501, false, &|_| false)
            .iter()
            .any(|row| row.target.id == SESSION && row.live));
        assert_eq!(attached_leader_socket(&table, 30), Some(custom.clone()));
        assert_eq!(preferred_leader_socket(&table, 30), Some(custom));
        // Conflicting socket options never silently select the default.
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&30)
            .unwrap()
            .arguments
            .push(format!("--leader-socket={}", socket.display()));
        assert_eq!(attached_leader_socket(&table, 30), None);
        assert_eq!(preferred_leader_socket(&table, 30), None);
    }

    #[test]
    fn a_paseo_session_is_read_from_the_clients_grok_home() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let cwd = "/work/cloud";
        let agent = "b90723ba-d4a3-4a9e-986d-a08ee7400fc4";
        let alt = temp.path().join("work-grok");
        let store = GrokConfig { home: alt.clone() };
        std::fs::create_dir_all(store.session_dir(cwd, SESSION)).unwrap();
        std::fs::write(
            store.session_dir(cwd, SESSION).join("summary.json"),
            serde_json::json!({"generated_title": "From the client home"}).to_string(),
        )
        .unwrap();
        // The probe's own home has no copy of this session.
        let record = temp
            .path()
            .join("paseo/agents/cloud")
            .join(format!("{agent}.json"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(
            &record,
            serde_json::json!({
                "provider": "grok",
                "cwd": cwd,
                "runtimeInfo": {"sessionId": SESSION},
            })
            .to_string(),
        )
        .unwrap();
        let helper = "/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper";
        let table = FakeProcesses::default();
        table.insert(
            10,
            FakeProcess {
                parent: 1,
                uid: 501,
                executable: Some(helper.into()),
                ..FakeProcess::default()
            },
        );
        table.insert(
            30,
            FakeProcess {
                parent: 10,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec!["grok".into(), "agent".into(), "stdio".into()],
                environment: std::collections::HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        temp.path().join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), cwd.into()),
                    ("GROK_HOME".into(), alt.display().to_string()),
                    ("HOME".into(), temp.path().display().to_string()),
                ]),
                ..FakeProcess::default()
            },
        );
        let found = discover(&config, &table, 501, false, &|_| false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].title, "From the client home");
        // A session that exists only in the probe's home is not this client's.
        std::fs::remove_dir_all(&alt).unwrap();
        std::fs::create_dir_all(config.session_dir(cwd, SESSION)).unwrap();
        assert!(discover(&config, &table, 501, false, &|_| false).is_empty());
    }

    #[test]
    fn a_root_directory_paseo_session_is_listed() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let agent = "b90723ba-d4a3-4a9e-986d-a08ee7400fc4";
        std::fs::create_dir_all(config.session_dir("/", SESSION)).unwrap();
        let record = temp
            .path()
            .join("paseo/agents/root")
            .join(format!("{agent}.json"));
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(
            &record,
            serde_json::json!({
                "provider": "grok",
                "cwd": "/",
                "runtimeInfo": {"sessionId": SESSION},
            })
            .to_string(),
        )
        .unwrap();
        let helper = "/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper";
        let table = FakeProcesses::default();
        table.insert(
            10,
            FakeProcess {
                parent: 1,
                uid: 501,
                executable: Some(helper.into()),
                ..FakeProcess::default()
            },
        );
        table.insert(
            30,
            FakeProcess {
                parent: 10,
                uid: 501,
                executable: Some("/Users/me/.local/bin/grok".into()),
                arguments: vec!["grok".into(), "agent".into(), "stdio".into()],
                environment: std::collections::HashMap::from([
                    (
                        "PASEO_HOME".into(),
                        temp.path().join("paseo").display().to_string(),
                    ),
                    ("PASEO_AGENT_ID".into(), agent.into()),
                    ("PASEO_AGENT_CWD".into(), "/".into()),
                    ("HOME".into(), temp.path().display().to_string()),
                ]),
                ..FakeProcess::default()
            },
        );
        let found = discover(&config, &table, 501, false, &|_| false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].directory.as_deref(), Some("/"));
        assert_eq!(found[0].target.id, SESSION);
    }

    #[test]
    fn native_titles_reject_wrong_identity_and_invalid_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let cwd = "/work/project";
        let dir = config.session_dir(cwd, SESSION);
        std::fs::create_dir_all(&dir).unwrap();
        let summary = dir.join("summary.json");
        for value in [
            serde_json::json!({"info":{"id":OTHER,"cwd":cwd},"generated_title":"Wrong session"}),
            serde_json::json!({"info":{"id":SESSION,"cwd":"/elsewhere"},"generated_title":"Wrong folder"}),
            serde_json::json!({"generated_title":"Bad\nline"}),
            serde_json::json!({"generated_title":"x".repeat(201)}),
        ] {
            std::fs::write(&summary, value.to_string()).unwrap();
            assert_eq!(native_title(&config, cwd, SESSION), None);
        }
        std::fs::write(&summary, "{".repeat(1024 * 1024 + 1)).unwrap();
        assert_eq!(native_title(&config, cwd, SESSION), None);
        std::fs::write(&summary, "invalid json").unwrap();
        assert_eq!(native_title(&config, cwd, SESSION), None);
        assert_eq!(native_title(&config, cwd, "../other"), None);
    }

    #[test]
    fn the_title_prefers_groks_generated_one() {
        let temp = tempfile::tempdir().unwrap();
        registry(
            temp.path(),
            serde_json::json!([{"session_id": SESSION, "pid": 100, "cwd": "/w/api"}]),
        );
        let config = config(temp.path());
        let dir = config.session_dir("/w/api", SESSION);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("summary.json"),
            serde_json::json!({"generated_title": " Fix the login bug "}).to_string(),
        )
        .unwrap();
        let table = FakeProcesses::default();
        table.insert(
            100,
            FakeProcess {
                uid: 501,
                executable: Some("/home/me/.grok/bin/grok".into()),
                ..FakeProcess::default()
            },
        );
        let found = discover(&config, &table, 501, true, &|_| false);
        assert_eq!(found[0].title, "Fix the login bug");
    }

    #[test]
    fn unified_settings_use_shared_daemon_and_keep_other_settings() {
        let text = "[cli]\nuse_leader = false # explicit\n[features]\nhistory_tree = true\nshared_daemon = false # keep\n";
        assert_eq!(shared_daemon_setting(text), Ok(Some(false)));
        let enabled = with_shared_daemon(text, true).unwrap();
        assert_eq!(
            enabled,
            "[cli]\nuse_leader = true # explicit\n[features]\nhistory_tree = true\nshared_daemon = true # keep\n"
        );
        assert_eq!(shared_daemon_setting(&enabled), Ok(Some(true)));
        assert_eq!(
            shared_daemon_setting(&with_shared_daemon(&enabled, false).unwrap()),
            Ok(Some(false))
        );
        assert_eq!(
            shared_daemon_setting("[cli]\nuse_leader = true\n"),
            Ok(None)
        );
        assert_eq!(
            shared_daemon_setting("features = { shared_daemon = true }"),
            Ok(Some(true))
        );
    }

    #[test]
    fn use_leader_is_read_from_the_cli_table_or_a_dotted_key() {
        assert_eq!(use_leader(""), Ok(None));
        assert_eq!(use_leader("[cli]\nuse_leader = true\n"), Ok(Some(true)));
        assert_eq!(
            use_leader("[cli]\n  use_leader = false # off\n"),
            Ok(Some(false))
        );
        assert_eq!(use_leader("cli.use_leader = true\n[ui]\n"), Ok(Some(true)));
        // The same key in another table, or a dotted key after a header,
        // is not this setting.
        assert_eq!(use_leader("[ui]\nuse_leader = true\n"), Ok(None));
        assert_eq!(use_leader("[cli.other]\nuse_leader = true\n"), Ok(None));
        assert_eq!(use_leader("[ui]\ncli.use_leader = true\n"), Ok(None));
        assert_eq!(
            use_leader("[cli]\nuse_leader = true\n[ui]\n[cli]\n"),
            Err(Ambiguous)
        );
        assert_eq!(
            use_leader("cli.use_leader = true\n[cli]\nuse_leader = false\n"),
            Err(Ambiguous)
        );
    }

    #[test]
    fn enabling_changes_one_line_and_keeps_the_rest() {
        let text = "[marketplace]\nname = \"x\"\n\n[[marketplace.sources]]\nname = \"xAI\"\n\n[cli]\ninstaller = \"npm\"\nauto_update = true\n\n[ui]\nyolo = false\n\n[mcp_servers.agent-relay.env]\nRELAY_API_KEY = \"secret\"\n";
        let updated = with_use_leader(text, true).unwrap();
        assert_eq!(
            updated,
            "[marketplace]\nname = \"x\"\n\n[[marketplace.sources]]\nname = \"xAI\"\n\n[cli]\nuse_leader = true\ninstaller = \"npm\"\nauto_update = true\n\n[ui]\nyolo = false\n\n[mcp_servers.agent-relay.env]\nRELAY_API_KEY = \"secret\"\n"
        );
        assert_eq!(use_leader(&updated), Ok(Some(true)));
        let disabled = with_use_leader(&updated, false).unwrap();
        assert_eq!(
            disabled,
            updated.replace("use_leader = true", "use_leader = false")
        );
        // An existing line keeps its indentation, its comment and its key
        // as spelled; a CRLF file stays CRLF.
        assert_eq!(
            with_use_leader("[cli]\n  use_leader = false # was off\n", true).unwrap(),
            "[cli]\n  use_leader = true # was off\n"
        );
        assert_eq!(
            with_use_leader("[cli]\r\nuse_leader = false # keep\r\n[ui]\r\n", true).unwrap(),
            "[cli]\r\nuse_leader = true # keep\r\n[ui]\r\n"
        );
        assert_eq!(use_leader("[cli]\n\"use_leader\" = true\n"), Ok(Some(true)));
        assert_eq!(
            with_use_leader("[cli]\n\"use_leader\" = false\n", true).unwrap(),
            "[cli]\n\"use_leader\" = true\n"
        );
        assert_eq!(
            with_use_leader("cli.use_leader = false\n", true).unwrap(),
            "cli.use_leader = true\n"
        );
    }

    #[test]
    fn an_inline_cli_table_is_edited_in_place_never_shadowed() {
        // A later `[cli]` table would make the file invalid TOML.
        assert_eq!(use_leader("cli = { use_leader = true }\n"), Ok(Some(true)));
        assert_eq!(use_leader("cli = { installer = \"npm\" }\n"), Ok(None));
        assert_eq!(
            with_use_leader(
                "cli = { installer = \"npm\", use_leader = false } # x\n[ui]\n",
                true
            )
            .unwrap(),
            "cli = { installer = \"npm\", use_leader = true } # x\n[ui]\n"
        );
        assert_eq!(
            with_use_leader("  cli = { installer = \"npm\" }\n", true).unwrap(),
            "  cli = { use_leader = true, installer = \"npm\" }\n"
        );
        assert_eq!(
            with_use_leader("cli = {}\n", true).unwrap(),
            "cli = { use_leader = true }\n"
        );
        // Quoted values keep their commas; nothing else is touched.
        assert_eq!(
            with_use_leader("cli = { label = \"a,b\", other = 'x, y' }\n", true).unwrap(),
            "cli = { use_leader = true, label = \"a,b\", other = 'x, y' }\n"
        );
        assert_eq!(
            with_use_leader("cli = { label = \"a,b\", use_leader = false }\n", true).unwrap(),
            "cli = { label = \"a,b\", use_leader = true }\n"
        );
        assert_eq!(
            use_leader("cli = { label = \"x,use_leader = true\" }\n"),
            Ok(None)
        );
        assert_eq!(
            with_use_leader("cli = { installer = \"npm\" }\n", false).unwrap(),
            "cli = { installer = \"npm\" }\n"
        );
        // An inline table spanning lines, or one beside a `[cli]` table, is
        // left alone.
        assert_eq!(
            use_leader("cli = {\n  use_leader = true\n}\n"),
            Err(Ambiguous)
        );
        assert_eq!(
            use_leader("cli = { use_leader = true }\n[cli]\n"),
            Err(Ambiguous)
        );
    }

    #[test]
    fn a_missing_table_is_appended_and_disabling_an_absent_key_writes_nothing() {
        assert_eq!(
            with_use_leader("[ui]\nyolo = false\n", true).unwrap(),
            "[ui]\nyolo = false\n\n[cli]\nuse_leader = true\n"
        );
        assert_eq!(
            with_use_leader("", true).unwrap(),
            "[cli]\nuse_leader = true\n"
        );
        assert_eq!(
            with_use_leader("[ui]\nyolo = false\n", false).unwrap(),
            "[ui]\nyolo = false\n"
        );
        assert_eq!(
            with_use_leader("[cli]\n[ui]\n[cli]\n", true),
            Err(Ambiguous)
        );
    }

    #[test]
    fn the_setting_is_served_only_where_grok_has_run() {
        let temp = tempfile::tempdir().unwrap();
        let settings = GrokSettings::new(&config(temp.path()));
        assert!(settings.get().is_empty());
        assert_eq!(settings.set("direct_delivery", &Value::Bool(true)), None);
        install_legacy(&settings);
        assert_eq!(settings.get()[SETTING], Value::Bool(false));
        assert_eq!(
            settings.set(SETTING, &Value::String("yes".into())),
            Some(Err("grok_leader must be true or false.".into()))
        );
        assert_eq!(settings.set(SETTING, &Value::Bool(true)), Some(Ok(())));
        assert_eq!(
            std::fs::read_to_string(settings.config.config_file()).unwrap(),
            "[cli]\nuse_leader = true\n"
        );
        assert_eq!(settings.get()[SETTING], Value::Bool(true));
        // Already as asked: not rewritten, so no backup appears.
        assert_eq!(settings.set(SETTING, &Value::Bool(true)), Some(Ok(())));
        assert!(!settings
            .config
            .home
            .join("config.toml.relay-desktop-backup")
            .exists());
        assert_eq!(settings.set(SETTING, &Value::Bool(false)), Some(Ok(())));
        assert_eq!(settings.get()[SETTING], Value::Bool(false));
        assert_eq!(
            std::fs::read_to_string(settings.config.config_file()).unwrap(),
            "[cli]\nuse_leader = false\n"
        );
        assert_eq!(
            std::fs::read_to_string(
                settings
                    .config
                    .home
                    .join("config.toml.relay-desktop-backup")
            )
            .unwrap(),
            "[cli]\nuse_leader = true\n"
        );
    }

    #[test]
    fn an_ambiguous_config_is_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let settings = GrokSettings::new(&config(temp.path()));
        install_legacy(&settings);
        let text = "[cli]\nuse_leader = true\n[ui]\n[cli]\n";
        std::fs::write(settings.config.config_file(), text).unwrap();
        assert!(!settings.leader_enabled());
        let outcome = settings.set(SETTING, &Value::Bool(true)).unwrap();
        assert!(outcome.unwrap_err().contains("could not be updated safely"));
        assert_eq!(
            std::fs::read_to_string(settings.config.config_file()).unwrap(),
            text
        );
    }
}
