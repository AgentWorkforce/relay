//! Caller identification for tool commands running under an Antigravity
//! runtime: the desktop app's shared `language_server`, or the `agy` CLI.
//!
//! For desktop tool commands on Unix, the direct child shell's command line
//! is matched against each held conversation's live `transcript_full.jsonl`
//! active-turn `run_command` tool calls (the same transcript-witness pattern
//! Codex's shared stdio app-server uses), so another conversation cannot spoof
//! `ANTIGRAVITY_CONVERSATION_ID` and Apple-signed `/usr/bin/curl` / `/bin/zsh`
//! work on macOS without needing readable process environments.
//!
//! A shell that ends in a simple command may replace itself with it (`exec`),
//! which takes the shell's command line away. The arguments that remain prove
//! nothing alone: any chat's shell can `exec` a program with the arguments
//! another chat recorded. What `exec` cannot change is when the kernel started
//! the process. Antigravity dates each model response, and starts a response's
//! commands before the next one, so the process belongs to a chat that had
//! something to start at that moment. When exactly one chat did, it is the
//! caller if its command ends in the program now running. A chat's own
//! `run_command` and workflows always count, so what they start hides behind no
//! other chat, until Antigravity's own record (`recorded`) shows the command
//! started at another time. A hook or MCP server is not in the transcript; it is told apart
//! by having no terminal, which one written to deceive can give itself.
//!
//! On Windows the shell stays the command's parent, but the command can
//! rewrite the command line its shell shows, so that proves nothing alone
//! either. The shell's start is the kernel's, so the same rule applies: only
//! one chat had something to start then, and the shell shows its command. A
//! `cmd` shell, whose command is in a variable, names no chat. The shell must
//! be Windows' own PowerShell, so that a hook, MCP server or sidecar cannot be
//! any program that is given another chat's command as its arguments.
//!
//! None of this tells apart chats that start the same command at the same
//! moment. A command that presented a ticket (`call`) is named by it instead.
use super::{call, proof, AntigravityConfig, Host};
use crate::relay::claude::clear::start_epoch_ms;
use crate::relay::process::{ProcessInfo, ProcessTable, StartClock};
use crate::relay::store::is_uuid;
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

mod recorded;

const TAIL_BYTES: u64 = 256 * 1024;
const SCAN_CHUNK_BYTES: usize = 64 * 1024;
const MAX_TRANSCRIPT_ROW_BYTES: usize = 16 * 1024 * 1024;
const MAX_CALLER_SCAN_BYTES: u64 = 64 * 1024 * 1024;
/// How far a process's start may lie outside the times its transcript gives.
/// Both those and Linux's boot time are in whole seconds.
const LAUNCH_SLACK_MS: i64 = 2_000;
/// The same for the times in a chat's database, on macOS. Those are finer than
/// a millisecond and read from the clock the kernel stamps a process with.
const RECORD_SLACK_MS: i64 = 100;

/// Why no chat is named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Miss {
    /// These chats had something to start when the process started, one of
    /// them its command. That can end while the process still runs: another
    /// chat's command finishes, moves to the background, or gets the record
    /// that shows it started later.
    ///
    /// Only the desktop app on macOS and Linux says this. Elsewhere a chat is
    /// named without this proof while it is the only one held, so looking again
    /// after the caller's own chat was closed could name the other.
    Contested(Vec<String>),
    /// Nothing that waiting would change.
    Unproven,
}

impl std::fmt::Display for Miss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Miss::Contested(_) => "several Antigravity chats may have started this process",
            Miss::Unproven => "no Antigravity chat is proven to have started this process",
        })
    }
}

impl std::error::Error for Miss {}

/// Identify which held Antigravity conversation started the tool process `pid`
/// under the trusted `language_server` `host` (with `direct_child` being the
/// process directly spawned by `host`, e.g. `zsh -c <command>`). `contested`
/// are the chats an earlier look at the same process found it contested
/// between: they count even if closed since.
pub fn name(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    host: ProcessInfo,
    direct_child: Option<ProcessInfo>,
    contested: &[String],
) -> Result<String, Miss> {
    name_on(
        proof::PLATFORM,
        config,
        table,
        uid,
        host,
        direct_child,
        contested,
    )
}

