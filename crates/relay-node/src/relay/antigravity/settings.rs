//! Managed `"agent-relay"` entry in Antigravity's global
//! `~/.gemini/config/hooks.json`, preserving every user-configured hook.
use super::call::{self, CALL_FLAG};
use super::proof::{self, Platform, PLATFORM};
use super::AntigravityConfig;
use serde_json::{json, Map, Value};
use std::io;
use std::path::{Path, PathBuf};

/// The store key and `settings.get`/`settings.set` name.
pub const SETTING: &str = "antigravity_direct_delivery";

const HOOK_KEY: &str = "agent-relay";
const LEGACY_DEV_HOOK_KEY: &str = "agent-relay-dev";
const EVENTS: &[(&str, &str, u64)] = &[
    ("SessionStart", "start", 20),
    ("PreInvocation", "pre", 10),
    ("PostInvocation", "post", 10),
    ("Stop", "stop", 10),
];

/// The question hook: `PreToolUse` for Antigravity's `ask_question` alone,
/// a tool event, so a group with a `matcher` (a regular expression on the
/// tool's name). Its timeout, in seconds, outlasts the hook client's wait
/// (`cli::antigravity_hook::QUESTION_WAIT`).
pub const QUESTION_EVENT: &str = "PreToolUse";
pub const QUESTION_FLAG: &str = "question";
const QUESTION_MATCHER: &str = "^ask_question$";
const QUESTION_TIMEOUT_SECS: u64 = 30;

/// The call hook: `PreToolUse` for `run_command`, which gives a command that
/// calls Agent Relay its ticket (`super::call`).
const CALL_MATCHER: &str = "^run_command$";
const CALL_TIMEOUT_SECS: u64 = 10;

/// `entry` with the `PreToolUse` groups of the question hook, its command
/// `question`, and the call hook, its command `call`. Windows gets no tickets,
/// so no call hook either.
fn with_tool_hooks(mut entry: Value, question: String, call: String) -> Value {
    let group = |matcher: &str, command: String, timeout: u64| {
        json!({"matcher": matcher, "hooks": [{"type": "command",
            "command": command, "timeout": timeout}]})
    };
    let mut groups = vec![group(QUESTION_MATCHER, question, QUESTION_TIMEOUT_SECS)];
    if PLATFORM != Platform::Windows {
        groups.push(group(CALL_MATCHER, call, CALL_TIMEOUT_SECS));
    }
    if let Some(map) = entry.as_object_mut() {
        map.insert(QUESTION_EVENT.into(), json!(groups));
    }
    entry
}

pub struct AntigravitySettings {
    config: AntigravityConfig,
    lock: std::sync::Mutex<()>,
}

impl AntigravitySettings {
    pub fn new(config: &AntigravityConfig, executable: PathBuf) -> Self {
        config.set_helper(executable);
        Self {
            config: config.clone(),
            lock: std::sync::Mutex::new(()),
        }
    }

    pub fn installed(&self) -> bool {
        proof::SUPPORTED
            && (self.config.data_dir.is_dir()
                || self.config.cli_data_dir.is_dir()
                || self.enabled())
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled()
    }

    /// Whether the App's managed idle-wake sidecar is configured and on.
    pub fn wake_enabled(&self) -> bool {
        super::sidecar_settings::active(&self.config)
    }

    fn hooks_lock(&self) -> Result<std::fs::File, String> {
        let path = self
            .config
            .home
            .join(".agentworkforce/desktop/.antigravity-hooks.lock");
        crate::platform::fs::lock_exclusive_bounded(&path, super::LOCK_TIMEOUT)
            .map_err(|_| "Could not lock Antigravity hooks.".to_string())
    }

    /// Bring an already-installed managed entry up to date with the current
    /// helper path and event timeouts without re-enabling after an explicit Off.
    pub fn refresh(&self) -> Result<(), String> {
        let _held = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let _file_lock = self.hooks_lock()?;
        self.refresh_hooks()?;
        if self.enabled() && !super::sidecar_settings::opted_out(&self.config)? {
            super::sidecar_settings::enable(&self.config, false)?;
        }
        Ok(())
    }

