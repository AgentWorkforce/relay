//! Cursor's `stop` hook waiting at the end of a turn, so a message for a
//! conversation that has finished its turn wakes it, in the Cursor editor
//! and in an interactive Cursor CLI session alike.
//!
//! A conversation idle in its window or at its CLI prompt runs no hook
//! until its person starts a turn. So Agent Relay's `stop` entry
//! (`cursor-hook --wait`) does not answer at once when a completed turn has
//! nothing pending. Cursor has already marked the turn completed, so the
//! chat is idle and its person can type; the hook stays until a message is
//! staged for the conversation and answers it as `followup_message`, which
//! Cursor submits as the next user turn. When that turn ends Cursor runs
//! the hook again. `cursor-agent -p` runs no `stop` hook, so nothing waits
//! there.
//!
//! A follow-up a hook of an older turn gives once a newer turn owns the
//! chat starts a turn nobody asked for, and nobody reads the answer of a
//! hook whose window reloaded or whose `cursor-agent` quit. So a waiting
//! hook takes a message only while
//! - its parent is still the process that started it, under the
//!   conversation's holder (`Holder`), which still runs with the same pid
//!   and start time;
//! - it is its conversation's newest waiting hook, which
//!   `<inbox>/waiting/<id>.wait` names, and waits after the conversation's
//!   current turn, which `<id>.turn` names: `beforeSubmitPrompt` writes it
//!   as a turn starts (a turn that runs none, a CLI follow-up's or one the
//!   editor started itself, is named by its `stop` once the turn before it
//!   ended: `stop_seen`), and every run of Agent Relay's hook first retires
//!   a waiting hook when either belongs to another turn (`turn_seen`). A
//!   `stop` hook of an older turn run late neither claims nor waits, and
//!   while `<id>.turn` is missing, corrupt or of another version, no hook
//!   does, until the next turn starts;
//! - that holder still runs the conversation: the editor's record still
//!   gives it to that host and a hook of it ran within `editor::IDLE`, or
//!   that `cursor-agent` is still the one process holding its store open;
//!   and this build's waiting entry is still in `~/.cursor/hooks.json`.
//!
//! It checks again, claims and answers under one lock per conversation,
//! which taking over and retiring take too, so a message is claimed by one
//! hook and answered by it, or put back. A message already pending when
//! the turn ends is answered at once, under the same lock, while the window
//! still holds the conversation. The window between a person
//! submitting a prompt and Cursor running its `beforeSubmitPrompt` hooks is
//! Cursor's own and cannot be closed from a hook.

mod state;

use super::inbox::{drain, pending, unclaim};
use super::{editor, payload_session, CursorConfig};
use crate::relay::daemon::TurnEndAdvisory;
use crate::relay::process::ProcessTable;
use serde_json::Value;
use state::{current_turn, generation, locked, nonce, read, store, waiter_file, Waiter};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) use state::activity;
#[cfg(test)]
use state::{activity_path, read_turn, turn_file, TURN_VERSION};
pub(super) use state::{continued, observe, stale_stop};
pub use state::{stop_seen, turn_seen};

/// The flag Agent Relay's `stop` entry runs its hook with.
pub const WAIT_FLAG: &str = "--wait";

/// Cursor's timeout for that entry, in seconds: an hour, the longest
/// Cursor takes without warning that a hook is very long.
pub(super) const WAIT_TIMEOUT: u64 = 60 * 60;

/// How long a hook waits. It stops a minute before Cursor's timeout would
/// end it, so it is never ended between a claim and its answer.
pub const WAIT: Duration = Duration::from_secs(WAIT_TIMEOUT - 60);

/// How often a waiting hook looks for a message.
pub const POLL: Duration = Duration::from_secs(1);

/// How many polls apart it reads `hooks.json` again.
const SETTINGS_EVERY: u32 = 15;

/// Whether `payload` is a turn a hook waits after: a `stop` whose turn
/// completed, with the turn's id.
pub fn waits_after(payload: &Value) -> bool {
    payload["hook_event_name"] == "stop"
        && payload["status"] == "completed"
        && payload_session(payload).is_some()
        && generation(payload).is_some()
}

