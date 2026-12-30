//! Question escalation: a question a session asks its person (Claude's
//! `AskUserQuestion`, a spawned Codex's `item/tool/requestUserInput`, and
//! the others `coverage` lists) is
//! taken over and the session keeps working. With nobody named in
//! `question_escalation_inbox` it is filed in the owner's Agent Relay inbox
//! ("Needs your input") with a severity and its options as structured
//! choices, answered there with a tap (`owner_inbox`, `inbox_transport`).
//! Where that inbox is not served, or `question_escalation_inbox` names an
//! agent, it is sent over Relaycast as a direct message instead, to the
//! owner's person identity or that agent, as follows.
//!
//! The direct-message inbox answers with `answer <ref> <n|text>`; only the
//! inbox, by its immutable agent id, may. The answer reaches the session as
//! one line of native input. A question not answered within 30 minutes
//! expires: a session still running whose question a hook refused (Claude
//! Code, Codex, Devin, Grok, Copilot) is told to continue without it, and a
//! spawned Codex's `requestUserInput` is answered with no answers, as an
//! unanswered request always is.
//!
//! Unlike the spawn approval requests (`harness::claude::requests`), the
//! question's text and options are copied into the message: that is what
//! the inbox needs to answer it. The setting is on unless turned off; a
//! question that cannot be delivered is asked in the session as it would be
//! with the setting off.
//!
//! Records are kept in memory only, for an hour past their expiry so a late
//! reply still hears why it was not delivered. A record is kept before its
//! message is sent, under an idempotency key of its own (the session, what
//! was asked, and the record's reference). When the send fails outright the
//! record is dropped; when its outcome is unknown (a timeout, an answer that
//! could not be read) it is kept unsent: a reply to it is refused, and the
//! same question asked again is sent again under the same key, so Relaycast
//! keeps one message however many times it was tried.
//!
//! A record is sent by one caller at a time (`Record::sending`): the same
//! question asked again while its message is on the way waits for that
//! send's outcome instead of sending it again, and only a record still
//! unsent is opened by a send that finishes.
//!
//! A reply to a question is only taken as an answer while escalation is on
//! and the asking session has a record of that reference; any other
//! `answer q…` message is an ordinary direct message. While an answer is
//! being delivered the record is `Delivering`: a second reply and the expiry
//! timer wait for the outcome, so one question is never answered twice. An
//! answer the session cannot take yet (a spawned Claude still in its turn)
//! is not acknowledged: the question opens again and the same reply is read
//! again on a later pass. An answer that may have arrived is never typed
//! again, and the inbox is told it may not have.
//!
//! A managed OpenCode session's question is read from its own server
//! (`opencode_question_loop`) and stays open in OpenCode's dialog as well:
//! the first answer wins. One answered there is closed, and the inbox's
//! late answer is refused; the inbox's answer is one reply to OpenCode.
//!
//! A question past its expiry tells its session so once, whichever
//! of the timer and a late reply closes it first (`Record::notified`).

pub mod coverage;
pub mod owner_inbox;
pub mod settings;
pub mod text;

use crate::relay::client;
use crate::relay::codex::app_server::drive::{self, ReplyResult};
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::delivery::session_text::InputSource;
use crate::relay::inject::InjectOutcome;
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps;
use crate::relay::spawn::drive::{direct_from, OwnerReply};
use crate::relay::store::{Registration, Target};
use crate::relay::workspace::Secret;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use text::{Answer, Asker, Question};

