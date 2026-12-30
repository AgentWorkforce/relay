//! Tickets that tie one `run_command` to the chat that asked for it.
//!
//! The rules in `caller` infer a tool process's chat from when it started and
//! what the chats recorded. Two chats running the same command at the same
//! moment leave them nothing to tell the processes apart by. A ticket does:
//!
//! 1. Before a `run_command` that names Agent Relay, Antigravity runs the
//!    managed `PreToolUse` hook. The hook is proven as every managed hook is
//!    (`hook_proof`), so its conversation is Antigravity's
//!    word, not the chat's. The core answers with the same command, behind one
//!    that presents a ticket issued for this call.
//! 2. The shell Antigravity starts runs that first, so the core sees the shell
//!    before the command can replace it. It binds the ticket to the shell's pid
//!    and start, which outlast an `exec`.
//! 3. `caller` names the bound chat for whatever runs in that shell.
//!
//! The ticket is not a password. It can be read by any process of this user
//! once its shell runs, so by itself it proves nothing: the shell must be the
//! runtime's own child, with a terminal, started after the ticket was issued,
//! and show exactly the command the core wrote, which the chat must have
//! recorded. A shell that shows all that is bound whether or not the helper
//! reached the core (`claim`). Two shells that show one ticket are both
//! nobody's from then on.
//!
//! What is left is a chat that reads another's ticket and replaces its own
//! shell with one that shows the same command while the real shell does not
//! show it: before that starts, when it never does because the person refused
//! the command, or when it was replaced before the core saw it, because its
//! helper was stopped or the core was too slow.
//!
//! Windows gets no tickets (`issue`).
//!
//! A command without a ticket is named by the rules in `caller`, as before,
//! and so is one whose ticket this core does not know.
use super::caller::records;
use super::proof::{self, Platform};
use super::{programs, settings, shell, AntigravityConfig, Host};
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
/// The longest command, with its ticket, that is looked at.
const MAX_COMMAND: usize = 64 * 1024;
/// How long a ticket waits for its shell. A person may have to allow the
/// command first.
const UNUSED_MS: i64 = 30 * 60 * 1000;
const MAX_TICKETS: usize = 512;
/// How many of them one chat may leave unused. The oldest goes first.
const MAX_UNUSED: usize = 32;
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
    /// Other shells that showed it. Any makes it nobody's.
    others: Vec<ProcessInfo>,
    /// A chat asked for the ticket's own script and got no ticket for it, so
    /// two shells may show it.
    copied: bool,
    /// The chat's transcript was seen to hold the command.
    witnessed: bool,
}

impl Ticket {
    fn is_of(&self, shell: ProcessInfo) -> bool {
        self.shell == Some(shell) || self.others.contains(&shell)
    }

    fn is_disputed(&self) -> bool {
        self.copied || !self.others.is_empty()
    }

    /// Binds the ticket to `shell`, or makes it nobody's when another has it.
    fn bind(&mut self, shell: ProcessInfo) {
        if self.shell.is_none() {
            self.shell = Some(shell);
        } else if !self.is_of(shell) {
            self.others.push(shell);
        }
    }
}

/// The tickets this core issued. They do not outlive it.
#[derive(Debug, Default)]
pub(super) struct Calls(Vec<Ticket>);

impl Calls {
    /// As a core that restarted.
    #[cfg(all(test, unix))]
    pub(super) fn forget(&mut self) {
        self.0.clear();
    }

    /// Leaves no room, with tickets of chats that are not used here.
    #[cfg(all(test, unix))]
    pub(super) fn fill(&mut self) {
        let Some(first) = self.0.first() else { return };
        let (runtime, issued_ms) = (first.runtime, first.issued_ms);
        self.0.extend((self.0.len()..MAX_TICKETS).map(|n| Ticket {
            id: format!("{n:032x}"),
            sid: String::new(),
            runtime,
            recorded: String::new(),
            script: String::new(),
            issued_ms,
            shell: None,
            others: Vec::new(),
            copied: false,
            witnessed: false,
        }));
    }

    fn of(&self, shell: ProcessInfo) -> Option<&Ticket> {
        self.0.iter().find(|ticket| ticket.is_of(shell))
    }

    fn known(&self, id: &str) -> Option<&Ticket> {
        self.0.iter().find(|ticket| ticket.id == id)
    }

    /// Forgets tickets that waited too long, those whose shells ended and
    /// the oldest of too many that `sid` did not use. False when no room is
    /// left.
    fn prune(&mut self, table: &dyn ProcessTable, sid: &str, now_ms: i64) -> bool {
        let alive = |shell: &ProcessInfo| table.process(shell.pid) == Some(*shell);
        self.0.retain(|ticket| match ticket.shell {
            None => now_ms - ticket.issued_ms < UNUSED_MS,
            Some(shell) => alive(&shell) || ticket.others.iter().any(alive),
        });
        let unused = |ticket: &Ticket| ticket.shell.is_none() && ticket.sid == sid;
        if self.0.iter().filter(|ticket| unused(ticket)).count() >= MAX_UNUSED {
            if let Some(oldest) = self.0.iter().position(unused) {
                self.0.remove(oldest);
            }
        }
        self.0.len() < MAX_TICKETS
    }
}

