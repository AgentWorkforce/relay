//! Devin lifecycle hook installation and `config.json` settings management.

use super::{
    hook_command, DevinConfig, HOOK_EVENTS, HOOK_SUBCOMMAND, QUESTION_EVENT, QUESTION_FLAG,
    QUESTION_GUARD, QUESTION_MATCHER, QUESTION_TIMEOUT_SECS,
};
use crate::relay::existing_session::platform;
use std::path::Path;

/// The store key and `settings.get`/`settings.set` name.
pub const SETTING: &str = "devin_direct_delivery";

/// How long a change to Devin's `config.json` waits for another Agent
/// Relay's (`DevinSettings::config_lock`).
#[cfg(not(test))]
const CONFIG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const CONFIG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// Devin's product name, as its harness descriptor gives it.
pub(super) const DEVIN: &str = crate::relay::harness::devin::DESCRIPTOR.label;

/// Installs and removes the lifecycle hooks in Devin's `config.json`. The
/// file is the source of truth, so the setting reads on exactly when a
/// hook running this build's subcommand is there; entries for other
/// commands are the user's and are never touched.
pub struct DevinSettings {
    config: DevinConfig,
    pub(super) command: String,
    lock: std::sync::Mutex<()>,
    /// Whether reclaim puts the question hook in where Devin has run and
    /// nobody turned Devin on (`Self::reclaim`). Off for a core `relay init`
    /// manages: it writes only to the tools the person chose (`--tools`).
    question_hook_unasked: bool,
}

impl DevinSettings {
    pub fn new(config: &DevinConfig, command: String) -> DevinSettings {
        DevinSettings {
            config: config.clone(),
            command,
            lock: std::sync::Mutex::new(()),
            question_hook_unasked: true,
        }
    }

    /// `unasked` false (a core `relay init` manages) leaves Devin's
    /// `config.json` alone until `devin_direct_delivery` is turned on, the
    /// way the other tools' hooks wait for theirs.
    pub fn with_question_hook_unasked(mut self, unasked: bool) -> DevinSettings {
        self.question_hook_unasked = unasked;
        self
    }

    /// The hook command for `executable`.
    pub fn command_for(executable: &Path) -> String {
        format!(
            "{} {HOOK_SUBCOMMAND}",
            crate::relay::outbound::shell_quote(&executable.to_string_lossy())
        )
    }

    /// Devin has run on this computer — its data directory exists, where
    /// sessions and the inbox live. The setting is offered only then, like
    /// the OpenCode plugin's; the configuration directory itself may not
    /// exist yet on an otherwise working install.
    /// Never on Windows, where Devin is not available, so the setting is
    /// not offered there.
    fn installed(&self) -> bool {
        platform::SUPPORTED && self.config.data_dir.is_dir()
    }

    /// Agent Relay's hook: `<relay binary> devin-hook`, where the executable
    /// is one of ours by name. A command that merely ends with the
    /// subcommand's spelling — `echo devin-hook`, a shell wrapper —
    /// is the user's own hook and is never removed.
    pub(super) fn is_ours(&self, command: &str) -> bool {
        hook_command::is_ours(command)
    }

