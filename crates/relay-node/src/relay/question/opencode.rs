//! Polling managed OpenCode sessions for pending questions and tracking which
//! requests have already been offered.

use super::records::{records, State, Via, ROUTE_LIMIT};
use super::{settings, text, Asked, Escalation};
use crate::relay::daemon::Core;
use crate::relay::store::{Registration, Target};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// How many managed OpenCode sessions are read at once.
const OPENCODE_POLL_AT_ONCE: usize = 4;

/// How often a managed OpenCode session's pending questions are read.
const OPENCODE_POLL: Duration = Duration::from_secs(2);

/// The file a core keeps the OpenCode questions it already tried in, by
/// session and request id, with when (milliseconds since the epoch): each
/// is offered to the inbox once, whatever came of it, across a restart too.
pub(in crate::relay::question) const OPENCODE_TRIED_FILE: &str = "opencode-questions-tried.json";

/// The most tried OpenCode questions kept.
const OPENCODE_TRIED_KEPT: usize = 1024;

pub(in crate::relay::question) fn now_ms() -> u64 {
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
pub(in crate::relay::question) fn closed_in_session(reference: &str) -> String {
    format!(
        "Question {reference} is no longer open in the session: it was answered or dismissed \
there."
    )
}

/// Closes `reference` as closed in its own session.
pub(in crate::relay::question) fn close_in_session(reference: &str) {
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
pub(in crate::relay::question) fn close_answered_in_session(
    target: &Target,
    pending: Option<(&str, &[String], (Instant, i64))>,
) {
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

impl Core {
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
        let outcome = tokio::task::spawn_blocking(move || {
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
        let spawned = registration.spawn.is_some();
        let registration = registration.clone();
        let (injector, held) = (self.plugins.injector.clone(), registration.clone());
        let read_at = (Instant::now(), crate::relay::state::now_ms());
        let Some(pending) = tokio::task::spawn_blocking(move || injector.opencode_questions(&held))
            .await
            .ok()
            .flatten()
        else {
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
            // A core stopping sends nothing more.
            if self.stopping() {
                return;
            }
            self.handle_opencode_request(&registration, request, id, on, spawned, read_at)
                .await;
        }
    }

    async fn handle_opencode_request(
        &self,
        registration: &Registration,
        request: &Value,
        id: &str,
        on: bool,
        spawned: bool,
        read_at: (Instant, i64),
    ) {
        if !on {
            if spawned {
                self.answer_opencode_unasked(registration, request, "question escalation is off")
                    .await;
            }
            return;
        }
        let key = format!("{}:{id}", registration.target.key());
        let tried = self.config.app_data_dir.join(OPENCODE_TRIED_FILE);
        if opencode_mark_tried(&tried, &key) {
            // Offered before. A spawned agent's question no longer with
            // the inbox (expired, or offered before a restart, which
            // forgot it) would wait for ever.
            if spawned && !opencode_with_inbox(&registration.target, id) {
                self.answer_opencode_unasked(registration, request, "no longer with the inbox")
                    .await;
            }
            return;
        }
        let Some(questions) = text::opencode_questions(request) else {
            if spawned {
                self.answer_opencode_unasked(registration, request, "it could not be read")
                    .await;
            }
            return;
        };
        self.escalate_opencode_request(registration, request, id, questions, spawned, read_at)
            .await;
    }

    async fn escalate_opencode_request(
        &self,
        registration: &Registration,
        request: &Value,
        id: &str,
        questions: Vec<text::Question>,
        spawned: bool,
        read_at: (Instant, i64),
    ) {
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
            .escalate_question_within(registration, asked, ROUTE_LIMIT)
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
                    self.answer_opencode_unasked(registration, request, "it was not sent")
                        .await;
                }
            }
            Escalation::Off if spawned => {
                self.answer_opencode_unasked(registration, request, "it was not sent")
                    .await;
            }
            Escalation::Sent { reference, .. } => {
                if let Some(record) = records().get_mut(&reference).filter(|r| {
                    r.target == registration.target
                        && r.agent_id == registration.agent_id
                        && matches!(&r.via, Via::OpenCode { request } if request == id)
                }) {
                    record.confirmed = Some(read_at);
                }
            }
            Escalation::Off => {}
        }
    }
}
