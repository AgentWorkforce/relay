//! In-memory question records, lifecycle state transitions, deduplication, and
//! hook-attempt tracking.

use super::opencode::closed_in_session;
use super::owner_inbox;
use super::text::{self, Answer, Question};
use crate::relay::store::{Registration, Target};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// How long a question waits for its answer.
pub const TTL: Duration = Duration::from_secs(30 * 60);
/// How long a closed question is remembered after it expires.
pub(in crate::relay::question) const KEEP: Duration = Duration::from_secs(60 * 60);
/// How often an expiry notice the session could not take yet is tried
/// again, and for how long.
pub(in crate::relay::question) const NOTICE_RETRY: Duration = Duration::from_secs(15);
pub(in crate::relay::question) const NOTICE_FOR: Duration = KEEP;
/// How often a caller waiting on another's send of the same question looks
/// again.
pub(in crate::relay::question) const IN_FLIGHT_POLL: Duration = Duration::from_millis(25);
/// The longest `POST /claude/question` takes to answer: shorter than the
/// PreToolUse hook's own timeout (`claude::session_hook::QUESTION_HOOK_TIMEOUT`,
/// 30 s), so the hook always hears the outcome before Claude gives up on it.
pub const ROUTE_LIMIT: Duration = Duration::from_secs(20);
/// The longest a spawned Codex's question is held for escalation before it
/// is forwarded as any other request: the same as `ROUTE_LIMIT`, well inside
/// the request's own five minutes (`drive::REQUEST_TTL`), so a slow
/// Relaycast never holds the session's other requests or lets one expire
/// unforwarded.
pub const CODEX_LIMIT: Duration = ROUTE_LIMIT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::relay::question) enum State {
    /// Kept before its message is sent, or after a send whose outcome is
    /// unknown: not answerable, and sent again under the same key when the
    /// same question is asked again.
    Unsent,
    Open,
    /// An answer is being delivered: neither another answer nor the expiry
    /// timer acts on it until the outcome is known.
    Delivering,
    Answered,
    Expired,
}

impl State {
    /// Sent and waiting for its answer, or having one delivered.
    pub(in crate::relay::question) fn pending(self) -> bool {
        matches!(self, State::Open | State::Delivering)
    }
}

/// Which harness asked, and how its answer goes back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Via {
    /// A question a hook refused before it was shown (Claude's
    /// `AskUserQuestion`, Codex's `request_user_input`): the answer is
    /// typed into the session as native input.
    Session,
    /// A spawned Codex's `item/tool/requestUserInput`: the answer is the
    /// request's result, by the drive's reference.
    Codex { request: String },
    /// A managed OpenCode session's question tool, read from its own server
    /// (`opencode_question_loop`): the question stays open in OpenCode's
    /// dialog too, and the first answer wins. The inbox's answer is the
    /// reply to OpenCode's question `request`.
    OpenCode { request: String },
}

#[derive(Clone, Debug)]
pub(in crate::relay::question) struct Record {
    pub(in crate::relay::question) target: Target,
    /// The asking agent's immutable id.
    pub(in crate::relay::question) agent_id: String,
    pub(in crate::relay::question) agent: String,
    pub(in crate::relay::question) inbox: String,
    pub(in crate::relay::question) inbox_id: String,
    pub(in crate::relay::question) base_key: String,
    pub(in crate::relay::question) input_hash: String,
    pub(in crate::relay::question) expires: Instant,
    pub(in crate::relay::question) state: State,
    pub(in crate::relay::question) questions: Vec<Question>,
    pub(in crate::relay::question) via: Via,
    /// Its message is being sent now: nobody else sends it meanwhile.
    pub(in crate::relay::question) sending: bool,
    /// The session was told it expired, or never needs to be.
    pub(in crate::relay::question) notified: bool,
    /// Closed because the session answered it itself (OpenCode's dialog).
    pub(in crate::relay::question) answered_in_session: bool,
    /// Confirmation of an actual blocking OpenCode dialog, independent of
    /// the longer-lived inbox question. Never used as answer authority.
    pub(in crate::relay::question) confirmed: Option<(Instant, i64)>,
    /// The owner-inbox items it was filed as, one per question, in order;
    /// empty when it went as a direct message.
    pub(in crate::relay::question) items: Vec<String>,
}

impl Record {
    /// The same question from the same agent: a session removed and added
    /// again is another agent, whose question is its own.
    fn same(&self, other: &Record) -> bool {
        self.base_key == other.base_key && self.agent_id == other.agent_id
    }
}

