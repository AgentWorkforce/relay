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
//! moment. A shell that was given a ticket (`call`) is named by it instead.
use super::{call, proof, shell as host_shell, AntigravityConfig, Host};
use crate::relay::claude::clear::start_epoch_ms;
use crate::relay::process::{ProcessInfo, ProcessTable, StartClock};
use crate::relay::store::is_uuid;
use serde_json::Value;

mod recorded;
mod shell;
mod transcript;

use shell::last_command;
pub(super) use transcript::{inflight_hook_invocation, read_tail, transcript_path};
use transcript::{launches, transcript_file, TranscriptFile};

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
    // A ticket this shell was given decides alone: every rule below infers
    // from times and recorded text what the ticket was issued for.
    if let Some(chat) = call::chat_of(config, table, (host, kind), direct_child, &held) {
        return chat.ok_or(Miss::Unproven);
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
    let ctx = MatchContext {
        platform,
        config,
        table,
        uid,
        host_pid: host.pid,
        kind,
        held: &held,
        contested,
        started,
    };
    let chosen = choose_caller(&ctx, child)?;
    let still_same = table.process(host.pid) == Some(host)
        && table.process(child.pid) == Some(child)
        && proof::attributable(config, table, host.pid, uid)
            .iter()
            .any(|sid| sid == &chosen);
    still_same.then_some(chosen).ok_or(Miss::Unproven)
}

struct MatchContext<'a> {
    platform: proof::Platform,
    config: &'a AntigravityConfig,
    table: &'a dyn ProcessTable,
    uid: u32,
    host_pid: i32,
    kind: Host,
    held: &'a [String],
    contested: &'a [String],
    started: Option<i64>,
}

fn choose_caller(ctx: &MatchContext<'_>, child: ProcessInfo) -> Result<String, Miss> {
    if ctx.platform == proof::Platform::Windows {
        return windows_caller(ctx, child);
    }
    if let Some(script) = host_shell::shell_command(ctx.table, child.pid) {
        // A contested look found no shell here, so the process has become one
        // since, and any chat's command can do that with any script.
        if !ctx.contested.is_empty() {
            return Err(Miss::Unproven);
        }
        return call::recorded_as(ctx.config, ctx.held, script)
            .and_then(|script| chat_of_shell(ctx.config, ctx.kind, ctx.held, &script, ctx.started))
            .ok_or(Miss::Unproven);
    }
    // `run_command` gives its shell a terminal. Hooks and MCP servers,
    // which the runtime also starts itself and no transcript records,
    // have pipes.
    let arguments = ctx.table.arguments(child.pid);
    if arguments.is_empty() || !ctx.table.has_terminal(child.pid) {
        return Err(Miss::Unproven);
    }
    only_chat_matching(ctx, &|command| command.became(&arguments))
}

fn windows_caller(ctx: &MatchContext<'_>, child: ProcessInfo) -> Result<String, Miss> {
    // How the CLI starts its shells on Windows has not been measured.
    if ctx.kind == Host::Cli {
        return Err(Miss::Unproven);
    }
    let script = host_shell::system_powershell_command(ctx.platform, ctx.table, child.pid)
        .and_then(|script| call::recorded_as(ctx.config, ctx.held, script))
        .ok_or(Miss::Unproven)?;
    only_chat_matching(ctx, &|command| script.contains(&command.recorded))
}

fn only_chat_matching(
    ctx: &MatchContext<'_>,
    is_its: &dyn Fn(&Command) -> bool,
) -> Result<String, Miss> {
    let mut open = proof::held(ctx.config, ctx.table, ctx.host_pid, ctx.uid);
    open.extend_from_slice(ctx.contested);
    let slack = record_slack_ms(ctx.table.start_clock());
    let started = ctx.started.ok_or(Miss::Unproven)?;
    let found = only_chat_to_start(ctx.config, ctx.kind, open, ctx.held, started, slack, is_its)
        .and_then(|sid| ctx.held.contains(&sid).then_some(sid).ok_or(Miss::Unproven));
    // A chat whose transcript is gone had nothing to start as far as this
    // look can tell, but an earlier one saw that it did.
    let readable = ctx.contested.iter().all(|sid| {
        matches!(
            transcript_file(ctx.config, ctx.kind, sid),
            TranscriptFile::Readable(_)
        )
    });
    if !readable {
        return Err(Miss::Unproven);
    }
    found.map_err(|miss| map_contest_miss(ctx.platform, ctx.kind, ctx.contested, miss))
}

fn map_contest_miss(
    platform: proof::Platform,
    kind: Host,
    contested: &[String],
    miss: Miss,
) -> Miss {
    match (platform, kind, miss) {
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
    }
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

/// The one chat of `held` that recorded exactly one of `script`, what may have
/// been recorded for the command line of a shell the runtime started at `started`, when that is known.
///
/// A chat counts only once it has recorded its command, and while the runtime
/// has its database open. Until then another that runs the same command is
/// taken for it; a ticket prevents that.
fn chat_of_shell(
    config: &AntigravityConfig,
    host: Host,
    held: &[String],
    script: &[String],
    started: Option<i64>,
) -> Option<String> {
    let mut matches = Vec::new();
    let mut uncertain = false;
    let mut scan_budget = MAX_CALLER_SCAN_BYTES;
    for sid in held {
        match launches(config, host, sid, started, false, &mut scan_budget) {
            Some(found) if found.commands.iter().any(|c| script.contains(&c.recorded)) => {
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
