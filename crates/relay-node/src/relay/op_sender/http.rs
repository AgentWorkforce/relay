//! OP sender v3 over HTTP: the Engine enrollment routes, protected DM and
//! DM-thread reply sends, and the outcome lookup after a lost answer.
//!
//! Opt-in and unwired: nothing in the running core builds a `Client` yet.
//! Every call authenticates with the actor's existing bearer (direct, or
//! the Gate's agent token); the proof headers ride beside it.
//!
//! Answers are read strictly: a capped body, the exact expected status per
//! route, the `{"ok": true, "data": {…}}` envelope and the route's own
//! fields. Upstream error text is never kept: refusals map to a fixed
//! `Refusal`, and anything unexpected is treated as no answer.

use super::enrollment::{
    Challenge, ChallengeRequest, EnrollRequest, EnrollmentTransport, Incarnation, Operation,
    Refusal, TransportError,
};
use super::{check_path, Intent, KeyStore, ProofError, INCARNATION_HEADER, PROOF_HEADER};
use serde_json::Value;
use std::io::Read as _;
use std::time::Duration;

/// The most of any answer read, the same bound relaygate puts on the
/// Engine answers it relays (`readOpBytes(…, 1_000_000)`): a receipt repeats
/// the message text (`data.text` and `data.message.text`), escaped, so a
/// smaller cap could hide an accepted long message. A larger body is refused
/// without buffering the rest.
const MAX_BODY: u64 = 1_000_000;

/// One actor's authenticated path to the Engine (or the Gate in front of it).
pub struct Client {
    base_url: String,
    bearer: String,
    agent: ureq::Agent,
}

fn bearer_ok(bearer: &str) -> bool {
    !bearer.is_empty() && bearer.len() <= 4096 && bearer.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// Local transport setup failure; distinct from Engine enrollment refusals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientConfigurationError {
    InvalidOrigin,
    InvalidBearer,
    UnsafeTrust,
}
impl ClientConfigurationError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::InvalidOrigin => "Protected sending requires an HTTPS origin without a path, credentials, query or fragment.",
            Self::InvalidBearer => "Protected sending requires a nonempty visible-ASCII bearer.",
            Self::UnsafeTrust => "Remove SSL_CERT_FILE/SSL_CERT_DIR overrides and use the operating system trust store for protected sending.",
        }
    }
}

impl Client {
    /// Exactly an HTTPS origin (no path, user info, query or fragment) and a
    /// non-empty visible-ASCII bearer. Nothing is sent in the clear.
    pub fn new(base_url: &str, bearer: &str) -> Result<Client, ClientConfigurationError> {
        Client::new_checked(
            base_url,
            bearer,
            crate::relay::websocket_tls::platform_root_environment_is_safe(),
        )
    }

    /// [`Client::new`] given whether the platform trust environment is safe
    /// (no file-selected roots), so the origin checks can be tested apart
    /// from the process environment.
    fn new_checked(
        base_url: &str,
        bearer: &str,
        environment_is_safe: bool,
    ) -> Result<Client, ClientConfigurationError> {
        let url = url::Url::parse(base_url).map_err(|_| ClientConfigurationError::InvalidOrigin)?;
        let origin_only = (url.path() == "/" || url.path().is_empty())
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.host().is_some();
        if url.scheme() != "https" || !origin_only {
            return Err(ClientConfigurationError::InvalidOrigin);
        }
        if !bearer_ok(bearer) {
            return Err(ClientConfigurationError::InvalidBearer);
        }
        // The same platform trust as every other Cloud and SDK client:
        // file-selected roots (SSL_CERT_FILE/DIR) are refused, as there.
        if !environment_is_safe {
            return Err(ClientConfigurationError::UnsafeTrust);
        }
        Ok(Client::build(url.origin().ascii_serialization(), bearer))
    }

    /// Tests only: a plain-HTTP loopback fake Engine.
    #[cfg(test)]
    pub(crate) fn loopback_for_tests(base_url: &str, bearer: &str) -> Client {
        let url = url::Url::parse(base_url).unwrap();
        assert!(matches!(
            url.host_str(),
            Some("127.0.0.1" | "localhost" | "[::1]")
        ));
        Client::build(url.origin().ascii_serialization(), bearer)
    }

    /// The normalized origin this client sends to (never its bearer).
    pub fn origin(&self) -> &str {
        &self.base_url
    }

    fn build(base_url: String, bearer: &str) -> Client {
        // The operating system's roots, shared with the Cloud, SDK and
        // WebSocket clients (`websocket_tls`), so a Relaycast or proxy
        // certificate the platform trusts works here too: never ureq's
        // bundled roots alone.
        let builder = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(20))
            .redirects(0)
            .tls_config(crate::relay::websocket_tls::client_config());
        // Tests only: a local HTTPS fake's own CA, for its origin alone.
        #[cfg(test)]
        let builder = match crate::relay::test_tls::for_origin(&base_url) {
            Some(config) => builder.tls_config(config),
            None => builder,
        };
        Client {
            base_url,
            bearer: bearer.to_string(),
            agent: builder.build(),
        }
    }

    /// POSTs exact `body` bytes and returns the envelope's `data` object for
    /// one of `expected` statuses. Any other answer is a fixed refusal or
    /// `Unavailable`; nothing upstream is copied out.
    fn post(
        &self,
        path: &str,
        body: &[u8],
        headers: &[(&str, &str)],
        expected: &[u16],
    ) -> Result<serde_json::Map<String, Value>, TransportError> {
        let mut request = self
            .agent
            .post(&format!("{}{path}", self.base_url))
            .set("Authorization", &format!("Bearer {}", self.bearer))
            .set("Content-Type", "application/json");
        for (name, value) in headers {
            request = request.set(name, value);
        }
        let (status, response) = match request.send_bytes(body) {
            Ok(response) => (response.status(), response),
            Err(ureq::Error::Status(status, response)) => (status, response),
            Err(ureq::Error::Transport(_)) => return Err(TransportError::Unavailable),
        };
        let value = read_capped(response);
        if expected.contains(&status) {
            return match value.as_ref().map(|v| (v.get("ok"), v.get("data"))) {
                Some((Some(Value::Bool(true)), Some(Value::Object(data)))) => Ok(data.clone()),
                _ => Err(TransportError::Unavailable),
            };
        }
        // The status alone classifies a refused bearer, a rate limit and a
        // server error, whatever the body (a proxy's may not be JSON). Any
        // other answer needs the documented code in a JSON envelope; without
        // one it says nothing definite.
        match (status, value) {
            (401 | 403 | 429, None) => Err(refusal(status, &Value::Null)),
            (_, Some(value)) => Err(refusal(status, &value)),
            (_, None) => Err(TransportError::Unavailable),
        }
    }

    fn post_json(
        &self,
        path: &str,
        body: &impl serde::Serialize,
        expected: &[u16],
    ) -> Result<serde_json::Map<String, Value>, TransportError> {
        let bytes = serde_json::to_vec(body).expect("request always serializes");
        self.post(path, &bytes, &[], expected)
    }
}