pub(in crate::relay::question) fn records() -> MutexGuard<'static, HashMap<String, Record>> {
    static RECORDS: OnceLock<Mutex<HashMap<String, Record>>> = OnceLock::new();
    let mut records = RECORDS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let now = Instant::now();
    records.retain(|_, record| now < record.expires + KEEP);
    records
}

#[derive(Default)]
pub(crate) struct PendingQuestion {
    pub blocking: bool,
}

/// Take a redacted snapshot before acquiring the presentation lock. A
/// forwarded hook can continue immediately. Only native waits block a turn.
pub(crate) fn pending_for_status(
    store: &crate::relay::store::Store,
) -> HashMap<Target, PendingQuestion> {
    let records = records();
    let now = Instant::now();
    let mut result = HashMap::<Target, PendingQuestion>::new();
    for record in records.values() {
        if record.state != State::Open || record.expires <= now || record.answered_in_session {
            continue;
        }
        let Some(registration) = store.registration_for(&record.target) else {
            continue;
        };
        if registration.archived_at.is_some()
            || registration.agent_id != record.agent_id
            || registration
                .spawn
                .as_ref()
                .is_some_and(|s| s.taken_over_at.is_some())
        {
            continue;
        }
        // Codex and Claude already check their native pending stores on
        // every read. A hook refusal alone never proves a blocked turn.
        let blocking = matches!(record.via, Via::OpenCode { .. })
            && record.confirmed.is_some_and(|(start, at)| {
                now.saturating_duration_since(start) < crate::relay::session_status::TTL
                    && crate::relay::session_status::fresh(at, crate::relay::state::now_ms())
            });
        result.entry(record.target.clone()).or_default().blocking |= blocking;
    }
    result
}

