//! Aside chats: the agent chats a person runs in the Aside browser, put on
//! the relay as addressable agents.
//!
//! **What a message there can do.** An Aside chat acts in the person's own
//! browser, signed in to the sites that browser profile is signed in to.
//! Whatever another agent's message makes the chat do, it does with those
//! sign-ins. So a chat is never put on the relay by itself, whatever
//! `auto_activate` says: only the person adds one, chat by chat
//! (`agents::auto_activation`, `LocalSessions::activation_check`). Messages
//! only ever wait their turn (`aside session queue`); Agent Relay never
//! steers, stops or resumes a chat.
//!
//! **Where the facts come from.** Aside's daemon keeps each account's chats
//! in `~/.aside/u/<n>/state.db`, read here read-only and never written. That
//! schema is Aside's own and may change, so every read names the columns it
//! needs and a surprise is "unknown", never a guess. The only thing Agent
//! Relay runs is `aside session queue`. Aside's CLI opens the browser when
//! the daemon is not running, so nothing is run until the kernel shows this
//! user's daemon: polling must never open somebody's browser.
//!
//! **Exactly once, or not at all.** `session queue` takes no idempotency
//! key. A receipt is written before it runs ([`journal`]); a message whose
//! receipt exists is only looked for, by its delivery reference, in the
//! chat's queue and turns, and never sent again.
//!
//! **Callers.** The daemon runs every chat, so a process under it is no one
//! chat ([`is_daemon`]) and never the person. A bridge the daemon started may
//! claim one, and [`bridge_session`] checks what can be checked.
//!
//! Aside's daemon is known only on macOS; elsewhere no chat is listed and
//! delivery says why.

use crate::relay::delivery::policy::MessageRef;
use crate::relay::inject::InjectOutcome;
use crate::relay::openclaw::relay_tools::cli::{run, Cli, RunError};
use crate::relay::process::ProcessTable;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{SessionKind, Target};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod bridge;
mod journal;
#[cfg(all(test, unix))]
mod tests;

pub use bridge::bridge_session;

/// Whether Aside, as this module knows it, runs on this platform.
pub const SUPPORTED: bool = cfg!(target_os = "macos");
const UNSUPPORTED: &str = "Aside chats are available only on macOS.";
/// The longest message handed over: the CLI takes it as an argument, and
/// macOS limits all of them together to 1 MiB with the environment.
const MAX_TEXT: usize = 120_000;
/// The most chats listed per account, newest first.
const MAX_LISTED: usize = 500;
/// How long a message Aside took may be in neither the queue nor a turn.
const SETTLE: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub struct AsideConfig {
    /// `~/.aside`.
    pub state: PathBuf,
    /// Where Aside unpacks its daemon, `<here>/<arch>/<version>/…`.
    pub daemons: PathBuf,
    /// Where the `aside` command is looked for, in order.
    pub cli_dirs: Vec<PathBuf>,
    /// This core's delivery receipts; `None` until `plugins_with` sets it.
    pub journal: Option<PathBuf>,
    /// [`SUPPORTED`], except in tests.
    pub supported: bool,
    /// How long `aside session queue` may take.
    pub timeout: Duration,
}

impl AsideConfig {
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> AsideConfig {
        // The core runs under launchd, without the person's `PATH`.
        let mut cli_dirs = vec![
            home.join(".local/bin"),
            "/opt/homebrew/bin".into(),
            "/usr/local/bin".into(),
        ];
        if let Some(path) = env("PATH") {
            cli_dirs.extend(std::env::split_paths(&path).filter(|dir| dir.is_absolute()));
        }
        AsideConfig {
            state: home.join(".aside"),
            daemons: home.join("Library/Application Support/Aside/AsideDaemon"),
            cli_dirs,
            journal: None,
            supported: SUPPORTED,
            timeout: Duration::from_secs(30),
        }
    }

