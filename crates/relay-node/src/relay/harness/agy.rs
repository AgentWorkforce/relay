//! Antigravity CLI (`agy`). A spawned agy is one long-lived headless chat,
//! `agy --input-format stream-json --output-format stream-json -p=` in the
//! workspace, its input held open by a small shell that exits with it
//! (`spawn::launch::start_with_input`), so the chat stays open between
//! turns. Each relay turn is one line on that input,
//! `{"event":"user","message":{"content":…}}`, and agy writes its own
//! stream-json events (`init`, `step_update`, `result`) to
//! `agy-<launch>.jsonl` beside the other spawn logs.
//!
//! agy names the conversation itself: the `init` event of the first turn
//! carries its `conversation_id`. The spawn's session is that conversation,
//! `Target(Antigravity, <conversation id>)`, the same target the core
//! discovers for any `agy` chat it trusts (`relay::antigravity`), so a
//! spawned chat is one agent, never a second one beside the discovered
//! chat. `agy-<conversation id>.spawn` records which launch's files are the
//! conversation's: only a conversation with such a record is this
//! harness's to watch and stop.
//!
//! Later messages: while the chat is idle between turns (its last event a
//! `result`), the message is claimed from the Antigravity hook inbox
//! (`antigravity::claim_input`) and written to its input as the next turn.
//! While a turn runs, agy's lifecycle hooks are the route
//! (`antigravity::send`): a Stop or PostToolUse hook hands the message into
//! the running turn when the person has Antigravity hooks on, and it waits
//! for the turn to end otherwise.
//!
//! Watching it: its process, by pid and start time; its output's last event
//! says whether a turn runs.

use super::claude::channel::{self, SendError};
use super::{
    Builtin, Descriptor, FullAccess, HarnessAdapter, HarnessContext, HarnessId, Installed,
    SpawnFacet,
};
use crate::relay::antigravity::AntigravityConfig;
use crate::relay::claude::AgentEnvironment;
use crate::relay::inject::{InjectOutcome, NativeAdmission};
use crate::relay::process::ProcessTable;
use crate::relay::spawn::intents::Intent;
use crate::relay::spawn::launch::{
    start_scoped_or_plain, start_with_input, stop_process, Launch, LaunchError, Launched, Message,
    SpawnedProcess, Started, TaskHandoff,
};
use crate::relay::spawn::lifecycle::{self, Observation};
use crate::relay::spawn::observe::{read_tail, Watched};
use crate::relay::state::{ProcessLiveness, WorkState};
use crate::relay::store::{is_uuid, SessionKind, Target};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

pub const ID: HarnessId = HarnessId("agy");

pub const DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    label: "Antigravity CLI",
    full_access: Some(FullAccess {
        detail: "Spawned agy runs with --dangerously-skip-permissions. Off uses its accept-edits mode, which lets it edit files; anything else that would ask for approval cannot be answered remotely.",
        default: true,
    }),
    billing: true,
};

pub const BUILTIN: Builtin = Builtin {
    descriptor: &DESCRIPTOR,
    adapter,
};

fn adapter(cx: &HarnessContext) -> Arc<dyn HarnessAdapter> {
    Arc::new(AgyAdapter::new(cx))
}

/// How long a new agy gets to name its conversation and take its first
/// message: under Relaycast's 30 s dispatch timeout, after which it may
/// dispatch the spawn again and reject this node's late answer.
const READY_TIMEOUT: Duration = Duration::from_secs(25);
/// How much of a log's end is read first for its state.
const LOG_TAIL: u64 = 64 * 1024;
/// How far back a log is read for its last whole event: a turn's `result`
/// carries its whole answer, so it can be much longer than `LOG_TAIL`.
const LOG_EVENT_MAX: u64 = 32 * 1024 * 1024;
/// How much of a log's start is read for its conversation: the first
/// `init` event lists every tool, so it can be long.
const LOG_HEAD: u64 = 1024 * 1024;
/// How long a turn written but not yet seen starting holds later ones back.
const START_WAIT: Duration = Duration::from_secs(120);

