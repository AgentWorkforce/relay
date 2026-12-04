//! A fake OP sender Engine over HTTPS, for the crate's own `cfg(test)`
//! socket tests (`relay::op_sender::socket_tests`).
//!
//! It serves a server certificate for 127.0.0.1 issued by a TEST CA whose
//! private key was deleted after issuing it (tests/fixtures/op-sender-tls).
//! While a [`Fake`] runs, clients for exactly its origin trust that CA and
//! nothing else (`relay::test_tls`, `cfg(test)` only); nothing touches a
//! machine trust store or the shared platform configuration, and no
//! non-test build contains any of it.
#![allow(dead_code)]

use agent_relay_node::relay::test_tls;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;

/// A TLS identity: the CA a client must trust, the server's chain and key.
pub struct Identity {
    pub ca: &'static [u8],
    pub cert: &'static [u8],
    pub key: &'static [u8],
}

pub const A: Identity = Identity {
    ca: include_bytes!("../fixtures/op-sender-tls/ca.der"),
    cert: include_bytes!("../fixtures/op-sender-tls/server.der"),
    key: include_bytes!("../fixtures/op-sender-tls/server.key.der"),
};

/// A second, unrelated test CA and server certificate.
pub const B: Identity = Identity {
    ca: include_bytes!("../fixtures/op-sender-tls/ca-b.der"),
    cert: include_bytes!("../fixtures/op-sender-tls/server-b.der"),
    key: include_bytes!("../fixtures/op-sender-tls/server-b.key.der"),
};

#[derive(Clone, Debug)]
pub struct Seen {
    /// The request line's method.
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A bounded local fixture request, not the production message-size policy.
const MAX_REQUEST_BODY: usize = 256 * 1024;
const MAX_REQUEST_HEADERS: usize = 16 * 1024;

// A single accepted connection has one wall-clock budget, including TLS and
// dribbling headers/body. Short kernel waits let guard drop interrupt it.
#[derive(Clone)]
enum FixtureClock {
    Wall,
    Controlled(Arc<Mutex<Instant>>),
}
impl FixtureClock {
    fn now(&self) -> Instant {
        match self {
            Self::Wall => Instant::now(),
            Self::Controlled(now) => *now.lock().unwrap(),
        }
    }
}
struct FixtureIo {
    clock: FixtureClock,
    progress: Arc<std::sync::atomic::AtomicUsize>,
    tcp: std::net::TcpStream,
    stop: Arc<AtomicBool>,
    deadline: Instant,
    error: Arc<Mutex<Option<std::io::ErrorKind>>>,
}
impl FixtureIo {
    fn check(&self) -> std::io::Result<()> {
        let kind = if self.stop.load(Ordering::SeqCst) {
            Some(std::io::ErrorKind::ConnectionAborted)
        } else if self.clock.now() >= self.deadline {
            Some(std::io::ErrorKind::TimedOut)
        } else {
            None
        };
        if let Some(kind) = kind {
            *self.error.lock().unwrap() = Some(kind);
            return Err(kind.into());
        }
        Ok(())
    }
}
impl std::io::Read for FixtureIo {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        loop {
            self.check()?;
            match self.tcp.read(bytes) {
                Ok(n) => {
                    self.progress.fetch_add(n, Ordering::SeqCst);
                    self.check()?;
                    return Ok(n);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
}
impl std::io::Write for FixtureIo {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        loop {
            self.check()?;
            match self.tcp.write(bytes) {
                Ok(n) => {
                    self.check()?;
                    return Ok(n);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.check()
    }
}

fn field_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn valid_host(host: &str) -> bool {
    if host.is_empty()
        || host.bytes().any(|byte| {
            !byte.is_ascii()
                || byte.is_ascii_whitespace()
                || byte.is_ascii_control()
                || b"/?#@\\,".contains(&byte)
        })
    {
        return false;
    }
    url::Url::parse(&format!("http://{host}/")).is_ok_and(|url| url.host().is_some())
}

/// Returns only a complete HTTP request; a closed TLS probe is not one.
fn read_request(reader: &mut impl std::io::BufRead) -> Option<Seen> {
    read_request_observed(reader, None, None)
}
fn read_request_observed(
    reader: &mut impl std::io::BufRead,
    progress: Option<&std::sync::atomic::AtomicUsize>,
    stage: Option<&std::sync::atomic::AtomicUsize>,
) -> Option<Seen> {
    let mut remaining = MAX_REQUEST_HEADERS;
    let mut read_header = |line: &mut String, reader: &mut dyn std::io::BufRead| -> Option<()> {
        line.clear();
        let mut bytes = Vec::new();
        loop {
            if remaining == 0 {
                return None;
            }
            let mut byte = [0];
            if reader.read(&mut byte).ok()? == 0 {
                return None;
            }
            remaining -= 1;
            bytes.push(byte[0]);
            if let Some(progress) = progress {
                progress.fetch_add(1, Ordering::SeqCst);
            }
            if byte[0] == b'\n' {
                break;
            }
        }
        *line = String::from_utf8(bytes).ok()?;
        Some(())
    };
    let mut line = String::new();
    if read_header(&mut line, reader).is_none() {
        return None;
    }
    // HTTP request-line separators are ASCII SP, never Unicode whitespace.
    let request_line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))?;
    let mut fields = request_line.split(' ');
    let method = fields.next()?.to_string();
    let path = fields.next()?.to_string();
    let version = fields.next()?;
    if !field_name(&method)
        || !path.starts_with('/')
        || path.contains('#')
        || path
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        || fields.next().is_some()
    {
        return None;
    }
    // Stage1 is the actual header read phase, not transport/TLS progress.
    if let Some(stage) = stage {
        stage.store(1, Ordering::SeqCst);
    }
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        if read_header(&mut header, reader).is_none() {
            return None;
        }
        if matches!(header.as_str(), "\r\n" | "\n") {
            break;
        }
        let header = header
            .strip_suffix('\n')?
            .strip_suffix('\r')
            .unwrap_or_else(|| header.strip_suffix('\n').unwrap());
        let (name, value) = header.split_once(':')?;
        // No whitespace before colon, empty name, folding, or control bytes.
        if !field_name(name) || value.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
            return None;
        }
        headers.push((
            name.to_string(),
            value.trim_matches([' ', '\t']).to_string(),
        ));
    }
    // RFC 9112 section 3.2: an HTTP/1.1 request needs exactly one valid
    // Host. This origin-form fixture accepts a host with optional port,
    // never user-info, a path, a list, or URL-parser whitespace repair.
    let mut hosts = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"));
    if let Some((_, host)) = hosts.next() {
        if hosts.next().is_some() || !valid_host(host) {
            return None;
        }
    } else if version == "HTTP/1.1" {
        return None;
    }
    // This fixture implements fixed-length HTTP only. Never log a chunked
    // request as a complete bodyless mutation (including TE + CL).
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return None;
    }
    // Strict fixture framing: even equal duplicate lengths are refused.
    // Inspect all lengths before body allocation/read or creating Seen.
    let mut lengths = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    let length = match lengths.next() {
        Some((_, value)) => {
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            value.parse::<usize>().ok()?
        }
        None => 0,
    };
    if lengths.next().is_some() || length > MAX_REQUEST_BODY {
        return None;
    }
    if let Some(stage) = stage {
        stage.store(2, Ordering::SeqCst);
    }
    let mut body = vec![0; length];
    let mut read = 0;
    while read < length {
        let n = reader.read(&mut body[read..]).ok()?;
        if n == 0 {
            return None;
        }
        read += n;
        if let Some(progress) = progress {
            progress.fetch_add(n, Ordering::SeqCst);
        }
    }
    if let Some(stage) = stage {
        stage.store(3, Ordering::SeqCst);
    }
    Some(Seen {
        method,
        path,
        headers,
        body,
    })
}

/// Answers a request with `(status, JSON body)`, or `None` to drop the
/// connection without answering (a lost response).
pub type Responder = Box<dyn Fn(&Seen) -> Option<(u16, String)> + Send>;

/// A running fake. Dropping it stops and joins its listener worker, then
/// withdraws its origin's trust. Connection I/O deadlines do not bound a
/// responder callback: callers must bound or release a blocking responder
/// before dropping the fake.
pub struct Fake {
    pub url: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    request_progress: Arc<std::sync::atomic::AtomicUsize>,
    request_stage: Arc<std::sync::atomic::AtomicUsize>,
    transport_progress: Arc<std::sync::atomic::AtomicUsize>,
    io_error: Arc<Mutex<Option<std::io::ErrorKind>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    _trust: Option<test_tls::Registration>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept.
        let _ = std::net::TcpStream::connect(self.url.trim_start_matches("https://"));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Starts the fake on 127.0.0.1 with identity [`A`], trusted for its own
/// origin. Input/response I/O has finite deadlines. A responder callback may
/// deliberately block beyond them: its caller must bound or release that
/// callback before dropping Fake, which joins the worker.
pub fn start(responder: Responder) -> Fake {
    start_with(&A, Some(A.ca), responder)
}

/// Starts a fake serving `identity`; clients for its origin trust `trusted`
/// (none: no test trust at all).
pub fn start_with(identity: &Identity, trusted: Option<&[u8]>, responder: Responder) -> Fake {
    start_configured(identity, trusted, responder, None, Duration::from_secs(5))
}

/// A fixture-local retry hint, for exercising real renewal spacing.
/// Existing fakes retain their original response headers.
pub fn start_with_retry_after(responder: Responder, seconds: u64) -> Fake {
    start_configured(
        &A,
        Some(A.ca),
        responder,
        Some(seconds),
        Duration::from_secs(5),
    )
}

fn start_configured(
    identity: &Identity,
    trusted: Option<&[u8]>,
    responder: Responder,
    retry_after: Option<u64>,
    request_budget: Duration,
) -> Fake {
    start_configured_clock(
        identity,
        trusted,
        responder,
        retry_after,
        request_budget,
        FixtureClock::Wall,
    )
}
fn start_configured_clock(
    identity: &Identity,
    trusted: Option<&[u8]>,
    responder: Responder,
    retry_after: Option<u64>,
    request_budget: Duration,
    clock: FixtureClock,
) -> Fake {
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(identity.cert.to_vec())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key.to_vec())),
    )
    .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "https://127.0.0.1:{}",
        listener.local_addr().unwrap().port()
    );
    let trust = trusted.map(|ca| test_tls::trust(&url, ca));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let request_stage = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worker_stage = request_stage.clone();
    let transport_progress = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let transport_observed = transport_progress.clone();
    let io_error = Arc::new(Mutex::new(None));
    let (log, stopping, request_progress, error) = (
        seen.clone(),
        stop.clone(),
        progress.clone(),
        io_error.clone(),
    );
    let thread = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stopping.load(Ordering::SeqCst) {
                return;
            }
            let Ok(tcp) = stream else { continue };
            tcp.set_read_timeout(Some(Duration::from_millis(25)))
                .unwrap();
            tcp.set_write_timeout(Some(Duration::from_millis(25)))
                .unwrap();
            let io = FixtureIo {
                clock: clock.clone(),
                progress: transport_observed.clone(),
                tcp,
                stop: stopping.clone(),
                deadline: clock.now() + request_budget,
                error: error.clone(),
            };
            let Ok(conn) = rustls::ServerConnection::new(config.clone()) else {
                continue;
            };
            let mut reader = BufReader::new(rustls::StreamOwned::new(conn, io));
            worker_stage.store(0, Ordering::SeqCst);
            let Some(request) =
                read_request_observed(&mut reader, Some(&request_progress), Some(&worker_stage))
            else {
                continue;
            };
            if reader.get_ref().sock.check().is_err() {
                continue;
            }
            log.lock().unwrap().push(request.clone());
            let tls = reader.get_mut();
            if let Some((status, json)) = responder(&request) {
                // A complete request may deliberately hold its response while a
                // test observes admission. Only actual response I/O is bounded.
                tls.sock.deadline = tls.sock.clock.now() + Duration::from_secs(5);
                let retry = if status == 503 {
                    retry_after
                        .map(|s| format!("Retry-After: {s}\r\n"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let _ = write!(
                    tls,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{retry}Content-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = tls.flush();
            }
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
    });
    Fake {
        url,
        seen,
        stop,
        request_progress: progress,
        request_stage,
        transport_progress,
        io_error,
        thread: Some(thread),
        _trust: trust,
    }
}

pub fn ok(data: serde_json::Value) -> Option<(u16, String)> {
    Some((
        200,
        serde_json::json!({"ok": true, "data": data}).to_string(),
    ))
}

pub fn fail(status: u16, code: &str) -> Option<(u16, String)> {
    Some((
        status,
        serde_json::json!({"ok": false, "error": {"code": code, "message": code}}).to_string(),
    ))
}

/// The enrollment routes, like the Engine: the issued record echoes the
/// request's key and ref.
pub fn enrollment(request: &Seen) -> Option<(u16, String)> {
    if matches!(
        request.path.as_str(),
        "/v1/agent/sender-incarnation/challenge" | "/v1/agent/sender-incarnation/enroll"
    ) && request.method != "POST"
    {
        return fail(405, "method_not_allowed");
    }
    let body: serde_json::Value = serde_json::from_slice(&request.body).ok()?;
    match request.path.as_str() {
        "/v1/agent/sender-incarnation/challenge" => ok(serde_json::json!({
            "challenge_id": "ch-1", "challenge": "nonce",
            "expires_at": "2099-01-01T00:00:00.000Z",
            "workspace_id": "4242", "agent_id": "300000000000000001",
        })),
        "/v1/agent/sender-incarnation/enroll" => ok(serde_json::json!({"sender_incarnation": {
            "id": "si_tls_1", "issued_at": "2026-12-01T09:00:00.000Z",
            "workspace_id": "4242", "agent_id": "300000000000000001",
            "approved_enrollment_ref": body["approved_enrollment_ref"],
            "runtime_public_key": body["runtime_public_key"],
        }})),
        _ => None,
    }
}

/// A receipt can only be recovered using the original authenticated SEND
/// tuple. The digest is Intent::digest(), never the encoded header/signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedOperation {
    pub request_key: String,
    pub incarnation_id: String,
    pub original_proof_sha256: String,
    pub message_id: String,
}