/// What a waiting hook checks besides its conversation's inbox.
pub struct Watch<'a> {
    /// The waiting hook's own pid.
    pub pid: i32,
    /// When it stops waiting.
    pub until: Instant,
    pub poll: Duration,
    /// Whether it was asked to stop.
    pub stopping: &'a dyn Fn() -> bool,
    /// Whether this build's waiting entry is still in `hooks.json`.
    pub installed: &'a dyn Fn() -> bool,
    /// Runs a claim while that entry is there, and keeps it there until the
    /// claim is answered (`CursorSettings::while_waiting`); `Removed` when
    /// it is not.
    pub claiming: &'a Claiming<'a>,
}

/// `Watch::claiming`.
pub type Claiming<'a> = dyn Fn(&mut dyn FnMut() -> Option<Ended>) -> Option<Ended> + 'a;

/// How a waiting hook ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// It answered with the conversation's messages.
    Answered,
    /// The wait ran out.
    TimedOut,
    /// Its parent or the conversation's holder is gone: the window
    /// reloaded or closed, or the `cursor-agent` quit.
    Orphaned,
    /// A newer waiting hook or a hook of a newer turn took over.
    Retired,
    /// The holder no longer runs the conversation: the record no longer
    /// gives it to that host, or no hook of it ran within `editor::IDLE`,
    /// or the `cursor-agent` no longer holds its store or another one holds
    /// it too.
    Moved,
    /// This build's waiting entry left `hooks.json`.
    Removed,
    /// It was asked to stop.
    Stopped,
    /// Its answer could not be written, so its claims went back, or its
    /// lock could not be taken.
    Failed,
}

/// What runs the conversation a waiting hook waits in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// A Cursor window's extension host.
    Editor { host: i32 },
    /// The `cursor-agent` holding the conversation's store.
    Cli { agent: i32 },
}

impl Holder {
    fn pid(self) -> i32 {
        match self {
            Holder::Editor { host } => host,
            Holder::Cli { agent } => agent,
        }
    }
}

/// Answers the completed turn of the `stop` payload `payload`, whose hook
/// runs under `holder`, through `write`, which says whether the answer was
/// written in full. It answers at once when messages are pending,
/// otherwise as soon as one is staged while this hook may still take it
/// (module docs).
///
/// `advisory` (the build's turn-end advisory) goes only with the answer
/// given at once as the turn ends, never with one the wait gives later; it
/// is taken out of the option once that answer is written.
pub fn wait(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    holder: Holder,
    payload: &Value,
    watch: &Watch<'_>,
    advisory: &mut Option<TurnEndAdvisory>,
    write: &mut dyn FnMut(&Value) -> bool,
) -> Ended {
    wait_with_take(
        config,
        table,
        holder,
        payload,
        watch,
        (advisory, &mut || None),
        write,
    )
}

/// The core hook's lazy take: called only inside the guarded initial claim,
/// never by the poll loop or a hook that was stopped, retired or removed.
pub(super) fn wait_with_take(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    holder: Holder,
    payload: &Value,
    watch: &Watch<'_>,
    initial: (
        &mut Option<TurnEndAdvisory>,
        &mut dyn FnMut() -> Option<TurnEndAdvisory>,
    ),
    write: &mut dyn FnMut(&Value) -> bool,
) -> Ended {
    let (advisory, take) = initial;
    let waiting = match Waiting::new(config, table, holder, payload, watch.pid) {
        Ok(waiting) => waiting,
        Err(ended) => return ended,
    };
    // While the window still holds the conversation and its turn is the
    // current one, this hook takes over from an older one before it claims,
    // so the older one takes nothing more, then answers what is pending now
    // at once. Past `watch.until` it takes nothing.
    let first = locked(config, waiting.session, || {
        waiting.first_attempt(payload, watch, advisory, take, write)
    });
    let ended = match first {
        None => return Ended::Failed,
        Some(Some(ended)) => ended,
        Some(None) => waiting.poll(payload, watch, write),
    };
    if waiter_file(config, waiting.session).exists() {
        locked(config, waiting.session, || {
            if waiting.mine() {
                let _ = std::fs::remove_file(waiter_file(config, waiting.session));
            }
        });
    }
    ended
}