/// How long a question waits for its answer.
pub const TTL: Duration = Duration::from_secs(30 * 60);
/// How long a closed question is remembered after it expires.
const KEEP: Duration = Duration::from_secs(60 * 60);
/// How often an expiry notice the session could not take yet is tried
/// again, and for how long.
const NOTICE_RETRY: Duration = Duration::from_secs(15);
const NOTICE_FOR: Duration = KEEP;
/// How often a caller waiting on another's send of the same question looks
/// again.
const IN_FLIGHT_POLL: Duration = Duration::from_millis(25);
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
enum State {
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
    fn pending(self) -> bool {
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
struct Record {
    target: Target,
    /// The asking agent's immutable id.
    agent_id: String,
    agent: String,
    inbox: String,
    inbox_id: String,
    base_key: String,
    input_hash: String,
    expires: Instant,
    state: State,
    questions: Vec<Question>,
    via: Via,
    /// Its message is being sent now: nobody else sends it meanwhile.
    sending: bool,
    /// The session was told it expired, or never needs to be.
    notified: bool,
    /// Closed because the session answered it itself (OpenCode's dialog).
    answered_in_session: bool,
    /// Confirmation of an actual blocking OpenCode dialog, independent of
    /// the longer-lived inbox question. Never used as answer authority.
    confirmed: Option<(Instant, i64)>,
    /// The owner-inbox items it was filed as, one per question, in order;
    /// empty when it went as a direct message.
    items: Vec<String>,
}

impl Record {
    /// The same question from the same agent: a session removed and added
    /// again is another agent, whose question is its own.
    fn same(&self, other: &Record) -> bool {
        self.base_key == other.base_key && self.agent_id == other.agent_id
    }
}

fn records() -> MutexGuard<'static, HashMap<String, Record>> {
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
fn note_hook_attempt(thread: &str, questions: &[Question]) {
    hook_tried().insert(
        thread.to_ascii_lowercase(),
        (signature(questions), Instant::now()),
    );
}

/// Whether the hook already tried `questions` for `thread`: once only.
fn take_hook_attempt(thread: &str, questions: &[Question]) -> bool {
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
fn open_for(base_key: &str, agent_id: &str) -> Option<(String, String)> {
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
enum Reserved {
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
fn reserve(record: Record) -> Option<Reserved> {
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
fn release(reference: &str) {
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
fn opened(reference: &str) {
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
struct Sending(String);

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
fn outcome_unknown(error: &relaycast::RelayError) -> bool {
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
fn known(reference: &str, registration: &Registration) -> bool {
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
struct Checked {
    agent: String,
    questions: Vec<Question>,
    answers: Vec<Answer>,
    via: Via,
}

/// Why a reply is not acted on.
#[derive(Debug, PartialEq, Eq)]
enum Unchecked {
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
fn check(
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
fn settle(reference: &str) {
    if let Some(record) = records().get_mut(reference) {
        record.state = State::Answered;
    }
}

/// Opens `reference` again when the answer being delivered was not: true
/// when it is past its expiry, which the timer left to this call.
fn reopen(reference: &str) -> bool {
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
fn expire(reference: &str) -> Option<(Target, Via)> {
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

/// How many managed OpenCode sessions are read at once.
const OPENCODE_POLL_AT_ONCE: usize = 4;

/// How often a managed OpenCode session's pending questions are read.
const OPENCODE_POLL: Duration = Duration::from_secs(2);

/// The file a core keeps the OpenCode questions it already tried in, by
/// session and request id, with when (milliseconds since the epoch): each
/// is offered to the inbox once, whatever came of it, across a restart too.
const OPENCODE_TRIED_FILE: &str = "opencode-questions-tried.json";

/// The most tried OpenCode questions kept.
const OPENCODE_TRIED_KEPT: usize = 1024;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Marks `key` tried in the core's file: whether it was tried before (or
/// the file cannot be read, which then tries nothing). An entry is kept
/// while its question is still pending (each poll that lists it keeps it
/// fresh) and dropped once it has been gone past a question's expiry and
/// its memory, so a question left open is offered once, however long it
/// stays open. A file that does not parse (a crash between write and
/// rename can leave one) starts a new set: the questions pending then are
/// offered once more, rather than none ever again.
fn opencode_mark_tried(path: &std::path::Path, key: &str) -> bool {
    static FILE: Mutex<()> = Mutex::new(());
    let _held = FILE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut tried: std::collections::BTreeMap<String, u64> = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            warn_once(format_args!(
                "relay: the record of OpenCode questions already offered does not parse; \
starting a new one"
            ));
            Default::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(error) => {
            warn_once(format_args!(
                "relay: the record of OpenCode questions already offered cannot be read \
({error}); OpenCode questions are not sent until it can"
            ));
            return true;
        }
    };
    let now = now_ms();
    if let Some(at) = tried.get_mut(key) {
        // Still pending: kept, written again at most once a minute.
        if now.saturating_sub(*at) >= OPENCODE_TRIED_REFRESH_MS {
            *at = now;
            let _ = write_tried(path, &tried);
        }
        return true;
    }
    // A still-pending question's entry is written again whenever its session
    // is read, but not while the poll cannot run: a long outage must not
    // let one session's new question prune another's entry. Kept a day,
    // well past any outage, and capped by count below.
    tried.retain(|_, at| now.saturating_sub(*at) < OPENCODE_TRIED_KEEP_MS);
    tried.insert(key.to_string(), now);
    while tried.len() > OPENCODE_TRIED_KEPT {
        let oldest = tried
            .iter()
            .min_by_key(|(_, at)| **at)
            .map(|(key, _)| key.clone());
        match oldest {
            Some(oldest) => tried.remove(&oldest),
            None => break,
        };
    }
    // A question that could not be recorded is not sent: after a restart
    // it would be sent again.
    write_tried(path, &tried).is_err()
}

/// How long an offered OpenCode question's entry is kept unread.
const OPENCODE_TRIED_KEEP_MS: u64 = 24 * 60 * 60 * 1000;

/// How often a still-pending question's entry is written again.
const OPENCODE_TRIED_REFRESH_MS: u64 = 60_000;

fn write_tried(
    path: &std::path::Path,
    tried: &std::collections::BTreeMap<String, u64>,
) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(tried).map_err(std::io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&temporary, &bytes)?;
    std::fs::rename(&temporary, path)
}

/// Writes `message` to the core's diagnostics once per run.
fn warn_once(message: std::fmt::Arguments<'_>) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        crate::relay::diagnostics::write(message);
    }
}

/// What the inbox is told about a question its session closed itself: it
/// cannot tell an answer from a dismissal there.
fn closed_in_session(reference: &str) -> String {
    format!(
        "Question {reference} is no longer open in the session: it was answered or dismissed \
there."
    )
}

/// Closes `reference` as closed in its own session.
fn close_in_session(reference: &str) {
    if let Some(record) = records().get_mut(reference) {
        record.state = State::Answered;
        record.answered_in_session = true;
        record.notified = true;
    }
}

/// Whether `target`'s OpenCode question `request` is with the inbox: sent
/// and waiting for its answer, having one delivered, or being sent now.
fn opencode_with_inbox(target: &Target, request: &str) -> bool {
    records().values().any(|record| {
        record.target == *target
            && matches!(&record.via, Via::OpenCode { request: asked } if asked == request)
            && (record.state.pending() || (record.state == State::Unsent && record.sending))
    })
}

/// The managed OpenCode sessions each core polls, by the core's socket:
/// one whose session leaves the relay closes its questions.
fn opencode_polled() -> MutexGuard<'static, HashMap<Target, String>> {
    static POLLED: OnceLock<Mutex<HashMap<Target, String>>> = OnceLock::new();
    POLLED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Closes the open OpenCode questions of `target` that OpenCode no longer
/// waits on (`pending`, or `None` when the session is gone): answered or
/// dismissed in its own dialog, or the session ended. A late inbox answer
/// is then refused.
fn close_answered_in_session(target: &Target, pending: Option<(&str, &[String], (Instant, i64))>) {
    for record in records().values_mut() {
        let Via::OpenCode { request } = &record.via else {
            continue;
        };
        if record.target != *target || !matches!(record.state, State::Open | State::Unsent) {
            continue;
        }
        if let Some((agent_id, ids, read_at)) = pending {
            if record.agent_id != agent_id {
                continue;
            }
            if ids.contains(request) {
                record.confirmed = Some(read_at);
                continue;
            }
        }
        record.state = State::Answered;
        record.answered_in_session = true;
        record.notified = true;
    }
}

#[cfg(test)]
fn set_state(reference: &str, state: State) {
    if let Some(record) = records().get_mut(reference) {
        record.state = state;
    }
}

#[cfg(test)]
fn expire_now(reference: &str) {
    if let Some(record) = records().get_mut(reference) {
        record.expires = Instant::now();
    }
}

/// Codex's answer to `requestUserInput` for `answers`.
fn codex_answer(questions: &[Question], answers: &[Answer]) -> Value {
    let mut map = Map::new();
    for (question, answer) in questions.iter().zip(answers) {
        map.insert(question.id.clone(), json!({ "answers": answer.values }));
    }
    json!({ "answers": map })
}

/// What escalating a question did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Escalation {
    /// The setting is off: the session asks as it would.
    Off,
    Sent {
        reference: String,
        inbox: String,
    },
    Failed(String),
    /// Not sent within the route's time limit: the session asks as it would,
    /// and a late answer is refused.
    TimedOut(String),
}

impl Escalation {
    /// The `POST /claude/question` answer.
    pub fn response(&self) -> Value {
        match self {
            Escalation::Off => json!({ "escalated": false }),
            Escalation::Sent { reference, inbox } => json!({
                "escalated": true,
                "ref": reference,
                "inbox": inbox,
                "reason": reason(inbox, reference),
            }),
            Escalation::Failed(error) => json!({ "escalated": false, "error": error }),
            Escalation::TimedOut(reason) => json!({ "escalated": false, "reason": reason }),
        }
    }
}

/// A question to escalate.
pub struct Asked<'a> {
    pub questions: Vec<Question>,
    /// What was asked, as the harness gave it: hashed for idempotency.
    pub input: &'a Value,
    pub cwd: &'a str,
    pub via: Via,
}

impl Core {
    /// `escalate_question` within `limit`. Past it the escalation is dropped
    /// where it was: a record whose message was being sent stays unsent, so
    /// an answer to it is refused and the same question asked again is sent
    /// under the same idempotency key.
    pub(crate) async fn escalate_question_within(
        &self,
        registration: &Registration,
        asked: Asked<'_>,
        limit: Duration,
    ) -> Escalation {
        self.escalate_question_within_as(registration, None, asked, limit)
            .await
    }

    /// `escalate_question_within`, sent with `held`, the token of a spawn
    /// that has not saved `registration` yet, when the store holds none
    /// for it.
    pub(crate) async fn escalate_question_within_as(
        &self,
        registration: &Registration,
        held: Option<Secret>,
        asked: Asked<'_>,
        limit: Duration,
    ) -> Escalation {
        let Ok(permit) = self.incumbent_admission(registration) else {
            return Escalation::Failed("This registration is held for handoff.".into());
        };
        crate::relay::incumbent::with_permit(
            permit,
            self.escalate_admitted_within(registration, held, asked, limit),
        )
        .await
    }

    async fn escalate_admitted_within(
        &self,
        registration: &Registration,
        held: Option<Secret>,
        asked: Asked<'_>,
        limit: Duration,
    ) -> Escalation {
        match tokio::time::timeout(limit, self.escalate_admitted(registration, held, asked)).await {
            Ok(escalation) => escalation,
            Err(_) => {
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not escalated within {limit:?}",
                    registration.name,
                ));
                Escalation::TimedOut(format!(
                    "the question was not sent within {limit:?}; ask it here instead"
                ))
            }
        }
    }

    /// Sends `asked`, from `registration`'s session, to the question inbox
    /// when escalation is on. The same question asked again while it is open
    /// is not sent again.
    pub(crate) async fn escalate_question(
        &self,
        registration: &Registration,
        asked: Asked<'_>,
    ) -> Escalation {
        let Ok(permit) = self.incumbent_admission(registration) else {
            return Escalation::Failed("This registration is held for handoff.".into());
        };
        crate::relay::incumbent::with_permit(
            permit,
            self.escalate_admitted(registration, None, asked),
        )
        .await
    }

    async fn escalate_admitted(
        &self,
        registration: &Registration,
        held: Option<Secret>,
        asked: Asked<'_>,
    ) -> Escalation {
        if !self.store.read(settings::on) || asked.questions.is_empty() {
            return Escalation::Off;
        }
        // An answer the session could never take strands the question: it
        // is asked in the session instead.
        if asked.via == Via::Session && !self.answer_reaches(registration).await {
            return Escalation::Off;
        }
        let input_hash = input_hash(asked.input);
        let session = &registration.target.id;
        let base_key = format!("question-{session}-{input_hash}");
        if let Some((reference, inbox)) = open_for(&base_key, &registration.agent_id) {
            return Escalation::Sent { reference, inbox };
        }
        // A launched agent acts through its relaygate registration; a
        // spawn that has not saved it yet, through the token it holds.
        let Some((base_url, token)) = self
            .agent_credential(&registration.name)
            .filter(|(current, _)| current.agent_id == registration.agent_id)
            .map(|(current, token)| (current.base_url, token))
            // A saved agent of the same name but another id is not this
            // one: `held` is this intent's own agent's token.
            .or_else(|| held.map(|token| (registration.base_url.clone(), token)))
        else {
            return Escalation::Failed(format!("@{} is not registered", registration.name));
        };
        // The owner's inbox first, unless questions go to a named agent;
        // where it is not served, a direct message as before.
        if self.store.read(settings::inbox).is_none() {
            if let Some(escalation) = self
                .escalate_to_owner_inbox(registration, &asked, &token, &base_key, &input_hash)
                .await
            {
                return escalation;
            }
        }
        let (inbox, inbox_id) = match self.question_inbox(registration, (&base_url, &token)).await {
            Ok(inbox) => inbox,
            Err(error) => return Escalation::Failed(error),
        };
        let record = Record {
            target: registration.target.clone(),
            agent_id: registration.agent_id.clone(),
            agent: registration.name.clone(),
            inbox: inbox.clone(),
            inbox_id,
            base_key,
            input_hash,
            expires: Instant::now() + TTL,
            state: State::Open,
            questions: asked.questions.clone(),
            via: asked.via,
            sending: false,
            notified: false,
            answered_in_session: false,
            confirmed: None,
            items: Vec::new(),
        };
        let (reference, key) = loop {
            match reserve(record.clone()) {
                Some(Reserved::Send { reference, key }) => break (reference, key),
                Some(Reserved::Open { reference, inbox }) => {
                    return Escalation::Sent { reference, inbox }
                }
                // Another call is sending the same question: its outcome
                // decides this one's (open, or sent again when it failed).
                Some(Reserved::InFlight) => tokio::time::sleep(IN_FLIGHT_POLL).await,
                None => return Escalation::Failed("no question reference could be made".into()),
            }
        };
        let _sending = Sending(reference.clone());
        let message = text::render(
            &Asker {
                reference: &reference,
                agent: &registration.name,
                host: &self.config.host_name,
                cwd: asked.cwd,
                session,
            },
            &asked.questions,
            TTL.as_secs() / 60,
        );
        let sent = client::send_dm(
            &base_url,
            &token,
            &Endpoint::Name(inbox.clone()),
            &message,
            Some(key),
        )
        .await;
        if let Err(error) = sent {
            if outcome_unknown(&error) {
                // It may have been sent: kept unsent, so a reply to it is
                // refused and asking again sends it under the same key.
                return Escalation::Failed(format!(
                    "the question may not have reached @{inbox}: {error}"
                ));
            }
            release(&reference);
            return Escalation::Failed(format!("the question was not sent to @{inbox}: {error}"));
        }
        opened(&reference);
        crate::relay::diagnostics::write(format_args!(
            "question {reference} from @{} sent to @{inbox}",
            registration.name
        ));
        if let Some(core) = self.arc() {
            let reference = reference.clone();
            tokio::spawn(async move {
                tokio::time::sleep(TTL).await;
                core.expire_question(&reference).await;
            });
        }
        Escalation::Sent { reference, inbox }
    }

    /// A client to look an agent up by name where the asking agent sends.
    /// Hosted Relaycast reads agents only with the workspace key, so the
    /// connected workspace's route is used when the asking agent was
    /// registered with it: with its key, or (an older registration, which
    /// kept none) on its origin, as `key_for` reads it. A node-scoped key
    /// goes to Control, which brokers this read. Otherwise (a gate-only
    /// install, or a relaygate registration) the agent's own credential.
    fn lookup_http(
        &self,
        registration: &Registration,
        (acting_base, acting_token): (&str, &Secret),
    ) -> Result<crate::relay::diagnostic_http::HttpClient, String> {
        let workspace = self.workspace().filter(|workspace| {
            !workspace.is_gate_only()
                && registration.gate.is_none()
                && workspace.base_url == acting_base
                && registration.base_url == acting_base
                && registration
                    .workspace_key
                    .as_ref()
                    .is_none_or(|key| *key == workspace.key)
        });
        match workspace {
            Some(workspace) => sdk_gaps::workspace_http(&workspace),
            None => sdk_gaps::http(acting_base, acting_token),
        }
        .map_err(|error| format!("the workspace is unreachable: {error}"))
    }

    /// The inbox's name and immutable id: the owner's person identity, or
    /// the agent `question_escalation_inbox` names, in the asking agent's
    /// workspace. `acting` is the base and token the question is sent with.
    async fn question_inbox(
        &self,
        registration: &Registration,
        (acting_base, acting_token): (&str, &Secret),
    ) -> Result<(String, String), String> {
        let Some(name) = self.store.read(settings::inbox) else {
            let owner = self.person_identity(false).await.map_err(|error| {
                format!("the owner's identity is unavailable: {}", error.message)
            })?;
            let elsewhere = || "the owner's identity is in another Relaycast workspace".to_string();
            if owner.base_url != registration.base_url && owner.base_url != acting_base {
                return Err(elsewhere());
            }
            // The question is sent by name with the asking agent's own
            // credential, so the name must find the owner's identity in the
            // asking agent's workspace: one origin holds many workspaces,
            // and another may have an agent of that name.
            let http = self.lookup_http(registration, (acting_base, acting_token))?;
            let found = sdk_gaps::get_agent(&http, &owner.name)
                .await
                .map_err(|error| format!("@{} could not be looked up: {error}", owner.name))?;
            if found
                .as_ref()
                .and_then(|agent| agent["id"].as_str())
                .is_none_or(|id| id != owner.agent_id)
            {
                return Err(elsewhere());
            }
            return Ok((owner.name, owner.agent_id));
        };
        if name.eq_ignore_ascii_case(&registration.name) {
            return Err(format!("@{name} cannot answer its own questions"));
        }
        let workspace = self.workspace().ok_or("no workspace is connected")?;
        // The inbox is named in the person's workspace: the asking agent must
        // be in it, by its key, or (registered through relaygate, which
        // keeps no key) the workspace is that gate's.
        let same_workspace = workspace.base_url == registration.base_url
            && match registration.workspace_key.as_ref() {
                Some(key) => *key == workspace.key,
                None => workspace.is_gate_only(),
            };
        if !same_workspace {
            return Err(
                "the asking agent is in a different workspace from the question inbox".into(),
            );
        }
        // Found by name in the workspace the question is sent in.
        let http = self.lookup_http(registration, (acting_base, acting_token))?;
        let agent = sdk_gaps::get_agent(&http, &name)
            .await
            .map_err(|error| format!("@{name} could not be looked up: {error}"))?
            .ok_or_else(|| format!("no agent is named @{name}"))?;
        let id = agent["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| format!("@{name} has no agent id"))?;
        Ok((name, id.to_string()))
    }

    /// Answers a spawned Codex's `requestUserInput` `notice` through the
    /// question inbox when escalation is on: true once it was sent, and the
    /// request now waits as long as the question does. False when it was not
    /// sent within `CODEX_LIMIT`, or not at all: the request is then
    /// forwarded as it would be with escalation off.
    pub(crate) async fn escalate_codex_question(
        &self,
        registration: &Registration,
        notice: &drive::Notice,
    ) -> bool {
        self.escalate_codex_question_within(registration, notice, CODEX_LIMIT)
            .await
    }

    /// `escalate_codex_question` within `limit`.
    pub(crate) async fn escalate_codex_question_within(
        &self,
        registration: &Registration,
        notice: &drive::Notice,
        limit: Duration,
    ) -> bool {
        if !self.store.read(settings::on) {
            return false;
        }
        let Some(params) = drive::user_input(&notice.reference) else {
            return false;
        };
        let Some(questions) = text::codex_questions(&params) else {
            return false;
        };
        // The question hook already tried it, and could not send it: it is
        // asked as it would be without escalation, with no second wait.
        if take_hook_attempt(&registration.target.id, &questions) {
            return false;
        }
        let cwd = registration
            .spawn
            .as_ref()
            .and_then(|spawn| spawn.worker_cwd.clone())
            .unwrap_or_default();
        let asked = Asked {
            questions,
            input: &params,
            cwd: &cwd,
            via: Via::Codex {
                request: notice.reference.clone(),
            },
        };
        match self
            .escalate_question_within(registration, asked, limit)
            .await
        {
            Escalation::Sent { .. } => {
                drive::escalate(&notice.reference, TTL);
                true
            }
            Escalation::Off => false,
            Escalation::Failed(error) | Escalation::TimedOut(error) => {
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not escalated: {error}",
                    registration.name
                ));
                false
            }
        }
    }

    /// Codex's question hook: `input` is `request_user_input`'s arguments,
    /// from `registration`'s session. The reason its tool call is refused
    /// with when the question went to the inbox; `None` when it did not, and
    /// Codex shows it as it would without escalation. A spawned Codex's
    /// `requestUserInput` for a question the hook could not send is not
    /// tried again (`escalate_codex_question`).
    pub(crate) async fn escalate_codex_hook_question(
        &self,
        registration: &Registration,
        input: &Value,
        cwd: &str,
    ) -> Option<String> {
        self.escalate_codex_hook_question_within(registration, input, cwd, ROUTE_LIMIT)
            .await
    }

    /// `escalate_codex_hook_question` within `limit`.
    pub(crate) async fn escalate_codex_hook_question_within(
        &self,
        registration: &Registration,
        input: &Value,
        cwd: &str,
        limit: Duration,
    ) -> Option<String> {
        let questions = text::codex_tool_questions(input)?;
        let asked = Asked {
            questions: questions.clone(),
            input,
            cwd,
            via: Via::Session,
        };
        match self
            .escalate_question_within(registration, asked, limit)
            .await
        {
            Escalation::Sent { reference, inbox } => Some(reason(&inbox, &reference)),
            Escalation::Off => None,
            Escalation::Failed(error) | Escalation::TimedOut(error) => {
                note_hook_attempt(&registration.target.id, &questions);
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not escalated: {error}",
                    registration.name
                ));
                None
            }
        }
    }

    /// Copilot's `ask_user` (`args`), from `registration`'s session: the
    /// reason its tool call is denied with once the question went to the
    /// inbox; `None` otherwise, and Copilot asks as usual.
    pub(crate) async fn escalate_copilot_question(
        &self,
        registration: &Registration,
        args: &Value,
        cwd: &str,
    ) -> Option<String> {
        self.escalate_copilot_question_within(registration, args, cwd, ROUTE_LIMIT)
            .await
    }

    /// `escalate_copilot_question` within `limit`.
    pub(crate) async fn escalate_copilot_question_within(
        &self,
        registration: &Registration,
        args: &Value,
        cwd: &str,
        limit: Duration,
    ) -> Option<String> {
        let args = &text::copilot_args(args)?;
        let questions = text::copilot_questions(args)?;
        self.escalate_tool_question_within(registration, questions, args, cwd, limit)
            .await
    }

    /// Antigravity's `ask_question` (`args`), from `registration`'s
    /// conversation, sent within `limit` (at most `ROUTE_LIMIT`, less when
    /// the hook has less time left): the reason its tool call is denied with
    /// once the question went to the inbox; `None` otherwise, and
    /// Antigravity asks as usual.
    pub(crate) async fn escalate_antigravity_question_within(
        &self,
        registration: &Registration,
        args: &Value,
        cwd: &str,
        limit: Duration,
    ) -> Option<String> {
        let questions = text::antigravity_questions(args)?;
        self.escalate_tool_question_within(registration, questions, args, cwd, limit)
            .await
    }

    /// A tool's question a hook refuses once it is sent (Copilot's,
    /// Antigravity's): the reason to refuse it with, or `None`, and the
    /// harness asks as usual.
    async fn escalate_tool_question_within(
        &self,
        registration: &Registration,
        questions: Vec<text::Question>,
        input: &Value,
        cwd: &str,
        limit: Duration,
    ) -> Option<String> {
        let asked = Asked {
            questions,
            input,
            cwd,
            via: Via::Session,
        };
        match self
            .escalate_question_within(registration, asked, limit)
            .await
        {
            Escalation::Sent { reference, inbox } => Some(reason(&inbox, &reference)),
            Escalation::Off => None,
            Escalation::Failed(error) | Escalation::TimedOut(error) => {
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not escalated: {error}",
                    registration.name
                ));
                None
            }
        }
    }

    /// Watches the managed OpenCode sessions on the relay for questions
    /// their question tool asks, while the core runs.
    pub(crate) async fn opencode_question_loop(self: std::sync::Arc<Self>) {
        while !self.stopping() {
            tokio::time::sleep(OPENCODE_POLL).await;
            self.poll_opencode_questions().await;
        }
    }

    /// One pass: each new question of a managed OpenCode session goes to
    /// the inbox once; one OpenCode no longer waits on is closed. Any
    /// failure to read a session leaves its questions as they are, in
    /// OpenCode's dialog.
    pub(crate) async fn poll_opencode_questions(&self) {
        let sessions: Vec<Registration> = self.store.read(|store| {
            store
                .registrations
                .iter()
                .filter(|r| r.target.kind == crate::relay::store::SessionKind::OpenCode)
                .cloned()
                .collect()
        });
        // A session this core polled that is no longer on the relay: its
        // questions are closed.
        let current: Vec<Target> = sessions.iter().map(|r| r.target.clone()).collect();
        let core_id = self.config.paths.socket.to_string_lossy().into_owned();
        let gone: Vec<Target> = {
            let mut polled = opencode_polled();
            let gone = polled
                .iter()
                .filter(|(target, owner)| **owner == core_id && !current.contains(target))
                .map(|(target, _)| target.clone())
                .collect::<Vec<_>>();
            polled.retain(|target, _| !gone.contains(target));
            for target in &current {
                polled.insert(target.clone(), core_id.clone());
            }
            gone
        };
        for target in gone {
            close_answered_in_session(&target, None);
        }
        // With escalation off a person's session asks in its own dialog; a
        // spawned agent's question, which nobody watches, is still read so
        // it is answered with no answer.
        let on = self.store.read(settings::on);
        let sessions: Vec<Registration> = sessions
            .into_iter()
            .filter(|registration| on || registration.spawn.is_some())
            .collect();
        // Each session on its own, a few at a time: one slow server or send
        // does not hold up the others' questions.
        use futures_util::StreamExt;
        futures_util::stream::iter(sessions)
            .for_each_concurrent(OPENCODE_POLL_AT_ONCE, |registration| async move {
                self.poll_opencode_session(&registration, on).await;
            })
            .await;
    }

    /// Answers a spawned OpenCode agent's question `request`, which no one
    /// would ever answer in its dialog, with `text::NO_ANSWER` for each of
    /// its questions: OpenCode's tool completes and the agent goes on with
    /// its own judgment. (A rejection through OpenCode's API would end the
    /// agent's turn instead.)
    async fn answer_opencode_unasked(
        &self,
        registration: &Registration,
        request: &Value,
        why: &str,
    ) {
        let Some(id) = request["id"].as_str().map(str::to_string) else {
            return;
        };
        let asked = request["questions"].as_array().map_or(1, Vec::len).max(1);
        let answers = Value::Array(vec![json!([text::NO_ANSWER]); asked]);
        let (injector, held, request_id) = (
            self.plugins.injector.clone(),
            registration.clone(),
            id.clone(),
        );
        let permit = crate::relay::incumbent::retained_permit();
        let outcome = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            injector.opencode_reply(&held, &request_id, &answers, &|| true)
        })
        .await
        .unwrap_or(crate::relay::opencode_existing::ReplyOutcome::Unknown);
        crate::relay::diagnostics::write(format_args!(
            "question {id} from spawned @{} answered with no answer ({why}): {outcome:?}",
            registration.name
        ));
    }

