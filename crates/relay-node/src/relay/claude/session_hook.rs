//! Agent Relay's optional Claude Code SessionStart hook.
//!
//! Michael's sessions stay off the relay until someone puts them on.
//! When the setting is on, each Claude login the desktop knows about
//! (`ClaudeSettings::login_settings`) gets one command hook. At session
//! start that command asks `GET /setup/status` with
//! `X-Agent-Relay-Observe: 1`, which reads status and does not apply the
//! agent-led defaults. When `session.registered` is false and sessions may
//! register themselves, it tells Claude to ask the person whether to put
//! the session on the relay, and under what name, and to `POST /register`
//! only if they say yes. The person sees a shorter notice. A session
//! already on the relay is reminded who it is there, how to reach peers
//! and the working norm ([`hosted_mcp::preamble`]); that says nothing to
//! the person, so it is given to automated runs too.
//! Only a session a person is typing in is told anything: a `claude -p`,
//! Agent SDK or structured pipe run (a flows step, cron, CI) has nobody to
//! answer, so the hook stays quiet there ([`has_person`]). When that setting is off, the nudge says so and does
//! not offer a command that would be refused. It never registers the
//! session, and it prints nothing when the status cannot be read.
//!
//! The hook is on by default after sign-in, preserving a saved Off choice.
//! Its join prompt is active only with selected-session sharing. It is installed only into shared
//! logins (`login_settings`). Turning it off, and a refresh while it is on,
//! also clear it from a watched login that has since been unshared
//! (`watched_logins`). A directory the desktop does not watch is left alone.
//!
//! With the hook come Claude Code permission rules ([`PermissionRules`],
//! in `permissions`) that let the session run this probe's self-limiting
//! session commands (`read`, `send`, `agents`, `whoami`,
//! `fetch-attachment`, `connect-send`) on this core's session socket without an approval
//! prompt, so it can read and answer a relayed message in Claude's default
//! permission mode. They go into and out of the same `settings.json` with
//! the hook. Taking the hook out leaves the file as the person had it: their
//! own copy (`.relay-desktop-backup`) goes back byte for byte when nothing
//! else changed, and a file Agent Relay created goes once it is empty.
//!
//! Beside it goes a PreToolUse hook for `AskUserQuestion`
//! ([`QUESTION_SUBCOMMAND`]), which hands a question to
//! `POST /claude/question` before Claude shows it: with question escalation
//! on, the question goes to the question inbox and the tool call is refused
//! with the reason; otherwise, or on any failure, the dialog is shown as
//! usual. It comes and goes with the SessionStart hook and the same build
//! marker, and Claude waits for it at most [`QUESTION_HOOK_TIMEOUT`].

use crate::relay::agents::SettingsExtension;
use crate::relay::claude::ClaudeConfig;
use crate::relay::claude_settings::{
    claude_settings_edit_lock, resolve_symlinks, write_keeping_file, ClaudeSettings,
};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

mod output;
#[cfg(test)]
mod permission_tests;
mod permissions;
mod rollback;
pub use output::{
    claude_ancestor, has_person, hook_output, is_hosted_chat, joining, nudge, question_hook_output,
    read_probe, read_status, registration_off, StatusRead, JOINING_FOR_PERSON, NUDGE_FOR_PERSON,
    OBSERVE_HEADER, OBSERVE_VALUE,
};
#[cfg(test)]
pub use permissions::covers;
pub use permissions::PermissionRules;
use rollback::store_planned;

/// Appended to a settings file's name for the one-time copy of the person's
/// own file.
const BACKUP_SUFFIX: &str = ".relay-desktop-backup";

/// The `settings.set` key this extension owns.
pub const SETTING: &str = "claude_session_hook";

/// The subcommand the hook runs; also how the hook is recognized as ours.
pub const SUBCOMMAND: &str = "claude-session-hook";
pub const STOP_SUBCOMMAND: &str = "claude-stop-hook";

/// The subcommand the `AskUserQuestion` PreToolUse hook runs; also how that
/// hook is recognized as ours.
pub const QUESTION_SUBCOMMAND: &str = "claude-question-hook";

/// How long Claude Code waits for the question hook (its `timeout`). The
/// route answers within `question::ROUTE_LIMIT`, well inside it, so Claude
/// never gives up on a hook whose question was sent.
pub const QUESTION_HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The tool the question hook matches.
const QUESTION_TOOL: &str = "AskUserQuestion";

/// The hooks this extension installs, by Claude Code hook event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    /// The session start hook ([`SUBCOMMAND`]).
    Start,
    /// The coordination advisory Stop hook.
    Stop,
    /// The `AskUserQuestion` PreToolUse hook ([`QUESTION_SUBCOMMAND`]).
    Question,
}

impl Event {
    const ALL: [Event; 3] = [Event::Start, Event::Question, Event::Stop];

    fn key(self) -> &'static str {
        match self {
            Event::Start => "SessionStart",
            Event::Stop => "Stop",
            Event::Question => "PreToolUse",
        }
    }

    fn subcommand(self) -> &'static str {
        match self {
            Event::Start => SUBCOMMAND,
            Event::Stop => STOP_SUBCOMMAND,
            Event::Question => QUESTION_SUBCOMMAND,
        }
    }
}

/// Claude Code 2.1.139 added the hook `args` field. `--version` reports its
/// release as `2.1.139 (Claude Code)`.
#[cfg(any(windows, test))]
fn predates_exec_form(output: &str) -> bool {
    let version = output.split_ascii_whitespace().next().unwrap_or_default();
    let mut parts = version.split('.').map(str::parse::<u32>);
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None)
            if (major, minor, patch) < (2, 1, 139)
    )
}

/// Installs and removes the hook. The files are the source of truth, so the
/// setting is on when any known login has this build's hook.
pub struct ClaudeSessionHookSettings {
    claude: ClaudeSettings,
    #[cfg(windows)]
    executable: Option<PathBuf>,
    command: String,
    /// The permission rules that come with the hook, and the core's data
    /// folder, which records the rules Agent Relay added.
    permissions: Option<(PermissionRules, PathBuf)>,
    /// The space-free link the rules name when the probe's path needs
    /// quoting (`probe_alias`), as the reply hints do.
    alias: Option<std::sync::Arc<crate::relay::probe_alias::ProbeAlias>>,
    /// The core's data folder, which keeps this build's On/Off choice
    /// (`hook_owner::Desired`).
    state_dir: Option<PathBuf>,
    lock: Mutex<()>,
}

impl ClaudeSessionHookSettings {
    pub fn new(claude: &ClaudeConfig, command: String) -> ClaudeSessionHookSettings {
        ClaudeSessionHookSettings {
            claude: ClaudeSettings::new(claude),
            #[cfg(windows)]
            executable: claude.executable.clone(),
            command,
            permissions: None,
            alias: None,
            state_dir: None,
            lock: Mutex::new(()),
        }
    }

    /// Also writes [`PermissionRules`] while the hook is on, recording the
    /// ones it adds in `state_dir` (the core's data folder).
    pub fn with_permission_rules(mut self, rules: PermissionRules, state_dir: PathBuf) -> Self {
        self.permissions = Some((rules, state_dir));
        self
    }