/// Hands the conversation's pending messages over through `write`: claims
/// are tombstoned once the answer was written and put back if not. `None`
/// when nothing could be claimed.
fn answer(
    config: &CursorConfig,
    payload: &Value,
    advisory: &mut Option<TurnEndAdvisory>,
    write: &mut dyn FnMut(&Value) -> bool,
) -> Option<Ended> {
    let text = advisory.as_ref().map(|advisory| advisory.text.as_str());
    let answer = super::inbox::hook_answer_with(config, payload, text)?;
    Some(if write(&answer.output) {
        drain(&answer.claimed);
        advisory.take();
        Ended::Answered
    } else {
        unclaim(config, &answer.claimed);
        Ended::Failed
    })
}

/// One waiting hook: what it waits after, and the holder it waits under.
struct Waiting<'a> {
    config: &'a CursorConfig,
    table: &'a dyn ProcessTable,
    session: &'a str,
    me: Waiter,
    /// The hook's parent when it started.
    parent: i32,
    holder: Holder,
    host: i32,
    host_start: u64,
}

impl<'a> Waiting<'a> {
    fn new(
        config: &'a CursorConfig,
        table: &'a dyn ProcessTable,
        holder: Holder,
        payload: &'a Value,
        pid: i32,
    ) -> Result<Waiting<'a>, Ended> {
        let host = holder.pid();
        let (Some(session), Some(generation), true) = (
            payload_session(payload),
            generation(payload),
            waits_after(payload),
        ) else {
            return Err(Ended::Failed);
        };
        let parent = table.process(pid).map(|process| process.parent);
        let host_start = table.process(host).map(|process| process.start);
        let (Some(parent), Some(host_start)) = (parent, host_start) else {
            return Err(Ended::Orphaned);
        };
        if !reaches(table, parent, host) {
            return Err(Ended::Orphaned);
        }
        Ok(Waiting {
            config,
            table,
            session,
            me: Waiter {
                pid,
                nonce: nonce(pid),
                generation: generation.to_string(),
            },
            parent,
            holder,
            host,
            host_start,
        })
    }

    fn first_attempt(
        &self,
        payload: &Value,
        watch: &Watch<'_>,
        advisory: &mut Option<TurnEndAdvisory>,
        take: &mut dyn FnMut() -> Option<TurnEndAdvisory>,
        write: &mut dyn FnMut(&Value) -> bool,
    ) -> Option<Ended> {
        if let Some(ended) = interrupted(watch)
            .or_else(|| self.lost())
            .or_else(|| self.shared())
            .or_else(|| self.stale().then_some(Ended::Retired))
        {
            return Some(ended);
        }
        (watch.claiming)(&mut || {
            if !store(self.config, self.session, &self.me) {
                return Some(Ended::Failed);
            }
            if advisory.is_none() {
                *advisory = take();
            }
            // A socket take can block while shutdown or cancellation asks this
            // hook to stop.
            interrupted(watch).or_else(|| answer(self.config, payload, advisory, write))
        })
    }

    /// Looks for a message every `watch.poll` until it answers one or may
    /// no longer take one.
    fn poll(
        &self,
        payload: &Value,
        watch: &Watch<'_>,
        write: &mut dyn FnMut(&Value) -> bool,
    ) -> Ended {
        let mut polls = 0u32;
        loop {
            let settings = polls.is_multiple_of(SETTINGS_EVERY);
            if let Some(ended) = interrupted(watch)
                .or_else(|| self.gone())
                .or_else(|| settings.then(|| uninstalled(watch)).flatten())
            {
                return ended;
            }
            if !pending(self.config, self.session).is_empty() {
                let taken = locked(self.config, self.session, || {
                    self.gone().or_else(|| self.shared()).or_else(|| {
                        (watch.claiming)(&mut || answer(self.config, payload, &mut None, write))
                    })
                });
                match taken {
                    None => return Ended::Failed,
                    Some(Some(ended)) => return ended,
                    Some(None) => {}
                }
            }
            polls = polls.wrapping_add(1);
            std::thread::sleep(watch.poll);
        }
    }

    /// Why this hook may no longer take a message, if it may not.
    fn gone(&self) -> Option<Ended> {
        self.lost()
            .or_else(|| (!self.mine() || self.stale()).then_some(Ended::Retired))
    }

    /// Whether its holder no longer runs the conversation, and how.
    fn lost(&self) -> Option<Ended> {
        if !self.alive() {
            Some(Ended::Orphaned)
        } else if !self.holds() {
            Some(Ended::Moved)
        } else {
            None
        }
    }

    fn holds(&self) -> bool {
        match self.holder {
            Holder::Editor { .. } => {
                editor::holds(self.config, self.session, self.host, self.host_start)
            }
            Holder::Cli { agent } => {
                super::held_session(self.config, self.table, agent).as_deref() == Some(self.session)
            }
        }
    }

    /// Whether a second `cursor-agent` resumed its CLI conversation beside
    /// its own, which leaves whose turn a hook ends unknowable, so a hook
    /// starting now takes nothing either (`super::hook_caller`). Checked only
    /// as it claims, since it reads every process.
    fn shared(&self) -> Option<Ended> {
        let Holder::Cli { agent } = self.holder else {
            return None;
        };
        let uid = crate::relay::peer::current_uid();
        let alone = super::held(self.config, self.table, uid, self.session)
            .is_some_and(|held| held.pid == agent);
        (!alone).then_some(Ended::Moved)
    }

    /// Whether its parent and its holder are the ones it started under, the
    /// one still under the other.
    fn alive(&self) -> bool {
        self.table
            .process(self.me.pid)
            .map(|process| process.parent)
            == Some(self.parent)
            && reaches(self.table, self.parent, self.host)
            && self
                .table
                .process(self.host)
                .is_some_and(|process| process.start == self.host_start)
            && !self.table.zombie(self.host)
    }

    /// Whether it is still the conversation's newest waiting hook.
    fn mine(&self) -> bool {
        read(self.config, self.session).as_ref() == Some(&self.me)
    }

    /// Whether the turn it waits after is not the conversation's current
    /// one, or which that is cannot be read.
    fn stale(&self) -> bool {
        current_turn(self.config, self.session).as_deref() != Some(self.me.generation.as_str())
    }
}