impl AcceptedOperation {
    /// The fixture enrollment pins these upstream IDs. Verify the signature
    /// and exact POST path/body/key before recording an accepted operation.
    pub fn from_verified_send(r: &Seen, public_key: &str, message_id: &str) -> Option<Self> {
        use agent_relay_node::relay::op_sender::Intent;
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let proof: serde_json::Value =
            serde_json::from_slice(&b64.decode(r.header("Relay-Sender-Proof")?).ok()?).ok()?;
        let text = |key: &str| proof[key].as_str();
        if r.method != "POST"
            || proof["v"] != 3
            || text("workspace_id")? != "4242"
            || text("agent_id")? != "300000000000000001"
            || text("method")? != "POST"
            || text("path")? != r.path
            || Some(text("request_key")?) != r.header("Idempotency-Key")
            || Some(text("incarnation_id")?) != r.header("Relay-Sender-Incarnation")
        {
            return None;
        }
        let intent = Intent::new(
            text("workspace_id")?,
            text("agent_id")?,
            text("incarnation_id")?,
            text("request_key")?,
            &r.path,
            &r.body,
        )
        .ok()?;
        if text("body_sha256")? != agent_relay_node::relay::op_sender::sha256_hex(&r.body) {
            return None;
        }
        let key = b64.decode(public_key).ok()?;
        let signature = b64.decode(text("signature")?).ok()?;
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
            .verify(intent.transcript().as_bytes(), &signature)
            .ok()?;
        Some(Self {
            request_key: text("request_key")?.into(),
            incarnation_id: text("incarnation_id")?.into(),
            original_proof_sha256: intent.digest(),
            message_id: message_id.into(),
        })
    }

    pub fn matches_lookup(&self, body: &serde_json::Value) -> bool {
        body["request_key"].as_str() == Some(self.request_key.as_str())
            && body["incarnation_id"].as_str() == Some(self.incarnation_id.as_str())
            && body["original_proof_sha256"].as_str() == Some(self.original_proof_sha256.as_str())
    }
}

/// relaygate's OP sender behaviour that matters to Core, after relaygate
/// 51a41b02 `src/op-sender.ts`, in front of an Engine with idempotent sends:
///
/// - only a currently valid Gate token is accepted (401 otherwise);
///   `POST /v1/register` issues a new token for the same agent;
/// - an enroll or renew binds the incarnation to the exact token it came
///   with (after Control's approval, here `control_up`); a renewal must
///   name the current incarnation and keep the runtime key, and the
///   incarnation is preserved;
/// - a protected send needs its bearer bound to the proof's incarnation
///   (403 `sender_incarnation_invalid` otherwise) and asks the outcome
///   first: an accepted original is answered again, never sent twice;
/// - the outcome route needs POST and a valid token, without a current binding.
#[derive(Default)]
pub struct GateModel {
    pub state: Mutex<GateState>,
}

#[derive(Default)]
pub struct GateState {
    /// Gate-local registration ID; never an upstream participant ID.
    pub agent_id: String,
    /// Optional upstream self-ID override. The default matches enrollment's
    /// upstream actor and the default private conversation participants.
    pub upstream_agent_id: Option<String>,
    /// Tokens relaygate currently accepts.
    pub valid: std::collections::HashSet<String>,
    /// Token → the incarnation it is bound to.
    pub bindings: std::collections::HashMap<String, String>,
    pub epoch: Option<String>,
    pub runtime_key: Option<String>,
    /// Idempotency key → accepted message id (each acceptance is one message).
    pub accepted: std::collections::HashMap<String, String>,
    /// Immutable original SEND identity, written only on a verified acceptance.
    pub accepted_operations: std::collections::HashMap<String, AcceptedOperation>,
    pub registers: usize,
    pub register_down: bool,
    pub control_down: bool,
    /// A renewal answers with a different incarnation (never adopted).
    pub renew_changes_epoch: bool,
    /// Keys whose acceptance answer is lost.
    pub drop_answer: std::collections::HashSet<String>,
    /// Expire the bearer right after accepting (before the lost answer).
    pub expire_on_accept: bool,
    /// Reject exactly one protected send before acceptance.
    pub refuse_send_once: std::collections::HashSet<String>,
    /// Keys refused with a plain 403 (no documented code).
    pub forbid: std::collections::HashSet<String>,
    /// The outcome route is unavailable (503).
    pub outcome_down: bool,
    /// Once, after a successful enrollment binding, before answering it.
    pub on_next_binding: Option<Box<dyn FnMut() + Send>>,
    pub deleted_originals: std::collections::HashSet<String>,
    /// How long a protected send takes to be answered.
    pub send_delay: Duration,
    /// Control goes down as soon as a registration renewal is issued.
    pub control_down_on_register: bool,
    /// A token stops being accepted as soon as a renewal has bound it.
    pub expire_after_binding: bool,
    /// Keys refused for good (409 `sender_incarnation_stale`).
    pub stale: std::collections::HashSet<String>,
    /// Run when a registration is issued (fault injection).
    pub on_register: Option<Box<dyn FnMut() + Send>>,
    /// Once a registration is issued, `/v1/dm/conversations` answers this
    /// listing (a conversation that changed during the renewal).
    pub conversations_after_register: Option<serde_json::Value>,
    pub conversations: Option<serde_json::Value>,
    /// Ordinary authenticated self lookup in the upstream ID domain.
    /// An override is a complete HTTP response, for identity/error tests.
    pub conversation_self_response: Option<(u16, String)>,
    /// Bearers relaygate refuses (401) when binding (enroll/renew), though
    /// it accepts them elsewhere.
    pub refuse_binding: std::collections::HashSet<String>,
    /// Once a registration is issued, a conversation lookup waits this long
    /// and is refused (401).
    pub conversations_refused_after_register: Option<Duration>,
    /// Runs on the first conversation lookup after a registration is issued
    /// (fault injection during a post-renewal destination check).
    pub on_conversations_after_register: Option<Box<dyn FnMut() + Send>>,
    /// Runs on the next conversation lookup (authenticated), once.
    pub on_next_conversations: Option<Box<dyn FnMut() + Send>>,
    /// The next outcome lookup is refused (401), once.
    pub refuse_outcome_once: bool,
    /// Holds each protected send, once it has arrived, until released.
    pub send_hold: Option<std::sync::Arc<SendHold>>,
}