fn new_reference() -> Option<String> {
    let mut bytes = [0u8; 4];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(format!(
        "q{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

/// How long a Codex hook's attempt that did not send a question is
/// remembered, so the `requestUserInput` the tool raises next for a spawned
/// Codex is forwarded as it would be without escalation, not tried again.
const HOOK_TRIED_FOR: Duration = Duration::from_secs(120);

/// What is remembered of each thread's last question a hook could not send:
/// its questions' ids and texts, and when.
fn hook_tried() -> MutexGuard<'static, HashMap<String, (String, Instant)>> {
    static TRIED: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    let mut tried = TRIED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let now = Instant::now();
    tried.retain(|_, (_, at)| now < *at + HOOK_TRIED_FOR);
    tried
}

/// The same questions, as the hook's tool input and the app-server request
/// both give them.
fn signature(questions: &[Question]) -> String {
    questions
        .iter()
        .map(|question| format!("{}\u{1f}{}", question.id, question.text))
        .collect::<Vec<_>>()
        .join("\u{1e}")
}

/// Notes that the hook tried `questions` for `thread` and did not send them.
pub(in crate::relay::question) fn note_hook_attempt(thread: &str, questions: &[Question]) {
    hook_tried().insert(
        thread.to_ascii_lowercase(),
        (signature(questions), Instant::now()),
    );
}

/// Whether the hook already tried `questions` for `thread`: once only.
pub(in crate::relay::question) fn take_hook_attempt(thread: &str, questions: &[Question]) -> bool {
    let mut tried = hook_tried();
    let key = thread.to_ascii_lowercase();
    if tried
        .get(&key)
        .is_some_and(|(tried, _)| *tried == signature(questions))
    {
        tried.remove(&key);
        return true;
    }
    false
}

/// The first 16 hex digits of the sha256 of what was asked.
pub fn input_hash(input: &Value) -> String {
    let digest = Sha256::digest(serde_json::to_string(input).unwrap_or_default());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// What a session is told when its question was escalated.
pub fn reason(inbox: &str, reference: &str) -> String {
    if inbox == owner_inbox::INBOX {
        return format!(
            "Sent to {inbox} (\"Needs your input\") as question {reference}; keep working on what \
does not depend on it and act on the answer when it arrives in this session. It expires in {} \
min.",
            TTL.as_secs() / 60
        );
    }
    format!(
        "Sent to @{inbox} over Agent Relay as question {reference}; keep working on what does \
not depend on it and act on the reply when it arrives as a message. It expires in {} min.",
        TTL.as_secs() / 60
    )
}

/// An open question the same agent already asked from the same session
/// with the same input: its reference and inbox.
pub(in crate::relay::question) fn open_for(
    base_key: &str,
    agent_id: &str,
) -> Option<(String, String)> {
    let now = Instant::now();
    records()
        .iter()
        .find(|(_, record)| {
            record.base_key == base_key
                && record.agent_id == agent_id
                && record.state.pending()
                && now < record.expires
        })
        .map(|(reference, record)| (reference.clone(), record.inbox.clone()))
}

/// The idempotency key a record's message is sent under: one per record, so
/// a question asked again after its first record closed is not dropped by
/// Relaycast as the first one sent again, and a record sent again after an
/// unknown outcome is.
fn send_key(base_key: &str, reference: &str) -> String {
    format!("{base_key}-{reference}")
}

#[derive(Debug)]
pub(in crate::relay::question) enum Reserved {
    /// A record to send, new or kept unsent after an unknown outcome, and
    /// the idempotency key to send it under.
    Send { reference: String, key: String },
    /// The same question is already open under this reference.
    Open { reference: String, inbox: String },
    /// The same question is being sent by another caller now: look again
    /// once that send's outcome is known.
    InFlight,
}

/// Keeps `record`, unsent, under a new reference before it is sent, unless
/// the same question is open or being sent. The same question kept unsent
/// for the same inbox is sent again under its own reference and key. The
/// record handed back to send is marked `sending` until `opened`, `release`
/// or the caller's `Sending` guard is dropped.
pub(in crate::relay::question) fn reserve(record: Record) -> Option<Reserved> {
    let mut records = records();
    let now = Instant::now();
    // The same session's question from an agent it no longer is (removed
    // and added again) can never be answered: closed, with nothing to tell.
    for earlier in records.values_mut() {
        if earlier.base_key == record.base_key
            && earlier.agent_id != record.agent_id
            && earlier.state == State::Open
        {
            earlier.state = State::Expired;
            earlier.notified = true;
        }
    }
    if let Some((reference, open)) = records
        .iter()
        .find(|(_, open)| open.same(&record) && open.state.pending() && now < open.expires)
    {
        return Some(Reserved::Open {
            reference: reference.clone(),
            inbox: open.inbox.clone(),
        });
    }
    if let Some((reference, unsent)) = records.iter_mut().find(|(_, unsent)| {
        unsent.same(&record)
            && unsent.state == State::Unsent
            && unsent.inbox_id == record.inbox_id
            && now < unsent.expires
    }) {
        if unsent.sending {
            return Some(Reserved::InFlight);
        }
        unsent.sending = true;
        unsent.expires = record.expires;
        return Some(Reserved::Send {
            key: send_key(&unsent.base_key, reference),
            reference: reference.clone(),
        });
    }
    let reference = std::iter::repeat_with(new_reference)
        .take(8)
        .flatten()
        .find(|reference| !records.contains_key(reference))?;
    let key = send_key(&record.base_key, &reference);
    records.insert(
        reference.clone(),
        Record {
            state: State::Unsent,
            sending: true,
            notified: false,
            ..record
        },
    );
    Some(Reserved::Send { reference, key })
}

/// Drops `reference`, whose message was not sent, while it is still unsent.
pub(in crate::relay::question) fn release(reference: &str) {
    let mut records = records();
    if records
        .get(reference)
        .is_some_and(|record| record.state == State::Unsent)
    {
        records.remove(reference);
    }
}

/// Opens `reference` once its message was sent, only from unsent: it waits
/// a full `TTL` from now. A record already open, answered or expired is
/// left as it is.
pub(in crate::relay::question) fn opened(reference: &str) {
    if let Some(record) = records().get_mut(reference) {
        record.sending = false;
        if record.state == State::Unsent {
            record.state = State::Open;
            record.expires = Instant::now() + TTL;
        }
    }
}

/// Clears `Record::sending` when the send it guards ends however it ends,
/// including a caller dropped at its time limit.
pub(in crate::relay::question) struct Sending(pub(in crate::relay::question) String);

impl Drop for Sending {
    fn drop(&mut self) {
        if let Some(record) = records().get_mut(&self.0) {
            record.sending = false;
        }
    }
}

/// Whether a send that failed with `error` may still have reached
/// Relaycast: a timeout or a dropped connection after the request went out,
/// a server error, or an answer that could not be read. A refusal, a
/// connection never made, or a request never built did not.
pub(in crate::relay::question) fn outcome_unknown(error: &relaycast::RelayError) -> bool {
    use relaycast::RelayError;
    match error {
        RelayError::Api { status, .. } => *status >= 500 || *status == 408,
        RelayError::Http(error) => !error.is_connect() && !error.is_builder(),
        RelayError::Json(_) | RelayError::InvalidResponse(_) => true,
        _ => false,
    }
}

/// Whether `registration`'s session has a record of `reference`, in any
/// state: only then is a reply naming it taken as an answer.
pub(in crate::relay::question) fn known(reference: &str, registration: &Registration) -> bool {
    records().get(reference).is_some_and(|record| {
        record.target == registration.target && record.agent_id == registration.agent_id
    })
}

/// Whether Claude's `session` has `input` escalated and open: the reason
/// its tool call is refused with. A spawned Claude's `can_use_tool` for an
/// `AskUserQuestion` the hook already escalated finds it, so the question
/// is never forwarded twice.
pub fn escalated(session: &str, input: &Value) -> Option<String> {
    let hash = input_hash(input);
    let now = Instant::now();
    records()
        .iter()
        .find(|(_, record)| {
            record.via == Via::Session
                && record.target.id.eq_ignore_ascii_case(session)
                && record.input_hash == hash
                && record.state.pending()
                && now < record.expires
        })
        .map(|(reference, record)| reason(&record.inbox, reference))
}

/// A reply that may be acted on.
#[derive(Debug)]
pub(in crate::relay::question) struct Checked {
    pub(in crate::relay::question) agent: String,
    pub(in crate::relay::question) questions: Vec<Question>,
    pub(in crate::relay::question) answers: Vec<Answer>,
    pub(in crate::relay::question) via: Via,
}

/// Why a reply is not acted on.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::relay::question) enum Unchecked {
    /// The session has no record of the reference: not an answer at all.
    Unknown,
    /// Another answer to it is being delivered: ask again later.
    Delivering,
    /// What the sender is told.
    Refused(String),
}

/// Reads `rest` as the answer to `reference`, asked by `registration`'s
/// session, from `sender_id`; or why not. An answer that may be acted on
/// leaves the record `Delivering` until `settle` or `reopen`.
pub(in crate::relay::question) fn check(
    reference: &str,
    registration: &Registration,
    sender_id: Option<&str>,
    rest: &str,
) -> Result<Checked, Unchecked> {
    let mut records = records();
    let record = records.get_mut(reference).filter(|record| {
        record.target == registration.target && record.agent_id == registration.agent_id
    });
    let Some(record) = record else {
        return Err(Unchecked::Unknown);
    };
    if sender_id != Some(record.inbox_id.as_str()) {
        return Err(Unchecked::Refused(format!(
            "Only the agent question {reference} was sent to may answer it."
        )));
    }
    if record.state == State::Open && Instant::now() >= record.expires {
        record.state = State::Expired;
    }
    let refused = |text: String| Err(Unchecked::Refused(text));
    match record.state {
        State::Unsent => {
            return refused(format!(
                "Question {reference} is not open: @{} was not told it was sent, and asked it \
itself.",
                record.agent
            ))
        }
        State::Delivering => return Err(Unchecked::Delivering),
        State::Answered if record.answered_in_session => {
            return refused(closed_in_session(reference))
        }
        State::Answered => return refused(format!("Question {reference} was already answered.")),
        State::Expired => {
            return refused(format!(
                "Question {reference} expired; @{} continued without it.",
                record.agent
            ))
        }
        State::Open => {}
    }
    let answers = text::resolve(&record.questions, rest)
        .map_err(|why| Unchecked::Refused(format!("Question {reference} is still open: {why}.")))?;
    record.state = State::Delivering;
    Ok(Checked {
        agent: record.agent.clone(),
        questions: record.questions.clone(),
        answers,
        via: record.via.clone(),
    })
}

/// Marks `reference` answered.
pub(in crate::relay::question) fn settle(reference: &str) {
    if let Some(record) = records().get_mut(reference) {
        record.state = State::Answered;
    }
}

/// Opens `reference` again when the answer being delivered was not: true
/// when it is past its expiry, which the timer left to this call.
pub(in crate::relay::question) fn reopen(reference: &str) -> bool {
    let mut records = records();
    let Some(record) = records.get_mut(reference) else {
        return false;
    };
    if record.state != State::Delivering {
        return false;
    }
    record.state = State::Open;
    Instant::now() >= record.expires
}

/// Marks `reference` expired when it is still open past its expiry, and
/// hands back the session and harness to tell, once: whether the timer or
/// a late reply (`check`) closed it. One with an answer being delivered is
/// left to that delivery (`reopen`).
pub(in crate::relay::question) fn expire(reference: &str) -> Option<(Target, Via)> {
    let mut records = records();
    let record = records.get_mut(reference)?;
    if record.state == State::Open && Instant::now() >= record.expires {
        record.state = State::Expired;
    }
    if record.state != State::Expired || record.notified {
        return None;
    }
    record.notified = true;
    Some((record.target.clone(), record.via.clone()))
}

#[cfg(test)]
pub(in crate::relay::question) fn set_state(reference: &str, state: State) {
    if let Some(record) = records().get_mut(reference) {
        record.state = state;
    }
}

#[cfg(test)]
pub(in crate::relay::question) fn expire_now(reference: &str) {
    if let Some(record) = records().get_mut(reference) {
        record.expires = Instant::now();
    }
}