    fn refresh_hooks(&self) -> Result<(), String> {
        if !proof::SUPPORTED || !helper_usable(PLATFORM, &self.config.helper()) {
            return Ok(());
        }
        let Some(Value::Object(mut root)) =
            document(&self.config).map_err(|_| "Could not read Antigravity hooks.")?
        else {
            return Ok(());
        };
        if !root.contains_key(HOOK_KEY) {
            return Ok(());
        }
        let expected = managed_for(&self.config);
        if root.get(HOOK_KEY) == Some(&expected) {
            return Ok(());
        }
        root.insert(HOOK_KEY.into(), expected);
        let bytes = serde_json::to_vec_pretty(&Value::Object(root))
            .map_err(|_| "Could not encode Antigravity hooks.")?;
        crate::platform::fs::write_atomic(&self.config.hooks_file(), &bytes)
            .map_err(|_| "Could not save Antigravity hooks.".into())
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        let _held = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let _file_lock = self.hooks_lock()?;
        if enabled {
            let was_enabled = self.enabled();
            self.set_hooks_enabled(true)?;
            if let Err(error) = super::sidecar_settings::enable(&self.config, true) {
                if !was_enabled {
                    if let Err(rollback_error) = self.set_hooks_enabled(false) {
                        return Err(format!(
                            "{error}; could not remove newly installed Antigravity hooks: {rollback_error}"
                        ));
                    }
                }
                return Err(error);
            }
            Ok(())
        } else {
            let sidecar = super::sidecar_settings::disable(&self.config);
            let hooks = self.set_hooks_enabled(false);
            sidecar.and(hooks)
        }
    }

    fn set_hooks_enabled(&self, enabled: bool) -> Result<(), String> {
        if enabled && !proof::SUPPORTED {
            return Err(proof::UNSUPPORTED.into());
        }
        if enabled && !helper_usable(PLATFORM, &self.config.helper()) {
            return Err(if PLATFORM == Platform::Windows {
                "Antigravity requires an absolute managed helper path without quotes or percent signs."
            } else {
                "Antigravity requires an absolute managed helper path."
            }
            .into());
        }
        let path = self.config.hooks_file();
        let mut root = match document(&self.config)
            .map_err(|_| "Could not read Antigravity hooks.")?
        {
            Some(Value::Object(map)) => map,
            Some(_) => {
                return Err(
                    "Antigravity's hooks.json is not a JSON object and was left unchanged.".into(),
                );
            }
            None => Map::new(),
        };
        if !enabled {
            let removed_current = root.remove(HOOK_KEY).is_some();
            let removed_legacy = root
                .get(LEGACY_DEV_HOOK_KEY)
                .is_some_and(matches_owned_legacy_dev_entry)
                && root.remove(LEGACY_DEV_HOOK_KEY).is_some();
            if !removed_current && !removed_legacy {
                return Ok(());
            }
            let bytes = serde_json::to_vec_pretty(&Value::Object(root))
                .map_err(|_| "Could not encode Antigravity hooks.")?;
            return crate::platform::fs::write_atomic(&path, &bytes)
                .map_err(|_| "Could not save Antigravity hooks.".into());
        }
        let expected = managed_for(&self.config);
        if root.get(HOOK_KEY) == Some(&expected) {
            return Ok(());
        }
        root.insert(HOOK_KEY.into(), expected);
        let bytes = serde_json::to_vec_pretty(&Value::Object(root))
            .map_err(|_| "Could not encode Antigravity hooks.")?;
        crate::platform::fs::create_private_dir_all(
            path.parent()
                .ok_or("Missing Antigravity config directory.")?,
        )
        .map_err(|_| "Could not open Antigravity config directory.")?;
        crate::platform::fs::write_atomic(&path, &bytes)
            .map_err(|_| "Could not save Antigravity hooks.".into())
    }
}

impl crate::relay::agents::SettingsExtension for AntigravitySettings {
    fn get(&self) -> Map<String, Value> {
        let mut settings = Map::new();
        if self.installed() {
            settings.insert(SETTING.into(), Value::Bool(self.enabled()));
        }
        settings
    }

    fn refuse(&self, key: &str, value: &Value) -> Option<String> {
        if key != SETTING {
            return None;
        }
        if !proof::SUPPORTED {
            return Some(proof::UNSUPPORTED.into());
        }
        (value.as_bool() == Some(true) && !self.installed())
            .then(|| "Antigravity has never run on this computer.".into())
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
        Some(self.set_enabled(enabled))
    }
}

fn managed_entry(executable: &Path) -> Value {
    with_tool_hooks(
        managed_entry_with_dev(executable, false, 10),
        hook_command(PLATFORM, executable, QUESTION_FLAG, false),
        hook_command(PLATFORM, executable, CALL_FLAG, false),
    )
}