/// A protected send held at the fake: the test sees it arrive, then
/// releases its answer.
#[derive(Default)]
pub struct SendHold {
    // Arrived, explicitly released, and actual wait returned (including the
    // unchanged safety timeout). Historical arrival alone is not holding.
    state: Mutex<(bool, bool, bool)>,
    changed: std::sync::Condvar,
}

impl SendHold {
    /// Bounded: a test that fails before releasing never hangs the fake
    /// (whose teardown joins this thread).
    fn arrive_and_wait(&self) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.0 = true;
        g.2 = false;
        self.changed.notify_all();
        let (mut g, _) = self
            .changed
            .wait_timeout_while(g, std::time::Duration::from_secs(30), |g| !g.1)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Observe the REAL wait return, not a test's predicted completion.
        // This also marks the safety-expiry path when nobody released it.
        g.2 = true;
    }

    /// Snapshot: the actual entered wait has neither been released nor
    /// returned through its safety timeout. This is not acceptance proof.
    pub fn holding(&self) -> bool {
        let g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.0 && !g.1 && !g.2
    }

    // Test assertion callback only: hold-state remains locked while the
    // finite Gate mutation records revocation. The responder drops Gate
    // state before entering this hold; never acquire this under Gate state.
    #[cfg(test)]
    fn while_holding<T>(&self, observe: impl FnOnce() -> T) -> Option<T> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.0 || state.1 || state.2 {
            return None;
        }
        Some(observe())
    }

    /// Whether a send has arrived, waiting at most `within`.
    pub fn arrived(&self, within: std::time::Duration) -> bool {
        let g = self.state.lock().unwrap();
        let (g, _) = self
            .changed
            .wait_timeout_while(g, within, |g| !g.0)
            .unwrap();
        g.0
    }

    pub fn release(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1 = true;
        self.changed.notify_all();
    }

    /// Releases the hold when dropped, so a failed assertion (a panic)
    /// releases it before the fake is torn down.
    pub fn release_on_drop(self: &std::sync::Arc<Self>) -> HoldRelease {
        HoldRelease(self.clone())
    }
}

/// See [`SendHold::release_on_drop`].
pub struct HoldRelease(std::sync::Arc<SendHold>);