/// The Antigravity CLI on this computer.
pub struct AgyAdapter {
    pub executable: Option<PathBuf>,
    pub table: Arc<dyn ProcessTable>,
    pub environment: Option<AgentEnvironment>,
    /// Where each spawned agy's files are: `agy-<launch>.jsonl` (its
    /// output), `agy-<launch>.input` (its input) and
    /// `agy-<conversation>.spawn` (which launch a conversation is).
    pub logs: PathBuf,
    pub systemd_run: Option<PathBuf>,
    /// The core's Antigravity hook inbox, claimed from before a message is
    /// written to the input.
    pub antigravity: Option<AntigravityConfig>,
    /// How long a launch waits for agy to name its conversation.
    pub ready_timeout: Duration,
}

impl AgyAdapter {
    pub fn new(cx: &HarnessContext) -> AgyAdapter {
        AgyAdapter {
            executable: find_executable(&cx.env, &cx.home),
            table: cx.table.clone(),
            environment: cx.environment.clone(),
            logs: cx.spawn_logs(),
            systemd_run: cx.systemd_run.clone(),
            antigravity: cx.antigravity.clone(),
            ready_timeout: READY_TIMEOUT,
        }
    }

    /// The name of `id`'s files (`agy-<launch>`): a conversation by the
    /// launch it records, a launch not yet bound by its own id. `None` for
    /// a session no agy spawn of this computer started.
    fn channel(&self, id: &str) -> Option<String> {
        if !safe_id(id) {
            return None;
        }
        let launch = match std::fs::read_to_string(self.logs.join(format!("agy-{id}.spawn"))) {
            Ok(launch) => launch.trim().to_owned(),
            Err(_) => id.to_owned(),
        };
        let name = format!("agy-{launch}");
        (safe_id(&launch) && channel::log_path(&self.logs, &name).is_file()).then_some(name)
    }

    /// Records that conversation `sid` is launch `launch`'s, whole or not
    /// at all.
    fn bind(&self, sid: &str, launch: &str) -> std::io::Result<()> {
        let path = self.logs.join(format!("agy-{sid}.spawn"));
        if std::fs::read_to_string(&path).is_ok_and(|bound| bound.trim() == launch) {
            return Ok(());
        }
        let partial = self.logs.join(format!(".agy-{sid}.spawn"));
        std::fs::write(&partial, launch)?;
        std::fs::rename(partial, path)
    }

    fn log_state(&self, name: &str) -> Option<WorkState> {
        last_state(
            &channel::log_path(&self.logs, name),
            LOG_TAIL,
            LOG_EVENT_MAX,
        )
    }

    /// Whether `sid`'s chat is between turns: reading its input, no turn
    /// written and not yet begun, and its last event a turn's `result`.
    fn idle(&self, name: &str) -> bool {
        !starting(&self.logs, name) && self.log_state(name) == Some(WorkState::Idle)
    }