/// `name` without the reason it names nobody.
#[cfg(test)]
pub fn identify(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    host: ProcessInfo,
    direct_child: Option<ProcessInfo>,
) -> Option<String> {
    identify_on(proof::PLATFORM, config, table, uid, pid, host, direct_child)
}

/// `identify` with the shell rules of `platform`.
#[cfg(test)]
pub(super) fn identify_on(
    platform: proof::Platform,
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    _pid: i32,
    host: ProcessInfo,
    direct_child: Option<ProcessInfo>,
) -> Option<String> {
    name_on(platform, config, table, uid, host, direct_child, &[]).ok()
}

/// `name` with the shell rules of `platform`.
pub(super) fn name_on(
    platform: proof::Platform,
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    host: ProcessInfo,
    direct_child: Option<ProcessInfo>,
    contested: &[String],
) -> Result<String, Miss> {
    let (runtime, kind) = proof::host(table, host.pid, uid).ok_or(Miss::Unproven)?;
    if runtime != host {
        return Err(Miss::Unproven);
    }
    let held = proof::attributable(config, table, host.pid, uid);
    if held.is_empty() {
        return Err(Miss::Unproven);
    }
    // A ticket this shell presented decides alone: every rule below infers
    // from times and recorded text what the ticket was issued for.
    if let Some((child, bound)) =
        direct_child.and_then(|child| Some((child, call::bound(config, child)?)))
    {
        let call::Bound::Chat(sid, runtime) = bound else {
            return Err(Miss::Unproven);
        };
        let proven = runtime == host
            && held.contains(&sid)
            && table.process(host.pid) == Some(host)
            && table.process(child.pid) == Some(child);
        return proven.then_some(sid).ok_or(Miss::Unproven);
    }
    // A desktop runtime can briefly close one chat's database while that
    // chat's shell still runs. The remaining open database alone must not
    // identify the other chat's command. Unix shells have a transcript
    // witness even when only one database is visible.
    if held.len() == 1 && (platform == proof::Platform::Windows || kind == Host::Cli) {
        return (table.process(host.pid) == Some(host))
            .then(|| held[0].clone())
            .ok_or(Miss::Unproven);
    }
    let child = direct_child.ok_or(Miss::Unproven)?;
    let started = start_epoch_ms(table.start_clock(), &child);
    let only_chat = |is_its: &dyn Fn(&Command) -> bool| {
        let mut open = proof::held(config, table, host.pid, uid);
        open.extend_from_slice(contested);
        let slack = record_slack_ms(table.start_clock());
        let started = started.ok_or(Miss::Unproven)?;
        let found = only_chat_to_start(config, kind, open, &held, started, slack, is_its)
            .and_then(|sid| held.contains(&sid).then_some(sid).ok_or(Miss::Unproven));
        // A chat whose transcript is gone had nothing to start as far as this
        // look can tell, but an earlier one saw that it did.
        let readable = contested.iter().all(|sid| {
            let transcript = transcript_file(config, kind, sid);
            matches!(transcript, TranscriptFile::Readable(_))
        });
        if !readable {
            return Err(Miss::Unproven);
        }
        found.map_err(|miss| match (platform, kind, miss) {
            (proof::Platform::Windows, ..) | (_, Host::Cli, _) => Miss::Unproven,
            // Every later look counts them all: each must be ruled out by what
            // that look reads, not by an earlier one.
            (.., Miss::Contested(mut chats)) => {
                chats.extend_from_slice(contested);
                chats.sort();
                chats.dedup();
                Miss::Contested(chats)
            }
            (.., miss) => miss,
        })
    };
    let chosen = if platform == proof::Platform::Windows {
        let shell = table.executable(child.pid).ok_or(Miss::Unproven)?;
        let powershell = proof::windows_powershell().ok_or(Miss::Unproven)?;
        // How the CLI starts its shells on Windows has not been measured.
        if kind == Host::Cli || !proof::same_path(platform, &shell, &powershell) {
            return Err(Miss::Unproven);
        }
        let arguments = table.arguments(child.pid);
        let script = powershell_command(&arguments)
            .and_then(|script| call::without_ticket(platform, config, script))
            .ok_or(Miss::Unproven)?;
        only_chat(&|command| command.recorded == script)?
    } else if let Some(script) = shell_command(table, child.pid) {
        // A contested look found no shell here, so the process has become one
        // since, and any chat's command can do that with any script.
        if !contested.is_empty() {
            return Err(Miss::Unproven);
        }
        let script = call::without_ticket(platform, config, &script).ok_or(Miss::Unproven)?;
        chat_of_shell(config, kind, &held, script, started).ok_or(Miss::Unproven)?
    } else {
        // `run_command` gives its shell a terminal. Hooks and MCP servers,
        // which the runtime also starts itself and no transcript records,
        // have pipes.
        let arguments = table.arguments(child.pid);
        if arguments.is_empty() || !table.has_terminal(child.pid) {
            return Err(Miss::Unproven);
        }
        only_chat(&|command| command.became(&arguments))?
    };
    let still_same = table.process(host.pid) == Some(host)
        && table.process(child.pid) == Some(child)
        && proof::attributable(config, table, host.pid, uid)
            .iter()
            .any(|sid| sid == &chosen);
    still_same.then_some(chosen).ok_or(Miss::Unproven)
}

