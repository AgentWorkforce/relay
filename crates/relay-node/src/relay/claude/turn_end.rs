//! Whether a Claude Code session has a question for its person open from a
//! turn that ended, read from its transcript.
//!
//! The Claude app's sessions say so themselves: they end a turn with a
//! `wrap_up` call whose `ask` is the question on the app's next-step box,
//! and with no `ask` when nothing waits on the person. Without that call the
//! turn's final message decides (`question::ended`).
//!
//! A question stays open until the person writes in the session again, or a
//! later turn ends with a `wrap_up` that asks nothing. A turn another
//! agent's message, a finished background task or the app itself started
//! does not answer it. The final message of a turn another agent started
//! speaks to that agent, so only a `wrap_up` makes its question the
//! person's. A prompt nothing marks as an agent's or a machine's counts as
//! the person's, so a question may close early rather than stay open.
//!
//! Only a yes or no leaves this file, never a transcript's text.

use crate::relay::delivery::policy::{relayed_input, AUTOMATED_NOTICE_PREFIX, CONNECT_PREFIX};
use crate::relay::question::ends_with_question;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The Claude app's tool for the box at the end of a turn.
const WRAP_UP: &str = "mcp__ccd_turn__wrap_up";

/// What the app or Claude Code writes as a user entry of its own. Newer
/// versions also name its `origin`.
const MACHINE_TAGS: [&str; 5] = [
    "<task-notification",
    "<task_event",
    "<ci-monitor-event",
    "<side-sessions-event",
    AUTOMATED_NOTICE_PREFIX,
];

/// How another agent's message starts, besides what `relayed_input` knows.
const AGENT_PREFIXES: [&str; 3] = [
    "<cross-session-message",
    "Another Claude session sent a message:",
    CONNECT_PREFIX,
];

/// How much of a transcript is read the first time. A question older than
/// this is not reported.
const FIRST_READ: u64 = 32 * 1024 * 1024;

/// How many transcripts' states are kept.
const CACHED: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TurnEnd {
    /// A question is open.
    asked: bool,
    /// One was open as the current turn started.
    before: bool,
    /// Another agent's message started the current turn.
    for_agent: bool,
    /// The current turn's `wrap_up`: its call id, and whether it asks.
    wrap_up: Option<(String, bool)>,
    /// The message being written, and its text so far.
    message: Option<String>,
    text: String,
}

impl TurnEnd {
    fn consume(&mut self, line: &[u8]) {
        let has = |needle: &[u8]| line.windows(needle.len()).any(|w| w == needle);
        if !has(b"\"user\"") && !has(b"\"assistant\"") {
            return;
        }
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        // A subagent's messages are its parent's to answer.
        if entry["isSidechain"] == true {
            return;
        }
        match entry["type"].as_str() {
            Some("user") => self.user(&entry),
            Some("assistant") => self.assistant(&entry["message"]),
            _ => {}
        }
    }

    fn user(&mut self, entry: &Value) {
        let content = &entry["message"]["content"];
        let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
        let mut results = blocks
            .iter()
            .filter(|block| block["type"] == "tool_result")
            .peekable();
        if results.peek().is_some() {
            // A refused call put no question on screen.
            if results.any(|result| {
                result["is_error"] == true
                    && self
                        .wrap_up
                        .as_ref()
                        .is_some_and(|(id, _)| result["tool_use_id"] == id.as_str())
            }) {
                self.wrap_up = None;
            }
            return;
        }
        let origin = entry["origin"]["kind"].as_str();
        let text = content
            .as_str()
            .or_else(|| blocks.iter().find_map(|block| block["text"].as_str()))
            .unwrap_or_default();
        // Notes Claude Code adds to a turn start none.
        if entry["isCompactSummary"] == true || (entry["isMeta"] == true && origin.is_none()) {
            // Agent Relay's Stop hook hands a message over this way: what
            // follows answers that, not the question the turn had ended on.
            if text.lines().any(relayed_input) {
                self.before = self.asked;
                self.for_agent = true;
            }
            return;
        }
        let sender = sender(origin, text);
        let asked = self.asked && sender != Sender::Person;
        *self = Self {
            asked,
            before: asked,
            for_agent: sender == Sender::Agent,
            ..Self::default()
        };
    }