/// Whether a command may call Agent Relay itself, so that it needs a ticket.
/// Any other keeps the exact command its chat asked for.
pub fn may_call_relay(command: &str) -> bool {
    command.len() <= MAX_COMMAND && programs::calls_relay(command)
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
        .enumerate()
        .filter(|(_, word)| word.contains("agent-relay"))
        .find_map(|(index, word)| {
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
            // What comes before the name may be what puts it there.
            if index > 0 {
                return None;
            }
            let installed = config.home.join(".local/bin").join(&word);
            (plain(&word) && !word.contains('/') && is_helper(&installed)).then_some(word)
        })
}

/// What goes before `command` to present the ticket `id`.
fn presenting(config: &AntigravityConfig, id: &str, command: &str) -> String {
    let program = helper_in(config, command)
        .unwrap_or_else(|| crate::relay::outbound::shell_quote(&config.helper().to_string_lossy()));
    let build = settings::build_argument(config)
        .map(|argument| format!(" {argument}"))
        .unwrap_or_default();
    format!("{program} {SUBCOMMAND} --ticket={id}{build}; ")
}

/// The ticket that `script` presents first and the command after it, whichever
/// build and helper it was written for. Only its form is read here: anyone can
/// write one.
fn presented(script: &str) -> Option<(&str, &str)> {
    let marker = format!(" {SUBCOMMAND} --ticket=");
    let (program, rest) = script.split_once(&marker)?;
    let one_program = shell_words::split(program).is_ok_and(|words| words.len() == 1);
    let id = rest.get(..TICKET_HEX).filter(|id| is_ticket(id))?;
    let (build, command) = rest[TICKET_HEX..].split_once("; ")?;
    let known_build = match build.strip_prefix(" --profile=") {
        Some(profile) => !profile.contains(|c: char| c.is_whitespace() || ";&|".contains(c)),
        None => matches!(build, "" | " --dev"),
    };
    (one_program && known_build).then_some((id, command))
}

fn is_ticket(id: &str) -> bool {
    id.len() == TICKET_HEX && id.bytes().all(|b| b.is_ascii_hexdigit())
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
    sid: &str,
    payload: &Value,
) -> Value {
    let call = &payload["toolCall"];
    let command = call["args"]["CommandLine"].as_str().unwrap_or_default();
    // On Windows Antigravity runs a command in `cmd` or in PowerShell, and the
    // hook is not told which. No line presents a ticket in both.
    if platform == Platform::Windows || call["name"] != "run_command" || !may_call_relay(command) {
        return json!({});
    }
    let mut calls = config.calls();
    match ticket(config, &mut calls, table, runtime, sid, command) {
        Some(ticket) => {
            let answer = json!({"overwrite": {"CommandLine": ticket.script}});
            calls.0.push(ticket);
            answer
        }
        None => {
            let shown = calls.0.iter_mut().filter(|t| t.script == command);
            shown.for_each(|ticket| ticket.copied = true);
            json!({})
        }
    }
}

/// A new ticket. None when there is no room for it, or when its script would
/// be too long for the hook to ask about if a chat copied it.
fn ticket(
    config: &AntigravityConfig,
    calls: &mut Calls,
    table: &dyn ProcessTable,
    runtime: ProcessInfo,
    sid: &str,
    command: &str,
) -> Option<Ticket> {
    let mut bytes = [0u8; TICKET_HEX / 2];
    getrandom::getrandom(&mut bytes).ok()?;
    let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let script = format!("{}{command}", presenting(config, &id, command));
    let issued_ms = chrono::Utc::now().timestamp_millis();
    let fits = script.len() <= MAX_COMMAND && calls.prune(table, sid, issued_ms);
    fits.then(|| Ticket {
        id,
        sid: sid.to_owned(),
        runtime,
        recorded: command.to_owned(),
        script,
        issued_ms,
        shell: None,
        others: Vec::new(),
        copied: false,
        witnessed: false,
    })
}

/// Binds the ticket that the helper process `pid` presents to the shell it
/// runs in, and waits a moment for the chat's record of the command. False
/// unless that shell is now known to be the chat's.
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
    if !config.enabled() {
        return None;
    }
    let own = |pid: i32| {
        table
            .process(pid)
            .filter(|process| process.uid == uid && !table.zombie(pid))
    };
    let helper = own(pid)?;
    let id = settings::ticket_of_helper(config, table, pid)?;
    let shell = own(helper.parent)?;
    let (runtime, host) = proof::host_on(platform, table, shell.parent, uid)?;
    if table.process(pid) != Some(helper) {
        return None;
    }
    claim(config, table, runtime, shell, &id)?;
    for attempt in 0..tries {
        if attempt > 0 {
            std::thread::sleep(RECORD_RETRY);
        }
        if witnessed(config, table, host, shell) {
            break;
        }
    }
    let calls = config.calls();
    let ticket = calls.of(shell)?;
    Some(ticket.witnessed && !ticket.is_disputed())
}