    /// One managed OpenCode session's pass of `poll_opencode_questions`. A
    /// spawned agent's question that is not with the inbox (escalation
    /// `on` is false, it cannot be read or sent, or it expired or was
    /// answered and is still pending) is answered with no answer.
    async fn poll_opencode_session(&self, registration: &Registration, on: bool) {
        // One permit spans the tried marker, filing and any fallback answer.
        // A paused request remains pending for the next poll after resume.
        let Ok(permit) = self.incumbent_admission(registration) else {
            return;
        };
        crate::relay::incumbent::with_permit(permit, self.poll_opencode_admitted(registration, on))
            .await
    }

    async fn poll_opencode_admitted(&self, registration: &Registration, on: bool) {
        let spawned = registration.spawn.is_some();
        let registration = registration.clone();
        let (injector, held) = (self.plugins.injector.clone(), registration.clone());
        let read_at = (Instant::now(), crate::relay::state::now_ms());
        let permit = crate::relay::incumbent::retained_permit();
        let Some(pending) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            injector.opencode_questions(&held)
        })
        .await
        .ok()
        .flatten() else {
            return;
        };
        let ids: Vec<String> = pending
            .iter()
            .filter_map(|request| request["id"].as_str().map(str::to_string))
            .collect();
        close_answered_in_session(
            &registration.target,
            Some((&registration.agent_id, &ids, read_at)),
        );
        for request in &pending {
            let Some(id) = request["id"].as_str() else {
                continue;
            };
            let key = format!("{}:{id}", registration.target.key());
            // A core stopping sends nothing more.
            if self.stopping() {
                return;
            }
            if !on {
                if spawned {
                    self.answer_opencode_unasked(
                        &registration,
                        request,
                        "question escalation is off",
                    )
                    .await;
                }
                continue;
            }
            let tried = self.config.app_data_dir.join(OPENCODE_TRIED_FILE);
            if opencode_mark_tried(&tried, &key) {
                // Offered before. A spawned agent's question no longer with
                // the inbox (expired, or offered before a restart, which
                // forgot it) would wait for ever.
                if spawned && !opencode_with_inbox(&registration.target, id) {
                    self.answer_opencode_unasked(
                        &registration,
                        request,
                        "no longer with the inbox",
                    )
                    .await;
                }
                continue;
            }
            let Some(questions) = text::opencode_questions(request) else {
                if spawned {
                    self.answer_opencode_unasked(&registration, request, "it could not be read")
                        .await;
                }
                continue;
            };
            let cwd = registration
                .spawn
                .as_ref()
                .and_then(|spawn| spawn.worker_cwd.clone())
                .unwrap_or_default();
            let asked = Asked {
                questions,
                input: request,
                cwd: &cwd,
                via: Via::OpenCode {
                    request: id.to_string(),
                },
            };
            match self
                .escalate_admitted_within(&registration, None, asked, ROUTE_LIMIT)
                .await
            {
                Escalation::Failed(error) | Escalation::TimedOut(error) => {
                    crate::relay::diagnostics::write(format_args!(
                        "question from @{} not escalated: {error}",
                        registration.name
                    ));
                    // Kept unsent when it may have gone out: a late answer
                    // is refused, so the question is dismissed either way.
                    if spawned {
                        self.answer_opencode_unasked(&registration, request, "it was not sent")
                            .await;
                    }
                }
                Escalation::Off if spawned => {
                    self.answer_opencode_unasked(&registration, request, "it was not sent")
                        .await;
                }
                Escalation::Sent { reference, .. } => {
                    if let Some(record) = records().get_mut(&reference).filter(|r| {
                        r.target == registration.target
                            && r.agent_id == registration.agent_id
                            && matches!(&r.via,Via::OpenCode{request} if request==id)
                    }) {
                        record.confirmed = Some(read_at);
                    }
                }
                Escalation::Off => {}
            }
        }
    }

    /// A direct message `answer <ref> ...` to `registration`, the agent that
    /// asked: delivered as the answer when the inbox sent it, and refused
    /// with a short reply otherwise. `base` and `token` are what the asking
    /// agent acts with.
    pub(crate) async fn question_reply(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        (base, token): (&str, &Secret),
    ) -> OwnerReply {
        let token = (base, token);
        if !direct_from(delivery, delivery.sender_id.as_deref()) {
            return OwnerReply::NotOne;
        }
        let Some((reference, rest)) =
            text::parse_answer(delivery.text.as_deref().unwrap_or_default())
        else {
            return OwnerReply::NotOne;
        };
        // Only a reply to a question this session asked is an answer; any
        // other `answer q…` is an ordinary message.
        if !self.store.read(settings::on) || !known(&reference, registration) {
            return OwnerReply::NotOne;
        }
        if self.store.read(|store| store.was_injected(&delivery.id)) {
            return OwnerReply::Settled(format!("question {reference} reply already handled"));
        }
        let Ok(permit) = self.incumbent_admission(registration) else {
            return OwnerReply::Unsaved;
        };
        let checked = match check(
            &reference,
            registration,
            delivery.sender_id.as_deref(),
            &rest,
        ) {
            Ok(checked) => checked,
            Err(Unchecked::Unknown) => return OwnerReply::NotOne,
            Err(Unchecked::Delivering) => return OwnerReply::Unsaved,
            Err(Unchecked::Refused(refusal)) => {
                let refused = self.refuse_reply(delivery, token, &refusal).await;
                // A late reply may be what closed it: the session hears too.
                self.expire_question(&reference).await;
                return refused;
            }
        };
        let delivered = format!(
            "Answer to question {reference} delivered to @{}.",
            checked.agent
        );
        match &checked.via {
            // A spawned agent whose process ended cannot take it: the
            // question closes, and the inbox is told.
            Via::Session if self.spawned_process_alive(registration).await == Some(false) => {
                if let Some(record) = records().get_mut(&reference) {
                    record.state = State::Expired;
                    record.notified = true;
                }
                let refusal = format!(
                    "Question {reference} is closed: @{} has ended.",
                    checked.agent
                );
                self.refuse_reply(delivery, token, &refusal).await
            }
            Via::Session => {
                let line = text::answer_line(&reference, &checked.questions, &checked.answers);
                match self
                    .deliver_session_text(registration, delivery, line, InputSource::Requester)
                    .await
                {
                    // Not taken: a spawned Claude in its turn or waiting on a
                    // request writes nothing (`WaitingForTurn`). Not
                    // acknowledged, so the same reply is read again.
                    InjectOutcome::Retry(_)
                    | InjectOutcome::Waiting(_)
                    | InjectOutcome::WaitingForTurn(_) => {
                        self.reopen_question(&reference).await;
                        OwnerReply::Unsaved
                    }
                    InjectOutcome::Refused(why) => {
                        self.reopen_question(&reference).await;
                        let refusal =
                            format!("The answer to question {reference} was not delivered: {why}");
                        self.refuse_reply(delivery, token, &refusal).await
                    }
                    // It may have arrived: never typed again, and the inbox
                    // is told it may not have.
                    InjectOutcome::InDoubt(why) => {
                        let unsure = format!(
                            "The answer to question {reference} may not have reached @{}: {why}. \
It is not sent again.",
                            checked.agent
                        );
                        self.answered(&reference, delivery, token, &unsure).await
                    }
                    InjectOutcome::Delivered => {
                        self.answered(&reference, delivery, token, &delivered).await
                    }
                    // Queued in the session (a Devin session's hooks drain
                    // it at its next turn): it is kept, never typed again,
                    // and the inbox is not told it arrived.
                    InjectOutcome::Accepted(_) => {
                        let queued = format!(
                            "Answer to question {reference} is queued for @{}: it reaches the \
session at its next turn.",
                            checked.agent
                        );
                        self.answered(&reference, delivery, token, &queued).await
                    }
                }
            }
            Via::OpenCode { request } => {
                // The organization's hold on the inbox's messages holds its
                // answer too, as it holds one typed into a session: read
                // again once it is let through.
                if self.organization_now_holds(registration, delivery) {
                    self.reopen_question(&reference).await;
                    return OwnerReply::Unsaved;
                }
                // A structured answer takes the sender's text as written:
                // only escapes and control characters come out.
                let structured =
                    text::parse_structured_answer(delivery.text.as_deref().unwrap_or_default())
                        .and_then(|(_, rest)| {
                            text::resolve_structured(&checked.questions, &rest).ok()
                        })
                        .unwrap_or_else(|| checked.answers.clone());
                // One attempt: OpenCode takes it, or the question stays open
                // in its own dialog and the inbox is told.
                let answers: Value = structured
                    .iter()
                    .map(|answer| json!(answer.values))
                    .collect();
                let (injector, held, request) = (
                    self.plugins.injector.clone(),
                    registration.clone(),
                    request.clone(),
                );
                use crate::relay::opencode_existing::ReplyOutcome;
                let epoch = self.claude_delivery.hold_epoch();
                let replied = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    injector.opencode_reply(&held, &request, &answers, &|| epoch.unchanged())
                })
                .await
                .unwrap_or(ReplyOutcome::Unknown);
                let agent = &checked.agent;
                match replied {
                    ReplyOutcome::Taken => {
                        self.answered(&reference, delivery, token, &delivered).await
                    }
                    // It may have landed: kept answered, never sent again.
                    ReplyOutcome::Unknown => {
                        let unsure = format!(
                            "The answer to question {reference} may have reached @{agent}'s \
session: OpenCode did not confirm it. It is not sent again."
                        );
                        self.answered(&reference, delivery, token, &unsure).await
                    }
                    // The policy changed while the reply was checked: read
                    // again, and held if a hold began.
                    ReplyOutcome::Held => {
                        self.reopen_question(&reference).await;
                        OwnerReply::Unsaved
                    }
                    ReplyOutcome::NoLongerPending => {
                        close_in_session(&reference);
                        self.refuse_reply(delivery, token, &closed_in_session(&reference))
                            .await
                    }
                    ReplyOutcome::Refused | ReplyOutcome::Unavailable => {
                        if let Some(record) = records().get_mut(&reference) {
                            record.state = State::Expired;
                            record.notified = true;
                        }
                        let why = if replied == ReplyOutcome::Refused {
                            "OpenCode did not take it"
                        } else {
                            "its OpenCode server could not be reached"
                        };
                        let refusal = format!(
                            "The answer to question {reference} was not delivered to @{agent}: \
{why}. It is still open in the session: answer it there."
                        );
                        self.refuse_reply(delivery, token, &refusal).await
                    }
                }
            }
            Via::Codex { request } => {
                // The answer is the request's result first, and the reply
                // recorded handled only after: a record that could not be
                // saved never leaves a reply handled that Codex never had.
                let value = codex_answer(&checked.questions, &checked.answers);
                match drive::answer_question(&registration.target.id, request, value) {
                    ReplyResult::Answered => {
                        self.answered(&reference, delivery, token, &delivered).await
                    }
                    _ => {
                        if let Some(record) = records().get_mut(&reference) {
                            record.state = State::Expired;
                            record.notified = true;
                        }
                        let refusal = format!(
                            "Question {reference} expired; @{} continued without it.",
                            checked.agent
                        );
                        self.refuse_reply(delivery, token, &refusal).await
                    }
                }
            }
        }
    }

    /// Settles `reference`, whose answer reached the session (or may have),
    /// records the reply handled, and tells the inbox `told`. When the
    /// record cannot be saved the reply is left unacknowledged: its
    /// redelivery finds it handled in memory and is acknowledged then. The
    /// inbox is told either way; its reply is sent once by its key.
    async fn answered(
        &self,
        reference: &str,
        delivery: &Delivery,
        token: (&str, &Secret),
        told: &str,
    ) -> OwnerReply {
        settle(reference);
        let saved = self
            .store
            .remember(|store| store.record_injected(&delivery.id))
            .is_ok();
        self.reply_to_sender(delivery, token, told).await;
        if !saved {
            return OwnerReply::Unsaved;
        }
        OwnerReply::Settled(format!("question {reference} answered"))
    }

    async fn refuse_reply(
        &self,
        delivery: &Delivery,
        token: (&str, &Secret),
        refusal: &str,
    ) -> OwnerReply {
        if self
            .store
            .remember(|store| store.record_injected(&delivery.id))
            .is_err()
        {
            return OwnerReply::Unsaved;
        }
        self.reply_to_sender(delivery, token, refusal).await;
        OwnerReply::Settled(format!("question reply refused: {refusal}"))
    }

    /// Opens `reference` again after an answer that was not delivered,
    /// expiring it when the timer passed while it was being delivered.
    async fn reopen_question(&self, reference: &str) {
        if reopen(reference) {
            self.expire_question(reference).await;
        }
    }

    /// Tells a reply's sender what became of it, once: by its exact address,
    /// or by name only while that name is still the sender's agent id, so a
    /// renamed or reused name never receives it.
    async fn reply_to_sender(
        &self,
        delivery: &Delivery,
        (base, token): (&str, &Secret),
        text: &str,
    ) {
        let Some(endpoint) = sender_endpoint(delivery, (base, token)).await else {
            return;
        };
        let _ = client::send_dm(
            base,
            token,
            &endpoint,
            text,
            Some(format!("question-reply-{}", delivery.id)),
        )
        .await;
    }

    /// Closes `reference` when it is still open past its expiry; a session
    /// still running whose question a hook refused (`Via::Session`) is told
    /// to continue without it. A spawned Codex's request expires in the
    /// drive, to no answers.
    pub(crate) async fn expire_question(&self, reference: &str) {
        let Some((target, via)) = expire(reference) else {
            return;
        };
        crate::relay::diagnostics::write(format_args!("question {reference} expired"));
        if via != Via::Session {
            return;
        }
        match self.arc() {
            // A session that cannot take it yet (a spawned agent in its
            // turn) is told once it can, for as long as it is remembered.
            Some(core) => {
                let reference = reference.to_string();
                tokio::spawn(async move {
                    let until = Instant::now() + NOTICE_FOR;
                    while !core.tell_expired(&target, &reference).await && Instant::now() < until {
                        tokio::time::sleep(NOTICE_RETRY).await;
                    }
                });
            }
            None => {
                self.tell_expired(&target, reference).await;
            }
        }
    }

    /// Tells `target`'s session that `reference` expired: false only when
    /// the session is running and could not take it yet. A session that has
    /// ended (a spawned agent's process gone, or one the directory no longer
    /// finds) is not told.
    async fn tell_expired(&self, target: &Target, reference: &str) -> bool {
        let Some(registration) = self
            .store
            .read(|store| store.registration_for(target).cloned())
        else {
            return true;
        };
        if !self.question_session_running(&registration).await {
            return true;
        }
        let id = format!("question-expired-{reference}");
        let delivery = Delivery {
            id: id.clone(),
            message_id: id,
            reason: Some("dm".into()),
            ..Delivery::default()
        };
        !matches!(
            self.deliver_session_text(
                &registration,
                &delivery,
                text::expired_line(reference),
                InputSource::Requester,
            )
            .await,
            InjectOutcome::Retry(_) | InjectOutcome::Waiting(_) | InjectOutcome::WaitingForTurn(_)
        )
    }

    /// Whether `registration`'s session is still running: a spawned
    /// agent's own process, whatever its harness, or else a session the
    /// directory still finds.
    async fn question_session_running(&self, registration: &Registration) -> bool {
        if let Some(alive) = self.spawned_process_alive(registration).await {
            return alive;
        }
        let (sessions, target) = (self.plugins.sessions.clone(), registration.target.clone());
        tokio::task::spawn_blocking(move || sessions.find_session(&target).is_some())
            .await
            .unwrap_or(false)
    }
}