    pub(super) fn read_object(&self) -> Result<serde_json::Map<String, serde_json::Value>, String> {
        let path = self.config.config_file();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(serde_json::Map::new())
            }
            Err(_) => return Err("~/.config/devin/config.json cannot be read".into()),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(serde_json::Map::new());
        }
        match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(object)) => Ok(object),
            _ => Err(
                "~/.config/devin/config.json is not a JSON object, so it was left unchanged".into(),
            ),
        }
    }

    /// Every command Devin runs at a hook boundary that is this build's,
    /// across all events, the question hook's included.
    fn our_commands<'a>(
        &self,
        hooks: &'a serde_json::Map<String, serde_json::Value>,
    ) -> Vec<&'a str> {
        hooks
            .values()
            .flat_map(|groups| groups.as_array().into_iter().flatten())
            .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
            .filter_map(|hook| hook["command"].as_str())
            .filter(|command| self.is_ours(command))
            .collect()
    }

    /// Whether this build's delivery hooks are in: a command of ours at one
    /// of `HOOK_EVENTS`. The question hook alone is not delivery, so it
    /// never reads the setting on.
    fn hook_enabled(&self) -> bool {
        self.read_object()
            .ok()
            .and_then(|object| {
                object
                    .get("hooks")
                    .and_then(serde_json::Value::as_object)
                    .map(|hooks| {
                        let delivery: serde_json::Map<String, serde_json::Value> = hooks
                            .iter()
                            .filter(|(event, _)| HOOK_EVENTS.contains(&event.as_str()))
                            .map(|(event, groups)| (event.clone(), groups.clone()))
                            .collect();
                        !self.our_commands(&delivery).is_empty()
                    })
            })
            .unwrap_or(false)
    }

    /// Removes this build's hooks from every event's groups, and any group
    /// or event left empty. Whether anything changed.
    fn take_out(&self, object: &mut serde_json::Map<String, serde_json::Value>) -> bool {
        let Some(hooks) = object
            .get_mut("hooks")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return false;
        };
        let mut changed = false;
        let events: Vec<String> = hooks.keys().cloned().collect();
        for event in events {
            let Some(groups) = hooks
                .get_mut(&event)
                .and_then(serde_json::Value::as_array_mut)
            else {
                continue;
            };
            for group in groups.iter_mut() {
                if let Some(entries) = group["hooks"].as_array_mut() {
                    let before = entries.len();
                    entries
                        .retain(|hook| !hook["command"].as_str().is_some_and(|c| self.is_ours(c)));
                    changed |= entries.len() != before;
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
        changed
    }

    /// Installs this build's hook on each of `HOOK_EVENTS`, after removing
    /// any stale copies, so exactly one runs per boundary.
    pub(super) fn install_into(
        &self,
        object: &mut serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        let hooks = object
            .entry("hooks")
            .or_insert_with(|| serde_json::json!({}));
        let Some(hooks) = hooks.as_object_mut() else {
            return Err(
                "~/.config/devin/config.json has a hooks value that is not an object, so it was left unchanged"
                    .into(),
            );
        };
        for event in HOOK_EVENTS {
            let groups = hooks.entry(event).or_insert_with(|| serde_json::json!([]));
            let Some(groups) = groups.as_array_mut() else {
                return Err(format!(
                    "~/.config/devin/config.json has a {event} value that is not a list, so it was left unchanged"
                ));
            };
            groups.push(serde_json::json!({
                "matcher": "",
                "hooks": [{"type": "command", "command": self.command, "timeout": 10}],
            }));
        }
        self.add_question_hook(hooks);
        Ok(())
    }

    /// Adds the question hook to `hooks`, after the person's own PreToolUse
    /// groups. A PreToolUse value that is one group (an object) or `null`
    /// is merged: the person's group is kept as the list's first. Any other
    /// value is left as it is, the other hooks still go in, and Devin asks
    /// its questions itself. Whether it was added.
    fn add_question_hook(&self, hooks: &mut serde_json::Map<String, serde_json::Value>) -> bool {
        let groups = hooks
            .entry(QUESTION_EVENT)
            .or_insert_with(|| serde_json::json!([]));
        match groups {
            serde_json::Value::Null => *groups = serde_json::json!([]),
            serde_json::Value::Object(_) => *groups = serde_json::json!([groups.take()]),
            _ => {}
        }
        let Some(groups) = groups.as_array_mut() else {
            crate::relay::diagnostics::write(format_args!(
                "relay: Devin's {QUESTION_EVENT} hooks are not a list or a group; its questions stay in Devin"
            ));
            return false;
        };
        groups.push(self.question_entry());
        true
    }

    /// Whether `group` is an Agent Relay question hook, this build's or
    /// another's (another Agent Relay on this computer, or an earlier
    /// build's plain `devin-hook` group): one runs, and another build's is
    /// never touched (`SettingsExtension::reclaim`).
    pub(super) fn is_a_question_hook(&self, group: &serde_json::Value) -> bool {
        group["matcher"] == QUESTION_MATCHER
            && group["hooks"].as_array().is_some_and(|hooks| {
                !hooks.is_empty()
                    && hooks
                        .iter()
                        .all(|hook| hook["command"].as_str().is_some_and(|c| self.is_ours(c)))
            })
    }

    /// The group the question hook is: `ask_user_question` alone, with a
    /// longer timeout.
    pub(super) fn question_entry(&self) -> serde_json::Value {
        serde_json::json!({
            "matcher": QUESTION_MATCHER,
            "hooks": [{"type": "command", "command": format!("{} {QUESTION_FLAG} {QUESTION_GUARD}", self.command),
                "timeout": QUESTION_TIMEOUT_SECS}],
        })
    }

    /// Whether no Agent Relay question hook is in `config.json` where one
    /// could go: no `hooks`, or a `hooks` object whose PreToolUse is absent,
    /// `null`, one group or a list without one (`is_a_question_hook`: any
    /// build's counts, so two builds never take turns rewriting it). Brought
    /// up to date by [`Self::reclaim`], whether or not the delivery hooks are
    /// on.
    pub(super) fn missing_question_hook(&self) -> bool {
        self.read_object().ok().is_some_and(|object| {
            let hooks = match object.get("hooks") {
                None => return true,
                Some(serde_json::Value::Object(hooks)) => hooks,
                Some(_) => return false,
            };
            match hooks.get(QUESTION_EVENT) {
                None | Some(serde_json::Value::Null | serde_json::Value::Object(_)) => true,
                Some(serde_json::Value::Array(groups)) => {
                    // None, or copies a profile build used to add on each
                    // refresh: brought back to one.
                    groups
                        .iter()
                        .filter(|group| self.is_a_question_hook(group))
                        .count()
                        != 1
                }
                Some(_) => false,
            }
        })
    }

    /// Applies `enable` to `config.json`, atomically through a backup so an
    /// interrupted write never leaves the file torn.
    ///
    /// The question hook stays when the delivery hooks are turned off: it
    /// only asks, and a question whose answer could not reach its session
    /// is asked in Devin as usual (`Core::answer_reaches`). A core `relay
    /// init` manages takes it out with them, so `relay init --uninstall`
    /// leaves no hook of its own behind.
    fn edit(&self, enable: bool) -> Result<(), String> {
        let _held = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let _file = self.config_lock()?;
        let mut object = self.read_object()?;
        self.take_out(&mut object);
        if enable {
            self.install_into(&mut object)?;
        } else if self.question_hook_unasked {
            if let Some(hooks) = object
                .entry("hooks")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
            {
                self.add_question_hook(hooks);
            }
        }
        self.write_object(&object)
    }

    /// Adds only the question hook to `config.json`: every other hook, the
    /// person's own and this build's, stays where it is.
    pub(super) fn add_question_hook_to_file(&self) -> Result<(), String> {
        let _held = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let _file = self.config_lock()?;
        // Read again under the lock: another Agent Relay may have put its
        // question hook in, or turned its hooks on, since the check.
        if !self.missing_question_hook() {
            return Ok(());
        }
        // Delivery may have been turned off since reclaim looked; on a core
        // `relay init` manages, the question hook then stays out.
        if !self.question_hook_unasked && !self.hook_enabled() {
            return Ok(());
        }
        let mut object = self.read_object()?;
        let Some(hooks) = object
            .entry("hooks")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
        else {
            return Ok(());
        };
        // Copies beyond the first come out; one goes in when none is left.
        let mut kept = false;
        if let Some(groups) = hooks
            .get_mut(QUESTION_EVENT)
            .and_then(serde_json::Value::as_array_mut)
        {
            groups.retain(|group| {
                if !self.is_a_question_hook(group) {
                    return true;
                }
                !std::mem::replace(&mut kept, true)
            });
        }
        if !kept && !self.add_question_hook(hooks) {
            return Ok(());
        }
        self.write_object(&object)
    }

    /// The lock every Agent Relay on this computer holds across its whole
    /// read, change and write of Devin's `config.json`, so one build's write
    /// never replaces another's with a stale copy.
    pub(super) fn config_lock(&self) -> Result<std::fs::File, String> {
        crate::platform::fs::lock_exclusive_bounded(
            &self
                .config
                .home
                .join(".agentworkforce/desktop/.devin-config.lock"),
            CONFIG_LOCK_WAIT,
        )
        .map_err(|_| "~/.config/devin/config.json is being changed; try again".to_string())
    }

    /// Writes `object` to `config.json`, atomically through a backup so an
    /// interrupted write never leaves the file torn.
    fn write_object(
        &self,
        object: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        let path = self.config.config_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|_| "~/.config/devin cannot be created".to_string())?;
        }
        let existing = std::fs::read(&path).ok();
        let mut bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(object.clone()))
            .map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        crate::relay::claude_settings::write_keeping_file(
            &crate::relay::claude_settings::resolve_symlinks(&path),
            existing.as_deref(),
            &bytes,
            ".relay-desktop-backup",
            0o600,
        )
        .map_err(|_| "~/.config/devin/config.json cannot be written".to_string())
    }
}

