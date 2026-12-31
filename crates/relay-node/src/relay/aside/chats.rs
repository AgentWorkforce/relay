//! Looking chats up by id. What is asked of every chat on the relay in one
//! pass looks for the daemon once and opens each account's database once,
//! however many chats there are.

use super::*;
use std::collections::HashMap;

#[cfg(test)]
thread_local! {
    /// How many databases this thread opened.
    pub(super) static OPENED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn open(state: &Path) -> rusqlite::Result<Connection> {
    #[cfg(test)]
    OPENED.with(|opened| opened.set(opened.get() + 1));
    let connection = Connection::open_with_flags(
        state,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_millis(200))?;
    Ok(connection)
}

/// Every account's open database; `None` for one that cannot be opened.
struct Chats {
    accounts: Vec<(u32, Option<Connection>)>,
}

fn unreadable() -> rusqlite::Error {
    rusqlite::Error::InvalidPath(PathBuf::new())
}

impl Chats {
    fn open(config: &AsideConfig) -> rusqlite::Result<Chats> {
        let accounts = config.accounts().map_err(|_| unreadable())?;
        Ok(Chats {
            accounts: accounts
                .into_iter()
                .map(|(account, state)| (account, open(&state).ok()))
                .collect(),
        })
    }

    /// The chat `id` and where in `accounts` it is. `Err` when an account
    /// cannot be read, so "no such chat" is never said of one that could not
    /// be looked for.
    fn position(&self, id: &str) -> rusqlite::Result<Option<(usize, Chat)>> {
        let mut unread = None;
        for (index, (_, connection)) in self.accounts.iter().enumerate() {
            let read = connection
                .as_ref()
                .ok_or_else(unreadable)
                .and_then(|connection| {
                    connection
                        .query_row(
                            &format!("SELECT {COLUMNS} FROM sessions WHERE id = ?1"),
                            [id],
                            chat,
                        )
                        .optional()
                });
            match read {
                Ok(Some(chat)) => return Ok(Some((index, chat))),
                Ok(None) => {}
                Err(error) => unread = Some(error),
            }
        }
        unread.map_or(Ok(None), Err)
    }

    /// Whether a turn is open in the chat `id`; `None` when that cannot be
    /// read or a person cannot put the chat on the relay. A chat that has had
    /// no turn is idle.
    fn in_turn(&self, id: &str) -> Option<bool> {
        let (index, chat) = self.position(id).ok()??;
        if !chat.on_offer() {
            return None;
        }
        let connection = self.accounts[index].1.as_ref()?;
        Some(turn_open(connection, id).ok()?.unwrap_or(false))
    }
}

/// The account holding the chat `id`, its open database and its row. `Err` as
/// for [`Chats::position`].
pub(super) fn find(
    config: &AsideConfig,
    id: &str,
) -> rusqlite::Result<Option<(u32, Connection, Chat)>> {
    let mut chats = Chats::open(config)?;
    let Some((index, chat)) = chats.position(id)? else {
        return Ok(None);
    };
    let (account, connection) = chats.accounts.swap_remove(index);
    Ok(connection.map(|connection| (account, connection, chat)))
}

/// The ones of `ids`, chats already on the relay, that are still there: Aside
/// runs, or a message may open it, and its record does not say the chat is
/// gone, archived or not the person's. One that cannot be read now is not
/// gone; its messages wait. An absent chat's messages stay on the relay
/// unread, so one that could open Aside must count as present for that to
/// happen.
pub fn present<'a>(
    config: &AsideConfig,
    table: &dyn ProcessTable,
    uid: u32,
    ids: &[&'a str],
) -> HashSet<&'a str> {
    if ids.is_empty() || config.platform.unsupported().is_some() {
        return HashSet::new();
    }
    let running = running(config, table, uid);
    let reachable: Vec<&str> = ids
        .iter()
        .copied()
        .filter(|id| is_session_id(id) && (running || config.opener.may_open(id)))
        .collect();
    if reachable.is_empty() {
        return HashSet::new();
    }
    let Ok(chats) = Chats::open(config) else {
        return reachable.into_iter().collect();
    };
    reachable
        .into_iter()
        .filter(|id| {
            chats
                .position(id)
                .map_or(true, |found| found.is_some_and(|(_, chat)| chat.on_offer()))
        })
        .collect()
}

/// Whether the chat's newest turn is still open: `None` for a chat that has
/// had no turn. The status alone could be left over from a turn that ended
/// badly.
pub(super) fn turn_open(connection: &Connection, id: &str) -> rusqlite::Result<Option<bool>> {
    connection
        .query_row(
            "SELECT s.status = 'running' AND t.finished_at IS NULL AND t.aborted_at IS NULL \
             FROM session_turns t JOIN sessions s ON s.id = t.session_id \
             WHERE t.session_id = ?1 ORDER BY t.id DESC LIMIT 1",
            [id],
            |row| row.get(0),
        )
        .optional()
}

/// Whether a turn is running now in each of the chats `ids`, for their work
/// status. A chat is left out, not idle, while Aside is closed, its state
/// cannot be read, or the chat is not one a person can put on the relay.
pub fn in_turn<'a>(
    config: &AsideConfig,
    table: &dyn ProcessTable,
    uid: u32,
    ids: &[&'a str],
) -> HashMap<&'a str, bool> {
    if ids.is_empty() || !running(config, table, uid) {
        return HashMap::new();
    }
    let Ok(chats) = Chats::open(config) else {
        return HashMap::new();
    };
    let found: HashMap<&str, bool> = ids
        .iter()
        .copied()
        .filter(|id| is_session_id(id))
        .filter_map(|id| Some((id, chats.in_turn(id)?)))
        .collect();
    // A daemon that went away during the reads leaves stale rows behind.
    if !found.is_empty() && !running(config, table, uid) {
        return HashMap::new();
    }
    found
}

/// The ones of `ids` that the person archived in Aside.
pub fn archived<'a>(config: &AsideConfig, ids: &[&'a str]) -> HashSet<&'a str> {
    if ids.is_empty() {
        return HashSet::new();
    }
    let Ok(chats) = Chats::open(config) else {
        return HashSet::new();
    };
    ids.iter()
        .copied()
        .filter(|id| {
            chats
                .position(id)
                .is_ok_and(|found| found.is_some_and(|(_, chat)| chat.archived))
        })
        .collect()
}

/// Whether the chat `id` has been shown the message or thread `parent`: one
/// of its turns carries it. A message still in Aside's queue has not been,
/// nor is one that cannot be looked for.
pub fn was_shown(config: &AsideConfig, id: &str, parent: &str) -> bool {
    if !is_session_id(id) || parent.is_empty() {
        return false;
    }
    // A direct message is told by its reference; a channel thread by its id,
    // which the text of a post names.
    let reference = format!("ref {}]", MessageRef::of(parent));
    let shown = |connection: &Connection| {
        connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM session_turns, \
               (SELECT ?2 AS needle UNION ALL SELECT ?3) WHERE session_id = ?1 \
               AND (instr(user_message, needle) OR instr(steering_messages, needle) \
                 OR instr(trailing_messages, needle)))",
            [id, &reference, parent],
            |row| row.get(0),
        )
    };
    find(config, id)
        .is_ok_and(|found| found.is_some_and(|(_, connection, _)| shown(&connection) == Ok(true)))
}
