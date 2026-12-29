//! Tickets that tie one `run_command` to the chat that asked for it.
//!
//! The rules in `caller` infer a tool process's chat from when it started and
//! what the chats recorded. Two chats running the same command at the same
//! moment leave them nothing to tell the processes apart by. A ticket does:
//!
//! 1. Before a `run_command` that names Agent Relay, Antigravity runs the
//!    managed `PreToolUse` hook. The hook is proven as every managed hook is
//!    (`sessions::hook_with_advisory`), so its conversation is Antigravity's
//!    word, not the chat's. The core answers with the same command, behind one
//!    that presents a ticket issued for this call.
//! 2. The shell Antigravity starts runs that first. The core reads from the
//!    kernel which process presented the ticket, and binds the ticket to the
//!    shell it runs in: its pid and its start, which outlast an `exec`.
//! 3. `caller` names the bound chat for whatever runs in that shell.
//!
//! The ticket is not a password. It can be read by any process of this user
//! once its shell runs, so by itself it proves nothing: the shell must be the
//! runtime's own child, with a terminal, started after the ticket was issued,
//! and show exactly the command the core wrote, which the chat must have
//! recorded. A ticket presented from a second shell names nobody from then
//! on, in either shell. What is left is a chat that reads another's ticket
//! before that chat's shell has started, and is served until it does.
//!
//! A command without a ticket is named by the rules in `caller`, as before.
use super::caller::{powershell_command, records, shell_command};
use super::proof::{self, Platform};
use super::{settings, AntigravityConfig, Host};
use crate::relay::claude::clear::start_epoch_ms;
use crate::relay::process::{ProcessInfo, ProcessTable};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

/// The hook event, the helper's subcommand and what the core is asked.
pub const CALL_FLAG: &str = "call";
pub const PRESENT: &str = "present";
pub const SUBCOMMAND: &str = "antigravity-call";

const TICKET_HEX: usize = 32;
/// The longest command a ticket is put before.
const MAX_COMMAND: usize = 64 * 1024;
/// How long a ticket waits for its shell. A person may have to allow the
/// command first.
const UNUSED_MS: i64 = 30 * 60 * 1000;
const MAX_TICKETS: usize = 512;
/// How far a shell's start may precede the time its ticket was issued:
/// Linux's boot time is in whole seconds.
const START_SLACK_MS: i64 = 2_000;
/// How often, and for how long in all, the chat's record of the command is
/// looked for: its shell can start before the transcript is written.
const RECORD_RETRY: Duration = Duration::from_millis(100);
const RECORD_TRIES: u32 = 15;

#[derive(Debug)]
struct Ticket {
    id: String,
    sid: String,
    runtime: ProcessInfo,
    /// The command as the chat recorded it, and as its shell shows it.
    recorded: String,
    script: String,
    issued_ms: i64,
    shell: Option<ProcessInfo>,
    /// Other shells that presented it. Any makes it nobody's.
    others: Vec<ProcessInfo>,
}

/// The tickets this core issued. They do not outlive it.
#[derive(Debug, Default)]
pub(super) struct Calls(Vec<Ticket>);

/// What the tickets say about a shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Bound {
    /// This chat's, in this runtime.
    Chat(String, ProcessInfo),
    /// Its ticket was presented from two shells.
    Disputed,
}

impl Calls {
    /// As a core that restarted.
    #[cfg(test)]
    pub(super) fn forget(&mut self) {
        self.0.clear();
    }

    fn of(&self, shell: ProcessInfo) -> Option<Bound> {
        let ticket = self
            .0
            .iter()
            .find(|t| t.shell == Some(shell) || t.others.contains(&shell))?;
        Some(if ticket.others.is_empty() {
            Bound::Chat(ticket.sid.clone(), ticket.runtime)
        } else {
            Bound::Disputed
        })
    }

    /// Forgets tickets that waited too long and those whose shells ended.
    /// False when no room is left.
    fn prune(&mut self, table: &dyn ProcessTable, now_ms: i64) -> bool {
        let alive = |shell: &ProcessInfo| table.process(shell.pid) == Some(*shell);
        self.0.retain(|ticket| match ticket.shell {
            None => now_ms - ticket.issued_ms < UNUSED_MS,
            Some(shell) => alive(&shell) || ticket.others.iter().any(alive),
        });
        self.0.len() < MAX_TICKETS
    }

