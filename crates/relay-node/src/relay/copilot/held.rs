//! A stop continuation Copilot holds until a later stop hook returns.
//!
//! The GitHub Copilot app (1.6.2) does not start the turn an `agentStop`
//! hook's `{"decision":"block"}` continues with when that hook returns. It
//! runs `agentStop` again first and records the continuation as a
//! `user.message` only once that later invocation returns. A later stop that
//! waits for the next Relay message would hold the handed-over message for its
//! whole wait budget, and its delivery would be reported in doubt meanwhile.
//!
//! So while a message this core handed to a chat's stop hook has no native
//! receipt, the chat's next waiting stop is released at once with no answer
//! (`{}`): Copilot surfaces the held turn, nothing is handed over twice, and the
//! delivery's acceptance window restarts from that release, within `LIMIT`.
//! Kept in memory only: after a restart, stops wait and the window is the
//! original `PROOF` window, as before.
use super::receipts::recorded;
use super::CopilotConfig;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// How long after a hook handoff, or after a stop released for it, Copilot
/// has to record the message before it is in doubt.
pub(super) const PROOF: Duration = Duration::from_secs(30);

/// The bound on a stop-route handoff that has no receipt: stops are released
/// for it, and its acceptance window extended by a release, only this long
/// after the handoff. It covers Copilot's gap before its next `agentStop`
/// (9 s observed), the hook's wait for its own journal anchor (at most 5 s),
/// its session-socket deadline (30 s) and then `PROOF` after the release,
/// with margin. Past it the delivery is in doubt and is never sent again, and
/// the chat's stops wait for new messages as usual.
pub(super) const LIMIT: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(super) struct Held(Mutex<HashMap<String, Chat>>);

#[derive(Default)]
struct Chat {
    /// Messages a stop hook handed over, with when, by the inbox clock.
    handed: Vec<(String, i64)>,
    /// When a stop was last released for one of them.
    released_ms: Option<i64>,
}

impl Held {
    fn chats(&self) -> std::sync::MutexGuard<'_, HashMap<String, Chat>> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

fn within(config: &CopilotConfig, at_ms: i64, limit: Duration) -> bool {
    config.inbox.since(at_ms) < limit
}

/// A stop hook of chat `sid` handed over the message claimed as `claim_id`
/// (`<sid>:<message id>`).
pub(super) fn handed(config: &CopilotConfig, sid: &str, claim_id: &str) {
    let Some((_, message_id)) = claim_id.split_once(':') else {
        return;
    };
    let now = config.inbox.now_ms();
    let mut chats = config.held.chats();
    chats.retain(|_, chat| {
        chat.handed.retain(|(_, at)| within(config, *at, LIMIT));
        !chat.handed.is_empty() || chat.released_ms.is_some_and(|at| within(config, at, LIMIT))
    });
    chats
        .entry(sid.to_lowercase())
        .or_default()
        .handed
        .push((message_id.to_owned(), now));
}

/// Whether chat `sid`'s waiting stop must return at once: a message its stop
/// hook handed over within `LIMIT` has no native receipt yet. Records the
/// release, which restarts that delivery's acceptance window.
pub(super) fn release_stop(config: &CopilotConfig, sid: &str) -> bool {
    let key = sid.to_lowercase();
    let pending: Vec<String> = {
        let mut chats = config.held.chats();
        let Some(chat) = chats.get_mut(&key) else {
            return false;
        };
        chat.handed.retain(|(_, at)| within(config, *at, LIMIT));
        chat.handed.iter().map(|(id, _)| id.clone()).collect()
    };
    if pending.is_empty() {
        return false;
    }
    // Read Copilot's journal outside the lock.
    let proved: Vec<&String> = pending
        .iter()
        .filter(|id| recorded(config, sid, id))
        .collect();
    let mut chats = config.held.chats();
    let Some(chat) = chats.get_mut(&key) else {
        return false;
    };
    chat.handed.retain(|(id, _)| !proved.contains(&id));
    if chat.handed.is_empty() {
        return false;
    }
    chat.released_ms = Some(config.inbox.now_ms());
    true
}

/// Whether message `message_id`, which the hook claimed at `at_ms` for chat
/// `sid`, may still be recorded: within `PROOF` of the claim, or, for a message
/// a stop hook handed over (still in `handed`), of a later stop released for the
/// chat, and never past `LIMIT` from the handoff. A message handed over by the
/// tool route is never in `handed`, so a release never extends its window.
pub(super) fn accepting(config: &CopilotConfig, sid: &str, message_id: &str, at_ms: i64) -> bool {
    if within(config, at_ms, PROOF) {
        return true;
    }
    within(config, at_ms, LIMIT)
        && config
            .held
            .chats()
            .get(&sid.to_lowercase())
            .filter(|chat| chat.handed.iter().any(|(id, _)| id == message_id))
            .and_then(|chat| chat.released_ms)
            .is_some_and(|released| released >= at_ms && within(config, released, PROOF))
}

#[cfg(test)]
mod tests;