    fn cli(&self) -> Option<Cli> {
        use crate::relay::existing_session::platform::PermissionsExt;
        self.cli_dirs
            .iter()
            .map(|dir| dir.join("aside"))
            .find(|path| {
                std::fs::metadata(path)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
            .map(|program| Cli::new(program, Vec::new()))
    }

    /// Each account's number and database. `Err` when the accounts, or
    /// whether one has a database, cannot be read.
    fn accounts(&self) -> std::io::Result<Vec<(u32, PathBuf)>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(self.state.join("u"))? {
            let entry = entry?;
            let Some(number) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            let state = entry.path().join("state.db");
            if state.try_exists()? {
                found.push((number, state));
            }
        }
        found.sort_unstable();
        Ok(found)
    }
}

/// An id safe to look up and to pass as an argument: Aside's are 16
/// characters of `[A-Za-z0-9_-]`. One starting with `-` would read as an
/// option.
pub fn is_session_id(id: &str) -> bool {
    (4..=64).contains(&id.len())
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Whether `pid` runs a program named as Aside's daemon is. Enough to end a
/// walk up a caller's ancestry, never to trust one: see [`trusted_daemon`].
pub fn is_daemon(table: &dyn ProcessTable, pid: i32) -> bool {
    table
        .executable(pid)
        .is_some_and(|path| path.file_name().is_some_and(|name| name == "aside-daemon"))
}

/// Whether `pid` is this user's Aside daemon by the kernel's account of it:
/// its owner, its executable's place, and its developer's signature. Its
/// argv says "Aside Daemon", which any process can.
fn trusted_daemon(config: &AsideConfig, table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
    config.supported
        && is_daemon(table, pid)
        && !table.zombie(pid)
        && table.process(pid).is_some_and(|process| process.uid == uid)
        && table.executable(pid).is_some_and(|path| {
            path.starts_with(&config.daemons) && table.is_trusted_aside_daemon(pid, &path)
        })
}

fn running(config: &AsideConfig, table: &dyn ProcessTable, uid: u32) -> bool {
    config.supported
        && table
            .all_pids()
            .into_iter()
            .any(|pid| trusted_daemon(config, table, uid, pid))
}

/// One chat's row, as far as Agent Relay needs it.
struct Chat {
    id: String,
    title: String,
    updated_at: i64,
    archived: bool,
    /// The browser profile the chat acts in, when its record names one that
    /// is safe to pass on.
    profile: Option<String>,
    /// The person's own: started by them in the browser, a root chat, not
    /// incognito, not a throwaway.
    personal: bool,
}

const COLUMNS: &str = "id, title, updated_at, archived_at IS NOT NULL, trigger, \
     parent_id IS NULL AND incognito = 0 AND ephemeral = 0, browser_binding";

fn chat(row: &rusqlite::Row<'_>) -> rusqlite::Result<Chat> {
    let trigger: Option<String> = row.get(4)?;
    let root: bool = row.get(5)?;
    let binding: Option<String> = row.get(6)?;
    Ok(Chat {
        id: row.get(0)?,
        title: row.get(1)?,
        updated_at: row.get(2)?,
        archived: row.get(3)?,
        profile: binding
            .and_then(|binding| serde_json::from_str::<Value>(&binding).ok())
            .and_then(|binding| Some(binding["profileId"].as_str()?.to_string()))
            .filter(|profile| is_session_id(profile)),
        personal: root && trigger.as_deref().is_some_and(started_by_person),
    })
}

/// Whether a chat's `trigger` is the person at one of the browser's own chat
/// surfaces. A chat a routine, a channel, the CLI or another program started
/// is not; nor is a source Aside adds later, until it is known.
fn started_by_person(trigger: &str) -> bool {
    serde_json::from_str::<Value>(trigger).is_ok_and(|trigger| {
        trigger["type"] == "user"
            && matches!(
                trigger["source"].as_str(),
                Some("new-tab" | "sidepanel" | "mini-popup" | "tasks-page")
            )
    })
}

fn open(state: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        state,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_millis(200))?;
    Ok(connection)
}

/// The account holding the chat `id`, its open database and its row. `Err`
/// when an account cannot be read, so "no such chat" is never said of one
/// that could not be looked for.
fn find(config: &AsideConfig, id: &str) -> rusqlite::Result<Option<(u32, Connection, Chat)>> {
    let accounts = config
        .accounts()
        .map_err(|_| rusqlite::Error::InvalidPath(config.state.clone()))?;
    let mut unread = None;
    for (account, state) in accounts {
        let read = open(&state).and_then(|connection| {
            let found = connection
                .query_row(
                    &format!("SELECT {COLUMNS} FROM sessions WHERE id = ?1"),
                    [id],
                    chat,
                )
                .optional()?;
            Ok(found.map(|chat| (account, connection, chat)))
        });
        match read {
            Ok(Some(found)) => return Ok(Some(found)),
            Ok(None) => {}
            Err(error) => unread = Some(error),
        }
    }
    unread.map_or(Ok(None), Err)
}

fn listed(chat: Chat) -> DiscoveredSession {
    let title = chat.title.trim();
    DiscoveredSession {
        title: match title {
            "" | "New Session" => "Aside chat".into(),
            title => title.into(),
        },
        target: Target::new(SessionKind::Aside, chat.id),
        // Aside keeps a private working folder per chat, not a project.
        directory: None,
        updated_at_ms: Some(chat.updated_at.saturating_mul(1000)),
        holder: None,
        host: None,
        live: true,
    }
}

/// The person's chats, while this user's daemon runs: that is what makes one
/// live. `None` when Aside runs and its state cannot be read.
pub fn discover(
    config: &AsideConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Option<Vec<DiscoveredSession>> {
    if !running(config, table, uid) {
        return Some(Vec::new());
    }
    let mut found = Vec::new();
    for (_, state) in config.accounts().ok()? {
        let connection = open(&state).ok()?;
        let mut statement = connection
            .prepare(&format!(
                "SELECT {COLUMNS} FROM sessions WHERE archived_at IS NULL AND parent_id IS NULL \
                 AND incognito = 0 AND ephemeral = 0 ORDER BY updated_at DESC"
            ))
            .ok()?;
        // Counted after the filter, so background chats never crowd out the
        // person's own.
        let chats = statement
            .query_map([], chat)
            .ok()?
            .filter(|row| match row {
                Ok(chat) => chat.personal && is_session_id(&chat.id),
                Err(_) => true,
            })
            .take(MAX_LISTED)
            .collect::<rusqlite::Result<Vec<_>>>()
            .ok()?;
        found.extend(chats.into_iter().map(listed));
    }
    Some(found)
}

/// The person's live chat `id`.
pub fn session(
    config: &AsideConfig,
    table: &dyn ProcessTable,
    uid: u32,
    id: &str,
) -> Option<DiscoveredSession> {
    if !is_session_id(id) || !running(config, table, uid) {
        return None;
    }
    let (_, _, chat) = find(config, id).ok()??;
    (chat.personal && !chat.archived).then(|| listed(chat))
}

/// Whether the chat `id`, already on the relay, is still there: Aside runs,
/// and its record does not say the chat is gone, archived or not the
/// person's. One that cannot be read now is not gone; its messages wait.
pub fn present(config: &AsideConfig, table: &dyn ProcessTable, uid: u32, id: &str) -> bool {
    is_session_id(id)
        && running(config, table, uid)
        && find(config, id).map_or(true, |found| {
            found.is_some_and(|(_, _, chat)| chat.personal && !chat.archived)
        })
}

/// The ones of `ids` the person archived in Aside.
pub fn archived_ids(config: &AsideConfig, ids: &[&str]) -> HashSet<String> {
    ids.iter()
        .filter(|id| {
            find(config, id).is_ok_and(|found| found.is_some_and(|(_, _, chat)| chat.archived))
        })
        .map(|id| id.to_string())
        .collect()
}

/// Where a message Aside took is now.
#[derive(Debug, PartialEq, Eq)]
enum Place {
    /// In the turn that carries it.
    Turn,
    /// In the chat's queue, behind the running turn.
    Queue,
    Nowhere,
}

/// Looks for `reference` in the chat's queue, and in its turns from `since`
/// (Unix seconds) on.
fn place(
    connection: &Connection,
    id: &str,
    reference: &str,
    since: i64,
) -> rusqlite::Result<Place> {
    let needle = format!("%ref {reference}]%");
    // The queue first, then turns: a message moves only that way, so one
    // that moves between the two reads is still seen.
    let queued: bool = connection.query_row(
        "SELECT queued_messages LIKE ?2 OR steering_messages LIKE ?2 FROM sessions WHERE id = ?1",
        [id, &needle],
        |row| row.get(0),
    )?;
    let in_turn: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM session_turns WHERE session_id = ?1 AND started_at >= ?3 \
         AND (user_message LIKE ?2 OR steering_messages LIKE ?2 OR trailing_messages LIKE ?2))",
        rusqlite::params![id, needle, since],
        |row| row.get(0),
    )?;
    Ok(match (in_turn, queued) {
        (true, _) => Place::Turn,
        (false, true) => Place::Queue,
        (false, false) => Place::Nowhere,
    })
}

