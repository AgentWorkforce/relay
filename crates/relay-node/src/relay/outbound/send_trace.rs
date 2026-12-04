//! One diagnostic line for every send through the session socket
//! (`POST /send`), so support can trace a send a session says it made
//! (#2289): a hash of its idempotency key, the message id or the failure code,
//! the recipient, the total time and each stage's time. Never the text. The
//! line goes to the core's diagnostic log (`relay::diagnostics`, `core.log`).
//!
//! A send also has a deadline (`DEADLINE`), well under the session socket
//! client's own wait (`cli::SOCKET_TIMEOUT`) and Codex's 300 s tool-call
//! limit: past it the caller is told the send's state instead of waiting on.

use super::OutboundError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long one send may take, from the request to its receipt. The probe's
/// socket client waits 60 s (`cli::SOCKET_TIMEOUT`): answering first means
/// the caller learns whether anything was sent, instead of a client timeout
/// that cannot say.
pub(crate) const DEADLINE: Duration = Duration::from_secs(45);

/// The deadline for a send under `key`: [`DEADLINE`], except that a
/// `cfg(test)` test may shorten it for its own keys only.
pub(crate) fn deadline_for(key: Option<&str>) -> Duration {
    #[cfg(test)]
    if let Some(deadline) = key.and_then(|key| {
        TEST_DEADLINES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .copied()
    }) {
        return deadline;
    }
    let _ = key;
    DEADLINE
}

#[cfg(test)]
static TEST_DEADLINES: std::sync::LazyLock<Mutex<std::collections::HashMap<String, Duration>>> =
    std::sync::LazyLock::new(Mutex::default);

/// Tests only: sends under `key` run out of time after `deadline`.
#[cfg(test)]
pub(crate) fn set_test_deadline(key: &str, deadline: Duration) {
    TEST_DEADLINES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.to_string(), deadline);
}

// Exact-key test-only expiry. Arrival and expiry are separate events;
// production still uses the unchanged outer Tokio deadline.
#[cfg(test)]
struct ControlledExpiry(tokio::sync::watch::Sender<bool>);
#[cfg(test)]
impl ControlledExpiry {
    fn new() -> Self {
        Self(tokio::sync::watch::channel(false).0)
    }
    fn expire(&self) {
        self.0.send_replace(true);
    }
    async fn wait(&self) {
        let mut state = self.0.subscribe();
        if *state.borrow() {
            return;
        }
        while state.changed().await.is_ok() {
            if *state.borrow_and_update() {
                return;
            }
        }
    }
}
#[cfg(test)]
static CONTROLLED_EXPIRIES: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, Arc<ControlledExpiry>>>,
> = std::sync::LazyLock::new(Mutex::default);
#[cfg(test)]
pub(crate) struct TestExpiry(String, Arc<ControlledExpiry>);
#[cfg(test)]
impl TestExpiry {
    pub(crate) fn expire(&self) {
        self.1.expire();
    }
}
#[cfg(test)]
impl Drop for TestExpiry {
    fn drop(&mut self) {
        self.1.expire();
        let mut active = CONTROLLED_EXPIRIES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if active
            .get(&self.0)
            .is_some_and(|state| Arc::ptr_eq(state, &self.1))
        {
            active.remove(&self.0);
        }
    }
}
#[cfg(test)]
pub(crate) fn control_test_expiry(key: &str) -> TestExpiry {
    let state = Arc::new(ControlledExpiry::new());
    let mut active = CONTROLLED_EXPIRIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(
        !active.contains_key(key),
        "duplicate controlled deadline key"
    );
    active.insert(key.into(), state.clone());
    TestExpiry(key.into(), state)
}

