//! Claude Code. A spawned Claude is `claude -p --input-format stream-json
//! --output-format stream-json` in its own process session, its input held
//! open by a small shell that exits with it
//! (`spawn::launch::start_with_input`). The verified machine owner's
//! messages are written into that input as its own user turns, and its
//! permission prompts come back on its output for the owner to answer
//! through Relay (`channel`, `requests`). Every agent's messages, the one
//! that asked for it included, reach it through the peer inbox it publishes
//! like a terminal session. On Linux under a
//! systemd user manager it runs in a transient scope of its own, outside
//! the core's cgroup, so it outlives a core restart.
//!
//! Watching it: its process, by pid and start time. Claude Code's registry
//! `status` for the session, else the tail of its stream-json output, says
//! whether a turn runs.
//!
//! Joining and taking it over (`handover`): the apps follow its stream-json
//! output as its transcript, and a take over stops it so the person resumes
//! the session (`claude --resume <id>`) in Terminal or Claude Desktop.

use super::{
    Builtin, Descriptor, FullAccess, HandoverFacet, HarnessAdapter, HarnessContext, HarnessId,
    Installed, SpawnFacet,
};
use crate::relay::claude::{self as claude_code, AgentEnvironment, ClaudeConfig};
use crate::relay::claude_dirs::Origin;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::ProcessTable;
use crate::relay::spawn::account::SpawnAccount;
use crate::relay::spawn::intents::Intent;
use crate::relay::spawn::launch::{
    start_scoped_or_plain, start_with_input, stop_process, Launch, LaunchError, Launched, Message,
    SpawnedProcess, Started, TaskHandoff,
};
use crate::relay::spawn::lifecycle::{self, Observation};
use crate::relay::spawn::observe::{read_tail, Watched};
use crate::relay::state::{ProcessLiveness, WorkState};
use crate::relay::store::{SessionKind, Target};
use channel::SendError;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const ID: HarnessId = HarnessId("claude");

pub const DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    label: "Claude",
    full_access: Some(FullAccess {
        detail: "Spawned Claude runs with --dangerously-skip-permissions. Off lets it edit files; anything else that would ask goes to the agent that spawned it, or to you if that agent cannot answer it.",
        default: true,
    }),
    billing: true,
};

mod sessions;
pub(super) const REGISTRATION: super::Registration = super::Registration::with_sessions(
    BUILTIN,
    crate::relay::sessions::SessionPartition::Claude,
    &sessions::Sessions,
);

pub const BUILTIN: Builtin = Builtin {
    descriptor: &DESCRIPTOR,
    adapter,
};

fn adapter(cx: &HarnessContext) -> Arc<dyn HarnessAdapter> {
    Arc::new(ClaudeAdapter::new(cx))
}

/// How long a new Claude process gets to publish its session and show
/// that it took its first message. Kept under Relaycast's 30 s dispatch
/// timeout, after which it may dispatch the spawn again and reject this
/// node's late answer.
const READY_TIMEOUT: Duration = Duration::from_secs(20);

/// Why no relay-ready session record matched a Claude process (a record
/// for its session, pid and start time, with a messaging socket): it ended
/// (or its pid went to another process) first, or it was still running at
/// the deadline; with how much it had written to `log` by then.
fn not_ready(ended: bool, log: &Path) -> String {
    let what = if ended {
        "ended before a matching relay-ready session record appeared".to_owned()
    } else {
        format!(
            "was still running but no matching relay-ready session record appeared within {} s",
            READY_TIMEOUT.as_secs()
        )
    };
    let written = std::fs::metadata(log).map_or_else(
        |_| "no output".to_owned(),
        |log| format!("{} bytes of output", log.len()),
    );
    format!("Claude Code {what} ({written}); see {}", log.display())
}

/// How much of a log's end is read.
const LOG_TAIL: u64 = 64 * 1024;
/// How much of a log's start is read for the first message's receipt: its
/// `init` event lists the tools, skills and MCP servers, so it can be long.
const LOG_HEAD: u64 = 1024 * 1024;