/// Hands `text` to the chat `id` as its next turn, once.
pub fn send(
    config: &AsideConfig,
    table: &dyn ProcessTable,
    uid: u32,
    id: &str,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    use InjectOutcome::{InDoubt, Refused, Retry, Waiting};
    if !config.supported {
        return Refused(UNSUPPORTED.into());
    }
    if !is_session_id(id) {
        return Refused("This is not an Aside chat id.".into());
    }
    let Some(journal) = &config.journal else {
        return Waiting("Agent Relay has not set up its Aside delivery record yet.".into());
    };
    let receipt = journal::Receipt::new(journal, id, message_id);
    match receipt.read() {
        // Handed over before, or possibly: only ever looked for.
        Ok(Some(entry)) => return observe(config, id, text, &receipt, entry),
        Ok(None) => {}
        Err(_) => {
            return InDoubt(
                "Agent Relay's record of this message cannot be read, so it is not sent again."
                    .into(),
            )
        }
    }
    if text.len() > MAX_TEXT {
        return Refused("This message is too long for an Aside chat.".into());
    }
    if text.contains('\0') {
        return Refused("This message has a character Aside cannot take.".into());
    }
    if !running(config, table, uid) {
        return Waiting("Waiting for Aside to be opened.".into());
    }
    let Some(cli) = config.cli() else {
        return Waiting(
            "Waiting for Aside's command-line tool, which was not found on this computer.".into(),
        );
    };
    let account = match find(config, id) {
        Err(_) => return Waiting("Aside's chats cannot be read right now.".into()),
        Ok(None) => return Refused("This Aside chat no longer exists.".into()),
        Ok(Some((_, _, chat))) if chat.archived => {
            return Refused("This Aside chat is archived.".into())
        }
        Ok(Some((_, _, chat))) if !chat.personal => {
            return Refused(
                "Agent Relay sends only to chats a person started in Aside, not to incognito, \
                 temporary or background ones."
                    .into(),
            )
        }
        // The chat's own profile: a bare account means its first one.
        Ok(Some((account, _, chat))) => match chat.profile {
            Some(profile) => format!("u{account}:{profile}"),
            None => format!("u{account}"),
        },
    };
    let entry = match receipt.begin() {
        Ok(Some(entry)) => entry,
        // Another delivery of this message began meanwhile.
        Ok(None) => return Waiting("This message is already being handed to Aside.".into()),
        Err(_) => return Retry("Agent Relay could not record this delivery.".into()),
    };
    let command = cli.command(&[
        "session",
        "queue",
        "--host",
        "local",
        "--account",
        &account,
        "--json",
        "--",
        id,
        text,
    ]);
    let certainly_not = match run(command, config.timeout) {
        Ok(ran) if ran.success => {
            let entry = receipt.accepted(entry);
            return observe(config, id, text, &receipt, entry);
        }
        // Never started.
        Err(RunError::Missing) => Some(Retry("Aside's command-line tool did not start.".into())),
        Ok(ran) => refused_before_sending(&ran.stderr),
        Err(RunError::TimedOut) => None,
    };
    if let Some(outcome) = certainly_not {
        // The receipt must be gone before the message may be sent again.
        return match receipt.clear() {
            Ok(()) => outcome,
            Err(_) => InDoubt("Agent Relay could not settle its record of this message.".into()),
        };
    }
    observe(config, id, text, &receipt, entry)
}

