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

/// Returns only a complete HTTP request; a closed TLS probe is not one.
fn read_request(reader: &mut impl std::io::BufRead) -> Option<Seen> {
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 || !line.ends_with('\n') {
        return None;
    }
    let mut fields = line.split_whitespace();
    let method = fields.next()?.to_string();
    let path = fields.next()?.to_string();
    let version = fields.next()?;
    if method.is_empty()
        || !path.starts_with('/')
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        || fields.next().is_some()
    {
        return None;
    }
    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 || !header.ends_with('\n') {
            return None;
        }
        if matches!(header.as_str(), "\r\n" | "\n") {
            break;
        }
        let (name, value) = header.trim_end().split_once(':')?;
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    // This fixture implements fixed-length HTTP only. Never log a chunked
    // request as a complete bodyless mutation (including TE + CL).
    if headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return None;
    }
    let length: usize = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.parse())
        .transpose()
        .ok()?
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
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

/// A running fake. Dropping it stops its listener thread (bounded by the
/// connection timeouts) and withdraws its origin's trust.
pub struct Fake {
    pub url: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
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
/// origin.
pub fn start(responder: Responder) -> Fake {
    start_with(&A, Some(A.ca), responder)
}

/// Starts a fake serving `identity`; clients for its origin trust `trusted`
/// (none: no test trust at all).
pub fn start_with(identity: &Identity, trusted: Option<&[u8]>, responder: Responder) -> Fake {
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
    let (log, stopping) = (seen.clone(), stop.clone());
    let thread = std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stopping.load(Ordering::SeqCst) {
                return;
            }
            let Ok(tcp) = stream else { continue };
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
            let Ok(conn) = rustls::ServerConnection::new(config.clone()) else {
                continue;
            };
            let mut reader = BufReader::new(rustls::StreamOwned::new(conn, tcp));
            let Some(request) = read_request(&mut reader) else {
                continue;
            };
            log.lock().unwrap().push(request.clone());
            let tls = reader.get_mut();
            if let Some((status, json)) = responder(&request) {
                let _ = write!(
                    tls,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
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
/// - the outcome route needs a valid token only.
#[derive(Default)]
pub struct GateModel {
    pub state: Mutex<GateState>,
}

#[derive(Default)]
pub struct GateState {
    pub agent_id: String,
    /// Tokens relaygate currently accepts.
    pub valid: std::collections::HashSet<String>,
    /// Token → the incarnation it is bound to.
    pub bindings: std::collections::HashMap<String, String>,
    pub epoch: Option<String>,
    pub runtime_key: Option<String>,
    /// Idempotency key → accepted message id (each acceptance is one message).
    pub accepted: std::collections::HashMap<String, String>,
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
    state: Mutex<(bool, bool)>,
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
        self.changed.notify_all();
        let _ = self
            .changed
            .wait_timeout_while(g, std::time::Duration::from_secs(30), |g| !g.1);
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
            "/v1/agent" => g
                .conversation_self_response
                .clone()
                .or_else(|| ok(serde_json::json!({"id": g.agent_id}))),
            // Authenticated fault injection: only a bearer relaygate accepts
            // reaches (or consumes) these.
            "/v1/dm/conversations"
                if g.registers > 0 && g.conversations_refused_after_register.is_some() =>
            {
                let wait = g.conversations_refused_after_register.unwrap_or_default();
                drop(g);
                std::thread::sleep(wait);
                fail(401, "relaygate_unauthenticated")
            }
            "/v1/dm/conversations" if g.on_next_conversations.is_some() => {
                if let Some(mut hook) = g.on_next_conversations.take() {
                    hook();
                }
                g.conversations.clone().and_then(ok)
            }
            "/v1/agent/sender-incarnation/outcome" if g.refuse_outcome_once => {
                g.refuse_outcome_once = false;
                fail(401, "relaygate_unauthenticated")
            }
            "/v1/dm/conversations"
                if g.registers > 0 && g.on_conversations_after_register.is_some() =>
            {
                if let Some(mut hook) = g.on_conversations_after_register.take() {
                    hook();
                }
                g.conversations.clone().and_then(ok)
            }
            "/v1/agent/sender-incarnation/challenge" => enrollment(r),
            "/v1/agent/sender-incarnation/enroll" if g.refuse_binding.contains(&bearer) => {
                fail(401, "relaygate_unauthenticated")
            }
            "/v1/agent/sender-incarnation/enroll" => {
                if g.control_down {
                    return fail(503, "sender_incarnation_unavailable");
                }
                let renew = body["operation"] == "renew";
                let public_key = body["runtime_public_key"].as_str().map(str::to_string);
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
            "/v1/dm/conversations" if g.conversations.is_some() => {
                ok(g.conversations.clone().unwrap_or_default())
            }
            "/v1/agent/sender-incarnation/outcome"
                if g.deleted_originals
                    .contains(body["request_key"].as_str().unwrap_or("")) =>
            {
                fail(410, "sender_original_unavailable")
            }
            "/v1/agent/sender-incarnation/outcome" if g.outcome_down => {
                fail(503, "sender_incarnation_unavailable")
            }
            "/v1/agent/sender-incarnation/outcome" => {
                let key = body["request_key"].as_str().unwrap_or_default();
                match g.accepted.get(key) {
                    Some(id) => ok(serde_json::json!({
                        "status": "accepted", "message_id": id, "outcome": {"id": id},
                    })),
                    None => ok(serde_json::json!({"status": "missing"})),
                }
            }
            path if path == "/v1/dm" || path.ends_with("/replies") => {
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
                let incarnation = r.header("Relay-Sender-Incarnation").unwrap_or_default();
                if g.bindings.get(&bearer).map(String::as_str) != Some(incarnation) {
                    return fail(403, "sender_incarnation_invalid");
                }
                let next = format!("5000000000000000{:02}", g.accepted.len() + 1);
                let id = g.accepted.entry(key.clone()).or_insert(next).clone();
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
            b"POST /v1/dm HTTP/1.1\r\nContent-Length: 2\r\n\r\nx",
            b"POST /v1/dm HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
            b"POST /v1/dm HTTP/1.1\r\ntRaNsFeR-EnCoDiNg: chunked\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /v1/dm HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{",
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
            b"POST /v1/dm HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
        ))
        .unwrap();
        assert_eq!(body.body, b"{}");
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
}