impl Drop for HoldRelease {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl GateModel {
    pub fn answer(&self, r: &Seen) -> Option<(u16, String)> {
        let mut g = self.state.lock().unwrap();
        let bearer = r
            .header("Authorization")
            .and_then(|a| a.strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_string();
        let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap_or_default();
        let key = r.header("Idempotency-Key").unwrap_or_default().to_string();
        match r.path.as_str() {
            "/v1/register" => {
                if r.method != "POST" {
                    return fail(405, "method_not_allowed");
                }
                // relaygate registers with the device credential only.
                if !bearer.starts_with("sh_at_") {
                    return fail(401, "relaygate_unauthenticated");
                }
                if g.register_down {
                    return fail(503, "unavailable");
                }
                g.registers += 1;
                if let Some(listing) = g.conversations_after_register.take() {
                    g.conversations = Some(listing);
                }
                if g.control_down_on_register {
                    g.control_down = true;
                }
                let token = format!("rg_codex-api_renewed_{}", g.registers);
                g.valid.insert(token.clone());
                if let Some(hook) = g.on_register.as_mut() {
                    hook();
                }
                ok(serde_json::json!({
                    "token": token, "expires_at": "2099-01-01T00:00:00Z", "gid": 4201,
                    "agent_id": g.agent_id, "user_id": "user_fake",
                }))
            }
            // relaygate's own authentication answer for a bearer it does
            // not accept.
            _ if !g.valid.contains(&bearer) => fail(401, "relaygate_unauthenticated"),
            "/v1/agent/sender-incarnation/challenge" | "/v1/agent/sender-incarnation/enroll"
                if r.method != "POST" =>
            {
                fail(405, "method_not_allowed")
            }
            "/v1/agent/sender-incarnation/outcome" if r.method != "POST" => {
                fail(405, "method_not_allowed")
            }
            "/v1/agent" if r.method != "GET" => fail(405, "method_not_allowed"),
            "/v1/agent" => g
                .conversation_self_response
                .clone()
                .or_else(|| ok(serde_json::json!({"id": g.upstream_agent_id.as_deref().unwrap_or("300000000000000001")}))),
            // Authenticated fault injection: only a bearer relaygate accepts
            // reaches (or consumes) these.
            "/v1/dm/conversations" if r.method != "GET" => fail(405, "method_not_allowed"),
            "/v1/dm/conversations"
                if g.registers > 0 && g.conversations_refused_after_register.is_some() =>
            {
                let wait = g.conversations_refused_after_register.unwrap_or_default();
                drop(g);
                std::thread::sleep(wait);
                fail(401, "relaygate_unauthenticated")
            }
            "/v1/agent/sender-incarnation/outcome" if g.refuse_outcome_once => {
                g.refuse_outcome_once = false;
                fail(401, "relaygate_unauthenticated")
            }
            "/v1/dm/conversations" => {
                if let Some(mut hook) = g.on_next_conversations.take() {
                    hook();
                }
                if g.registers > 0 {
                    if let Some(mut hook) = g.on_conversations_after_register.take() {
                        hook();
                    }
                }
                let listing = g.conversations.clone().unwrap_or_else(|| serde_json::json!([{
                    "id": "dm_kpair", "type": "1:1", "unread_count": 0,
                    "participants": [
                        {"agent_id": g.upstream_agent_id.as_deref().unwrap_or("300000000000000001"), "agent_name": "codex-api"},
                        {"agent_id": "agent-alice", "agent_name": "alice"}
                    ]
                }]));
                ok(listing)
            }
            "/v1/agent/sender-incarnation/challenge" => enrollment(r),
            "/v1/agent/sender-incarnation/enroll" if g.refuse_binding.contains(&bearer) => {
                fail(401, "relaygate_unauthenticated")
            }
            "/v1/agent/sender-incarnation/enroll" => {
                if g.control_down {
                    return fail(503, "sender_incarnation_unavailable");
                }
                let renew = match body["operation"].as_str() {
                    Some("enroll") => false,
                    Some("renew") => true,
                    _ => return fail(400, "sender_enrollment_invalid"),
                };
                let public_key = body["runtime_public_key"].as_str().map(str::to_string);
                if body["operation"] == "enroll" && public_key.as_deref().is_none_or(str::is_empty)
                {
                    return fail(400, "sender_enrollment_invalid");
                }
                if renew
                    && (g.epoch.is_none()
                        || g.runtime_key.is_none()
                        || public_key.is_none()
                        || body["expected_current_id"].as_str() != g.epoch.as_deref()
                        || public_key != g.runtime_key
                        || g.bindings
                            .get(&bearer)
                            .is_some_and(|e| Some(e) != g.epoch.as_ref()))
                {
                    return fail(409, "sender_enrollment_conflict");
                }
                let epoch = if renew && g.renew_changes_epoch {
                    "si_tls_2".to_string()
                } else {
                    g.epoch.clone().unwrap_or_else(|| "si_tls_1".into())
                };
                if !g.renew_changes_epoch || !renew {
                    g.epoch = Some(epoch.clone());
                    g.runtime_key = public_key;
                    g.bindings.insert(bearer.clone(), epoch.clone());
                    if let Some(mut hook) = g.on_next_binding.take() {
                        hook();
                    }
                    if renew && g.expire_after_binding {
                        g.valid.remove(&bearer);
                        // Longer than Core's spacing between renewals, so
                        // only the per-send budget can stop a second one.
                        std::thread::sleep(Duration::from_millis(1_200));
                    }
                }
                ok(serde_json::json!({"sender_incarnation": {
                    "id": epoch, "issued_at": "2026-12-01T09:00:00.000Z",
                    "workspace_id": "4242", "agent_id": "300000000000000001",
                    "approved_enrollment_ref": body["approved_enrollment_ref"],
                    "runtime_public_key": body["runtime_public_key"],
                }}))
            }
            "/v1/agent/sender-incarnation/outcome" if g.outcome_down => {
                fail(503, "sender_incarnation_unavailable")
            }
            "/v1/agent/sender-incarnation/outcome" => {
                let key = body["request_key"].as_str().unwrap_or_default();
                let Some(original) = g.accepted_operations.get(key) else {
                    return ok(serde_json::json!({"status": "missing"}));
                };
                if !original.matches_lookup(&body) {
                    return fail(409, "sender_incarnation_conflict");
                }
                if g.deleted_originals.contains(key) {
                    return fail(410, "sender_original_unavailable");
                }
                ok(serde_json::json!({
                    "status": "accepted", "message_id": original.message_id,
                    "outcome": {"id": original.message_id},
                }))
            }
            path if path == "/v1/dm" || path.ends_with("/replies") => {
                if r.method != "POST" {
                    return fail(405, "method_not_allowed");
                }
                if g.refuse_send_once.remove(&key) {
                    g.valid.remove(&bearer);
                    return fail(401, "relaygate_unauthenticated");
                }
                if g.forbid.contains(&key) {
                    return fail(403, "forbidden");
                }
                if g.stale.contains(&key) {
                    return fail(409, "sender_incarnation_stale");
                }
                if !g.send_delay.is_zero() {
                    std::thread::sleep(g.send_delay);
                }
                if let Some(hold) = g.send_hold.clone() {
                    drop(g);
                    hold.arrive_and_wait();
                    g = self.state.lock().unwrap();
                }
                if !g.valid.contains(&bearer) {
                    return fail(401, "relaygate_unauthenticated");
                }
                let incarnation = r.header("Relay-Sender-Incarnation").unwrap_or_default();
                if g.bindings.get(&bearer).map(String::as_str) != Some(incarnation) {
                    return fail(403, "sender_incarnation_invalid");
                }
                let next = format!("5000000000000000{:02}", g.accepted.len() + 1);
                let id = g.accepted.get(&key).cloned().unwrap_or(next);
                let Some(original) = g.runtime_key.as_deref().and_then(|public_key| {
                    AcceptedOperation::from_verified_send(r, public_key, &id)
                }) else {
                    return fail(403, "sender_incarnation_invalid");
                };
                if let Some(prior) = g.accepted_operations.get(&key) {
                    if prior != &original {
                        return fail(409, "sender_incarnation_conflict");
                    }
                    if g.deleted_originals.contains(&key) {
                        return fail(410, "sender_original_unavailable");
                    }
                } else {
                    g.accepted_operations.insert(key.clone(), original);
                    g.accepted.insert(key.clone(), id.clone());
                }
                if g.drop_answer.remove(&key) {
                    if g.expire_on_accept {
                        g.valid.remove(&bearer);
                    }
                    return None;
                }
                Some((
                    201,
                    serde_json::json!({"ok": true, "data": {"id": id, "message": {"id": id}}})
                        .to_string(),
                ))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;
    use serde_json::Value;
    fn request(method: &str, path: &str, body: Value) -> Seen {
        Seen {
            method: method.into(),
            path: path.into(),
            headers: vec![("Authorization".into(), "Bearer rg_fixture".into())],
            body: serde_json::to_vec(&body).unwrap(),
        }
    }
    #[test]
    fn eof_and_incomplete_headers_are_not_http_requests() {
        for bytes in [
            b"".as_slice(),
            b"GET /v1/agent",
            b"GET /v1/agent HTTP/1.1\r\n",
            b"GET /v1/agent HTTP/1.1\r\nHost: localhost\r\n",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nx",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\ntRaNsFeR-EnCoDiNg: chunked\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\ncontent-length: 2\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nCoNtEnT-LeNgTh: 0\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\ncontent-length: invalid\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: +2\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length :2\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\n: 2\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nBad Header: 2\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nBad\tHeader: 2\r\n\r\n{}",
        ] {
            assert!(read_request(&mut std::io::Cursor::new(bytes)).is_none());
        }
        let empty = read_request(&mut std::io::Cursor::new(
            b"GET /v1/agent HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ))
        .unwrap();
        assert_eq!(
            (empty.method.as_str(), empty.path.as_str(), empty.body),
            ("GET", "/v1/agent", vec![])
        );
        let body = read_request(&mut std::io::Cursor::new(
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}",
        ))
        .unwrap();
        assert_eq!(body.body, b"{}");
    }

    #[test]
    fn oversized_bodies_are_refused_before_reading_and_small_requests_still_parse() {
        for length in [MAX_REQUEST_BODY + 1, (isize::MAX as usize) + 1, usize::MAX] {
            let head = format!(
                "POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n"
            );
            let mut bytes = head.as_bytes().to_vec();
            bytes.push(b'x');
            let mut reader = std::io::Cursor::new(bytes);
            assert!(read_request(&mut reader).is_none());
            assert_eq!(
                reader.position(),
                head.len() as u64,
                "oversize body is not read or allocated"
            );
        }
        let mut boundary = format!(
            "POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            MAX_REQUEST_BODY
        )
        .into_bytes();
        boundary.extend(std::iter::repeat_n(b'x', MAX_REQUEST_BODY));
        assert_eq!(
            read_request(&mut std::io::Cursor::new(boundary))
                .unwrap()
                .body
                .len(),
            MAX_REQUEST_BODY
        );
        for bytes in [
            b"GET /v1/agent HTTP/1.1\r\nHost: localhost\r\n\r\n".as_slice(),
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}".as_slice(),
        ] {
            assert!(
                read_request(&mut std::io::Cursor::new(bytes)).is_some(),
                "valid after oversized input"
            );
        }
    }

    fn tls_client(url: &str) -> rustls::StreamOwned<rustls::ClientConnection, std::net::TcpStream> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(A.ca.to_vec())).unwrap();
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let conn =
            rustls::ClientConnection::new(Arc::new(cfg), "127.0.0.1".try_into().unwrap()).unwrap();
        let tcp = std::net::TcpStream::connect(url.trim_start_matches("https://")).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut stream = rustls::StreamOwned::new(conn, tcp);
        stream.conn.complete_io(&mut stream.sock).unwrap();
        stream
    }
    fn wait_until(mut condition: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(Instant::now() < end, "fixture witness not observed");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    #[test]
    fn fixture_header_budget_and_field_names_preserve_complete_requests() {
        let long = format!(
            "GET / HTTP/1.1\r\nX-Long: {}\r\n\r\n",
            "x".repeat(MAX_REQUEST_HEADERS)
        );
        let mut reader = std::io::Cursor::new(long.as_bytes());
        assert!(read_request(&mut reader).is_none());
        assert_eq!(reader.position(), MAX_REQUEST_HEADERS as u64);
        for raw in [
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length:2\r\n\r\n{}".as_slice(),
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\ncOnTeNt-LeNgTh:\t2 \t\r\n\r\n{}"
                .as_slice(),
        ] {
            assert_eq!(
                read_request(&mut std::io::Cursor::new(raw)).unwrap().body,
                b"{}"
            );
        }
        let fake = start(Box::new(|_| ok(serde_json::json!({"complete":true}))));
        for raw in [
            b"GET /v1/agent HTTP/1.1\r\nHost: localhost\r\n\r\n".as_slice(),
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length:2\r\n\r\n{}".as_slice(),
        ] {
            let mut client = tls_client(&fake.url);
            client.write_all(raw).unwrap();
            client.flush().unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "));
            assert!(response.contains("\"complete\":true"));
        }
        assert_eq!(fake.seen.lock().unwrap().len(), 2);
        assert_eq!(fake.seen.lock().unwrap()[1].body, b"{}");
    }
    #[test]
    fn complete_fixture_response_may_be_held_beyond_its_request_budget() {
        let epoch = Instant::now();
        let clock = Arc::new(Mutex::new(epoch));
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let fake = start_configured_clock(
            &A,
            Some(A.ca),
            Box::new(move |_| {
                entered_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("actual responder release");
                ok(serde_json::json!({"released":true}))
            }),
            None,
            Duration::from_millis(400),
            FixtureClock::Controlled(clock.clone()),
        );
        let mut client = tls_client(&fake.url);
        client
            .write_all(b"GET /v1/agent HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        client.flush().unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("complete request reached responder before advancing controlled deadline");
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        *clock.lock().unwrap() = epoch + Duration::from_millis(550);
        release_tx.send(()).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 "));
        assert!(response.contains("\"released\":true"));
        assert_eq!(*fake.io_error.lock().unwrap(), None);
    }
    #[test]
    fn fixture_teardown_interrupts_partial_headers_and_bodies_without_timeout() {
        for raw in [
            b"GET /v1/agent HTTP/1.1\r\nX-Held: ".as_slice(),
            b"POST /v1/dm HTTP/1.1\r\nHost: localhost\r\nContent-Length:9\r\n\r\nx".as_slice(),
        ] {
            let fake = start(Box::new(|_| panic!("incomplete request reached responder")));
            let mut client = tls_client(&fake.url);
            client.write_all(raw).unwrap();
            client.flush().unwrap();
            if raw.starts_with(b"POST ") {
                wait_until(|| {
                    fake.request_stage.load(Ordering::SeqCst) == 2
                        && fake.request_progress.load(Ordering::SeqCst) >= raw.len()
                });
                assert!(
                    fake.seen.lock().unwrap().is_empty(),
                    "one body byte cannot complete nine-byte body"
                );
            } else {
                wait_until(|| {
                    fake.request_stage.load(Ordering::SeqCst) == 1
                        && fake.request_progress.load(Ordering::SeqCst) >= raw.len()
                });
                assert!(
                    fake.seen.lock().unwrap().is_empty(),
                    "parser remains in incomplete header phase"
                );
            }
            let seen = fake.seen.clone();
            let error = fake.io_error.clone();
            assert_eq!(*error.lock().unwrap(), None);
            let start = Instant::now();
            drop(fake);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "guard waited for five-second request deadline"
            );
            assert_eq!(
                *error.lock().unwrap(),
                Some(std::io::ErrorKind::ConnectionAborted)
            );
            assert!(seen.lock().unwrap().is_empty());
            drop(client);
        }
    }
    #[test]
    fn fixture_total_request_deadline_expires_while_header_bytes_keep_arriving() {
        let epoch = Instant::now();
        let controlled = Arc::new(Mutex::new(epoch));
        let fake = start_configured_clock(
            &A,
            Some(A.ca),
            Box::new(|_| panic!("partial request admitted")),
            None,
            Duration::from_millis(400),
            FixtureClock::Controlled(controlled.clone()),
        );
        let mut client = tls_client(&fake.url);
        let prefix = b"GET / HTTP/1.1\r\nX-Dribble: ";
        client.write_all(prefix).unwrap();
        client.flush().unwrap();
        let mut plaintext = prefix.len();
        wait_until(|| fake.request_progress.load(Ordering::SeqCst) >= plaintext);
        for milliseconds in [100, 200, 390] {
            *controlled.lock().unwrap() = epoch + Duration::from_millis(milliseconds);
            client.write_all(b"x").unwrap();
            client.flush().unwrap();
            plaintext += 1;
            // Only parser-observed DECRYPTED bytes from this write satisfy the
            // next boundary; leftover handshake/TLS-record traffic cannot.
            wait_until(|| fake.request_progress.load(Ordering::SeqCst) >= plaintext);
            assert_eq!(*fake.io_error.lock().unwrap(), None);
        }
        // Only11ms since the witnessed final read, but401ms since acceptance.
        // An idle/restarted400ms budget cannot expire; the absolute one must.
        *controlled.lock().unwrap() = epoch + Duration::from_millis(401);
        wait_until(|| fake.io_error.lock().unwrap().is_some());
        assert_eq!(
            *fake.io_error.lock().unwrap(),
            Some(std::io::ErrorKind::TimedOut)
        );
        assert!(fake.seen.lock().unwrap().is_empty());
    }

    fn signed_gate_request(
        pair: &ring::signature::Ed25519KeyPair,
        request_key: &str,
        incarnation: &str,
        text: &str,
    ) -> (Seen, agent_relay_node::relay::op_sender::Intent) {
        use agent_relay_node::relay::op_sender::{sha256_hex, Intent};
        use base64::Engine as _;
        let body = serde_json::to_vec(&serde_json::json!({"to":"alice", "text":text})).unwrap();
        let intent = Intent::new(
            "4242",
            "300000000000000001",
            incarnation,
            request_key,
            "/v1/dm",
            &body,
        )
        .unwrap();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let proof = serde_json::json!({
            "v":3, "workspace_id":"4242", "agent_id":"300000000000000001",
            "incarnation_id":incarnation, "request_key":request_key,
            "method":"POST", "path":"/v1/dm", "body_sha256":sha256_hex(&body),
            "signature":b64.encode(pair.sign(intent.transcript().as_bytes()).as_ref()),
        });
        let mut post = request("POST", "/v1/dm", Value::Null);
        post.body = body;
        post.headers.extend([
            ("Idempotency-Key".into(), request_key.into()),
            ("Relay-Sender-Incarnation".into(), incarnation.into()),
            (
                "Relay-Sender-Proof".into(),
                b64.encode(serde_json::to_vec(&proof).unwrap()),
            ),
        ]);
        (post, intent)
    }

    fn gate_with_signing_key() -> (GateModel, ring::signature::Ed25519KeyPair) {
        use base64::Engine as _;
        use ring::signature::{Ed25519KeyPair, KeyPair as _};
        let bytes = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(bytes.as_ref()).unwrap();
        let model = GateModel::default();
        {
            let mut g = model.state.lock().unwrap();
            g.valid.insert("rg_fixture".into());
            g.epoch = Some("si_fixture".into());
            g.bindings.insert("rg_fixture".into(), "si_fixture".into());
            g.runtime_key = Some(
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pair.public_key().as_ref()),
            );
        }
        (model, pair)
    }

    #[test]
    fn incomplete_enrollment_preserves_binding_and_signed_sends() {
        let (model, pair) = gate_with_signing_key();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hit = hits.clone();
        model.state.lock().unwrap().on_next_binding = Some(Box::new(move || {
            hit.fetch_add(1, Ordering::SeqCst);
        }));
        let original = {
            let g = model.state.lock().unwrap();
            (g.bindings.clone(), g.epoch.clone(), g.runtime_key.clone())
        };
        for key in [None, Some("")] {
            let mut body =
                serde_json::json!({"operation":"enroll", "approved_enrollment_ref":"test-ref"});
            if let Some(key) = key {
                body["runtime_public_key"] = key.into();
            }
            assert_eq!(
                model
                    .answer(&request(
                        "POST",
                        "/v1/agent/sender-incarnation/enroll",
                        body
                    ))
                    .unwrap()
                    .0,
                400
            );
            let g = model.state.lock().unwrap();
            assert_eq!(
                (g.bindings.clone(), g.epoch.clone(), g.runtime_key.clone()),
                original
            );
            assert!(g.on_next_binding.is_some());
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        }
        let (signed, _) = signed_gate_request(
            &pair,
            "after-incomplete-enroll",
            "si_fixture",
            "still bound",
        );
        assert_eq!(model.answer(&signed).unwrap().0, 201);
        let key = original.2.as_ref().unwrap();
        for operation in ["enroll", "renew"] {
            assert_eq!(model.answer(&request("POST", "/v1/agent/sender-incarnation/enroll", serde_json::json!({
                "operation":operation, "expected_current_id":"si_fixture", "runtime_public_key":key, "approved_enrollment_ref":"test-ref"
            }))).unwrap().0, 200);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn non_post_send_cannot_consume_refusal_or_revoke_the_bearer() {
        let (model, pair) = gate_with_signing_key();
        let (post, _) = signed_gate_request(&pair, "method-fault", "si_fixture", "original");
        model
            .state
            .lock()
            .unwrap()
            .refuse_send_once
            .insert("method-fault".into());
        for method in ["GET", "PUT", "PATCH", "DELETE"] {
            let mut invalid = post.clone();
            invalid.method = method.into();
            assert_eq!(model.answer(&invalid).unwrap().0, 405);
            let g = model.state.lock().unwrap();
            assert!(g.valid.contains("rg_fixture"));
            assert!(g.refuse_send_once.contains("method-fault"));
            assert!(g.accepted.is_empty() && g.accepted_operations.is_empty());
        }
        assert_eq!(
            model.answer(&post).unwrap().0,
            401,
            "the first actual POST still consumes its configured refusal"
        );
        {
            let mut g = model.state.lock().unwrap();
            assert!(!g.valid.contains("rg_fixture"));
            assert!(!g.refuse_send_once.contains("method-fault"));
            g.valid.insert("rg_fixture".into());
        }
        assert_eq!(
            model.answer(&post).unwrap().0,
            201,
            "later restored valid POST still verifies and accepts"
        );
    }

    #[test]
    fn unknown_enrollment_operations_preserve_the_existing_signed_binding() {
        let (model, pair) = gate_with_signing_key();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hit = hits.clone();
        model.state.lock().unwrap().on_next_binding = Some(Box::new(move || {
            hit.fetch_add(1, Ordering::SeqCst);
        }));
        let original = {
            let g = model.state.lock().unwrap();
            (g.bindings.clone(), g.epoch.clone(), g.runtime_key.clone())
        };
        for operation in [
            None,
            Some(Value::Null),
            Some(serde_json::json!(7)),
            Some(serde_json::json!("refresh")),
            Some(serde_json::json!("")),
        ] {
            for with_key in [false, true] {
                let mut body = serde_json::json!({"approved_enrollment_ref":"test-ref"});
                if let Some(op) = operation.clone() {
                    body["operation"] = op;
                }
                if with_key {
                    body["runtime_public_key"] = serde_json::json!("wrong-fixture-key");
                }
                assert_eq!(
                    model
                        .answer(&request(
                            "POST",
                            "/v1/agent/sender-incarnation/enroll",
                            body
                        ))
                        .unwrap()
                        .0,
                    400
                );
                let g = model.state.lock().unwrap();
                assert_eq!(
                    (g.bindings.clone(), g.epoch.clone(), g.runtime_key.clone()),
                    original
                );
                assert!(g.on_next_binding.is_some());
                assert_eq!(hits.load(Ordering::SeqCst), 0);
            }
        }
        let (post, _) = signed_gate_request(
            &pair,
            "after-invalid-operation",
            "si_fixture",
            "still original",
        );
        assert_eq!(model.answer(&post).unwrap().0, 201);
        for operation in ["enroll", "renew"] {
            assert_eq!(model.answer(&request("POST","/v1/agent/sender-incarnation/enroll",serde_json::json!({"operation":operation,"runtime_public_key":original.2,"expected_current_id":"si_fixture","approved_enrollment_ref":"test-ref"}))).unwrap().0,200);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn standalone_enrollment_responder_requires_post_on_both_lifecycle_routes() {
        for path in [
            "/v1/agent/sender-incarnation/challenge",
            "/v1/agent/sender-incarnation/enroll",
        ] {
            for method in ["GET", "PUT", "PATCH", "DELETE"] {
                assert_eq!(
                    enrollment(&request(method, path, serde_json::json!({})))
                        .unwrap()
                        .0,
                    405
                );
            }
            let answer = enrollment(&request(
                "POST",
                path,
                serde_json::json!({
                    "approved_enrollment_ref":"test-ref", "runtime_public_key":"public-test-key",
                }),
            ))
            .unwrap();
            assert_eq!(answer.0, 200);
            assert_eq!(
                serde_json::from_str::<Value>(&answer.1).unwrap()["ok"],
                true
            );
        }
    }

    #[test]
    fn lifecycle_non_post_requests_never_bind_or_consume_hooks() {
        let (model, _) = gate_with_signing_key();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hit = hits.clone();
        {
            let mut g = model.state.lock().unwrap();
            g.refuse_binding.insert("rg_fixture".into());
            g.on_next_binding = Some(Box::new(move || {
                hit.fetch_add(1, Ordering::SeqCst);
            }));
        }
        let original = {
            let g = model.state.lock().unwrap();
            (g.bindings.clone(), g.epoch.clone(), g.runtime_key.clone())
        };
        let body = serde_json::json!({"operation":"enroll", "runtime_public_key":"new-test-key", "approved_enrollment_ref":"test-ref"});
        for method in ["GET", "PUT", "PATCH", "DELETE"] {
            for path in [
                "/v1/agent/sender-incarnation/challenge",
                "/v1/agent/sender-incarnation/enroll",
            ] {
                assert_eq!(
                    model
                        .answer(&request(method, path, body.clone()))
                        .unwrap()
                        .0,
                    405
                );
                let g = model.state.lock().unwrap();
                assert_eq!(
                    (g.bindings.clone(), g.epoch.clone(), g.runtime_key.clone()),
                    original
                );
                assert!(g.on_next_binding.is_some());
                assert!(g.refuse_binding.contains("rg_fixture"));
                assert_eq!(hits.load(Ordering::SeqCst), 0);
            }
        }
        assert_eq!(
            model
                .answer(&request(
                    "POST",
                    "/v1/agent/sender-incarnation/challenge",
                    body.clone()
                ))
                .unwrap()
                .0,
            200
        );
        assert_eq!(
            model
                .answer(&request(
                    "POST",
                    "/v1/agent/sender-incarnation/enroll",
                    body.clone()
                ))
                .unwrap()
                .0,
            401
        );
        model.state.lock().unwrap().refuse_binding.clear();
        assert_eq!(
            model
                .answer(&request(
                    "POST",
                    "/v1/agent/sender-incarnation/enroll",
                    body
                ))
                .unwrap()
                .0,
            200
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let g = model.state.lock().unwrap();
        assert!(g.on_next_binding.is_none());
        assert_eq!(g.runtime_key.as_deref(), Some("new-test-key"));
        assert_eq!(g.bindings.get("rg_fixture"), g.epoch.as_ref());
    }

    #[test]
    fn outcome_recovery_requires_the_actual_accepted_intent_tuple() {
        use agent_relay_node::relay::op_sender::sha256_hex;
        let (model, pair) = gate_with_signing_key();
        let (post, intent) = signed_gate_request(&pair, "original", "si_fixture", "frozen");
        assert_eq!(model.answer(&post).unwrap().0, 201);
        let original = model.state.lock().unwrap().accepted_operations["original"].clone();
        assert_eq!(original.original_proof_sha256, intent.digest());
        assert_ne!(
            original.original_proof_sha256,
            sha256_hex(post.header("Relay-Sender-Proof").unwrap().as_bytes())
        );
        let lookup = serde_json::json!({
            "request_key":"original", "incarnation_id":"si_fixture",
            "original_proof_sha256":intent.digest(),
        });
        let outcome = |body| {
            model
                .answer(&request(
                    "POST",
                    "/v1/agent/sender-incarnation/outcome",
                    body,
                ))
                .unwrap()
        };
        let (status, answer) = outcome(lookup.clone());
        assert_eq!(status, 200);
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["data"]["message_id"], original.message_id);
        for field in ["incarnation_id", "original_proof_sha256"] {
            let mut wrong = lookup.clone();
            wrong[field] = Value::String("wrong".into());
            assert_eq!(outcome(wrong).0, 409, "{field} mismatch");
        }
        for field in ["request_key", "incarnation_id", "original_proof_sha256"] {
            let mut missing = lookup.clone();
            missing.as_object_mut().unwrap().remove(field);
            let (status, answer) = outcome(missing);
            let answer: Value = serde_json::from_str(&answer).unwrap();
            assert!(
                status != 200 || answer["data"]["status"] != "accepted",
                "missing {field}"
            );
        }
        {
            let mut g = model.state.lock().unwrap();
            g.valid.insert("rg_replacement".into());
            g.valid.remove("rg_fixture");
            g.epoch = Some("si_replacement".into());
        }
        let mut replaced = request(
            "POST",
            "/v1/agent/sender-incarnation/outcome",
            lookup.clone(),
        );
        replaced.headers[0].1 = "Bearer rg_replacement".into();
        assert_eq!(
            model.answer(&replaced).unwrap().0,
            200,
            "valid replacement bearer recovers the OLD tuple without a current-epoch binding"
        );
        model
            .state
            .lock()
            .unwrap()
            .deleted_originals
            .insert("original".into());
        assert_eq!(model.answer(&replaced).unwrap().0, 410);
        for field in ["incarnation_id", "original_proof_sha256"] {
            let mut wrong_lookup = lookup.clone();
            wrong_lookup[field] = Value::String("wrong".into());
            let mut wrong_deleted = replaced.clone();
            wrong_deleted.body = serde_json::to_vec(&wrong_lookup).unwrap();
            assert_eq!(
                model.answer(&wrong_deleted).unwrap().0,
                409,
                "deleted original still checks {field}"
            );
        }
        let mut never = replaced;
        never.body = serde_json::to_vec(&serde_json::json!({
            "request_key":"never-accepted", "incarnation_id":"si_fixture",
            "original_proof_sha256":intent.digest(),
        }))
        .unwrap();
        model
            .state
            .lock()
            .unwrap()
            .deleted_originals
            .insert("never-accepted".into());
        let (status, body) = model.answer(&never).unwrap();
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["data"]["status"],
            "missing"
        );
    }

    #[test]
    fn outcomes_require_post_before_faults_and_keep_replacement_bearer_recovery() {
        for phase in [
            "accepted",
            "missing",
            "deleted",
            "unavailable",
            "refused-once",
        ] {
            let (model, pair) = gate_with_signing_key();
            let (post, intent) = signed_gate_request(&pair, "original", "si_fixture", "frozen");
            assert_eq!(model.answer(&post).unwrap().0, 201);
            let original_id = model.state.lock().unwrap().accepted["original"].clone();
            {
                let mut g = model.state.lock().unwrap();
                g.valid.remove("rg_fixture");
                g.valid.insert("rg_replacement".into());
                g.epoch = Some("si_replacement".into());
                g.outcome_down = phase == "unavailable";
                g.refuse_outcome_once = phase == "refused-once";
                if phase == "deleted" {
                    g.deleted_originals.insert("original".into());
                }
            }
            let body = serde_json::json!({
                "request_key":if phase == "missing" { "never-accepted" } else { "original" },
                "incarnation_id":"si_fixture", "original_proof_sha256":intent.digest(),
            });
            let lookup = |method| {
                let mut r = request(method, "/v1/agent/sender-incarnation/outcome", body.clone());
                r.headers[0].1 = "Bearer rg_replacement".into();
                r
            };
            for method in ["GET", "HEAD", "PUT", "DELETE"] {
                let (status, body) = model.answer(&lookup(method)).unwrap();
                assert_eq!(status, 405, "{method}/{phase}");
                assert_eq!(
                    serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
                    "method_not_allowed"
                );
                let g = model.state.lock().unwrap();
                assert_eq!(
                    g.refuse_outcome_once,
                    phase == "refused-once",
                    "non-POST cannot consume fault injection"
                );
                assert_eq!(g.accepted.len(), 1, "no new acceptance");
            }
            let (status, answer) = model.answer(&lookup("POST")).unwrap();
            let expected = match phase {
                "deleted" => 410,
                "unavailable" => 503,
                "refused-once" => 401,
                _ => 200,
            };
            assert_eq!(status, expected, "valid replacement POST/{phase}");
            let answer: Value = serde_json::from_str(&answer).unwrap();
            if phase == "accepted" {
                assert_eq!(answer["data"]["message_id"], original_id);
            } else if phase == "missing" {
                assert_eq!(answer["data"]["status"], "missing");
            } else if phase == "refused-once" {
                assert!(!model.state.lock().unwrap().refuse_outcome_once);
                let (status, body) = model.answer(&lookup("POST")).unwrap();
                assert_eq!(status, 200);
                assert_eq!(
                    serde_json::from_str::<Value>(&body).unwrap()["data"]["message_id"],
                    original_id
                );
            }
        }
    }

    #[test]
    fn accepted_identity_cannot_be_overwritten_by_a_reused_key() {
        let (model, pair) = gate_with_signing_key();
        let (post, _) = signed_gate_request(&pair, "same", "si_fixture", "original");
        let first = model.answer(&post).unwrap();
        assert_eq!(first.0, 201);
        let accepted = model.state.lock().unwrap().accepted_operations["same"].clone();
        assert_eq!(
            model.answer(&post),
            Some(first),
            "exact same-bound resend preserves the original ID"
        );
        let (changed, _) = signed_gate_request(&pair, "same", "si_fixture", "different body");
        assert_eq!(model.answer(&changed).unwrap().0, 409);
        model
            .state
            .lock()
            .unwrap()
            .bindings
            .insert("rg_fixture".into(), "si_newer".into());
        let (newer, _) = signed_gate_request(&pair, "same", "si_newer", "original");
        assert_eq!(model.answer(&newer).unwrap().0, 409);
        let g = model.state.lock().unwrap();
        assert_eq!(g.accepted_operations["same"], accepted);
        assert_eq!(g.accepted.len(), 1);
    }

    #[test]
    fn an_unverified_post_cannot_create_an_outcome() {
        let (model, pair) = gate_with_signing_key();
        let (mut post, intent) =
            signed_gate_request(&pair, "not-accepted", "si_fixture", "original");
        post.body.extend_from_slice(b" ");
        assert_eq!(
            model.answer(&post).unwrap().0,
            403,
            "signature/body binding is required"
        );
        let g = model.state.lock().unwrap();
        assert!(g.accepted.is_empty() && g.accepted_operations.is_empty());
        drop(g);
        let (status, answer) = model
            .answer(&request(
                "POST",
                "/v1/agent/sender-incarnation/outcome",
                serde_json::json!({
                    "request_key":"not-accepted", "incarnation_id":"si_fixture",
                    "original_proof_sha256":intent.digest(),
                }),
            ))
            .unwrap();
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<Value>(&answer).unwrap()["data"]["status"],
            "missing"
        );
    }

    #[test]
    fn conversation_hooks_preserve_a_configured_shared_listing() {
        for after_register in [false, true] {
            let model = GateModel::default();
            let hook_ran = Arc::new(AtomicBool::new(false));
            let ran = hook_ran.clone();
            let listing = serde_json::json!([{"id":"dm_shared", "participants":[{"agent_id":"one"},{"agent_id":"two"},{"agent_id":"three"}]}]);
            {
                let mut g = model.state.lock().unwrap();
                g.valid.insert("rg_fixture".into());
                g.conversations = Some(listing.clone());
                let hook: Box<dyn FnMut() + Send> = Box::new(move || {
                    ran.store(true, Ordering::SeqCst);
                });
                if after_register {
                    g.registers = 1;
                    g.on_conversations_after_register = Some(hook);
                } else {
                    g.on_next_conversations = Some(hook);
                }
            }
            let (status, body) = model
                .answer(&request("GET", "/v1/dm/conversations", Value::Null))
                .unwrap();
            assert_eq!(status, 200);
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap()["data"],
                listing
            );
            assert!(hook_ran.load(Ordering::SeqCst));
        }
    }
    #[test]
    fn renewal_requires_an_existing_incarnation_and_runtime_key() {
        let model = GateModel::default();
        model
            .state
            .lock()
            .unwrap()
            .valid
            .insert("rg_fixture".into());
        let enroll = |body| {
            model
                .answer(&request(
                    "POST",
                    "/v1/agent/sender-incarnation/enroll",
                    body,
                ))
                .unwrap()
                .0
        };
        assert_eq!(enroll(serde_json::json!({"operation":"renew"})), 409);
        assert_eq!(
            enroll(
                serde_json::json!({"operation":"enroll", "runtime_public_key":"public-key", "approved_enrollment_ref":"approved"})
            ),
            200
        );
        assert_eq!(
            enroll(
                serde_json::json!({"operation":"renew", "runtime_public_key":"public-key", "approved_enrollment_ref":"approved", "expected_current_id":"si_tls_1"})
            ),
            200
        );
        assert_eq!(
            enroll(serde_json::json!({"operation":"renew", "expected_current_id":"si_tls_1"})),
            409
        );
    }

    #[test]
    fn register_rejects_wrong_methods_without_issuing_or_consuming_hooks() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for unavailable in [false, true] {
            let model = GateModel::default();
            let hits = Arc::new(AtomicUsize::new(0));
            let listing = serde_json::json!([{"id":"pending-listing"}]);
            {
                let mut g = model.state.lock().unwrap();
                g.register_down = unavailable;
                g.valid.insert("rg_existing".into());
                g.bindings
                    .insert("rg_existing".into(), "si_existing".into());
                g.conversations_after_register = Some(listing.clone());
                g.control_down_on_register = true;
                let hits = hits.clone();
                g.on_register = Some(Box::new(move || {
                    hits.fetch_add(1, Ordering::SeqCst);
                }));
            }
            let registration = |method: &str, bearer: &str| {
                let mut r = request(
                    method,
                    "/v1/register",
                    serde_json::json!({"name":"fixture"}),
                );
                r.headers[0].1 = format!("Bearer {bearer}");
                r
            };
            for method in ["GET", "HEAD", "PUT", "DELETE"] {
                let (status, body) = model
                    .answer(&registration(method, "sh_at_fixture"))
                    .unwrap();
                assert_eq!(status, 405, "{method}/unavailable={unavailable}");
                assert_eq!(
                    serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
                    "method_not_allowed"
                );
                let g = model.state.lock().unwrap();
                assert_eq!(g.registers, 0);
                assert_eq!(g.valid.len(), 1);
                assert!(g.valid.contains("rg_existing"));
                assert_eq!(g.bindings.len(), 1);
                assert_eq!(g.bindings["rg_existing"], "si_existing");
                assert_eq!(g.conversations_after_register.as_ref(), Some(&listing));
                assert!(g.conversations.is_none() && !g.control_down);
                assert_eq!(g.register_down, unavailable);
                assert_eq!(hits.load(Ordering::SeqCst), 0);
            }
            assert_eq!(
                model
                    .answer(&registration("POST", "rg_existing"))
                    .unwrap()
                    .0,
                401
            );
            if unavailable {
                assert_eq!(
                    model
                        .answer(&registration("POST", "sh_at_fixture"))
                        .unwrap()
                        .0,
                    503
                );
                assert_eq!(hits.load(Ordering::SeqCst), 0);
                model.state.lock().unwrap().register_down = false;
            }
            assert_eq!(
                model
                    .answer(&registration("POST", "sh_at_fixture"))
                    .unwrap()
                    .0,
                200
            );
            let g = model.state.lock().unwrap();
            assert_eq!(g.registers, 1);
            assert_eq!(g.valid.len(), 2);
            assert!(g.valid.contains("rg_codex-api_renewed_1"));
            assert_eq!(g.conversations.as_ref(), Some(&listing));
            assert!(g.conversations_after_register.is_none() && g.control_down);
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn held_signed_send_rechecks_revoked_bearer_before_acceptance() {
        use std::sync::{mpsc, Arc};
        for revoke in [false, true] {
            let (model, pair) = gate_with_signing_key();
            let model = Arc::new(model);
            let (post, _) = signed_gate_request(&pair, "held-original", "si_fixture", "frozen");
            let hold = Arc::new(SendHold::default());
            let release = hold.release_on_drop();
            model.state.lock().unwrap().send_hold = Some(hold.clone());
            let (sent, received) = mpsc::channel();
            let sender = model.clone();
            let worker = std::thread::spawn(move || {
                let _ = sent.send(sender.answer(&post));
            });
            // Release and join even when arrival/completion assertions fail.
            let arrived = hold.arrived(Duration::from_secs(5));
            let decision = arrived
                .then(|| {
                    hold.while_holding(|| {
                        if revoke {
                            let mut g = model.state.lock().unwrap();
                            let removed = g.valid.remove("rg_fixture");
                            let binding_matches = g.bindings.get("rg_fixture").map(String::as_str)
                                == Some("si_fixture");
                            Some((removed, binding_matches))
                        } else {
                            None
                        }
                    })
                })
                .flatten();
            let held_when_decided = decision.is_some();
            let revoked_binding = decision.flatten();
            drop(release);
            let answer = received.recv_timeout(Duration::from_secs(5));
            let joined = worker.join();
            assert!(
                arrived && held_when_decided,
                "actual signed send was still actively held at the revocation/positive decision"
            );
            assert!(
                joined.is_ok(),
                "actual held-send worker joined before assertions"
            );
            assert_eq!(
                revoked_binding,
                revoke.then_some((true, true)),
                "actual bearer removal, with original binding retained, precedes release"
            );
            let (status, _) = answer.unwrap().unwrap();
            assert_eq!(status, if revoke { 401 } else { 201 });
            let g = model.state.lock().unwrap();
            assert_eq!(g.accepted.len(), usize::from(!revoke));
            assert_eq!(g.accepted_operations.len(), usize::from(!revoke));
            if !revoke {
                assert!(g.accepted.contains_key("held-original"));
            }
        }
    }

    #[test]
    fn deleted_original_send_replay_is_gone_after_exact_tuple_validation() {
        let (model, pair) = gate_with_signing_key();
        let (post, intent) = signed_gate_request(&pair, "deleted-send", "si_fixture", "original");
        let accepted = model.answer(&post).unwrap();
        assert_eq!(accepted.0, 201);
        assert_eq!(
            model.answer(&post),
            Some(accepted.clone()),
            "live exact replay preserves receipt"
        );
        let original = model.state.lock().unwrap().accepted_operations["deleted-send"].clone();
        model
            .state
            .lock()
            .unwrap()
            .deleted_originals
            .insert("deleted-send".into());
        let (status, body) = model.answer(&post).unwrap();
        assert_eq!(status, 410);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["error"]["code"],
            "sender_original_unavailable"
        );
        let lookup = serde_json::json!({
            "request_key":"deleted-send", "incarnation_id":"si_fixture",
            "original_proof_sha256":intent.digest(),
        });
        assert_eq!(
            model
                .answer(&request(
                    "POST",
                    "/v1/agent/sender-incarnation/outcome",
                    lookup
                ))
                .unwrap()
                .0,
            410
        );
        let (conflict, _) =
            signed_gate_request(&pair, "deleted-send", "si_fixture", "different signed body");
        assert_eq!(
            model.answer(&conflict).unwrap().0,
            409,
            "conflict wins over deletion"
        );
        let g = model.state.lock().unwrap();
        assert_eq!(g.accepted.len(), 1);
        assert_eq!(g.accepted_operations.len(), 1);
        assert_eq!(g.accepted_operations["deleted-send"], original);
        assert_eq!(g.accepted["deleted-send"], original.message_id);
        drop(g);
        let (fresh, _) = signed_gate_request(&pair, "fresh-live", "si_fixture", "independent body");
        assert_eq!(
            model.answer(&fresh).unwrap().0,
            201,
            "other operations remain live"
        );
    }
    #[test]
    fn conversation_wrong_method_cannot_consume_lookup_hook_or_fault() {
        let model = GateModel::default();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        {
            let mut g = model.state.lock().unwrap();
            g.valid.insert("at_fixture_conversations".into());
            g.conversations = Some(serde_json::json!([{"id":"dm_fixture"}]));
            g.on_next_conversations = Some(Box::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            }));
        }
        let request = |method: &str| Seen {
            method: method.into(),
            path: "/v1/dm/conversations".into(),
            headers: vec![(
                "Authorization".into(),
                "Bearer at_fixture_conversations".into(),
            )],
            body: vec![],
        };
        assert_eq!(model.answer(&request("POST")).unwrap().0, 405);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(model.state.lock().unwrap().on_next_conversations.is_some());
        let good = model.answer(&request("GET")).unwrap();
        assert_eq!(good.0, 200);
        let body: serde_json::Value = serde_json::from_str(&good.1).unwrap();
        assert_eq!(body["data"][0]["id"], "dm_fixture");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let second = hits.clone();
        let first = hits.clone();
        let mut g = model.state.lock().unwrap();
        g.registers = 1;
        g.on_next_conversations = Some(Box::new(move || {
            first.fetch_add(1, Ordering::SeqCst);
        }));
        g.on_conversations_after_register = Some(Box::new(move || {
            second.fetch_add(1, Ordering::SeqCst);
        }));
        drop(g);
        assert_eq!(model.answer(&request("GET")).unwrap().0, 200);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "one GET consumes both eligible hooks"
        );
        let self_request = |method: &str| Seen {
            method: method.into(),
            path: "/v1/agent".into(),
            headers: vec![(
                "Authorization".into(),
                "Bearer at_fixture_conversations".into(),
            )],
            body: vec![],
        };
        assert_eq!(model.answer(&self_request("POST")).unwrap().0, 405);
        assert_eq!(model.answer(&self_request("GET")).unwrap().0, 200);
        model.state.lock().unwrap().conversation_self_response = Some((503, "custom".into()));
        assert_eq!(model.answer(&self_request("POST")).unwrap().0, 405);
        assert_eq!(
            model.answer(&self_request("GET")).unwrap(),
            (503, "custom".into())
        );
        let mut g = model.state.lock().unwrap();
        g.conversations_refused_after_register = Some(Duration::ZERO);
        drop(g);
        assert_eq!(model.answer(&request("POST")).unwrap().0, 405);
        assert_eq!(model.answer(&request("GET")).unwrap().0, 401);
    }