/// Binds the ticket `id` to `shell` when the kernel shows it to be the one
/// `runtime` started with the command this core wrote for that ticket. Any
/// other child of the runtime that shows it too makes the ticket nobody's.
fn claim(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    runtime: ProcessInfo,
    shell: ProcessInfo,
    id: &str,
) -> Option<()> {
    let (script, issued_ms) = {
        let calls = config.calls();
        let ticket = calls.known(id).filter(|t| t.runtime == runtime)?;
        (ticket.script.clone(), ticket.issued_ms)
    };
    let shows = |process: ProcessInfo| {
        process.parent == runtime.pid
            && process.uid == runtime.uid
            && shell::run_command_script(table, process.pid).as_ref() == Some(&script)
            && table.process(process.pid) == Some(process)
    };
    let started = start_epoch_ms(table.start_clock(), &shell)?;
    if started < issued_ms - START_SLACK_MS || !shows(shell) {
        return None;
    }
    let children = table
        .all_pids()
        .into_iter()
        .filter_map(|pid| table.process(pid));
    let others: Vec<_> = children.filter(|p| *p != shell && shows(*p)).collect();
    if table.process(runtime.pid) != Some(runtime) {
        return None;
    }
    let mut calls = config.calls();
    // A shell that already showed another chat's ticket became this one.
    if calls.of(shell).is_some_and(|ticket| ticket.id != id) {
        return None;
    }
    let ticket = calls.0.iter_mut().find(|ticket| ticket.id == id)?;
    ticket.bind(shell);
    others.into_iter().for_each(|other| ticket.bind(other));
    Some(())
}

/// Whether the chat whose ticket `shell` has recorded the command, now or when
/// this was asked before.
fn witnessed(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    host: Host,
    shell: ProcessInfo,
) -> bool {
    let (sid, recorded) = match config.calls().of(shell) {
        Some(ticket) if ticket.witnessed => return true,
        Some(ticket) => (ticket.sid.clone(), ticket.recorded.clone()),
        None => return false,
    };
    let found = start_epoch_ms(table.start_clock(), &shell)
        .is_some_and(|started| records(config, host, &sid, started, &recorded));
    if found {
        let mut calls = config.calls();
        if let Some(ticket) = calls.0.iter_mut().find(|ticket| ticket.is_of(shell)) {
            ticket.witnessed = true;
        }
    }
    found
}

/// The chat whose ticket the shell `child` of `runtime` has. None when it has
/// none that this core knows, `Some(None)` when its ticket names nobody: two
/// shells showed it, the shell is not the one it was issued for, or its chat
/// has not recorded the command or is not one of `held`. A ticket that
/// fails to prove the only chat `held`, without a second shell showing it,
/// leaves that chat to the rules in `caller`.
pub(super) fn chat_of(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    (runtime, host): (ProcessInfo, Host),
    child: Option<ProcessInfo>,
    held: &[String],
) -> Option<Option<String>> {
    let child = child?;
    if config.calls().of(child).is_none() {
        // Its helper may not have reached the core, or not in time.
        let script = shell::run_command_script(table, child.pid)?;
        let (id, _) = presented(&script)?;
        let sid = config.calls().known(id)?.sid.clone();
        if claim(config, table, runtime, child, id).is_none() {
            return (held != [sid]).then_some(None);
        }
    }
    let recorded = witnessed(config, table, host, child);
    let same = [runtime, child]
        .iter()
        .all(|process| table.process(process.pid) == Some(*process));
    let calls = config.calls();
    let ticket = calls.of(child)?;
    let proven = recorded
        && same
        && !ticket.is_disputed()
        && ticket.runtime == runtime
        && held.contains(&ticket.sid);
    if !proven && !ticket.is_disputed() && held == [ticket.sid.as_str()] {
        return None;
    }
    Some(proven.then(|| ticket.sid.clone()))
}

/// What a chat may have recorded for a shell's `script`: the script itself,
/// and what follows a ticket in it. A ticket this core does not know was
/// issued by another core or before a restart, or the chat wrote it itself,
/// so neither text is preferred. None when this core issued the ticket, unless
/// to the only chat `held`: such a shell is named by it or not at all.
pub(super) fn recorded_as(
    config: &AntigravityConfig,
    held: &[String],
    script: String,
) -> Option<Vec<String>> {
    let Some((id, command)) = presented(&script) else {
        return Some(vec![script]);
    };
    let anothers = |ticket: &Ticket| held != [ticket.sid.as_str()];
    if config.calls().known(id).is_some_and(anothers) {
        return None;
    }
    let command = command.to_owned();
    Some(vec![script, command])
}

/// Whether `argument` is the helper's `--ticket=<id>`, and which.
pub(super) fn ticket_argument(argument: &str) -> Option<&str> {
    argument
        .strip_prefix("--ticket=")
        .filter(|id| is_ticket(id))
}