/// Reads at most `MAX_BODY` bytes of JSON; more, or not JSON, is `None`.
fn read_capped(response: ureq::Response) -> Option<Value> {
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_BODY {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// A non-success answer as a fixed category. Only the documented code in
/// the structured `{"ok": false, "error": {"code": …}}` envelope is read.
fn refusal(status: u16, value: &Value) -> TransportError {
    if !matches!(status, 401 | 403 | 409 | 410 | 429) {
        return TransportError::Unavailable;
    }
    let code = match (
        value.get("ok"),
        value.get("error").and_then(|e| e.get("code")),
    ) {
        (Some(Value::Bool(false)), Some(Value::String(code))) => code.as_str(),
        _ => "",
    };
    match (status, code) {
        (_, "sender_incarnation_unavailable") => TransportError::Unavailable,
        (409, "sender_challenge_expired") => TransportError::ChallengeExpired,
        (409, "sender_incarnation_stale") => TransportError::Refused(Refusal::Stale),
        (403, "sender_incarnation_invalid") => TransportError::Refused(Refusal::Invalid),
        (409, "sender_enrollment_conflict") => TransportError::Refused(Refusal::EnrollmentConflict),
        (409, "idempotency_key_reused") => TransportError::Refused(Refusal::IdempotencyReused),
        (410, "sender_original_unavailable") => {
            TransportError::Refused(Refusal::OriginalUnavailable)
        }
        (429, "rate_limited") => TransportError::Refused(Refusal::RateLimited),
        _ if status == 429 => TransportError::Refused(Refusal::RateLimited),
        // A 410 without the documented code does not establish a deleted
        // original: no definite answer.
        _ if status == 410 => TransportError::Unavailable,
        _ if status == 401 => TransportError::Refused(Refusal::Unauthorized),
        _ if status == 403 => TransportError::Refused(Refusal::Forbidden),
        // An unexpected success may have committed; a redirect, a server
        // error or any refusal without a documented code says nothing of an
        // earlier attempt (a proxy's 404, say): all are no usable answer, so
        // nothing is recorded as refused and the operation stays
        // recoverable.
        _ => TransportError::Unavailable,
    }
}

/// A bounded visible-ASCII string field, or no answer.
fn field(value: &serde_json::Map<String, Value>, name: &str) -> Result<String, TransportError> {
    match value.get(name) {
        Some(Value::String(text))
            if (1..=255).contains(&text.len())
                && text.bytes().all(|b| (0x21..=0x7e).contains(&b)) =>
        {
            Ok(text.clone())
        }
        _ => Err(TransportError::Unavailable),
    }
}

/// An opaque Engine message id: a bounded visible-ASCII string.
fn message_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text)
            if (1..=255).contains(&text.len())
                && text.bytes().all(|b| (0x21..=0x7e).contains(&b)) =>
        {
            Some(text.clone())
        }
        _ => None,
    }
}

/// A receipt's message id: `id`, which a nested `message.id` (a DM receipt)
/// must repeat.
fn receipt_id(receipt: &serde_json::Map<String, Value>) -> Option<String> {
    let id = message_id(receipt.get("id"))?;
    match receipt.get("message") {
        None => Some(id),
        Some(Value::Object(message)) => {
            (message_id(message.get("id")).as_deref() == Some(id.as_str())).then_some(id)
        }
        Some(_) => None,
    }
}

impl EnrollmentTransport for Client {
    fn bearer_sha256(&self) -> Option<String> {
        Some(super::sha256_hex(self.bearer.as_bytes()))
    }

    fn challenge(&self, request: &ChallengeRequest) -> Result<Challenge, TransportError> {
        let data = self.post_json("/v1/agent/sender-incarnation/challenge", request, &[200])?;
        Ok(Challenge {
            challenge_id: field(&data, "challenge_id")?,
            challenge: field(&data, "challenge")?,
            workspace_id: field(&data, "workspace_id")?,
            agent_id: field(&data, "agent_id")?,
        })
    }

    fn enroll(&self, request: &EnrollRequest) -> Result<Incarnation, TransportError> {
        let data = self.post_json("/v1/agent/sender-incarnation/enroll", request, &[200])?;
        let Some(Value::Object(issued)) = data.get("sender_incarnation") else {
            return Err(TransportError::Unavailable);
        };
        // A retirement must be explicit: `data.retired: true` (its record has
        // no `retired_at`; only the public epoch read carries that). `run`
        // also requires exactly the expected incarnation id.
        let retired = matches!(data.get("retired"), Some(Value::Bool(true)));
        if request.request.operation == Operation::Retire && !retired {
            return Err(TransportError::Unavailable);
        }
        Ok(Incarnation {
            id: field(issued, "id")?,
            issued_at: field(issued, "issued_at")?,
            workspace_id: field(issued, "workspace_id")?,
            agent_id: field(issued, "agent_id")?,
            approved_enrollment_ref: field(issued, "approved_enrollment_ref")?,
            runtime_public_key: field(issued, "runtime_public_key")?,
            retired,
        })
    }
}

/// The actor's lock as a send error.
pub(crate) fn lock_actor(
    states: &super::SenderStates,
    agent: &str,
) -> Result<super::ActorLock, SendError> {
    states.lock(agent).map_err(|error| match error {
        super::EnrollError::Busy => SendError::Busy,
        // An invalid actor id is not a storage failure.
        super::EnrollError::Proof(error) => SendError::Proof(error),
        _ => SendError::Storage,
    })
}

/// An accepted message: the Engine's opaque message id and its receipt.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Receipt {
    pub message_id: String,
    pub receipt: serde_json::Map<String, Value>,
}