/// Claude Code on this computer.
pub struct ClaudeAdapter {
    pub claude: ClaudeConfig,
    pub table: Arc<dyn ProcessTable>,
    pub environment: Option<AgentEnvironment>,
    /// Where each spawned Claude writes its stream-json output,
    /// `<session id>.jsonl`.
    pub logs: PathBuf,
    pub systemd_run: Option<PathBuf>,
}

impl ClaudeAdapter {
    pub fn new(cx: &HarnessContext) -> ClaudeAdapter {
        ClaudeAdapter {
            claude: ClaudeConfig::from_env(&|key| cx.var(key), &cx.home),
            table: cx.table.clone(),
            environment: cx.environment.clone(),
            logs: cx.spawn_logs(),
            systemd_run: cx.systemd_run.clone(),
        }
    }

    /// Ready once Claude Code publishes this session for the process it
    /// started, `launched` (`pid` at its start time). It gives up when that
    /// process ends or its pid is taken by another, or in time, and then
    /// stops only that process: one whose start time was never read cannot
    /// be told from a process that took its pid, so it is not signalled.
    fn wait_ready(
        &self,
        session_id: &str,
        pid: i32,
        launched: Option<SpawnedProcess>,
        log: &Path,
        deadline: Instant,
    ) -> Result<SpawnedProcess, String> {
        let ours = |process: &SpawnedProcess| launched.is_none_or(|launched| launched == *process);
        loop {
            let process =
                claude_code::terminal_session(&self.claude, self.table.as_ref(), session_id)
                    .filter(|session| session.pid == pid)
                    .and_then(|session| self.table.process(session.pid))
                    .map(SpawnedProcess::of)
                    .filter(ours);
            if let Some(process) = process {
                return Ok(process);
            }
            let replaced =
                launched.is_some_and(|launched| !launched.is(self.table.process(launched.pid)));
            // Exited but unreaped (a container whose init never reaps)
            // keeps its pid and start time: ended, not slow.
            let gone = self.table.process_gone(pid) || self.table.zombie(pid);
            if replaced || gone || Instant::now() >= deadline {
                if let Some(launched) = launched {
                    stop_process(self.table.as_ref(), launched.pid, Some(launched.start));
                }
                return Err(not_ready(replaced || gone, log));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Confirmed once `process`'s stream-json output shows it took its
    /// first message (`task_taken`), by `deadline`; unconfirmed when it does
    /// not by then or the process ends first. It only reads: the message is
    /// never written again.
    fn wait_taken(
        &self,
        session_id: &str,
        process: SpawnedProcess,
        log: &Path,
        deadline: Instant,
    ) -> TaskHandoff {
        loop {
            // What it wrote before ending still counts, so the log is read
            // before the process is checked.
            let ended =
                !process.is(self.table.process(process.pid)) || self.table.zombie(process.pid);
            if read_head(log, LOG_HEAD).is_some_and(|head| task_taken(&head, session_id)) {
                return TaskHandoff::Confirmed;
            }
            if ended || Instant::now() >= deadline {
                return TaskHandoff::Unconfirmed("input");
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn log_state(&self, session_id: &str) -> Option<WorkState> {
        session_log_state(&self.logs, session_id)
    }

    /// A native turn into a spawned Claude's own input, once it is idle.
    fn deliver_native(&self, session: &str, message: &Message) -> InjectOutcome {
        self.deliver_native_checked(session, message, &|| true)
    }

    fn deliver_native_checked(
        &self,
        session: &str,
        message: &Message,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        deliver_native_checked(&self.logs, session, message.text, message.message_id, admit)
    }

    fn observe_one(&self, agent: &Watched) -> Observation {
        let Some(process) = agent.process else {
            return Observation {
                process: ProcessLiveness::Unknown,
                work: WorkState::Unknown,
                turn_in_progress: false,
            };
        };
        if !agent.alive {
            // Ended: cleanly after a turn's result, or with one running.
            let turn_in_progress = self.log_state(&agent.target.id) != Some(WorkState::Idle);
            return Observation {
                process: ProcessLiveness::Exited,
                work: lifecycle::ended_work(turn_in_progress),
                turn_in_progress,
            };
        }
        let registry =
            claude_code::terminal_session(&self.claude, self.table.as_ref(), &agent.target.id)
                .filter(|session| session.pid == process.pid)
                .and_then(|session| session.status)
                .map(|status| registry_status(&status))
                .filter(|state| *state != WorkState::Unknown);
        let work = registry
            .or_else(|| self.log_state(&agent.target.id))
            .unwrap_or(WorkState::Unknown);
        Observation {
            process: ProcessLiveness::Running,
            work,
            turn_in_progress: work == WorkState::Working,
        }
    }
}

impl HarnessAdapter for ClaudeAdapter {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn detect(&self) -> Installed {
        match self.claude.executable {
            Some(_) => Installed::Yes,
            None => Installed::No,
        }
    }

    fn spawn(&self) -> Option<&dyn SpawnFacet> {
        Some(self)
    }
}

impl SpawnFacet for ClaudeAdapter {
    fn owns(&self, target: &Target) -> bool {
        target.kind == SessionKind::ClaudeTerminal
    }

    fn launch(&self, launch: &Launch, started: Started) -> Result<Launched, LaunchError> {
        let Some(executable) = self.claude.executable.clone() else {
            return Err(LaunchError::Unavailable(
                "Claude Code is not installed on this computer".into(),
            ));
        };
        std::fs::create_dir_all(&self.logs).map_err(|error| {
            LaunchError::Failed(format!("could not make the spawn log folder: {error}"))
        })?;
        let session_id = &launch.session_id;
        let log = channel::log_path(&self.logs, session_id);
        let fifo = channel::input_path(&self.logs, session_id);
        let mut environment: BTreeMap<String, String> = std::env::vars().collect();
        if let Some(agent_environment) = &self.environment {
            environment = agent_environment("claude", environment);
        }
        let mut environment = crate::relay::workspace::without_workspace_key_env(environment);
        // After the desktop's hook, so the chosen login wins over its choice.
        if let Some(account) = &launch.account {
            let implicit = crate::relay::paths::home()
                .map(|home| home.join(".claude"))
                .ok();
            account_environment(&mut environment, account, implicit.as_deref());
        }
        environment.insert(
            "AGENT_RELAY_SPAWN_INPUT".into(),
            first_message(&launch.text),
        );
        // Its turns' state on its output, so a native turn waits for idle.
        environment.insert("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS".into(), "1".into());
        let mut arguments = arguments(session_id, launch.fork.as_deref(), launch.full_access);
        apply_model_options(&mut arguments, &mut environment, &launch.model_options);
        let unit = crate::relay::spawn::launch::scope_unit(session_id);
        let start = |scope: Option<(&Path, &str)>| {
            start_with_input(
                scope,
                &executable,
                &arguments,
                &fifo,
                &log,
                &launch.directory,
                &environment,
            )
        };
        // Without a scope it would end with the core on the next restart;
        // a manager that refuses one still leaves it running until then.
        let pid = match &self.systemd_run {
            Some(systemd_run) => start_scoped_or_plain(systemd_run, &unit, start),
            None => start(None),
        };
        let pid = pid.map_err(|error| {
            LaunchError::Failed(super::diagnostics::launch_failure(
                &format!("Claude Code could not start: {error}"),
                &executable,
                &arguments,
                &log,
            ))
        })?;
        let target = Target::new(SessionKind::ClaudeTerminal, session_id.clone());
        // Its identity, read once now, is what proves it ours later.
        let launched = self.table.process(pid).map(SpawnedProcess::of);
        started(&target, launched);
        let deadline = Instant::now() + READY_TIMEOUT;
        let process = self
            .wait_ready(session_id, pid, launched, &log, deadline)
            .map_err(|reason| {
                LaunchError::Failed(super::diagnostics::launch_failure(
                    &reason,
                    &executable,
                    &arguments,
                    &log,
                ))
            })?;
        // The first message was on its input before it started; stream-json
        // has no receipt for it, so its output is the evidence.
        let task = self.wait_taken(session_id, process, &log, deadline);
        Ok(Launched {
            target,
            process: Some(process),
            task,
        })
    }

    /// Every Claude config folder the core watches (`claude_dirs`), the
    /// default first, each with the person's sharing choice.
    fn accounts(&self) -> Option<Vec<SpawnAccount>> {
        Some(
            self.claude
                .dirs
                .watched(&self.claude.home)
                .into_iter()
                .map(|dir| SpawnAccount::new(dir.path, dir.origin == Origin::Default, dir.shared))
                .collect(),
        )
    }

    /// A Claude Code session whose transcript is in this login's
    /// `projects/`, where `--resume` finds it, by the folder it ran in.
    fn fork_directory(&self, target: &Target) -> Option<PathBuf> {
        if target.kind != SessionKind::ClaudeTerminal {
            return None;
        }
        let (transcript, live) =
            claude_code::transcript::path(&self.claude, self.table.as_ref(), &target.id)?;
        if !transcript.starts_with(self.claude.projects()) {
            return None;
        }
        let directory = live.and_then(|session| session.cwd).or_else(|| {
            read_head(&transcript, LOG_HEAD)?
                .split(|byte| *byte == b'\n')
                .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                .find_map(|entry| entry["cwd"].as_str().map(str::to_string))
        })?;
        let directory = PathBuf::from(directory);
        directory.is_absolute().then_some(directory)
    }

    /// By the process it started or the session it published.
    fn find(&self, intent: &Intent) -> Option<(Target, Option<SpawnedProcess>)> {
        let process = intent.process.or_else(|| {
            let session = claude_code::terminal_session(
                &self.claude,
                self.table.as_ref(),
                &intent.session_id,
            )?;
            self.table.process(session.pid).map(SpawnedProcess::of)
        })?;
        let target = Target::new(SessionKind::ClaudeTerminal, intent.session_id.clone());
        Some((target, Some(process)))
    }

    fn alive(&self, _: &Target, process: Option<&SpawnedProcess>) -> bool {
        process.is_some_and(|process| {
            process.is(self.table.process(process.pid)) && !self.table.zombie(process.pid)
        })
    }

    fn stop(&self, _: &Target, process: Option<&SpawnedProcess>) {
        if let Some(process) = process {
            stop_process(self.table.as_ref(), process.pid, Some(process.start));
        }
    }

    fn observe(&self, agents: &[Watched]) -> Vec<Observation> {
        agents.iter().map(|agent| self.observe_one(agent)).collect()
    }

    fn native_input(&self, target: &Target) -> bool {
        self.owns(target) && channel::has_input(&self.logs, &target.id)
    }

    /// A native message through its own input; anything else, and a Claude
    /// spawned before it had one, through its peer inbox.
    fn deliver(&self, target: &Target, message: &Message) -> Option<InjectOutcome> {
        (message.native && self.native_input(target))
            .then(|| self.deliver_native(&target.id, message))
    }

    fn owner_native_supported(&self, target: &Target) -> bool {
        self.owns(target)
    }
    fn deliver_checked(
        &self,
        target: &Target,
        message: &Message,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        (message.native && self.native_input(target))
            .then(|| self.deliver_native_checked(&target.id, message, admit))
    }

    fn poll_requests(&self, target: &Target) -> Option<bool> {
        self.owns(target)
            .then(|| channel::poll(&self.logs, &target.id) == channel::Poll::Live)
    }

    fn handover(&self) -> Option<&dyn HandoverFacet> {
        Some(self)
    }
}

/// What signs Claude Code in without its config folder's login: API keys,
/// OAuth and session tokens (or descriptors carrying them), identity
/// tokens, and the switches to another provider's credentials. A spawn
/// that names an account runs under that folder's login alone, so none of
/// them reaches it (Claude Code 2.1 reads each of these).
pub const LOGIN_OVERRIDES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
];

/// Runs a spawned Claude under the login in `account`: its
/// `CLAUDE_CONFIG_DIR`, with every [`LOGIN_OVERRIDES`] variable removed.
/// `implicit` is the folder Claude Code uses with no `CLAUDE_CONFIG_DIR`
/// at all (`~/.claude`): for that folder the variable is removed rather
/// than set, because Claude Code keys its stored login (the macOS
/// keychain entry, `~/.claude.json`) on whether the variable is set, and
/// setting it to the default folder would find no login there.
pub fn account_environment(
    environment: &mut BTreeMap<String, String>,
    account: &Path,
    implicit: Option<&Path>,
) {
    environment.retain(|key, _| {
        !LOGIN_OVERRIDES
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
            && !key.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR")
    });
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if implicit.is_some_and(|implicit| real(implicit) == real(account)) {
        return;
    }
    environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        account.to_string_lossy().into_owned(),
    );
}

/// `claude -p` reading and writing stream-json, its input echoed into its
/// output so its transcript shows what it was asked. It names its session,
/// so the core knows it before Claude Code publishes it. Its permission
/// prompts, MCP elicitations and dialogs come to the core on its output
/// (`--permission-prompt-tool stdio`) rather than being refused. Like the
/// broker's workers it loads the person's own MCP servers and connectors.
/// A fork resumes `fork`'s transcript into its own new session
/// (`--fork-session`), leaving the original untouched.
pub fn arguments(session_id: &str, fork: Option<&str>, full_access: bool) -> Vec<String> {
    let mut arguments: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
        "--session-id",
        session_id,
        "--permission-prompt-tool",
        "stdio",
    ]
    .map(String::from)
    .to_vec();
    if let Some(source) = fork {
        arguments.extend(["--resume".into(), source.into(), "--fork-session".into()]);
    }
    if full_access {
        arguments.push("--dangerously-skip-permissions".into());
    } else {
        arguments.extend(["--permission-mode".into(), "acceptEdits".into()]);
    }
    arguments
}

fn apply_model_options(
    arguments: &mut Vec<String>,
    environment: &mut BTreeMap<String, String>,
    options: &crate::relay::spawn::wire::ModelOptions,
) {
    if let Some(model) = &options.model {
        arguments.extend(["--model".into(), model.clone()]);
    }
    if let Some(effort) = &options.reasoning_effort {
        // An inherited effort can take precedence over the CLI flag.
        environment.retain(|key, _| !key.eq_ignore_ascii_case("CLAUDE_CODE_EFFORT_LEVEL"));
        arguments.extend(["--effort".into(), effort.clone()]);
    }
}

/// The stream-json line that is the agent's first message.
pub fn first_message(text: &str) -> String {
    serde_json::json!({
        "type": "user",
        "message": {"role": "user", "content": text},
    })
    .to_string()
}

/// Whether a headless Claude's stream-json output shows it took the first
/// message of `session_id`: an event of that session that Claude Code
/// writes only once it has read a message and begun its turn, `system`
/// `init` (written at the start of each turn, not at launch), an
/// `assistant` message or a turn's `result`. Nothing but the first message
/// is on its input before the spawn is answered, so the first such event is
/// that message's. Lines that do not parse (a partial last line) are not
/// evidence.
pub fn task_taken(head: &[u8], session_id: &str) -> bool {
    head.split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|event| event["session_id"].as_str() == Some(session_id))
        .any(|event| match event["type"].as_str() {
            Some("system") => event["subtype"] == "init",
            Some("assistant" | "result") => true,
            _ => false,
        })
}

/// What `path` holds from `offset` on.
fn read_from(path: &Path, offset: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut rest = Vec::new();
    file.read_to_end(&mut rest).ok()?;
    Some(rest)
}

/// Up to `bytes` from the start of `path`.
fn read_head(path: &Path, bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(bytes)
        .read_to_end(&mut head)
        .ok()?;
    Some(head)
}

/// Claude Code's registry `status` for a session.
pub fn registry_status(status: &str) -> WorkState {
    let status = status.to_ascii_lowercase();
    match status.as_str() {
        "busy" | "working" | "running" => WorkState::Working,
        // `shell`: idle with a background shell still running.
        "idle" | "shell" => WorkState::Idle,
        _ if status.contains("wait")
            || status.contains("permission")
            || status.contains("approval") =>
        {
            WorkState::Waiting
        }
        _ => WorkState::Unknown,
    }
}

/// What the tail of a headless Claude's stream-json output says. Its last
/// `session_state_changed` says it outright; without one, a `result` last
/// means its turn ended (idle), a control request that it waits for an
/// answer, and any other turn event after it that a turn runs. Bookkeeping
/// Claude Code writes between turns too is passed over. `None` when no such
/// event is readable.
pub fn log_state(tail: &[u8]) -> Option<WorkState> {
    tail.split(|byte| *byte == b'\n')
        .rev()
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find_map(|event| event_state(&event))
}

fn event_state(event: &Value) -> Option<WorkState> {
    if event["subtype"] == "session_state_changed" {
        return match event["state"].as_str()? {
            "idle" => Some(WorkState::Idle),
            "running" => Some(WorkState::Working),
            "requires_action" => Some(WorkState::Waiting),
            _ => None,
        };
    }
    match event["type"].as_str()? {
        "result" => Some(WorkState::Idle),
        "control_request" => Some(WorkState::Waiting),
        "system" if event["subtype"] != "init" => None,
        "command_lifecycle"
        | "rate_limit_event"
        | "prompt_suggestion"
        | "control_response"
        | "control_cancel_request" => None,
        _ => Some(WorkState::Working),
    }
}

/// Current turn state from `session_id`'s stream-json output log.
fn session_log_state(logs: &Path, session_id: &str) -> Option<WorkState> {
    let tail = read_tail(&channel::log_path(logs, session_id), LOG_TAIL)?;
    log_state(&tail)
}

/// Writes a native user turn into a spawned Claude's stream-json stdin FIFO
/// once it is idle.
pub(crate) fn deliver_native(
    logs: &Path,
    session: &str,
    text: &str,
    message_id: &str,
) -> InjectOutcome {
    deliver_native_checked(logs, session, text, message_id, &|| true)
}

/// Writes a native user turn into a spawned Claude's stream-json stdin FIFO
/// once it is idle, checking `admit` immediately before writing.
pub(crate) fn deliver_native_checked(
    logs: &Path,
    session: &str,
    text: &str,
    message_id: &str,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
) -> InjectOutcome {
    if !channel::reading(logs, session) {
        return InjectOutcome::Waiting("Claude is not running".into());
    }
    if requests::waiting(session) {
        return InjectOutcome::WaitingForTurn(
            "Claude is waiting for an answer to its request".into(),
        );
    }
    if channel::starting(logs, session) || session_log_state(logs, session) != Some(WorkState::Idle)
    {
        return InjectOutcome::WaitingForTurn("Claude is finishing its current turn".into());
    }
    match channel::submit_checked(logs, session, text, message_id, admit) {
        Ok(()) => InjectOutcome::Delivered,
        Err(SendError::Admission(outcome)) => outcome,
        Err(SendError::Closed) => InjectOutcome::Waiting("Claude is not running".into()),
        Err(SendError::NotWritten(reason)) => InjectOutcome::Retry(reason),
        Err(SendError::Partial(reason)) => InjectOutcome::InDoubt(reason),
    }
}

pub mod channel;
pub mod handover;
pub mod requests;
#[cfg(test)]
mod tests;