impl Core {
    /// Whether an answer typed into `registration`'s session can reach it:
    /// a Devin session while Agent Relay's Devin delivery hooks are on (they
    /// carry it in) or while the ACP host this computer spawned it under
    /// still runs (it types the answer in), an already-open Grok session
    /// only while Grok lists it.
    /// Every other session takes its answer as it takes any message.
    async fn answer_reaches(&self, registration: &Registration) -> bool {
        match registration.target.kind {
            // Devin's delivery hooks drain the answer; a Devin this
            // computer spawned is answered through its ACP host instead,
            // only while the spawner still finds that host running.
            crate::relay::store::SessionKind::Devin => {
                self.settings().get(crate::relay::devin::SETTING) != Some(&Value::Bool(false))
                    || self.spawned_process_alive(registration).await == Some(true)
            }
            // Pi and omp take an answer through the extension's live
            // binding, which the directory finds only while it holds.
            crate::relay::store::SessionKind::Pi
            | crate::relay::store::SessionKind::Omp
            | crate::relay::store::SessionKind::GrokOpen => {
                let (sessions, target) =
                    (self.plugins.sessions.clone(), registration.target.clone());
                tokio::task::spawn_blocking(move || sessions.find_session(&target).is_some())
                    .await
                    .unwrap_or(false)
            }
            _ => true,
        }
    }