/// How far a process's start may lie outside the times a chat's database gives.
fn record_slack_ms(clock: StartClock) -> i64 {
    match clock {
        StartClock::Micros => RECORD_SLACK_MS,
        // Linux gives its boot time in whole seconds. On Windows no
        // difference this small has been measured to be safe.
        StartClock::Ticks | StartClock::Windows => LAUNCH_SLACK_MS,
    }
}

/// The one chat of `held` that recorded exactly `script`, the command line of
/// a shell the runtime started at `started`, when that is known.
fn chat_of_shell(
    config: &AntigravityConfig,
    host: Host,
    held: &[String],
    script: &str,
    started: Option<i64>,
) -> Option<String> {
    let mut matches = Vec::new();
    let mut uncertain = false;
    let mut scan_budget = MAX_CALLER_SCAN_BYTES;
    for sid in held {
        match launches(config, host, sid, started, false, &mut scan_budget) {
            Some(found) if found.commands.iter().any(|c| c.recorded == script) => {
                matches.push(sid.clone());
            }
            Some(_) => {}
            None => uncertain = true,
        }
    }
    if uncertain || matches.len() != 1 {
        return None;
    }
    matches.pop()
}

/// Whether `sid` recorded exactly `command` as one it could have started at
/// `started`. A transcript that cannot be read records nothing.
pub(super) fn records(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    started: i64,
    command: &str,
) -> bool {
    let mut scan_budget = MAX_CALLER_SCAN_BYTES;
    launches(config, host, sid, Some(started), false, &mut scan_budget)
        .is_some_and(|found| found.commands.iter().any(|c| c.recorded == command))
}

/// The one chat that can have started a process at `started`, if `is_its`
/// holds for one of the commands it had to start. `Miss::Contested` when
/// several chats may have and it holds for one of them, `Miss::Unproven` when it
/// holds for none or a chat whose transcript cannot be read may have. `open`
/// are chats to consider whatever their transcripts' age, `held` those whose
/// database the runtime has open.
fn only_chat_to_start(
    config: &AntigravityConfig,
    host: Host,
    open: Vec<String>,
    held: &[String],
    started: i64,
    record_slack: i64,
    is_its: &dyn Fn(&Command) -> bool,
) -> Result<String, Miss> {
    let mut scan_budget = MAX_CALLER_SCAN_BYTES;
    let mut possible = Vec::new();
    for sid in chats_since(config, host, &open, started).ok_or(Miss::Unproven)? {
        let mut found = launches(config, host, &sid, Some(started), true, &mut scan_budget)
            .ok_or(Miss::Unproven)?;
        // `held` also counts the CLI's presence locks, which say nothing about
        // the database.
        if host == Host::Desktop && held.contains(&sid) {
            recorded::keep_startable(
                config,
                host,
                &sid,
                &mut found.commands,
                started,
                record_slack,
            );
        }
        if found.possible() {
            possible.push((sid, found.commands.iter().any(is_its)));
        }
    }
    if !possible.iter().any(|(_, its)| *its) {
        return Err(Miss::Unproven);
    }
    let mut chats: Vec<String> = possible.into_iter().map(|(sid, _)| sid).collect();
    match chats.len() {
        1 => Ok(chats.remove(0)),
        _ => Err(Miss::Contested(chats)),
    }
}