    fn assistant(&mut self, message: &Value) {
        let id = message["id"].as_str();
        if self.message.as_deref() != id {
            self.message = id.map(str::to_string);
            self.text.clear();
        }
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    self.text
                        .push_str(block["text"].as_str().unwrap_or_default());
                    self.text.push('\n');
                }
                Some("tool_use") if block["name"] == WRAP_UP => {
                    let asks = block["input"]["ask"]
                        .as_str()
                        .is_some_and(|ask| !ask.trim().is_empty());
                    let id = block["id"].as_str().unwrap_or_default().to_string();
                    self.wrap_up = Some((id, asks));
                }
                _ => {}
            }
        }
        if matches!(
            message["stop_reason"].as_str(),
            Some("end_turn" | "stop_sequence")
        ) {
            self.asked = match &self.wrap_up {
                Some((_, asks)) => *asks,
                None => self.before || (!self.for_agent && ends_with_question(&self.text)),
            };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sender {
    Person,
    Agent,
    /// A background task, the app or a service.
    Machine,
}

/// Who wrote this prompt. One whose origin is not recorded and that nothing
/// marks as another's counts as the person's: a question dropped early is
/// better than one that sticks.
fn sender(origin: Option<&str>, text: &str) -> Sender {
    let mut text = text.trim_start();
    while let Some((_, rest)) = text
        .strip_prefix("<system-reminder>")
        .and_then(|rest| rest.split_once("</system-reminder>"))
    {
        text = rest.trim_start();
    }
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| text.starts_with(prefix));
    if relayed_input(text) || starts(&AGENT_PREFIXES) {
        return Sender::Agent;
    }
    match origin {
        Some("peer") => Sender::Agent,
        Some("human") | None if !starts(&MACHINE_TAGS) => Sender::Person,
        _ => Sender::Machine,
    }
}

struct Cached {
    offset: u64,
    /// The file this state is of: another under the same name starts over.
    created: Option<std::time::SystemTime>,
    used: std::time::Instant,
    state: TurnEnd,
}

static TURN_ENDS: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, Cached>>> =
    std::sync::LazyLock::new(Default::default);

fn turn_ends() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Cached>> {
    TURN_ENDS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the session whose transcript is at `path` has a question open.
/// `false` also when that cannot be told. Claude Code only appends to a
/// transcript, so what was read before is not read again.
pub(crate) fn has_open_question(path: &Path) -> bool {
    read(path, FIRST_READ).unwrap_or(false)
}

fn read(path: &Path, first: u64) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    let (length, created) = (metadata.len(), metadata.created().ok());
    // Taken out, so a long first read keeps no other session waiting.
    let cached = turn_ends().remove(path);
    let mut entry = cached
        .filter(|entry| entry.created == created && entry.offset <= length)
        .unwrap_or_else(|| Cached {
            // Mid-line in a longer file: that piece does not parse.
            offset: length.saturating_sub(first),
            created,
            used: std::time::Instant::now(),
            state: TurnEnd::default(),
        });
    file.seek(SeekFrom::Start(entry.offset))?;
    let mut added = Vec::new();
    file.read_to_end(&mut added)?;
    // A line still being written is read again once it is whole.
    let complete = added
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    for line in added[..complete].split(|byte| *byte == b'\n') {
        entry.state.consume(line);
    }
    entry.offset += complete as u64;
    entry.used = std::time::Instant::now();
    let asked = entry.state.asked;
    let mut cache = turn_ends();
    if cache.len() >= CACHED {
        let oldest = cache.iter().min_by_key(|(_, entry)| entry.used);
        if let Some(oldest) = oldest.map(|(path, _)| path.clone()) {
            cache.remove(&oldest);
        }
    }
    cache.insert(path.to_path_buf(), entry);
    Ok(asked)
}

#[cfg(test)]
mod tests;
