//! Installing, updating, and removing Agent Relay's Codex hook files and rules.

use super::{
    is_empty_hooks, without_empty, write_hooks, CodexStopHookSettings, BACKUP_SUFFIX,
    CONFIG_CREATED, EVENTS, HOOK_TIMEOUT_SECS, QUESTION_EVENT, QUESTION_MATCHER,
    QUESTION_TIMEOUT_SECS, RULES_HEADER, RULES_NAMES, SUBCOMMAND,
};
use crate::relay::codex::stop_hook::SandboxRules;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

struct RulesScan {
    current: Option<PathBuf>,
    ours: Vec<PathBuf>,
    free: Option<PathBuf>,
}

impl CodexStopHookSettings {
    fn development(&self) -> bool {
        self.command.trim_end().ends_with(" --dev")
    }

    /// The names the sandbox rules may have, in order: `agent-relay.rules`,
    /// then `agent-relay-2.rules` and on when a file of the person's holds
    /// the name (`agent-relay-dev…` for Agent Relay Dev). A profile build
    /// has its own, `agent-relay.<id>.rules` then `agent-relay.<id>.2.rules`
    /// and on: an id has no `.`, so no build's names are another's, and a
    /// build rewrites or removes only rules files under its own names.
    pub(super) fn rules_files(&self) -> Vec<PathBuf> {
        let (stem, separator) = match crate::relay::hook_owner::owner(&self.command).0 {
            crate::relay::hook_owner::Owner::Development => ("agent-relay-dev".to_string(), '-'),
            crate::relay::hook_owner::Owner::Profile(id) => (format!("agent-relay.{id}"), '.'),
            _ => ("agent-relay".to_string(), '-'),
        };
        let folder = self.codex_home.join("rules");
        std::iter::once(folder.join(format!("{stem}.rules")))
            .chain((2..=RULES_NAMES).map(|n| folder.join(format!("{stem}{separator}{n}.rules"))))
            .collect()
    }

    fn config_file(&self) -> PathBuf {
        self.codex_home.join("config.toml")
    }

    fn config_marker(&self) -> Option<PathBuf> {
        let name = if self.development() {
            format!("{CONFIG_CREATED}.dev")
        } else {
            CONFIG_CREATED.to_string()
        };
        self.state_dir.as_ref().map(|dir| dir.join(name))
    }