fn managed_for(config: &AntigravityConfig) -> Value {
    managed_entry_for(&config.helper(), &config.build())
}

fn managed_entry_for(executable: &Path, build: &crate::relay::outbound::Build) -> Value {
    if matches!(build, crate::relay::outbound::Build::Production) {
        return managed_entry(executable);
    }
    let mut entry = Map::new();
    for (event, flag, timeout) in EVENTS {
        entry.insert(
            (*event).into(),
            json!([{"type": "command", "command": hook_command_for(PLATFORM, executable, flag, build), "timeout": timeout}]),
        );
    }
    with_tool_hooks(
        Value::Object(entry),
        hook_command_for(PLATFORM, executable, QUESTION_FLAG, build),
        hook_command_for(PLATFORM, executable, CALL_FLAG, build),
    )
}

fn managed_entry_with_dev(executable: &Path, legacy_dev: bool, stop_timeout: u64) -> Value {
    let mut entry = Map::new();
    for (event, flag, timeout) in EVENTS {
        let command = hook_command(PLATFORM, executable, flag, legacy_dev);
        let timeout = if *event == "Stop" {
            stop_timeout
        } else {
            *timeout
        };
        entry.insert(
            (*event).into(),
            json!([{"type": "command", "command": command, "timeout": timeout}]),
        );
    }
    Value::Object(entry)
}

/// The `hooks.json` command for one event. Antigravity runs it with
/// `sh -c` on macOS and Linux, where `exec` makes `language_server` the
/// helper's direct parent, and with `cmd /s /c "<command>"` on Windows,
/// where the quoted helper path is the program `cmd` starts.
pub(super) fn hook_command(
    platform: Platform,
    executable: &Path,
    flag: &str,
    legacy_dev: bool,
) -> String {
    let dev = if legacy_dev { " --dev" } else { "" };
    match platform {
        Platform::Windows => format!(
            "\"{}\" antigravity-hook --event {flag}{dev}",
            executable.to_string_lossy()
        ),
        _ => format!(
            "exec {} antigravity-hook --event {flag}{dev}",
            crate::relay::outbound::shell_quote(&executable.to_string_lossy()),
        ),
    }
}

fn hook_command_for(
    platform: Platform,
    executable: &Path,
    flag: &str,
    build: &crate::relay::outbound::Build,
) -> String {
    let base = hook_command(platform, executable, flag, false);
    match build {
        crate::relay::outbound::Build::Production => base,
        crate::relay::outbound::Build::Development => format!("{base} --dev"),
        crate::relay::outbound::Build::Profile(id) => format!("{base} --profile={id}"),
    }
}

/// Whether a helper path can go in the managed command: absolute, and on
/// Windows free of the characters `cmd` would read inside quotes (`%` for
/// variables) or that would end the quoting (`"`).
pub(super) fn helper_usable(platform: Platform, executable: &Path) -> bool {
    match platform {
        Platform::Windows => {
            let text = executable.to_string_lossy();
            let drive = text.as_bytes().get(1) == Some(&b':')
                && matches!(text.as_bytes().get(2), Some(b'\\' | b'/'));
            (drive || text.starts_with(r"\\")) && !text.contains(['"', '%'])
        }
        _ => executable.is_absolute(),
    }
}

fn matches_owned_legacy_dev_entry(entry: &Value) -> bool {
    let Some(helper) = managed_helper(entry) else {
        return false;
    };
    // Old Dev installs used 3600; accept the shorter managed shape as well.
    entry == &managed_entry_with_dev(&helper, true, 3600)
        || entry == &managed_entry_with_dev(&helper, true, 10)
}

pub(super) fn installed_state(config: &AntigravityConfig) -> io::Result<bool> {
    Ok(installed_entry(config)?.is_some())
}

/// The managed `hooks.json` entry, from one read of the file, when it is
/// installed for this core's helper.
fn installed_entry(config: &AntigravityConfig) -> io::Result<Option<Value>> {
    if !helper_usable(PLATFORM, &config.helper()) {
        return Ok(None);
    }
    let Some(Value::Object(mut root)) = document(config)? else {
        return Ok(None);
    };
    let Some(entry) = root.remove(HOOK_KEY) else {
        return Ok(None);
    };
    if is_entry(&entry, managed_for(config)) {
        return Ok(Some(entry));
    }
    let Some(helper) = managed_helper(&entry).filter(|p| helper_usable(PLATFORM, p)) else {
        return Ok(None);
    };
    let installed = same_helper_file(&helper, &config.helper())
        && is_entry(&entry, managed_entry_for(&helper, &config.build()));
    Ok(installed.then_some(entry))
}