    /// Binds the ticket `id` to `shell`. False when another shell has it.
    fn bind(&mut self, id: &str, shell: ProcessInfo) -> bool {
        let Some(ticket) = self.0.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        match ticket.shell {
            None => ticket.shell = Some(shell),
            Some(bound) if bound == shell => {}
            Some(_) => {
                if !ticket.others.contains(&shell) {
                    ticket.others.push(shell);
                }
            }
        }
        ticket.others.is_empty()
    }
}

/// Whether a command may call Agent Relay itself, so that it needs a ticket.
/// Any other keeps the exact command its chat asked for.
pub fn may_call_relay(command: &str) -> bool {
    let command = command.to_ascii_lowercase();
    command.len() <= MAX_COMMAND
        && ["agent-relay", "agentrelay"]
            .iter()
            .any(|name| command.contains(name))
}

/// How `command` itself names the managed helper, if it does, as it can be
/// written before that command. Antigravity checks a person's permission
/// rules against every program in the changed command, so one they allowed
/// must not come with another that they did not.
fn helper_in(config: &AntigravityConfig, command: &str) -> Option<String> {
    let helper = config.helper();
    let is_helper = |path: &Path| same_file::is_same_file(path, &helper).unwrap_or(false);
    let plain = |word: &str| {
        word.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+@".contains(&b))
    };
    let words = shell_words::split(command).ok()?;
    words
        .into_iter()
        .filter(|word| word.contains("agent-relay"))
        .find_map(|word| {
            if let Some(rest) = word.strip_prefix("~/") {
                return (plain(rest) && is_helper(&config.home.join(rest))).then_some(word);
            }
            if Path::new(&word).is_absolute() {
                return is_helper(Path::new(&word)).then(|| match plain(&word) {
                    true => word,
                    false => crate::relay::outbound::shell_quote(&word),
                });
            }
            // A bare name is found on the shell's PATH, where Agent Relay
            // puts it. Whatever runs has to be the helper to be answered.
            let installed = config.home.join(".local/bin").join(&word);
            (plain(&word) && !word.contains('/') && is_helper(&installed)).then_some(word)
        })
}

/// What goes before `command` to present the ticket `id`.
fn presenting(platform: Platform, config: &AntigravityConfig, id: &str, command: &str) -> String {
    let helper = config.helper();
    let helper = helper.to_string_lossy();
    let program = match platform {
        Platform::Windows => format!("& '{}'", helper.replace('\'', "''")),
        _ => helper_in(config, command)
            .unwrap_or_else(|| crate::relay::outbound::shell_quote(&helper)),
    };
    let build = settings::build_argument(config)
        .map(|argument| format!(" {argument}"))
        .unwrap_or_default();
    format!("{program} {SUBCOMMAND} --ticket={id}{build}; ")
}

/// The ticket that `script` presents and the command after it, when a core of
/// this build wrote it.
fn presented<'a>(
    platform: Platform,
    config: &AntigravityConfig,
    script: &'a str,
) -> Option<(&'a str, &'a str)> {
    let marker = format!(" {SUBCOMMAND} --ticket=");
    let from = script.find(&marker)? + marker.len();
    let id = script.get(from..from + TICKET_HEX)?;
    let command = script[from..].split_once("; ")?.1;
    let line = presenting(platform, config, id, command);
    (script.strip_prefix(line.as_str()) == Some(command)).then_some((id, command))
}