/// A copied absolute admission boundary, independent of whether the caller
/// has polled its Tokio timeout or dropped its future yet. Already-admitted
/// work keeps its owner and is never cancelled by this timestamp.
#[derive(Clone)]
pub(super) struct AdmissionDeadline {
    at: Instant,
    #[cfg(test)]
    controlled: Option<Arc<ControlledExpiry>>,
}
impl AdmissionDeadline {
    fn new(started: Instant, duration: Duration, key: Option<&str>) -> Self {
        let _ = key;
        Self {
            at: started.checked_add(duration).unwrap_or(started),
            #[cfg(test)]
            controlled: key.and_then(|key| {
                CONTROLLED_EXPIRIES
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(key)
                    .cloned()
            }),
        }
    }
    pub(super) fn live(&self) -> bool {
        #[cfg(test)]
        if self.controlled.as_ref().is_some_and(|c| *c.0.borrow()) {
            return false;
        }
        Instant::now() < self.at
    }
    pub(super) fn expired_error(&self, keyed: bool) -> OutboundError {
        if keyed {
            super::ordinary_uncertain_error(true)
        } else {
            OutboundError::new(504,"send_timed_out",
            "The request deadline elapsed before send admission. This attempt did not start a send.")
        }
    }
}
pub(super) fn admission_deadline() -> AdmissionDeadline {
    Trace::capture()
        .map(|trace| trace.admission_deadline())
        .unwrap_or_else(|| AdmissionDeadline::new(Instant::now(), DEADLINE, None))
}

/// Where a send is, in order. A send that never got further than
/// `Accepting` or `Uploading` sent nothing; one that reached `Writing` may
/// have been sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    /// Identifying the caller and checking the request.
    Accepting,
    /// Uploading its files.
    Uploading,
    /// Writing the message to Relaycast.
    Writing,
    /// Reading the answer: the message id, or why the recipient is unknown.
    Receipt,
}

#[derive(Default)]
struct Marks {
    admission_deadline: Option<AdmissionDeadline>,
    /// When each stage after `Accepting` began.
    stages: Vec<(Stage, Instant)>,
    /// `@name`, `name@machine` or `#channel`.
    recipient: Option<String>,
    /// Recovery identity for a generated fallback or a recorded caller retry.
    retry_key: Option<String>,
    retry_key_generated: bool,
    /// Positive constructor/prewrite result for this generated attempt only.
    /// Keep its digest in diagnostics while preserving the definite refusal.
    retry_known_unwritten: bool,
    /// Relaycast's refusal of the write, known before the send went on to
    /// explain it (`refused`).
    refused: Option<OutboundError>,
    /// An earlier attempt under this `Idempotency-Key` may already have been
    /// accepted (`earlier_attempt`): running out of time before writing
    /// says nothing about that one.
    earlier_attempt: bool,
    /// Fresh ordinary admission won before request cancellation. Its retained
    /// owner may finish the initial send even before HTTP has started.
    retained_dispatch: bool,
}

/// A send being traced. Cheap to clone: the clones share their marks.
#[derive(Clone)]
pub(crate) struct Trace {
    started: Instant,
    /// The caller's `Idempotency-Key`.
    key: Option<String>,
    marks: Arc<Mutex<Marks>>,
}

tokio::task_local! {
    static TRACE: Trace;
}

impl Trace {
    /// From its first moment, a keyed send may retry an operation an
    /// earlier attempt already sent, until its admission says otherwise
    /// (`earlier_attempt`).
    pub(crate) fn start(key: Option<&str>) -> Trace {
        Trace {
            started: Instant::now(),
            key: key.map(str::to_string),
            marks: Arc::new(Mutex::new(Marks {
                earlier_attempt: key.is_some(),
                ..Marks::default()
            })),
        }
    }

    /// Runs `send` with this trace as the one `mark`, `recipient` and
    /// `retry_key` note on, under `DEADLINE`; logs the outcome and returns
    /// it.
    pub(crate) async fn run(
        self,
        deadline: Duration,
        send: impl Future<Output = Result<Value, OutboundError>>,
    ) -> Result<Value, OutboundError> {
        self.marks().admission_deadline = Some(AdmissionDeadline::new(
            self.started,
            deadline,
            self.key.as_deref(),
        ));
        // The test expiry wrapper owns and pins its input. Keep that input
        // indirect so its extra state machine does not embed the full send
        // future again on debug test threads. Drop still owns the same send.
        #[cfg(test)]
        let send = Box::pin(send);
        #[cfg(test)]
        let send = {
            let controlled = self.key.as_ref().and_then(|key| {
                CONTROLLED_EXPIRIES
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(key)
                    .cloned()
            });
            let trace = self.clone();
            async move {
                if let Some(controlled) = controlled {
                    // Match timeout's cancellation edge: dispose of the
                    // losing send (and its RequestGuard) before observing marks.
                    let outcome = {
                        tokio::pin!(send);
                        tokio::select! {
                            result = &mut send => Some(result),
                            _ = controlled.wait() => None,
                        }
                    };
                    outcome.unwrap_or_else(|| Err(trace.timed_out(deadline)))
                } else {
                    send.await
                }
            }
        };
        let outcome = match TRACE
            .scope(self.clone(), tokio::time::timeout(deadline, send))
            .await
        {
            Ok(outcome) => outcome,
            Err(_) => Err(self.timed_out(deadline)),
        };
        emit(self.line(&outcome, Instant::now()));
        outcome
    }