/// The outcome of a failed `session queue` whose own words say it stopped
/// before reaching a chat; `None` for anything else, which may have sent.
fn refused_before_sending(stderr: &str) -> Option<InjectOutcome> {
    let said = |words: &str| stderr.lines().any(|line| line.trim().starts_with(words));
    if said("Aside isn't running") || said("Error: Aside isn't running") {
        Some(InjectOutcome::Waiting(
            "Waiting for Aside to be opened.".into(),
        ))
    } else if said("Error: Session not found") || said("Error: Account not found") {
        Some(InjectOutcome::Waiting(
            "Aside does not have this chat open to its command-line tool right now.".into(),
        ))
    } else if said("Error: Unknown command") || said("Error: Unknown option") {
        Some(InjectOutcome::Refused(
            "This version of Aside cannot take messages from Agent Relay. Update Aside.".into(),
        ))
    } else {
        None
    }
}

/// Settles a message with a receipt, by looking and never by sending.
fn observe(
    config: &AsideConfig,
    id: &str,
    text: &str,
    receipt: &journal::Receipt,
    entry: journal::Entry,
) -> InjectOutcome {
    use journal::State;
    if entry.state == State::Delivered {
        return InjectOutcome::Delivered;
    }
    let accepted = entry.state == State::Accepted;
    let doubt = || {
        InjectOutcome::InDoubt(
            "Aside may or may not have taken this message, so Agent Relay will not send it again."
                .into(),
        )
    };
    let Some(reference) = MessageRef::in_text(text) else {
        // Nothing to look for: Aside's own word is all there is.
        return if accepted {
            receipt.delivered(entry);
            InjectOutcome::Delivered
        } else {
            doubt()
        };
    };
    // Aside keeps whole seconds, on this same clock.
    let place = find(config, id).and_then(|found| {
        found.map_or(Ok(Place::Nowhere), |(_, connection, _)| {
            place(&connection, id, &reference, entry.at - 5)
        })
    });
    match place {
        Ok(Place::Turn) => {
            receipt.delivered(entry);
            InjectOutcome::Delivered
        }
        Ok(Place::Queue) => {
            receipt.accepted(entry);
            InjectOutcome::WaitingForTurn(
                "Queued in Aside until the chat's current turn ends.".into(),
            )
        }
        Err(_) if accepted => InjectOutcome::Accepted(
            "Aside took the message; its chats cannot be read right now.".into(),
        ),
        Ok(Place::Nowhere) if accepted && entry.age() < SETTLE => {
            InjectOutcome::Accepted("Aside took the message and has not started it yet.".into())
        }
        // Taken out of the queue by hand, or never seen at all.
        Ok(Place::Nowhere) | Err(_) => doubt(),
    }
}