    /// Keeps this build's On/Off choice for the hook in `state_dir` (the
    /// core's data folder), so a hook another process took out comes back
    /// and one turned off stays off.
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.state_dir = Some(state_dir);
        self
    }

    /// Names the probe in the rules by `alias` when its path needs quoting.
    pub fn with_probe_alias(
        mut self,
        alias: std::sync::Arc<crate::relay::probe_alias::ProbeAlias>,
    ) -> Self {
        self.alias = Some(alias);
        self
    }

    /// The permission rules wanted with the hook; none without them. They
    /// name the probe as the hints do now: its link while that is kept.
    fn rules(&self) -> Vec<String> {
        self.permissions
            .as_ref()
            .map(|(rules, _)| match &self.alias {
                Some(alias) => PermissionRules {
                    probe: alias.probe(),
                    socket: rules.socket.clone(),
                }
                .rules(),
                None => rules.rules(),
            })
            .unwrap_or_default()
    }

    /// Turns the hook on or off, keeping the probe's link while its rules
    /// are in a file and letting it go once they are not.
    fn edit_with_alias(&self, enable: bool) -> Result<(), String> {
        use crate::relay::probe_alias::User;
        let Some(alias) = self.alias.as_ref().filter(|_| self.permissions.is_some()) else {
            return self.edit(enable);
        };
        if enable {
            alias.acquire(User::Claude);
        }
        let outcome = self.edit(enable);
        if !self.hook_enabled() {
            alias.release(User::Claude);
        }
        outcome
    }

    /// At an Agent Relay Dev start, which skips [`Self::refresh`]: keeps the
    /// probe's link while a hook's rules are on disk, so the hints name the
    /// same program the rules allow, and lets it go when the hook is off.
    pub fn reconcile_probe_alias(&self) {
        use crate::relay::probe_alias::User;
        let Some(alias) = self.alias.as_ref().filter(|_| self.permissions.is_some()) else {
            return;
        };
        let _guard = self.lock();
        if self.applies() && self.hook_enabled() {
            alias.acquire(User::Claude);
        } else {
            alias.release(User::Claude);
        }
    }

    /// The rules Agent Relay added, by file.
    fn added(&self) -> permissions::Added {
        self.permissions
            .as_ref()
            .map(|(_, dir)| permissions::Added::load(dir))
            .unwrap_or_default()
    }

    fn save_added(&self, added: &permissions::Added) -> Result<(), String> {
        match &self.permissions {
            Some((_, dir)) => added.save(dir),
            None => Ok(()),
        }
    }

    /// The shell command for `executable`, with `--dev` for Agent Relay Dev.
    pub fn command_for(executable: &Path, development: bool) -> String {
        let build = if development {
            crate::relay::outbound::Build::Development
        } else {
            crate::relay::outbound::Build::Production
        };
        Self::command_for_build(executable, &build, Path::new(""))
    }

    /// The shell command for `executable` in `build`, which serves the
    /// session socket `socket`: a profile build's names that socket
    /// (`hook_owner`).
    pub fn command_for_build(
        executable: &Path,
        build: &crate::relay::outbound::Build,
        socket: &Path,
    ) -> String {
        crate::relay::hook_owner::command(
            &crate::relay::outbound::shell_quote(&executable.to_string_lossy()),
            SUBCOMMAND,
            build,
            socket,
        )
    }

    /// The question hook's command: this build's hook command running
    /// [`QUESTION_SUBCOMMAND`] with the same program and build marker.
    fn question_command(&self) -> String {
        let command = self.command.trim();
        let (_, body) = crate::relay::hook_owner::owner(command);
        match body.strip_suffix(SUBCOMMAND) {
            Some(program) => format!("{program}{QUESTION_SUBCOMMAND}{}", &command[body.len()..]),
            None => format!("{command} {QUESTION_SUBCOMMAND}"),
        }
    }

    fn stop_command(&self) -> String {
        let command = self.command.trim();
        let (_, body) = crate::relay::hook_owner::owner(command);
        match body.strip_suffix(SUBCOMMAND) {
            Some(program) => format!("{program}{STOP_SUBCOMMAND}{}", &command[body.len()..]),
            None => format!("{command} {STOP_SUBCOMMAND}"),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// `settings.json` paths from `logins`, one per real file, skipping a
    /// login whose directory does not exist.
    fn paths_of(&self, logins: impl IntoIterator<Item = ClaudeSettings>) -> Vec<PathBuf> {
        let mut seen = std::collections::HashSet::new();
        logins
            .into_iter()
            .map(|login| login.user_settings)
            .filter(|path| {
                self.claude.dirs.settings_writable(path) && path.parent().is_some_and(Path::is_dir)
            })
            .filter(|path| {
                seen.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
            })
            .collect()
    }

    /// Shared logins the hook is installed into. An unshared default is
    /// left out, so turning a folder off stops new nudges there.
    fn install_targets(&self) -> Vec<PathBuf> {
        let Some(home) = self.claude.user_settings.parent() else {
            return Vec::new();
        };
        let include_default = self.claude.dirs.default_shared(home);
        self.paths_of(
            self.claude
                .login_settings()
                .into_iter()
                .filter(|login| include_default || login.user_settings.parent() != Some(home)),
        )
    }

    /// Every watched login, shared or not. Turning the hook off and
    /// reporting whether it is on use this, so a hook installed before a
    /// folder was unshared is not forgotten.
    fn removal_targets(&self) -> Vec<PathBuf> {
        self.paths_of(self.claude.watched_logins())
    }

    fn applies(&self) -> bool {
        !self.removal_targets().is_empty()
    }

    fn login_name(path: &Path) -> String {
        path.parent()
            .and_then(|dir| dir.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Claude".into())
    }

    fn fail(path: &Path, why: &str) -> String {
        format!("{}/settings.json {why}.", Self::login_name(path))
    }

    fn read_object(&self, path: &Path) -> Result<Map<String, Value>, String> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(_) => return Err(Self::fail(path, "cannot be read")),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Map::new());
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(object)) => Ok(object),
            Ok(_) => Err(Self::fail(
                path,
                "is not a JSON object, so it was left unchanged",
            )),
            Err(_) => Err(Self::fail(
                path,
                "is not valid JSON, so it was left unchanged",
            )),
        }
    }

    /// Writes `value`, the first time copying the file as it was beside it
    /// (`.relay-desktop-backup`). A file that already holds the hook is
    /// never the person's own copy.
    fn write(&self, path: &Path, value: &Value) -> Result<(), String> {
        self.claude.check_write_target(path)?;
        let path = resolve_symlinks(path);
        let existing = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(Self::fail(&path, "cannot be read")),
        };
        let existing = existing.filter(|bytes| {
            !serde_json::from_slice::<Value>(bytes).is_ok_and(|value| self.holds_ours(&value))
        });
        let mut bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        write_keeping_file(&path, existing.as_deref(), &bytes, BACKUP_SUFFIX, 0o600)
            .map_err(|_| Self::fail(&path, "cannot be written"))
    }

    /// Whether `value` holds either of this build's hooks. Its permission
    /// rules come and go with them; a rule alone may be the person's own.
    fn holds_ours(&self, value: &Value) -> bool {
        Event::ALL.into_iter().any(|event| {
            value["hooks"][event.key()]
                .as_array()
                .is_some_and(|groups| !self.our_commands(groups, event).is_empty())
        })
    }

    /// `value` with this build's hook and its permission rules (the current
    /// ones and `added`) taken out.
    fn without_ours(&self, value: &Value, added: &[String]) -> Value {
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
    fn owned_command(&self, hook: &Value, event: Event) -> Option<String> {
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
    fn our_commands(&self, groups: &[Value], event: Event) -> Vec<String> {
        groups
            .iter()
            .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
            .filter_map(|hook| self.owned_command(hook, event))
            .collect()
    }

    /// Removes this build's `event` hooks from `groups`, and any group that
    /// held only them. Whether anything changed.
    fn take_out(&self, groups: &mut Vec<Value>, event: Event) -> bool {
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

    fn use_exec_form(&self) -> bool {
        #[cfg(windows)]
        {
            use crate::relay::claude::{CommandRunner, RunOutcome, SystemRunner};

            if let Some(executable) = &self.executable {
                if let RunOutcome::Exited {
                    code: 0, stdout, ..
                } = SystemRunner::default().run(
                    executable,
                    &["--version".into()],
                    &[],
                    std::time::Duration::from_secs(3),
                ) {
                    return !predates_exec_form(&String::from_utf8_lossy(&stdout));
                }
            }
            // Desktop and SDK clients may be outside the configured CLI path.
            true
        }
        #[cfg(not(windows))]
        false
    }

    /// The hook as Claude Code runs it; with `exec` (Windows) in exec form
    /// (`hook_owner::claude_hook_entry`), which needs no shell.
    fn entry_in(&self, event: Event, exec: bool) -> Value {
        let hook = crate::relay::hook_owner::claude_hook_entry;
        match event {
            Event::Stop => json!({"hooks": [hook(&self.stop_command(), 5, exec)]}),
            Event::Start => json!({"hooks": [hook(&self.command, 10, exec)]}),
            Event::Question => json!({
                "matcher": QUESTION_TOOL,
                "hooks": [hook(&self.question_command(), QUESTION_HOOK_TIMEOUT.as_secs(), exec)],
            }),
        }
    }

    fn file_has_hook(&self, path: &Path) -> bool {
        self.read_object(path).is_ok_and(|object| {
            object
                .get("hooks")
                .and_then(|hooks| hooks.get("SessionStart"))
                .and_then(Value::as_array)
                .is_some_and(|groups| !self.our_commands(groups, Event::Start).is_empty())
        })
    }

    fn hook_enabled(&self) -> bool {
        self.removal_targets()
            .iter()
            .any(|path| self.file_has_hook(path))
    }

    fn shared_has_hook(&self) -> bool {
        self.install_targets()
            .iter()
            .any(|path| self.file_has_hook(path))
    }

    fn install_into(
        &self,
        path: &Path,
        object: &mut Map<String, Value>,
        exec: bool,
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
            let entry = self.entry_in(event, exec);
            let current = groups.contains(&entry) && self.our_commands(groups, event).len() == 1;
            if !current {
                self.take_out(groups, event);
                groups.push(entry);
            }
        }
        Ok(())
    }

    fn remove_from(&self, object: &mut Map<String, Value>) {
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

    /// Validates the shared logins before writing any. The settings lock is
    /// held for the whole edit, so a direct-delivery write cannot land
    /// between the read and the write. If a later login cannot be
    /// snapshotted or stored, the logins already written are restored.
    /// Turning the hook on with nowhere shared to put it does not remove
    /// leftovers. An unshared file that cannot be read is skipped, so it
    /// cannot block the shared logins.
    /// The logins an edit touches: every login holding the hook, plus, when
    /// turning it on, every shared login (`install`).
    fn edit_targets(
        &self,
        enable: bool,
        install: &std::collections::HashSet<PathBuf>,
    ) -> Result<Vec<PathBuf>, String> {
        if enable && install.is_empty() {
            return Err(if self.removal_targets().is_empty() {
                "No Claude Code login was found, so the hook was not changed.".into()
            } else {
                "No shared Claude Code login was found, so the hook was not turned on.".into()
            });
        }
        let mut targets = self.removal_targets();
        if enable {
            for path in install {
                if !targets.contains(path) {
                    targets.push(path.clone());
                }
            }
        }
        if targets.is_empty() {
            return Err("No Claude Code login was found, so the hook was not changed.".into());
        }
        Ok(targets)
    }

    /// Each target's settings after the edit, for the files it changes, and
    /// the rules Agent Relay will then have added to each.
    fn plan_edit(
        &self,
        enable: bool,
        install: &std::collections::HashSet<PathBuf>,
        targets: Vec<PathBuf>,
        added_before: &permissions::Added,
        exec: bool,
    ) -> Result<(Vec<(PathBuf, Value)>, permissions::Added), String> {
        let rules = self.rules();
        let mut added = added_before.clone();
        let mut planned = Vec::new();
        for path in targets {
            let shared = install.contains(&path);
            let mut object = match self.read_object(&path) {
                Ok(object) => object,
                Err(_) if !shared => continue,
                Err(error) => return Err(error),
            };
            let before = Value::Object(object.clone());
            if enable && shared {
                self.install_into(&path, &mut object, exec)?;
                if self.permissions.is_some() {
                    let owned = permissions::add(&mut object, &rules, added_before.of(&path))
                        .map_err(|why| Self::fail(&path, why))?;
                    added.set(&path, owned);
                }
            } else {
                self.remove_from(&mut object);
                permissions::take_out(&mut object, added_before.of(&path));
                added.set(&path, Vec::new());
            }
            let after = Value::Object(object);
            if after != before {
                planned.push((path, after));
            }
        }
        Ok((planned, added))
    }

    fn edit(&self, enable: bool) -> Result<(), String> {
        let exec = enable && self.use_exec_form();
        let _edit = claude_settings_edit_lock();
        let install: std::collections::HashSet<PathBuf> =
            self.install_targets().into_iter().collect();
        let targets = self.edit_targets(enable, &install)?;
        let added_before = self.added();
        let (planned, added) = self.plan_edit(enable, &install, targets, &added_before, exec)?;
        // While the files are written, the record names every rule that may
        // be in them, so none Agent Relay added is ever left unrecorded.
        if added != added_before {
            self.save_added(&added_before.union(&added))?;
        }
        // Copies of the person's files go only once every login is written:
        // a later login that fails rolls the earlier ones back, and they
        // still need their copy.
        let mut spent = Vec::new();
        let stored = store_planned(
            &planned,
            |path| self.snapshot(path),
            |path, value| self.store(path, value, added_before.of(path), &mut spent),
            |path, previous| self.restore(path, previous),
        );
        if stored.is_ok() {
            for backup in spent {
                let _ = std::fs::remove_file(backup);
            }
        }
        if added != added_before {
            let _ = self.save_added(if stored.is_ok() {
                &added
            } else {
                &added_before
            });
        }
        stored
    }

    /// Bytes of the resolved file before this edit changes it. `None` when
    /// there was no file, which a failed edit then removes again.
    fn snapshot(&self, path: &Path) -> Result<Option<Vec<u8>>, String> {
        let path = resolve_symlinks(path);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Self::fail(&path, "cannot be read")),
        }
    }

    fn restore(&self, path: &Path, previous: &Option<Vec<u8>>) -> Result<(), String> {
        self.claude.check_write_target(path)?;
        let path = resolve_symlinks(path);
        match previous {
            Some(bytes) => {
                let existing = std::fs::read(&path).ok();
                write_keeping_file(&path, existing.as_deref(), bytes, BACKUP_SUFFIX, 0o600)
                    .map_err(|_| Self::fail(&path, "cannot be restored"))
            }
            None => match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(Self::fail(&path, "cannot be restored")),
            },
        }
    }

    /// Writes `value`. Once the hook and its rules are out, the file goes
    /// back to how the person had it: their own copy (`.relay-desktop-backup`) is put back byte for byte when the
    /// file differs from it in nothing they set, and a file Agent Relay
    /// created (no copy) is removed once it is an empty object. A file the
    /// person changed since keeps their change, and the copy is kept. A
    /// file reached through a link is never removed: that would leave the
    /// link dangling. A copy no longer needed is added to `spent`, for the
    /// edit to remove once every login is written.
    fn store(
        &self,
        path: &Path,
        value: &Value,
        added: &[String],
        spent: &mut Vec<PathBuf>,
    ) -> Result<(), String> {
        if self.holds_ours(value) {
            return self.write(path, value);
        }
        let resolved = resolve_symlinks(path);
        let mut backup = resolved.clone().into_os_string();
        backup.push(BACKUP_SUFFIX);
        let backup = PathBuf::from(backup);
        let mut keep_file = false;
        if let Ok(original) = std::fs::read(&backup) {
            let normal = permissions::without_empty(value);
            match serde_json::from_slice::<Value>(&original) {
                Ok(saved)
                    if !self.holds_ours(&saved) && permissions::without_empty(&saved) == normal =>
                {
                    write_keeping_file(&resolved, None, &original, BACKUP_SUFFIX, 0o600)
                        .map_err(|_| Self::fail(&resolved, "cannot be restored"))?;
                    spent.push(backup);
                    return Ok(());
                }
                // An earlier build copied a file that already held the hook:
                // the copy has nothing the file does not.
                Ok(saved)
                    if self.holds_ours(&saved)
                        && permissions::without_empty(&self.without_ours(&saved, added))
                            == normal =>
                {
                    spent.push(backup.clone());
                }
                _ => keep_file = true,
            }
        }
        let linked = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
        if !keep_file && !linked && value.as_object().is_some_and(Map::is_empty) {
            return match std::fs::remove_file(&resolved) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(Self::fail(&resolved, "cannot be removed")),
            };
        }
        self.write(path, value)
    }

    /// This build's own On/Off choice for the hook.
    fn desired(&self) -> crate::relay::hook_owner::Desired {
        crate::relay::hook_owner::Desired::new(self.state_dir.as_deref(), SETTING, &self.command)
    }

    /// At core start: a hook the person turned on is brought up to date (a
    /// moved app runs a different executable), copied to a shared login
    /// added since, and put back when another process took out every copy.
    /// A copy left on a login that is no longer shared is removed. Before a
    /// choice was recorded, a hook no shared login has is off; off stays
    /// off, including a leftover on an unshared login.
    pub fn refresh(&self) {
        let _guard = self.lock();
        let wanted = self.desired().or_present(|| self.shared_has_hook());
        if wanted && !self.install_targets().is_empty() {
            let _ = self.edit_with_alias(true);
        } else if self.hook_enabled() {
            let _ = self.edit_with_alias(false);
        } else if let Some(alias) = &self.alias {
            // Off: a link left for its rules goes.
            alias.release(crate::relay::probe_alias::User::Claude);
        }
    }
}