/// Issues a ticket for the `run_command` in `payload` that the conversation
/// `sid` is about to run in `runtime`, and answers the hook with the command
/// that presents it. The caller has proven the hook. `{}` leaves the command
/// alone.
pub(super) fn issue(
    platform: Platform,
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    runtime: ProcessInfo,
    host: Host,
    sid: &str,
    payload: &Value,
) -> Value {
    let call = &payload["toolCall"];
    let command = call["args"]["CommandLine"].as_str().unwrap_or_default();
    // How the CLI starts its shells on Windows has not been measured.
    if call["name"] != "run_command"
        || !may_call_relay(command)
        || (platform == Platform::Windows && host == Host::Cli)
        || presented(platform, config, command).is_some()
    {
        return json!({});
    }
    let mut bytes = [0u8; TICKET_HEX / 2];
    if getrandom::getrandom(&mut bytes).is_err() {
        return json!({});
    }
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let script = format!("{}{command}", presenting(platform, config, &id, command));
    let issued_ms = chrono::Utc::now().timestamp_millis();
    let mut calls = config.calls();
    if !calls.prune(table, issued_ms) {
        return json!({});
    }
    calls.0.push(Ticket {
        id,
        sid: sid.to_owned(),
        runtime,
        recorded: command.to_owned(),
        script: script.clone(),
        issued_ms,
        shell: None,
        others: Vec::new(),
    });
    json!({"overwrite": {"CommandLine": script}})
}

/// Binds the ticket that the helper process `pid` presents to the shell it
/// runs in. False, and nothing bound, unless that shell is proven to be the
/// one Antigravity started for the call the ticket was issued for.
pub fn present(config: &AntigravityConfig, table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
    let table = table.uncached().unwrap_or(table);
    proof::lookup(table, || {
        present_on(proof::PLATFORM, config, table, uid, pid, RECORD_TRIES).unwrap_or(false)
    })
}

pub(super) fn present_on(
    platform: Platform,
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    tries: u32,
) -> Option<bool> {
    let own = |pid: i32| {
        table
            .process(pid)
            .filter(|process| process.uid == uid && !table.zombie(pid))
    };
    if !config.enabled() {
        return None;
    }
    let helper = own(pid)?;
    let id = settings::ticket_of_helper(config, table, pid)?;
    let shell = own(helper.parent)?;
    let (runtime, host) = proof::host_on(platform, table, shell.parent, uid)?;
    let (sid, recorded, script, issued_ms) = {
        let calls = config.calls();
        let ticket = calls.0.iter().find(|t| t.id == id)?;
        if ticket.runtime != runtime {
            return None;
        }
        (
            ticket.sid.clone(),
            ticket.recorded.clone(),
            ticket.script.clone(),
            ticket.issued_ms,
        )
    };
    let started = start_epoch_ms(table.start_clock(), &shell)?;
    if started < issued_ms - START_SLACK_MS {
        return None;
    }
    // The shell waits for the helper, so it still shows what it was given.
    let shows = if platform == Platform::Windows {
        let powershell = proof::windows_powershell()?;
        proof::same_path(platform, &table.executable(shell.pid)?, &powershell)
            && powershell_command(&table.arguments(shell.pid)) == Some(script.as_str())
    } else {
        table.has_terminal(shell.pid)
            && shell_command(table, shell.pid).as_deref() == Some(script.as_str())
    };
    if !shows {
        return None;
    }
    let mut left = tries;
    while !records(config, host, &sid, started, &recorded) {
        left = left.checked_sub(1).filter(|left| *left > 0)?;
        std::thread::sleep(RECORD_RETRY);
    }
    let holds = proof::attributable(config, table, runtime.pid, uid).contains(&sid);
    let same = [helper, shell, runtime]
        .iter()
        .all(|process| table.process(process.pid) == Some(*process));
    (holds && same).then(|| config.calls().bind(&id, shell))
}

/// What the tickets say about `shell`, a child of a runtime.
pub(super) fn bound(config: &AntigravityConfig, shell: ProcessInfo) -> Option<Bound> {
    config.calls().of(shell)
}

/// The command a shell's `script` runs once it has presented its ticket, or
/// `script` itself without one. None when this core issued that ticket: such
/// a shell is named by it or not at all.
pub(super) fn without_ticket<'a>(
    platform: Platform,
    config: &AntigravityConfig,
    script: &'a str,
) -> Option<&'a str> {
    match presented(platform, config, script) {
        // From before this core started.
        Some((id, command)) => (!config.calls().0.iter().any(|t| t.id == id)).then_some(command),
        None => Some(script),
    }
}

/// Whether `argument` is the helper's `--ticket=<id>`, and which.
pub(super) fn ticket_argument(argument: &str) -> Option<&str> {
    argument
        .strip_prefix("--ticket=")
        .filter(|id| id.len() == TICKET_HEX && id.bytes().all(|b| b.is_ascii_hexdigit()))
}