// Explicit supported encoded Receipt bound, independent of raw HTTP body
// size: JSON number normalization and repeated id fields can expand encoding.
// An accepted larger response remains InDoubt; never a NoWrite/refusal proof.
pub(super) const MAX_ENCODED_RECEIPT_BYTES: usize = 2_000_000;
fn checked_receipt(receipt: Receipt) -> Result<Receipt, SendError> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .filter(|n| *n <= MAX_ENCODED_RECEIPT_BYTES)
                .ok_or_else(|| std::io::Error::other("protected receipt exceeds encoded bound"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(&mut Count(0), &receipt).map_err(|_| SendError::InDoubt)?;
    Ok(receipt)
}

/// A protected send, built once and frozen: the exact body bytes, the
/// incarnation it was signed under, its Idempotency-Key and both proof
/// headers. Every attempt sends exactly these; nothing is ever re-signed
/// under a newer incarnation.
#[derive(Clone, Debug)]
pub struct ProtectedSend {
    pub(crate) path: String,
    pub(crate) body: Vec<u8>,
    pub(crate) intent: Intent,
    pub(crate) incarnation_header: String,
    pub(crate) proof_header: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    Configuration(ClientConfigurationError),
    /// No enrolled incarnation, no key, or the operator's approval no longer
    /// names it: OP sending is unconfigured. Ordinary messaging is a
    /// separate, unqualified path.
    Unconfigured,
    Proof(ProofError),
    /// The Engine refused. Never retried under another epoch.
    Refused(Refusal),
    /// No answer, and the outcome lookup found no accepted message: the
    /// same frozen request may be sent again.
    NotAccepted,
    /// No usable answer, and the outcome could not be learned either.
    InDoubt,
    /// The original was accepted and later deleted.
    OriginalUnavailable,
    /// The operation's automatic-answer claim could not be saved, so its
    /// send was not made (this attempt sent nothing).
    ClaimNotSaved,
    /// The answer this operation was to claim was already given by another
    /// producer (the automatic reply), so it was not sent. Every attempt of
    /// this operation claims before it sends, so none of them was sent.
    AnswerTaken,
    /// Another operation still owns a pre-queue automatic-answer right.
    /// The current attempt has not sent. A protected operation may already
    /// be journaled Pending with may_have_sent=false; preserve its exact key
    /// and retry after the reservation settles.
    AnswerReserved,
    /// The answer this operation fixed is no longer remembered, so whether
    /// another producer gave it is unknown: the operation may only learn its
    /// original outcome, never send.
    AnswerUnknown,
    /// The outcome lookup itself was refused (a bearer refused or forbidden,
    /// rate limited, …). That says nothing of whether the original was
    /// accepted: the operation stays pending and in doubt.
    OutcomeRefused(Refusal),
    /// An enroll, renew or retire is pending for this actor: no protected
    /// send until it finishes.
    LifecyclePending,
    /// A definitively failed enroll or renew needs explicit operator recovery.
    LifecycleTerminal,
    /// An unsigned enroll or renew may be explicitly abandoned by its operator.
    LifecycleUnsigned,
    /// Another call is working on this actor; nothing was built.
    Busy,
    /// The actor's state could not be made durable before signing.
    Storage,
}

/// A signed uncertain operation and every retirement are never abandonable.
pub(super) fn lifecycle_error(pending: &super::enrollment::Pending) -> SendError {
    if pending.terminal && pending.operation != super::Operation::Retire {
        SendError::LifecycleTerminal
    } else if pending.operation != super::Operation::Retire && pending.signature.is_none() {
        SendError::LifecycleUnsigned
    } else {
        SendError::LifecyclePending
    }
}

impl ProtectedSend {
    /// Freezes a send for `agent` (Core-local id) from its stored
    /// incarnation and key, under the actor's lock and after settling its
    /// state, so it signs only a consistent, durable configuration. `body` is
    /// serialized here once.
    pub fn build(
        states: &super::SenderStates,
        keys: &KeyStore,
        agent: &str,
        path: &str,
        body: &Value,
        request_key: &str,
    ) -> Result<ProtectedSend, SendError> {
        check_path(path).map_err(SendError::Proof)?;
        let owner = lock_actor(states, agent)?;
        ProtectedSend::build_locked(states, keys, agent, path, body, request_key, &owner)
    }

    /// `build` for a caller already holding the actor's lock.
    pub(crate) fn build_locked(
        states: &super::SenderStates,
        keys: &KeyStore,
        agent: &str,
        path: &str,
        body: &Value,
        request_key: &str,
        _owner: &super::ActorLock,
    ) -> Result<ProtectedSend, SendError> {
        check_path(path).map_err(SendError::Proof)?;
        states.settle().map_err(|_| SendError::Storage)?;
        keys.settle().map_err(|_| SendError::Storage)?;
        let state = states.load(agent).map_err(|_| SendError::Storage)?;
        if let Some(pending) = &state.pending {
            return Err(lifecycle_error(pending));
        }
        let incarnation = state.incarnation.ok_or(SendError::Unconfigured)?;
        // The operator's current approval must still name this incarnation's
        // enrollment: a removed or changed ref stops protected sending.
        if state.approved_enrollment_ref.as_deref()
            != Some(incarnation.approved_enrollment_ref.as_str())
        {
            return Err(SendError::Unconfigured);
        }
        let key = keys
            .load(agent)
            .map_err(SendError::Proof)?
            .ok_or(SendError::Unconfigured)?;
        if key.public_key() != incarnation.runtime_public_key {
            return Err(SendError::Unconfigured);
        }
        let bytes = serde_json::to_vec(body).expect("body always serializes");
        let intent = Intent::new(
            &incarnation.workspace_id,
            &incarnation.agent_id,
            &incarnation.id,
            request_key,
            path,
            &bytes,
        )
        .map_err(SendError::Proof)?;
        let headers = key.sign_send(&intent);
        Ok(ProtectedSend {
            path: path.to_string(),
            body: bytes,
            intent,
            incarnation_header: headers.incarnation,
            proof_header: headers.proof,
        })
    }

    /// Sends the frozen request. A created message must carry its opaque
    /// id. After a lost or unusable answer it asks for the original's
    /// outcome (same incarnation and digest) instead of guessing.
    pub fn send(&self, client: &Client) -> Result<Receipt, SendError> {
        let headers = [
            ("Idempotency-Key", self.intent.request_key.as_str()),
            (INCARNATION_HEADER, self.incarnation_header.as_str()),
            (PROOF_HEADER, self.proof_header.as_str()),
        ];
        match client.post(&self.path, &self.body, &headers, &[200, 201]) {
            Ok(data) => match receipt_id(&data) {
                Some(message_id) => checked_receipt(Receipt {
                    message_id,
                    receipt: data,
                }),
                None => self.outcome(client),
            },
            Err(TransportError::Refused(Refusal::OriginalUnavailable)) => {
                Err(SendError::OriginalUnavailable)
            }
            Err(TransportError::Refused(refusal)) => Err(SendError::Refused(refusal)),
            Err(_) => self.outcome(client),
        }
    }

    /// `POST /v1/agent/sender-incarnation/outcome` for this frozen request.
    /// Accepted means an opaque message id that the returned receipt repeats.
    pub fn outcome(&self, client: &Client) -> Result<Receipt, SendError> {
        let lookup = serde_json::json!({
            "request_key": self.intent.request_key,
            "incarnation_id": self.intent.incarnation_id,
            "original_proof_sha256": self.intent.digest(),
        });
        match client.post_json("/v1/agent/sender-incarnation/outcome", &lookup, &[200]) {
            Ok(data) => match data.get("status").and_then(Value::as_str) {
                Some("accepted") => {
                    let message_id =
                        message_id(data.get("message_id")).ok_or(SendError::InDoubt)?;
                    let Some(Value::Object(receipt)) = data.get("outcome") else {
                        return Err(SendError::InDoubt);
                    };
                    if receipt_id(receipt).as_deref() != Some(message_id.as_str()) {
                        return Err(SendError::InDoubt);
                    }
                    checked_receipt(Receipt {
                        message_id,
                        receipt: receipt.clone(),
                    })
                }
                Some("missing") => Err(SendError::NotAccepted),
                _ => Err(SendError::InDoubt),
            },
            Err(TransportError::Refused(Refusal::OriginalUnavailable)) => {
                Err(SendError::OriginalUnavailable)
            }
            Err(TransportError::Refused(refusal)) => Err(SendError::OutcomeRefused(refusal)),
            Err(_) => Err(SendError::InDoubt),
        }
    }
}

// Protected-mode tests need real directory sync, which protected mode
// requires and which is Unsupported off Unix (where protected mode is
// refused instead: see `op_sender::tests` and the injected `test_sync`
// cases). They are compiled and run on Unix only.
#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::super::enrollment::{run, EnrollError, Operation, SenderStates};
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const SENTINEL: &str = "PRIVATE-SENTINEL-7f3c";

    #[derive(Clone, Debug)]
    pub(crate) struct Seen {
        pub(crate) method: String,
        pub(crate) path: String,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: Vec<u8>,
    }

    impl Seen {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    pub(crate) type Responder = Box<dyn Fn(&Seen) -> Option<(u16, String)> + Send>;

    /// Owning log handle. Clones keep the listener alive; the last handle
    /// stops and joins its worker, including an unfinished socket exchange.
    #[derive(Clone)]
    pub(crate) struct OwnedEngineSeen {
        log: Arc<Mutex<Vec<Seen>>>,
        server: Arc<OwnedEngineServer>,
    }
    impl std::ops::Deref for OwnedEngineSeen {
        type Target = Arc<Mutex<Vec<Seen>>>;
        fn deref(&self) -> &Self::Target {
            &self.log
        }
    }
    struct OwnedEngineServer {
        stop: Arc<std::sync::atomic::AtomicBool>,
        received: Arc<std::sync::atomic::AtomicUsize>,
        finished: Arc<std::sync::atomic::AtomicBool>,
        last_exchange_error: Arc<Mutex<Option<std::io::ErrorKind>>>,
        incoming_deadline: Option<Arc<Mutex<Option<std::time::Instant>>>>,
        worker: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    }
    impl Drop for OwnedEngineServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            // Stop is published first. The controlled partial-read factory
            // then permits a finite fallback even if stop checking regresses.
            if let Some(deadline) = &self.incoming_deadline {
                *deadline.lock().unwrap() =
                    Some(std::time::Instant::now() + Duration::from_secs(2));
            }
            if let Some(worker) = self.worker.take() {
                worker.thread().unpark();
                let result = worker.join();
                if !std::thread::panicking() {
                    match result {
                        Ok(result) => result.expect("owned fake Engine failed"),
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                }
            }
        }
    }
    struct EngineIo {
        tcp: std::net::TcpStream,
        stop: Arc<std::sync::atomic::AtomicBool>,
        received: Arc<std::sync::atomic::AtomicUsize>,
        deadline: std::time::Instant,
        incoming_deadline: Option<Arc<Mutex<Option<std::time::Instant>>>>,
    }
    impl EngineIo {
        fn stopped(&self) -> bool {
            self.stop.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn check(&self) -> std::io::Result<()> {
            if self.stopped() {
                return Err(std::io::ErrorKind::ConnectionAborted.into());
            }
            let deadline = self
                .incoming_deadline
                .as_ref()
                .map(|deadline| *deadline.lock().unwrap())
                .unwrap_or(Some(self.deadline));
            if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                // A stop may have arrived after the first check, including
                // while a preempted worker held a now-expired fallback.
                return Err(if self.stopped() {
                    std::io::ErrorKind::ConnectionAborted
                } else {
                    std::io::ErrorKind::TimedOut
                }
                .into());
            }
            Ok(())
        }
    }
    impl std::io::Read for EngineIo {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            loop {
                self.check()?;
                match self.tcp.read(bytes) {
                    Ok(n) => {
                        self.received
                            .fetch_add(n, std::sync::atomic::Ordering::SeqCst);
                        return Ok(n);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(5))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    impl std::io::Write for EngineIo {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            loop {
                self.check()?;
                match self.tcp.write(bytes) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(5))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.check()
        }
    }
    fn engine_exchange(
        io: EngineIo,
        log: &Mutex<Vec<Seen>>,
        responder: &Responder,
    ) -> std::io::Result<()> {
        let mut reader = BufReader::new(io);
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
        let mut remaining = 16 * 1024;
        let mut read_line = |reader: &mut BufReader<EngineIo>| -> std::io::Result<String> {
            let mut line = String::new();
            let count = reader
                .by_ref()
                .take(remaining as u64)
                .read_line(&mut line)?;
            remaining -= count;
            if count == 0 || !line.ends_with("\r\n") {
                return Err(invalid());
            }
            Ok(line)
        };
        let line = read_line(&mut reader)?;
        let mut fields = line.trim_end_matches("\r\n").split(' ');
        let method = fields.next().ok_or_else(invalid)?;
        let path = fields.next().ok_or_else(invalid)?.to_string();
        let version = fields.next().ok_or_else(invalid)?;
        if method.is_empty()
            || !method
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            || !path.starts_with('/')
            || path.bytes().any(|b| b.is_ascii_control() || b == b' ')
            || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
            || fields.next().is_some()
        {
            return Err(invalid());
        }
        let mut headers = Vec::new();
        loop {
            let header = read_line(&mut reader)?;
            if header == "\r\n" {
                break;
            }
            let (name, value) = header
                .trim_end_matches("\r\n")
                .split_once(':')
                .ok_or_else(invalid)?;
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
                || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
            {
                return Err(invalid());
            }
            headers.push((
                name.to_string(),
                value.trim_matches([' ', '\t']).to_string(),
            ));
        }
        if headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
        {
            return Err(invalid());
        }
        let hosts: Vec<_> = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
            .collect();
        if version == "HTTP/1.1" && (hosts.len() != 1 || hosts[0].1.is_empty()) {
            return Err(invalid());
        }
        let mut lengths = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"));
        let length = match lengths.next() {
            Some((_, value)) => {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid());
                }
                value.parse::<usize>().map_err(|_| invalid())?
            }
            None => 0,
        };
        if lengths.next().is_some() || length > 1_000_000 {
            return Err(invalid());
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        reader.get_ref().check()?;
        // The private control freezes only incomplete input. Full requests
        // retain the normal finite response-write budget below.
        reader.get_mut().incoming_deadline = None;
        let request = Seen {
            method: method.to_string(),
            path,
            headers,
            body,
        };
        log.lock().unwrap().push(request.clone());
        if let Some((status, json)) = responder(&request) {
            reader.get_mut().deadline = std::time::Instant::now() + Duration::from_secs(2);
            write!(reader.get_mut(), "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}", json.len())?;
        }
        Ok(())
    }

    /// A fake Engine with real envelopes and an owned listener/worker.
    /// None drops one connection, simulating a lost answer.
    pub(crate) fn fake_engine(responder: Responder) -> (String, OwnedEngineSeen) {
        fake_engine_with_incoming_deadline(responder, false)
    }

    fn fake_engine_with_incoming_deadline(
        responder: Responder,
        freeze_until_stop: bool,
    ) -> (String, OwnedEngineSeen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = stop.clone();
        let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let progress = received.clone();
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = finished.clone();
        let last_exchange_error = Arc::new(Mutex::new(None));
        let exchange_error = last_exchange_error.clone();
        let incoming_deadline = freeze_until_stop.then(|| Arc::new(Mutex::new(None)));
        let worker_deadline = incoming_deadline.clone();
        let worker = std::thread::spawn(move || {
            let result = (|| -> std::io::Result<()> {
                while !stopping.load(std::sync::atomic::Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((tcp, _)) => {
                            tcp.set_nonblocking(true)?;
                            let io = EngineIo {
                                tcp,
                                stop: stopping.clone(),
                                received: progress.clone(),
                                deadline: std::time::Instant::now() + Duration::from_secs(2),
                                incoming_deadline: worker_deadline.clone(),
                            };
                            // A malformed, closed, timed-out or interrupted exchange
                            // drops only its socket. Callback panics still fail the test.
                            if let Err(error) = engine_exchange(io, &log, &responder) {
                                *exchange_error.lock().unwrap() = Some(error.kind());
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::park_timeout(Duration::from_millis(10))
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            })();
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            result
        });
        (
            url,
            OwnedEngineSeen {
                log: seen,
                server: Arc::new(OwnedEngineServer {
                    stop,
                    received,
                    finished,
                    last_exchange_error,
                    incoming_deadline,
                    worker: Some(worker),
                }),
            },
        )
    }

    #[test]
    fn fake_engine_log_owns_and_joins_idle_and_partial_exchanges() {
        use std::sync::atomic::Ordering;
        for partial in [
            None,
            Some(b"POST /partial HTTP/1.1\r\nX-Held: ".as_slice()),
            Some(
                b"POST /partial HTTP/1.1\r\nHost: localhost\r\nContent-Length:9\r\n\r\nx"
                    .as_slice(),
            ),
        ] {
            let (url, seen) = fake_engine_with_incoming_deadline(
                Box::new(|_| ok(serde_json::json!({"owned":true}))),
                partial.is_some(),
            );
            let address = url.strip_prefix("http://").unwrap().parse().unwrap();
            let mut complete =
                std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
            complete
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            complete
                .write_all(b"GET /positive HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut response = String::new();
            complete.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "));
            assert!(response.contains("\"owned\":true"));
            assert_eq!(seen.lock().unwrap().len(), 1);
            let finished = seen.server.finished.clone();
            let progress = seen.server.received.clone();
            let exchange_error = seen.server.last_exchange_error.clone();
            let log = seen.log.clone();
            let retained = seen.clone();
            drop(seen);
            let mut held = None;
            if let Some(bytes) = partial {
                let before = progress.load(Ordering::SeqCst);
                let mut socket =
                    std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
                socket.write_all(bytes).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while progress.load(Ordering::SeqCst) < before + bytes.len() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "worker did not read incomplete request"
                    );
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                held = Some(socket);
            }
            assert!(!finished.load(Ordering::SeqCst));
            drop(retained); // Last owning log: stop, wake and join before fixture storage drops.
            assert!(finished.load(Ordering::SeqCst));
            if partial.is_some() {
                assert_eq!(
                    *exchange_error.lock().unwrap(),
                    Some(std::io::ErrorKind::ConnectionAborted),
                    "last-owner stop, not request timeout, must end the partial exchange"
                );
            } else {
                assert_eq!(*exchange_error.lock().unwrap(), None);
            }
            assert_eq!(
                log.lock().unwrap().len(),
                1,
                "partial request was never recorded"
            );
            assert!(
                std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err()
            );
            drop(held);
        }
    }

    #[test]
    fn fake_engine_rejects_incomplete_request_lines_before_recording_or_responding() {
        for request_line in [
            "GET /missing-version",
            "GET /bad-version HTTP/2",
            "GET /extra HTTP/1.1 extra",
            "POST /bad HTTP/1.1\r\nContent-Length: 0\r\ncontent-length: 2",
            "POST /bad HTTP/1.1\r\nContent-Length: 2\r\ncontent-length: 0",
            "POST /bad HTTP/1.1\r\nContent-Length: 0\r\nContent-Length: 0",
            "POST /bad HTTP/1.1\r\nContent-Length:+0",
            "POST /bad HTTP/1.1\r\nTransfer-Encoding:chunked",
            "POST /bad HTTP/1.1\r\nX-Fixture:a\0b",
        ] {
            let (url, seen) = fake_engine(Box::new(|r| {
                assert_eq!(r.path, "/complete");
                ok(serde_json::json!({"complete":true}))
            }));
            let address = url.strip_prefix("http://").unwrap().parse().unwrap();
            let mut bad =
                std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
            bad.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            write!(bad, "{request_line}\r\nHost: localhost\r\n\r\n").unwrap();
            let mut response = Vec::new();
            match bad.read_to_end(&mut response) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("malformed request did not close: {other:?}"),
            }
            let until = std::time::Instant::now() + Duration::from_secs(2);
            while seen.server.last_exchange_error.lock().unwrap().is_none() {
                assert!(std::time::Instant::now() < until);
                std::thread::park_timeout(Duration::from_millis(1));
            }
            assert_eq!(
                *seen.server.last_exchange_error.lock().unwrap(),
                Some(std::io::ErrorKind::InvalidData)
            );
            assert!(seen.lock().unwrap().is_empty());
            assert!(response.is_empty());
            let mut good =
                std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
            good.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            good.write_all(b"GET /complete HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut response = String::new();
            good.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "));
            assert!(response.contains("\"complete\":true"));
            assert_eq!(seen.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn n47_fake_http11_requires_one_nonempty_host_before_log_and_responder() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        for headers in [
            "",
            "Host: localhost\r\nhOsT: duplicate\r\n",
            "Host: \r\n",
            "Host: localhost\r\n",
        ] {
            let responses = Arc::new(AtomicUsize::new(0));
            let invoked = responses.clone();
            let (url, seen) = fake_engine(Box::new(move |_| {
                invoked.fetch_add(1, SeqCst);
                ok(serde_json::json!({"healthy":true}))
            }));
            let log = seen.log.clone();
            let error = seen.server.last_exchange_error.clone();
            let done = seen.server.finished.clone();
            let address = url.strip_prefix("http://").unwrap().parse().unwrap();
            let mut stream =
                std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let sent = write!(
                stream,
                "POST /strict HTTP/1.1\r\n{headers}Content-Length: 2\r\n\r\n{{}}"
            );
            let mut response = String::new();
            let read = stream.read_to_string(&mut response);
            drop(stream);
            drop(seen); // stop+join actual worker before assertions
            let valid = headers == "Host: localhost\r\n";
            assert!(sent.is_ok());
            assert!(done.load(SeqCst));
            assert!(
                read.is_ok()
                    || read
                        .as_ref()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
            );
            assert_eq!(responses.load(SeqCst), usize::from(valid));
            assert_eq!(log.lock().unwrap().len(), usize::from(valid));
            if valid {
                assert!(response.starts_with("HTTP/1.1 200 "));
                assert!(error.lock().unwrap().is_none());
            } else {
                assert!(response.is_empty());
                assert_eq!(
                    *error.lock().unwrap(),
                    Some(std::io::ErrorKind::InvalidData)
                );
            }
        }
    }

    #[test]
    fn n47_supported_receipt_bound_is_measured_after_serialization() {
        let mut receipt = Receipt {
            message_id: "101".into(),
            receipt: serde_json::json!({"id":"101","text":""})
                .as_object()
                .unwrap()
                .clone(),
        };
        let empty = serde_json::to_vec(&receipt).unwrap().len();
        receipt.receipt.insert(
            "text".into(),
            Value::String("x".repeat(MAX_ENCODED_RECEIPT_BYTES - empty)),
        );
        assert_eq!(
            serde_json::to_vec(&receipt).unwrap().len(),
            MAX_ENCODED_RECEIPT_BYTES
        );
        assert!(checked_receipt(receipt.clone()).is_ok());
        if let Some(Value::String(text)) = receipt.receipt.get_mut("text") {
            text.push('x');
        }
        assert!(matches!(checked_receipt(receipt), Err(SendError::InDoubt)));
    }

    pub(crate) fn ok(data: Value) -> Option<(u16, String)> {
        Some((
            200,
            serde_json::json!({"ok": true, "data": data}).to_string(),
        ))
    }

    pub(crate) fn fail(status: u16, code: &str) -> Option<(u16, String)> {
        Some((
            status,
            serde_json::json!({"ok": false, "error": {"code": code, "message": SENTINEL}})
                .to_string(),
        ))
    }

    /// The enrollment routes, like the Engine: the record echoes the
    /// request's key and ref; a retire answer confirms it explicitly.
    #[test]
    fn fake_engine_partial_exchange_timeout_is_distinct_from_owner_stop() {
        // Receipt and the timeout phase have separate bounded observations.
        // Queueing bytes in the client kernel is not evidence of worker receipt.
        let (url, seen) = fake_engine_with_incoming_deadline(
            Box::new(|_| ok(serde_json::json!({"unreachable":true}))),
            true,
        );
        let address = url.strip_prefix("http://").unwrap().parse().unwrap();
        let mut socket =
            std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
        let partial = b"POST /partial HTTP/1.1\r\nHost: localhost\r\nContent-Length:9\r\n\r\nx";
        socket.write_all(partial).unwrap();
        let receipt_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while seen
            .server
            .received
            .load(std::sync::atomic::Ordering::SeqCst)
            < partial.len()
        {
            assert!(
                std::time::Instant::now() < receipt_deadline,
                "the owned worker must receive the actual partial request before arming its timeout"
            );
            std::thread::park_timeout(Duration::from_millis(1));
        }
        *seen
            .server
            .incoming_deadline
            .as_ref()
            .unwrap()
            .lock()
            .unwrap() = Some(std::time::Instant::now() + Duration::from_secs(2));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while seen.server.last_exchange_error.lock().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "actual incomplete exchange must expire while owner remains live"
            );
            std::thread::park_timeout(Duration::from_millis(1));
        }
        assert_eq!(
            seen.server
                .received
                .load(std::sync::atomic::Ordering::SeqCst),
            partial.len(),
            "the actual valid headers and partial body were read before timeout"
        );
        assert_eq!(
            *seen.server.last_exchange_error.lock().unwrap(),
            Some(std::io::ErrorKind::TimedOut)
        );
        assert!(!seen.server.stop.load(std::sync::atomic::Ordering::SeqCst));
        assert!(seen.lock().unwrap().is_empty());
        let finished = seen.server.finished.clone();
        drop(seen); // still owns and joins the listener after timeout
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
        drop(socket);
    }

    pub(crate) fn enrollment_answer(request: &Seen) -> Option<(u16, String)> {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        match request.path.as_str() {
            "/v1/agent/sender-incarnation/challenge" => ok(serde_json::json!({
                "challenge_id": "ch-1", "challenge": "nonce", "expires_at": "2026-12-01T09:01:00.000Z",
                "workspace_id": "4242", "agent_id": "300000000000000001",
            })),
            "/v1/agent/sender-incarnation/enroll" => {
                let retire = body["operation"] == "retire";
                let issued = serde_json::json!({
                    "id": body["expected_current_id"].as_str().unwrap_or("si_1"),
                    "issued_at": "2026-12-01T09:00:00.000Z",
                    "workspace_id": "4242", "agent_id": "300000000000000001",
                    "approved_enrollment_ref": body["approved_enrollment_ref"],
                    "runtime_public_key": body["runtime_public_key"],
                });
                ok(serde_json::json!({"sender_incarnation": issued, "retired": retire}))
            }
            _ => None,
        }
    }

    pub(crate) fn enrolled(url: &str) -> (tempfile::TempDir, SenderStates, KeyStore, Client) {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::new(folder.path());
        let keys = KeyStore::new(folder.path());
        states
            .set_approved_ref("local-1", Some("enrollment-test"))
            .unwrap();
        let client = Client::loopback_for_tests(url, "at_test");
        run(&states, &keys, "local-1", Operation::Enroll, &client).unwrap();
        (folder, states, keys, client)
    }

    pub(crate) fn dm() -> Value {
        serde_json::json!({"to": "worker", "text": "approved dev canary", "mode": "wait"})
    }

    /// Captured HTTP from the final Gate 51a + Engine f021 composition
    /// (op-sender-v3-http-envelope-fixtures-final-f021, sha256 71a2cad2…; its
    /// provenance paths here are reduced to file names, responses unchanged),
    /// replayed by route. Its Control samples were explicitly fake.
    fn fixture(name: &str) -> Option<(u16, String)> {
        let all: Value = serde_json::from_str(include_str!("v3-http-fixtures.json")).unwrap();
        let f = all["fixtures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
            .unwrap_or_else(|| panic!("fixture {name}"))
            .clone();
        Some((f["status"].as_u64().unwrap() as u16, f["json"].to_string()))
    }

    #[test]
    fn the_captured_fixtures_parse_end_to_end() {
        let retiring = Arc::new(Mutex::new(false));
        let lose = Arc::new(Mutex::new(false));
        let created = Arc::new(Mutex::new(false));
        let (r, l, c) = (retiring.clone(), lose.clone(), created.clone());
        let (url, _seen) = fake_engine(Box::new(move |req| match req.path.as_str() {
            "/v1/agent/sender-incarnation/challenge" => fixture("challenge"),
            "/v1/agent/sender-incarnation/enroll" if *c.lock().unwrap() => {
                // A lifecycle answer with 201 is not accepted (200 only).
                fixture("enroll").map(|(_, json)| (201, json))
            }
            "/v1/agent/sender-incarnation/enroll" if *r.lock().unwrap() => {
                fixture("retire_confirmation")
            }
            "/v1/agent/sender-incarnation/enroll" => fixture("enroll"),
            // The error captures were taken on POST /v1/dm: served there.
            "/v1/dm" if req.header("Idempotency-Key") == Some("fx-3a") => {
                fixture("invalid_local_proof_gate")
            }
            "/v1/dm" if req.header("Idempotency-Key") == Some("fx-3b") => {
                fixture("invalid_translation_engine")
            }
            // The Gate's lost-response answer, then recovery via outcome.
            "/v1/dm" if *l.lock().unwrap() => fixture("qualified_dm_gate_lost_response"),
            "/v1/dm" => fixture("qualified_dm_fresh_engine"),
            "/v1/messages/253483973287120896/replies" => fixture("dm_reply_fresh_gate"),
            "/v1/agent/sender-incarnation/outcome" => fixture("outcome_accepted_gate"),
            _ => None,
        }));
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::new(folder.path());
        let keys = KeyStore::new(folder.path());
        // The captured run used the public TEST vector key; install it as
        // this actor's runtime key so the issued record matches.
        let vectors: Value = serde_json::from_str(include_str!("v3-vectors.json")).unwrap();
        let pkcs8 = base64::engine::general_purpose::STANDARD
            .decode(vectors["test_private_key_pkcs8"].as_str().unwrap())
            .unwrap();
        super::super::write_private(
            &folder.path().join("op-sender-keys"),
            &folder.path().join("op-sender-keys/local-1.pkcs8"),
            &pkcs8,
            super::super::sync_dir,
        )
        .unwrap();
        states
            .set_approved_ref("local-1", Some("approved-composition-test"))
            .unwrap();
        let client = Client::loopback_for_tests(&url, "at_test");
        let issued = run(&states, &keys, "local-1", Operation::Enroll, &client)
            .unwrap()
            .unwrap();
        assert_eq!(issued.id, "si_253483973240983552");
        assert_eq!(issued.workspace_id, "253483973064822784");
        assert_eq!(issued.agent_id, "253483973186457600");
        // Fresh Engine DM (201, id == message.id) and Gate DM-thread reply (201).
        let send =
            ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &dm(), "fx-1").unwrap();
        assert_eq!(send.send(&client).unwrap().message_id, "253483973287120896");
        let reply = ProtectedSend::build(
            &states,
            &keys,
            "local-1",
            "/v1/messages/253483973287120896/replies",
            &serde_json::json!({"text": "r"}),
            "fx-2",
        )
        .unwrap();
        assert_eq!(
            reply.send(&client).unwrap().message_id,
            "253483973354229760"
        );
        // Gate lost-response 503, recovered from the accepted outcome.
        *lose.lock().unwrap() = true;
        assert_eq!(send.send(&client).unwrap().message_id, "253483973287120896");
        // Invalid local proof (Gate) and invalid translation (Engine), on
        // the route they were captured for.
        for key in ["fx-3a", "fx-3b"] {
            let r = ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &dm(), key).unwrap();
            assert_eq!(
                r.send(&client),
                Err(SendError::Refused(Refusal::Invalid)),
                "{key}"
            );
        }
        // A 201 renewal answer is not a confirmed lifecycle result.
        *created.lock().unwrap() = true;
        assert!(run(&states, &keys, "local-1", Operation::Renew, &client).is_err());
        *created.lock().unwrap() = false;
        assert_eq!(
            run(&states, &keys, "local-1", Operation::Renew, &client)
                .unwrap()
                .unwrap()
                .id,
            "si_253483973240983552"
        );
        // Retire confirmation (retired: true, exact id, no retired_at).
        *retiring.lock().unwrap() = true;
        assert_eq!(
            run(&states, &keys, "local-1", Operation::Retire, &client),
            Ok(None)
        );
        assert!(keys.load("local-1").unwrap().is_none());
    }

    #[test]
    fn production_clients_require_an_https_origin_and_a_bearer() {
        assert!(Client::new_checked("https://engine.example", "at_live_x", true).is_ok());
        assert!(Client::new_checked("https://engine.example/", "at_live_x", true).is_ok());
        for bad in [
            "http://engine.example",
            "http://127.0.0.1:9",
            "https://engine.example/v1",
            "https://u:p@engine.example",
            "https://engine.example?x=1",
            "https://engine.example#f",
            "ftp://engine.example",
            "nope",
        ] {
            assert!(
                Client::new_checked(bad, "at_live_x", true).is_err(),
                "{bad}"
            );
        }
        for bearer in ["", "has space", "line\nbreak"] {
            assert!(
                Client::new_checked("https://engine.example", bearer, true).is_err(),
                "{bearer:?}"
            );
        }
        // File-selected trust roots (SSL_CERT_FILE/DIR) are refused.
        assert!(matches!(
            Client::new_checked("https://engine.example", "at_live_x", false),
            Err(ClientConfigurationError::UnsafeTrust)
        ));
        assert!(ClientConfigurationError::UnsafeTrust
            .message()
            .contains("SSL_CERT_FILE/SSL_CERT_DIR"));
    }

    #[test]
    fn enrollment_reads_the_real_envelope_and_stores_the_answer() {
        let (url, seen) = fake_engine(Box::new(enrollment_answer));
        let (_f, states, keys, _client) = enrolled(&url);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].header("Authorization"), Some("Bearer at_test"));
        let challenge: Value = serde_json::from_slice(&seen[0].body).unwrap();
        assert_eq!(challenge["operation"], "enroll");
        let enroll: Value = serde_json::from_slice(&seen[1].body).unwrap();
        assert_eq!(enroll["challenge_id"], "ch-1");
        assert_eq!(
            enroll["enrollment_request_id"],
            challenge["enrollment_request_id"]
        );
        let incarnation = states.load("local-1").unwrap().incarnation.unwrap();
        assert_eq!(
            (incarnation.id.as_str(), incarnation.workspace_id.as_str()),
            ("si_1", "4242")
        );
        assert!(!incarnation.retired);
        assert!(keys.load("local-1").unwrap().is_some());
    }

    #[test]
    fn a_retirement_needs_an_explicit_confirmation_of_the_same_incarnation() {
        let (url, _seen) = fake_engine(Box::new(|r| {
            if r.path == "/v1/agent/sender-incarnation/enroll" {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                if body["operation"] == "retire" {
                    // Answered like an ordinary record: not a confirmation.
                    return ok(serde_json::json!({"sender_incarnation": {
                        "id": "si_1", "issued_at": "x", "workspace_id": "4242",
                        "agent_id": "300000000000000001",
                        "approved_enrollment_ref": body["approved_enrollment_ref"],
                        "runtime_public_key": body["runtime_public_key"],
                    }}));
                }
            }
            enrollment_answer(r)
        }));
        let (_f, states, keys, client) = enrolled(&url);
        assert!(run(&states, &keys, "local-1", Operation::Retire, &client).is_err());
        assert!(keys.load("local-1").unwrap().is_some(), "the key is kept");
        assert!(states.load("local-1").unwrap().incarnation.is_some());
    }

    #[test]
    fn a_protected_send_carries_exact_bytes_and_returns_the_engine_receipt() {
        let (url, seen) = fake_engine(Box::new(|r| {
            match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                serde_json::json!({"ok": true, "data": {"id": "500000000000000001", "conversation_id": "dm_x"}})
                    .to_string(),
            )),
            _ => enrollment_answer(r),
        }
        }));
        let (_f, states, keys, client) = enrolled(&url);
        let send = ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &dm(), "request-001")
            .unwrap();
        let receipt = send.send(&client).unwrap();
        assert_eq!(receipt.message_id, "500000000000000001");
        let request = seen.lock().unwrap().last().unwrap().clone();
        assert_eq!(request.body, send.body, "exact bytes that were hashed");
        assert_eq!(request.header("Idempotency-Key"), Some("request-001"));
        assert_eq!(request.header(INCARNATION_HEADER), Some("si_1"));
        let proof: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(request.header(PROOF_HEADER).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            proof["body_sha256"],
            super::super::sha256_hex(&request.body)
        );
        assert_eq!(
            (proof["workspace_id"].as_str(), proof["agent_id"].as_str()),
            (Some("4242"), Some("300000000000000001"))
        );
    }

    #[test]
    fn a_lost_answer_asks_for_the_original_outcome_and_never_resigns() {
        let sends = Arc::new(Mutex::new(0));
        let count = sends.clone();
        let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/messages/77/replies" => {
                *count.lock().unwrap() += 1;
                None
            }
            "/v1/agent/sender-incarnation/outcome" => ok(serde_json::json!({
                "status": "accepted", "message_id": "500000000000000009",
                "outcome": {"id": "500000000000000009"},
            })),
            _ => enrollment_answer(r),
        }));
        let (_f, states, keys, client) = enrolled(&url);
        let body = serde_json::json!({"text": "done"});
        let send = ProtectedSend::build(
            &states,
            &keys,
            "local-1",
            "/v1/messages/77/replies",
            &body,
            "k-1",
        )
        .unwrap();
        assert_eq!(send.send(&client).unwrap().message_id, "500000000000000009");
        assert_eq!(*sends.lock().unwrap(), 1, "no blind resend");
        let lookup: Value =
            serde_json::from_slice(&seen.lock().unwrap().last().unwrap().body).unwrap();
        assert_eq!(lookup["incarnation_id"], "si_1");
        assert_eq!(lookup["original_proof_sha256"], send.intent.digest());
        let again = ProtectedSend::build(
            &states,
            &keys,
            "local-1",
            "/v1/messages/77/replies",
            &body,
            "k-1",
        )
        .unwrap();
        assert_eq!(
            again.proof_header, send.proof_header,
            "a rebuild is identical"
        );
    }

    #[test]
    fn unusable_successes_are_never_accepted() {
        let (url, _seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            // An unexpected success status, then a bare (unenveloped) body.
            "/v1/dm" => Some((
                202,
                serde_json::json!({"ok": true, "data": {"id": "5"}}).to_string(),
            )),
            "/v1/messages/1/replies" => Some((201, r#"{"id":"5"}"#.into())),
            "/v1/messages/2/replies" => Some((
                201,
                format!(
                    r#"{{"ok":true,"data":{{"id":"5","pad":"{}"}}}}"#,
                    "x".repeat(1_100_000)
                ),
            )),
            // An accepted outcome whose receipt names another message.
            "/v1/agent/sender-incarnation/outcome" => ok(serde_json::json!({
                "status": "accepted", "message_id": "5", "outcome": {"id": "6"},
            })),
            _ => enrollment_answer(r),
        }));
        let (_f, states, keys, client) = enrolled(&url);
        for path in ["/v1/dm", "/v1/messages/1/replies", "/v1/messages/2/replies"] {
            let body = if path == "/v1/dm" {
                dm()
            } else {
                serde_json::json!({"text": "x"})
            };
            let send = ProtectedSend::build(&states, &keys, "local-1", path, &body, "k").unwrap();
            assert_eq!(send.send(&client), Err(SendError::InDoubt), "{path}");
        }
    }

    #[test]
    fn refusals_are_fixed_categories_without_upstream_text() {
        let (url, _seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            "/v1/dm" => fail(409, "sender_incarnation_stale"),
            "/v1/messages/3/replies" => fail(400, SENTINEL),
            "/v1/agent/sender-incarnation/outcome" => fail(410, "sender_original_unavailable"),
            _ => enrollment_answer(r),
        }));
        let (_f, states, keys, client) = enrolled(&url);
        let send = ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &dm(), "k-2").unwrap();
        let stale = send.send(&client);
        assert_eq!(stale, Err(SendError::Refused(Refusal::Stale)));
        assert_eq!(send.outcome(&client), Err(SendError::OriginalUnavailable));
        let reply = ProtectedSend::build(
            &states,
            &keys,
            "local-1",
            "/v1/messages/3/replies",
            &serde_json::json!({"text": "x"}),
            "k-3",
        )
        .unwrap();
        // A refusal without a documented code is no answer: the outcome is
        // asked (here the fake answers 410 for it), never a recorded refusal.
        let other = reply.send(&client);
        assert_eq!(other, Err(SendError::OriginalUnavailable));
        for error in [format!("{stale:?}"), format!("{other:?}")] {
            assert!(!error.contains(SENTINEL), "{error}");
        }
    }

    #[test]
    fn a_long_escaped_receipt_is_accepted_on_send_and_on_outcome() {
        // A 40 KiB message repeated in `text` and `message.text`, escaped
        // (every character a \uXXXX escape: six bytes each).
        let text: String = "\u{1F600}é\u{0007}".repeat(40 * 1024 / 8);
        let receipt = serde_json::json!({
            "id": "500000000000000077", "text": text,
            "message": {"id": "500000000000000077", "text": text},
        });
        let escaped = serde_json::to_string(&serde_json::json!({"ok": true, "data": receipt}))
            .unwrap()
            .replace('é', "\\u00e9");
        assert!(escaped.len() > 80 * 1024, "{}", escaped.len());
        let (body, again) = (escaped.clone(), escaped);
        let lost = Arc::new(Mutex::new(false));
        let l = lost.clone();
        let (url, _seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/dm" if *l.lock().unwrap() => None,
            "/v1/dm" => Some((201, body.clone())),
            "/v1/agent/sender-incarnation/outcome" => {
                let data: Value = serde_json::from_str(&again).unwrap();
                ok(serde_json::json!({
                    "status": "accepted", "message_id": "500000000000000077",
                    "outcome": data["data"],
                }))
            }
            _ => enrollment_answer(r),
        }));
        let (_f, states, keys, client) = enrolled(&url);
        let send =
            ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &dm(), "long-1").unwrap();
        assert_eq!(send.send(&client).unwrap().message_id, "500000000000000077");
        *lost.lock().unwrap() = true;
        assert_eq!(send.send(&client).unwrap().message_id, "500000000000000077");
    }

    #[test]
    fn refusal_codes_do_not_turn_unexpected_statuses_into_terminal_answers() {
        let documented = [
            (
                409,
                "sender_incarnation_stale",
                TransportError::Refused(Refusal::Stale),
            ),
            (
                403,
                "sender_incarnation_invalid",
                TransportError::Refused(Refusal::Invalid),
            ),
            (
                409,
                "sender_enrollment_conflict",
                TransportError::Refused(Refusal::EnrollmentConflict),
            ),
            (
                409,
                "idempotency_key_reused",
                TransportError::Refused(Refusal::IdempotencyReused),
            ),
            (
                410,
                "sender_original_unavailable",
                TransportError::Refused(Refusal::OriginalUnavailable),
            ),
            (
                429,
                "rate_limited",
                TransportError::Refused(Refusal::RateLimited),
            ),
        ];
        for (expected_status, code, expected) in documented {
            let body = serde_json::json!({"ok":false,"error":{"code":code}});
            assert_eq!(refusal(expected_status, &body), expected);
            for status in [200, 201, 202, 302, 400, 404, 500, 502, 503] {
                assert_eq!(
                    refusal(status, &body),
                    TransportError::Unavailable,
                    "{status}/{code}"
                );
            }
        }
        for (status, expected) in [
            (401, Refusal::Unauthorized),
            (403, Refusal::Forbidden),
            (429, Refusal::RateLimited),
        ] {
            assert_eq!(
                refusal(status, &Value::Null),
                TransportError::Refused(expected)
            );
        }
        assert_eq!(refusal(410, &Value::Null), TransportError::Unavailable);
    }

    #[test]
    fn a_proxy_502_with_a_stale_code_recovers_the_original_receipt() {
        let (url, seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            "/v1/dm" => fail(502, "sender_incarnation_stale"),
            "/v1/agent/sender-incarnation/outcome" => ok(serde_json::json!({
                "status":"accepted", "message_id":"500000000000000077",
                "outcome":{"id":"500000000000000077"},
            })),
            _ => enrollment_answer(r),
        }));
        let (_folder, states, keys, client) = enrolled(&url);
        let send = ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &dm(), "proxy-stale")
            .unwrap();
        assert_eq!(send.send(&client).unwrap().message_id, "500000000000000077");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.iter().filter(|r| r.path == "/v1/dm").count(), 1);
        assert_eq!(
            seen.iter()
                .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                .count(),
            1
        );
    }

    #[test]
    fn statuses_classify_refusals_whatever_the_body() {
        let (url, _seen) = fake_engine(Box::new(|r| {
            let plain = |status: u16| Some((status, "<html>proxy</html>".to_string()));
            match (r.path.as_str(), r.header("Idempotency-Key")) {
                ("/v1/dm", Some("p401")) => plain(401),
                ("/v1/dm", Some("p429")) => plain(429),
                ("/v1/dm", Some("p410")) | ("/v1/agent/sender-incarnation/outcome", _) => {
                    fail(410, "something_else")
                }
                ("/v1/dm", Some("p400")) => plain(400),
                _ => enrollment_answer(r),
            }
        }));
        let (_f, states, keys, client) = enrolled(&url);
        let send = |key: &str| {
            ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &dm(), key)
                .unwrap()
                .send(&client)
        };
        assert_eq!(send("p401"), Err(SendError::Refused(Refusal::Unauthorized)));
        assert_eq!(send("p429"), Err(SendError::Refused(Refusal::RateLimited)));
        // A 410 without the documented code is no deleted original: the
        // outcome is asked, and its own unknown 410 leaves it in doubt.
        assert_eq!(send("p410"), Err(SendError::InDoubt));
        // Another non-JSON refusal says nothing definite.
        assert_eq!(send("p400"), Err(SendError::InDoubt));
    }

    #[test]
    fn a_removed_ref_a_pending_lifecycle_or_a_busy_actor_stops_protected_sends() {
        let (url, _seen) = fake_engine(Box::new(enrollment_answer));
        let (_f, states, keys, _client) = enrolled(&url);
        let build =
            || ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &dm(), "k").map(|_| ());
        assert_eq!(build(), Ok(()));
        let owner = states.lock("local-1").unwrap();
        assert_eq!(build(), Err(SendError::Busy));
        drop(owner);
        states.set_approved_ref("local-1", None).unwrap();
        assert_eq!(build(), Err(SendError::Unconfigured));
        states
            .set_approved_ref("local-1", Some("another-approval"))
            .unwrap();
        assert_eq!(build(), Err(SendError::Unconfigured));
        states
            .set_approved_ref("local-1", Some("enrollment-test"))
            .unwrap();
        let unreachable = Client::loopback_for_tests("http://127.0.0.1:1", "at_test");
        assert!(matches!(
            run(&states, &keys, "local-1", Operation::Renew, &unreachable),
            Err(EnrollError::Transport(_))
        ));
        assert_eq!(build(), Err(SendError::LifecycleUnsigned));
        // No incarnation at all: unconfigured; channel posts are not proof operations.
        assert_eq!(
            ProtectedSend::build(&states, &keys, "local-2", "/v1/dm", &dm(), "k").map(|_| ()),
            Err(SendError::Unconfigured)
        );
        assert!(matches!(
            ProtectedSend::build(
                &states,
                &keys,
                "local-1",
                "/v1/channels/x/messages",
                &dm(),
                "k"
            ),
            Err(SendError::Proof(ProofError::UnsupportedPath))
        ));
    }
}