/// Every chat that may have started a process at `started`: those `open` in
/// the runtime, and any whose transcript was written since, as a chat's
/// database can be closed for a moment while its command runs.
fn chats_since(
    config: &AntigravityConfig,
    host: Host,
    open: &[String],
    started: i64,
) -> Option<Vec<String>> {
    let mut chats = open.to_vec();
    for entry in std::fs::read_dir(config.brain_of(host)).ok()? {
        let name = entry.ok()?.file_name();
        let Some(sid) = name.to_str().filter(|name| is_uuid(name)) else {
            continue;
        };
        let written = match transcript_file(config, host, sid) {
            TranscriptFile::Absent => continue,
            TranscriptFile::Unreadable => return None,
            TranscriptFile::Readable(path) => std::fs::metadata(path).ok()?.modified().ok()?,
        };
        let written = written
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|age| i64::try_from(age.as_millis()).ok())?;
        if written >= started.saturating_sub(LAUNCH_SLACK_MS) {
            chats.push(sid.to_owned());
        }
    }
    chats.sort();
    chats.dedup();
    Some(chats)
}

/// The command in the arguments of a PowerShell that the desktop app's
/// `run_command` started.
pub(super) fn powershell_command(arguments: &[String]) -> Option<&str> {
    const SETUP: &str = "try { $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
        [Console]::OutputEncoding = $OutputEncoding } catch {}; ";
    match arguments {
        [_, flag, script] if flag == "-Command" => script.strip_prefix(SETUP),
        _ => None,
    }
}

pub(super) fn shell_command(table: &dyn ProcessTable, pid: i32) -> Option<String> {
    let args = table.arguments(pid);
    if args.is_empty() {
        return None;
    }
    let base = args[0].rsplit('/').next().unwrap_or("");
    let shell = matches!(
        base.trim_start_matches('-'),
        "sh" | "zsh" | "bash" | "dash" | "fish"
    );
    if shell && args.len() >= 3 && matches!(args[1].as_str(), "-c" | "-lc" | "-ic") {
        let script = args[2].as_str();
        if !script.is_empty() {
            return Some(script.to_owned());
        }
    }
    None
}

enum TranscriptFile {
    Absent,
    Readable(PathBuf),
    Unreadable,
}

fn transcript_file(config: &AntigravityConfig, host: Host, sid: &str) -> TranscriptFile {
    if !is_uuid(sid) {
        return TranscriptFile::Unreadable;
    }
    let logs = config
        .brain_of(host)
        .join(sid)
        .join(".system_generated/logs");
    for name in ["transcript_full.jsonl", "transcript.jsonl"] {
        let path = logs.join(name);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => return TranscriptFile::Readable(path),
            Ok(_) => return TranscriptFile::Unreadable,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return TranscriptFile::Unreadable,
        }
    }
    TranscriptFile::Absent
}

/// The transcript of `sid`, in the folder of the host whose conversation it
/// is (`AntigravityConfig::host_of_conversation`).
pub(super) fn transcript_path(config: &AntigravityConfig, sid: &str) -> Option<PathBuf> {
    let host = config.host_of_conversation(sid)?;
    match transcript_file(config, host, sid) {
        TranscriptFile::Readable(path) => Some(path),
        TranscriptFile::Absent | TranscriptFile::Unreadable => None,
    }
}

/// Marks a redirection the shell acts on, to tell it from quoted text.
const REDIRECTS: char = '\u{1}';