    pub(super) fn capture() -> Option<Self> {
        TRACE.try_with(Clone::clone).ok()
    }

    pub(super) fn admission_deadline(&self) -> AdmissionDeadline {
        self.marks().admission_deadline.clone().unwrap_or_else(|| {
            AdmissionDeadline::new(
                self.started,
                deadline_for(self.key.as_deref()),
                self.key.as_deref(),
            )
        })
    }

    pub(super) fn admit_retained(&self) {
        self.marks().retained_dispatch = true;
    }

    pub(super) fn writing(&self) {
        self.marks().stages.push((Stage::Writing, Instant::now()));
    }

    fn marks(&self) -> std::sync::MutexGuard<'_, Marks> {
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stage(&self) -> Stage {
        self.marks()
            .stages
            .last()
            .map_or(Stage::Accepting, |(stage, _)| *stage)
    }

    /// What the caller is told when the send ran out of time: Relaycast's
    /// refusal, when it refused the write and only explaining it took too
    /// long. If this attempt never began writing to Relaycast, this attempt
    /// sent nothing, but a keyed operation may still have been sent by an
    /// earlier attempt under its key (`earlier_attempt`): then it is in
    /// doubt. A prewrite no-send answer also requires that no retained
    /// owner can still dispatch: keyless admitted work can outlive this wait.
    /// A recorded current refusal establishes nothing about an earlier keyed
    /// attempt. Otherwise the outcome is uncertain and the original key and
    /// exact operation must be preserved for any retry.
    fn timed_out(&self, deadline: Duration) -> OutboundError {
        // The generated SDK operation can outlive this request's wait. It
        // must remain recoverable even when no SDK error reached this task.
        // A later refusal cannot erase its hidden keyed retry history.
        let generated = {
            let marks = self.marks();
            (!marks.retry_known_unwritten)
                .then(|| {
                    marks
                        .retry_key
                        .clone()
                        .map(|key| (key, marks.retry_key_generated))
                })
                .flatten()
        };
        if let Some((key, generated)) = generated {
            let seconds = deadline.as_secs();
            let evidence = if generated {
                "The generated ordinary retry may have been accepted."
            } else {
                "An earlier recorded ordinary attempt with this caller-supplied key may have been accepted."
            };
            return OutboundError::new(504, "send_in_doubt", format!(
                "Agent Relay did not finish within {seconds} seconds. {evidence} Idempotency-Key: {key}\nRetry only with this exact key, recipient, parent and text on the same ordinary route/mode to recover its outcome; do not start a new unkeyed send. Preserve the complete original request, including the same files/attachments."
            ));
        }
        let (refused, earlier_refusal) = {
            let marks = self.marks();
            // This refusal describes only the current write, not an earlier
            // possible acceptance under this caller's original key.
            if marks.earlier_attempt {
                (None, marks.refused.is_some())
            } else {
                (marks.refused.clone(), false)
            }
        };
        if let Some(refused) = refused {
            return refused;
        }
        let seconds = deadline.as_secs();
        if earlier_refusal {
            return OutboundError::new(504, "send_in_doubt", format!(
                "Agent Relay could not finish within {seconds} seconds. This attempt's write was refused, but an earlier attempt with this Idempotency-Key may have delivered. Preserve the same key, recipient, parent and text on the same route/mode for any retry; earlier delivery remains uncertain."
            ));
        }
        if self.marks().retained_dispatch {
            let retry = if self.key.is_some() {
                "Preserve the same key and inspect the conversation before any retry."
            } else {
                "Inspect the conversation and confirm its result before deciding whether to send again; this request had no idempotency key."
            };
            return OutboundError::new(
                504,
                "send_in_doubt",
                format!(
                    "Agent Relay did not finish within {seconds} seconds. This send was admitted while the request was live and its result is still settling; it may be delivered. {retry}"
                ),
            );
        }
        if self.stage() < Stage::Writing && self.marks().earlier_attempt {
            return OutboundError::new(
                504,
                "send_in_doubt",
                format!(
                    "Agent Relay could not finish within {seconds} seconds. An earlier attempt with this Idempotency-Key may already have been sent. Preserve the same key for any retry; earlier delivery remains uncertain, and a protected receipt may not exist."
                ),
            );
        }
        if self.stage() >= Stage::Writing {
            OutboundError::new(
                504,
                "send_in_doubt",
                format!(
                    "Agent Relay did not get Relaycast's answer within {seconds} seconds: the message may have been sent. Check the conversation before sending it again; with the same Idempotency-Key it is sent at most once."
                ),
            )
        } else {
            OutboundError::new(
                504,
                "send_timed_out",
                format!(
                    "Agent Relay could not send within {seconds} seconds, and nothing was sent. Try again."
                ),
            )
        }
    }