    fn scan_rules_files(&self, text: &str) -> RulesScan {
        let mut scan = RulesScan {
            current: None,
            ours: Vec::new(),
            free: None,
        };
        for path in self.rules_files() {
            match std::fs::symlink_metadata(&path) {
                // Free only when nothing is there at all: a link, dangling
                // or not, is the person's and never replaced.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    scan.free.get_or_insert(path);
                    continue;
                }
                // Codex reads only a plain rules file, and Agent Relay
                // writes nothing else.
                Ok(metadata) if metadata.file_type().is_file() => {}
                _ => continue,
            }
            match std::fs::read_to_string(&path) {
                Ok(written) if written == text && scan.current.is_none() => {
                    scan.current = Some(path)
                }
                Ok(written) if written.starts_with(RULES_HEADER) => scan.ours.push(path),
                _ => {}
            }
        }
        scan
    }

    /// Writes the sandbox rules, unless they are already there as written.
    /// A file of that name that is not Agent Relay's is left alone.
    fn write_rules(&self) -> Result<(), String> {
        let Some(rules) = &self.sandbox else {
            return Ok(());
        };
        let rules = match &self.alias {
            Some(alias) => SandboxRules {
                probe: alias.acquire(crate::relay::probe_alias::User::Codex),
                socket: rules.socket.clone(),
            },
            None => rules.clone(),
        };
        let text = rules.text();
        // Agent Relay's own file, else the first free name: a file of the
        // person's is never rewritten, and never leaves the hook on without
        // the rules that let its replies out of the sandbox. Every other
        // file of Agent Relay's (an older build's rules, which may allow
        // more) goes.
        let mut scan = self.scan_rules_files(&text);
        let path = match scan.current {
            Some(path) => path,
            None => {
                let path = match scan.ours.first() {
                    Some(_) => scan.ours.remove(0),
                    None => scan.free.ok_or_else(|| {
                        "~/.codex/rules has no free name for Agent Relay's sandbox rules."
                            .to_string()
                    })?,
                };
                crate::relay::claude_settings::write_keeping_file(
                    &path,
                    None,
                    text.as_bytes(),
                    BACKUP_SUFFIX,
                    0o644,
                )
                .map_err(|_| "~/.codex/rules cannot be written.".to_string())?;
                path
            }
        };
        remove_stale_rules(scan.ours, &path)
    }

    /// Removes Agent Relay's rules file, and the `rules` folder when that
    /// leaves it empty.
    ///
    /// A rules file that cannot be removed is an error, so turning the hook
    /// off can be tried again once the folder is writable.
    fn remove_rules(&self) -> Result<(), String> {
        let mut removed = false;
        for path in self.rules_files() {
            // Agent Relay writes a plain file; a link is the person's.
            let ours = std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file())
                && std::fs::read_to_string(&path).is_ok_and(|text| text.starts_with(RULES_HEADER));
            if !ours {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    return Err(format!("~/.codex/rules/{name} cannot be removed."));
                }
            }
        }
        if removed {
            // Only an empty folder goes; anything else in it stays.
            let _ = std::fs::remove_dir(self.codex_home.join("rules"));
        }
        Ok(())
    }

    /// Removes `config.toml` when trusting the hook created it and nothing
    /// is in it now.
    fn tidy_config(&self) {
        let Some(marker) = self.config_marker() else {
            return;
        };
        if !marker.exists() {
            return;
        }
        let config = self.config_file();
        match std::fs::read_to_string(&config) {
            Ok(text) if text.trim().is_empty() => {
                if std::fs::remove_file(&config).is_ok() {
                    let _ = std::fs::remove_file(&marker);
                }
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {}
            // Gone already, or the person's own settings are in it now.
            _ => {
                let _ = std::fs::remove_file(&marker);
            }
        }
    }

    fn hooks_file(&self) -> PathBuf {
        self.codex_home.join("hooks.json")
    }

    /// Whether Codex has a home here: only then is there a session this
    /// hook could help.
    pub fn applies(&self) -> bool {
        self.codex_home.is_dir()
    }

    pub(super) fn read(&self) -> Result<Value, String> {
        match std::fs::read(self.hooks_file()) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| "~/.codex/hooks.json is not valid JSON.".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(_) => Err("~/.codex/hooks.json cannot be read.".into()),
        }
    }

    /// Writes `value` atomically, keeping the file's mode. With `backup`,
    /// the first time a copy of the file as the person had it goes beside
    /// it, so taking the hook out can put that back byte for byte; a file
    /// that already holds this hook is never the person's own copy.
    fn write(&self, value: &Value, backup: bool) -> Result<(), String> {
        let path = crate::relay::claude_settings::resolve_symlinks(&self.hooks_file());
        let existing = std::fs::read(&path).ok().filter(|existing| {
            backup
                && serde_json::from_slice::<Value>(existing)
                    .is_ok_and(|value| !self.holds_ours(&value))
        });
        let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        write_hooks(&path, existing.as_deref(), &bytes)
    }

    /// Whether `value` holds this build's hook for any event.
    fn holds_ours(&self, value: &Value) -> bool {
        value["hooks"].as_object().is_some_and(|hooks| {
            hooks.values().any(|groups| {
                groups
                    .as_array()
                    .is_some_and(|groups| !self.our_commands(groups).is_empty())
            })
        })
    }

    /// `value` with this build's hooks taken out, and each event they
    /// leave with no hooks; whether anything changed.
    fn without_ours(&self, mut value: Value) -> (Value, bool) {
        let mut changed = false;
        if let Some(hooks) = value["hooks"].as_object_mut() {
            for event in EVENTS {
                let Some(groups) = hooks.get_mut(event).and_then(Value::as_array_mut) else {
                    continue;
                };
                if self.take_out(groups) {
                    changed = true;
                    // An event left with no hooks is as if it were absent.
                    if groups.is_empty() {
                        hooks.remove(event);
                    }
                }
            }
        }
        (value, changed)
    }

    /// Whether `command` is this build's hook, in any version: Agent Relay,
    /// Agent Relay Dev (`--dev`) and each profile build (`--profile=<id>
    /// --socket <its session socket>`, matched by its id) have their own
    /// (`hook_owner`). Every unmarked hook
    /// is Agent Relay's slot, so one a profile build released before the
    /// marker wrote is taken back by Agent Relay and never by a profile.
    fn is_ours(&self, command: &str) -> bool {
        crate::relay::hook_owner::same_build(command, &self.command, |body| {
            body.contains(SUBCOMMAND)
        })
    }

    fn our_commands<'a>(&self, groups: &'a [Value]) -> Vec<&'a str> {
        groups
            .iter()
            .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
            .filter_map(|hook| hook["command"].as_str())
            .filter(|command| self.is_ours(command))
            .collect()
    }

    /// Removes this build's hooks from `groups`, and any group that held only
    /// them; others' hooks stay where they are. Whether anything changed.
    fn take_out(&self, groups: &mut Vec<Value>) -> bool {
        let before = groups.clone();
        for group in groups.iter_mut() {
            if let Some(hooks) = group["hooks"].as_array_mut() {
                hooks.retain(|hook| !hook["command"].as_str().is_some_and(|c| self.is_ours(c)));
            }
        }
        groups.retain(|group| {
            group["hooks"]
                .as_array()
                .is_none_or(|hooks| !hooks.is_empty())
        });
        *groups != before
    }

    /// The group the hook adds for `event`: its PreToolUse matcher covers the
    /// question tools and the managed Relay MCP join, with a longer timeout.
    pub(super) fn entry(&self, event: &str) -> Value {
        if event == QUESTION_EVENT {
            let server = self.mcp_server.replace('-', "[-_]");
            let matcher = format!("^({QUESTION_MATCHER}|mcp__{server}__join_relay)$");
            return json!({"matcher": matcher, "hooks": [{"type": "command",
                "command": self.command, "timeout": QUESTION_TIMEOUT_SECS}]});
        }
        json!({"hooks": [{"type": "command", "command": self.command, "timeout": HOOK_TIMEOUT_SECS}]})
    }

    /// Whether this build's hook is in the file, for either event: an
    /// older copy for Stop alone is on, and brought up to date.
    pub fn hook_enabled(&self) -> bool {
        self.read().is_ok_and(|value| {
            EVENTS.iter().any(|event| {
                value["hooks"][*event]
                    .as_array()
                    .is_some_and(|groups| !self.our_commands(groups).is_empty())
            })
        })
    }

    /// Whether every event holds this build's current hook, once.
    pub(super) fn current(&self) -> bool {
        self.read().is_ok_and(|value| {
            EVENTS.iter().all(|event| {
                value["hooks"][*event].as_array().is_some_and(|groups| {
                    groups.contains(&self.entry(event)) && self.our_commands(groups).len() == 1
                })
            })
        })
    }

    /// Adds the hook for each event as a group of its own, or brings an
    /// older copy up to date, and trusts it.
    pub(super) fn install(&self) -> Result<(), String> {
        let mut value = self.read()?;
        let Some(root) = value.as_object_mut() else {
            return Err("~/.codex/hooks.json is not a JSON object.".into());
        };
        let hooks = root.entry("hooks").or_insert_with(|| json!({}));
        let Some(hooks) = hooks.as_object_mut() else {
            return Err("~/.codex/hooks.json has a `hooks` that is not an object.".into());
        };
        let mut changed = false;
        for event in EVENTS {
            let entry = self.entry(event);
            let groups = hooks.entry(event).or_insert_with(|| json!([]));
            let Some(groups) = groups.as_array_mut() else {
                return Err(format!(
                    "~/.codex/hooks.json has a `{event}` that is not a list."
                ));
            };
            let current = groups.contains(&entry) && self.our_commands(groups).len() == 1;
            if !current {
                self.take_out(groups);
                groups.push(entry);
                changed = true;
            }
        }
        if changed {
            self.write(&value, true)?;
        }
        self.write_rules()?;
        let config_existed = std::fs::symlink_metadata(self.config_file()).is_ok();
        (self.trust)(&self.codex_home, &self.command)?;
        if !config_existed && self.config_file().exists() {
            self.record_config_created();
        }
        (self.live_refresh)(&self.codex_home, &self.command)?;
        Ok(())
    }

    fn record_config_created(&self) {
        let Some(marker) = self.config_marker() else {
            return;
        };
        if let Some(folder) = marker.parent() {
            let _ = crate::platform::fs::create_private_dir_all(folder);
        }
        let _ = std::fs::write(marker, b"");
    }

    /// Takes the hook out of `hooks.json`, its trust out of `config.toml`
    /// and the sandbox rules out of `rules`, leaving the Codex home as it
    /// was before the hook was added: a `hooks.json` the hook created is
    /// removed once it holds nothing else, the person's own is put back
    /// byte for byte when they have not changed it since, and only the
    /// trust entries for this hook are taken out.
    ///
    /// A `hooks.json` that cannot be read or parsed is an error, not an
    /// absent hook: the hook may still be in it, so nothing else is taken
    /// out and the setting stays on for another try.
    pub(super) fn remove(&self) -> Result<(), String> {
        if self.holds_ours(&self.read()?) {
            (self.untrust)(&self.codex_home, &self.command, &mut || {
                self.take_out_of_file()
            })?;
        }
        self.remove_rules()?;
        self.release_alias();
        self.tidy_config();
        Ok(())
    }

    /// Takes this build's hook out of `hooks.json`; see [`Self::remove`].
    fn take_out_of_file(&self) -> Result<(), String> {
        let (value, changed) = self.without_ours(self.read()?);
        if !changed {
            return Ok(());
        }
        let path = crate::relay::claude_settings::resolve_symlinks(&self.hooks_file());
        if let Some(restored) = self.restore_backup(&path, &value)? {
            return Ok(restored);
        }
        if is_empty_hooks(&value) {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err("~/.codex/hooks.json cannot be removed.".into()),
            };
        }
        self.write(&value, false)
    }

    /// Returns `Ok(Some(()))` when the backup was restored verbatim or when
    /// the person modified the file since backup (so `value` was written and
    /// the backup kept), or `Ok(None)` when the caller should remove an empty
    /// file or write `value`.
    fn restore_backup(&self, path: &Path, value: &Value) -> Result<Option<()>, String> {
        let mut backup = path.as_os_str().to_os_string();
        backup.push(BACKUP_SUFFIX);
        let backup = PathBuf::from(backup);
        let Ok(original) = std::fs::read(&backup) else {
            return Ok(None);
        };
        match serde_json::from_slice::<Value>(&original) {
            // The person's file as it was, unchanged since: it goes
            // back exactly, and the copy is no longer needed.
            Ok(saved)
                if !self.holds_ours(&saved) && without_empty(&saved) == without_empty(value) =>
            {
                write_hooks(path, None, &original)?;
                let _ = std::fs::remove_file(&backup);
                Ok(Some(()))
            }
            // An earlier build copied a file that already held this
            // hook: the copy has nothing the file does not.
            Ok(saved)
                if self.holds_ours(&saved) && self.without_ours(saved.clone()).0 == *value =>
            {
                let _ = std::fs::remove_file(&backup);
                Ok(None)
            }
            // The person changed the file since: theirs stays, and so
            // does the copy.
            _ => {
                self.write(value, false)?;
                Ok(Some(()))
            }
        }
    }
}

fn remove_stale_rules(ours: Vec<PathBuf>, keep: &Path) -> Result<(), String> {
    for stale in ours.into_iter().filter(|stale| stale.as_path() != keep) {
        match std::fs::remove_file(&stale) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(
                    "~/.codex/rules has an older Agent Relay rules file that cannot be removed."
                        .into(),
                );
            }
            _ => {}
        }
    }
    Ok(())
}
