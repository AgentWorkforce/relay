//! Agent Relay's Codex hook: delivers relayed messages into a Codex turn
//! that is running (`turn_hook`), and makes them visible in Conductor's
//! Codex chats.
//!
//! Conductor (conductor.build) listens to a Codex thread only for a turn it
//! started, and stops at that turn's `turn/completed`. A message
//! `codex queue` delivers becomes a turn of its own, which Conductor never
//! records: the agent answers, but the chat shows nothing. Codex runs its
//! Stop hooks as a turn is about to end, and a hook that answers
//! `{"decision": "block", "reason": <text>}` makes Codex go on with that text
//! in the same turn (verified with Codex 0.159), so the reply lands inside
//! the turn Conductor is showing.
//!
//! So for a Conductor chat that is working, the router holds a relayed
//! message here (`hold`) and the hook hands it over as the turn ends
//! (`answer`). One that arrives while the chat is idle is still delivered at
//! once through the queue, and noted (`note_unseen`): at the end of the
//! chat's next turn the hook asks the agent to show those messages and its
//! answers, without acting on them again.
//!
//! The same hook runs after each tool call (PostToolUse) and as any turn
//! ends (Stop), so a message for any other Codex thread that is working is
//! handed over inside its running turn (`turn_hook::TurnInbox`).
//!
//! It also runs as a session starts (SessionStart), and gives a session on
//! the relay its preamble: who it is there, and the exact session-socket
//! commands that list agents and send a DM, so a fresh Codex never reaches
//! for another Agent Relay connector before a relayed message has shown it
//! the local route (`hosted_mcp::codex_preamble`).
//!
//! The hook runs `agent-relay-node codex-stop-hook`, which hands its
//! input to the relay-send socket (`POST /codex/stop-hook`). The socket
//! answers only a caller whose nearest trusted Codex holds the named
//! thread's writer lock, so a process can collect only its own thread's
//! messages. The setting `codex_stop_hook` adds the hook to
//! `~/.codex/hooks.json` for each event and trusts it through Codex's own
//! app-server (`hooks/list`, `config/value/write`), and does the same in
//! every other shared Codex home, each with its own inbox (`homes`).

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

mod homes;
mod inbox;
mod rules;
pub(crate) mod trust;

pub use homes::HomeHooks;
pub use inbox::StopHookInbox;
pub use rules::SandboxRules;
use rules::{RULES_HEADER, RULES_NAMES};

/// The setting that adds and removes the hook.
pub const SETTING: &str = "codex_stop_hook";

/// The subcommand the hook runs; also how the hook is recognized as ours.
pub const SUBCOMMAND: &str = "codex-stop-hook";

/// What a waiting relay message says about the chat it is for.
pub const HELD: &str = "Waiting — handed over when the Conductor chat's turn ends";

/// The Codex hook events the hook runs for, as `hooks.json` names them.
/// At SessionStart it gives the session its Agent Relay preamble
/// (`hosted_mcp::codex_preamble`). At PreToolUse, it hands
/// Codex's question tools (`QUESTION_TOOLS`) to question escalation
/// (`relay::question`) and gives
/// Desktop the active chat's first Relay MCP `join_relay` call.
const EVENTS: [&str; 4] = ["Stop", "PostToolUse", "SessionStart", QUESTION_EVENT];

/// The event the question hook runs at, as `hooks.json` names it.
pub const QUESTION_EVENT: &str = "PreToolUse";

/// Codex's ask-the-user tools, checked as exact names by question escalation.
/// Codex 0.154 runs PreToolUse for every function tool, these included, and
/// a deny reaches the model as the tool's result instead of the dialog.
/// Codex 0.180 gives the model `request_user_input_async` in its place: it
/// posts the question as an `agentMessage` item, returns `{"accepted":true}`
/// at once and raises no `item/tool/requestUserInput`, so only this hook can
/// hand its question to the owner's inbox.
pub const QUESTION_TOOLS: [&str; 2] = ["request_user_input", "request_user_input_async"];
/// The PreToolUse matcher's question part, covering both `QUESTION_TOOLS`.
const QUESTION_MATCHER: &str = "request_user_input(_async)?";
/// The PreToolUse matcher for the stock `agent-relay` MCP entry; a profile's
/// entry gets its own (`CodexStopHookSettings::entry`).
#[cfg(test)]
const PRETOOL_MATCHER: &str = "^(request_user_input(_async)?|mcp__agent[-_]relay__join_relay)$";

/// Whether this tool is the hosted join for this build's MCP entry. Codex can
/// spell the hyphens in an MCP entry name as underscores in its tool names.
pub fn is_join_tool(server: &str, tool: &str) -> bool {
    let Some(name) = tool
        .strip_prefix("mcp__")
        .and_then(|tool| tool.strip_suffix("__join_relay"))
    else {
        return false;
    };
    name.len() == server.len()
        && name
            .bytes()
            .zip(server.bytes())
            .all(|(actual, expected)| actual == expected || (expected == b'-' && actual == b'_'))
}

/// How long Codex waits for the question hook, in seconds: past the hook
/// client's own wait (`cli::codex_stop_hook`, 25 s), which is past the
/// question route's limit (`question::ROUTE_LIMIT`, 20 s), so Codex never
/// cuts the hook off while a question is being handed over. A hook Codex
/// does stop, like one that fails, lets the tool run.
pub const QUESTION_TIMEOUT_SECS: u64 = 30;

/// How long Codex waits for the hook at every other event, in seconds, as
/// `hooks.json` names it. The hook client's SessionStart wait
/// (`cli::SESSION_START_TIMEOUT`) and the core's wait for a registration
/// there are derived from it, so Codex never stops a SessionStart hook.
pub const HOOK_TIMEOUT_SECS: u64 = 10;

/// Writes `hooks.json` atomically, keeping its mode; `backup` is the copy
/// kept beside it the first time.
fn write_hooks(path: &Path, backup: Option<&[u8]>, bytes: &[u8]) -> Result<(), String> {
    crate::relay::claude_settings::write_keeping_file(path, backup, bytes, BACKUP_SUFFIX, 0o644)
        .map_err(|_| "~/.codex/hooks.json cannot be written.".to_string())
}

/// `value` without what adding and taking out the hook makes or drops on
/// its own: an empty list for one of the hook's events and an empty
/// `hooks`. Two files equal this way differ in nothing the person set.
fn without_empty(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        if let Some(hooks) = object.get_mut("hooks").and_then(Value::as_object_mut) {
            hooks.retain(|event, groups| {
                !(EVENTS.contains(&event.as_str()) && groups.as_array().is_some_and(Vec::is_empty))
            });
        }
        if object
            .get("hooks")
            .is_some_and(|hooks| hooks.as_object().is_some_and(serde_json::Map::is_empty))
        {
            object.remove("hooks");
        }
    }
    value
}

/// Whether `value` is a `hooks.json` with nothing in it: `{}`, or only an
/// empty `hooks`.
fn is_empty_hooks(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object.iter().all(|(key, value)| {
            key == "hooks" && value.as_object().is_some_and(serde_json::Map::is_empty)
        })
    })
}

/// Trusts the hook running a command in a Codex home.
type Trust = std::sync::Arc<dyn Fn(&Path, &str) -> Result<(), String> + Send + Sync>;