    /// The diagnostic line for `outcome`, the send having ended at `now`.
    fn line(&self, outcome: &Result<Value, OutboundError>, now: Instant) -> String {
        let marks = self.marks();
        let millis = |from: Instant, to: Instant| to.saturating_duration_since(from).as_millis();
        // Each stage runs until the next one begins, or until the end.
        let mut stages = Vec::new();
        let mut from = (Stage::Accepting, self.started);
        for (stage, when) in marks.stages.iter().copied() {
            stages.push(format!("{}_ms={}", name(from.0), millis(from.1, when)));
            from = (stage, when);
        }
        stages.push(format!("{}_ms={}", name(from.0), millis(from.1, now)));
        let result = match outcome {
            Ok(answer) => format!(
                "outcome=sent message_id={}",
                answer["message_id"].as_str().unwrap_or("none")
            ),
            Err(error) => format!("outcome=failed code={} status={}", error.code, error.status),
        };
        let mut line = format!(
            "[send] idempotency={} to={} {result} total_ms={} {}",
            hashed(self.key.as_deref()),
            escaped(marks.recipient.as_deref().unwrap_or("none")),
            millis(self.started, now),
            stages.join(" "),
        );
        if let Some(retry) = &marks.retry_key {
            line.push_str(&format!(" retry_idempotency={}", hashed(Some(retry))));
        }
        line
    }
}

/// How many lines may wait for the writer before new ones are dropped.
const BACKLOG: usize = 256;

/// Hands `line` to the diagnostic log's writer thread and returns at once:
/// a send's answer never waits on stderr or `core.log` (a full stderr pipe
/// blocks a write). Past `BACKLOG` waiting lines, the line is dropped.
fn emit(line: String) {
    static WRITER: std::sync::OnceLock<Option<std::sync::mpsc::SyncSender<String>>> =
        std::sync::OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::sync_channel::<String>(BACKLOG);
        std::thread::Builder::new()
            .name("send-trace-log".into())
            .spawn(move || {
                for line in receive {
                    crate::relay::diagnostics::write(format_args!("{line}"));
                }
            })
            .ok()
            .map(|_| send)
    });
    if let Some(writer) = writer {
        let _ = writer.try_send(line);
    }
}