/// Whether `pid` is `host` or runs under it. A hook whose launcher exited
/// was handed to another parent, so it no longer does.
fn reaches(table: &dyn ProcessTable, mut pid: i32, host: i32) -> bool {
    for _ in 0..crate::relay::process::MAX_ANCESTRY {
        if pid == host {
            return true;
        }
        if pid <= 1 {
            return false;
        }
        let Some(process) = table.process(pid) else {
            return false;
        };
        pid = process.parent;
    }
    false
}

/// Whether the waiting `stop` entry is gone from `hooks.json`, read every
/// `SETTINGS_EVERY` polls while there is nothing to claim; a claim checks
/// it through `Watch::claiming`.
fn uninstalled(watch: &Watch<'_>) -> Option<Ended> {
    (!(watch.installed)()).then_some(Ended::Removed)
}

/// Whether the hook was asked to stop or its wait ran out.
fn interrupted(watch: &Watch<'_>) -> Option<Ended> {
    if (watch.stopping)() {
        Some(Ended::Stopped)
    } else if Instant::now() >= watch.until {
        Some(Ended::TimedOut)
    } else {
        None
    }
}

/// SIGTERM, SIGINT and SIGHUP, which ask a waiting hook to stop: it then
/// takes nothing more and ends at its next poll, instead of being ended
/// between a claim and its answer. Windows has no hook that waits.
pub struct Interrupts {
    stop: Arc<AtomicBool>,
}

impl Interrupts {
    pub fn install() -> Interrupts {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        for signal in [
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGHUP,
        ] {
            let _ = signal_hook::flag::register(signal, stop.clone());
        }
        Interrupts { stop }
    }

    pub fn requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
#[path = "wait_tests.rs"]
mod tests;