/// Takes the hook running a command out of a Codex home with the edit it is
/// given, and the trust recorded for it (`trust::untrust_with_app_server`).
type Untrust = std::sync::Arc<
    dyn Fn(&Path, &str, &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> + Send + Sync,
>;

/// The suffix of the one-time copy of `hooks.json` as the person had it.
const BACKUP_SUFFIX: &str = ".relay-desktop-backup";

/// The marker, in the core's data, that `~/.codex/config.toml` did not exist
/// until trusting the hook created it, so taking the hook out again removes
/// the file once nothing else is in it.
const CONFIG_CREATED: &str = "codex-config-created";

/// Selects the CLI for disk trust and refreshes any matching live app-server.
#[derive(Clone, Copy)]
pub(crate) struct HookRuntime {
    pub(crate) select_cli: fn(Option<&Path>) -> Option<PathBuf>,
    pub(crate) refresh_live: fn(&Path, &str) -> Result<(), String>,
}

impl Default for HookRuntime {
    fn default() -> Self {
        Self {
            select_cli: trust::codex_for_hooks,
            refresh_live: trust::live::refresh,
        }
    }
}

/// Adds, trusts and removes the hook in a Codex home.
pub struct CodexStopHookSettings {
    /// `~/.codex`.
    codex_home: PathBuf,
    /// The shell command the hook runs.
    command: String,
    mcp_server: String,
    inbox: std::sync::Arc<StopHookInbox>,
    trust: Trust,
    /// Refreshes and verifies an already-running owner after disk approval.
    live_refresh: Trust,
    untrust: Untrust,
    /// The sandbox rules written beside the hook, when this core serves a
    /// session socket.
    sandbox: Option<SandboxRules>,
    /// The core's own data folder, which keeps [`CONFIG_CREATED`].
    state_dir: Option<PathBuf>,
    /// The space-free link the rules name when the probe's path needs
    /// quoting.
    alias: Option<std::sync::Arc<crate::relay::probe_alias::ProbeAlias>>,
    /// Whether the start-up refresh (or a change) has run, so a hook not
    /// yet trusted again is still reported as on until it has.
    checked: AtomicBool,
    /// Serializes hook files, trust, readiness and the saved choice within this core.
    mutation: Mutex<()>,
    /// Whether taking the hook out lets the probe's link go: only the
    /// default home's settings do, as another home's rules name the same
    /// link while the default home's hook is on (`homes`).
    owns_alias: bool,
    /// Every other shared Codex home, which gets the hook while it is on
    /// here (`homes`); `None` for the default home's alone.
    others: Option<homes::OtherHomes>,
}

impl CodexStopHookSettings {
    /// `codex` is the Codex the core found (`CodexConfig::executable`),
    /// whose app-server trusts the hook when Conductor bundles none.
    pub fn new(
        codex_home: PathBuf,
        command: String,
        codex: Option<PathBuf>,
        inbox: std::sync::Arc<StopHookInbox>,
    ) -> CodexStopHookSettings {
        Self::with_cli_lookup(
            codex_home,
            command,
            move || codex.clone(),
            inbox,
            HookRuntime::default(),
        )
    }

    pub(crate) fn with_cli_lookup(
        codex_home: PathBuf,
        command: String,
        installed: impl Fn() -> Option<PathBuf> + Send + Sync + Clone + 'static,
        inbox: std::sync::Arc<StopHookInbox>,
        runtime: HookRuntime,
    ) -> Self {
        let select = move || (runtime.select_cli)(installed().as_deref());
        let select_for_untrust = select.clone();
        CodexStopHookSettings {
            codex_home,
            command,
            mcp_server: crate::relay::hosted_mcp::MCP.into(),
            inbox,
            trust: std::sync::Arc::new(move |home, command| {
                trust::with_app_server(home, command, select().as_deref())
            }),
            live_refresh: std::sync::Arc::new(runtime.refresh_live),
            untrust: std::sync::Arc::new(move |home, command, edit| {
                trust::untrust_with_app_server(home, command, select_for_untrust().as_deref(), edit)
            }),
            sandbox: None,
            state_dir: None,
            alias: None,
            checked: AtomicBool::new(false),
            mutation: Mutex::new(()),
            owns_alias: true,
            others: None,
        }
    }

    /// Restricts hosted joins to the MCP entry written for this build.
    pub(crate) fn with_mcp_server(mut self, server: String) -> Self {
        self.mcp_server = server;
        self
    }

    /// Also writes [`SandboxRules`] while the hook is on.
    pub fn with_sandbox_rules(mut self, rules: SandboxRules) -> Self {
        self.sandbox = Some(rules);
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

    /// Keeps whether trusting the hook created `config.toml` in `state_dir`.
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.state_dir = Some(state_dir);
        self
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
        crate::relay::hook_owner::command(&quoted_program(executable), SUBCOMMAND, build, socket)
    }

    #[cfg(test)]
    fn with_trust(
        mut self,
        trust: impl Fn(&Path, &str) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.trust = std::sync::Arc::new(trust);
        // Existing setup tests replace disk approval and never contact a real host.
        self.live_refresh = std::sync::Arc::new(|_, _| Ok(()));
        self
    }

    #[cfg(test)]
    fn with_untrust(
        mut self,
        untrust: impl Fn(&Path, &str, &mut dyn FnMut() -> Result<(), String>) -> Result<(), String>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.untrust = std::sync::Arc::new(untrust);
        self
    }

    fn development(&self) -> bool {
        self.command.trim_end().ends_with(" --dev")
    }

    /// The names the sandbox rules may have, in order: `agent-relay.rules`,
    /// then `agent-relay-2.rules` and on when a file of the person's holds
    /// the name (`agent-relay-dev…` for Agent Relay Dev). A profile build
    /// has its own, `agent-relay.<id>.rules` then `agent-relay.<id>.2.rules`
    /// and on: an id has no `.`, so no build's names are another's, and a
    /// build rewrites or removes only rules files under its own names.
    fn rules_files(&self) -> Vec<PathBuf> {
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
        let mut ours = Vec::new();
        let mut current = None;
        let mut free = None;
        for path in self.rules_files() {
            match std::fs::symlink_metadata(&path) {
                // Free only when nothing is there at all: a link, dangling
                // or not, is the person's and never replaced.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    free.get_or_insert(path);
                    continue;
                }
                // Codex reads only a plain rules file, and Agent Relay
                // writes nothing else.
                Ok(metadata) if metadata.file_type().is_file() => {}
                _ => continue,
            }
            match std::fs::read_to_string(&path) {
                Ok(written) if written == text && current.is_none() => current = Some(path),
                Ok(written) if written.starts_with(RULES_HEADER) => ours.push(path),
                _ => {}
            }
        }
        let path = match current {
            Some(path) => path,
            None => {
                let path = match ours.first() {
                    Some(_) => ours.remove(0),
                    None => free.ok_or_else(|| {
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
        for stale in ours.into_iter().filter(|stale| *stale != path) {
            match std::fs::remove_file(&stale) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err("~/.codex/rules has an older Agent Relay rules file that cannot be removed.".into());
                }
                _ => {}
            }
        }
        Ok(())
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

    fn read(&self) -> Result<Value, String> {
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
    fn entry(&self, event: &str) -> Value {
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
    fn current(&self) -> bool {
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
    fn install(&self) -> Result<(), String> {
        let mut value = self.read()?;
        if !value.is_object() {
            return Err("~/.codex/hooks.json is not a JSON object.".into());
        }
        let hooks = value
            .as_object_mut()
            .expect("an object")
            .entry("hooks")
            .or_insert_with(|| json!({}));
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
            if let Some(marker) = self.config_marker() {
                if let Some(folder) = marker.parent() {
                    let _ = crate::platform::fs::create_private_dir_all(folder);
                }
                let _ = std::fs::write(marker, b"");
            }
        }
        (self.live_refresh)(&self.codex_home, &self.command)?;
        Ok(())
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
    fn remove(&self) -> Result<(), String> {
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
        let mut backup = path.clone().into_os_string();
        backup.push(BACKUP_SUFFIX);
        let backup = PathBuf::from(backup);
        let mut keep_file = false;
        if let Ok(original) = std::fs::read(&backup) {
            match serde_json::from_slice::<Value>(&original) {
                // The person's file as it was, unchanged since: it goes
                // back exactly, and the copy is no longer needed.
                Ok(saved)
                    if !self.holds_ours(&saved)
                        && without_empty(&saved) == without_empty(&value) =>
                {
                    write_hooks(&path, None, &original)?;
                    let _ = std::fs::remove_file(&backup);
                    return Ok(());
                }
                // An earlier build copied a file that already held this
                // hook: the copy has nothing the file does not.
                Ok(saved)
                    if self.holds_ours(&saved) && self.without_ours(saved.clone()).0 == value =>
                {
                    let _ = std::fs::remove_file(&backup);
                }
                // The person changed the file since: theirs stays, and so
                // does the copy.
                _ => keep_file = true,
            }
        }
        if !keep_file && is_empty_hooks(&value) {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err("~/.codex/hooks.json cannot be removed.".into()),
            };
        }
        self.write(&value, false)
    }

    /// At an Agent Relay Dev start, which skips [`Self::refresh`]: keeps the
    /// probe's link for rules a hook left on disk, so the hints name the same
    /// program the rules allow, and lets it go when the hook is off.
    pub fn reconcile_probe_alias(&self) {
        let Some(alias) = self.alias.as_ref().filter(|_| self.sandbox.is_some()) else {
            return;
        };
        if self.applies() && self.hook_enabled() {
            alias.acquire(crate::relay::probe_alias::User::Codex);
        } else {
            self.release_alias();
        }
    }

    /// The rules no longer need the probe's link.
    fn release_alias(&self) {
        if !self.owns_alias {
            return;
        }
        if let Some(alias) = &self.alias {
            alias.release(crate::relay::probe_alias::User::Codex);
        }
    }

    /// This build's own On/Off choice for the hook, kept in its data folder
    /// (`hook_owner::Desired`).
    fn desired(&self) -> crate::relay::hook_owner::Desired {
        crate::relay::hook_owner::Desired::new(self.state_dir.as_deref(), SETTING, &self.command)
    }

    /// Whether the hook is wanted on: the choice last made, or, before one
    /// was recorded, whether its entries are there.
    fn wanted(&self) -> bool {
        self.desired().or_present(|| self.hook_enabled())
    }

    /// At core start: a hook that is on is brought up to date (a moved or
    /// updated app runs a different executable) and trusted again, and put
    /// back when another process took its entries out. With the hook off, a
    /// link left for its rules goes.
    ///
    /// Every other shared Codex home is brought along (`homes`): the hook
    /// is installed and trusted again in each, and taken out of one it was
    /// put in that is no longer shared.
    pub fn refresh(&self) {
        let _mutation = self.mutation.lock().unwrap_or_else(|err| err.into_inner());
        self.refresh_here();
        self.reconcile_other_homes(true);
    }

    /// [`Self::refresh`] for this settings' own home alone.
    fn refresh_here(&self) {
        let enabled = self.applies() && self.wanted();
        if !enabled {
            self.release_alias();
        }
        let ready = enabled && self.install().is_ok();
        self.inbox.set_ready(ready);
        self.checked.store(true, Ordering::SeqCst);
    }
}

impl crate::relay::agents::SettingsExtension for CodexStopHookSettings {
    fn get(&self) -> Map<String, Value> {
        let mut values = Map::new();
        if self.applies() {
            // On only while it works: an entry Codex does not trust never
            // runs, so it reads as off and turning it on tries again.
            let working = self.inbox.is_ready() || !self.checked.load(Ordering::SeqCst);
            values.insert(SETTING.into(), Value::Bool(self.hook_enabled() && working));
        } else if self.other_homes_apply() {
            // No default home, but another shared one: the choice, while
            // the hook works in one of them.
            let working = self.other_homes_ready() || !self.checked.load(Ordering::SeqCst);
            // Reading settings must not persist a legacy choice while a
            // refresh or an explicit setting change is writing it.
            let wanted = self.desired().load().unwrap_or_else(|| self.hook_enabled());
            values.insert(SETTING.into(), Value::Bool(wanted && working));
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
        let _mutation = self.mutation.lock().unwrap_or_else(|err| err.into_inner());
        // With no default home, only the other shared homes take the hook.
        let here = self.applies() || !self.other_homes_apply();
        let outcome = if !here {
            Ok(())
        } else if enabled {
            self.install()
        } else {
            self.remove()
        };
        // Off is kept even when taking the entries out failed; On only once
        // the hook is in, so a failed install is not retried every tick.
        if !enabled || outcome.is_ok() {
            self.desired().save(enabled);
        }
        self.inbox.set_ready(here && enabled && outcome.is_ok());
        self.checked.store(true, Ordering::SeqCst);
        // Every other shared home follows the choice now in force.
        self.reconcile_other_homes(true);
        Some(outcome)
    }

    /// A hook this build has on that is no longer current for every event
    /// (another build rewrote or took out one copy, or another process
    /// took out every entry) is installed again; one turned off stays off.
    /// Writes and trusts nothing while it is current or off, so it is cheap
    /// enough for every rediscovery tick.
    fn reclaim(&self) {
        let _mutation = self.mutation.lock().unwrap_or_else(|err| err.into_inner());
        if self.applies() && self.wanted() && !self.current() {
            self.refresh_here();
        }
        // A home shared since gets the hook; one unshared loses it.
        self.reconcile_other_homes(false);
    }

    fn default_on(&self) -> Vec<&'static str> {
        // A choice already made is not a default to apply. With no default
        // home, a shared other home is where it would go.
        let offered = if self.applies() {
            !self.hook_enabled()
        } else {
            self.other_homes_apply()
        };
        if offered && self.desired().load().is_none() {
            vec![SETTING]
        } else {
            Vec::new()
        }
    }
}

/// The program at the start of a hook command, quoted for the shell Codex
/// runs it with: POSIX single quotes on Unix, double quotes for `cmd.exe`
/// on Windows (a Windows path cannot contain a double quote).
#[cfg(unix)]
fn quoted_program(executable: &Path) -> String {
    crate::relay::outbound::shell_quote(&executable.to_string_lossy())
}

#[cfg(windows)]
fn quoted_program(executable: &Path) -> String {
    format!("\"{}\"", executable.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::relay::agents::SettingsExtension;
    use crate::relay::conductor;
    use std::sync::Arc;
    use std::sync::Mutex;

    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3bdb7b";

    #[test]
    fn a_held_message_is_handed_over_once_with_the_quote_note() {
        let inbox = StopHookInbox::default();
        let text = "[via Agent Relay — from @alice to @codex-api · message m1 · ref 0123456789ab]\n[reply: curl relay]\n\nCan you check CI?";
        inbox.hold(&THREAD.to_uppercase(), "m1", text);
        inbox.hold(THREAD, "m1", text);
        assert!(inbox.is_held("m1"));
        let answer = inbox.answer(THREAD, false, true, &|_| false, &|_| None);
        assert_eq!(answer["decision"], "block");
        let reason = answer["reason"].as_str().unwrap();
        assert_eq!(
            reason.lines().collect::<Vec<_>>()[..3],
            [
                "[via Agent Relay — from @alice to @codex-api · message m1 · ref 0123456789ab]",
                "[reply: curl relay]",
                conductor::QUOTE_NOTE
            ]
        );
        assert!(reason.ends_with("Can you check CI?"));
        assert!(!inbox.is_held("m1"));
        assert!(inbox.taken_at("m1").is_some());
        // Held once only, and never held again once handed over.
        assert_eq!(
            inbox.answer(THREAD, true, true, &|_| false, &|_| None),
            json!({})
        );
        inbox.hold(THREAD, "m1", text);
        assert!(!inbox.is_held("m1"));
        inbox.forget("m1");
        assert!(inbox.taken_at("m1").is_none());
    }

    // The live test on 2026-10-09: the recap went into the queued turn that
    // delivered the idle message, which Conductor does not show.
    #[test]
    fn nothing_is_handed_over_at_the_end_of_a_turn_conductor_does_not_show() {
        let inbox = StopHookInbox::default();
        inbox.note_unseen(THREAD, "m1", "[via Agent Relay — from @alice]\n\nping");
        inbox.hold(THREAD, "m2", "[via Agent Relay — ref 0123456789ab]\n\nhi");
        assert_eq!(
            inbox.answer(THREAD, false, false, &|_| false, &|_| None),
            json!({})
        );
        assert!(
            inbox.is_held("m2"),
            "still waiting for a turn that is shown"
        );
        assert_eq!(
            inbox.answer(THREAD, false, true, &|_| false, &|_| None)["decision"],
            "block"
        );
        let recap = inbox.answer(THREAD, true, true, &|_| false, &|_| None);
        assert_eq!(recap, json!({}), "a continuation's stop shows no recap");
        assert!(
            inbox.answer(THREAD, false, true, &|_| false, &|_| Some("pong".into()))["reason"]
                .as_str()
                .unwrap()
                .contains("while this chat was idle")
        );
    }

    // Review on #385: after a restart a message the hook already handed
    // over can be held again; Codex has recorded it, so it is not resent.
    #[test]
    fn a_held_message_codex_already_recorded_is_not_handed_over_again() {
        let inbox = StopHookInbox::default();
        inbox.hold(THREAD, "m1", "[via Agent Relay — ref 0123456789ab]\n\nhi");
        inbox.hold(THREAD, "m2", "[via Agent Relay — ref 0123456789ac]\n\nyo");
        let m1 = crate::relay::delivery::policy::MessageRef::of("m1");
        let answer = inbox.answer(THREAD, true, true, &|r| r == m1, &|_| None);
        assert!(
            answer["reason"].as_str().unwrap().ends_with("yo"),
            "m1 skipped"
        );
        assert_eq!(
            inbox.answer(THREAD, true, true, &|_| true, &|_| None),
            json!({})
        );
    }

    #[test]
    fn a_withdrawn_message_is_not_handed_over() {
        let inbox = StopHookInbox::default();
        inbox.hold(THREAD, "m1", "[via Agent Relay — ref 0123456789ab]\n\nhi");
        assert!(inbox.withdraw("m1"));
        assert!(!inbox.withdraw("m1"));
        assert_eq!(
            inbox.answer(THREAD, false, true, &|_| false, &|_| None),
            json!({})
        );
    }

    #[test]
    fn idle_deliveries_are_recapped_once_answered_at_a_shown_turns_first_stop() {
        let inbox = StopHookInbox::default();
        inbox.note_unseen(THREAD, "m1", "[via Agent Relay — from @alice]\n\nping");
        inbox.note_unseen(THREAD, "m1", "[via Agent Relay — from @alice]\n\nping");
        inbox.note_unseen(THREAD, "m2", "[via Agent Relay — from @bob]\n\nstatus?");
        let m1 = crate::relay::delivery::policy::MessageRef::of("m1");
        let m2 = crate::relay::delivery::policy::MessageRef::of("m2");
        let first = m1.clone();
        let only_m1 = move |r: &str| (r == first).then(|| "pong".to_string());
        // A stop that follows a continuation shows nothing.
        assert_eq!(
            inbox.answer(THREAD, true, true, &|_| false, &only_m1),
            json!({})
        );
        let answer = inbox.answer(THREAD, false, true, &|_| false, &only_m1);
        let reason = answer["reason"].as_str().unwrap();
        assert!(reason.starts_with("[Agent Relay: while this chat was idle"));
        assert!(reason.contains(
            "1. Message:\n[via Agent Relay — from @alice]\n\nping\n\nYour answer:\npong"
        ));
        assert!(
            !reason.contains("status?"),
            "not answered yet: kept for later"
        );
        assert!(!reason.contains("2. Message"), "each message once");
        // The recap is not a relayed message: its turn is not a delivery.
        assert!(crate::relay::delivery::policy::MessageRef::in_text(reason).is_none());
        // Once Codex records the answer, the next shown turn recaps it.
        let both = move |r: &str| (r == m1 || r == m2).then(|| "ok".to_string());
        let later = inbox.answer(THREAD, false, true, &|_| false, &both);
        let reason = later["reason"].as_str().unwrap();
        assert!(reason.contains("status?") && !reason.contains("ping"));
        assert_eq!(
            inbox.answer(THREAD, false, true, &|_| false, &both),
            json!({})
        );
    }

    #[test]
    fn a_cancelled_message_is_neither_handed_over_nor_recapped() {
        let inbox = StopHookInbox::default();
        inbox.hold(THREAD, "m1", "[via Agent Relay — ref 0123456789ab]\n\nhi");
        inbox.note_unseen(THREAD, "m2", "[via Agent Relay — ref 0123456789ac]\n\nyo");
        inbox.cancel("m1");
        inbox.cancel("m2");
        assert_eq!(
            inbox.answer(THREAD, false, true, &|_| false, &|_| Some("x".into())),
            json!({})
        );
    }

    #[test]
    fn a_message_the_hook_handed_over_is_not_recapped() {
        let inbox = StopHookInbox::default();
        inbox.hold(THREAD, "m1", "[via Agent Relay — ref 0123456789ab]\n\nhi");
        inbox.answer(THREAD, false, true, &|_| false, &|_| None);
        inbox.note_unseen(THREAD, "m1", "[via Agent Relay — ref 0123456789ab]\n\nhi");
        assert_eq!(
            inbox.answer(THREAD, false, true, &|_| false, &|_| None),
            json!({})
        );
    }

    /// This build's hook command in the tests' settings, quoted as this
    /// platform quotes it.
    fn ours() -> String {
        CodexStopHookSettings::command_for(Path::new("/Apps/Agent Relay.app/probe"), false)
    }

    fn settings(
        home: &Path,
    ) -> (
        CodexStopHookSettings,
        Arc<Mutex<Vec<String>>>,
        Arc<StopHookInbox>,
    ) {
        let trusted = Arc::new(Mutex::new(Vec::new()));
        let inbox = Arc::new(StopHookInbox::default());
        let log = trusted.clone();
        let settings = CodexStopHookSettings::new(
            home.join(".codex"),
            CodexStopHookSettings::command_for(Path::new("/Apps/Agent Relay.app/probe"), false),
            None,
            inbox.clone(),
        )
        .with_trust(move |_, command| {
            log.lock().unwrap().push(command.to_string());
            Ok(())
        })
        .with_untrust(|_, _, edit| edit());
        (settings, trusted, inbox)
    }

    /// What trusting the hook adds to `config.toml` in these tests, as
    /// Codex's app-server would.
    const TRUST_TABLE: &str =
        "\n[hooks.state.\"hooks.json:stop:0:0\"]\ntrusted_hash = \"sha256:1\"\n";

    /// Settings with the sandbox rules and a state folder, whose trust and
    /// untrust edit `config.toml` the way Codex's app-server does: adding
    /// [`TRUST_TABLE`] (creating the file when there is none) and taking
    /// exactly that back out after the hook has left `hooks.json`.
    fn full_settings(home: &Path) -> CodexStopHookSettings {
        let config = home.join(".codex/config.toml");
        let untrust_config = config.clone();
        CodexStopHookSettings::new(
            home.join(".codex"),
            ours(),
            None,
            Arc::new(StopHookInbox::default()),
        )
        .with_sandbox_rules(SandboxRules {
            probe: PathBuf::from("/Apps/Agent Relay.app/probe"),
            socket: PathBuf::from("/Users/me/Library/Application Support/x/run/relay.sock"),
        })
        .with_state_dir(home.join("app-data"))
        .with_trust(move |_, _| {
            let mut text = std::fs::read_to_string(&config).unwrap_or_default();
            if !text.contains(TRUST_TABLE) {
                text.push_str(TRUST_TABLE);
                std::fs::write(&config, text).unwrap();
            }
            Ok(())
        })
        .with_untrust(move |home, _, edit| {
            assert!(
                std::fs::read_to_string(home.join("hooks.json"))
                    .unwrap()
                    .contains(SUBCOMMAND),
                "the hook's keys are listed while it is still there"
            );
            edit()?;
            let text = std::fs::read_to_string(&untrust_config).unwrap();
            std::fs::write(&untrust_config, text.replace(TRUST_TABLE, "")).unwrap();
            Ok(())
        })
    }

    /// Every file under `dir`, relative, with its bytes.
    fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(next) = stack.pop() {
            for entry in std::fs::read_dir(&next).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    files.push((
                        format!("{}/", path.strip_prefix(dir).unwrap().display()),
                        Vec::new(),
                    ));
                    stack.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    files.push((path.strip_prefix(dir).unwrap().display().to_string(), bytes));
                }
            }
        }
        files.sort();
        files
    }

    #[test]
    fn a_refresh_overlapping_off_leaves_the_hook_off() {
        let home = tempfile::tempdir().unwrap();
        let codex_home = home.path().join(".codex");
        std::fs::create_dir(&codex_home).unwrap();
        let deadline = std::time::Duration::from_secs(5);
        let (entered, removing) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = Mutex::new(blocked);
        let (settings, trusted, inbox) = settings(home.path());
        let settings = settings
            .with_state_dir(home.path().join("app-data"))
            .with_untrust(move |_, _, edit| {
                entered.send(()).unwrap();
                blocked.lock().unwrap().recv_timeout(deadline).unwrap();
                edit()
            });
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));

        std::thread::scope(|scope| {
            let off = scope.spawn(|| settings.set(SETTING, &json!(false)));
            removing.recv_timeout(deadline).unwrap();
            let (starting, started) = std::sync::mpsc::channel();
            let settings_ref = &settings;
            let refresh = scope.spawn(move || {
                starting.send(()).unwrap();
                settings_ref.refresh();
            });
            let start = started.recv_timeout(deadline);
            let off_holds_lock = settings.mutation.try_lock().is_err();
            release.send(()).unwrap();
            start.unwrap();
            assert!(off_holds_lock);
            assert_eq!(off.join().unwrap(), Some(Ok(())));
            refresh.join().unwrap();
        });

        assert_eq!(settings.desired().load(), Some(false));
        assert_eq!(settings.get()[SETTING], json!(false));
        assert!(!settings.hooks_file().exists());
        assert!(!inbox.is_ready());
        assert_eq!(trusted.lock().unwrap().len(), 1);
    }

    // The relay init end-to-end run on 2026-10-29: --uninstall left an empty
    // hooks.json, its .relay-desktop-backup and the trust entries.
    #[test]
    fn turning_the_hook_off_after_a_fresh_install_leaves_the_codex_home_as_it_was() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        std::fs::write(home.path().join(".codex/auth.json"), "{}").unwrap();
        let before = tree(&home.path().join(".codex"));
        let settings = full_settings(home.path());

        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let hooks: Value =
            serde_json::from_slice(&std::fs::read(home.path().join(".codex/hooks.json")).unwrap())
                .unwrap();
        for event in EVENTS {
            assert_eq!(
                hooks["hooks"][event][0]["hooks"][0]["command"],
                ours(),
                "{event}"
            );
        }
        let rules =
            std::fs::read_to_string(home.path().join(".codex/rules/agent-relay.rules")).unwrap();
        assert!(rules.starts_with(RULES_HEADER));
        assert!(home.path().join("app-data").join(CONFIG_CREATED).exists());
        // Brought up to date at start: no copy of Agent Relay's own file.
        settings.refresh();
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert_eq!(tree(&home.path().join(".codex")), before);
        assert!(!home.path().join("app-data").join(CONFIG_CREATED).exists());
    }

    // A Codex home set up by a build from before the SessionStart entry
    // gains it at start, and turning the hook off still leaves the home as
    // it was before the hook was ever added.
    #[test]
    fn an_install_from_before_session_start_is_updated_and_still_comes_out_cleanly() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        std::fs::write(codex.join("auth.json"), "{}").unwrap();
        let before = tree(&codex);
        let entry = json!([{"hooks": [{"type": "command", "command": ours(), "timeout": 10}]}]);
        let older = json!({"hooks": {"Stop": entry, "PostToolUse": entry}});
        std::fs::write(
            codex.join("hooks.json"),
            serde_json::to_vec_pretty(&older).unwrap(),
        )
        .unwrap();
        let settings = full_settings(home.path());

        settings.refresh();
        let value: Value =
            serde_json::from_slice(&std::fs::read(codex.join("hooks.json")).unwrap()).unwrap();
        assert_eq!(value["hooks"]["SessionStart"], entry);
        assert!(
            !codex.join("hooks.json.relay-desktop-backup").exists(),
            "Agent Relay's own file is not the person's copy"
        );

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert_eq!(tree(&codex), before);
    }

    /// The question hook comes with an upgrade: a file this build wrote
    /// before it (Stop, PostToolUse, SessionStart) gains only a PreToolUse
    /// group matching `request_user_input`, beside a person's own
    /// PreToolUse hook; the delivery groups are left as they are and trusted
    /// again. A second install changes nothing, and taking the hook out
    /// leaves the person's own entry.
    #[test]
    fn an_upgrade_adds_only_the_question_hook_and_keeps_the_persons_entries() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let entry = json!({"hooks": [{"type": "command", "command": ours(), "timeout": 10}]});
        let theirs = json!({"matcher": "shell", "hooks": [{"type": "command",
            "command": "their-own-check", "timeout": 5}]});
        let earlier = json!({"hooks": {
            "Stop": [entry], "PostToolUse": [entry], "SessionStart": [entry],
            "PreToolUse": [theirs],
        }});
        std::fs::write(
            codex.join("hooks.json"),
            serde_json::to_vec_pretty(&earlier).unwrap(),
        )
        .unwrap();
        let (settings, trusted, inbox) = settings(home.path());
        assert!(!settings.current(), "an earlier install is not current");

        settings.refresh();
        assert!(inbox.is_ready(), "delivery still works");
        assert_eq!(trusted.lock().unwrap().as_slice(), [ours()]);
        let read = || -> Value {
            serde_json::from_slice(&std::fs::read(codex.join("hooks.json")).unwrap()).unwrap()
        };
        let value = read();
        for event in ["Stop", "PostToolUse", "SessionStart"] {
            assert_eq!(value["hooks"][event], json!([entry]), "{event}");
        }
        assert_eq!(
            value["hooks"][QUESTION_EVENT],
            json!([theirs, {"matcher": PRETOOL_MATCHER, "hooks": [{"type": "command",
                "command": ours(), "timeout": 30}]}])
        );
        assert!(settings.current());

        // Again: nothing changes.
        let bytes = std::fs::read(codex.join("hooks.json")).unwrap();
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert_eq!(std::fs::read(codex.join("hooks.json")).unwrap(), bytes);

        // Off: the person's own PreToolUse hook stays, alone.
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        let value = read();
        assert_eq!(value["hooks"][QUESTION_EVENT], json!([theirs]));
        for event in ["Stop", "PostToolUse", "SessionStart"] {
            assert!(value["hooks"].get(event).is_none(), "{event}");
        }
    }

    /// Codex 0.180 asks with `request_user_input_async`: an install whose
    /// PreToolUse matcher names only `request_user_input` (as every build
    /// before this one wrote it) is not current, and a refresh rewrites the
    /// group with the matcher covering both and trusts it again, so the new
    /// hash Codex computes for it is approved.
    #[test]
    fn an_install_matching_only_the_sync_question_tool_is_brought_up_to_date() {
        assert_eq!(
            PRETOOL_MATCHER,
            "^(request_user_input(_async)?|mcp__agent[-_]relay__join_relay)$"
        );
        assert_eq!(
            QUESTION_TOOLS,
            ["request_user_input", "request_user_input_async"]
        );
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let entry = json!({"hooks": [{"type": "command", "command": ours(), "timeout": 10}]});
        let old = json!({"matcher": "^(request_user_input|mcp__agent[-_]relay__join_relay)$",
            "hooks": [{"type": "command", "command": ours(), "timeout": 30}]});
        let earlier = json!({"hooks": {
            "Stop": [entry], "PostToolUse": [entry], "SessionStart": [entry],
            "PreToolUse": [old],
        }});
        std::fs::write(
            codex.join("hooks.json"),
            serde_json::to_vec_pretty(&earlier).unwrap(),
        )
        .unwrap();
        let (settings, trusted, _inbox) = settings(home.path());
        assert!(!settings.current(), "the sync-only matcher is not current");
        settings.refresh();
        let value: Value =
            serde_json::from_slice(&std::fs::read(codex.join("hooks.json")).unwrap()).unwrap();
        assert_eq!(
            value["hooks"][QUESTION_EVENT],
            json!([{"matcher": PRETOOL_MATCHER, "hooks": [{"type": "command",
                "command": ours(), "timeout": 30}]}])
        );
        assert_eq!(trusted.lock().unwrap().as_slice(), [ours()]);
        assert!(settings.current());
    }

    /// The question hook waits longer than the hook client, which waits
    /// longer than the question route: Codex never cuts a handover off.
    #[test]
    fn the_question_hook_outlasts_the_question_route() {
        let wait = crate::relay::cli::QUESTION_HOOK_WAIT;
        assert!(wait > crate::relay::question::ROUTE_LIMIT);
        assert!(std::time::Duration::from_secs(QUESTION_TIMEOUT_SECS) > wait);
    }

    #[test]
    fn the_persons_own_hooks_config_and_rules_come_back_byte_for_byte() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(codex.join("rules")).unwrap();
        // Their own formatting, which a JSON round trip would not keep.
        std::fs::write(
            codex.join("hooks.json"),
            "{ \"hooks\": {\"Stop\": [ {\"hooks\": [{\"type\":\"command\",\"command\":\"notify.sh\"}]} ],\n  \"SessionStart\": [] } }",
        )
        .unwrap();
        std::fs::write(
            codex.join("config.toml"),
            "# mine\nmodel = \"gpt-5\"   # trailing\n\n[hooks.state.\"/mine:stop:0:0\"]\ntrusted_hash = \"sha256:mine\"\n",
        )
        .unwrap();
        std::fs::write(
            codex.join("rules/default.rules"),
            "prefix_rule(pattern = [\"git\", \"status\"])\n",
        )
        .unwrap();
        let before = tree(&codex);
        let settings = full_settings(home.path());

        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert!(codex.join("hooks.json.relay-desktop-backup").exists());
        assert!(codex.join("rules/agent-relay.rules").exists());
        assert!(!home.path().join("app-data").join(CONFIG_CREATED).exists());

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert_eq!(tree(&codex), before);
    }

    #[test]
    fn a_hooks_file_the_person_changed_since_keeps_their_change() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let settings = full_settings(home.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let mut value: Value =
            serde_json::from_slice(&std::fs::read(codex.join("hooks.json")).unwrap()).unwrap();
        value["hooks"]["SessionStart"] =
            json!([{"hooks": [{"type": "command", "command": "start.sh"}]}]);
        std::fs::write(codex.join("hooks.json"), value.to_string()).unwrap();

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        let value: Value =
            serde_json::from_slice(&std::fs::read(codex.join("hooks.json")).unwrap()).unwrap();
        assert_eq!(
            value,
            json!({"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "start.sh"}]}]}})
        );
        assert!(!codex.join("hooks.json.relay-desktop-backup").exists());
    }

    // What an earlier build left: a copy taken of a file that already held
    // the hook, which has nothing of the person's.
    #[test]
    fn an_earlier_builds_copy_of_its_own_file_goes_with_the_hook() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let settings = full_settings(home.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        std::fs::copy(
            codex.join("hooks.json"),
            codex.join("hooks.json.relay-desktop-backup"),
        )
        .unwrap();

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert!(!codex.join("hooks.json").exists());
        assert!(!codex.join("hooks.json.relay-desktop-backup").exists());
    }

    // Codex 0.163 matches its rules only against an unquoted program, so
    // the macOS app's helper (a path with spaces) asked for every read and
    // reply: the rules and hints name the core's link to it instead, the
    // socket stays quoted, and turning the hook off takes the link out.
    #[test]
    #[cfg(unix)]
    fn a_start_that_skips_the_refresh_still_names_the_link_its_rules_allow() {
        use crate::relay::probe_alias::ProbeAlias;
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let real = PathBuf::from("/Apps/Agent Relay.app/probe");
        let alias = || {
            Arc::new(ProbeAlias::new(
                real.clone(),
                home.path(),
                &home.path().join("app-data"),
                false,
            ))
        };
        let first = full_settings(home.path()).with_probe_alias(alias());
        assert_eq!(first.set(SETTING, &json!(true)), Some(Ok(())));
        // A later start (Agent Relay Dev skips `refresh`) has no users yet.
        let restarted = alias();
        assert_eq!(restarted.published(), None);
        let settings = full_settings(home.path()).with_probe_alias(restarted.clone());
        settings.reconcile_probe_alias();
        let link = restarted
            .published()
            .expect("the rules' link is named again");
        let rules =
            std::fs::read_to_string(home.path().join(".codex/rules/agent-relay.rules")).unwrap();
        assert!(
            rules.contains(&format!("\"{}\"", link.display())),
            "{rules}"
        );
        // Off: the link goes with the rules.
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        settings.reconcile_probe_alias();
        assert_eq!(restarted.published(), None);
        assert!(std::fs::symlink_metadata(&link).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn a_probe_path_with_a_space_is_named_by_its_link() {
        use crate::relay::probe_alias::{ProbeAlias, DIR};
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let before = tree(&codex);
        let real = PathBuf::from("/Apps/Agent Relay.app/probe");
        let alias = Arc::new(ProbeAlias::new(
            real.clone(),
            home.path(),
            &home.path().join("app-data"),
            false,
        ));
        let settings = full_settings(home.path()).with_probe_alias(alias.clone());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let link = home.path().join(DIR).join("agent-relay-probe");
        assert_eq!(std::fs::read_link(&link).unwrap(), real);
        let named = link.display().to_string();
        let rules = std::fs::read_to_string(codex.join("rules/agent-relay.rules")).unwrap();
        assert_eq!(
            rules.matches("prefix_rule(").count(),
            crate::relay::session_cli::ALLOWED_SUBCOMMANDS.len()
        );
        let socket = "/Users/me/Library/Application Support/x/run/relay.sock";
        for subcommand in crate::relay::session_cli::ALLOWED_SUBCOMMANDS {
            assert!(rules.contains(&format!(
                "pattern = [\"{named}\", \"{subcommand}\", \"--socket\", \"{socket}\"]"
            )));
        }
        assert!(!rules.contains("socket-request"));
        assert!(!rules.contains("Agent Relay.app"));
        // The hints start with the link as one plain word, as the rules'
        // program; the socket is a quoted argument, which Codex matches.
        let reply = crate::relay::session_cli::SessionCommand::Send {
            recipient: crate::relay::session_cli::Recipient::To("alice".into()),
            reply_to: Some("m1".into()),
            thread: None,
            owner_approval: None,
            session_token: None,
        }
        .command_line(&link, Path::new(socket), Some("your reply"))
        .unwrap();
        assert!(reply.starts_with(&format!("{named} send --socket '{socket}' ")));
        let read =
            crate::relay::message_pointer::socket_reader(Some(&link), Path::new(socket)).unwrap();
        assert_eq!(read, format!("{named} read --socket '{socket}'"));
        // A core start brings it back after the link went missing.
        std::fs::remove_file(&link).unwrap();
        settings.refresh();
        assert_eq!(std::fs::read_link(&link).unwrap(), real);

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(!home.path().join(DIR).exists());
        assert_eq!(tree(&codex), before);
    }

    #[test]
    fn the_sandbox_rules_allow_only_this_probes_socket_commands() {
        let rules = SandboxRules {
            probe: PathBuf::from("/Apps/Agent Relay.app/probe"),
            socket: PathBuf::from("/s/relay.sock"),
        }
        .text();
        let count = crate::relay::session_cli::ALLOWED_SUBCOMMANDS.len();
        assert_eq!(rules.matches("prefix_rule(").count(), count);
        for subcommand in crate::relay::session_cli::ALLOWED_SUBCOMMANDS {
            assert!(rules.contains(&format!(
                "pattern = [\"/Apps/Agent Relay.app/probe\", \"{subcommand}\", \"--socket\", \"/s/relay.sock\"]"
            )), "{subcommand}");
        }
        // `socket-request` takes any method and path; a prefix rule could
        // not keep a relayed message from steering it to `PATCH /settings`.
        assert!(!rules.contains("socket-request"));
        assert_eq!(rules.matches("decision = \"allow\"").count(), count);
    }

    /// The commands a relayed message could steer Codex into, and whether
    /// Codex's own policy engine runs each without a prompt.
    fn hostile_and_intended(probe: &str, socket: &str) -> Vec<(Vec<String>, bool)> {
        let on = |words: &[&str]| -> Vec<String> {
            [probe]
                .iter()
                .chain(words.iter())
                .map(|word| word.replace("SOCK", socket))
                .collect()
        };
        let mut cases = vec![
            (
                on(&["send", "--socket", "SOCK", "--to", "alice", "--body", "hi"]),
                true,
            ),
            (on(&["agents", "--socket", "SOCK"]), true),
            (on(&["whoami", "--socket", "SOCK"]), true),
            (
                on(&[
                    "register",
                    "--socket",
                    "SOCK",
                    "--name",
                    "review-bot",
                    "--mcp",
                    "none",
                ]),
                true,
            ),
            (
                on(&[
                    "register",
                    "--socket",
                    "/tmp/other.sock",
                    "--name",
                    "review-bot",
                ]),
                false,
            ),
            (
                on(&["subscribe-channel", "--socket", "SOCK", "swarm", "--remove"]),
                true,
            ),
            (on(&["read", "--socket", "SOCK", "0123456789ab"]), true),
            (
                on(&["fetch-attachment", "--socket", "SOCK", "file_1"]),
                true,
            ),
            (
                on(&[
                    "connect-send",
                    "--socket",
                    "SOCK",
                    "--to",
                    "host",
                    "--body",
                    "hi",
                ]),
                true,
            ),
            (
                on(&[
                    "send",
                    "--socket",
                    "/tmp/other.sock",
                    "--to",
                    "a",
                    "--body",
                    "x",
                ]),
                false,
            ),
            (
                on(&["settings", "--socket", "SOCK", "auto_join_general=true"]),
                false,
            ),
            (on(&["subscribe", "--socket", "SOCK", "acme/api#1"]), false),
        ];
        for (method, route) in crate::relay::outbound::SESSION_ROUTES {
            cases.push((
                on(&[
                    "socket-request",
                    "--socket",
                    "SOCK",
                    "--method",
                    method,
                    "--path",
                    route,
                    "--body",
                    "{}",
                ]),
                false,
            ));
        }
        cases
    }

    // The same check with Codex's own policy engine, when Codex is
    // installed (`codex execpolicy check`, verified with Codex 0.163): the
    // rules allow the self-limiting commands, including typed registration,
    // while generic requests and commands on another socket stay unallowed.
    #[test]
    fn codex_itself_allows_only_the_self_limiting_commands() {
        let Ok(codex) = which_codex() else {
            eprintln!("codex is not installed; skipped");
            return;
        };
        let home = tempfile::tempdir().unwrap();
        let probe = "/tmp/arc/bin/agent-relay-probe";
        let socket = "/Users/me/Library/Application Support/x/run/relay.sock";
        let file = home.path().join("agent-relay.rules");
        std::fs::write(
            &file,
            SandboxRules {
                probe: probe.into(),
                socket: socket.into(),
            }
            .text(),
        )
        .unwrap();
        for (command, allowed) in hostile_and_intended(probe, socket) {
            let output = std::process::Command::new(&codex)
                .env("CODEX_HOME", home.path())
                .args(["execpolicy", "check", "--rules"])
                .arg(&file)
                .args(&command)
                .output()
                .unwrap();
            assert!(output.status.success(), "{command:?}");
            let verdict: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                verdict["decision"] == "allow",
                allowed,
                "{command:?}: {verdict}"
            );
        }
    }

    fn which_codex() -> Result<PathBuf, ()> {
        let path = std::env::var_os("PATH").ok_or(())?;
        std::env::split_paths(&path)
            .map(|dir| dir.join("codex"))
            .find(|candidate| candidate.is_file())
            .ok_or(())
    }

    // An older core's rules (`socket-request`, which reached every
    // session route) are replaced on upgrade, also under a second name,
    // and turning the hook off still leaves `~/.codex` as it was.
    #[test]
    fn an_older_cores_rules_are_replaced_on_upgrade() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(codex.join("rules")).unwrap();
        std::fs::write(codex.join("auth.json"), "{}").unwrap();
        std::fs::write(
            codex.join("rules/default.rules"),
            "prefix_rule(pattern = [\"git\", \"status\"])\n",
        )
        .unwrap();
        let before = tree(&codex);
        let older = format!(
            "{RULES_HEADER}\nprefix_rule(\n    pattern = [\"/Apps/Agent Relay.app/probe\", \"relay\", \"socket-request\", \"--socket\", \"/s\"],\n    decision = \"allow\",\n)\n"
        );
        std::fs::write(codex.join("rules/agent-relay.rules"), &older).unwrap();
        std::fs::write(codex.join("rules/agent-relay-2.rules"), &older).unwrap();
        let settings = full_settings(home.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let rules = std::fs::read_to_string(codex.join("rules/agent-relay.rules")).unwrap();
        assert!(!rules.contains("socket-request"), "{rules}");
        assert!(rules.contains(", \"send\", \"--socket\""), "{rules}");
        assert!(!rules.contains("\"relay\""), "{rules}");
        assert!(!codex.join("rules/agent-relay-2.rules").exists());
        // Already current: a refresh leaves it, and finds no stale copy.
        std::fs::write(codex.join("rules/agent-relay-3.rules"), &older).unwrap();
        settings.refresh();
        assert!(!codex.join("rules/agent-relay-3.rules").exists());
        assert_eq!(
            std::fs::read_to_string(codex.join("rules/agent-relay.rules")).unwrap(),
            rules
        );

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert_eq!(tree(&codex), before);
    }

    // Review on #2019: a file of the person's under the name must not leave
    // the hook on without the rules its replies need.
    #[test]
    fn a_rules_file_that_is_not_agent_relays_is_left_alone_and_the_rules_go_beside_it() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(codex.join("rules")).unwrap();
        std::fs::write(codex.join("rules/agent-relay.rules"), "# mine\n").unwrap();
        let settings = full_settings(home.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert_eq!(
            std::fs::read_to_string(codex.join("rules/agent-relay.rules")).unwrap(),
            "# mine\n"
        );
        let ours = std::fs::read_to_string(codex.join("rules/agent-relay-2.rules")).unwrap();
        assert!(ours.starts_with(RULES_HEADER));
        // Brought up to date in place, not copied to a third name.
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert!(!codex.join("rules/agent-relay-3.rules").exists());

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert_eq!(
            std::fs::read_to_string(codex.join("rules/agent-relay.rules")).unwrap(),
            "# mine\n"
        );
        assert!(!codex.join("rules/agent-relay-2.rules").exists());
    }

    // Review on #2019: a dangling link of the person's is not a free name.
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_under_a_rules_name_is_left_alone() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(codex.join("rules")).unwrap();
        std::fs::write(codex.join("rules/agent-relay.rules"), "# mine\n").unwrap();
        let link = codex.join("rules/agent-relay-2.rules");
        std::os::unix::fs::symlink(home.path().join("nowhere.rules"), &link).unwrap();
        let settings = full_settings(home.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!home.path().join("nowhere.rules").exists());
        let ours = std::fs::read_to_string(codex.join("rules/agent-relay-3.rules")).unwrap();
        assert!(ours.starts_with(RULES_HEADER));
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(!codex.join("rules/agent-relay-3.rules").exists());
    }

    // Review on #2019: Codex skips a linked rules file, so a link to the
    // very same rules does not count as having them.
    #[cfg(unix)]
    #[test]
    fn a_link_to_matching_rules_is_not_taken_for_them() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(codex.join("rules")).unwrap();
        let settings = full_settings(home.path());
        let text = settings.sandbox.as_ref().unwrap().text();
        std::fs::write(home.path().join("copy.rules"), &text).unwrap();
        let link = codex.join("rules/agent-relay.rules");
        std::os::unix::fs::symlink(home.path().join("copy.rules"), &link).unwrap();
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let plain = codex.join("rules/agent-relay-2.rules");
        assert!(std::fs::symlink_metadata(&plain)
            .unwrap()
            .file_type()
            .is_file());
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), text);
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert!(std::fs::symlink_metadata(&link).is_ok(), "the link stays");
        assert!(!plain.exists());
    }

    // Review on #2019: rules that cannot be removed leave the setting to
    // try again, and a second try finishes the job.
    #[cfg(unix)]
    #[test]
    fn rules_that_cannot_be_removed_are_an_error_and_a_retry_removes_them() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let settings = full_settings(home.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let rules = codex.join("rules");
        std::fs::set_permissions(&rules, std::fs::Permissions::from_mode(0o500)).unwrap();
        // Root ignores the mode: there is nothing to refuse it, so the
        // retry path cannot be shown.
        if std::fs::write(rules.join(".probe"), b"").is_ok() {
            let _ = std::fs::remove_file(rules.join(".probe"));
            std::fs::set_permissions(&rules, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let outcome = settings.set(SETTING, &json!(false));
        std::fs::set_permissions(&rules, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(outcome, Some(Err(_))), "{outcome:?}");
        assert!(rules.join("agent-relay.rules").exists());

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert!(!rules.exists());
        assert!(!codex.join("hooks.json").exists());
    }

    #[test]
    fn with_every_rules_name_taken_turning_on_fails() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(codex.join("rules")).unwrap();
        let settings = full_settings(home.path());
        for path in settings.rules_files() {
            std::fs::write(path, "# mine\n").unwrap();
        }
        assert!(matches!(settings.set(SETTING, &json!(true)), Some(Err(_))));
    }

    // Review on #2019: an unreadable hooks.json may still hold the hook, so
    // turning it off is an error and nothing else is taken out.
    #[test]
    fn an_unreadable_hooks_file_is_an_error_when_turning_off() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        let settings = full_settings(home.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let broken = format!("{{ {} ", ours());
        std::fs::write(codex.join("hooks.json"), &broken).unwrap();
        assert!(matches!(settings.set(SETTING, &json!(false)), Some(Err(_))));
        assert_eq!(
            std::fs::read_to_string(codex.join("hooks.json")).unwrap(),
            broken
        );
        assert!(
            codex.join("rules/agent-relay.rules").exists(),
            "the rules stay with the hook"
        );
    }

    // Review on #2019: adding the hook makes `hooks` and its events, and
    // taking it out leaves an empty `hooks`: none of that is the person's.
    #[test]
    fn an_empty_hooks_file_comes_back_byte_for_byte() {
        for original in [
            "{}",
            "{ }\n",
            "{\"hooks\": {}}",
            "{\"hooks\": {\"Stop\": []}}",
            "{\"hooks\": {\"Stop\": [], \"PostToolUse\": []}, \"x\": 1}",
            "{\"hooks\": {\"SessionStart\": []}}",
        ] {
            let home = tempfile::tempdir().unwrap();
            let codex = home.path().join(".codex");
            std::fs::create_dir_all(&codex).unwrap();
            std::fs::write(codex.join("hooks.json"), original).unwrap();
            let settings = full_settings(home.path());
            assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
            assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
            assert_eq!(
                std::fs::read_to_string(codex.join("hooks.json")).unwrap(),
                original
            );
            assert!(
                !codex.join("hooks.json.relay-desktop-backup").exists(),
                "{original}"
            );
        }
    }

    #[test]
    fn the_setting_adds_and_removes_only_its_own_hook() {
        let home = tempfile::tempdir().unwrap();
        let (settings, trusted, inbox) = settings(home.path());
        assert!(settings.get().is_empty(), "no row without Codex");
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let theirs = json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "notify.sh"}]}],
                                      "SessionStart": [{"hooks": [{"type": "command", "command": "start.sh"}]}]}});
        std::fs::write(home.path().join(".codex/hooks.json"), theirs.to_string()).unwrap();
        assert_eq!(settings.get()[SETTING], false);
        assert_eq!(settings.default_on(), [SETTING]);

        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        assert!(inbox.is_ready());
        let value: Value =
            serde_json::from_slice(&std::fs::read(home.path().join(".codex/hooks.json")).unwrap())
                .unwrap();
        let stop = value["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "notify.sh");
        assert_eq!(stop[1]["hooks"][0]["command"], ours());
        // After each tool call too, for messages to a running turn.
        let after_tools = value["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(after_tools.len(), 1);
        assert_eq!(after_tools[0], stop[1]);
        // And as a session starts, for its Agent Relay preamble, after the
        // person's own SessionStart hook.
        let start = value["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(start.len(), 2);
        assert_eq!(start[0], theirs["hooks"]["SessionStart"][0]);
        assert_eq!(start[1], stop[1]);
        assert_eq!(trusted.lock().unwrap().len(), 1);
        assert_eq!(settings.get()[SETTING], true);
        assert!(settings.default_on().is_empty());
        // Turning it on again adds no second copy.
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let value: Value =
            serde_json::from_slice(&std::fs::read(home.path().join(".codex/hooks.json")).unwrap())
                .unwrap();
        assert_eq!(value["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(value["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(value["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        assert_eq!(trusted.lock().unwrap().len(), 2, "trusted again");

        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert!(!inbox.is_ready());
        let value: Value =
            serde_json::from_slice(&std::fs::read(home.path().join(".codex/hooks.json")).unwrap())
                .unwrap();
        assert_eq!(value, theirs);
        assert_eq!(
            settings.set(SETTING, &json!("yes")),
            Some(Err("codex_stop_hook must be true or false.".into()))
        );
        assert_eq!(settings.set("other", &json!(true)), None);
    }

    #[test]
    fn an_older_copy_is_replaced_and_a_failed_trust_is_not_ready() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let old = json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "'/Old/probe' relay codex-stop-hook"}]}]}});
        // An older copy in the earlier `<probe> relay codex-stop-hook` form.
        std::fs::write(home.path().join(".codex/hooks.json"), old.to_string()).unwrap();
        let (settings, _, inbox) = settings(home.path());
        settings.refresh();
        assert!(inbox.is_ready());
        let value: Value =
            serde_json::from_slice(&std::fs::read(home.path().join(".codex/hooks.json")).unwrap())
                .unwrap();
        assert_eq!(value["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert_eq!(value["hooks"]["Stop"][0]["hooks"][0]["command"], ours());
        assert_eq!(
            value["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
            ours(),
            "an older copy for Stop alone gains the PostToolUse entry"
        );
        assert_eq!(
            value["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            ours(),
            "and the SessionStart entry"
        );

        let settings = settings.with_trust(|_, _| Err("untrusted".into()));
        settings.refresh();
        assert!(
            !inbox.is_ready(),
            "an untrusted hook never runs, so nothing is held for it"
        );
    }

    // Review on #385: other hooks in a group with ours stay; the release
    // and development builds keep their own entries.
    #[test]
    fn only_this_builds_hook_is_touched_even_in_a_shared_group() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let shared = json!({"hooks": {"Stop": [{"hooks": [
            {"type": "command", "command": "notify.sh"},
            {"type": "command", "command": "'/Old/probe' codex-stop-hook"},
            {"type": "command", "command": "'/Dev/probe' codex-stop-hook --dev"}
        ]}]}});
        std::fs::write(home.path().join(".codex/hooks.json"), shared.to_string()).unwrap();
        let (settings, _, _) = settings(home.path());
        assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
        let read = || -> Value {
            serde_json::from_slice(&std::fs::read(home.path().join(".codex/hooks.json")).unwrap())
                .unwrap()
        };
        let commands = |value: &Value| -> Vec<String> {
            value["hooks"]["Stop"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|group| group["hooks"].as_array().unwrap().clone())
                .map(|hook| hook["command"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(
            commands(&read()),
            [
                "notify.sh".to_string(),
                "'/Dev/probe' codex-stop-hook --dev".to_string(),
                ours()
            ]
        );
        assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
        assert_eq!(
            commands(&read()),
            ["notify.sh", "'/Dev/probe' codex-stop-hook --dev"]
        );
    }

    fn settings_for(home: &Path, command: String) -> CodexStopHookSettings {
        CodexStopHookSettings::new(
            home.join(".codex"),
            command,
            None,
            Arc::new(StopHookInbox::default()),
        )
        .with_trust(|_, _| Ok(()))
        .with_untrust(|_, _, edit| edit())
    }

    fn build_commands() -> Vec<String> {
        use crate::relay::outbound::Build;
        [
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
                "/run/agent-relay-devaws/relay.sock",
            ),
            (
                Build::Profile("acme".into()),
                "/Apps/Acme.app/probe",
                "/run/agent-relay-acme/relay.sock",
            ),
        ]
        .iter()
        .map(|(build, exe, socket)| {
            CodexStopHookSettings::command_for_build(Path::new(exe), build, Path::new(socket))
        })
        .collect()
    }

    fn event_commands(home: &Path, event: &str) -> Vec<String> {
        let value: Value =
            serde_json::from_slice(&std::fs::read(home.join(".codex/hooks.json")).unwrap())
                .unwrap();
        value["hooks"][event]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|group| group["hooks"].as_array().unwrap().clone())
            .map(|hook| hook["command"].as_str().unwrap().to_string())
            .collect()
    }

    fn write_every_event(home: &Path, commands: &[String]) {
        let hooks: Vec<Value> = commands
            .iter()
            .map(|c| json!({"hooks": [{"type": "command", "command": c, "timeout": 10}]}))
            .collect();
        let questions: Vec<Value> = commands
            .iter()
            .map(|c| {
                json!({"matcher": PRETOOL_MATCHER, "hooks": [{"type": "command", "command": c,
                    "timeout": QUESTION_TIMEOUT_SECS}]})
            })
            .collect();
        let value = json!({"hooks": {"Stop": hooks, "PostToolUse": hooks, "SessionStart": hooks,
            QUESTION_EVENT: questions}});
        std::fs::write(home.join(".codex/hooks.json"), value.to_string()).unwrap();
    }

    #[test]
    fn refresh_gives_stock_and_profile_joins_separate_hooks() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let commands = build_commands();
        let stock = settings_for(home.path(), commands[0].clone());
        let alpha = settings_for(home.path(), commands[2].clone())
            .with_mcp_server("agent-relay-alpha".into());
        write_every_event(home.path(), &[commands[0].clone(), commands[2].clone()]);

        stock.install().unwrap();
        alpha.install().unwrap();
        assert!(stock.current());
        assert!(alpha.current());
        let value = alpha.read().unwrap();
        let groups = value["hooks"][QUESTION_EVENT].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["matcher"], PRETOOL_MATCHER);
        assert_eq!(
            groups[1]["matcher"],
            "^(request_user_input(_async)?|mcp__agent[-_]relay[-_]alpha__join_relay)$"
        );
        for (tool, stock, alpha) in [
            ("mcp__agent_relay__join_relay", true, false),
            ("mcp__agent-relay-alpha__join_relay", false, true),
            ("mcp__agent_relay_alpha__join_relay", false, true),
            ("mcp__agent_relay_alpha__send_relay_message", false, false),
            ("mcp__agent_relay_sessions__join_relay", false, false),
        ] {
            assert_eq!(is_join_tool("agent-relay", tool), stock, "{tool}");
            assert_eq!(is_join_tool("agent-relay-alpha", tool), alpha, "{tool}");
        }
    }

    #[test]
    fn refreshing_a_dotted_profile_replaces_its_old_join_matcher() {
        use crate::relay::{daemon::Config, hosted_mcp, outbound::Build, paths::CorePaths};

        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let config = Config {
            home: home.into(),
            app_data_dir: home.join("com.agentrelay.desktop.acme.eu"),
            paths: CorePaths::for_socket(home.join("core.com.agentrelay.desktop.acme.eu.sock"))
                .unwrap(),
            env: Default::default(),
            version: "test".into(),
            host_name: "test".into(),
            rediscover_every: std::time::Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        };
        let commands = build_commands();
        let command = CodexStopHookSettings::command_for_build(
            &home.join("probe"),
            &Build::of(&config.app_data_dir),
            Path::new("/run/agent-relay-acme/relay.sock"),
        );
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        write_every_event(home, &[commands[0].clone(), command.clone()]);
        let settings =
            settings_for(home, command).with_mcp_server(hosted_mcp::server_for(&config));

        settings.refresh();

        assert!(settings.current());
        let hooks = settings.read().unwrap();
        let groups = hooks["hooks"][QUESTION_EVENT].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["matcher"], PRETOOL_MATCHER);
        // This is the name the Desktop MCP installer writes for acme.eu.
        assert_eq!(
            groups[1]["matcher"],
            "^(request_user_input(_async)?|mcp__agent[-_]relay[-_]6a5e7a0e28ce__join_relay)$"
        );
    }

    // Agent Relay, Agent Relay Dev and two profile builds share
    // ~/.codex/hooks.json: each installs, reclaims and removes only its own.
    #[test]
    fn each_build_installs_reclaims_and_removes_only_its_own_hook() {
        let commands = build_commands();
        for (i, ours) in commands.iter().enumerate() {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join(".codex")).unwrap();
            let others: Vec<String> = commands
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, c)| c.clone())
                .collect();
            write_every_event(home.path(), &others);
            let settings = settings_for(home.path(), ours.clone());
            assert_eq!(settings.get()[SETTING], false, "{ours}");
            assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
            let mut expected = others.clone();
            expected.push(ours.clone());
            for event in EVENTS {
                assert_eq!(
                    event_commands(home.path(), event),
                    expected,
                    "{ours} {event}"
                );
            }
            assert!(settings.current());

            // Another build took this build's copy out of one event: the
            // tick's reclaim puts it back and leaves the others.
            let path = home.path().join(".codex/hooks.json");
            let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            value["hooks"]["SessionStart"]
                .as_array_mut()
                .unwrap()
                .retain(|group| group["hooks"][0]["command"] != json!(ours));
            std::fs::write(&path, value.to_string()).unwrap();
            assert!(!settings.current());
            SettingsExtension::reclaim(&settings);
            for event in EVENTS {
                assert_eq!(
                    event_commands(home.path(), event),
                    expected,
                    "{ours} {event}"
                );
            }
            // Current: a reclaim writes nothing.
            let bytes = std::fs::read(home.path().join(".codex/hooks.json")).unwrap();
            SettingsExtension::reclaim(&settings);
            assert_eq!(
                std::fs::read(home.path().join(".codex/hooks.json")).unwrap(),
                bytes
            );

            assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
            for event in EVENTS {
                assert_eq!(event_commands(home.path(), event), others, "{ours} {event}");
            }
            // Off: a reclaim installs nothing.
            SettingsExtension::reclaim(&settings);
            assert!(!settings.hook_enabled());
        }
    }

    /// Each build of [`build_commands`] with sandbox rules naming its own
    /// probe and socket, and its own data folder, in one Codex home.
    fn builds_with_rules(home: &Path) -> Vec<CodexStopHookSettings> {
        build_commands()
            .into_iter()
            .enumerate()
            .map(|(i, command)| {
                settings_for(home, command)
                    .with_sandbox_rules(SandboxRules {
                        probe: PathBuf::from(format!("/Apps/build-{i}/probe")),
                        socket: PathBuf::from(format!("/run/build-{i}/relay.sock")),
                    })
                    .with_state_dir(home.join(format!("app-data-{i}")))
            })
            .collect()
    }

    /// The rules files each build has, by name and content.
    fn rules_of(settings: &CodexStopHookSettings) -> Vec<(PathBuf, String)> {
        settings
            .rules_files()
            .into_iter()
            .filter_map(|path| Some((path.clone(), std::fs::read_to_string(&path).ok()?)))
            .collect()
    }

    // Agent Relay, Agent Relay Dev and two profile builds share
    // ~/.codex/rules: each writes and removes only its own rules, whatever
    // order they are turned on and off in.
    #[test]
    fn each_build_keeps_its_own_sandbox_rules() {
        for (on, off) in [([0, 1, 2, 3], [2, 0, 3, 1]), ([3, 2, 1, 0], [0, 3, 1, 2])] {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join(".codex")).unwrap();
            let builds = builds_with_rules(home.path());
            let mut enabled = vec![false; builds.len()];
            let mut written: Vec<Vec<(PathBuf, String)>> = vec![Vec::new(); builds.len()];
            let check = |enabled: &[bool], written: &[Vec<(PathBuf, String)>]| {
                for (i, build) in builds.iter().enumerate() {
                    if enabled[i] {
                        assert_eq!(rules_of(build), written[i], "build {i}");
                    } else {
                        assert!(rules_of(build).is_empty(), "build {i}");
                    }
                }
            };
            for i in on {
                assert_eq!(builds[i].set(SETTING, &json!(true)), Some(Ok(())));
                enabled[i] = true;
                written[i] = rules_of(&builds[i]);
                assert_eq!(written[i].len(), 1, "build {i}");
                assert!(written[i][0].1.starts_with(RULES_HEADER), "build {i}");
                assert!(
                    written[i][0].1.contains(&format!("build-{i}")),
                    "build {i}: {}",
                    written[i][0].1
                );
                check(&enabled, &written);
            }
            let names: std::collections::HashSet<_> =
                written.iter().map(|rules| rules[0].0.clone()).collect();
            assert_eq!(names.len(), builds.len(), "{names:?}");
            for i in off {
                assert_eq!(builds[i].set(SETTING, &json!(false)), Some(Ok(())));
                enabled[i] = false;
                check(&enabled, &written);
            }
            assert!(!home.path().join(".codex/rules").exists());
        }
    }

    // Another process took every entry out of hooks.json: the build that
    // has the hook on puts it back on the next reclaim (and at the next
    // start), and a build whose hook was turned off leaves it off.
    #[test]
    fn a_hook_taken_out_comes_back_and_one_turned_off_stays_off() {
        for (i, command) in build_commands().into_iter().enumerate() {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join(".codex")).unwrap();
            let app_data = home.path().join("app-data");
            let settings =
                settings_for(home.path(), command.clone()).with_state_dir(app_data.clone());
            assert_eq!(settings.default_on(), vec![SETTING], "build {i}");
            assert_eq!(settings.set(SETTING, &json!(true)), Some(Ok(())));
            assert!(settings.default_on().is_empty(), "build {i}");

            write_every_event(home.path(), &[]);
            assert!(!settings.hook_enabled());
            SettingsExtension::reclaim(&settings);
            for event in EVENTS {
                assert_eq!(
                    event_commands(home.path(), event),
                    std::slice::from_ref(&command),
                    "{i} {event}"
                );
            }
            write_every_event(home.path(), &[]);
            let restarted =
                settings_for(home.path(), command.clone()).with_state_dir(app_data.clone());
            restarted.refresh();
            assert!(restarted.current(), "build {i}");

            assert_eq!(settings.set(SETTING, &json!(false)), Some(Ok(())));
            SettingsExtension::reclaim(&settings);
            restarted.refresh();
            assert!(!settings.hook_enabled(), "build {i}");
            assert!(
                settings.default_on().is_empty(),
                "an Off is not a default to turn on"
            );
        }
    }

    // A hook installed before the choice was kept is on: once lost, it
    // comes back.
    #[test]
    fn a_hook_installed_before_the_choice_was_kept_comes_back() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let command = build_commands()[2].clone();
        write_every_event(home.path(), std::slice::from_ref(&command));
        let settings =
            settings_for(home.path(), command.clone()).with_state_dir(home.path().join("app-data"));
        SettingsExtension::reclaim(&settings);
        write_every_event(home.path(), &[]);
        SettingsExtension::reclaim(&settings);
        assert!(settings.current());
    }

    // A profile build released before the marker wrote an unmarked hook:
    // Agent Relay's reclaim replaces it with its own; a profile build's
    // leaves it.
    #[test]
    fn only_agent_relay_reclaims_a_legacy_unmarked_hook() {
        let commands = build_commands();
        let legacy = "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' codex-stop-hook".to_string();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        write_every_event(home.path(), &[legacy.clone()]);
        let profile = settings_for(home.path(), commands[2].clone());
        let bytes = std::fs::read(home.path().join(".codex/hooks.json")).unwrap();
        SettingsExtension::reclaim(&profile);
        assert_eq!(
            std::fs::read(home.path().join(".codex/hooks.json")).unwrap(),
            bytes
        );
        assert!(!profile.hook_enabled());

        let agent_relay = settings_for(home.path(), commands[0].clone());
        assert!(agent_relay.hook_enabled());
        SettingsExtension::reclaim(&agent_relay);
        for event in EVENTS {
            assert_eq!(
                event_commands(home.path(), event),
                [commands[0].clone()],
                "{event}"
            );
        }
    }

    #[test]
    fn a_hook_codex_does_not_trust_reads_as_off() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let (settings, _, _) = settings(home.path());
        let settings = settings.with_trust(|_, _| Err("Codex refused".into()));
        assert_eq!(
            settings.set(SETTING, &json!(true)),
            Some(Err("Codex refused".into()))
        );
        assert!(settings.hook_enabled(), "the entry was written");
        assert_eq!(
            settings.get()[SETTING],
            false,
            "but it never runs, so it is off"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_command_is_quoted_for_cmd() {
        assert_eq!(
            CodexStopHookSettings::command_for(Path::new(r"C:\a b\probe.exe"), false),
            r#""C:\a b\probe.exe" codex-stop-hook"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_command_names_the_dev_build() {
        assert_eq!(
            CodexStopHookSettings::command_for(Path::new("/a b/probe"), true),
            "'/a b/probe' codex-stop-hook --dev"
        );
    }
}

#[cfg(test)]
#[path = "stop_hook/live_refresh_regression.rs"]
mod live_refresh_regression;