/// The words of the last simple command in `script`, without its variable
/// assignments and redirections: the arguments a shell that replaces itself
/// with that command gives it. Expansions are left as written, so a command
/// that has any equals no process's arguments.
fn last_command(script: &str) -> Option<Vec<String>> {
    let script = script.trim_end_matches(|c: char| c.is_whitespace() || c == ';');
    let (mut single, mut double, mut escaped) = (false, false, false);
    let mut last = String::new();
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        let bare = !single && !double && !escaped;
        match ch {
            _ if escaped => escaped = false,
            '\\' if !single => escaped = true,
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            ';' | '\n' | '|' if bare => {
                last.clear();
                continue;
            }
            // Not the `&` of `2>&1` or `&>file`.
            '&' if bare && !last.ends_with(['<', '>']) && chars.peek() != Some(&'>') => {
                last.clear();
                continue;
            }
            '<' | '>' if bare => last.push(REDIRECTS),
            _ => {}
        }
        last.push(ch);
    }
    let mut words = shell_words::split(&last).ok()?.into_iter();
    let mut command = Vec::new();
    while let Some(word) = words.next() {
        if let Some((before, _)) = word.split_once(REDIRECTS) {
            // `> file` names its target in the next word, `>file` in this one.
            if word.ends_with(['<', '>', '&']) {
                words.next()?;
            }
            if before.chars().all(|c| c.is_ascii_digit() || c == '&') {
                continue;
            }
            command.push(before.to_owned());
            continue;
        }
        let assigns = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        // Each of these gives way to the command after it.
        let prefix = assigns || matches!(word.as_str(), "exec" | "command" | "env");
        if !(command.is_empty() && prefix) {
            command.push(word);
        }
    }
    (!command.is_empty()).then_some(command)
}

/// Whether a finished `run_command` step's `content` says its command exited.
/// The line follows the step's two times, or a notice that the output was cut.
fn says_exited(content: &str) -> bool {
    let mut lines = content.lines().skip(2);
    let exited = |line: &str| line.starts_with("Command exited with code ");
    lines.next().is_some_and(|line| {
        exited(line)
            || (line.starts_with("The tool's output was truncated") && lines.take(6).any(exited))
    })
}

/// A `run_command` that has not exited.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Command {
    step: Option<i64>,
    recorded: String,
    /// When its response began, and when the next one did.
    response: Option<i64>,
    next_response: Option<i64>,
}

impl Command {
    /// Whether a shell given this command can have replaced itself with the
    /// program whose arguments are `arguments`.
    fn became(&self, arguments: &[String]) -> bool {
        last_command(&self.recorded).is_some_and(|words| words == *arguments)
    }
}

/// What a chat had to start when a tool process started.
#[derive(Debug, Default)]
struct Launches {
    commands: Vec<Command>,
    /// Something else that can start a process, or a number of them.
    other: bool,
}

impl Launches {
    fn possible(&self) -> bool {
        self.other || !self.commands.is_empty()
    }
}

/// Reads a transcript's rows newest first, for the commands that can have
/// started one process.
struct LaunchScan {
    started: Option<i64>,
    /// Whether a response without a time leaves the answer unknown.
    dated: bool,
    /// When the model response after the row being read began: by then the
    /// commands of the response before it had started. None at the newest.
    next_response: Option<i64>,
    /// Steps read since that response that have ended, each with whether its
    /// command exited.
    ended: Vec<(i64, bool)>,
    /// A response without a time was read, so times cannot bound the scan.
    untimed: bool,
    found: Launches,
}

impl LaunchScan {
    /// Reads one row. True once no older row can matter, None when the row
    /// leaves that unknown.
    fn row(&mut self, line: &[u8]) -> Option<bool> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Some(false);
        }
        let row: Value = serde_json::from_slice(line).ok()?;
        match row["type"].as_str() {
            // A message keeps the time it was typed, which can be before the
            // response it waited for, so its time bounds nothing. A command
            // left running by an earlier turn is still that chat's.
            Some("USER_INPUT") if row["source"].as_str() == Some("USER_EXPLICIT") => {
                Some(self.started.is_none() || self.untimed)
            }
            Some("PLANNER_RESPONSE") => self.response(&row),
            _ => {
                let status = row["status"].as_str();
                if let (Some(step), Some("DONE" | "ERROR" | "CANCELED" | "INVALID")) =
                    (row["step_index"].as_i64(), status)
                {
                    let exited =
                        status == Some("DONE") && row["content"].as_str().is_some_and(says_exited);
                    self.ended.push((step, exited));
                }
                Some(false)
            }
        }
    }

    fn response(&mut self, row: &Value) -> Option<bool> {
        let began = row["created_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.timestamp_millis());
        if began.is_none() {
            if self.dated {
                return None;
            }
            self.untimed = true;
        }
        let in_time = self.started.is_none_or(|started| {
            began.is_none_or(|began| began - LAUNCH_SLACK_MS <= started)
                && self
                    .next_response
                    .is_none_or(|next| started <= next + LAUNCH_SLACK_MS)
        });
        let step = row["step_index"].as_i64();
        for (index, call) in (1..).zip(row["tool_calls"].as_array().into_iter().flatten()) {
            if !in_time {
                continue;
            }
            let step = step.and_then(|step| step.checked_add(index));
            let ended = step.and_then(|step| self.ended.iter().find(|(ended, _)| *ended == step));
            // The process runs now, so a command that exited is not it, though
            // the terminal it asked to keep may be. A workflow may leave
            // processes behind; any other tool may run a hook, which ends
            // before its step does.
            let exited = ended.is_some_and(|(_, exited)| *exited);
            let keeps_terminal = !matches!(
                call["args"]["RunPersistent"],
                Value::Null | Value::Bool(false)
            );
            let over = match call["name"].as_str() {
                Some("run_command") => exited && !keeps_terminal,
                Some("run_workflow") => false,
                _ => ended.is_some(),
            };
            if over {
                continue;
            }
            let recorded = (call["name"].as_str() == Some("run_command") && !exited)
                .then(|| call["args"]["CommandLine"].as_str())
                .flatten();
            match recorded {
                Some(recorded) => self.found.commands.push(Command {
                    step,
                    recorded: recorded.to_owned(),
                    response: began,
                    next_response: self.next_response,
                }),
                None => self.found.other = true,
            }
        }
        self.ended.clear();
        self.next_response = began;
        Some(matches!((began, self.started), (Some(began), Some(started))
            if began < started - LAUNCH_SLACK_MS))
    }
}

