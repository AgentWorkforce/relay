//! When Antigravity's own record says a chat's command started.
//!
//! Each chat's database holds its steps with the moments their state changed.
//! Two of them bound when a `run_command` started its process: it had not
//! before the step was running, and it had by the time the command moved to
//! the background. The time between the two is not short enough to ignore, as
//! a running step can still wait for its turn.
//!
//! A chat that goes back to an earlier step runs new commands under the same
//! step numbers. A record is a command's own only if it ran after its response
//! began and before the next one did.
//!
//! The format is not published. Anything unexpected in it leaves the command
//! one that can have started the process, as without a record.
use super::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::time::{Duration, Instant};

/// The state of a step that runs, in its state changes.
const RUNNING: u64 = 2;
/// The largest record read. It repeats the command, so it can be long.
const MAX_RECORD_BYTES: i64 = 1024 * 1024;
/// How long one chat's records may take to read.
const MAX_READ_TIME: Duration = Duration::from_millis(250);

/// Drops those of `commands` that the record of `sid` shows cannot have
/// started a process at `started`, when the two may differ by `slack`.
pub(super) fn keep_startable(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    commands: &mut Vec<Command>,
    started: i64,
    slack: i64,
) {
    if commands.is_empty() {
        return;
    }
    let path = config.conversations_of(host).join(format!("{sid}.db"));
    let Ok(mut record) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return;
    };
    let deadline = Instant::now() + MAX_READ_TIME;
    let late = move || Instant::now() >= deadline;
    // The file is one its chat can write, so a query on it may never end.
    if record.busy_timeout(MAX_READ_TIME).is_err()
        || record.progress_handler(1_000, Some(late)).is_err()
    {
        return;
    }
    if !is_plain_table(&record) {
        return;
    }
    commands.retain(|command| {
        let times = (!late()).then(|| launch_times(&record, command)).flatten();
        times.is_none_or(|(running, background)| {
            running - slack <= started
                && background.is_none_or(|background| started <= background + slack)
        })
    });
}

/// Whether `steps` holds what it returns. A view or a computed column could
/// run a function that takes longer than the deadline can stop.
fn is_plain_table(record: &Connection) -> bool {
    let plain = record.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'steps' AND type = 'table') \
         AND NOT EXISTS (SELECT 1 FROM pragma_table_xinfo('steps') WHERE hidden <> 0)",
        [],
        |row| row.get(0),
    );
    plain.unwrap_or(false)
}

/// When `command` first ran and when it moved to the background, if it did.
fn launch_times(record: &Connection, command: &Command) -> Option<(i64, Option<i64>)> {
    let (metadata, task) = read_step_blobs(record, command.step?)?;
    let metadata = Message::read(&metadata)?;
    if !matches_command_call(&metadata, &command.recorded) {
        return None;
    }
    let (running, last_running) = running_bounds(&metadata)?;
    if running < command.response? || command.next_response.is_some_and(|next| running >= next) {
        return None;
    }
    let background = background_time(task, last_running)?;
    Some((running, background))
}

fn read_step_blobs(record: &Connection, step: i64) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    record
        .query_row(
            "SELECT metadata, task_details FROM steps WHERE idx = ?1 \
             AND length(metadata) <= ?2 AND (task_details IS NULL OR length(task_details) <= ?2)",
            [step, MAX_RECORD_BYTES],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .ok()?
}

fn matches_command_call(metadata: &Message<'_>, recorded: &str) -> bool {
    let Some(call_bytes) = metadata.bytes(4) else {
        return false;
    };
    let Some(call) = Message::read(call_bytes) else {
        return false;
    };
    let Some(arg_bytes) = call.bytes(3) else {
        return false;
    };
    let Ok(arguments) = serde_json::from_slice::<Value>(arg_bytes) else {
        return false;
    };
    call.bytes(2) == Some(b"run_command") && arguments["CommandLine"].as_str() == Some(recorded)
}

fn running_bounds(metadata: &Message<'_>) -> Option<(i64, i64)> {
    let mut first = None;
    let mut last = None;
    for change in Message::read(metadata.bytes(26)?)?.all(1) {
        let change = Message::read(change)?;
        if change.number(1)? == RUNNING {
            let at = epoch_ms(change.bytes(2)?)?;
            first = Some(first.map_or(at, |existing: i64| existing.min(at)));
            last = last.max(Some(at));
        }
    }
    Some((first?, last?))
}

/// Returns `Some(None)` when absent/empty, `Some(Some(at))` when valid and not
/// before `last_running`, and `None` when malformed or stale.
fn background_time(task: Option<Vec<u8>>, last_running: i64) -> Option<Option<i64>> {
    let Some(task) = task.filter(|task| !task.is_empty()) else {
        return Some(None);
    };
    let Some(raw) = Message::read(&task)?.bytes(8) else {
        return Some(None);
    };
    // One from before the step last ran is not about that run.
    let at = epoch_ms(raw)?;
    (at >= last_running).then_some(Some(at))
}

/// A protobuf timestamp as milliseconds since the epoch.
fn epoch_ms(timestamp: &[u8]) -> Option<i64> {
    let timestamp = Message::read(timestamp)?;
    let seconds = i64::try_from(timestamp.number(1)?).ok()?;
    let nanos = timestamp.number(2).unwrap_or(0);
    let nanos = i64::try_from(nanos).ok().filter(|n| *n < 1_000_000_000)?;
    seconds.checked_mul(1_000)?.checked_add(nanos / 1_000_000)
}

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

/// The fields of one protobuf message, by number.
struct Message<'a>(Vec<(u64, Field<'a>)>);

impl<'a> Message<'a> {
    /// None unless all of `bytes` reads as fields.
    fn read(mut bytes: &'a [u8]) -> Option<Message<'a>> {
        let mut fields = Vec::new();
        while !bytes.is_empty() {
            let key = varint(&mut bytes)?;
            let value = match key & 7 {
                0 => Some(Field::Number(varint(&mut bytes)?)),
                1 => take(&mut bytes, 8).map(|_| None)?,
                2 => {
                    let length = usize::try_from(varint(&mut bytes)?).ok()?;
                    Some(Field::Bytes(take(&mut bytes, length)?))
                }
                5 => take(&mut bytes, 4).map(|_| None)?,
                _ => return None,
            };
            fields.extend(value.map(|value| (key >> 3, value)));
        }
        Some(Message(fields))
    }

    fn all(&self, number: u64) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.0.iter().filter_map(move |(field, value)| match value {
            Field::Bytes(bytes) if *field == number => Some(*bytes),
            _ => None,
        })
    }

    /// The one `number` field, which holds bytes. None when there are several.
    fn bytes(&self, number: u64) -> Option<&'a [u8]> {
        let mut found = self.all(number);
        found.next().filter(|_| found.next().is_none())
    }

    fn number(&self, number: u64) -> Option<u64> {
        self.0.iter().find_map(|(field, value)| match value {
            Field::Number(value) if *field == number => Some(*value),
            _ => None,
        })
    }
}

fn take<'a>(bytes: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (taken, rest) = bytes.split_at_checked(length)?;
    *bytes = rest;
    Some(taken)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = take(bytes, 1)?[0];
        // Only one bit is left for the tenth byte.
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}
