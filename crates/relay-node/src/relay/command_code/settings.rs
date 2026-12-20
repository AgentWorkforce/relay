//! Agent Relay's lifecycle hooks in Command Code's
//! `~/.commandcode/settings.json`.
use super::{CommandCodeConfig, HOOK_EVENTS, HOOK_SUBCOMMAND, HOOK_TIMEOUT_SECS, LABEL, SETTING};
use crate::relay::existing_session::platform;
use serde_json::{json, Map, Value};
use std::path::Path;

const FILE: &str = "~/.commandcode/settings.json";

/// Installs and removes the lifecycle hooks in Command Code's
/// `settings.json`. The file is the source of truth, so the setting reads
/// on exactly when a hook running this build's subcommand is there; entries
/// for other commands, and every other setting, are the person's and are
/// never touched.
pub struct CommandCodeSettings {
    config: CommandCodeConfig,
    command: String,
    lock: std::sync::Mutex<()>,
}

impl CommandCodeSettings {
    pub fn new(config: &CommandCodeConfig, command: String) -> CommandCodeSettings {
        CommandCodeSettings {
            config: config.clone(),
            command,
            lock: std::sync::Mutex::new(()),
        }
    }

    /// The hook command for `executable`.
    pub fn command_for(executable: &Path) -> String {
        format!(
            "{} {HOOK_SUBCOMMAND}",
            crate::relay::outbound::shell_quote(&executable.to_string_lossy())
        )
    }

    /// Command Code has run on this computer: its folder exists. The
    /// setting is offered only then. Never on Windows.
    fn installed(&self) -> bool {
        platform::SUPPORTED && self.config.home.is_dir()
    }

    /// Agent Relay's hook: `<relay binary> command-code-hook`, where the
    /// executable is one of ours by name. A command that merely ends with
    /// the subcommand's spelling is the person's own and is never removed.
    fn is_ours(command: &str) -> bool {
        crate::relay::devin::hook_command::is_ours_running(command, HOOK_SUBCOMMAND)
    }

    fn read_object(&self) -> Result<Map<String, Value>, String> {
        let bytes = match std::fs::read(self.config.settings_file()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(_) => return Err(format!("{FILE} cannot be read")),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Map::new());
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(object)) => Ok(object),
            _ => Err(format!(
                "{FILE} is not a JSON object, so it was left unchanged"
            )),
        }
    }

    fn our_commands(hooks: &Map<String, Value>) -> usize {
        hooks
            .values()
            .flat_map(|groups| groups.as_array().into_iter().flatten())
            .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
            .filter_map(|hook| hook["command"].as_str())
            .filter(|command| Self::is_ours(command))
            .count()
    }

    fn hook_enabled(&self) -> bool {
        self.read_object().ok().is_some_and(|object| {
            object
                .get("hooks")
                .and_then(Value::as_object)
                .is_some_and(|hooks| Self::our_commands(hooks) > 0)
        })
    }

    /// Removes this build's hooks from every event's groups, and any group
    /// or event left empty.
    fn take_out(object: &mut Map<String, Value>) {
        let Some(hooks) = object.get_mut("hooks").and_then(Value::as_object_mut) else {
            return;
        };
        let events: Vec<String> = hooks.keys().cloned().collect();
        for event in events {
            let Some(groups) = hooks.get_mut(&event).and_then(Value::as_array_mut) else {
                continue;
            };
            for group in groups.iter_mut() {
                if let Some(entries) = group["hooks"].as_array_mut() {
                    entries.retain(|hook| !hook["command"].as_str().is_some_and(Self::is_ours));
                }
            }
            groups.retain(|group| {
                group["hooks"]
                    .as_array()
                    .is_none_or(|entries| !entries.is_empty())
            });
            if groups.is_empty() {
                hooks.remove(&event);
            }
        }
        if hooks.is_empty() {
            object.remove("hooks");
        }
    }

    /// Installs this build's hook on each of `HOOK_EVENTS`, with no matcher:
    /// Command Code never runs a hook whose matcher is set at an event
    /// without a tool.
    fn install_into(&self, object: &mut Map<String, Value>) -> Result<(), String> {
        let hooks = object.entry("hooks").or_insert_with(|| json!({}));
        let Some(hooks) = hooks.as_object_mut() else {
            return Err(format!(
                "{FILE} has a hooks value that is not an object, so it was left unchanged"
            ));
        };
        for event in HOOK_EVENTS {
            let groups = hooks.entry(event).or_insert_with(|| json!([]));
            let Some(groups) = groups.as_array_mut() else {
                return Err(format!(
                    "{FILE} has a {event} value that is not a list, so it was left unchanged"
                ));
            };
            groups.push(json!({
                "hooks": [{"type": "command", "command": self.command,
                    "timeout": HOOK_TIMEOUT_SECS}],
            }));
        }
        Ok(())
    }

    /// Applies `enable` to `settings.json`, atomically through a backup so
    /// an interrupted write never leaves the file torn.
    fn edit(&self, enable: bool) -> Result<(), String> {
        let _held = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let original = self.read_object()?;
        let mut object = original.clone();
        Self::take_out(&mut object);
        if enable {
            self.install_into(&mut object)?;
        }
        if object == original {
            return Ok(());
        }
        let path = self.config.settings_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|_| "~/.commandcode cannot be created".to_string())?;
        }
        let existing = std::fs::read(&path).ok();
        let mut bytes =
            serde_json::to_vec_pretty(&Value::Object(object)).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        crate::relay::claude_settings::write_keeping_file(
            &crate::relay::claude_settings::resolve_symlinks(&path),
            existing.as_deref(),
            &bytes,
            ".relay-desktop-backup",
            0o600,
        )
        .map_err(|_| format!("{FILE} cannot be written"))
    }
}

/// Never turned on by default: where Command Code has run and the hooks are
/// off, the apps offer them (`command_code_direct_delivery` false), and
/// hooks already in place stay as they are.
impl crate::relay::agents::SettingsExtension for CommandCodeSettings {
    fn get(&self) -> Map<String, Value> {
        let mut settings = Map::new();
        if self.installed() {
            settings.insert(SETTING.into(), Value::Bool(self.hook_enabled()));
        }
        settings
    }

    fn refuse(&self, key: &str, value: &Value) -> Option<String> {
        if key != SETTING {
            return None;
        }
        if let Some(reason) = platform::unsupported(LABEL) {
            return Some(reason);
        }
        (value.as_bool() == Some(true) && !self.installed())
            .then(|| "Command Code has never run on this computer.".into())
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
        Some(self.edit(enabled))
    }
}