/// What `sid` had to start at `started`, or in its current turn when that is
/// not known. `dated` says whether rows must have times. Scan backward without a fixed
/// tail window: a sibling may produce much more than 256 KiB of tool output
/// before the next call, and a short tail is not evidence that its command
/// did not match. Keep only one bounded row in memory and a shared byte
/// budget across all candidate chats. An incomplete scan is unknown, never a
/// miss.
fn launches(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    started: Option<i64>,
    dated: bool,
    scan_budget: &mut u64,
) -> Option<Launches> {
    let path = match transcript_file(config, host, sid) {
        TranscriptFile::Absent => return Some(Launches::default()),
        TranscriptFile::Unreadable => return None,
        TranscriptFile::Readable(path) => path,
    };
    let mut file = std::fs::File::open(path).ok()?;
    let mut position = file.metadata().ok()?.len();
    // Pieces of one row, encountered from right to left. They are joined
    // once, when its leading newline arrives, rather than copied on each
    // preceding chunk.
    let mut fragments: Vec<Vec<u8>> = Vec::new();
    let mut fragment_bytes = 0usize;
    let mut scan = LaunchScan {
        started,
        dated,
        next_response: None,
        ended: Vec::new(),
        untimed: false,
        found: Launches::default(),
    };
    while position > 0 {
        let count = position.min(SCAN_CHUNK_BYTES as u64).min(*scan_budget) as usize;
        if count == 0 {
            return None;
        }
        *scan_budget -= count as u64;
        position -= count as u64;
        file.seek(SeekFrom::Start(position)).ok()?;
        let mut bytes = vec![0; count];
        file.read_exact(&mut bytes).ok()?;
        let mut end = bytes.len();
        while let Some(newline) = bytes[..end].iter().rposition(|byte| *byte == b'\n') {
            let prefix = &bytes[newline + 1..end];
            let complete = complete_row(prefix, &mut fragments, &mut fragment_bytes)?;
            if scan.row(complete.as_ref())? {
                return Some(scan.found);
            }
            end = newline;
        }
        fragment_bytes = fragment_bytes.checked_add(end)?;
        if fragment_bytes > MAX_TRANSCRIPT_ROW_BYTES {
            return None;
        }
        fragments.push(bytes[..end].to_vec());
    }
    let complete = complete_row(&[], &mut fragments, &mut fragment_bytes)?;
    scan.row(complete.as_ref())?;
    Some(scan.found)
}

fn complete_row<'a>(
    prefix: &'a [u8],
    fragments: &mut Vec<Vec<u8>>,
    fragment_bytes: &mut usize,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    let size = prefix.len().checked_add(*fragment_bytes)?;
    if size > MAX_TRANSCRIPT_ROW_BYTES {
        return None;
    }
    if fragments.is_empty() {
        return Some(std::borrow::Cow::Borrowed(prefix));
    }
    let mut row = Vec::with_capacity(size);
    row.extend_from_slice(prefix);
    for fragment in fragments.drain(..).rev() {
        row.extend_from_slice(&fragment);
    }
    *fragment_bytes = 0;
    Some(std::borrow::Cow::Owned(row))
}