impl SettingsExtension for ClaudeSessionHookSettings {
    /// [`Self::refresh`]: a displaced copy of this build's hook (a legacy
    /// unmarked one, for Agent Relay) is rewritten; it writes only files
    /// that change, and never another build's hook.
    fn reclaim(&self) {
        self.refresh();
    }

    fn default_on(&self) -> Vec<&'static str> {
        // Only shared logins count: with none there is nowhere to install
        // (the edit would fail every pass), and a stale copy on a login no
        // longer shared must not keep the hook off the shared ones, since
        // `refresh` removes that copy and would leave none.
        if !self.install_targets().is_empty()
            && self.desired().load().is_none()
            && !self.shared_has_hook()
        {
            vec![SETTING]
        } else {
            Vec::new()
        }
    }

    fn get(&self) -> Map<String, Value> {
        let _guard = self.lock();
        let mut values = Map::new();
        if self.applies() {
            values.insert(SETTING.into(), Value::Bool(self.hook_enabled()));
        }
        values
    }

    fn set(&self, key: &str, value: &Value) -> Option<Result<(), String>> {
        if key != SETTING {
            return None;
        }
        let Some(enabled) = value.as_bool() else {
            return Some(Err(format!("{SETTING} must be true or false.")));
        };
        let _guard = self.lock();
        let outcome = self.edit_with_alias(enabled);
        // Off is kept even when taking the copies out failed; On only once
        // the hook is in.
        if !enabled || outcome.is_ok() {
            self.desired().save(enabled);
        }
        Some(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::claude_dirs::ClaudeDirs;
    use crate::relay::hosted_mcp::{self, McpAccess};
    use serde_json::json;
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn settings(root: &Path) -> ClaudeSessionHookSettings {
        let config = ClaudeConfig {
            home: root.join(".claude"),
            executable: None,
            app_sessions: None,
            dirs: ClaudeDirs::default(),
        };
        ClaudeSessionHookSettings::new(
            &config,
            ClaudeSessionHookSettings::command_for(Path::new("/Apps/Agent Relay.app/probe"), false),
        )
    }

    #[test]
    fn development_hooks_leave_added_normal_login_settings_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let temp_path = std::fs::canonicalize(temp.path()).unwrap();
        let root = temp_path.join("Agent Relay.dev");
        let home = root.join("mcp/clients/.claude");
        let normal = temp_path.join("normal-claude");
        for dir in [&home, &normal] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(".claude.json"), "{}").unwrap();
            std::fs::write(dir.join("settings.json"), "{\"sentinel\":true}\n").unwrap();
        }
        let dirs = ClaudeDirs::development(&root);
        dirs.set_added(&[normal.to_string_lossy().into_owned()], &temp_path)
            .unwrap();
        let config = ClaudeConfig {
            home: home.clone(),
            executable: None,
            app_sessions: None,
            dirs,
        };
        let hooks = ClaudeSessionHookSettings::new(
            &config,
            ClaudeSessionHookSettings::command_for(Path::new("/private/dev/probe"), true),
        );
        assert_eq!(hooks.install_targets(), vec![home.join("settings.json")]);
        assert_eq!(hooks.removal_targets(), vec![home.join("settings.json")]);
        hooks.edit(true).unwrap();
        assert!(hooks.hook_enabled());
        hooks.refresh();
        hooks.edit(false).unwrap();
        assert!(!hooks.hook_enabled());
        assert!(hooks
            .write(&normal.join("settings.json"), &json!({}))
            .is_err());
        assert!(hooks.restore(&normal.join("settings.json"), &None).is_err());
        assert_eq!(
            std::fs::read(normal.join("settings.json")).unwrap(),
            b"{\"sentinel\":true}\n"
        );
        assert!(!normal.join("settings.json.relay-desktop-backup").exists());
    }

    fn open(on_relay: bool) -> StatusRead {
        StatusRead::Registered {
            on_relay,
            self_registration: true,
        }
    }

    fn login(root: &Path, name: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".claude.json"), "{}\n").unwrap();
    }

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn command(value: &Value) -> Vec<String> {
        value["hooks"]["SessionStart"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
            .filter_map(crate::relay::hook_owner::command_text)
            .collect()
    }

    fn processes(claude: &[&str], terminal: bool) -> crate::relay::process::FakeProcesses {
        use crate::relay::process::{FakeProcess, FakeProcesses};
        let table = FakeProcesses::default();
        table.insert(
            100,
            FakeProcess {
                parent: 1,
                arguments: claude.iter().map(|arg| arg.to_string()).collect(),
                has_terminal: terminal,
                ..FakeProcess::default()
            },
        );
        // Claude runs the hook command through a shell.
        table.insert(
            200,
            FakeProcess {
                parent: 100,
                arguments: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "agent-relay claude-session-hook".into(),
                ],
                ..FakeProcess::default()
            },
        );
        table
    }

    const APP: &str = "/Applications/Claude.app/Contents/MacOS/Claude";
    const APP_CLAUDE: &str = "/Users/me/Library/Application Support/Claude/claude-code/2.1.331/x/claude.app/Contents/MacOS/claude";

    /// A chat in Claude's desktop app, as macOS runs it: the app (10)
    /// starts `disclaimer` (20), which runs the app's own Claude Code (100)
    /// as a `stream-json` pipe with no terminal; Claude runs the hook (200)
    /// through a shell. `nested` adds a `claude -p` (300) the chat started
    /// from its Bash tool (250), with its hook (400).
    fn app_chat_processes(nested: bool) -> crate::relay::process::FakeProcesses {
        use crate::relay::process::{FakeProcess, FakeProcesses};
        let at = |parent: i32, executable: &str, arguments: &[&str]| FakeProcess {
            parent,
            uid: 501,
            executable: Some(executable.into()),
            arguments: arguments.iter().map(|arg| arg.to_string()).collect(),
            ..FakeProcess::default()
        };
        let table = FakeProcesses::default();
        table.insert(10, at(1, APP, &[APP]));
        table.insert(
            20,
            at(
                10,
                "/Applications/Claude.app/Contents/Helpers/disclaimer",
                &[],
            ),
        );
        let chat = [
            APP_CLAUDE,
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
        ];
        table.insert(100, at(20, APP_CLAUDE, &chat));
        let hook = ["/bin/sh", "-c", "agent-relay claude-session-hook"];
        table.insert(200, at(100, "/bin/sh", &hook));
        if nested {
            table.insert(250, at(100, "/bin/zsh", &["/bin/zsh", "-c", "claude -p x"]));
            table.insert(300, at(250, APP_CLAUDE, &[APP_CLAUDE, "-p", "x"]));
            table.insert(400, at(300, "/bin/sh", &hook));
        }
        table
    }

    fn app_session(
        pid: i32,
        entrypoint: &str,
        kind: &str,
    ) -> crate::relay::claude::TerminalSession {
        crate::relay::claude::TerminalSession {
            session_id: format!("7f2a4cab-5d9e-4e3a-9b8c-3c4d5e6f{pid:04}"),
            pid,
            socket_path: "/s".into(),
            peer_protocol: 1,
            proc_start: None,
            cwd: Some("/Users/me/project".into()),
            name: None,
            status: None,
            entrypoint: Some(entrypoint.into()),
            kind: Some(kind.into()),
            updated_at_ms: None,
            registry: None,
        }
    }

    fn sessions(
        sessions: Vec<crate::relay::claude::TerminalSession>,
    ) -> crate::relay::claude::Registry {
        crate::relay::claude::Registry {
            sessions,
            unreadable: Vec::new(),
        }
    }

    #[test]
    fn a_claude_desktop_app_chat_is_asked_like_a_terminal_session() {
        let table = app_chat_processes(false);
        // Its command line alone reads as automation...
        assert!(!has_person(&table, 200));
        let claude = claude_ancestor(&table, 200).expect("the app's Claude Code");
        assert_eq!(claude, 100);
        // ...but its registry entry and the app above it make it a chat.
        let chat = sessions(vec![app_session(100, "claude-desktop", "interactive")]);
        assert!(is_hosted_chat(&table, claude, &chat, 501));
        // Without its registry entry (or with another process's), it is
        // not recognized: the hook stays quiet as before.
        assert!(!is_hosted_chat(&table, claude, &sessions(Vec::new()), 501));
        let other = sessions(vec![app_session(101, "claude-desktop", "interactive")]);
        assert!(!is_hosted_chat(&table, claude, &other, 501));
        // An entry that is not the app's interactive chat stays automation.
        for (entrypoint, kind) in [("claude-desktop", "background"), ("sdk-cli", "interactive")] {
            let entry = sessions(vec![app_session(100, entrypoint, kind)]);
            assert!(
                !is_hosted_chat(&table, claude, &entry, 501),
                "{entrypoint} {kind}"
            );
        }
    }

    #[test]
    fn a_claude_run_a_desktop_app_chat_starts_stays_automation() {
        let table = app_chat_processes(true);
        assert_eq!(claude_ancestor(&table, 400), Some(300));
        assert!(!has_person(&table, 400));
        // The nested run inherits the chat's entrypoint, but the chat's own
        // session sits between it and the app.
        let both = sessions(vec![
            app_session(100, "claude-desktop", "interactive"),
            app_session(300, "claude-desktop", "interactive"),
        ]);
        assert!(!is_hosted_chat(&table, 300, &both, 501));
        // The chat itself is still recognized.
        assert!(is_hosted_chat(&table, 100, &both, 501));
    }

    #[test]
    fn only_a_session_with_a_person_is_asked() {
        assert!(has_person(&processes(&["claude"], true), 200));
        assert!(has_person(
            &processes(&["node", "/usr/local/bin/claude", "--resume", "abc"], true),
            200
        ));
        // npm installs run Anthropic's package under Node.
        assert!(has_person(
            &processes(
                &[
                    "node",
                    "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js"
                ],
                true
            ),
            200
        ));
        // A flows step, cron or CI run has nobody to answer.
        assert!(!has_person(
            &processes(&["claude", "-p", "do the task"], true),
            200
        ));
        assert!(!has_person(
            &processes(&["claude", "--print", "x"], true),
            200
        ));
        assert!(!has_person(
            &processes(&["claude", "--output-format", "stream-json"], true),
            200
        ));
        // Not attached to a terminal: piped, so no person is typing.
        assert!(!has_person(&processes(&["claude"], false), 200));
        // No Claude Code process above the hook: stay quiet.
        assert!(!has_person(&processes(&["bash"], true), 200));
        assert_eq!(
            claude_ancestor(&processes(&["claude"], true), 200),
            Some(100)
        );
    }

    #[test]
    fn npm_native_claude_is_found_by_its_executable() {
        // `npm i -g @anthropic-ai/claude-code` runs the native binary from
        // the package's `bin/claude.exe`, whatever its arguments say.
        let table = processes(&["claude-code-session"], true);
        let mut claude = table.process_record(100).unwrap();
        claude.executable =
            Some("/usr/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe".into());
        table.insert(100, claude.clone());
        assert_eq!(claude_ancestor(&table, 200), Some(100));
        assert!(has_person(&table, 200));
        // A `claude.exe` elsewhere is not Claude Code outside Windows.
        claude.executable = Some("/usr/local/bin/claude.exe".into());
        table.insert(100, claude);
        assert_eq!(
            claude_ancestor(&table, 200),
            if cfg!(windows) { Some(100) } else { None }
        );
    }

    #[test]
    fn automatic_activation_tells_claude_it_joins_without_asking() {
        let body = br#"{"ok":true,"data":{"auto_activate":true,"allow_self_registration":true,"session":{"registered":false,"auto_activates":true}}}"#;
        assert_eq!(read_status(200, body), StatusRead::Joining);
        // Activation on, but this session will not join (no workspace, or an
        // excluded folder): the usual guidance, not a promise to join.
        let skipped = br#"{"ok":true,"data":{"auto_activate":true,"allow_self_registration":true,"session":{"registered":false,"auto_activates":false}}}"#;
        assert!(matches!(
            read_status(200, skipped),
            StatusRead::Registered { .. }
        ));
        // Another build on this computer puts the chat on: its hook speaks,
        // and this one is silent rather than promising a second identity.
        let elsewhere = br#"{"ok":true,"data":{"auto_activate":true,"allow_self_registration":true,"session":{"registered":false,"auto_activates":false,"activated_elsewhere":true}}}"#;
        assert_eq!(read_status(200, elsewhere), StatusRead::Elsewhere);
        assert_eq!(
            hook_output(
                Some(StatusRead::Elsewhere),
                Path::new("/run/user/1000/agent-relay/relay.sock"),
                true,
                None
            ),
            json!({})
        );
        // Already on the relay: the identity reminder, whatever the setting.
        let on = br#"{"ok":true,"data":{"auto_activate":true,"session":{"registered":true,"name":"n","address":"n@m"}}}"#;
        assert!(matches!(read_status(200, on), StatusRead::OnRelay { .. }));
        let off = br#"{"ok":true,"data":{"auto_activate":false,"session":{"registered":false}}}"#;
        assert!(matches!(
            read_status(200, off),
            StatusRead::Registered { .. }
        ));

        let socket = Path::new("/run/user/1000/agent-relay/relay.sock");
        let out = hook_output(Some(StatusRead::Joining), socket, true, None);
        let text = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(out["systemMessage"], JOINING_FOR_PERSON);
        assert!(text.contains("Do not register it"), "{text}");
        assert!(!text.contains("ask the person whether"), "{text}");
        assert!(!text.contains("POST /register"), "{text}");
        assert!(text.contains(socket.to_str().unwrap()), "{text}");
        assert!(text.contains("/agents"), "{text}");
        assert!(text.contains("/send"), "{text}");
        assert_eq!(
            hook_output(Some(StatusRead::Joining), socket, false, None),
            json!({})
        );
    }

    #[test]
    fn joining_chats_get_conditional_owner_inbox_guidance() {
        let socket = Path::new("/tmp/relay.sock");
        for status in [
            StatusRead::Joining,
            open(false),
            StatusRead::Registered {
                on_relay: false,
                self_registration: false,
            },
        ] {
            let output = hook_output(Some(status), socket, true, None);
            let context = output["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(context.contains("After this session joins Agent Relay"));
            assert!(context.ends_with(hosted_mcp::OWNER_RULE_IF_AVAILABLE));
            assert!(!context.contains(hosted_mcp::OWNER_RULE));
            assert!(!output["systemMessage"]
                .as_str()
                .unwrap()
                .contains("ask_owner_question"));
        }
    }

    #[test]
    fn join_prompt_respects_sharing_policy_but_registered_preamble_remains() {
        let socket = Path::new("/tmp/relay.sock");
        for mode in ["selected", "all", "new"] {
            let body = json!({"data": {"sharing_mode": mode,
                "allow_self_registration": true, "session": {"registered": false}}});
            let status = read_status(200, &serde_json::to_vec(&body).unwrap());
            let output = hook_output(Some(status), socket, true, None);
            assert_eq!(output != json!({}), mode == "selected", "{mode}");
            let registered = json!({"data": {"sharing_mode": mode,
                "claude_prompt_to_join_allowed": false,
                "session": {"registered": true, "name":"api", "address":"api@desk"}}});
            let status = read_status(200, &serde_json::to_vec(&registered).unwrap());
            assert!(
                hook_output(Some(status), socket, true, None)["hookSpecificOutput"].is_object()
            );
        }
        let pending = json!({"data": {"sharing_mode":"selected",
            "claude_prompt_to_join_allowed":false, "session":{"registered":false}}});
        assert_eq!(
            hook_output(
                Some(read_status(200, &serde_json::to_vec(&pending).unwrap())),
                socket,
                true,
                None
            ),
            json!({})
        );
    }

    #[test]
    fn nudge_has_claude_ask_the_person_before_registering() {
        let socket = Path::new("/run/user/1000/agent-relay/relay.sock");
        let out = hook_output(Some(open(false)), socket, true, None);
        let text = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(out["systemMessage"], NUDGE_FOR_PERSON);
        assert!(
            text.contains("Do not put it on the relay on your own"),
            "{text}"
        );
        assert!(text.contains("ask the person whether"), "{text}");
        assert!(text.contains("Only if they say yes"), "{text}");
        let asked = text.find("ask the person").unwrap();
        let command = text.find("POST /register").unwrap();
        assert!(
            asked < command,
            "the question comes before the command: {text}"
        );
        assert!(!NUDGE_FOR_PERSON.contains("curl"), "{NUDGE_FOR_PERSON}");
        assert!(
            NUDGE_FOR_PERSON.contains("unless you say yes"),
            "{NUDGE_FOR_PERSON}"
        );
        assert!(text.contains("POST /register"), "{text}");
        assert!(text.contains(socket.to_str().unwrap()), "{text}");
        assert!(text.contains("does not register this session"), "{text}");
        assert!(!text.contains("auto_activate"), "{text}");
        assert!(out.get("decision").is_none());
        assert_eq!(hook_output(Some(open(true)), socket, true, None), json!({}));
        assert_eq!(hook_output(None, socket, true, None), json!({}));
        assert_eq!(
            hook_output(Some(open(false)), socket, false, None),
            json!({})
        );
        assert!(text.contains("\"mcp\":\"agent-relay-sessions\""), "{text}");
        let blocked = hook_output(
            Some(StatusRead::Registered {
                on_relay: false,
                self_registration: false,
            }),
            socket,
            true,
            None,
        );
        let blocked_agent = blocked["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            blocked_agent.contains("unless the person asks you to"),
            "{blocked_agent}"
        );
        assert!(!blocked_agent.contains("curl"), "{blocked_agent}");
        let blocked = blocked["systemMessage"].as_str().unwrap();
        assert!(
            blocked.contains("Let sessions put themselves on the relay"),
            "{blocked}"
        );
        assert!(!blocked.contains("curl"), "{blocked}");
        assert!(
            blocked.contains("does not register this session"),
            "{blocked}"
        );
    }

    #[test]
    fn a_session_on_the_relay_gets_the_preamble_for_its_access() {
        let socket = Path::new("/run/user/1000/agent-relay/relay.sock");
        let body = |mcp: &str| {
            format!(
                r#"{{"ok":true,"data":{{"session":{{"registered":true,"name":"api","address":"api@mac-1","mcp":"{mcp}"}}}}}}"#
            )
        };
        for (wire, access) in [
            ("declared", McpAccess::Declared),
            ("unknown", McpAccess::Unknown),
            ("socket_only", McpAccess::SocketOnly),
        ] {
            let status = read_status(200, body(wire).as_bytes());
            assert_eq!(
                status,
                StatusRead::OnRelay {
                    name: "api".into(),
                    address: "api@mac-1".into(),
                    link_address: "api@mac-1".into(),
                    mcp: access
                }
            );
            // Nothing for the person to answer, so automated runs get it too.
            for interactive in [true, false] {
                let out = hook_output(Some(status.clone()), socket, interactive, None);
                assert!(out.get("systemMessage").is_none());
                assert_eq!(
                    out["hookSpecificOutput"]["additionalContext"],
                    hosted_mcp::preamble("api", "api@mac-1", "api@mac-1", access, socket, None)
                );
            }
        }
    }

    #[test]
    fn status_reader_never_treats_a_failure_as_registered() {
        let ok = br#"{"ok":true,"data":{"session":{"registered":false}}}
"#;
        assert_eq!(read_status(200, ok), open(false));
        assert_eq!(
            read_status(
                200,
                br#"{"ok":true,"data":{"session":{"registered":true}}}"#
            ),
            open(true)
        );
        assert_eq!(
            read_status(
                200,
                br#"{"ok":true,"data":{"allow_self_registration":false,"session":{"registered":false}}}"#
            ),
            StatusRead::Registered {
                on_relay: false,
                self_registration: false
            }
        );
        assert_eq!(
            read_status(
                403,
                br#"{"ok":false,"error":{"code":"not_a_relay_session","message":"no"}}"#
            ),
            StatusRead::Again
        );
        assert_eq!(
            read_status(
                409,
                br#"{"ok":false,"error":{"code":"session_file_unreadable","message":"no"}}"#
            ),
            StatusRead::Again
        );
        assert_eq!(
            read_status(500, br#"{"ok":false,"error":{"code":"save_failed"}}"#),
            StatusRead::Unknown
        );
        assert_eq!(read_status(200, b"not-json"), StatusRead::Unknown);
    }

    #[test]
    fn offered_by_default_then_idempotent_and_removed_cleanly() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        login(root.path(), ".claude-work");
        login(root.path(), ".seclaude");
        let primary = root.path().join(".claude/settings.json");
        std::fs::write(
            &primary,
            r#"{"crossSessionInbound":"hold","hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo hi"}]}]}}
"#,
        )
        .unwrap();
        std::fs::write(
            root.path().join(".seclaude/settings.json"),
            "{\"untouched\":true}\n",
        )
        .unwrap();
        let settings = settings(root.path());
        assert_eq!(settings.get()[SETTING], false);
        assert_eq!(SettingsExtension::default_on(&settings), [SETTING]);
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));

        let installed = read(&primary);
        assert_eq!(installed["crossSessionInbound"], "hold");
        assert_eq!(
            installed["hooks"]["Stop"][0]["hooks"][0]["command"],
            "echo hi"
        );
        let ours = command(&installed);
        assert_eq!(
            ours,
            vec!["'/Apps/Agent Relay.app/probe' claude-session-hook"],
            "{installed}"
        );
        let work = read(&root.path().join(".claude-work/settings.json"));
        assert_eq!(command(&work), ours);
        assert_eq!(
            read(&root.path().join(".seclaude/settings.json")),
            json!({"untouched": true}),
            "a login outside .claude / .claude-* stays untouched until other_logins lists it"
        );
        let backup =
            std::fs::read(primary.with_file_name("settings.json.relay-desktop-backup")).unwrap();
        assert!(std::str::from_utf8(&backup)
            .unwrap()
            .contains("crossSessionInbound"));

        let bytes = std::fs::read(&primary).unwrap();
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert_eq!(
            std::fs::read(&primary).unwrap(),
            bytes,
            "a second install does not rewrite"
        );

        assert_eq!(settings.get()[SETTING], true);
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        let removed = read(&primary);
        assert_eq!(removed["crossSessionInbound"], "hold");
        assert!(removed["hooks"].get("SessionStart").is_none(), "{removed}");
        assert_eq!(
            removed["hooks"]["Stop"][0]["hooks"][0]["command"],
            "echo hi"
        );
        assert!(
            !root.path().join(".claude-work/settings.json").exists(),
            "a settings.json the hook created goes once it is empty"
        );
        // The person's own file came back byte for byte, and its copy went.
        assert_eq!(
            std::fs::read(&primary).unwrap(),
            b"{\"crossSessionInbound\":\"hold\",\"hooks\":{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"echo hi\"}]}]}}\n"
        );
        assert!(!primary
            .with_file_name("settings.json.relay-desktop-backup")
            .exists());
        assert_eq!(settings.get()[SETTING], false);
        let kept = std::fs::read(&primary).unwrap();
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert_eq!(std::fs::read(&primary).unwrap(), kept);
    }

    /// Each PreToolUse hook as (matcher, one-line command, timeout), the
    /// command read in either form (`hook_owner::command_text`).
    fn question_commands(value: &Value) -> Vec<(String, String, u64)> {
        value["hooks"]["PreToolUse"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|group| {
                let matcher = group["matcher"].as_str().unwrap_or("").to_string();
                group["hooks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(move |hook| {
                        (
                            matcher.clone(),
                            crate::relay::hook_owner::command_text(hook).unwrap_or_default(),
                            hook["timeout"].as_u64().unwrap_or(0),
                        )
                    })
            })
            .collect()
    }

    // customer-success #8/#4: Windows writes these hooks in exec form (no
    // shell; PowerShell cannot parse the one-line form). An older one-line
    // hook and the exec-form one are the same build's hook, read back as the
    // same command, and both are taken out, so a refresh migrates the old
    // entry instead of keeping a broken duplicate.
    #[test]
    fn one_line_and_exec_form_hooks_are_both_ours_and_both_taken_out() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        let settings = settings(root.path());
        for event in Event::ALL {
            let one_line = settings.entry_in(event, false);
            let exec = settings.entry_in(event, true);
            assert!(exec["hooks"][0]["args"].is_array(), "{exec}");
            assert_eq!(
                settings.our_commands(std::slice::from_ref(&one_line), event),
                settings.our_commands(std::slice::from_ref(&exec), event),
            );
            let mut groups = vec![one_line, exec];
            assert_eq!(settings.our_commands(&groups, event).len(), 2);
            assert!(settings.take_out(&mut groups, event));
            assert!(groups.is_empty());
        }
    }

    #[test]
    fn exec_form_hooks_preserve_other_programs_arguments_on_refresh() {
        let root = tempfile::tempdir().unwrap();
        let user_hook = json!({"hooks": [{
            "type": "command",
            "command": "python.exe",
            "args": ["audit.py", "--label", "review claude-session-hook"],
        }]});
        let settings = settings(root.path());
        let mut value = json!({"hooks": {"SessionStart": [user_hook.clone()]}});
        let path = root.path().join("settings.json");
        settings
            .install_into(&path, value.as_object_mut().unwrap(), false)
            .unwrap();
        assert_eq!(
            value["hooks"]["SessionStart"][1],
            settings.entry_in(Event::Start, false)
        );
        settings
            .install_into(&path, value.as_object_mut().unwrap(), true)
            .unwrap();
        assert_eq!(
            value["hooks"]["SessionStart"],
            json!([user_hook, settings.entry_in(Event::Start, true)])
        );
    }

    #[test]
    fn exec_form_version_check_preserves_known_older_clients() {
        assert!(predates_exec_form("2.1.138 (Claude Code)\r\n"));
        assert!(predates_exec_form("2.0.200 (Claude Code)"));
        assert!(!predates_exec_form("2.1.139 (Claude Code)"));
        assert!(!predates_exec_form("2.2.1 (Claude Code)"));
        assert!(!predates_exec_form(""));
    }

    // Review on question escalation (finding 4b): the Claude path needs a
    // PreToolUse hook for AskUserQuestion, installed with the SessionStart
    // hook, with the same build marker, and removed with it, leaving the
    // person's own PreToolUse hooks alone.
    #[test]
    fn start_question_and_stop_hooks_coexist_and_preserve_the_persons_hooks() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        let primary = root.path().join(".claude/settings.json");
        let own = json!({"hooks":[{"type":"command","command":"my-stop-hook"}]});
        std::fs::write(
            &primary,
            serde_json::to_vec(&json!({"hooks":{"Stop":[own.clone()]}})).unwrap(),
        )
        .unwrap();
        let settings = settings(root.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let installed = read(&primary);
        assert_eq!(installed["hooks"]["Stop"][0], own);
        for event in Event::ALL {
            assert_eq!(
                settings
                    .our_commands(installed["hooks"][event.key()].as_array().unwrap(), event)
                    .len(),
                1
            );
        }
        assert_eq!(installed["hooks"]["Stop"][1]["hooks"][0]["timeout"], 5);
        let before = std::fs::read(&primary).unwrap();
        settings.refresh();
        assert_eq!(std::fs::read(&primary).unwrap(), before);
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        let removed = read(&primary);
        assert_eq!(removed["hooks"]["Stop"], json!([own]));
        assert!(removed["hooks"]["PreToolUse"].is_null());
    }

    #[test]
    fn the_question_hook_comes_and_goes_with_the_session_hook() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        let primary = root.path().join(".claude/settings.json");
        let own = json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "lint"}]});
        std::fs::write(
            &primary,
            serde_json::to_vec(&json!({"hooks": {"PreToolUse": [own.clone()]}})).unwrap(),
        )
        .unwrap();
        let settings = settings(root.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let installed = read(&primary);
        assert_eq!(installed["hooks"]["PreToolUse"][0], own, "{installed}");
        assert_eq!(
            question_commands(&installed),
            vec![
                ("Bash".to_string(), "lint".to_string(), 0),
                (
                    "AskUserQuestion".to_string(),
                    "'/Apps/Agent Relay.app/probe' claude-question-hook".to_string(),
                    QUESTION_HOOK_TIMEOUT.as_secs()
                )
            ],
            "{installed}"
        );
        assert!(
            QUESTION_HOOK_TIMEOUT > crate::relay::question::ROUTE_LIMIT,
            "Claude waits for the hook longer than the route takes"
        );
        let bytes = std::fs::read(&primary).unwrap();
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert_eq!(std::fs::read(&primary).unwrap(), bytes, "idempotent");

        // A question hook taken out alone is put back at refresh.
        let mut value = read(&primary);
        value["hooks"]["PreToolUse"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        std::fs::write(&primary, serde_json::to_vec(&value).unwrap()).unwrap();
        settings.refresh();
        assert_eq!(question_commands(&read(&primary)).len(), 2);

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        let removed = read(&primary);
        assert_eq!(
            removed,
            json!({"hooks": {"PreToolUse": [own]}}),
            "{removed}"
        );
    }

    #[test]
    fn each_build_has_its_own_question_hook() {
        for (build, socket) in [
            (Build::Development, ""),
            (Build::Profile("acme".into()), "/run/acme/relay.sock"),
        ] {
            let hooks = ClaudeSessionHookSettings::new(
                &ClaudeConfig {
                    home: PathBuf::from("/nowhere/.claude"),
                    executable: None,
                    app_sessions: None,
                    dirs: ClaudeDirs::default(),
                },
                ClaudeSessionHookSettings::command_for_build(
                    Path::new("/p/probe"),
                    &build,
                    Path::new(socket),
                ),
            );
            let expected = crate::relay::hook_owner::command(
                "/p/probe",
                QUESTION_SUBCOMMAND,
                &build,
                Path::new(socket),
            );
            assert_eq!(hooks.question_command(), expected);
            let entry = json!({"command": expected});
            assert!(hooks.owned_command(&entry, Event::Question).is_some());
            assert!(hooks.owned_command(&entry, Event::Start).is_none());
            let production = json!({"command": "/p/probe claude-question-hook"});
            assert!(hooks.owned_command(&production, Event::Question).is_none());
        }
    }

    #[test]
    fn a_question_hook_answer_refuses_the_dialog_only_when_escalated() {
        let sent = json!({"ok": true, "data": {"escalated": true, "ref": "q1",
            "inbox": "triage", "reason": "Sent to @triage as q1."}});
        let out = question_hook_output(200, sent.to_string().as_bytes());
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            out["hookSpecificOutput"]["permissionDecisionReason"],
            "Sent to @triage as q1."
        );
        for (status, body) in [
            (
                200,
                json!({"ok": true, "data": {"escalated": false}}).to_string(),
            ),
            (
                200,
                json!({"ok": true, "data": {"escalated": false, "reason": "late"}}).to_string(),
            ),
            (
                404,
                json!({"ok": false, "data": {"escalated": true, "reason": "x"}}).to_string(),
            ),
            (200, "not json".into()),
        ] {
            assert_eq!(
                question_hook_output(status, body.as_bytes()),
                json!({}),
                "{body}"
            );
        }
    }

    #[test]
    fn an_older_copy_is_replaced_and_the_other_build_is_left() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        let dev = format!("/old/probe {SUBCOMMAND} --dev");
        let old = format!("/old/probe {SUBCOMMAND}");
        // The earlier `<probe> relay claude-session-hook` form is replaced too.
        let earlier = format!("/old/probe relay {SUBCOMMAND}");
        std::fs::write(
            root.path().join(".claude/settings.json"),
            serde_json::to_vec_pretty(&json!({
                "hooks": {"SessionStart": [
                    {"hooks": [
                        {"type": "command", "command": "echo theirs"},
                        {"type": "command", "command": old},
                        {"type": "command", "command": earlier},
                        {"type": "command", "command": dev}
                    ]}
                ]}
            }))
            .unwrap(),
        )
        .unwrap();
        let settings = settings(root.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let installed = read(&root.path().join(".claude/settings.json"));
        let commands = command(&installed);
        let has = |wanted: &str| commands.iter().any(|command| command == wanted);
        assert!(has("echo theirs"), "{commands:?}");
        assert!(has(&dev), "{commands:?}");
        assert!(!has(&earlier), "{commands:?}");
        assert_eq!(
            commands
                .iter()
                .filter(|c| c.contains(SUBCOMMAND) && !c.ends_with(" --dev"))
                .count(),
            1,
            "{commands:?}"
        );
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        let removed = read(&root.path().join(".claude/settings.json"));
        let left = command(&removed);
        assert_eq!(left, vec!["echo theirs", dev.as_str()]);
    }

    use crate::relay::outbound::Build;

    /// The four builds of the coexisting-build incident, each with its own
    /// executable and session socket.
    fn builds() -> Vec<(Build, &'static str, &'static str)> {
        vec![
            (
                Build::Production,
                "/Apps/Agent Relay.app/probe",
                "/run/agent-relay/relay.sock",
            ),
            (
                Build::Development,
                "/Apps/Agent Relay Dev.app/probe",
                "/run/agent-relay-dev/relay.sock",
            ),
            (
                Build::Profile("devaws".into()),
                "/Apps/Agent Relay Dev.app/Agent Relay Dev Helper",
                "/Users/a/Library/Application Support/com.agentrelay.desktop.devaws/run/relay.sock",
            ),
            (
                Build::Profile("acme".into()),
                "/Apps/Acme Relay.app/probe",
                "/run/agent-relay-acme/relay.sock",
            ),
        ]
    }

    fn hooks_for(
        root: &Path,
        build: &Build,
        executable: &str,
        socket: &str,
    ) -> ClaudeSessionHookSettings {
        let config = ClaudeConfig {
            home: root.join(".claude"),
            executable: None,
            app_sessions: None,
            dirs: ClaudeDirs::default(),
        };
        ClaudeSessionHookSettings::new(
            &config,
            ClaudeSessionHookSettings::command_for_build(
                Path::new(executable),
                build,
                Path::new(socket),
            ),
        )
    }

    fn write_hooks(path: &Path, commands: &[String]) {
        let hooks: Vec<Value> = commands
            .iter()
            .map(|c| json!({"type": "command", "command": c}))
            .collect();
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&json!({"hooks": {"SessionStart": [{"hooks": hooks}]}}))
                .unwrap(),
        )
        .unwrap();
    }

    // Install, refresh and remove for each of Agent Relay, Agent Relay Dev
    // and two profile builds, with every other build's hook in the file: a
    // build touches only its own.
    #[test]
    fn each_build_installs_refreshes_and_removes_only_its_own_hook() {
        let builds = builds();
        let older = |build: &Build, socket: &str| {
            ClaudeSessionHookSettings::command_for_build(
                Path::new("/old/probe"),
                build,
                Path::new(socket),
            )
        };
        for (i, (build, executable, socket)) in builds.iter().enumerate() {
            let root = tempfile::tempdir().unwrap();
            login(root.path(), ".claude");
            let path = root.path().join(".claude/settings.json");
            let others: Vec<String> = builds
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, (b, e, s))| {
                    ClaudeSessionHookSettings::command_for_build(Path::new(e), b, Path::new(s))
                })
                .collect();
            let hooks = hooks_for(root.path(), build, executable, socket);
            let ours = hooks.command.clone();

            // Install beside the others.
            write_hooks(&path, &others);
            assert_eq!(hooks.get()[SETTING], false, "{build:?}");
            assert_eq!(hooks.set(SETTING, &json!(true)), Some(Ok(())));
            let mut expected = others.clone();
            expected.push(ours.clone());
            assert_eq!(command(&read(&path)), expected, "{build:?}");

            // Refresh replaces an older copy of its own, nothing else.
            let mut stale = others.clone();
            stale.insert(1, older(build, socket));
            write_hooks(&path, &stale);
            assert_eq!(hooks.get()[SETTING], true, "{build:?}");
            hooks.refresh();
            assert_eq!(command(&read(&path)), expected, "{build:?}");
            hooks.refresh();
            assert_eq!(command(&read(&path)), expected, "{build:?}");

            // Remove takes only its own.
            assert_eq!(hooks.set(SETTING, &json!(false)), Some(Ok(())));
            assert_eq!(command(&read(&path)), others, "{build:?}");
            // With only the others there, a refresh changes nothing.
            let bytes = std::fs::read(&path).unwrap();
            hooks.refresh();
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{build:?}");
        }
    }

    // The incident: a profile build released before the marker wrote an
    // unmarked hook in Agent Relay's place. Agent Relay's refresh (on setup
    // and on the tick) takes its slot back; the profile build never touches
    // it, and a hook naming another profile build's socket stays.
    #[test]
    fn agent_relay_reclaims_a_legacy_unmarked_hook_and_a_profile_build_does_not() {
        let builds = builds();
        let legacy = format!(
            "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' {SUBCOMMAND}"
        );
        let (acme, acme_exe, acme_socket) = &builds[3];
        let acme_hook = ClaudeSessionHookSettings::command_for_build(
            Path::new(acme_exe),
            acme,
            Path::new(acme_socket),
        );
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        let path = root.path().join(".claude/settings.json");
        write_hooks(&path, &[legacy.clone(), acme_hook.clone()]);

        let (devaws, devaws_exe, devaws_socket) = &builds[2];
        let profile = hooks_for(root.path(), devaws, devaws_exe, devaws_socket);
        assert_eq!(profile.get()[SETTING], false);
        let bytes = std::fs::read(&path).unwrap();
        SettingsExtension::reclaim(&profile);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "a profile build leaves Agent Relay's slot"
        );

        let (production, exe, socket) = &builds[0];
        let agent_relay = hooks_for(root.path(), production, exe, socket);
        assert_eq!(
            agent_relay.get()[SETTING],
            true,
            "the unmarked hook is Agent Relay's slot"
        );
        SettingsExtension::reclaim(&agent_relay);
        assert_eq!(
            command(&read(&path)),
            vec![acme_hook.clone(), agent_relay.command.clone()]
        );
        // The profile build installing its own leaves Agent Relay's and
        // the other profile build's.
        assert_eq!(profile.set(SETTING, &json!(true)), Some(Ok(())));
        assert_eq!(
            command(&read(&path)),
            vec![
                acme_hook,
                agent_relay.command.clone(),
                profile.command.clone()
            ]
        );
        assert!(profile.command.ends_with(&format!(
            " {SUBCOMMAND} --profile=devaws --socket '{devaws_socket}'"
        )));
    }

    // Another process took every copy out of the settings: the build that
    // has the hook on puts it back on the next reclaim (and at the next
    // start), and a build whose hook was turned off leaves it off.
    #[test]
    fn a_hook_taken_out_comes_back_and_one_turned_off_stays_off() {
        for (build, executable, socket) in builds() {
            let root = tempfile::tempdir().unwrap();
            login(root.path(), ".claude");
            let path = root.path().join(".claude/settings.json");
            let app_data = root.path().join("app-data");
            let hooks =
                hooks_for(root.path(), &build, executable, socket).with_state_dir(app_data.clone());
            let ours = hooks.command.clone();
            assert_eq!(hooks.default_on(), vec![SETTING], "{build:?}");
            assert_eq!(hooks.set(SETTING, &json!(true)), Some(Ok(())));
            assert!(hooks.default_on().is_empty(), "{build:?}");

            write_hooks(&path, &[]);
            assert_eq!(hooks.get()[SETTING], false, "{build:?}");
            SettingsExtension::reclaim(&hooks);
            assert_eq!(command(&read(&path)), vec![ours.as_str()], "{build:?}");
            write_hooks(&path, &[]);
            let restarted =
                hooks_for(root.path(), &build, executable, socket).with_state_dir(app_data.clone());
            restarted.refresh();
            assert_eq!(command(&read(&path)), vec![ours.as_str()], "{build:?}");

            assert_eq!(hooks.set(SETTING, &json!(false)), Some(Ok(())));
            SettingsExtension::reclaim(&hooks);
            restarted.refresh();
            assert!(command(&read(&path)).is_empty(), "{build:?}");
            assert!(
                hooks.default_on().is_empty(),
                "an Off is not a default to turn on"
            );
        }
    }

    // A profile build's hook names its session socket, which can move (a
    // changed runtime folder, a path too long for a socket). Its hook
    // written for the old socket, marked or from before the id marker, is
    // still its own: refresh rewrites it in place, Off takes it out, and a
    // socket-only hook naming another socket stays.
    #[test]
    fn a_profile_build_keeps_its_hook_when_its_socket_moves() {
        let builds = builds();
        let (devaws, executable, socket) = &builds[2];
        let moved = "/tmp/agent-relay-devaws/relay.sock";
        let hooks = |root: &Path| hooks_for(root, devaws, executable, moved);
        let marked_old = ClaudeSessionHookSettings::command_for_build(
            Path::new(executable),
            devaws,
            Path::new(socket),
        );
        let current = hooks(Path::new("/")).command.clone();
        let socket_only = current.replace(" --profile=devaws", "");
        assert_ne!(socket_only, current);
        let socket_only_old = marked_old.replace(" --profile=devaws", "");
        for (old, ours) in [
            (marked_old.clone(), true),
            (socket_only.clone(), true),
            (socket_only_old, false),
        ] {
            let root = tempfile::tempdir().unwrap();
            login(root.path(), ".claude");
            let path = root.path().join(".claude/settings.json");
            write_hooks(&path, std::slice::from_ref(&old));
            let hooks = hooks(root.path());
            assert_eq!(hooks.get()[SETTING], ours, "{old}");
            hooks.refresh();
            if !ours {
                assert_eq!(command(&read(&path)), vec![old.as_str()]);
                continue;
            }
            assert_eq!(command(&read(&path)), vec![current.as_str()], "{old}");
            assert_eq!(hooks.set(SETTING, &json!(false)), Some(Ok(())));
            assert!(!path.exists() || command(&read(&path)).is_empty(), "{old}");
        }
    }

    #[test]
    fn a_bad_file_is_left_unchanged_and_blocks_the_other_login() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        login(root.path(), ".claude-work");
        std::fs::write(root.path().join(".claude/settings.json"), "{}\n").unwrap();
        std::fs::write(root.path().join(".claude-work/settings.json"), "[1]\n").unwrap();
        let settings = settings(root.path());
        let error = settings.set(SETTING, &json!(true)).unwrap().unwrap_err();
        assert!(error.contains("not a JSON object"), "{error}");
        assert_eq!(read(&root.path().join(".claude/settings.json")), json!({}));
        assert_eq!(
            std::fs::read(root.path().join(".claude-work/settings.json")).unwrap(),
            b"[1]\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_symlink_is_rewritten_at_its_target() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        let real = root.path().join("real.json");
        std::fs::write(&real, "{\"keep\":1}\n").unwrap();
        std::fs::remove_file(root.path().join(".claude/settings.json")).ok();
        symlink(&real, root.path().join(".claude/settings.json")).unwrap();
        let settings = settings(root.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert!(
            std::fs::symlink_metadata(root.path().join(".claude/settings.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(read(&real)["keep"], 1);
        assert_eq!(command(&read(&real)).len(), 1);
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert!(
            std::fs::symlink_metadata(root.path().join(".claude/settings.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let kept = read(&real);
        assert_eq!(kept["keep"], 1);
        assert!(kept.get("hooks").is_none(), "{kept}");
        assert!(real.exists());
    }

    #[test]
    fn turning_off_keeps_a_preexisting_empty_file() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        let path = root.path().join(".claude/settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let settings = settings(root.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert_eq!(read(&path), json!({}));
        assert!(path.is_file());
    }

    #[test]
    #[cfg(unix)]
    fn a_later_login_that_cannot_be_written_rolls_the_earlier_one_back() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        login(root.path(), ".claude-work");
        let work = root.path().join(".claude-work");
        let mut blocked = std::fs::metadata(&work).unwrap().permissions();
        blocked.set_mode(0o555);
        std::fs::set_permissions(&work, blocked).unwrap();
        struct ModeRestore<'a> {
            dir: &'a Path,
        }
        impl Drop for ModeRestore<'_> {
            fn drop(&mut self) {
                if let Ok(meta) = std::fs::metadata(self.dir) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o755);
                    let _ = std::fs::set_permissions(self.dir, perms);
                }
            }
        }
        let _restore = ModeRestore { dir: &work };
        let probe = work.join(".probe-write");
        if std::fs::File::create(&probe).is_ok() {
            return;
        }
        let settings = settings(root.path());
        let error = settings.set(SETTING, &json!(true)).unwrap().unwrap_err();
        assert!(error.contains("cannot be written"), "{error}");
        assert!(
            !root.path().join(".claude/settings.json").exists(),
            "the login written first is removed again"
        );
        assert!(!work.join("settings.json").exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_snapshot_failure_after_a_write_rolls_that_write_back() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        login(root.path(), ".claude-work");
        let first = root.path().join(".claude/settings.json");
        let second = root.path().join(".claude-work/settings.json");
        std::fs::write(&first, "{\"keep\":1}\n").unwrap();
        std::fs::write(&second, "{\"keep\":2}\n").unwrap();
        let mut blocked = std::fs::metadata(&second).unwrap().permissions();
        blocked.set_mode(0o000);
        std::fs::set_permissions(&second, blocked).unwrap();
        struct ModeRestore<'a> {
            file: &'a Path,
        }
        impl Drop for ModeRestore<'_> {
            fn drop(&mut self) {
                if let Ok(meta) = std::fs::metadata(self.file) {
                    let mut perms = meta.permissions();
                    perms.set_mode(0o644);
                    let _ = std::fs::set_permissions(self.file, perms);
                }
            }
        }
        let _restore = ModeRestore { file: &second };
        if std::fs::read(&second).is_ok() {
            return;
        }
        let mut open = std::fs::metadata(&second).unwrap().permissions();
        open.set_mode(0o644);
        std::fs::set_permissions(&second, open).unwrap();

        let settings = settings(root.path());
        let planned = vec![
            (first.clone(), json!({"keep": 1, "changed": true})),
            (second.clone(), json!({"keep": 2, "changed": true})),
        ];
        let error = store_planned(
            &planned,
            |path| settings.snapshot(path),
            |path, value| {
                let stored = settings.store(path, value, &[], &mut Vec::new());
                if stored.is_ok() && path == first {
                    let mut perms = std::fs::metadata(&second).unwrap().permissions();
                    perms.set_mode(0o000);
                    std::fs::set_permissions(&second, perms).unwrap();
                }
                stored
            },
            |path, previous| settings.restore(path, previous),
        )
        .unwrap_err();
        assert!(error.contains("cannot be read"), "{error}");
        assert_eq!(read(&first), json!({"keep": 1}));
        let mut open = std::fs::metadata(&second).unwrap().permissions();
        open.set_mode(0o644);
        std::fs::set_permissions(&second, open).unwrap();
        assert_eq!(read(&second), json!({"keep": 2}));
    }

    #[test]
    fn refresh_copies_an_enabled_hook_to_a_new_login_and_leaves_off_alone() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        let settings = settings(root.path());
        settings.refresh();
        assert!(!root.path().join(".claude/settings.json").exists());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        login(root.path(), ".claude-work");
        settings.refresh();
        assert_eq!(
            command(&read(&root.path().join(".claude-work/settings.json"))).len(),
            1
        );
    }

    #[test]
    fn absent_without_a_login_directory() {
        let root = tempfile::tempdir().unwrap();
        let settings = settings(root.path());
        assert!(settings.get().is_empty());
        let error = settings.set(SETTING, &json!(true)).unwrap().unwrap_err();
        assert!(error.contains("No Claude Code login"), "{error}");
        assert!(!root.path().join(".claude").exists());
        assert_eq!(
            settings.set(SETTING, &json!("yes")),
            Some(Err(format!("{SETTING} must be true or false.")))
        );
        assert_eq!(settings.set("direct_delivery", &json!(true)), None);
    }

    #[test]
    fn login_settings_is_the_only_list_the_hook_uses() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        login(root.path(), ".claude-work");
        login(root.path(), ".seclaude");
        let config = ClaudeConfig {
            home: root.path().join(".claude"),
            executable: None,
            app_sessions: None,
            dirs: ClaudeDirs::default(),
        };
        let names: Vec<String> = ClaudeSettings::new(&config)
            .login_settings()
            .into_iter()
            .filter_map(|login| {
                login
                    .user_settings
                    .parent()
                    .and_then(|dir| dir.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .collect();
        assert_eq!(
            names,
            vec![".claude".to_string(), ".claude-work".to_string()]
        );
    }

    #[test]
    fn an_unshared_login_loses_a_hook_installed_while_it_was_shared() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        login(root.path(), ".claude-work");
        let relay = root.path().join("relay");
        std::fs::create_dir_all(&relay).unwrap();
        let record = relay.join(crate::relay::claude_dirs::FILE);
        let config = ClaudeConfig {
            home: root.path().join(".claude"),
            executable: None,
            app_sessions: None,
            dirs: ClaudeDirs {
                private_root: None,
                environment: Vec::new(),
                file: Some(record.clone()),
            },
        };
        let settings = ClaudeSessionHookSettings::new(
            &config,
            ClaudeSessionHookSettings::command_for(Path::new("/Apps/Agent Relay.app/probe"), false),
        );
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let primary = root.path().join(".claude/settings.json");
        let work = root.path().join(".claude-work/settings.json");
        assert_eq!(command(&read(&work)).len(), 1);
        let work_dir = root.path().join(".claude-work");
        std::fs::write(
            &record,
            serde_json::to_vec(&json!({
                "folders": { work_dir.to_str().unwrap(): { "shared": false } }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            settings.get()[SETTING],
            true,
            "a leftover hook on an unshared login still counts as on"
        );
        settings.refresh();
        assert!(
            !work.exists(),
            "refresh takes the hook out of a folder that is no longer shared"
        );
        assert_eq!(command(&read(&primary)).len(), 1);
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        // Both files were the hook's own: gone once it is out.
        assert!(!primary.exists());
        assert!(!work.exists());
        assert_eq!(settings.get()[SETTING], false);
    }

    #[test]
    fn turning_on_does_nothing_when_every_login_is_unshared() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        login(root.path(), ".claude-work");
        let relay = root.path().join("relay");
        std::fs::create_dir_all(&relay).unwrap();
        let record = relay.join(crate::relay::claude_dirs::FILE);
        let config = ClaudeConfig {
            home: root.path().join(".claude"),
            executable: None,
            app_sessions: None,
            dirs: ClaudeDirs {
                private_root: None,
                environment: Vec::new(),
                file: Some(record.clone()),
            },
        };
        let settings = ClaudeSessionHookSettings::new(
            &config,
            ClaudeSessionHookSettings::command_for(Path::new("/Apps/Agent Relay.app/probe"), false),
        );
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let primary = root.path().join(".claude/settings.json");
        let work = root.path().join(".claude-work/settings.json");
        let primary_bytes = std::fs::read(&primary).unwrap();
        let work_bytes = std::fs::read(&work).unwrap();
        std::fs::write(
            &record,
            serde_json::to_vec(&json!({
                "folders": {
                    root.path().join(".claude").to_str().unwrap(): { "shared": false },
                    root.path().join(".claude-work").to_str().unwrap(): { "shared": false }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let error = settings.set(SETTING, &json!(true)).unwrap().unwrap_err();
        assert!(error.contains("No shared Claude Code login"), "{error}");
        assert_eq!(std::fs::read(&primary).unwrap(), primary_bytes);
        assert_eq!(std::fs::read(&work).unwrap(), work_bytes);
        assert_eq!(settings.get()[SETTING], true);
    }

    #[test]
    fn an_unreadable_unshared_file_does_not_block_shared_logins() {
        let root = tempfile::tempdir().unwrap();
        login(root.path(), ".claude");
        login(root.path(), ".claude-work");
        let relay = root.path().join("relay");
        std::fs::create_dir_all(&relay).unwrap();
        let record = relay.join(crate::relay::claude_dirs::FILE);
        let config = ClaudeConfig {
            home: root.path().join(".claude"),
            executable: None,
            app_sessions: None,
            dirs: ClaudeDirs {
                private_root: None,
                environment: Vec::new(),
                file: Some(record.clone()),
            },
        };
        let settings = ClaudeSessionHookSettings::new(
            &config,
            ClaudeSessionHookSettings::command_for(Path::new("/Apps/Agent Relay.app/probe"), false),
        );
        let primary = root.path().join(".claude/settings.json");
        let work = root.path().join(".claude-work/settings.json");
        std::fs::write(&work, "not json").unwrap();
        std::fs::write(
            &record,
            serde_json::to_vec(&json!({
                "folders": {
                    root.path().join(".claude-work").to_str().unwrap(): { "shared": false }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert_eq!(command(&read(&primary)).len(), 1);
        assert_eq!(std::fs::read(&work).unwrap(), b"not json");
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert!(
            !primary.exists(),
            "the hook's own file goes once it is empty"
        );
        assert_eq!(std::fs::read(&work).unwrap(), b"not json");
        assert_eq!(settings.get()[SETTING], false);
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn a_renamed_session_is_named_as_it_is_now_but_links_its_registered_address() {
        let body = br#"{"ok":true,"data":{"session":{"registered":true,"name":"tan-man","address":"tan-man@mac-2","link_address":"claude-first@mac-1","mcp":"unknown"}}}"#;
        let socket = Path::new("/run/user/1000/agent-relay/relay.sock");
        let out = hook_output(Some(read_status(200, body)), socket, true, None);
        let text = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(text.contains("@tan-man (tan-man@mac-2)"), "{text}");
        assert!(
            text.contains("join_relay desktop_address=\"claude-first@mac-1\""),
            "{text}"
        );
        // An older core sends no link_address: its address is the registered one.
        let old = br#"{"ok":true,"data":{"session":{"registered":true,"name":"api","address":"api@mac-1"}}}"#;
        let out = hook_output(Some(read_status(200, old)), socket, true, None);
        let text = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            text.contains("join_relay desktop_address=\"api@mac-1\""),
            "{text}"
        );
    }

    #[test]
    fn registration_off_also_rechecks_whoami_but_the_person_does_not_read_it() {
        let probe = Path::new("/Users/me/.agentworkforce/desktop/bin/agent-relay-probe");
        let socket = Path::new("/Users/me/Library/Application Support/x/run/relay.sock");
        let off = StatusRead::Registered {
            on_relay: false,
            self_registration: false,
        };
        let out = hook_output(Some(off), socket, true, Some(probe));
        let text = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        let whoami = format!("{} whoami --socket '{}'", probe.display(), socket.display());
        assert!(text.contains(&whoami), "{text}");
        assert!(
            text.contains("Do not try to put this session on the relay"),
            "{text}"
        );
        assert!(
            !out["systemMessage"].as_str().unwrap().contains("whoami"),
            "{out}"
        );
    }

    #[test]
    fn nudge_checks_whoami_with_the_allowed_command_before_asking_again() {
        // The nudge is read once at SessionStart; another agent or Agent
        // Relay can register the session afterwards (2026-11-02).
        let probe = Path::new("/Users/me/.agentworkforce/desktop/bin/agent-relay-probe");
        let socket = Path::new("/Users/me/Library/Application Support/x/run/relay.sock");
        let rules = PermissionRules {
            probe: probe.into(),
            socket: socket.into(),
        }
        .rules();
        let unregistered = StatusRead::Registered {
            on_relay: false,
            self_registration: true,
        };
        let out = hook_output(Some(unregistered), socket, true, Some(probe));
        let text = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        let whoami = format!("{} whoami --socket '{}'", probe.display(), socket.display());
        assert!(text.contains(&whoami), "{text}");
        assert!(rules.iter().any(|rule| covers(rule, &whoami)));
        assert!(
            text.contains("do not ask and do not register it again"),
            "{text}"
        );
        let asked = text.find("ask the person").unwrap();
        let later = text.find(&whoami).unwrap();
        assert!(asked < later, "{text}");
    }

    // The coordinator's skill e2e: the SessionStart text named curl, which
    // Claude's rules do not allow. The core reports the probe its rules
    // name, and the text's commands use it.
    #[test]
    fn the_start_text_names_the_probe_the_core_reports() {
        let body = br#"{"ok":true,"data":{"probe":"/Users/me/.agentworkforce/desktop/bin/agent-relay-probe","session":{"registered":true,"name":"api","address":"api@mac-1","mcp":"socket_only"}}}"#;
        let probe = read_probe(body).unwrap();
        assert_eq!(
            probe,
            Path::new("/Users/me/.agentworkforce/desktop/bin/agent-relay-probe")
        );
        assert_eq!(read_probe(br#"{"data":{"probe":"relative/probe"}}"#), None);
        assert_eq!(read_probe(br#"{"data":{}}"#), None);
        let socket = Path::new("/Users/me/Library/Application Support/x/run/relay.sock");
        let rules = PermissionRules {
            probe: probe.clone(),
            socket: socket.into(),
        }
        .rules();
        for status in [read_status(200, body), StatusRead::Joining] {
            let out = hook_output(Some(status), socket, true, Some(&probe));
            let text = out["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(!text.contains("curl"), "{text}");
            let agents = format!("{} agents --socket '{}'", probe.display(), socket.display());
            assert!(text.contains(&agents), "{text}");
            assert!(rules.iter().any(|rule| covers(rule, &agents)));
        }
    }
}
