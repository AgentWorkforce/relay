//! Hook event matching, command derivation, and JSON entry manipulation.

use super::{
    permissions, ClaudeSessionHookSettings, QUESTION_HOOK_TIMEOUT, QUESTION_SUBCOMMAND,
    QUESTION_TOOL, STOP_SUBCOMMAND, SUBCOMMAND,
};
use serde_json::{json, Map, Value};
use std::path::Path;

/// The hooks this extension installs, by Claude Code hook event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Event {
    /// The session start hook ([`SUBCOMMAND`]).
    Start,
    /// The coordination advisory Stop hook.
    Stop,
    /// The `AskUserQuestion` PreToolUse hook ([`QUESTION_SUBCOMMAND`]).
    Question,
}

impl Event {
    pub(super) const ALL: [Event; 3] = [Event::Start, Event::Question, Event::Stop];

    pub(super) fn key(self) -> &'static str {
        match self {
            Event::Start => "SessionStart",
            Event::Stop => "Stop",
            Event::Question => "PreToolUse",
        }
    }

    pub(super) fn subcommand(self) -> &'static str {
        match self {
            Event::Start => SUBCOMMAND,
            Event::Stop => STOP_SUBCOMMAND,
            Event::Question => QUESTION_SUBCOMMAND,
        }
    }
}

impl ClaudeSessionHookSettings {
    /// The question hook's command: this build's hook command running
    /// [`QUESTION_SUBCOMMAND`] with the same program and build marker.
    pub(super) fn question_command(&self) -> String {
        self.subcommand_for(QUESTION_SUBCOMMAND)
    }

    pub(super) fn stop_command(&self) -> String {
        self.subcommand_for(STOP_SUBCOMMAND)
    }

    fn subcommand_for(&self, subcommand: &str) -> String {
        let command = self.command.trim();
        let (_, body) = crate::relay::hook_owner::owner(command);
        match body.strip_suffix(SUBCOMMAND) {
            Some(program) => format!("{program}{subcommand}{}", &command[body.len()..]),
            None => format!("{command} {subcommand}"),
        }
    }

    /// Whether `value` holds either of this build's hooks. Its permission
    /// rules come and go with them; a rule alone may be the person's own.
    pub(super) fn holds_ours(&self, value: &Value) -> bool {
        Event::ALL.into_iter().any(|event| {
            value["hooks"][event.key()]
                .as_array()
                .is_some_and(|groups| !self.our_commands(groups, event).is_empty())
        })
    }

    /// `value` with this build's hook and its permission rules (the current
    /// ones and `added`) taken out.
    pub(super) fn without_ours(&self, value: &Value, added: &[String]) -> Value {
        let Some(mut object) = value.as_object().cloned() else {
            return value.clone();
        };
        self.remove_from(&mut object);
        let mut rules = self.rules();
        rules.extend(added.iter().cloned());
        permissions::take_out(&mut object, &rules);
        Value::Object(object)
    }

    /// This build's hook, in any version of the executable: Agent Relay,
    /// Agent Relay Dev (`--dev`) and each profile build (`--profile=<id>
    /// --socket <its session socket>`, matched by its id) keep their own
    /// (`hook_owner`). Agent Relay's slot is
    /// every unmarked hook, so it takes back one a profile build released
    /// before the marker wrote in its place (a legacy "Agent Relay Dev
    /// Helper" hook, say) as a displaced copy of its own, at `refresh`; a
    /// profile build never matches it, nor a hook naming another build's
    /// socket.
    pub(super) fn owned_command(&self, hook: &Value, event: Event) -> Option<String> {
        // The subcommand is the first argument in exec form. A user's
        // command may mention it elsewhere, such as in a label argument.
        let exec_body = if let Some(args) = hook.get("args") {
            if args.as_array()?.first()?.as_str()? != event.subcommand() {
                return None;
            }
            let program = crate::relay::outbound::shell_quote(hook["command"].as_str()?);
            Some(format!("{program} {}", event.subcommand()))
        } else {
            None
        };
        let command = crate::relay::hook_owner::command_text(hook)?;
        crate::relay::hook_owner::same_build(&command, &self.command, |body| {
            exec_body.as_ref().map_or_else(
                || body.ends_with(event.subcommand()),
                |exec_body| body == exec_body,
            )
        })
        .then_some(command)
    }