/// Parse the tail rows of `sid`'s transcript for the in-flight hook check.
/// Returns `Some(rows)` (empty when no transcript file exists yet), or `None`
/// when an existing transcript cannot be read or contains invalid JSON.
fn recent_turn_rows(config: &AntigravityConfig, host: Host, sid: &str) -> Option<Vec<Value>> {
    let path = match transcript_file(config, host, sid) {
        TranscriptFile::Absent => return Some(Vec::new()),
        TranscriptFile::Unreadable => return None,
        TranscriptFile::Readable(path) => path,
    };
    let (tail, _truncated) = read_tail_checked(&path, TAIL_BYTES)?;
    let mut rows = Vec::new();
    for line in tail.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return None;
        };
        rows.push(row);
    }
    let user_idx = rows.iter().rposition(|row| {
        row["source"].as_str() == Some("USER_EXPLICIT")
            && row["type"].as_str() == Some("USER_INPUT")
    });
    let turn_start = user_idx.map_or(0, |idx| idx + 1);
    Some(rows.split_off(turn_start))
}

/// Whether `sid` currently has an in-flight `run_command` tool call that could
/// invoke the managed hook helper directly under `language_server` (either by
/// invoking the helper for `antigravity-hook`, or by replacing its shell via
/// `exec`), or has an unreadable/corrupt transcript (fail closed). Harmless
/// commands like `rg antigravity-hook` and completed commands return `false`.
pub(super) fn inflight_hook_invocation(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    helper: &Path,
    event: &str,
) -> bool {
    let Some(rows) = recent_turn_rows(config, host, sid) else {
        return true;
    };
    let Some(last_planner_idx) = rows
        .iter()
        .rposition(|row| row["type"].as_str() == Some("PLANNER_RESPONSE"))
    else {
        return false;
    };
    let Some(calls) = rows[last_planner_idx]["tool_calls"].as_array() else {
        return false;
    };
    let run_commands: Vec<&str> = calls
        .iter()
        .filter(|call| call["name"].as_str() == Some("run_command"))
        .filter_map(|call| call["args"]["CommandLine"].as_str())
        .collect();
    if run_commands.is_empty() {
        return false;
    }
    let done_after = rows[last_planner_idx + 1..]
        .iter()
        .filter(|row| {
            matches!(row["type"].as_str(), Some("RUN_COMMAND" | "TOOL_RESULT"))
                && row["status"].as_str() == Some("DONE")
        })
        .count();
    if done_after >= run_commands.len() {
        return false;
    }
    let helper_name = helper
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    run_commands
        .into_iter()
        .any(|cmd| command_invokes_hook_helper(cmd, helper_name, event))
}

fn is_redirection_prefix(word: &str) -> bool {
    let trimmed = word.trim_start_matches(|c: char| c.is_ascii_digit());
    trimmed.starts_with('<') || trimmed.starts_with('>')
}