    /// Waits for agy's output to name the conversation launch `name`
    /// started and show that it took the first message. Gives up when the
    /// process ends or its pid is taken by another, or at `deadline`.
    fn wait_conversation(
        &self,
        name: &str,
        pid: i32,
        launched: Option<SpawnedProcess>,
        deadline: Instant,
    ) -> Result<(String, TaskHandoff), String> {
        let log = channel::log_path(&self.logs, name);
        let mut sid = None;
        // The log is read again only once it grew.
        let mut read = 0;
        loop {
            // Whether it ended is checked before the log is read, so what
            // it wrote before ending still counts.
            let replaced =
                launched.is_some_and(|launched| !launched.is(self.table.process(launched.pid)));
            let gone = replaced || self.table.process_gone(pid) || self.table.zombie(pid);
            let written = length(&log);
            if written != read && read < LOG_HEAD {
                read = written;
                if let Some(head) = read_head(&log, LOG_HEAD) {
                    sid = sid.or_else(|| conversation_id(&head));
                    if let Some(sid) = &sid {
                        if task_taken(&head, sid) {
                            return Ok((sid.clone(), TaskHandoff::Confirmed));
                        }
                    }
                }
            }
            if gone || Instant::now() >= deadline {
                return match sid {
                    Some(sid) if !gone => Ok((sid, TaskHandoff::Unconfirmed("input"))),
                    _ => Err(not_ready(gone, self.ready_timeout, &log)),
                };
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// The next turn into `sid`'s idle chat, claimed from its hooks first.
    /// `admit` is asked before the claim and again at the write; a refusal
    /// leaves nothing written and the claim released.
    fn submit(
        &self,
        sid: &str,
        name: &str,
        message: &Message,
        admit: &(dyn NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        use crate::relay::antigravity::InputTaken;
        if let Err(outcome) = admit.check() {
            return Some(outcome);
        }
        let claim = match &self.antigravity {
            Some(config) => {
                match crate::relay::antigravity::claim_input(config, sid, message.message_id) {
                    Ok(claim) => Some(claim),
                    // A hook has it: its route says where it is.
                    Err(InputTaken::Hook) => return None,
                    Err(InputTaken::Claimed) => {
                        return Some(InjectOutcome::InDoubt(
                            "This message was claimed for agy's input before and may be there already; it will not be written again.".into(),
                        ))
                    }
                    Err(InputTaken::Unrecorded) => {
                        return Some(InjectOutcome::Retry(
                            "Could not record the Antigravity delivery claim.".into(),
                        ))
                    }
                }
            }
            None => None,
        };
        let release = || {
            if let (Some(config), Some(claim)) = (&self.antigravity, claim) {
                crate::relay::antigravity::release_input(config, claim);
            }
        };
        let log = channel::log_path(&self.logs, name);
        let at = length(&log);
        match channel::send_checked(
            &channel::input_path(&self.logs, name),
            &user_turn(message.text),
            admit,
        ) {
            Ok(()) => {
                submitted().insert(log, (at, Instant::now()));
                Some(InjectOutcome::Delivered)
            }
            Err(SendError::Closed) => {
                release();
                Some(InjectOutcome::Waiting("agy is not running".into()))
            }
            Err(SendError::NotWritten(reason)) => {
                release();
                Some(InjectOutcome::Retry(reason))
            }
            Err(SendError::Partial(reason)) => {
                // Unix: part of the line is in agy's input, unfinished, and
                // a later line would join it, so nothing more is written
                // there. Windows keeps the whole line with its writer, which
                // finishes it before any later line or fails as the input
                // closes (`platform::pipe::DeadlineWriter`): lines never mix.
                if cfg!(unix) {
                    mark_unfinished(&log);
                }
                Some(InjectOutcome::InDoubt(reason))
            }
            // Refused before any of the line was written: nothing reached agy.
            Err(SendError::Admission(outcome)) => {
                release();
                Some(outcome)
            }
        }
    }

    fn observe_one(&self, agent: &Watched) -> Observation {
        let name = self.channel(&agent.target.id);
        if agent.process.is_none() || name.is_none() {
            return Observation {
                process: ProcessLiveness::Unknown,
                work: WorkState::Unknown,
                turn_in_progress: false,
            };
        }
        let name = name.unwrap_or_default();
        // Whether a written turn has yet to start is asked before the output
        // is read: `starting` stops counting a turn once agy wrote for it, so
        // output read before that answer could still end with the previous
        // turn's `result` and report a running turn as idle.
        let starting = starting(&self.logs, &name);
        let state = self.log_state(&name);
        if !agent.alive {
            // Ended: cleanly after a turn's result, or with one running.
            // A turn written and not yet begun counts too: the last
            // `result` is the turn before it.
            let turn_in_progress = starting || state != Some(WorkState::Idle);
            return Observation {
                process: ProcessLiveness::Exited,
                work: lifecycle::ended_work(turn_in_progress),
                turn_in_progress,
            };
        }
        let work = if starting {
            WorkState::Working
        } else {
            state.unwrap_or(WorkState::Unknown)
        };
        Observation {
            process: ProcessLiveness::Running,
            work,
            turn_in_progress: work == WorkState::Working,
        }
    }
}

impl HarnessAdapter for AgyAdapter {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn detect(&self) -> Installed {
        match self.executable {
            Some(_) => Installed::Yes,
            None => Installed::No,
        }
    }

    fn spawn(&self) -> Option<&dyn SpawnFacet> {
        Some(self)
    }
}

impl SpawnFacet for AgyAdapter {
    /// An Antigravity conversation a spawn of this computer started, and
    /// nothing the person opened themselves.
    fn owns(&self, target: &Target) -> bool {
        target.kind == SessionKind::Antigravity && self.channel(&target.id).is_some()
    }

    fn launch(&self, launch: &Launch, started: Started) -> Result<Launched, LaunchError> {
        let Some(executable) = self.executable.clone() else {
            return Err(LaunchError::Unavailable(
                "the Antigravity CLI (agy) is not installed on this computer".into(),
            ));
        };
        // Checked again as it is run: the file found at start may have
        // changed since.
        if !owned_safely(&executable) {
            return Err(LaunchError::Unavailable(
                "the Antigravity CLI (agy) can be changed by another user, so it is not run".into(),
            ));
        }
        if !safe_id(&launch.session_id) {
            return Err(LaunchError::Failed(
                "the spawn's session id is not usable".into(),
            ));
        }
        std::fs::create_dir_all(&self.logs).map_err(|error| {
            LaunchError::Failed(format!("could not make the spawn log folder: {error}"))
        })?;
        let name = format!("agy-{}", launch.session_id);
        let log = channel::log_path(&self.logs, &name);
        let fifo = channel::input_path(&self.logs, &name);
        let mut environment: BTreeMap<String, String> = std::env::vars().collect();
        if let Some(agent_environment) = &self.environment {
            environment = agent_environment("agy", environment);
        }
        let mut environment = crate::relay::workspace::without_workspace_key_env(environment);
        environment.insert("AGENT_RELAY_SPAWN_INPUT".into(), user_turn(&launch.text));
        let mut arguments = launch.model_options.flags("--effort");
        arguments.extend(self::arguments(launch.full_access));
        let unit = crate::relay::spawn::launch::scope_unit(&launch.session_id);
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
        // Without a scope it would end with the core on the next restart.
        let pid = match &self.systemd_run {
            Some(systemd_run) => start_scoped_or_plain(systemd_run, &unit, start),
            None => start(None),
        };
        let failed = |reason: &str| {
            LaunchError::Failed(super::diagnostics::launch_failure(
                reason,
                &executable,
                &arguments,
                &log,
            ))
        };
        let pid = pid.map_err(|error| failed(&format!("agy could not start: {error}")))?;
        // Its identity, read once now, is what proves it ours later. Until
        // agy names its conversation the spawn's session is the launch's.
        let launched = self.table.process(pid).map(SpawnedProcess::of);
        started(
            &Target::new(SessionKind::Antigravity, launch.session_id.clone()),
            launched,
        );
        let deadline = Instant::now() + self.ready_timeout;
        let stop = || {
            if let Some(launched) = launched {
                stop_process(self.table.as_ref(), launched.pid, Some(launched.start));
            }
        };
        let (sid, task) = self
            .wait_conversation(&name, pid, launched, deadline)
            .map_err(|reason| {
                stop();
                failed(&reason)
            })?;
        if let Err(error) = self.bind(&sid, &launch.session_id) {
            stop();
            return Err(failed(&format!(
                "could not record agy's conversation {sid}: {error}"
            )));
        }
        let target = Target::new(SessionKind::Antigravity, sid);
        started(&target, launched);
        Ok(Launched {
            target,
            process: launched,
            task,
        })
    }

    /// By the conversation its output names. A launch the restart caught
    /// before agy named one is given what is left of its own deadline
    /// (`ready_timeout` from when the spawn began, `Intent::created_ms`) to
    /// name it; one that never does is stopped and not found, since its
    /// placeholder target (`Antigravity/<launch>`) is never the chat's and
    /// would keep messages from ever reaching it.
    fn find(&self, intent: &Intent) -> Option<(Target, Option<SpawnedProcess>)> {
        let log = channel::log_path(&self.logs, &format!("agy-{}", intent.session_id));
        let running = || {
            intent.process.is_some_and(|process| {
                process.is(self.table.process(process.pid)) && !self.table.zombie(process.pid)
            })
        };
        let spent = crate::relay::state::now_ms().saturating_sub(intent.created_ms);
        let left = self
            .ready_timeout
            .saturating_sub(Duration::from_millis(u64::try_from(spent).unwrap_or(0)));
        // A start time in the future is not trusted to extend the wait.
        let left = if spent < 0 { Duration::ZERO } else { left };
        let deadline = Instant::now() + left;
        let sid = loop {
            // Whether it runs is asked before the log is read, so what it
            // wrote before ending still counts.
            let live = running();
            let sid = read_head(&log, LOG_HEAD).and_then(|head| conversation_id(&head));
            if sid.is_some() || !live || Instant::now() >= deadline {
                break sid;
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        if let Some(sid) = sid {
            if self.bind(&sid, &intent.session_id).is_ok() {
                return Some((Target::new(SessionKind::Antigravity, sid), intent.process));
            }
        }
        if let Some(target) = intent
            .target
            .clone()
            .filter(|target| target.id != intent.session_id)
        {
            return Some((target, intent.process));
        }
        if let Some(process) = intent.process.filter(|_| running()) {
            stop_process(self.table.as_ref(), process.pid, Some(process.start));
        }
        None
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
        self.owns(target)
            && self
                .channel(&target.id)
                .is_some_and(|name| channel::has_input(&self.logs, &name))
    }

    /// Every message, native or not, as the chat's next turn while it is
    /// idle; while a turn runs, through its hooks (`None`).
    fn deliver(&self, target: &Target, message: &Message) -> Option<InjectOutcome> {
        self.deliver_admitted(target, message, &|| true)
    }

    /// The verified owner's message, as `deliver`, with its admission
    /// checked again at the write. While a turn runs it is `None`, which
    /// leaves an owner's message waiting for agy's input rather than
    /// handing it to the hooks (`Injector::inject_spawned_checked`).
    fn deliver_checked(
        &self,
        target: &Target,
        message: &Message,
        admit: &(dyn NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        self.deliver_admitted(target, message, admit)
    }
}

impl AgyAdapter {
    fn deliver_admitted(
        &self,
        target: &Target,
        message: &Message,
        admit: &(dyn NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        if target.kind != SessionKind::Antigravity || !is_uuid(&target.id) {
            return None;
        }
        let name = self.channel(&target.id)?;
        if !channel::reading(&self.logs, &name) {
            return Some(InjectOutcome::Waiting("agy is not running".into()));
        }
        // An unfinished line is in its input: messages take the hooks.
        if !self.idle(&name) || unfinished(&channel::log_path(&self.logs, &name)) {
            return None;
        }
        self.submit(&target.id, &name, message, admit)
    }
}

/// `agy` reading and writing stream-json, one turn per input line, the
/// chat open until its input ends. Full access skips every permission
/// prompt; without it, agy's accept-edits mode lets it edit files.
pub fn arguments(full_access: bool) -> Vec<String> {
    let mut arguments: Vec<String> = [
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ]
    .map(String::from)
    .to_vec();
    if full_access {
        arguments.push("--dangerously-skip-permissions".into());
    } else {
        arguments.extend(["--mode".into(), "accept-edits".into()]);
    }
    // An empty print prompt: every turn comes from the input.
    arguments.push("-p=".into());
    arguments
}

/// The stream-json input line of one user turn.
pub fn user_turn(text: &str) -> String {
    serde_json::json!({"event": "user", "message": {"content": text}}).to_string()
}

/// The conversation agy's output names first: its `init` event's, else any
/// event's. Lines that do not parse (a partial last line) name none.
pub fn conversation_id(head: &[u8]) -> Option<String> {
    events(head).find_map(|event| {
        let kind = event["event"].as_str()?;
        [&event["conversation_id"], &event[kind]["conversation_id"]]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|id| is_uuid(id))
            .map(str::to_lowercase)
    })
}

/// Whether agy's output shows it took a message of conversation `sid`: its
/// user input step, an answer, or a turn's result.
pub fn task_taken(head: &[u8], sid: &str) -> bool {
    events(head).any(|event| match event["event"].as_str() {
        Some("step_update") => {
            let step = &event["step_update"];
            step["conversation_id"].as_str() == Some(sid)
                && matches!(
                    step["step_type"].as_str(),
                    Some("user_input" | "agent_response")
                )
        }
        Some("result") => event["result"]["conversation_id"].as_str() == Some(sid),
        _ => false,
    })
}

/// What agy's output at `path` last says (`log_state`), read back from its
/// end, `tail` bytes first and further, up to `max`, until a whole event is
/// in view: a long answer's `result` line still counts as one.
pub fn last_state(path: &Path, tail: u64, max: u64) -> Option<WorkState> {
    let mut window = tail.max(1);
    loop {
        let bytes = read_tail(path, window)?;
        let whole = (bytes.len() as u64) < window;
        // Unless the read starts the file, its first line may be cut.
        let from = if whole {
            0
        } else {
            bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |at| at + 1)
        };
        if let Some(state) = log_state(&bytes[from..]) {
            return Some(state);
        }
        if whole || window >= max {
            return None;
        }
        window = window.saturating_mul(4).min(max);
    }
}

/// What the tail of agy's output says: idle after a turn's `result`, a
/// turn running after any other event. `None` when no event is readable.
pub fn log_state(tail: &[u8]) -> Option<WorkState> {
    let event = events(tail).last()?;
    Some(match event["event"].as_str() {
        Some("result") => WorkState::Idle,
        _ => WorkState::Working,
    })
}

fn events(bytes: &[u8]) -> impl Iterator<Item = Value> + '_ {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|event| event["event"].is_string())
}

/// Why agy's output named no conversation in time.
fn not_ready(ended: bool, timeout: Duration, log: &Path) -> String {
    let what = if ended {
        "ended before it took its first message".to_owned()
    } else {
        format!(
            "was still running but named no conversation within {} s",
            timeout.as_secs()
        )
    };
    let written = std::fs::metadata(log).map_or_else(
        |_| "no output".to_owned(),
        |log| format!("{} bytes of output", log.len()),
    );
    format!("agy {what} ({written}); see {}", log.display())
}

/// Per spawn's output log, the turn written and not yet seen: where its
/// output was and when.
fn submitted() -> std::sync::MutexGuard<'static, HashMap<PathBuf, (u64, Instant)>> {
    static SUBMITTED: OnceLock<Mutex<HashMap<PathBuf, (u64, Instant)>>> = OnceLock::new();
    SUBMITTED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Whether the spawn writing `log` has part of a line in its input that a
/// write could not finish (`SendError::Partial`). Kept beside the log, so a
/// restarted core that recovers the spawn knows it too, and never cleared:
/// nothing can finish that line, and any later line would join it. Its
/// messages go through agy's hooks instead, as while a turn runs.
fn unfinished(log: &Path) -> bool {
    marked_unfinished().contains(log) || log.with_extension("unfinished").exists()
}

/// Marks `log`'s spawn in this core too, so the mark holds even when its
/// file cannot be saved.
fn mark_unfinished(log: &Path) {
    marked_unfinished().insert(log.to_path_buf());
    let _ = std::fs::write(log.with_extension("unfinished"), b"");
}

fn marked_unfinished() -> std::sync::MutexGuard<'static, std::collections::HashSet<PathBuf>> {
    static MARKED: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    MARKED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Whether a turn written to `name`'s input has not shown up in its output
/// yet: until agy writes an event after it, the chat is not idle.
fn starting(logs: &Path, name: &str) -> bool {
    let log = channel::log_path(logs, name);
    let Some(marker) = submitted().get(&log).copied() else {
        return false;
    };
    let (at, when) = marker;
    let started = length(&log) > at
        && read_from(&log, at).is_some_and(|output| events(&output).next().is_some());
    if started || when.elapsed() >= START_WAIT {
        // Only this turn's marker is cleared: a turn written since is
        // still starting.
        let mut markers = submitted();
        if markers.get(&log) == Some(&marker) {
            markers.remove(&log);
            return false;
        }
        return markers.contains_key(&log);
    }
    true
}

fn length(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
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

/// An id safe in a file name: letters, digits and dashes.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// The system folders' `agy` on Linux, after the user's `~/.local/bin`.
const SYSTEM_AGY: [&str; 2] = ["/usr/local/bin/agy", "/usr/bin/agy"];

/// `agy` on this computer, only where Antigravity's caller proof
/// (`antigravity::proof`) trusts it, so a spawned `agy` can always be told
/// apart as the registered conversation and reply:
/// - macOS: its installer's `~/.local/bin/agy`, else the first on `PATH`
///   (Google's signature is the proof, wherever the file is);
/// - Linux: `~/.local/bin/agy`, `/usr/local/bin/agy` or `/usr/bin/agy`
///   (the folders are the proof; a `--dir` install elsewhere is not offered);
/// - Windows: `%LOCALAPPDATA%\agy\bin\agy.exe` only.
pub fn find_executable(env: &BTreeMap<String, String>, home: &Path) -> Option<PathBuf> {
    find_executable_in(env, home, &SYSTEM_AGY.map(Path::new))
}

/// [`find_executable`], with Linux's system `agy` files given.
fn find_executable_in(
    env: &BTreeMap<String, String>,
    home: &Path,
    system: &[&Path],
) -> Option<PathBuf> {
    use crate::platform::exe::runnable;
    if cfg!(windows) {
        let local = env.get("LOCALAPPDATA").filter(|value| !value.is_empty())?;
        // Exactly the installer's `agy.exe`: `runnable` would also take an
        // `agy.com` or script beside it, which the caller proof never trusts.
        let exe = Path::new(local).join("agy").join("bin").join("agy.exe");
        return exe.is_file().then_some(exe);
    }
    let installed = home.join(".local").join("bin").join("agy");
    if cfg!(target_os = "macos") {
        return runnable(&installed)
            .filter(|path| owned_safely(path))
            .or_else(|| {
                let path = env.get("PATH")?;
                crate::platform::exe::find_on(std::ffi::OsStr::new(path), "agy")
                    .filter(|path| owned_safely(path))
            });
    }
    std::iter::once(installed.as_path())
        .chain(system.iter().copied())
        .filter(|path| runs_as_itself(path) && owned_safely(path))
        .find_map(runnable)
}

/// Whether `path` is a file only root or this user can change, as the
/// caller proof requires on Linux: the core runs it as this user before
/// any proof is asked, so an `agy` another user could replace is never
/// offered.
#[cfg(unix)]
fn owned_safely(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let uid = crate::relay::peer::current_uid();
    std::fs::metadata(path).is_ok_and(|meta| {
        meta.is_file() && (meta.uid() == 0 || meta.uid() == uid) && meta.mode() & 0o022 == 0
    })
}

/// Windows offers only the installer's folder, under this user's
/// `%LOCALAPPDATA%`, and its signature is the proof.
#[cfg(not(unix))]
fn owned_safely(_path: &Path) -> bool {
    true
}

/// Whether `path` is not itself a symlink: Linux names a running program
/// by its resolved file, and the caller proof trusts the approved folders'
/// `agy`, never a file a link there points to elsewhere. The folder may
/// still be a link (the proof resolves it).
fn runs_as_itself(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink())
}

#[cfg(all(test, target_os = "macos"))]
mod live_tests;
#[cfg(test)]
mod tests;