    /// Whether a spawned agent's own process still runs, by the spawner
    /// that started it; `None` for a session with no process of its own (a
    /// person's session, or a spawned Codex thread in Codex's daemon).
    async fn spawned_process_alive(&self, registration: &Registration) -> Option<bool> {
        let process = registration
            .spawn
            .as_ref()
            .and_then(|spawn| spawn.process)?;
        let (spawner, target) = (self.plugins.spawner.clone(), registration.target.clone());
        Some(
            tokio::task::spawn_blocking(move || spawner.alive(&target, Some(&process)))
                .await
                .unwrap_or(true),
        )
    }
}

/// Where a reply to `delivery`'s sender goes: its exact `agent@machine`
/// address, or its name when looking the name up still finds the sender's
/// immutable agent id.
async fn sender_endpoint(delivery: &Delivery, (base, token): (&str, &Secret)) -> Option<Endpoint> {
    if let Some(address) = delivery
        .sender_address
        .as_deref()
        .filter(|address| !address.is_empty())
    {
        return Some(Endpoint::Address(address.to_string()));
    }
    let (name, id) = (delivery.sender.as_deref()?, delivery.sender_id.as_deref()?);
    let http = sdk_gaps::http(base, token).ok()?;
    let agent = sdk_gaps::get_agent(&http, name).await.ok()??;
    (agent["id"].as_str() == Some(id)).then(|| Endpoint::Name(name.to_string()))
}

mod inbox_transport;

#[cfg(test)]
pub(crate) mod tests;