/// The chat's answer to the message `reference`: the final text of the one
/// turn that message started, once that turn finished by itself. `None` for
/// a turn that carries anything else the person or another agent said, was
/// stopped, or is recorded in a way this does not know.
pub fn final_answer(config: &AsideConfig, id: &str, reference: &str) -> Option<String> {
    if !is_session_id(id) || reference.is_empty() {
        return None;
    }
    let (_, connection, chat) = find(config, id).ok()??;
    if !chat.personal {
        return None;
    }
    let mut statement = connection
        .prepare(
            "SELECT user_message, final_assistant_message, steering_messages, trailing_messages, \
             finished_at IS NOT NULL AND aborted_at IS NULL FROM session_turns \
             WHERE session_id = ?1 AND user_message LIKE ?2 LIMIT 2",
        )
        .ok()?;
    type Turn = (String, Option<String>, String, String, bool);
    let turns = statement
        .query_map([id, &format!("%ref {reference}]%")], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .ok()?
        .collect::<rusqlite::Result<Vec<Turn>>>()
        .ok()?;
    let [(user, Some(assistant), steering, trailing, true)] = turns.as_slice() else {
        return None;
    };
    let array = |text: &str| serde_json::from_str::<Vec<Value>>(text).ok();
    if !array(steering)?.is_empty() || !array(trailing)?.is_empty() {
        return None;
    }
    let mut said = Vec::new();
    for message in array(user)? {
        match message["role"].as_str()? {
            "user" => said.push(text_of(&message["content"])?),
            "system-message" => {}
            _ => return None,
        }
    }
    let [said] = said.as_slice() else {
        return None;
    };
    if MessageRef::in_text(said).as_deref() != Some(reference) {
        return None;
    }
    let assistant = array(assistant)?;
    let last = assistant.last()?;
    if last["role"] != "assistant" || last["stopReason"] != "stop" {
        return None;
    }
    crate::relay::delivery::final_answer::capped(&text_of(&last["content"])?)
}

/// A message's text: a string, or text blocks and nothing else (thinking is
/// left out).
fn text_of(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let mut texts = Vec::new();
    for block in content.as_array()? {
        match block["type"].as_str()? {
            "text" => texts.push(block["text"].as_str()?),
            "thinking" => {}
            _ => return None,
        }
    }
    Some(texts.join("\n"))
}