    /// This build's `event` hooks in `groups`, each as one line whichever
    /// form it was written in (`hook_owner::command_text`).
    pub(super) fn our_commands(&self, groups: &[Value], event: Event) -> Vec<String> {
        groups
            .iter()
            .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
            .filter_map(|hook| self.owned_command(hook, event))
            .collect()
    }

    /// Removes this build's `event` hooks from `groups`, and any group that
    /// held only them. Whether anything changed.
    pub(super) fn take_out(&self, groups: &mut Vec<Value>, event: Event) -> bool {
        let before = groups.clone();
        for group in groups.iter_mut() {
            if let Some(hooks) = group["hooks"].as_array_mut() {
                hooks.retain(|hook| self.owned_command(hook, event).is_none());
            }
        }
        groups.retain(|group| {
            group["hooks"]
                .as_array()
                .is_none_or(|hooks| !hooks.is_empty())
        });
        *groups != before
    }

    pub(super) fn entry_in(&self, event: Event, windows: bool) -> Value {
        let hook = crate::relay::hook_owner::claude_hook_entry;
        match event {
            Event::Stop => json!({"hooks": [hook(&self.stop_command(), 5, windows)]}),
            Event::Start => json!({"hooks": [hook(&self.command, 10, windows)]}),
            Event::Question => json!({
                "matcher": QUESTION_TOOL,
                "hooks": [hook(&self.question_command(), QUESTION_HOOK_TIMEOUT.as_secs(), windows)],
            }),
        }
    }

    pub(super) fn file_has_hook(&self, path: &Path) -> bool {
        self.read_object(path).is_ok_and(|object| {
            object
                .get("hooks")
                .and_then(|hooks| hooks.get("SessionStart"))
                .and_then(Value::as_array)
                .is_some_and(|groups| !self.our_commands(groups, Event::Start).is_empty())
        })
    }

    pub(super) fn hook_enabled(&self) -> bool {
        self.removal_targets()
            .iter()
            .any(|path| self.file_has_hook(path))
    }

    pub(super) fn shared_has_hook(&self) -> bool {
        self.install_targets()
            .iter()
            .any(|path| self.file_has_hook(path))
    }

    pub(super) fn install_into(
        &self,
        path: &Path,
        object: &mut Map<String, Value>,
        windows: bool,
    ) -> Result<(), String> {
        let hooks = object.entry("hooks").or_insert_with(|| json!({}));
        let Some(hooks) = hooks.as_object_mut() else {
            return Err(Self::fail(
                path,
                "has a hooks value that is not an object, so it was left unchanged",
            ));
        };
        // Both lists are checked before either changes, so a bad one
        // leaves the file as it was.
        for event in Event::ALL {
            if hooks
                .get(event.key())
                .is_some_and(|value| !value.is_array())
            {
                return Err(Self::fail(
                    path,
                    &format!(
                        "has a {} value that is not a list, so it was left unchanged",
                        event.key()
                    ),
                ));
            }
        }
        for event in Event::ALL {
            let list = hooks.entry(event.key()).or_insert_with(|| json!([]));
            let Some(groups) = list.as_array_mut() else {
                continue;
            };
            let entry = self.entry_in(event, windows);
            let current = groups.contains(&entry) && self.our_commands(groups, event).len() == 1;
            if !current {
                self.take_out(groups, event);
                groups.push(entry);
            }
        }
        Ok(())
    }

    pub(super) fn remove_from(&self, object: &mut Map<String, Value>) {
        let Some(hooks) = object.get_mut("hooks").and_then(Value::as_object_mut) else {
            return;
        };
        let mut changed = false;
        for event in Event::ALL {
            let Some(groups) = hooks.get_mut(event.key()).and_then(Value::as_array_mut) else {
                continue;
            };
            if !self.take_out(groups, event) {
                continue;
            }
            changed = true;
            if groups.is_empty() {
                hooks.remove(event.key());
            }
        }
        if changed && hooks.is_empty() {
            object.remove("hooks");
        }
    }
}