/// `value` with each control character written as a `\u{..}` escape, so a
/// recipient cannot put terminal controls into the log.
fn escaped(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_control() {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn name(stage: Stage) -> &'static str {
    match stage {
        Stage::Accepting => "accept",
        Stage::Uploading => "upload",
        Stage::Writing => "write",
        Stage::Receipt => "receipt",
    }
}

/// An idempotency key as support can match it: the first 16 hex digits of
/// its SHA-256, so the key itself never reaches a log.
fn hashed(key: Option<&str>) -> String {
    match key {
        Some(key) => {
            let digest = Sha256::digest(key.as_bytes());
            let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
            format!("sha256:{hex}")
        }
        None => "none".into(),
    }
}

/// The send under way has begun `stage`. Outside a traced send, nothing.
pub(crate) fn mark(stage: Stage) {
    let _ = TRACE.try_with(|trace| trace.marks().stages.push((stage, Instant::now())));
}

/// The send under way goes to `recipient`.
pub(crate) fn recipient(recipient: &str) {
    let _ = TRACE.try_with(|trace| trace.marks().recipient = Some(recipient.to_string()));
}

/// Whether an earlier attempt of the send under way, under the same
/// `Idempotency-Key`, may already have been accepted (a keyed request until
/// its admission rules that out; a journaled protected operation).
pub(crate) fn earlier_attempt(possible: bool) {
    let _ = TRACE.try_with(|trace| trace.marks().earlier_attempt = possible);
}

/// The send under way was retried with `key`, which it generated.
pub(crate) fn retry_key(key: &str) {
    let _ = TRACE.try_with(|trace| {
        let mut marks = trace.marks();
        marks.retry_key = Some(key.to_string());
        marks.retry_key_generated = true;
        marks.retry_known_unwritten = false;
    });
}

/// Preserve the exact original caller key without calling it generated.
/// This records possible older ordinary delivery, never a new acceptance.
pub(crate) fn ordinary_retry_key(key: &str) {
    let _ = TRACE.try_with(|trace| {
        let mut marks = trace.marks();
        marks.retry_key = Some(key.into());
        marks.retry_key_generated = false;
        marks.retry_known_unwritten = false;
        marks.earlier_attempt = true;
    });
}

/// Only the generated call's positively established constructor/prewrite
/// failure can use this. A final HTTP error or unreadable receipt cannot.
pub(crate) fn retry_not_written(error: &OutboundError) {
    let _ = TRACE.try_with(|trace| {
        let mut marks = trace.marks();
        marks.retry_known_unwritten = true;
        marks.refused = Some(error.clone());
    });
}

/// Relaycast refused the send under way with `error`, before the send went
/// on to explain it (an unknown recipient's candidates): should the
/// explanation run out of time, the caller still learns nothing was sent.
pub(crate) fn refused(error: &OutboundError) {
    let _ = TRACE.try_with(|trace| trace.marks().refused = Some(error.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn trace_at(stages: &[(Stage, u64)]) -> (Trace, Instant) {
        let trace = Trace::start(Some("probe-send-v1-abc"));
        let started = trace.started;
        {
            let mut marks = trace.marks();
            for (stage, at) in stages {
                marks
                    .stages
                    .push((*stage, started + Duration::from_millis(*at)));
            }
            marks.recipient = Some("alice@laptop".into());
        }
        (trace, started)
    }

    #[test]
    fn a_sent_message_is_logged_with_its_id_and_each_stage() {
        let (trace, started) = trace_at(&[
            (Stage::Uploading, 10),
            (Stage::Writing, 30),
            (Stage::Receipt, 130),
        ]);
        let line = trace.line(
            &Ok(json!({"message_id": "252146838325899264"})),
            started + Duration::from_millis(135),
        );
        assert_eq!(
            line,
            format!(
                "[send] idempotency={} to=alice@laptop outcome=sent message_id=252146838325899264 \
                 total_ms=135 accept_ms=10 upload_ms=20 write_ms=100 receipt_ms=5",
                hashed(Some("probe-send-v1-abc"))
            )
        );
        assert!(!line.contains("probe-send-v1-abc"), "never the key itself");
    }

    #[test]
    fn a_failure_is_logged_with_its_code_and_the_stage_it_stopped_in() {
        let (trace, started) = trace_at(&[(Stage::Uploading, 5)]);
        let line = trace.line(
            &Err(OutboundError::new(429, "rate_limited", "wait")),
            started + Duration::from_millis(7),
        );
        assert!(
            line.contains("outcome=failed code=rate_limited status=429"),
            "{line}"
        );
        assert!(line.ends_with("accept_ms=5 upload_ms=2"), "{line}");
        assert_eq!(hashed(None), "none");
    }

    // #2289: a send that runs out of time says whether anything was sent.
    #[test]
    fn running_out_of_time_says_whether_the_message_may_have_been_sent() {
        let (before, _) = trace_at(&[(Stage::Uploading, 5)]);
        // A keyed request starts uncertain until admission proves a fresh
        // protected operation; ordinary keys have no such durable evidence.
        assert!(before.marks().earlier_attempt);
        before.marks().earlier_attempt = false;
        assert_eq!(before.timed_out(DEADLINE).code, "send_timed_out");
        let unkeyed = Trace::start(None);
        unkeyed
            .marks()
            .stages
            .push((Stage::Uploading, Instant::now()));
        assert!(!unkeyed.marks().earlier_attempt);
        let error = unkeyed.timed_out(DEADLINE);
        assert_eq!(error.code, "send_timed_out");
        assert!(error.message.contains("nothing was sent"));
        // Before writing, but an earlier attempt under the same key may
        // already have been accepted: never "nothing was sent".
        before.marks().earlier_attempt = true;
        let error = before.timed_out(DEADLINE);
        assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
        assert!(!error.message.contains("nothing was sent"));
        assert!(error.message.contains("same key"));
        assert!(error.message.contains("earlier delivery remains uncertain"));
        assert!(!error.message.contains("recover it"));
        let (during, _) = trace_at(&[(Stage::Uploading, 5), (Stage::Writing, 9)]);
        let error = during.timed_out(DEADLINE);
        assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
        assert!(DEADLINE < crate::relay::cli::SOCKET_TIMEOUT);
    }

    // #2294 review: Relaycast refused the write, and only explaining the
    // unknown recipient ran out of time: the caller gets the refusal, not
    // "it may have been sent".
    #[tokio::test]
    async fn a_known_refusal_survives_a_slow_explanation() {
        let refusal = OutboundError::new(404, "agent_not_found", "No agent named bob.");
        let outcome = Trace::start(None)
            .run(Duration::from_millis(20), {
                let refusal = refusal.clone();
                async move {
                    mark(Stage::Writing);
                    mark(Stage::Receipt);
                    refused(&refusal);
                    std::future::pending::<()>().await;
                    unreachable!()
                }
            })
            .await;
        assert_eq!(outcome.unwrap_err(), refusal);
    }

    #[test]
    fn control_characters_in_the_recipient_are_escaped() {
        let (trace, started) = trace_at(&[]);
        trace.marks().recipient = Some("alice\u{1b}[2J".into());
        let line = trace.line(&Ok(json!({})), started);
        assert!(line.contains("to=alice\\u{1b}[2J "), "{line}");
        assert!(!line.contains('\u{1b}'));
        assert_eq!(escaped("bob@laptop"), "bob@laptop");
    }

    #[tokio::test]
    async fn a_send_past_its_deadline_is_answered_and_logged() {
        let trace = Trace::start(None);
        let outcome = trace
            .run(Duration::from_millis(20), async {
                mark(Stage::Writing);
                std::future::pending::<()>().await;
                unreachable!()
            })
            .await;
        assert_eq!(outcome.unwrap_err().code, "send_in_doubt");
    }
    #[test]
    fn retained_keyless_admission_is_uncertain_before_writing() {
        let trace = Trace::start(None);
        assert!(trace.stage() < Stage::Writing);
        assert_eq!(
            trace.timed_out(Duration::from_secs(1)).code,
            "send_timed_out"
        );
        trace.admit_retained();
        assert!(
            trace.stage() < Stage::Writing,
            "not a claim that HTTP began"
        );
        let error = trace.timed_out(Duration::from_secs(1));
        assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
        assert!(error
            .message
            .contains("admitted while the request was live"));
        assert!(!error.message.contains("nothing was sent"));
        assert!(!error.message.contains("Preserve the same key"));
        assert!(error.message.contains("had no idempotency key"));
        let keyed = Trace::start(Some("known-key"));
        keyed.admit_retained();
        let error = keyed.timed_out(Duration::from_secs(1));
        assert!(error.message.contains("Preserve the same key"));
    }
}

#[cfg(test)]
mod generated_deadline_tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn actual_generated_retry_deadline_returns_key_but_diagnostic_keeps_only_digest() {
        for retained in [false, true] {
            let trace = Trace::start(None);
            if retained {
                trace.admit_retained();
            }
            let key = "probe-send-v1-private-trace-fixture";
            let result = trace
                .clone()
                .run(Duration::from_secs(1), async {
                    retry_key(key);
                    mark(Stage::Writing);
                    // A later current-attempt refusal cannot erase a prior
                    // generated operation while its explanation is still pending.
                    refused(&OutboundError::new(
                        404,
                        "agent_not_found",
                        "current attempt refused",
                    ));
                    std::future::pending::<Result<Value, OutboundError>>().await
                })
                .await;
            let error = result.as_ref().unwrap_err();
            assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
            assert!(
                error.message.contains(key)
                    && error.message.contains("same ordinary route/mode")
                    && error.message.contains("recipient, parent and text")
            );
            let line = trace.line(&result, Instant::now());
            assert!(!line.contains(key) && !line.contains("private-trace-fixture"));
            assert!(line.contains(&format!("retry_idempotency={}", hashed(Some(key)))));
        }
    }
    #[tokio::test(start_paused = true)]
    async fn positive_generated_prewrite_result_keeps_definite_refusal_when_deadline_fires() {
        let trace = Trace::start(None);
        let key = "probe-send-v1-never-dispatched-fixture";
        let result = trace
            .clone()
            .run(Duration::from_secs(1), async {
                retry_key(key);
                mark(Stage::Writing);
                retry_not_written(&OutboundError::new(
                    503,
                    "save_failed",
                    "The fallback did not start.",
                ));
                std::future::pending::<Result<Value, OutboundError>>().await
            })
            .await;
        let error = result.as_ref().unwrap_err();
        assert_eq!((error.status, error.code.as_str()), (503, "save_failed"));
        assert!(!error.message.contains(key) && !error.message.contains("may have been accepted"));
        assert!(!trace.line(&result, Instant::now()).contains(key));
    }
}

#[cfg(test)]
mod keyed_refusal_deadline_tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn current_refusal_preserves_earlier_keyed_uncertainty_but_known_fresh_refusal_stays_definite(
    ) {
        for retained in [false, true] {
            for (key, earlier) in [
                (None, false),
                (Some("caller-private-key"), false),
                (Some("caller-private-key"), true),
            ] {
                let trace = Trace::start(key);
                if retained {
                    trace.admit_retained();
                }
                let refusal =
                    OutboundError::new(404, "agent_not_found", "Current recipient refused.");
                let result = trace
                    .clone()
                    .run(Duration::from_secs(1), async {
                        earlier_attempt(earlier);
                        mark(Stage::Writing);
                        mark(Stage::Receipt);
                        refused(&refusal);
                        std::future::pending::<Result<Value, OutboundError>>().await
                    })
                    .await;
                let error = result.as_ref().unwrap_err();
                if earlier {
                    assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
                    assert!(!error.message.contains("nothing was sent"));
                    assert!(error.message.contains("This attempt's write was refused"));
                    assert!(
                        error.message.contains("earlier attempt")
                            && !error.message.contains("result is still settling")
                    );
                    assert!(
                        error.message.contains("same key")
                            || error.message.contains("same Idempotency-Key")
                    );
                } else {
                    assert_eq!(error, &refusal);
                }
                let log = trace.line(&result, Instant::now());
                assert!(
                    !log.contains("caller-private-key")
                        && !log.contains("Current recipient refused")
                );
            }
        }
    }
}

#[cfg(test)]
mod ordinary_retry_source_tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn n45_caller_retry_deadline_keeps_exact_key_without_claiming_it_was_generated() {
        for retained in [false, true] {
            let key = "caller-private-original-key";
            let trace = Trace::start(Some(key));
            if retained {
                trace.admit_retained();
            }
            let result = trace
                .clone()
                .run(Duration::from_secs(1), async {
                    ordinary_retry_key(key);
                    mark(Stage::Receipt);
                    refused(&OutboundError::new(
                        403,
                        "not_a_member",
                        "only current attempt refused",
                    ));
                    std::future::pending::<Result<Value, OutboundError>>().await
                })
                .await;
            let error = result.as_ref().unwrap_err();
            assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
            assert!(
                error.message.contains(key)
                    && error.message.contains("caller-supplied key")
                    && error.message.contains("same ordinary route/mode")
                    && error.message.contains("recipient, parent and text")
            );
            assert!(!error.message.contains("generated"));
            let line = trace.line(&result, Instant::now());
            assert!(!line.contains(key) && !line.contains("private-original"));
            assert!(line.contains(&format!("retry_idempotency={}", hashed(Some(key)))));
        }
    }
}

#[cfg(test)]
mod original_files_advice_tests {
    use super::*;
    #[test]
    fn n47_generated_retry_and_deadline_advice_preserve_original_files() {
        let key = "generated-file-advice-fixture";
        let ordinary = super::super::generated_ordinary_uncertain(key);
        let trace = Trace::start(None);
        {
            let mut marks = trace.marks();
            marks.retry_key = Some(key.into());
            marks.retry_key_generated = true;
        }
        let deadline = trace.timed_out(DEADLINE);
        for error in [ordinary, deadline] {
            assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
            assert!(error
                .message
                .contains("complete original request, including the same files/attachments"));
            assert!(error
                .message
                .contains("exact key, recipient, parent and text"));
            assert!(error.message.contains("same ordinary route/mode"));
        }
    }
}