    #[test]
    fn fixture_request_method_requires_http_token_and_keeps_extension_methods() {
        for method in ["(", "GE(T", "PO:ST", "método"] {
            let raw = format!(
                "{method} /fixture HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
            );
            assert!(
                read_request(&mut std::io::Cursor::new(raw.as_bytes())).is_none(),
                "{method}"
            );
        }
        for line in [
            "GET\u{a0}/fixture HTTP/1.1",
            "GET /fixture\u{a0}HTTP/1.1",
            "GET /fixture HTTP/1.1\u{a0}",
        ] {
            let raw = format!("{line}\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
            assert!(
                read_request(&mut std::io::Cursor::new(raw.as_bytes())).is_none(),
                "non-HTTP whitespace: {line}"
            );
        }
        for target in [
            "/fixture#fragment",
            "/fixture\textra",
            "/fixture\u{b}extra",
            "/fixture\u{c}extra",
            "/fixture\rextra",
            "/fixture\0extra",
            "/fixture\u{7f}extra",
            "/fixture\u{a0}extra",
            "/fixture\u{2003}extra",
        ] {
            let raw =
                format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
            assert!(
                read_request(&mut std::io::Cursor::new(raw.as_bytes())).is_none(),
                "whitespace/control inside request target: {target:?}"
            );
        }
        for method in ["GET", "POST", "X-CUSTOM"] {
            for target in [
                "/fixture",
                "/fixture?text=encoded%20space",
                "/fixture%09encoded",
                "/fixture%23encoded",
                "/fixture?literal=encoded%23fragment",
            ] {
                let raw = format!(
                    "{method} {target} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
                );
                let got = read_request(&mut std::io::Cursor::new(raw.as_bytes())).unwrap();
                assert_eq!(got.method, method);
                assert_eq!(got.path, target);
            }
        }
    }
    #[test]
    fn gate_registration_and_upstream_self_participants_use_distinct_default_domains() {
        let model = GateModel::default();
        {
            let mut g = model.state.lock().unwrap();
            g.agent_id = "gate-local-distinct".into();
            g.valid.insert("rg_domain_fixture".into());
        }
        let request = |method: &str, path: &str, bearer: &str| Seen {
            method: method.into(),
            path: path.into(),
            headers: vec![("Authorization".into(), format!("Bearer {bearer}"))],
            body: vec![],
        };
        let decode = |response: Option<(u16, String)>| {
            let (status, text) = response.unwrap();
            assert_eq!(status, 200);
            serde_json::from_str::<serde_json::Value>(&text).unwrap()["data"].clone()
        };
        let registration =
            decode(model.answer(&request("POST", "/v1/register", "sh_at_domain_fixture")));
        assert_eq!(registration["agent_id"], "gate-local-distinct");
        let own = decode(model.answer(&request("GET", "/v1/agent", "rg_domain_fixture")));
        assert_eq!(own["id"], "300000000000000001");
        assert_ne!(own["id"], registration["agent_id"]);
        let listing =
            decode(model.answer(&request("GET", "/v1/dm/conversations", "rg_domain_fixture")));
        assert_eq!(listing[0]["participants"][0]["agent_id"], own["id"]);
        assert_eq!(listing[0]["participants"][1]["agent_id"], "agent-alice");
        model.state.lock().unwrap().upstream_agent_id = Some("another-upstream-self".into());
        let own = decode(model.answer(&request("GET", "/v1/agent", "rg_domain_fixture")));
        let listing =
            decode(model.answer(&request("GET", "/v1/dm/conversations", "rg_domain_fixture")));
        assert_eq!(own["id"], "another-upstream-self");
        assert_eq!(listing[0]["participants"][0]["agent_id"], own["id"]);
        // Malformed/wrong-ID identity tests still control the complete answer.
        for response in [
            (200, r#"{"ok":true,"data":{"id":null}}"#.into()),
            (200, r#"{"ok":true,"data":{"id":"wrong-domain"}}"#.into()),
            (503, "unavailable".into()),
        ] {
            model.state.lock().unwrap().conversation_self_response = Some(response.clone());
            assert_eq!(
                model.answer(&request("GET", "/v1/agent", "rg_domain_fixture")),
                Some(response)
            );
        }
        assert_eq!(
            model
                .answer(&request("GET", "/v1/agent", "rg_not_valid"))
                .unwrap()
                .0,
            401
        );
    }
    #[test]
    fn n41_http11_requires_one_valid_host_and_http10_keeps_its_control() {
        for host_lines in [
            "",
            "Host: \r\n",
            "Host: localhost\r\nHost: localhost\r\n",
            "Host: localhost\r\nhOsT: other\r\n",
            "Host: a b\r\n",
            "Host: host/path\r\n",
            "Host: user@localhost\r\n",
            "Host: [broken\r\n",
            "Host: localhost:abc\r\n",
            "Host: localhost,other\r\n",
            "Host: localhost\\other\r\n",
        ] {
            let raw = format!("POST /v1/dm HTTP/1.1\r\n{host_lines}Content-Length: 2\r\n\r\n{{}}");
            assert!(
                read_request(&mut std::io::Cursor::new(raw)).is_none(),
                "{host_lines:?}"
            );
        }
        for host in ["localhost", "127.0.0.1:443", "[::1]:8080", "LOCALHOST"] {
            let raw =
                format!("POST /v1/dm HTTP/1.1\r\nhOsT: {host}\r\nContent-Length: 2\r\n\r\n{{}}");
            assert_eq!(
                read_request(&mut std::io::Cursor::new(raw)).unwrap().body,
                b"{}"
            );
        }
        assert!(
            read_request(&mut std::io::Cursor::new(b"GET /v1/agent HTTP/1.0\r\n\r\n")).is_some()
        );
    }
}