/// Never turned on by default: where Devin has run and the delivery hooks
/// are off, the apps offer them in Sessions (`devin_direct_delivery`
/// false), and hooks already in place stay as they are. The question hook
/// is not delivery and is not this setting (`DevinSettings::reclaim`).
impl crate::relay::agents::SettingsExtension for DevinSettings {
    fn get(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut settings = serde_json::Map::new();
        if self.installed() {
            settings.insert(SETTING.into(), serde_json::Value::Bool(self.hook_enabled()));
        }
        settings
    }

    fn refuse(&self, key: &str, value: &serde_json::Value) -> Option<String> {
        if key != SETTING {
            return None;
        }
        if let Some(reason) = platform::unsupported(DEVIN) {
            return Some(reason);
        }
        (value.as_bool() == Some(true) && !self.installed())
            .then(|| "Devin has never run on this computer.".into())
    }

    fn set(&self, key: &str, value: &serde_json::Value) -> Option<Result<(), String>> {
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

    /// The question hook goes in wherever Devin has run, with the delivery
    /// hooks on or off: Agent Relay hands a question over only from a
    /// session on the relay whose answer can reach it (delivery hooks on,
    /// or a Devin it spawned, answered through its ACP host). The rest are
    /// put back as they were, the person's own entries untouched. Delivery
    /// hooks turned off stay off.
    ///
    /// A core `relay init` manages writes it only while this build's
    /// delivery hooks are on: `relay init --tools` leaves a tool it did not
    /// select as it found it.
    fn reclaim(&self) {
        if self.installed()
            && platform::unsupported(DEVIN).is_none()
            && (self.question_hook_unasked || self.hook_enabled())
            && self.missing_question_hook()
        {
            let _ = self.add_question_hook_to_file();
        }
    }
}