/// Whether `entry` is the `managed` one, or that as builds before the call hook
/// wrote it. Its other hooks work the same, so an update must not turn them
/// off until the entry is written again.
fn is_entry(entry: &Value, mut managed: Value) -> bool {
    if *entry == managed {
        return true;
    }
    if let Some(groups) = managed[QUESTION_EVENT].as_array_mut() {
        groups.truncate(1);
    }
    *entry == managed
}

fn managed_helper(entry: &Value) -> Option<PathBuf> {
    helper_of(PLATFORM, entry["SessionStart"][0]["command"].as_str()?)
}

/// The helper path a managed command names.
fn helper_of(platform: Platform, command: &str) -> Option<PathBuf> {
    let helper = match platform {
        Platform::Windows => command.strip_prefix('"')?.split_once('"')?.0.to_owned(),
        _ => shell_words::split(command).ok()?.get(1)?.clone(),
    };
    (!helper.is_empty()).then(|| PathBuf::from(helper))
}

/// The managed command Antigravity runs for `flag` (`start`, `pre`, `post`
/// or `stop`), when the managed entry is installed for this core's helper.
pub(super) fn installed_command(config: &AntigravityConfig, flag: &str) -> Option<String> {
    let entry = installed_entry(config).ok()??;
    let command = if flag == QUESTION_FLAG {
        &entry[QUESTION_EVENT][0]["hooks"][0]["command"]
    } else if flag == CALL_FLAG {
        &entry[QUESTION_EVENT][1]["hooks"][0]["command"]
    } else {
        let (event, _, _) = EVENTS.iter().find(|(_, f, _)| *f == flag)?;
        &entry[*event][0]["command"]
    };
    command.as_str().map(str::to_owned)
}

fn same_helper_file(left: &Path, right: &Path) -> bool {
    left == right || same_file::is_same_file(left, right).unwrap_or(false)
}

fn document(config: &AntigravityConfig) -> io::Result<Option<Value>> {
    let path = config.hooks_file();
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !meta.file_type().is_file() {
        return Err(io::Error::other("Antigravity hooks path is not a file"));
    }
    let bytes = std::fs::read(&path)?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::other)
}

/// The ticket the managed helper process `pid` presents, when that is what it
/// was started to do (`antigravity-call --ticket=<id>`).
pub(super) fn ticket_of_helper(
    config: &AntigravityConfig,
    table: &dyn crate::relay::process::ProcessTable,
    pid: i32,
) -> Option<String> {
    let helper = config.helper();
    let exe = table.executable(pid)?;
    if !helper_usable(PLATFORM, &helper)
        || !same_helper_file(&exe, &helper)
        || !table.is_trusted_antigravity_helper(pid, &exe)
    {
        return None;
    }
    let args = table.arguments(pid);
    let build = build_argument(config);
    let (ticket, rest) = args.get(2..)?.split_first()?;
    (args[1] == call::SUBCOMMAND && rest.iter().eq(build.iter()))
        .then(|| call::ticket_argument(ticket).map(str::to_owned))
        .flatten()
}

/// How a managed command names the core's build, if it must.
pub(super) fn build_argument(config: &AntigravityConfig) -> Option<String> {
    match config.build() {
        crate::relay::outbound::Build::Production => None,
        crate::relay::outbound::Build::Development => Some("--dev".to_owned()),
        crate::relay::outbound::Build::Profile(id) => Some(format!("--profile={id}")),
    }
}

/// Confirm the peer calling `/antigravity/hook` is the managed helper running
/// `antigravity-hook --event <event>`.
pub(super) fn caller_is_hook(
    config: &AntigravityConfig,
    table: &dyn crate::relay::process::ProcessTable,
    pid: i32,
    event: &str,
) -> bool {
    let helper = config.helper();
    if !helper_usable(PLATFORM, &helper) {
        return false;
    }
    let Some(exe) = table.executable(pid) else {
        return false;
    };
    if !same_helper_file(&exe, &helper) || !table.is_trusted_antigravity_helper(pid, &exe) {
        return false;
    }
    let args = table.arguments(pid);
    let mut expected = vec![
        "antigravity-hook".to_owned(),
        "--event".to_owned(),
        event.to_owned(),
    ];
    expected.extend(build_argument(config));
    args.len() == expected.len() + 1 && args[1..] == expected[..]
}