/// Split a shell command line on unquoted `;`, `|`, `&`, or `\n` separators so
/// quoted text such as `echo 'antigravity-hook;test'` stays intact.
fn split_shell_segments(cmd: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in cmd.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ';' | '|' | '&' | '\n' if !in_single && !in_double => {
                segments.push(&cmd[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    segments.push(&cmd[start..]);
    segments
}

fn command_invokes_hook_helper(cmd: &str, helper_name: &str, event: &str) -> bool {
    if helper_name.is_empty() {
        return false;
    }
    for segment in split_shell_segments(cmd) {
        let Ok(words) = shell_words::split(segment) else {
            // Unparseable shell syntax mentioning exec/eval or the hook subcommand fails closed.
            if segment.contains("antigravity-hook")
                || segment.contains("exec")
                || segment.contains("eval")
            {
                return true;
            }
            continue;
        };
        let mut idx = 0;
        while idx < words.len() {
            let word = words[idx].as_str();
            if is_redirection_prefix(word) {
                // Skip `<file` or `< file` leading redirections before the command word.
                let op = word.trim_start_matches(|c: char| c.is_ascii_digit());
                if matches!(op, "<" | ">" | ">>" | "<<<" | "<>" | "<&" | ">&") {
                    idx += 2;
                } else {
                    idx += 1;
                }
                continue;
            }
            if word == "exec" || word == "eval" {
                // Any in-flight `exec`/`eval` in a sibling shell can replace the
                // shell so the spawned helper's direct parent is language_server.
                return true;
            }
            if word == "command" || word == "env" {
                idx += 1;
                if word == "env" {
                    while idx < words.len() {
                        let w = words[idx].as_str();
                        if w == "-u" && idx + 1 < words.len() {
                            idx += 2;
                        } else if w.starts_with('-') || w.contains('=') {
                            idx += 1;
                        } else {
                            break;
                        }
                    }
                }
                continue;
            }
            if word.contains('=') && !word.starts_with('/') {
                idx += 1;
                continue;
            }
            break;
        }
        let Some(prog) = words.get(idx) else {
            continue;
        };
        let prog_name = Path::new(prog)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let rest = &words[idx + 1..];
        let invokes_subcommand = rest.first().map(String::as_str) == Some("antigravity-hook")
            && rest.windows(2).any(|w| w[0] == "--event" && w[1] == event);
        if invokes_subcommand && (prog_name == helper_name || prog.starts_with('$')) {
            return true;
        }
    }
    false
}

fn read_tail_checked(path: &Path, limit: u64) -> Option<(String, bool)> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let offset = len.saturating_sub(limit);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).ok()?;
    }
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf).ok()?;
    let slice = if offset > 0 {
        match buf.iter().position(|b| *b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => return None,
        }
    } else {
        &buf[..]
    };
    Some((String::from_utf8_lossy(slice).into_owned(), offset > 0))
}

pub(super) fn read_tail(path: &Path, limit: u64) -> Option<String> {
    read_tail_checked(path, limit).map(|(text, _)| text)
}

#[cfg(test)]
mod scan_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn incomplete_budget_stays_unknown() {
        let home = tempfile::tempdir().unwrap();
        let config = AntigravityConfig::from_env(&|_| None, home.path());
        let sid = "7f657d11-b145-477f-a76b-28408ec8cbb1";
        let logs = config
            .brain_of(Host::Desktop)
            .join(sid)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("transcript_full.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"source":"USER_EXPLICIT","type":"USER_INPUT"}),
                json!({"type":"TOOL_RESULT","content":"x".repeat(1024 * 1024)}),
            ),
        )
        .unwrap();
        let mut budget = 512 * 1024;
        assert!(launches(&config, Host::Desktop, sid, None, false, &mut budget).is_none());
    }

    #[test]
    fn last_command_is_what_a_shell_replaces_itself_with() {
        let words = |script: &str| last_command(script).map(|words| words.join("|"));
        for (script, expected) in [
            ("probe whoami --json", "probe|whoami|--json"),
            ("sleep 60; probe whoami", "probe|whoami"),
            ("cd /tmp && probe whoami 2>&1", "probe|whoami"),
            ("true\nprobe whoami;\n", "probe|whoami"),
            ("FOO=1 BAR='a b' probe whoami", "probe|whoami"),
            (
                "probe send --body 'a; b && c'",
                "probe|send|--body|a; b && c",
            ),
            ("probe send --key=value", "probe|send|--key=value"),
            ("probe whoami > /tmp/out 2>/dev/null", "probe|whoami"),
            ("probe whoami &>/tmp/out", "probe|whoami"),
            ("probe send --body \"$TEXT\"", "probe|send|--body|$TEXT"),
            (
                "probe send --body '> quoted' 2>&1",
                "probe|send|--body|> quoted",
            ),
            ("probe send --body a\\>b", "probe|send|--body|a>b"),
            ("probe send a>out", "probe|send|a"),
            ("sleep 1; exec probe whoami", "probe|whoami"),
            ("env FOO=1 probe whoami", "probe|whoami"),
            ("command probe env", "probe|env"),
        ] {
            assert_eq!(words(script).as_deref(), Some(expected), "{script}");
        }
        for script in ["", " ; ", "FOO=1", "probe 'unclosed", "probe >"] {
            assert_eq!(words(script), None, "{script}");
        }
    }
}
