//! Protected sends through the actual session socket `/send`, against local
//! HTTPS fakes (an Engine, and relaygate's token binding), with the core
//! test harness. `cfg(test)` only: a fake's own CA is trusted for its own
//! origin alone through `relay::test_tls`, which no non-test build contains.
#![allow(dead_code, unused_imports, unused_macros)]
#![allow(clippy::all)]

#[path = "../../../tests/support/bridge.rs"]
pub mod bridge;
#[path = "../../../tests/support/fake_relaycast.rs"]
pub mod fake_relaycast;
#[path = "../../../tests/support/op_sender_tls.rs"]
pub mod op_sender_tls;

mod support {
    pub use super::{bridge, fake_relaycast, op_sender_tls};
}

include!("../../../tests/support/outbound_harness.rs");

/// One keyed `/send` over the actual session socket (HTTP over the Unix
/// socket, as `curl --unix-socket` makes it), from this process as the
/// harness's Codex session: socket parsing, peer authorization and routing
/// included.
async fn socket_send(h: &Harness, body: Value, key: &str) -> Result<Value, OutboundError> {
    h.sessions.call_from(
        std::process::id() as i32,
        session(
            SessionKind::Codex,
            CODEX,
            "/Users/me/Projects/Relay Desktop",
        ),
    );
    let body = body.to_string();
    let raw = format!(
        "POST /send HTTP/1.1\r\nHost: relay\r\nIdempotency-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let (status, answer) = http(&h.relay_socket, raw.as_bytes()).await;
    if status == 200 {
        return Ok(answer["data"].clone());
    }
    Err(OutboundError {
        status,
        code: answer["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        message: answer["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        retry_after_secs: None,
    })
}

/// The private 1:1 conversation key the HTTPS fakes list for this agent and
/// alice (`dm_<key>`, carried as channel `dmch_<key>`).
const PRIVATE_PAIR: &str = "kpair";
/// Alice's Relaycast agent id in those conversations.
const ALICE_ID: &str = "agent-alice";

/// A reply parent for `agent`, delivered by alice with `kind` in `channel`:
/// what relay#2331 binding reads before any reply is sent.
fn record_route(
    s: &mut crate::relay::store::Store,
    agent: &str,
    parent: &str,
    kind: &str,
    channel: &str,
) {
    let routes = s.reply_routes.get_or_insert_with(Vec::new);
    routes.retain(|r| !(r.agent_id == agent && r.message_id == parent));
    routes.push(crate::relay::store::ReplyRoute {
        agent_id: agent.into(),
        message_id: parent.into(),
        peer_name: Some("alice".into()),
        peer_id: Some(ALICE_ID.into()),
        kind: Some(kind.into()),
        channel_id: Some(channel.into()),
        ..Default::default()
    });
}

/// A DM from alice in her private conversation with `agent` (verified as
/// such before a protected reply).
fn record_private_dm_route(s: &mut crate::relay::store::Store, agent: &str, parent: &str) {
    record_route(s, agent, parent, "dm", &format!("dmch_{PRIVATE_PAIR}"));
}

/// Direct loopback TLS fixtures run with their exact cfg(test) origin CA.
/// Keep production's inherited-root refusal: only a bounded child has the
/// two overrides removed, never this process or any machine trust setting.
fn run_with_clean_tls_roots(full_test_name: &str) -> bool {
    if !["SSL_CERT_FILE", "SSL_CERT_DIR"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
    {
        return false;
    }
    let test_name = full_test_name.split_once("::").unwrap().1;
    let output = tempfile::tempfile().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR")
        .stdout(std::process::Stdio::from(output.try_clone().unwrap()))
        .stderr(std::process::Stdio::from(output.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let status = loop {
        let observed = child.try_wait().unwrap();
        // Fresh time AFTER the OS poll: a success first seen at/after the
        // watchdog cannot qualify, even if the parent was descheduled.
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("controlled TLS fixture child exceeded its deadline: {test_name}");
        }
        if let Some(status) = observed {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    use std::io::{Read as _, Seek as _};
    let mut output = output;
    output.rewind().unwrap();
    let mut captured = String::new();
    output.read_to_string(&mut captured).unwrap();
    assert!(
        status.success(),
        "controlled TLS fixture child failed: {test_name}\n{}",
        tls_child_failure_diagnostics(&captured)
    );
    assert!(
        captured.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "the exact TLS fixture must execute once, not filter out or ignore: {test_name}"
    );
    true
}

// Bound failure output and redact recognizable test bearer values. These
// fixtures use only test-owned credentials; never print transport internals.
fn tls_child_failure_diagnostics(captured: &str) -> String {
    let mut safe = String::new();
    let mut at = 0;
    while at < captured.len() {
        let rest = &captured[at..];
        let boundary = at == 0
            || !captured.as_bytes()[at - 1].is_ascii_alphanumeric()
                && captured.as_bytes()[at - 1] != b'_';
        if boundary
            && ["sh_at_", "rg_", "at_", "rk_"]
                .iter()
                .any(|prefix| rest.starts_with(prefix))
        {
            let length = rest
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(byte))
                .count();
            safe.push_str("[REDACTED_TEST_BEARER]");
            at += length;
        } else {
            let ch = rest.chars().next().unwrap();
            safe.push(ch);
            at += ch.len_utf8();
        }
    }
    let mut tail = safe.chars().rev().take(16_384).collect::<Vec<_>>();
    tail.reverse();
    tail.into_iter().collect()
}

#[test]
fn tls_child_failure_diagnostics_keep_the_assertion_but_redact_test_bearers() {
    let safe = tls_child_failure_diagnostics("panic file.rs:42 expected=7 got=9 Bearer rg_fake_value \"at_other_value\" sh_at_session_value rk_requester_fixture");
    assert!(safe.contains("file.rs:42 expected=7 got=9"));
    for bearer in [
        "rg_fake_value",
        "at_other_value",
        "sh_at_session_value",
        "rk_requester_fixture",
    ] {
        assert!(!safe.contains(bearer));
    }
    assert_eq!(safe.matches("[REDACTED_TEST_BEARER]").count(), 4);
    let boundaries = tls_child_failure_diagnostics("panic café.rs:4 expected=1 got=2; rk_requester_fixture, \"rk_quoted.fixture-1\" [rk_array_fixture] ::rk_scoped_fixture work_rk_identifier 1rk_identifier _rk_identifier");
    assert!(boundaries.contains("café.rs:4 expected=1 got=2"));
    for bearer in [
        "rk_requester_fixture",
        "rk_quoted.fixture-1",
        "rk_array_fixture",
        "rk_scoped_fixture",
    ] {
        assert!(!boundaries.contains(bearer));
    }
    assert_eq!(boundaries.matches("[REDACTED_TEST_BEARER]").count(), 4);
    for diagnostic_identifier in ["work_rk_identifier", "1rk_identifier", "_rk_identifier"] {
        assert!(
            boundaries.contains(diagnostic_identifier),
            "embedded ASCII identifier text is not a standalone bearer"
        );
    }
    assert_eq!(
        tls_child_failure_diagnostics("rk_start.fixture-1"),
        "[REDACTED_TEST_BEARER]"
    );
    assert_eq!(
        tls_child_failure_diagnostics(&"x".repeat(20_000))
            .chars()
            .count(),
        16_384
    );
}

// MARK: Test trust isolation

fn challenge(url: &str) -> Result<super::Challenge, super::TransportError> {
    use super::EnrollmentTransport as _;
    let client = super::http::Client::new(url, "at_isolation").unwrap();
    client.challenge(&super::ChallengeRequest {
        operation: super::Operation::Enroll,
        enrollment_request_id: "isolation-1".into(),
        approved_enrollment_ref: "approved-tls".into(),
        runtime_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
        expected_current_id: None,
    })
}

fn challenger() -> support::op_sender_tls::Responder {
    Box::new(support::op_sender_tls::enrollment)
}

// Two fakes with distinct CAs: a client for each origin trusts only that
// fake's CA. A fake whose certificate another CA issued is refused before
// any request, as is a fake with no test trust; the shared platform
// configuration trusts neither; and a stopped fake's trust is withdrawn.
#[tokio::test]
async fn test_trust_is_per_origin_and_never_reaches_platform_clients() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "test_trust_is_per_origin_and_never_reaches_platform_clients"
    )) {
        return;
    }
    use support::op_sender_tls::{start_with, A, B};
    let a = start_with(&A, Some(A.ca), challenger());
    let b = start_with(&B, Some(B.ca), challenger());
    let (ua, ub) = (a.url.clone(), b.url.clone());
    let (ra, rb) = tokio::task::spawn_blocking(move || (challenge(&ua), challenge(&ub)))
        .await
        .unwrap();
    assert!(ra.is_ok(), "{ra:?}");
    assert!(rb.is_ok(), "{rb:?}");
    // B's server certificate, with A's CA trusted for its origin.
    let crossed = start_with(&B, Some(A.ca), challenger());
    // No test trust at all.
    let untrusted = start_with(&A, None, challenger());
    let (uc, uu) = (crossed.url.clone(), untrusted.url.clone());
    let (rc, ru) = tokio::task::spawn_blocking(move || (challenge(&uc), challenge(&uu)))
        .await
        .unwrap();
    assert!(rc.is_err() && ru.is_err(), "{rc:?} {ru:?}");
    assert!(crossed.seen.lock().unwrap().is_empty(), "refused at TLS");
    assert!(untrusted.seen.lock().unwrap().is_empty(), "refused at TLS");
    // The shared platform configuration (Cloud, SDK, WebSocket clients).
    let platform = reqwest::Client::builder()
        .use_preconfigured_tls((*crate::relay::websocket_tls::client_config()).clone())
        .build()
        .unwrap();
    for url in [&a.url, &b.url] {
        assert!(platform
            .get(format!("{url}/v1/agent"))
            .send()
            .await
            .is_err());
    }
    assert!(a.seen.lock().unwrap().len() == 1 && b.seen.lock().unwrap().len() == 1);
    let origin = a.url.clone();
    drop(a);
    assert!(crate::relay::test_tls::for_origin(&origin).is_none());
    assert!(crate::relay::test_tls::for_origin(&b.url).is_some());
}

/// An opted-in agent ("codex-api") with a test-owned enrollment at an
/// HTTPS fake Engine, which is also its Relaycast origin. The fake's TEST CA
/// is trusted only by this test build (`op_sender::http::trust_test_root`).
/// Returns the harness, the agent's id, its private directory and the fake's
/// request log.
async fn opted_in_over_https(
    gate: bool,
    responder: support::op_sender_tls::Responder,
) -> (
    Harness,
    String,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    support::op_sender_tls::Fake,
) {
    opted_in_with_automatic(gate, responder, None).await
}

/// Only the named ordinary automatic fixture is exempt from OP proof checks.
/// Its exact route, request key, bearer and body are pinned after registration.
async fn opted_in_with_automatic(
    gate: bool,
    responder: support::op_sender_tls::Responder,
    automatic: Option<(&str, &str)>,
) -> (
    Harness,
    String,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    support::op_sender_tls::Fake,
) {
    opted_in_with_reply_driver(gate, responder, automatic, false).await
}

async fn opted_in_with_reply_driver(
    gate: bool,
    responder: support::op_sender_tls::Responder,
    automatic: Option<(&str, &str)>,
    manual_replies: bool,
) -> (
    Harness,
    String,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    support::op_sender_tls::Fake,
) {
    opted_in_with_reply_driver_retry_after(gate, responder, automatic, manual_replies, None).await
}

async fn opted_in_with_reply_driver_retry_after(
    gate: bool,
    responder: support::op_sender_tls::Responder,
    automatic: Option<(&str, &str)>,
    manual_replies: bool,
    retry_after: Option<u64>,
) -> (
    Harness,
    String,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    support::op_sender_tls::Fake,
) {
    use agent_relay_node::relay::op_sender::{self, http, KeyStore, Operation, SenderStates};
    use support::op_sender_tls as tls;
    // Like Relaycast, the fake lists this agent's private 1:1 conversation
    // with alice (`PRIVATE_PAIR`), which relay#2331 binding checks before a
    // reply; every other route goes to the test's responder.
    let me: Arc<Mutex<String>> = Arc::default();
    let listed = me.clone();
    // Like relaygate, a protected send is verified (its proof, signed by the
    // enrolled runtime key over the exact request) before anything else.
    let verifier: Arc<Mutex<Option<ProofVerifier>>> = Arc::default();
    let verify = verifier.clone();
    let ordinary: Arc<Mutex<Option<(String, String, String, String)>>> = Arc::default();
    let ordinary_check = ordinary.clone();
    let responder: tls::Responder = Box::new(move |r| {
        let ordinary_allowed =
            ordinary_check
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(path, key, bearer, text)| {
                    r.method == "POST"
                        && &r.path == path
                        && r.header("Idempotency-Key") == Some(key.as_str())
                        && r.header("Authorization") == Some(bearer.as_str())
                        && r.header("Relay-Sender-Proof").is_none()
                        && r.header("Relay-Sender-Incarnation").is_none()
                        && serde_json::from_slice::<Value>(&r.body).ok().as_ref()
                            == Some(&json!({"text": text}))
                });
        let protected = !ordinary_allowed && (r.path == "/v1/dm" || r.path.ends_with("/replies"));
        if protected {
            if let Some(verifier) = verify.lock().unwrap().as_ref() {
                if !verifier.accepts(r) {
                    return tls::fail(403, "sender_incarnation_invalid");
                }
            }
        }
        // The test's responder first (a Gate model may refuse the bearer).
        let answer = responder(r);
        if answer.is_some() {
            return answer;
        }
        let me = listed.lock().unwrap().clone();
        if r.path == "/v1/agent" {
            return tls::ok(json!({"id": me}));
        }
        if r.path != "/v1/dm/conversations" {
            return None;
        }
        tls::ok(json!([{
            "id": format!("dm_{PRIVATE_PAIR}"), "type": "1:1", "unread_count": 0,
            "participants": [
                {"agent_id": me, "agent_name": "codex-api"},
                {"agent_id": ALICE_ID, "agent_name": "alice"},
            ],
        }]))
    });
    // The fake's CA is trusted for its own origin only, while it runs.
    let fake = match retry_after {
        Some(seconds) => tls::start_with_retry_after(responder, seconds),
        None => tls::start(responder),
    };
    let (engine, seen) = (fake.url.clone(), fake.seen.clone());
    let h = if manual_replies {
        Harness::start_inner_using(
            true,
            false,
            true,
            gate,
            true,
            daemon::run_with_manual_replies,
        )
        .await
    } else if gate {
        Harness::start_gate().await
    } else {
        Harness::start().await
    };
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    let agent_id = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    *me.lock().unwrap() = agent_id.clone();
    SenderStates::new(&private)
        .set_approved_ref(&agent_id, Some("approved-tls"))
        .unwrap();
    let (dir, agent, url) = (private.clone(), agent_id.clone(), engine.clone());
    tokio::task::spawn_blocking(move || {
        let client = http::Client::new(&url, "at_enroll").unwrap();
        op_sender::run(
            &SenderStates::new(&dir),
            &KeyStore::new(&dir),
            &agent,
            Operation::Enroll,
            &client,
        )
    })
    .await
    .unwrap()
    .unwrap();
    let incarnation = SenderStates::new(&private)
        .load(&agent_id)
        .unwrap()
        .incarnation
        .unwrap();
    *verifier.lock().unwrap() = Some(ProofVerifier {
        public_key: incarnation.runtime_public_key.clone(),
        workspace_id: incarnation.workspace_id.clone(),
        agent_id: incarnation.agent_id.clone(),
        incarnation_id: incarnation.id.clone(),
    });
    h.core
        .store
        .update(|s| {
            for r in s.registrations.iter_mut().filter(|r| r.name == "codex-api") {
                r.base_url = engine.clone();
            }
        })
        .unwrap();
    if let Some((parent, text)) = automatic {
        let bearer = h.core.store.read(|s| {
            let (_, token) = s.credential_named("codex-api").unwrap();
            format!("Bearer {}", token.expose())
        });
        *ordinary.lock().unwrap() = Some((
            format!("/v1/messages/{parent}/replies"),
            format!("desktop-reply-{agent_id}-{parent}"),
            bearer,
            text.into(),
        ));
    }
    (h, agent_id, private, seen, fake)
}

/// relaygate's proof check (51a `prepare`), for the HTTPS fakes: the proof
/// names this enrollment, the request's key and exact path and body, and
/// carries the runtime key's Ed25519 signature over the intent transcript.
struct ProofVerifier {
    public_key: String,
    workspace_id: String,
    agent_id: String,
    incarnation_id: String,
}

impl ProofVerifier {
    fn accepts(&self, r: &support::op_sender_tls::Seen) -> bool {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let Some(proof) = r
            .header("Relay-Sender-Proof")
            .and_then(|p| b64.decode(p).ok())
            .and_then(|p| serde_json::from_slice::<Value>(&p).ok())
        else {
            return false;
        };
        let s = |k: &str| proof[k].as_str().unwrap_or_default().to_string();
        let body = super::sha256_hex(&r.body);
        let fields_match = r.method == "POST"
            && proof["v"] == 3
            && s("workspace_id") == self.workspace_id
            && s("agent_id") == self.agent_id
            && s("incarnation_id") == self.incarnation_id
            && r.header("Relay-Sender-Incarnation") == Some(self.incarnation_id.as_str())
            && Some(s("request_key").as_str()) == r.header("Idempotency-Key")
            && s("method") == "POST"
            && s("path") == r.path
            && s("body_sha256") == body;
        if !fields_match {
            return false;
        }
        let transcript = serde_json::to_string(&[
            super::INTENT_DOMAIN.to_string(),
            s("workspace_id"),
            s("agent_id"),
            s("incarnation_id"),
            s("request_key"),
            "POST".to_string(),
            s("path"),
            s("body_sha256"),
        ])
        .unwrap();
        let (Ok(key), Ok(signature)) = (b64.decode(&self.public_key), b64.decode(s("signature")))
        else {
            return false;
        };
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
            .verify(transcript.as_bytes(), &signature)
            .is_ok()
    }
}

/// The fake Engine's sends: each key's message gets one id, kept for
/// that key (Relaycast's idempotency).
fn engine_sends() -> impl Fn(&support::op_sender_tls::Seen) -> Option<(u16, String)> {
    let ids: Mutex<std::collections::HashMap<String, String>> = Mutex::default();
    move |r| {
        let key = r.header("Idempotency-Key").unwrap_or_default().to_string();
        let mut ids = ids.lock().unwrap();
        let next = format!("5000000000000000{:02}", ids.len() + 1);
        let id = ids.entry(key).or_insert(next).clone();
        Some((
            201,
            json!({"ok": true, "data": {"id": id, "message": {"id": id}}}).to_string(),
        ))
    }
}

#[tokio::test]
async fn an_opted_in_agent_sends_protected_dms_and_replies_through_send() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_opted_in_agent_sends_protected_dms_and_replies_through_send"
    )) {
        return;
    }
    // OP#106 positive path through the real Core socket /send.
    use agent_relay_node::relay::store::{Destination, Reply};
    use support::op_sender_tls as tls;
    let sends = engine_sends();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            "/v1/dm" | "/v1/messages/888/replies" => {
                if r.header("Idempotency-Key") == Some("reply-refused") {
                    return tls::fail(409, "sender_incarnation_stale");
                }
                sends(r)
            }
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let count = |path: &str| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == path)
            .count()
    };

    // A protected DM: signed, keyed, journaled, and its id returned.
    let sent = socket_send(
        &h,
        json!({"to": "alice", "text": "protected hello"}),
        "dm-1",
    )
    .await
    .unwrap();
    let dm_id = sent["message_id"].as_str().unwrap().to_string();
    assert_eq!(dm_id, "500000000000000001", "the Engine's own id");
    let dm = seen
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/v1/dm")
        .unwrap()
        .clone();
    assert_eq!(dm.header("Idempotency-Key"), Some("dm-1"));
    assert_eq!(dm.header("Relay-Sender-Incarnation"), Some("si_tls_1"));
    assert!(dm
        .header("Relay-Sender-Proof")
        .is_some_and(|p| !p.is_empty()));
    assert!(dm.header("Authorization").is_some());
    let body: Value = serde_json::from_slice(&dm.body).unwrap();
    assert_eq!(
        body,
        json!({"to": "alice", "text": "protected hello", "mode": "wait"})
    );
    // Same key again: the original receipt from the journal, no new request.
    let again = socket_send(
        &h,
        json!({"to": "alice", "text": "protected hello"}),
        "dm-1",
    )
    .await
    .unwrap();
    assert_eq!(again["message_id"], dm_id.as_str());
    assert_eq!(count("/v1/dm"), 1);

    // A protected reply beneath a parent that has an eligible, unclaimed
    // automatic answer.
    let reply = |claimed: Option<bool>| Reply {
        agent_id: agent_id.clone(),
        message_id: "888".into(),
        destination: Destination::thread("888"),
        claimed,
        sender_name: Some("alice".into()),
        sender_address: None,
        channel_id: None,
        routing_version: Some(1),
    };
    let set_claim = |claimed: Option<bool>| {
        let r = reply(claimed);
        h.core
            .store
            .update(move |s| {
                record_private_dm_route(s, &r.agent_id, "888");
                let replies = s.replies.get_or_insert_with(Vec::new);
                replies.retain(|x| x.message_id != "888");
                replies.push(r);
                // A fresh opportunity: no earlier operation owns it.
                if let Some(claims) = s.reply_claims.as_mut() {
                    claims.retain(|c| c.message_id != "888");
                }
            })
            .unwrap();
    };
    let claim = || {
        h.core.store.read(|s| {
            s.replies
                .iter()
                .flatten()
                .find(|r| r.message_id == "888")
                .map(|r| r.claimed)
                .expect("the automatic answer exists")
        })
    };
    set_claim(None);
    let replied = socket_send(
        &h,
        json!({"to": "alice", "text": "protected reply", "reply_to": "888"}),
        "reply-1",
    )
    .await
    .unwrap();
    assert_eq!(
        replied["message_id"], "500000000000000002",
        "the Engine's reply ID, distinct from the preceding DM"
    );
    assert_eq!(count("/v1/messages/888/replies"), 1);
    let reply_req = seen
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/v1/messages/888/replies")
        .unwrap()
        .clone();
    assert_eq!(
        serde_json::from_slice::<Value>(&reply_req.body).unwrap(),
        json!({"text": "protected reply"})
    );

    assert_eq!(claim(), Some(true), "the fresh reply claimed its answer");

    // A cached acceptance: the original receipt, no request, and the
    // eligible automatic answer stays unclaimed.
    set_claim(None);
    let cached = socket_send(
        &h,
        json!({"to": "alice", "text": "protected reply", "reply_to": "888"}),
        "reply-1",
    )
    .await
    .unwrap();
    assert_eq!(cached["message_id"], replied["message_id"]);
    assert_eq!(count("/v1/messages/888/replies"), 1);
    assert_eq!(claim(), None, "a cached acceptance claims nothing");

    // A refusal is recorded; replayed, it is the same refusal with no
    // request, and the eligible automatic answer stays unclaimed.
    set_claim(None);
    let body = json!({"to": "alice", "text": "refused", "reply_to": "888"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "reply-refused").await),
        (409, "sender_proof_refused".into())
    );
    let attempts = count("/v1/messages/888/replies");
    set_claim(None);
    assert_eq!(
        code(socket_send(&h, body, "reply-refused").await),
        (409, "sender_proof_refused".into())
    );
    assert_eq!(
        count("/v1/messages/888/replies"),
        attempts,
        "no new request"
    );
    assert_eq!(claim(), None, "a cached refusal claims nothing");
    h.stop().await;
}

/// A Gate agent opted in over HTTPS against [`GateModel`] (relaygate's
/// token binding), enrolled with a separate test bearer, then one warm-up
/// protected DM ("warm", message ...01), which binds the agent's own Gate
/// token by a same-key renewal first.
async fn gate_over_https() -> (
    Harness,
    Arc<support::op_sender_tls::GateModel>,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    String,
    support::op_sender_tls::Fake,
) {
    gate_over_https_with_reply_driver(false).await
}

async fn gate_over_https_with_reply_driver(
    manual_replies: bool,
) -> (
    Harness,
    Arc<support::op_sender_tls::GateModel>,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    String,
    support::op_sender_tls::Fake,
) {
    let model = Arc::new(support::op_sender_tls::GateModel::default());
    model.state.lock().unwrap().valid.insert("at_enroll".into());
    let answer = model.clone();
    let (h, agent_id, private, seen, fake) = opted_in_with_reply_driver(
        true,
        Box::new(move |r| answer.answer(r)),
        None,
        manual_replies,
    )
    .await;
    let token = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.agent_id = agent_id.clone();
        g.valid.insert(token);
    }
    let warm = socket_send(&h, json!({"to": "alice", "text": "warm"}), "warm")
        .await
        .unwrap();
    assert_eq!(warm["message_id"], "500000000000000001");
    (h, model, private, seen, agent_id, fake)
}

fn gate_token_of(h: &Harness) -> String {
    h.core
        .store
        .read(|s| s.tokens.get("codex-api").cloned())
        .unwrap()
        .expose()
        .to_string()
}

#[tokio::test]
async fn a_protected_reply_uses_authenticated_self_in_the_conversation_id_domain() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_protected_reply_uses_authenticated_self_in_the_conversation_id_domain"
    )) {
        return;
    }
    use support::op_sender_tls as tls;
    let (h, model, _, seen, local_id, _fake) = gate_over_https().await;
    let upstream_id = format!("agent:é{}", "x".repeat(129));
    assert_ne!(local_id, upstream_id, "distinct Gate and Engine identities");
    {
        let mut g = model.state.lock().unwrap();
        g.conversation_self_response = tls::ok(json!({"id": upstream_id}));
        g.conversations = Some(json!([{
            "id": format!("dm_{PRIVATE_PAIR}"), "type": "1:1",
            "participants": [
                {"agent_id": upstream_id, "agent_name": "codex-api"},
                {"agent_id": ALICE_ID, "agent_name": "alice"}
            ]
        }]));
    }
    h.core
        .store
        .update(|s| record_private_dm_route(s, &local_id, "4601"))
        .unwrap();
    seed_unclaimed(&h, &local_id, "4601");
    let body = json!({"to":"alice", "text":"domain-bound reply", "reply_to":"4601"});
    let bearer = gate_token_of(&h);
    let sent = socket_send(&h, body.clone(), "authenticated-self")
        .await
        .unwrap();
    assert!(sent["message_id"].is_string());
    assert_eq!(claim_of(&h, "4601"), Some(true));
    let lookups = requests(&seen, "/v1/agent", None);
    assert_eq!(lookups.len(), 1);
    assert_eq!(lookups[0].method, "GET");
    assert!(lookups[0].header("Authorization") == Some(format!("Bearer {bearer}").as_str()));
    assert!(lookups[0].header("Relay-Sender-Proof").is_none());
    assert!(lookups[0].header("Relay-Sender-Incarnation").is_none());
    assert_eq!(
        h.core.store.read(|s| s
            .registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()),
        local_id
    );
    let non_poll_requests = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| {
                let path = r.path.split('?').next().unwrap_or("");
                !(r.method == "GET" && path == "/v1/deliveries"
                    || r.method == "POST" && path == "/v1/agents/heartbeat")
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    // Warm-up may reconnect with a minted node token. Settle that actual
    // push work before the baseline; do not hide its requests by filtering.
    h.core.sync_push(Vec::new()).await;
    let count = non_poll_requests().len();
    assert_eq!(
        sent["reply"]["recipient_checked"], true,
        "fresh reply validation"
    );
    let cached = socket_send(&h, body, "authenticated-self").await.unwrap();
    assert_eq!(cached["message_id"], sent["message_id"]);
    assert!(
        cached.get("reply").is_none(),
        "documented recovery variant does not invent a current validation"
    );
    let after = non_poll_requests();
    assert_eq!(
        after.len(),
        count,
        "cached replay makes no lookup or send; extra paths: {:?}",
        after[count..]
            .iter()
            .map(|r| (&r.method, &r.path))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        requests(
            &seen,
            "/v1/messages/4601/replies",
            Some("authenticated-self")
        )
        .len(),
        1
    );
    h.stop().await;
}

#[tokio::test]
async fn a_protected_reply_never_guesses_self_after_a_failed_or_malformed_lookup() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_protected_reply_never_guesses_self_after_a_failed_or_malformed_lookup"
    )) {
        return;
    }
    use support::op_sender_tls as tls;
    let (h, model, _, seen, local_id, _fake) = gate_over_https().await;
    h.core
        .store
        .update(|s| record_private_dm_route(s, &local_id, "4602"))
        .unwrap();
    seed_unclaimed(&h, &local_id, "4602");
    let cases = vec![
        tls::fail(503, "unavailable"),
        tls::ok(json!({})),
        tls::ok(json!({"id": null})),
        tls::ok(json!({"id": 123})),
        tls::ok(json!({"id": ""})),
    ];
    let accepted = model.state.lock().unwrap().accepted.len();
    let lists = requests(&seen, "/v1/dm/conversations", None).len();
    for (i, response) in cases.into_iter().enumerate() {
        model.state.lock().unwrap().conversation_self_response = response;
        assert_eq!(
            code(
                socket_send(
                    &h,
                    json!({"to":"alice", "text":"refused", "reply_to":"4602"}),
                    &format!("invalid-self-{i}")
                )
                .await
            ),
            (409, "reply_target_unverified".into())
        );
        assert_eq!(claim_of(&h, "4602"), None);
    }
    assert_eq!(
        requests(&seen, "/v1/dm/conversations", None).len(),
        lists,
        "failed self lookup stops before the list"
    );
    assert!(requests(&seen, "/v1/messages/4602/replies", None).is_empty());
    assert_eq!(model.state.lock().unwrap().accepted.len(), accepted);
    // A valid but different self id must not be replaced by the matching
    // local registration id or display name in the listed conversation.
    model.state.lock().unwrap().conversation_self_response = tls::ok(json!({"id":"another-actor"}));
    assert_eq!(
        code(
            socket_send(
                &h,
                json!({"to":"alice", "text":"refused", "reply_to":"4602"}),
                "wrong-self"
            )
            .await
        ),
        (409, "reply_target_not_direct".into())
    );
    assert_eq!(claim_of(&h, "4602"), None);
    assert!(requests(&seen, "/v1/messages/4602/replies", None).is_empty());
    {
        let mut g = model.state.lock().unwrap();
        g.conversation_self_response = tls::ok(json!({"id":ALICE_ID}));
        g.conversations = Some(json!([{
            "id": format!("dm_{PRIVATE_PAIR}"), "type":"1:1",
            "participants":[
                {"agent_id":ALICE_ID,"agent_name":"codex-api"},
                {"agent_id":ALICE_ID,"agent_name":"alice"}
            ]
        }]));
    }
    assert_eq!(
        code(
            socket_send(
                &h,
                json!({"to":"alice","text":"refused","reply_to":"4602"}),
                "duplicate-self"
            )
            .await
        ),
        (409, "reply_target_not_direct".into())
    );
    assert_eq!(claim_of(&h, "4602"), None);
    assert!(requests(&seen, "/v1/messages/4602/replies", None).is_empty());
    h.stop().await;
}

#[tokio::test]
async fn a_protected_reply_completes_both_authenticated_reads_before_sending() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_protected_reply_completes_both_authenticated_reads_before_sending"
    )) {
        return;
    }
    // The timeout/reset-deadline negatives are deterministic paused-clock
    // tests of the production pair_reads helper (pair_budget_tests). This
    // socket positive proves both authenticated reads precede the POST.
    use support::op_sender_tls as tls;
    let (h, local_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/agent" => tls::ok(json!({"id":"300000000000000001"})),
            "/v1/dm/conversations" => tls::ok(json!([{
                "id":format!("dm_{PRIVATE_PAIR}"),"type":"1:1",
                "participants":[{"agent_id":"300000000000000001"},{"agent_id":ALICE_ID}]
            }])),
            "/v1/messages/4603/replies" => tls::ok(json!({"id":"500000000000000079"})),
            _ => tls::enrollment(r),
        }),
    )
    .await;
    h.core
        .store
        .update(|s| record_private_dm_route(s, &local_id, "4603"))
        .unwrap();
    seed_unclaimed(&h, &local_id, "4603");
    let sent = socket_send(
        &h,
        json!({"to":"alice","text":"bounded","reply_to":"4603"}),
        "self-budget",
    )
    .await
    .unwrap();
    assert_eq!(sent["message_id"], "500000000000000079");
    assert_eq!(requests(&seen, "/v1/agent", None).len(), 1);
    assert_eq!(
        requests(&seen, "/v1/dm/conversations", None).len(),
        1,
        "both reads were entered"
    );
    assert_eq!(requests(&seen, "/v1/messages/4603/replies", None).len(), 1);
    let expected_bearer = h.core.store.read(|s| {
        let (_, token) = s.credential_named("codex-api").unwrap();
        format!("Bearer {}", token.expose())
    });
    let snapshot = seen.lock().unwrap().clone();
    for path in ["/v1/agent", "/v1/dm/conversations"] {
        let reads: Vec<_> = snapshot
            .iter()
            .filter(|r| r.method == "GET" && r.path == path)
            .collect();
        assert_eq!(reads.len(), 1, "exactly one {path} read");
        assert!(
            reads[0].header("Authorization") == Some(expected_bearer.as_str()),
            "{path} uses the expected bearer"
        );
        assert_eq!(reads[0].header("Relay-Sender-Proof"), None, "{path}");
        assert_eq!(reads[0].header("Relay-Sender-Incarnation"), None, "{path}");
    }
    let ordered: Vec<_> = snapshot
        .iter()
        .filter(|r| {
            (r.method == "GET" && matches!(r.path.as_str(), "/v1/agent" | "/v1/dm/conversations"))
                || (r.method == "POST" && r.path == "/v1/messages/4603/replies")
        })
        .map(|r| (r.method.as_str(), r.path.as_str()))
        .collect();
    assert_eq!(
        ordered,
        [
            ("GET", "/v1/agent"),
            ("GET", "/v1/dm/conversations"),
            ("POST", "/v1/messages/4603/replies")
        ]
    );
    assert_eq!(claim_of(&h, "4603"), Some(true));
    h.stop().await;
}

fn sender_state(
    private: &std::path::Path,
    agent: &str,
) -> agent_relay_node::relay::op_sender::SenderState {
    agent_relay_node::relay::op_sender::SenderStates::new(private)
        .load(agent)
        .unwrap()
}

fn requests(
    seen: &Mutex<Vec<support::op_sender_tls::Seen>>,
    path: &str,
    key: Option<&str>,
) -> Vec<support::op_sender_tls::Seen> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == path && (key.is_none() || r.header("Idempotency-Key") == key))
        .cloned()
        .collect()
}

const ENROLL: &str = "/v1/agent/sender-incarnation/enroll";

fn sha256_hex(text: &str) -> String {
    agent_relay_node::relay::op_sender::sha256_hex(text.as_bytes())
}

// relaygate binds an incarnation to the exact token it was enrolled or
// renewed with. The agent's own Gate token is bound (a same-key renewal)
// before its first protected send; a 401 later renews the registration
// once, binds the new token the same way, preserving the incarnation and
// runtime key, and sends the identical frozen request: one message.
#[tokio::test]
async fn a_gate_agent_binds_each_token_by_renewal_and_resends_the_frozen_request_once() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_gate_agent_binds_each_token_by_renewal_and_resends_the_frozen_request_once"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let before = sender_state(&private, &agent);
    let first = gate_token_of(&h);
    let renewals = requests(&seen, ENROLL, None);
    assert_eq!(
        renewals.len(),
        2,
        "the test enrollment, then the binding renewal"
    );
    let bind: Value = serde_json::from_slice(&renewals[1].body).unwrap();
    assert_eq!(bind["operation"], "renew");
    assert_eq!(bind["expected_current_id"], "si_tls_1");
    assert_eq!(
        renewals[1].header("Authorization"),
        Some(format!("Bearer {first}").as_str())
    );
    assert_eq!(before.bound_bearer_sha256, Some(sha256_hex(&first)));

    // The token expires.
    model.state.lock().unwrap().valid.remove(&first);
    let sent = socket_send(
        &h,
        json!({"to": "alice", "text": "after expiry"}),
        "gate-dm",
    )
    .await
    .unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    let renewed = gate_token_of(&h);
    assert_eq!(renewed, "rg_codex-api_renewed_1");
    assert_eq!(model.state.lock().unwrap().registers, 1);
    let renewals = requests(&seen, ENROLL, None);
    assert_eq!(renewals.len(), 3);
    let bind: Value = serde_json::from_slice(&renewals[2].body).unwrap();
    assert_eq!(
        (
            bind["operation"].as_str(),
            bind["expected_current_id"].as_str()
        ),
        (Some("renew"), Some("si_tls_1"))
    );
    assert_eq!(
        renewals[2].header("Authorization"),
        Some(format!("Bearer {renewed}").as_str())
    );
    let dms = requests(&seen, "/v1/dm", Some("gate-dm"));
    assert_eq!(dms.len(), 2, "one refused send and one resend");
    assert_eq!(
        dms[0].header("Authorization"),
        Some(format!("Bearer {first}").as_str())
    );
    assert_eq!(
        dms[1].header("Authorization"),
        Some(format!("Bearer {renewed}").as_str())
    );
    for name in ["Relay-Sender-Incarnation", "Relay-Sender-Proof"] {
        assert_eq!(dms[0].header(name), dms[1].header(name), "{name}");
    }
    assert_eq!(dms[0].body, dms[1].body, "the identical frozen request");
    let after = sender_state(&private, &agent);
    assert_eq!(
        after.incarnation, before.incarnation,
        "the same incarnation"
    );
    assert_eq!(after.bound_bearer_sha256, Some(sha256_hex(&renewed)));
    assert_eq!(
        model.state.lock().unwrap().accepted.len(),
        2,
        "warm and gate-dm, once each"
    );
    assert!(h.fake.calls("POST", "/v1/dm").is_empty(), "never unsigned");
    h.stop().await;
}

// An expired bearer first refuses outcome recovery; after one Gate renewal,
// the valid bearer learns the immutable original without rebinding or POST.
#[tokio::test]
async fn a_lost_acceptance_with_a_refused_outcome_is_recovered_after_renewal() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_lost_acceptance_with_a_refused_outcome_is_recovered_after_renewal"
    )) {
        return;
    }
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("lost".into());
        g.expire_on_accept = true;
    }
    let challenges_before = requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len();
    let enrollments_before = requests(&seen, ENROLL, None).len();
    let sent = socket_send(&h, json!({"to":"alice","text":"lost"}), "lost")
        .await
        .unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
        2,
        "one expired refusal then original recovery"
    );
    assert_eq!(model.state.lock().unwrap().registers, 1);
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len(),
        challenges_before,
        "original recovery does not challenge the renewed bearer"
    );
    assert_eq!(
        requests(&seen, ENROLL, None).len(),
        enrollments_before,
        "original recovery does not bind the renewed bearer"
    );
    assert_eq!(
        requests(&seen, "/v1/dm", Some("lost")).len(),
        1,
        "accepted original is never reposted"
    );
    assert_eq!(
        model.state.lock().unwrap().accepted.len(),
        2,
        "warm and one original"
    );
    h.stop().await;
}

// The same, but the renewal fails: in doubt with the same-key instruction,
// never "refused" or "nothing was sent"; the key later recovers the
// original once the bearer works again.
#[tokio::test]
async fn a_lost_acceptance_whose_renewal_fails_stays_in_doubt_and_recovers() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_lost_acceptance_whose_renewal_fails_stays_in_doubt_and_recovers"
    )) {
        return;
    }
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    let token = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("lost".into());
        g.expire_on_accept = true;
        g.register_down = true;
    }
    let body = json!({"to": "alice", "text": "lost"});
    let doubt = socket_send(&h, body.clone(), "lost")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(
        doubt.message.contains("same Idempotency-Key"),
        "{}",
        doubt.message
    );
    assert_eq!(model.state.lock().unwrap().registers, 0);
    assert_eq!(
        requests(&seen, "/v1/register", None).len(),
        1,
        "Core attempted the renewal, which failed"
    );
    // relaygate accepts the bearer again.
    model.state.lock().unwrap().valid.insert(token);
    let recovered = socket_send(&h, body, "lost").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(
        model.state.lock().unwrap().accepted.len(),
        2,
        "one message for 'lost'"
    );
    h.stop().await;
}

// The registration renews but the new token cannot be bound (Control is
// unavailable): no unbound resend, in doubt; the pending renewal completes
// on the same key's retry, which then sends once.
#[tokio::test]
async fn a_renewed_token_that_cannot_be_bound_is_never_used_to_resend() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_renewed_token_that_cannot_be_bound_is_never_used_to_resend"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let first = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.valid.remove(&first);
        g.control_down = true;
    }
    let body = json!({"to": "alice", "text": "unbound"});
    let doubt = socket_send(&h, body.clone(), "unbound")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(
        requests(&seen, "/v1/dm", Some("unbound")).len(),
        1,
        "no unbound resend"
    );
    assert!(
        sender_state(&private, &agent).pending.is_some(),
        "the renewal stays pending"
    );
    model.state.lock().unwrap().control_down = false;
    // The same key again: its original outcome is asked first (never
    // accepted), then the actor's own unfinished renewal of the same
    // incarnation is completed with the new token, and the frozen request
    // is sent once.
    let outcomes = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
    let mark = seen.lock().unwrap().len();
    let sent = socket_send(&h, body, "unbound").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
        outcomes + 1,
        "the original outcome first"
    );
    // In this order: the outcome lookup, then the binding, then the send.
    let order: Vec<String> = seen.lock().unwrap()[mark..]
        .iter()
        .map(|r| r.path.clone())
        .filter(|p| p.starts_with("/v1/agent/sender-incarnation/") || p == "/v1/dm")
        .collect();
    let at = |path: &str| order.iter().position(|p| p == path);
    assert!(
        at("/v1/agent/sender-incarnation/outcome") < at(ENROLL)
            && at(ENROLL) < at("/v1/dm")
            && at("/v1/agent/sender-incarnation/outcome").is_some(),
        "{order:?}"
    );
    let state = sender_state(&private, &agent);
    assert!(state.pending.is_none());
    assert_eq!(state.incarnation.unwrap().id, "si_tls_1");
    assert_eq!(
        state.bound_bearer_sha256,
        Some(sha256_hex("rg_codex-api_renewed_1"))
    );
    assert_eq!(model.state.lock().unwrap().registers, 1);
    let dms = requests(&seen, "/v1/dm", Some("unbound"));
    assert_eq!(dms.len(), 2);
    assert_eq!(dms[0].body, dms[1].body);
    h.stop().await;
}

// A renewal answered with a different incarnation is not adopted, and
// nothing is resent under it.
#[tokio::test]
async fn a_renewal_that_changes_the_incarnation_is_never_adopted() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_renewal_that_changes_the_incarnation_is_never_adopted"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let first = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.valid.remove(&first);
        g.renew_changes_epoch = true;
    }
    let doubt = socket_send(&h, json!({"to": "alice", "text": "epoch"}), "epoch")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(requests(&seen, "/v1/dm", Some("epoch")).len(), 1);
    let state = sender_state(&private, &agent);
    assert_eq!(state.incarnation.unwrap().id, "si_tls_1");
    assert!(state.pending.is_some());
    h.stop().await;
}

// After renewal and binding, the second admission cannot read the journal:
// the original may have been accepted (its answer was lost), so in doubt,
// and the same key recovers it once storage works: one message.
#[tokio::test]
async fn a_storage_fault_after_renewal_keeps_the_operation_in_doubt() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_storage_fault_after_renewal_keeps_the_operation_in_doubt"
    )) {
        return;
    }
    let (h, model, private, _, _, _fake) = gate_over_https().await;
    let dir = private.join("op-sender-outbox");
    let jammed = dir.clone();
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("jam".into());
        g.expire_on_accept = true;
        g.on_register = Some(Box::new(move || {
            std::fs::rename(&jammed, jammed.with_extension("aside")).unwrap();
            std::fs::write(&jammed, b"not a directory").unwrap();
        }));
    }
    let body = json!({"to": "alice", "text": "jam"});
    let doubt = socket_send(&h, body.clone(), "jam")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(!doubt.message.contains("nothing was sent"));
    // The registration (and its jam) completed within the send, which
    // awaited it before admitting again.
    assert_eq!(model.state.lock().unwrap().registers, 1);
    assert!(dir.is_file(), "jammed during the send");
    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(dir.with_extension("aside"), &dir).unwrap();
    let recovered = socket_send(&h, body, "jam").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2);
    h.stop().await;
}

// A plain 403 is not a renewable bearer: no re-registration, the operation
// stays pending (in doubt), and the same key sends it later.
#[tokio::test]
async fn a_forbidden_protected_send_does_not_renew_and_stays_recoverable() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_forbidden_protected_send_does_not_renew_and_stays_recoverable"
    )) {
        return;
    }
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    model
        .state
        .lock()
        .unwrap()
        .forbid
        .insert("forbidden".into());
    let register_attempts_before = requests(&seen, "/v1/register", None)
        .iter()
        .filter(|r| r.method == "POST")
        .count();
    let body = json!({"to": "alice", "text": "forbidden"});
    let doubt = socket_send(&h, body.clone(), "forbidden")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    let register_attempts_after_refusal = requests(&seen, "/v1/register", None)
        .iter()
        .filter(|r| r.method == "POST")
        .count();
    assert_eq!(
        model.state.lock().unwrap().registers,
        0,
        "no re-registration"
    );
    assert_eq!(requests(&seen, ENROLL, None).len(), 2, "no renewal either");
    model.state.lock().unwrap().forbid.clear();
    let sent = socket_send(&h, body, "forbidden").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    h.stop().await;
    assert_eq!(
        register_attempts_after_refusal, register_attempts_before,
        "a refused registration still counts as an attempted renewal"
    );
}

// Storage faults through /send, worded for their phase: before anything is
// sent, "nothing was sent" and no request; after Relaycast accepted, "may
// have been accepted", and the same key recovers the original receipt.
#[tokio::test]
async fn an_opted_in_agent_reports_storage_faults_by_phase() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_opted_in_agent_reports_storage_faults_by_phase"
    )) {
        return;
    }
    use support::op_sender_tls as tls;
    // The journal directory replaced by a file: nothing can be saved in it.
    fn jam(dir: &std::path::Path) {
        std::fs::rename(dir, dir.with_extension("aside")).unwrap();
        std::fs::write(dir, b"not a directory").unwrap();
    }
    fn unjam(dir: &std::path::Path) {
        std::fs::remove_file(dir).unwrap();
        std::fs::rename(dir.with_extension("aside"), dir).unwrap();
    }
    let outbox: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::default();
    let jam_on_accept = outbox.clone();
    let sends = engine_sends();
    let (h, _, private, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            "/v1/dm" => {
                // Accept, but first make the acceptance unrecordable.
                if let Some(dir) = jam_on_accept.lock().unwrap().take() {
                    jam(&dir);
                }
                sends(r)
            }
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let dir = private.join("op-sender-outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let dms = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/v1/dm")
            .count()
    };

    // Before the send, the journal cannot be read: whether this key was
    // ever sent cannot be told, so no promise that nothing was sent.
    jam(&dir);
    let unknown = socket_send(&h, json!({"to": "alice", "text": "unsaved"}), "before-send")
        .await
        .expect_err("refused");
    unjam(&dir);
    assert_eq!(
        (unknown.status, unknown.code.as_str()),
        (504, "send_in_doubt")
    );
    assert!(!unknown.message.contains("nothing was sent"));
    assert_eq!(dms(), 0);

    // This protected admission has no OP journal entry and is refused before
    // any network because its runtime key is missing. The response still
    // cannot rule out earlier ordinary use of the caller's key.
    let keys = private.join("op-sender-keys");
    let key_file = std::fs::read_dir(&keys)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::rename(&key_file, key_file.with_extension("aside")).unwrap();
    let refused = socket_send(&h, json!({"to": "alice", "text": "fresh"}), "fresh-refused")
        .await
        .expect_err("refused");
    std::fs::rename(key_file.with_extension("aside"), &key_file).unwrap();
    assert_eq!(
        (refused.status, refused.code.as_str()),
        (409, "sender_proof_unconfigured")
    );
    assert!(refused.message.contains("This protected admission"));
    assert!(refused.message.contains("did not send"));
    assert!(refused
        .message
        .contains("Prior use of this Idempotency-Key may have delivered"));
    assert!(refused.message.contains("same key"));
    assert!(!refused
        .message
        .to_ascii_lowercase()
        .contains("nothing was sent"));
    assert_eq!(dms(), 0, "nothing was sent");

    // After acceptance: the receipt cannot be recorded.
    *outbox.lock().unwrap() = Some(dir.clone());
    let body = json!({"to": "alice", "text": "accepted"});
    let doubt = socket_send(&h, body.clone(), "after-accept")
        .await
        .expect_err("in doubt");
    unjam(&dir);
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(
        doubt.message.contains("may have been accepted"),
        "{}",
        doubt.message
    );
    assert!(!doubt.message.contains("nothing was sent"));
    assert_eq!(dms(), 1);
    // The same key recovers the original message, not a second one.
    let original_post = requests(&seen, "/v1/dm", Some("after-accept"))
        .last()
        .cloned();
    let before_recovery = seen.lock().unwrap().len();
    let recovered = socket_send(&h, body, "after-accept").await.unwrap();
    let recovery_posts: Vec<_> = seen.lock().unwrap()[before_recovery..]
        .iter()
        .filter(|request| request.method == "POST" && request.path == "/v1/dm")
        .cloned()
        .collect();
    assert_eq!(recovered["message_id"], "500000000000000001");
    h.stop().await;
    let original_post = original_post.expect("actual original protected DM was captured");
    assert_eq!(
        recovery_posts.len(),
        1,
        "this fixture must actually resend the exact protected request once"
    );
    assert!(
        original_post.header("Relay-Sender-Proof").is_some()
            && original_post.header("Relay-Sender-Incarnation").is_some()
    );
    assert!(
        recovery_posts
            .iter()
            .all(|request| request.header("Idempotency-Key")
                == original_post.header("Idempotency-Key")
                && request.body == original_post.body
                && request.header("Relay-Sender-Proof")
                    == original_post.header("Relay-Sender-Proof")
                && request.header("Relay-Sender-Incarnation")
                    == original_post.header("Relay-Sender-Incarnation")),
        "every recovery DM is an exact resend; no new-key/body/proof/incarnation send"
    );
}

// MARK: Original authority first (CORE-RENEW-1/2/3 at 9395072)

/// All foreground routes, including identity and conversation reads.
/// The TLS recorder keeps the query string, unlike bridge URL.pathname.
fn foreground_op_request(r: &support::op_sender_tls::Seen) -> bool {
    let path = r.path.split('?').next().unwrap_or(&r.path);
    let queue = r.method == "GET" && path == "/v1/deliveries";
    let ack = r.method == "POST"
        && path
            .strip_prefix("/v1/deliveries/")
            .and_then(|p| p.strip_suffix("/ack"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'));
    let heartbeat = r.method == "POST" && path == "/v1/agents/heartbeat";
    !queue && !ack && !heartbeat
}

fn op_requests(seen: &Mutex<Vec<support::op_sender_tls::Seen>>) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|r| foreground_op_request(r))
        .count()
}

/// The agent's Gate token replaced (as a background renewal would) by one
/// relaygate accepts but has never bound.
fn swap_in_unbound_token(h: &Harness, model: &support::op_sender_tls::GateModel, token: &str) {
    model.state.lock().unwrap().valid.insert(token.into());
    let token = token.to_string();
    h.core
        .store
        .update(move |s| {
            s.tokens.insert(
                "codex-api".into(),
                crate::relay::workspace::Secret::new(token),
            );
        })
        .unwrap();
}

#[test]
fn foreground_request_count_keeps_identity_reads_but_excludes_queried_queue_polls() {
    let seen = Mutex::new(vec![
        support::op_sender_tls::Seen {
            method: "GET".into(),
            path: "/v1/deliveries?limit=100".into(),
            headers: vec![],
            body: vec![],
        },
        support::op_sender_tls::Seen {
            method: "GET".into(),
            path: "/v1/agent".into(),
            headers: vec![],
            body: vec![],
        },
        support::op_sender_tls::Seen {
            method: "GET".into(),
            path: "/v1/dm/conversations".into(),
            headers: vec![],
            body: vec![],
        },
    ]);
    assert_eq!(op_requests(&seen), 2);
    for (method, path) in [
        ("POST", "/v1/deliveries/one/ack?cursor=2"),
        ("POST", "/v1/agents/heartbeat?node=one"),
    ] {
        seen.lock().unwrap().push(support::op_sender_tls::Seen {
            method: method.into(),
            path: path.into(),
            headers: vec![],
            body: vec![],
        });
    }
    assert_eq!(
        op_requests(&seen),
        2,
        "queried background routes stay excluded"
    );
    for path in [
        "/v1/deliveries/one/extra/ack?cursor=2",
        "/v1/messages/42/replies?x=1",
    ] {
        seen.lock().unwrap().push(support::op_sender_tls::Seen {
            method: "POST".into(),
            path: path.into(),
            headers: vec![],
            body: vec![],
        });
    }
    assert_eq!(
        op_requests(&seen),
        4,
        "other foreground paths are still counted"
    );
}

// Recorded answers are returned as they are: a changed token and an
// unavailable Control renew nothing and make no request at all.
#[tokio::test]
async fn cached_answers_take_no_renewal_and_make_no_request() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "cached_answers_take_no_renewal_and_make_no_request"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    model.state.lock().unwrap().stale.insert("refused".into());
    let accepted = socket_send(&h, json!({"to": "alice", "text": "a"}), "accepted")
        .await
        .unwrap();
    assert_eq!(accepted["message_id"], "500000000000000002");
    let refused = json!({"to": "alice", "text": "r"});
    assert_eq!(
        code(socket_send(&h, refused.clone(), "refused").await),
        (409, "sender_proof_refused".into())
    );
    swap_in_unbound_token(&h, &model, "rg_codex-api_background");
    model.state.lock().unwrap().control_down = true;
    let before = (op_requests(&seen), sender_state(&private, &agent));
    h.core.store.fail_writes(true);
    let again = socket_send(&h, json!({"to": "alice", "text": "a"}), "accepted")
        .await
        .unwrap();
    assert_eq!(again["message_id"], "500000000000000002");
    assert_eq!(
        code(socket_send(&h, refused, "refused").await),
        (409, "sender_proof_refused".into())
    );
    assert_eq!(op_requests(&seen), before.0, "no request");
    assert_eq!(
        sender_state(&private, &agent),
        before.1,
        "no lifecycle change"
    );
    assert_eq!(
        code(socket_send(&h, json!({"to": "alice", "text": "fresh"}), "fresh").await),
        // A read-only answer selection no longer rewrites an unchanged
        // store. The fresh request reaches the unavailable binding instead.
        (409, "sender_proof_pending".into())
    );
    h.core.store.fail_writes(false);
    h.stop().await;
}

// A pending operation frozen at origin A, while the agent's registration
// is now at origin B with another bearer: no request to B (or A), and no
// lifecycle change; it stays in doubt.
#[tokio::test]
async fn a_pending_operation_frozen_at_one_origin_makes_no_request_to_another() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_pending_operation_frozen_at_one_origin_makes_no_request_to_another"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    model.state.lock().unwrap().forbid.insert("pending".into());
    let body = json!({"to": "alice", "text": "p"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "pending").await),
        (504, "send_in_doubt".into())
    );
    let other = Arc::new(support::op_sender_tls::GateModel::default());
    other.state.lock().unwrap().valid.insert("rg_other".into());
    let answer = other.clone();
    let b = support::op_sender_tls::start(Box::new(move |r| answer.answer(r)));
    let url = b.url.clone();
    h.core
        .store
        .update(move |s| {
            for r in s.registrations.iter_mut().filter(|r| r.name == "codex-api") {
                r.base_url = url.clone();
            }
            s.tokens.insert(
                "codex-api".into(),
                crate::relay::workspace::Secret::new("rg_other"),
            );
        })
        .unwrap();
    let before = (
        op_requests(&seen),
        op_requests(&b.seen),
        sender_state(&private, &agent),
    );
    assert_eq!(
        code(socket_send(&h, body, "pending").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(op_requests(&b.seen), before.1, "nothing to origin B");
    assert_eq!(op_requests(&seen), before.0, "nothing to origin A");
    assert_eq!(
        sender_state(&private, &agent),
        before.2,
        "no lifecycle change"
    );
    h.stop().await;
}

// An operation from before an approved-ref change is answered by its
// original outcome only (relaygate allows that on any valid token): no
// renewal under the changed approval, no resend, one message.
#[tokio::test]
async fn an_old_operation_after_a_ref_change_is_recovered_by_its_outcome_only() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_old_operation_after_a_ref_change_is_recovered_by_its_outcome_only"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("old".into());
        g.expire_on_accept = true;
        g.register_down = true;
    }
    let body = json!({"to": "alice", "text": "old"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "old").await),
        (504, "send_in_doubt".into())
    );
    super::SenderStates::new(&private)
        .set_approved_ref(&agent, Some("approved-other"))
        .unwrap();
    swap_in_unbound_token(&h, &model, "rg_codex-api_background");
    model.state.lock().unwrap().control_down = true;
    let enrolls = requests(&seen, ENROLL, None).len();
    let recovered = socket_send(&h, body, "old").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(requests(&seen, ENROLL, None).len(), enrolls, "no renewal");
    assert_eq!(requests(&seen, "/v1/dm", Some("old")).len(), 1, "no resend");
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2);
    h.stop().await;
}

// Accepted with its answer lost, the outcome refused and then unavailable,
// with Control down. Uncertainty never promises nothing was sent; once the
// original outcome becomes readable it wins before any new binding.
#[tokio::test]
async fn a_retry_of_a_lost_acceptance_never_promises_nothing_was_sent() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_retry_of_a_lost_acceptance_never_promises_nothing_was_sent"
    )) {
        return;
    }
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("lost".into());
        g.expire_on_accept = true;
        g.control_down = true;
        g.outcome_down = true;
    }
    let body = json!({"to": "alice", "text": "lost"});
    let first = socket_send(&h, body.clone(), "lost")
        .await
        .expect_err("in doubt");
    assert_eq!((first.status, first.code.as_str()), (504, "send_in_doubt"));
    assert!(!first.message.contains("nothing was sent"));
    assert!(first.message.contains("same Idempotency-Key"));
    let uncertain = socket_send(&h, body.clone(), "lost")
        .await
        .expect_err("outcome still unavailable");
    assert_eq!(
        (uncertain.status, uncertain.code.as_str()),
        (504, "send_in_doubt")
    );
    assert!(!uncertain.message.contains("nothing was sent"));
    assert!(uncertain.message.contains("same Idempotency-Key"));
    // Control stays down, but the immutable original becomes readable.
    model.state.lock().unwrap().outcome_down = false;
    let again = socket_send(&h, body, "lost").await.unwrap();
    assert_eq!(again["message_id"], "500000000000000002");
    assert_eq!(requests(&seen, "/v1/dm", Some("lost")).len(), 1);
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2);
    h.stop().await;
}

// After a lost acceptance, the next call cannot read the journal: in
// doubt, no request, never "nothing was sent"; restored, it recovers the
// original.
#[tokio::test]
async fn an_unreadable_journal_on_a_retry_stays_in_doubt() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_unreadable_journal_on_a_retry_stays_in_doubt"
    )) {
        return;
    }
    let (h, model, private, seen, _, _fake) = gate_over_https().await;
    let token = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("lost".into());
        g.expire_on_accept = true;
        g.register_down = true;
    }
    let body = json!({"to": "alice", "text": "lost"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "lost").await),
        (504, "send_in_doubt".into())
    );
    let dir = private.join("op-sender-outbox");
    std::fs::rename(&dir, dir.with_extension("aside")).unwrap();
    std::fs::write(&dir, b"not a directory").unwrap();
    let before = op_requests(&seen);
    let doubt = socket_send(&h, body.clone(), "lost")
        .await
        .expect_err("in doubt");
    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(dir.with_extension("aside"), &dir).unwrap();
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(!doubt.message.contains("nothing was sent"));
    assert_eq!(op_requests(&seen), before, "no request");
    model.state.lock().unwrap().valid.insert(token);
    let recovered = socket_send(&h, body, "lost").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2);
    h.stop().await;
}

// An unexpected Unsupported on Unix cannot authorize an ordinary fallback.
// Native unsupported-platform policy is checked separately on Windows.
#[tokio::test]
async fn an_ordinary_gate_agent_fails_closed_on_unexpected_unsupported_sync() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_ordinary_gate_agent_fails_closed_on_unexpected_unsupported_sync"
    )) {
        return;
    }
    let h = Harness::start_gate().await;
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    let unsupported = super::test_sync::unsupported_under(&private);
    for key in [None, Some("ordinary-key")] {
        let body = json!({"to": "alice", "text": "ordinary"});
        let sent = match key {
            Some(key) => socket_send(&h, body, key).await,
            None => h.call(IN_CODEX, "POST", "/send", body).await,
        }
        .unwrap_err();
        assert_eq!(
            (sent.status, sent.code.as_str()),
            if key.is_some() {
                (504, "send_in_doubt")
            } else {
                (503, "save_failed")
            }
        );
    }
    assert!(h
        .fake
        .requests()
        .iter()
        .all(|r| !r.path.starts_with("/v1/agent/sender-incarnation")));
    assert!(!private.join("op-sender-outbox").exists());
    assert!(
        h.fake.requests().iter().all(|r| r.path != "/v1/dm"),
        "no unsigned message POST"
    );
    drop(unsupported);
    // A real I/O error is no "unsupported": fail closed.
    let state = private.join("op-sender-state");
    let _ = std::fs::remove_dir_all(&state);
    std::fs::write(&state, b"not a directory").unwrap();
    let failed = h
        .call(
            IN_CODEX,
            "POST",
            "/send",
            json!({"to": "alice", "text": "io"}),
        )
        .await;
    assert!(failed.is_err(), "{failed:?}");
    h.stop().await;
}

// The same Unsupported sync for an opted-in agent, and for a journaled
// operation after opting out: protected guarantees need it, so both are
// refused with no request.
#[tokio::test]
async fn protected_and_journaled_sends_fail_closed_where_directory_sync_is_unsupported() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "protected_and_journaled_sends_fail_closed_where_directory_sync_is_unsupported"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    model.state.lock().unwrap().forbid.insert("pending".into());
    let body = json!({"to": "alice", "text": "p"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "pending").await),
        (504, "send_in_doubt".into())
    );
    model.state.lock().unwrap().forbid.clear();
    let _unsupported = super::test_sync::unsupported_under(&private);
    let before = op_requests(&seen);
    let fresh = socket_send(&h, json!({"to": "alice", "text": "u"}), "u1").await;
    assert!(fresh.is_err(), "{fresh:?}");
    super::SenderStates::new(&private)
        .set_approved_ref(&agent, None)
        .unwrap_err();
    // Opting out needs the same durability; with it restored, opt out and
    // make sync unsupported again.
    drop(_unsupported);
    super::SenderStates::new(&private)
        .set_approved_ref(&agent, None)
        .unwrap();
    let _unsupported = super::test_sync::unsupported_under(&private);
    let journaled = socket_send(&h, body, "pending").await;
    assert!(journaled.is_err(), "{journaled:?}");
    assert_eq!(op_requests(&seen), before, "no request");
    h.stop().await;
}

// The agent's token expired before it was ever bound: relaygate refuses the
// binding renewal (401). The Gate registration is renewed once, the new
// token bound, and the message sent; nothing went out on the refused one.
#[tokio::test]
async fn a_token_refused_while_binding_renews_the_registration_once() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_token_refused_while_binding_renews_the_registration_once"
    )) {
        return;
    }
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    // A token Core holds but relaygate no longer accepts, never bound.
    h.core
        .store
        .update(|s| {
            s.tokens.insert(
                "codex-api".into(),
                crate::relay::workspace::Secret::new("rg_codex-api_expired"),
            );
        })
        .unwrap();
    let sent = socket_send(&h, json!({"to": "alice", "text": "x"}), "expired")
        .await
        .unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().registers, 1);
    assert_eq!(requests(&seen, "/v1/dm", Some("expired")).len(), 1);
    assert_eq!(gate_token_of(&h), "rg_codex-api_renewed_1");
    h.stop().await;
}

// An invalid protected request is refused before any binding renewal: no
// lifecycle traffic for a send that could never be made.
#[tokio::test]
async fn an_invalid_request_never_renews_a_binding() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_invalid_request_never_renews_a_binding"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    swap_in_unbound_token(&h, &model, "rg_codex-api_background");
    let agent_id = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent_id, "abc"))
        .unwrap();
    let challenges = || requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len();
    let before = (
        requests(&seen, ENROLL, None).len(),
        sender_state(&private, &agent),
        challenges(),
    );
    let refused = socket_send(
        &h,
        json!({"to": "alice", "text": "x", "reply_to": "abc"}),
        "bad",
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(requests(&seen, ENROLL, None).len(), before.0, "no renewal");
    assert_eq!(challenges(), before.2, "no challenge");
    assert_eq!(sender_state(&private, &agent), before.1);
    h.stop().await;
}

// A /send renews the Gate registration at most once: here the token is
// refused while binding (one renewal), and the renewed token is refused
// again on the send itself. No second registration: in doubt.
#[tokio::test]
async fn one_send_renews_the_gate_registration_at_most_once() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "one_send_renews_the_gate_registration_at_most_once"
    )) {
        return;
    }
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    h.core
        .store
        .update(|s| {
            s.tokens.insert(
                "codex-api".into(),
                crate::relay::workspace::Secret::new("rg_codex-api_expired"),
            );
        })
        .unwrap();
    model.state.lock().unwrap().expire_after_binding = true;
    let register_attempts = requests(&seen, "/v1/register", None).len();
    let doubt = socket_send(&h, json!({"to": "alice", "text": "x"}), "budget")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(model.state.lock().unwrap().registers, 1, "one renewal");
    assert_eq!(
        requests(&seen, "/v1/register", None).len(),
        register_attempts + 1,
        "one registration attempt, including any refused attempt"
    );
    assert_eq!(requests(&seen, "/v1/dm", Some("budget")).len(), 1);
    h.stop().await;
}

// The first attempt's claim of its automatic answer cannot be saved: it
// sends nothing, but its operation is journaled with the answer it fixed. A
// retry while claims still fail sends nothing either. Once claims are saved
// again, the retry claims exactly its own answer and then sends, once.
#[tokio::test]
async fn a_journaled_operation_that_never_claimed_claims_its_own_answer_before_sending() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_journaled_operation_that_never_claimed_claims_its_own_answer_before_sending"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    use support::op_sender_tls as tls;
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/messages/888/replies" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000042", "message": {"id": "500000000000000042"}}})
                    .to_string(),
            )),
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let route_agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "888"))
        .unwrap();
    seed_unclaimed(&h, &agent_id, "888");
    let body = json!({"to": "alice", "text": "reply", "reply_to": "888"});
    let sends = || requests(&seen, "/v1/messages/888/replies", None).len();
    claim_save_failures::arm(&h.core.store.path(), true);
    assert_eq!(
        code(socket_send(&h, body.clone(), "unclaimed").await),
        (503, "save_failed".into()),
        "nothing was sent"
    );
    assert_eq!(sends(), 0);
    // Journaled now; still unable to claim: still nothing sent.
    assert_eq!(
        code(socket_send(&h, body.clone(), "unclaimed").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(sends(), 0);
    claim_save_failures::arm(&h.core.store.path(), false);
    assert_eq!(claim_of(&h, "888"), None);
    let sent = socket_send(&h, body, "unclaimed").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000042");
    assert_eq!(sends(), 1, "one send");
    assert_eq!(claim_of(&h, "888"), Some(true), "its own answer claimed");
    h.stop().await;
}

// A direct message whose first claim was not saved fixes the answer it was
// to claim; a newer answer from the same peer that arrives meanwhile is
// never taken by the retry, which claims the original and sends once.
#[tokio::test]
async fn a_journaled_dm_claims_the_answer_it_fixed_not_a_newer_one() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_journaled_dm_claims_the_answer_it_fixed_not_a_newer_one"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000043", "message": {"id": "500000000000000043"}}})
                    .to_string(),
            )),
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    seed_unclaimed(&h, &agent_id, "4001");
    let body = json!({"to": "alice", "text": "dm"});
    claim_save_failures::arm(&h.core.store.path(), true);
    assert_eq!(
        code(socket_send(&h, body.clone(), "fixed").await),
        (503, "save_failed".into())
    );
    claim_save_failures::arm(&h.core.store.path(), false);
    seed_unclaimed(&h, &agent_id, "4002");
    let sent = socket_send(&h, body, "fixed").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000043");
    assert_eq!(requests(&seen, "/v1/dm", Some("fixed")).len(), 1);
    assert_eq!(claim_of(&h, "4001"), Some(true), "the answer it fixed");
    assert_eq!(claim_of(&h, "4002"), None, "never the newer one");
    h.stop().await;
}

// An accepted reply (its answer lost) left awaiting its own same-family
// renewal: the same key learns the original outcome first, under the
// lock, before any destination check. It returns the original receipt with
// no conversation lookup, no renewal, no second send and no claim.
#[tokio::test]
async fn an_accepted_reply_awaiting_renewal_is_recovered_before_destination_checks() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_accepted_reply_awaiting_renewal_is_recovered_before_destination_checks"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "778"))
        .unwrap();
    seed_unclaimed(&h, &agent, "778");
    {
        // Accepted, the answer lost and bearer expired; original outcome is
        // temporarily unavailable. A real failed Control renewal follows.
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("accepted-awaiting".into());
        g.expire_on_accept = true;
        g.control_down_on_register = true;
        g.outcome_down = true;
    }
    let body = json!({"to": "alice", "text": "accepted", "reply_to": "778"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "accepted-awaiting").await),
        (504, "send_in_doubt".into())
    );
    // Run a real failed renewal against the fake Control to establish the
    // pre-existing pending enrollment; do not fabricate that journal state.
    let url = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.agent_id == agent)
            .unwrap()
            .base_url
            .clone()
    });
    assert!(fixture_renewal_is_refused(&private, &agent, &url, &gate_token_of(&h)).await);
    model.state.lock().unwrap().outcome_down = false;
    // It is awaiting its own same-family renewal now.
    assert_eq!(
        sender_state(&private, &agent).pending.map(|p| p.operation),
        Some(crate::relay::op_sender::Operation::Renew)
    );
    let original = model
        .state
        .lock()
        .unwrap()
        .accepted
        .get("accepted-awaiting")
        .cloned()
        .expect("accepted");
    // Control stays down: the destination and renewal would both fail now.
    // The answer is unclaimed again, so any claim by the recovery shows.
    seed_unclaimed(&h, &agent, "778");
    let (self_checks, checks, sends, enrolls, claimed) = (
        requests(&seen, "/v1/agent", None).len(),
        requests(&seen, "/v1/dm/conversations", None).len(),
        requests(&seen, "/v1/messages/778/replies", None).len(),
        requests(&seen, ENROLL, None).len(),
        claim_of(&h, "778"),
    );
    let recovered = socket_send(&h, body, "accepted-awaiting").await.unwrap();
    assert_eq!(recovered["message_id"], original.as_str());
    assert_eq!(
        requests(&seen, "/v1/dm/conversations", None).len(),
        checks,
        "no conversation destination check"
    );
    assert_eq!(
        requests(&seen, "/v1/agent", None).len(),
        self_checks,
        "no self destination check"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/778/replies", None).len(),
        sends,
        "no second send"
    );
    assert_eq!(requests(&seen, ENROLL, None).len(), enrolls, "no renewal");
    assert_eq!(claim_of(&h, "778"), claimed, "no claim");
    h.stop().await;
}

// A pending retry (its earlier attempt accepted, answer lost) that runs out
// of time while it still waits for the Gate lock, before writing anything:
// in doubt with the same-key instruction, never "nothing was sent"; then
// the same key recovers the original message.
#[tokio::test]
async fn a_pending_retry_that_times_out_before_writing_stays_in_doubt() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_pending_retry_that_times_out_before_writing_stays_in_doubt"
    )) {
        return;
    }
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    let token = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("slow".into());
        g.expire_on_accept = true;
        g.register_down = true;
    }
    let body = json!({"to": "alice", "text": "slow"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "slow").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(
        model.state.lock().unwrap().accepted.len(),
        2,
        "accepted once"
    );
    // Another holder keeps the Gate lock past this retry's deadline.
    crate::relay::outbound::send_trace::set_test_deadline("slow", Duration::from_secs(2));
    let held = h.core.gate_locks.get("codex-api").lock_owned().await;
    let before = requests(&seen, "/v1/dm", Some("slow")).len();
    let store = h.core.store.path();
    crate::relay::outbound::GATE_LOCK_WAITS
        .lock()
        .unwrap()
        .retain(|p| p != &store);
    let doubt = socket_send(&h, body.clone(), "slow")
        .await
        .expect_err("in doubt");
    assert!(
        crate::relay::outbound::GATE_LOCK_WAITS
            .lock()
            .unwrap()
            .contains(&store),
        "the deadline passed while waiting for the Gate lock"
    );
    drop(held);
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(
        !doubt.message.contains("nothing was sent"),
        "{}",
        doubt.message
    );
    assert!(doubt.message.contains("same key"), "{}", doubt.message);
    assert_eq!(requests(&seen, "/v1/dm", Some("slow")).len(), before);
    // The bearer works again: the same key recovers the original id.
    crate::relay::outbound::send_trace::set_test_deadline("slow", Duration::from_secs(45));
    model.state.lock().unwrap().valid.insert(token);
    let recovered = socket_send(&h, body, "slow").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2, "one message");
    h.stop().await;
}

// The same pending retry, but out of time while the caller is still being
// identified (before any admission): a keyed request is uncertain from its
// first moment, so in doubt, never "nothing was sent".
#[tokio::test]
async fn a_pending_retry_that_times_out_while_identified_stays_in_doubt() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_pending_retry_that_times_out_while_identified_stays_in_doubt"
    )) {
        return;
    }
    let (h, model, _, _, _, _fake) = gate_over_https().await;
    let token = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("slow-id".into());
        g.expire_on_accept = true;
        g.register_down = true;
    }
    let body = json!({"to": "alice", "text": "slow-id"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "slow-id").await),
        (504, "send_in_doubt".into())
    );
    // Identification is held once it has begun, past the deadline.
    crate::relay::outbound::send_trace::set_test_deadline("slow-id", Duration::from_secs(2));
    let (entered, entering) = std::sync::mpsc::channel();
    let (resume, resuming) = std::sync::mpsc::channel();
    let (outcome, observed) = std::sync::mpsc::channel();
    *h.sessions.16.lock().unwrap() = Some(support::bridge::CallerGate {
        entered,
        resume: resuming,
        outcome,
    });
    let doubt = socket_send(&h, body.clone(), "slow-id").await;
    assert!(
        entering.try_recv().is_ok(),
        "the deadline passed during caller identification"
    );
    resume
        .send(())
        .expect("caller gate still waiting for explicit release");
    assert_eq!(
        tokio::task::spawn_blocking(move || observed.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap(),
        Ok(()),
        "caller was explicitly resumed, not timed out/disconnected"
    );
    let doubt = doubt.expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(
        !doubt.message.contains("nothing was sent"),
        "{}",
        doubt.message
    );
    crate::relay::outbound::send_trace::set_test_deadline("slow-id", Duration::from_secs(45));
    model.state.lock().unwrap().valid.insert(token);
    let recovered = socket_send(&h, body, "slow-id").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    h.stop().await;
}

// No protected journal cannot rule out an earlier ordinary acceptance.
// A real same-key ordinary attachment retry stalled during its upload must
// retain original uncertainty; the current attempt itself never posts.
#[tokio::test]
async fn an_ordinary_keyed_retry_stalled_uploading_preserves_prior_uncertainty() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_ordinary_keyed_retry_stalled_uploading_preserves_prior_uncertainty"
    )) {
        return;
    }
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let dir = sendable_dir();
    let file = dir.path().join("note.txt");
    std::fs::write(&file, b"hi").unwrap();
    let body = json!({"to":"alice", "text":"x", "files":[file.to_str().unwrap()]});
    let original = socket_send(&h, body.clone(), "ordinary-upload")
        .await
        .unwrap();
    assert!(original["message_id"].is_string());
    let posts_before = h.fake.calls("POST", "/v1/dm").len();
    assert_eq!(posts_before, 1, "actual first ordinary send accepted");
    let release = h.fake.hold("POST /v1/files/upload");
    // The upload is parked until released, so the deadline can only pass
    // while it is held; a generous one keeps setup time out of it.
    crate::relay::outbound::send_trace::set_test_deadline(
        "ordinary-upload",
        Duration::from_secs(3),
    );
    let result = socket_send(&h, body, "ordinary-upload").await;
    // The deadline expired during the upload itself, not before it.
    assert_eq!(
        h.fake.held("POST /v1/files/upload"),
        1,
        "the upload reached the fake"
    );
    let _ = release.send(true);
    let error = result.expect_err("timed out");
    assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
    assert!(
        !error.message.contains("nothing was sent"),
        "{}",
        error.message
    );
    assert!(error.message.contains("same key"), "{}", error.message);
    assert_eq!(
        h.fake.calls("POST", "/v1/dm").len(),
        posts_before,
        "held retry upload never reached a second DM"
    );
    crate::relay::outbound::send_trace::set_test_deadline(
        "ordinary-upload",
        Duration::from_secs(45),
    );
    h.stop().await;
}

// A `to` + `reply_to` beneath a delivered channel mention (a thread parent
// from the named sender, not a private DM): a channel-thread reply, which an
// opted-in agent refuses before any journal, upload or claim. Nothing
// protected or unsigned is sent, and the eligible automatic answer stays
// unclaimed.
#[tokio::test]
async fn an_opted_in_reply_beneath_a_channel_thread_is_refused_before_any_claim() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_opted_in_reply_beneath_a_channel_thread_is_refused_before_any_claim"
    )) {
        return;
    }
    use crate::relay::store::{Destination, Reply};
    use support::op_sender_tls as tls;
    let (h, agent_id, private, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/messages/777/replies" => Some((
                201,
                json!({"ok": true, "data": {"id": "7", "message": {"id": "7"}}}).to_string(),
            )),
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| {
            record_route(s, &agent, "777", "mention", "ch_general");
            s.replies.get_or_insert_with(Vec::new).push(Reply {
                agent_id: agent.clone(),
                message_id: "777".into(),
                destination: Destination::thread("777"),
                claimed: None,
                sender_name: Some("alice".into()),
                sender_address: None,
                channel_id: Some("ch_general".into()),
                routing_version: Some(1),
            });
        })
        .unwrap();
    assert_eq!(
        code(
            socket_send(
                &h,
                json!({"to": "alice", "text": "x", "reply_to": "777"}),
                "channel-thread"
            )
            .await
        ),
        (409, "sender_proof_unsupported".into())
    );
    assert!(
        requests(&seen, "/v1/messages/777/replies", None).is_empty(),
        "no protected send"
    );
    assert!(
        h.fake.calls("POST", "/v1/messages/777/replies").is_empty(),
        "no unsigned send"
    );
    let claimed = h.core.store.read(|s| {
        s.replies
            .iter()
            .flatten()
            .find(|r| r.message_id == "777")
            .map(|r| r.claimed)
            .expect("the automatic answer exists")
    });
    assert_eq!(claimed, None, "the automatic answer is still eligible");
    let journaled = std::fs::read_dir(private.join("op-sender-outbox"))
        .map(|dir| dir.count())
        .unwrap_or(0);
    assert_eq!(journaled, 0, "nothing journaled");
    h.stop().await;
}

// One Gate registration renewal per /send, the reply's private-conversation
// check included: the token is refused while checking the parent's
// conversation (one renewal), and the renewed token is refused again on the
// send itself. No second registration: in doubt.
#[tokio::test]
async fn reply_verification_shares_the_one_renewal_per_send() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "reply_verification_shares_the_one_renewal_per_send"
    )) {
        return;
    }
    use crate::relay::store::{Destination, Reply};
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let first = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.valid.remove(&first);
        g.expire_after_binding = true;
    }
    let parent_agent = agent.clone();
    h.core
        .store
        .update(move |s| {
            record_private_dm_route(s, &parent_agent, "889");
            s.replies.get_or_insert_with(Vec::new).push(Reply {
                agent_id: parent_agent.clone(),
                message_id: "889".into(),
                destination: Destination::thread("889"),
                claimed: None,
                sender_name: Some("alice".into()),
                sender_address: None,
                channel_id: None,
                routing_version: Some(1),
            });
        })
        .unwrap();
    let result = socket_send(
        &h,
        json!({"to": "alice", "text": "x", "reply_to": "889"}),
        "verify-budget",
    )
    .await;
    // The ordinary self check now precedes the conversation list. The
    // expired bearer is refused there, then the renewed bearer reaches
    // the list; a later refusal still cannot buy a second registration.
    let selves = requests(&seen, "/v1/agent", None);
    assert!(selves.len() >= 2, "self checked, refused, checked again");
    let first_header = format!("Bearer {first}");
    assert!(selves[0].header("Authorization") == Some(first_header.as_str()));
    assert!(selves
        .iter()
        .skip(1)
        .any(|r| r.header("Authorization").is_some_and(|h| h != first_header)));
    assert_eq!(
        requests(&seen, "/v1/dm/conversations", None).len(),
        1,
        "only the authenticated renewed lookup reaches the list"
    );
    assert_eq!(model.state.lock().unwrap().registers, 1, "one renewal");
    assert_eq!(
        requests(&seen, "/v1/register", None).len(),
        1,
        "no second registration attempt"
    );
    // The reply reached dispatch with the renewed bearer (and was refused
    // there, the 401 that competes for the budget).
    let replies = requests(&seen, "/v1/messages/889/replies", Some("verify-budget"));
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0].header("Authorization"),
        Some("Bearer rg_codex-api_renewed_1")
    );
    let error = result.expect_err("in doubt");
    assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
    h.stop().await;
}

// A protected private-DM reply accepted with its answer lost, whose parent
// route the store then prunes: the same key is recovery only. Its original
// outcome is learned with no new send, no claim and no destination check,
// while a changed body under the key is still refused, and a key with no
// journaled operation still gets the original refusal.
#[tokio::test]
async fn a_journaled_reply_whose_parent_was_pruned_recovers_its_original() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_journaled_reply_whose_parent_was_pruned_recovers_its_original"
    )) {
        return;
    }
    use crate::relay::store::{Destination, Reply};
    use support::op_sender_tls as tls;
    let known = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let k = known.clone();
    // Recorded only when the reply actually arrives.
    let accepted: Arc<Mutex<Option<tls::AcceptedOperation>>> = Arc::default();
    let acc = accepted.clone();
    let runtime_public_key: Arc<Mutex<Option<String>>> = Arc::default();
    let public = runtime_public_key.clone();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            // Accepted (as 500000000000000055), the answer lost.
            "/v1/messages/888/replies" => {
                assert_eq!(r.method, "POST");
                let public = public
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("actual enrollment key");
                let original =
                    tls::AcceptedOperation::from_verified_send(r, &public, "500000000000000055")
                        .expect("accept only the exact authenticated original operation");
                *acc.lock().unwrap() = Some(original);
                None
            }
            "/v1/agent/sender-incarnation/outcome"
                if k.load(std::sync::atomic::Ordering::SeqCst) =>
            {
                match acc.lock().unwrap().clone() {
                    Some(original) => {
                        let lookup: Value = serde_json::from_slice(&r.body).unwrap();
                        if r.method != "POST" || !original.matches_lookup(&lookup) {
                            return tls::fail(409, "sender_incarnation_conflict");
                        }
                        tls::ok(json!({
                            "status": "accepted", "message_id": original.message_id,
                            "outcome": {"id": original.message_id},
                        }))
                    }
                    None => tls::ok(json!({"status": "missing"})),
                }
            }
            "/v1/agent/sender-incarnation/outcome" => tls::fail(503, "unavailable"),
            _ => {
                if r.method == "POST" && r.path == ENROLL {
                    let body: Value = serde_json::from_slice(&r.body).unwrap();
                    *public.lock().unwrap() =
                        body["runtime_public_key"].as_str().map(str::to_owned);
                }
                tls::enrollment(r)
            }
        }),
    )
    .await;
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| {
            record_private_dm_route(s, &agent, "888");
            s.replies.get_or_insert_with(Vec::new).push(Reply {
                agent_id: agent.clone(),
                message_id: "888".into(),
                destination: Destination::thread("888"),
                claimed: None,
                sender_name: Some("alice".into()),
                sender_address: None,
                channel_id: None,
                routing_version: Some(1),
            });
        })
        .unwrap();
    let body = json!({"to": "alice", "text": "reply", "reply_to": "888"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "pruned").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(
        requests(&seen, "/v1/messages/888/replies", None).len(),
        1,
        "the original reply was received"
    );
    // The parent's route is pruned; its eligible answer is unclaimed again.
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| {
            if let Some(routes) = s.reply_routes.as_mut() {
                routes.retain(|r| !(r.agent_id == agent && r.message_id == "888"));
            }
            for reply in s.replies.iter_mut().flatten() {
                reply.claimed = None;
            }
            if let Some(claims) = s.reply_claims.as_mut() {
                claims.retain(|c| !(c.agent_id == agent && c.message_id == "888"));
            }
        })
        .unwrap();
    let claimed = || {
        h.core.store.read(|s| {
            s.replies
                .iter()
                .flatten()
                .find(|r| r.message_id == "888")
                .map(|r| r.claimed)
                .expect("the automatic answer exists")
        })
    };
    let sends = requests(&seen, "/v1/messages/888/replies", None).len();
    // Another key on the pruned parent: no operation to recover.
    assert_eq!(
        code(socket_send(&h, body.clone(), "never-sent").await),
        (403, "reply_target_not_allowed".into())
    );
    // The same key with another body: never this operation.
    assert_eq!(
        code(
            socket_send(
                &h,
                json!({"to": "alice", "text": "other", "reply_to": "888"}),
                "pruned"
            )
            .await
        )
        .0,
        409
    );
    // The outcome becomes known: the original id, with nothing sent.
    known.store(true, std::sync::atomic::Ordering::SeqCst);
    let lookups = requests(&seen, "/v1/dm/conversations", None).len();
    let self_reads = requests(&seen, "/v1/agent", None).len();
    let recovered = socket_send(&h, body, "pruned").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000055");
    assert_eq!(
        requests(&seen, "/v1/messages/888/replies", None).len(),
        sends,
        "no new send"
    );
    assert_eq!(
        requests(&seen, "/v1/dm/conversations", None).len(),
        lookups,
        "no destination lookup"
    );
    assert_eq!(claimed(), None, "no claim");
    assert_eq!(
        requests(&seen, "/v1/agent", None).len(),
        self_reads,
        "original receipt recovery does not authenticate a new destination"
    );
    h.stop().await;
}

fn seed_unclaimed(h: &Harness, agent: &str, parent: &str) {
    use crate::relay::store::{Destination, Reply};
    let (agent, parent) = (agent.to_string(), parent.to_string());
    h.core
        .store
        .update(move |s| {
            let replies = s.replies.get_or_insert_with(Vec::new);
            replies.retain(|r| r.message_id != parent);
            replies.push(Reply {
                agent_id: agent,
                message_id: parent.clone(),
                destination: Destination::thread(&parent),
                claimed: None,
                sender_name: Some("alice".into()),
                sender_address: None,
                channel_id: None,
                routing_version: Some(1),
            });
            // A fresh opportunity: no earlier operation owns it.
            if let Some(claims) = s.reply_claims.as_mut() {
                claims.retain(|c| c.message_id != parent);
            }
        })
        .unwrap();
}

fn claim_of(h: &Harness, parent: &str) -> Option<bool> {
    let parent = parent.to_string();
    h.core.store.read(|s| {
        s.replies
            .iter()
            .flatten()
            .find(|r| r.message_id == parent)
            .map(|r| r.claimed)
            .expect("the automatic answer exists")
    })
}

// A recorded protected reply whose parent route is still kept, while its
// conversation would now fail the destination check (a third participant
// joined): the same key returns the original result from the journal,
// before any network destination check; a new send there is still refused.
#[tokio::test]
async fn a_recorded_reply_is_recovered_before_destination_checks() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_recorded_reply_is_recovered_before_destination_checks"
    )) {
        return;
    }
    use support::op_sender_tls as tls;
    let shared = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sh = shared.clone();
    let me_id: Arc<Mutex<String>> = Arc::default();
    let mi = me_id.clone();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            "/v1/messages/888/replies" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000066", "message": {"id": "500000000000000066"}}})
                    .to_string(),
            )),
            // Now shared with a third agent.
            "/v1/dm/conversations" if sh.load(std::sync::atomic::Ordering::SeqCst) => {
                tls::ok(json!([{
                    "id": format!("dm_{PRIVATE_PAIR}"), "type": "1:1", "unread_count": 0,
                    "participants": [
                        {"agent_id": mi.lock().unwrap().clone(), "agent_name": "codex-api"},
                        {"agent_id": ALICE_ID, "agent_name": "alice"},
                        {"agent_id": "agent-carol", "agent_name": "carol"},
                    ],
                }]))
            }
            _ => tls::enrollment(r),
        }),
    )
    .await;
    *me_id.lock().unwrap() = agent_id.clone();
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent, "888"))
        .unwrap();
    seed_unclaimed(&h, &agent_id, "888");
    let body = json!({"to": "alice", "text": "reply", "reply_to": "888"});
    let first = socket_send(&h, body.clone(), "recorded").await.unwrap();
    assert_eq!(first["message_id"], "500000000000000066");
    shared.store(true, std::sync::atomic::Ordering::SeqCst);
    seed_unclaimed(&h, &agent_id, "888");
    let (self_checks, checks, sends) = (
        requests(&seen, "/v1/agent", None).len(),
        requests(&seen, "/v1/dm/conversations", None).len(),
        requests(&seen, "/v1/messages/888/replies", None).len(),
    );
    let again = socket_send(&h, body.clone(), "recorded").await.unwrap();
    assert_eq!(again["message_id"], "500000000000000066");
    assert_eq!(
        requests(&seen, "/v1/dm/conversations", None).len(),
        checks,
        "no conversation destination check"
    );
    assert_eq!(
        requests(&seen, "/v1/agent", None).len(),
        self_checks,
        "no self destination check"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/888/replies", None).len(),
        sends
    );
    assert_eq!(claim_of(&h, "888"), None, "no claim");
    // A new send there is checked, and now refused.
    assert_eq!(
        code(socket_send(&h, body, "new-key").await),
        (409, "reply_target_not_direct".into())
    );
    h.stop().await;
}

// An in-doubt protected reply (accepted, its answer lost, no outcome yet)
// whose conversation has since become shared: the destination check blocks
// a resend, so the same key is answered by the original outcome alone,
// with no second send and no claim. A new key there is still refused.
#[tokio::test]
async fn an_in_doubt_reply_whose_destination_now_refuses_recovers_its_original_outcome() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_in_doubt_reply_whose_destination_now_refuses_recovers_its_original_outcome"
    )) {
        return;
    }
    check_changed_destination(false).await;
}

#[tokio::test]
async fn a_journaled_reply_rebound_to_a_thread_recovers_its_receipt() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_journaled_reply_rebound_to_a_thread_recovers_its_receipt"
    )) {
        return;
    }
    check_changed_destination(true).await;
}

async fn check_changed_destination(thread: bool) {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use support::op_sender_tls as tls;
    let (shared, outcome) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (sh, oc) = (shared.clone(), outcome.clone());
    let accepted: Arc<Mutex<Option<tls::AcceptedOperation>>> = Arc::default();
    let ac = accepted.clone();
    let runtime_public_key: Arc<Mutex<Option<String>>> = Arc::default();
    let public = runtime_public_key.clone();
    fn checked_outcome(
        original: &tls::AcceptedOperation,
        method: &str,
        lookup: &Value,
    ) -> Option<(u16, String)> {
        if method != "POST" || !original.matches_lookup(lookup) {
            return tls::fail(409, "sender_incarnation_conflict");
        }
        tls::ok(
            json!({"status":"accepted", "message_id":original.message_id,
            "outcome":{"id":original.message_id}}),
        )
    }
    let me_id: Arc<Mutex<String>> = Arc::default();
    let mi = me_id.clone();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            // Accepted, its answer lost.
            "/v1/messages/889/replies" => {
                let key = public
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("actual enrollment key");
                let verified =
                    tls::AcceptedOperation::from_verified_send(r, &key, "500000000000000067")
                        .expect("accept only the exact signed original reply");
                ac.lock().unwrap().get_or_insert(verified);
                None
            }
            "/v1/agent/sender-incarnation/outcome" if !oc.load(SeqCst) => {
                tls::fail(503, "sender_incarnation_unavailable")
            }
            "/v1/agent/sender-incarnation/outcome" => match ac.lock().unwrap().clone() {
                Some(original) => checked_outcome(
                    &original,
                    &r.method,
                    &serde_json::from_slice::<Value>(&r.body).unwrap(),
                ),
                None => tls::ok(json!({"status": "missing"})),
            },
            "/v1/dm/conversations" if sh.load(SeqCst) => tls::ok(json!([{
                "id": format!("dm_{PRIVATE_PAIR}"), "type": "1:1", "unread_count": 0,
                "participants": [
                    {"agent_id": mi.lock().unwrap().clone(), "agent_name": "codex-api"},
                    {"agent_id": ALICE_ID, "agent_name": "alice"},
                    {"agent_id": "agent-carol", "agent_name": "carol"},
                ],
            }])),
            _ => {
                if r.method == "POST" && r.path == ENROLL {
                    let body: Value = serde_json::from_slice(&r.body).unwrap();
                    *public.lock().unwrap() =
                        body["runtime_public_key"].as_str().map(str::to_owned);
                }
                tls::enrollment(r)
            }
        }),
    )
    .await;
    *me_id.lock().unwrap() = agent_id.clone();
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent, "889"))
        .unwrap();
    seed_unclaimed(&h, &agent_id, "889");
    let body = json!({"to": "alice", "text": "reply", "reply_to": "889"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "in-doubt").await),
        (504, "send_in_doubt".into())
    );
    let original = accepted.lock().unwrap().clone().expect("accepted");
    // A third participant joins (or the route becomes a thread). First
    // retry while the original outcome is still unavailable: the route
    // fence itself must prevent another POST, not an accepted receipt.
    if thread {
        h.core
            .store
            .update(|s| record_route(s, &agent_id, "889", "mention", "ch_general"))
            .unwrap();
    }
    shared.store(!thread, SeqCst);
    seed_unclaimed(&h, &agent_id, "889");
    let (sends, claimed) = (
        requests(&seen, "/v1/messages/889/replies", None).len(),
        claim_of(&h, "889"),
    );
    assert_eq!(claimed, None);
    assert_eq!(
        code(socket_send(&h, body.clone(), "in-doubt").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(
        requests(&seen, "/v1/messages/889/replies", None).len(),
        sends
    );
    assert_eq!(claim_of(&h, "889"), claimed);
    outcome.store(true, SeqCst);
    let recovered = socket_send(&h, body.clone(), "in-doubt").await.unwrap();
    assert_eq!(recovered["message_id"], original.message_id.as_str());
    assert!(
        recovered.get("reply").is_none(),
        "outcome-only recovery has no current send metadata"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/889/replies", None).len(),
        sends,
        "no second send"
    );
    assert_eq!(claim_of(&h, "889"), claimed, "no claim");
    // A new send there is checked, and refused.
    assert_eq!(
        code(socket_send(&h, body, "new-key-889").await),
        (
            409,
            if thread {
                "sender_proof_unsupported"
            } else {
                "reply_target_not_direct"
            }
            .into()
        )
    );
    let exact_lookup = json!({"request_key":original.request_key,
        "incarnation_id":original.incarnation_id,"original_proof_sha256":original.original_proof_sha256});
    let exact_fixture_answer = checked_outcome(&original, "POST", &exact_lookup);
    let mismatch_answers =
        ["request_key", "incarnation_id", "original_proof_sha256"].map(|field| {
            let mut wrong = exact_lookup.clone();
            wrong[field] = json!("different-original");
            checked_outcome(&original, "POST", &wrong).map(|answer| answer.0)
        });
    h.stop().await;
    assert_eq!(exact_fixture_answer.map(|answer| answer.0), Some(200));
    assert_eq!(
        mismatch_answers,
        [Some(409); 3],
        "the actual responder predicate refuses each wrong original tuple component"
    );
}

// A pruned-parent recovery whose outcome lookup is refused (401): the Gate
// registration is renewed, and the re-admitted operation is still a
// recovery. It learns the original outcome and never resends, binds or
// claims.
#[tokio::test]
async fn a_recovery_stays_one_across_a_gate_renewal() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_recovery_stays_one_across_a_gate_renewal"
    )) {
        return;
    }
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let token = gate_token_of(&h);
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "888"))
        .unwrap();
    seed_unclaimed(&h, &agent, "888");
    {
        // Accepted, the answer lost, the outcome unknown: pending, with no
        // renewal attempted.
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("rk".into());
        g.outcome_down = true;
    }
    let body = json!({"to": "alice", "text": "reply", "reply_to": "888"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "rk").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(model.state.lock().unwrap().registers, 0);
    // The parent's route is pruned, the outcome is known again, and the
    // bearer has expired (the outcome lookup will be refused with 401).
    let pruned = agent.clone();
    h.core
        .store
        .update(move |s| {
            if let Some(routes) = s.reply_routes.as_mut() {
                routes.retain(|r| !(r.agent_id == pruned && r.message_id == "888"));
            }
        })
        .unwrap();
    seed_unclaimed(&h, &agent, "888");
    {
        let mut g = model.state.lock().unwrap();
        g.outcome_down = false;
        g.valid.remove(&token);
    }
    let (sends, enrolls) = (
        requests(&seen, "/v1/messages/888/replies", None).len(),
        requests(&seen, ENROLL, None).len(),
    );
    let recovered = socket_send(&h, body, "rk").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().registers, 1, "renewed once");
    assert_eq!(
        requests(&seen, "/v1/messages/888/replies", None).len(),
        sends,
        "never resent"
    );
    assert_eq!(
        requests(&seen, ENROLL, None).len(),
        enrolls,
        "no binding renewal"
    );
    assert_eq!(claim_of(&h, "888"), None, "no claim");
    h.stop().await;
}

// The HTTPS fakes verify the proof as relaygate does: a request whose
// signed body was altered is refused, so the positive socket tests prove
// real, matching signatures.
#[test]
fn the_fake_engine_refuses_a_proof_that_does_not_match() {
    let folder = tempfile::tempdir().unwrap();
    let key = super::KeyStore::new(folder.path())
        .create("local-1")
        .unwrap();
    let verifier = ProofVerifier {
        public_key: key.public_key(),
        workspace_id: "4242".into(),
        agent_id: "300000000000000001".into(),
        incarnation_id: "si_tls_1".into(),
    };
    let body = br#"{"to":"alice","text":"x","mode":"wait"}"#.to_vec();
    let intent = super::Intent::new(
        "4242",
        "300000000000000001",
        "si_tls_1",
        "k1",
        "/v1/dm",
        &body,
    )
    .unwrap();
    let headers = key.sign_send(&intent);
    let seen = |body: Vec<u8>, proof: &str| support::op_sender_tls::Seen {
        method: "POST".into(),
        path: "/v1/dm".into(),
        headers: vec![
            ("Idempotency-Key".into(), "k1".into()),
            (
                "Relay-Sender-Incarnation".into(),
                headers.incarnation.clone(),
            ),
            ("Relay-Sender-Proof".into(), proof.into()),
        ],
        body,
    };
    assert!(verifier.accepts(&seen(body.clone(), &headers.proof)));
    assert!(
        !verifier.accepts(&seen(b"{}".to_vec(), &headers.proof)),
        "body changed"
    );
    assert!(
        !verifier.accepts(&seen(body.clone(), "e30")),
        "no signature"
    );
    // Every field valid, only the signature changed: refused.
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut proof: Value = serde_json::from_slice(&b64.decode(&headers.proof).unwrap()).unwrap();
    let mut signature = b64.decode(proof["signature"].as_str().unwrap()).unwrap();
    signature[0] ^= 0x01;
    proof["signature"] = b64.encode(signature).into();
    let forged = b64.encode(serde_json::to_vec(&proof).unwrap());
    assert!(
        !verifier.accepts(&seen(body.clone(), &forged)),
        "bad signature"
    );
    // A valid POST proof on another method: refused.
    let mut put = seen(body, &headers.proof);
    put.method = "PUT".into();
    assert!(!verifier.accepts(&put), "not a POST");
}

// A retained-parent reply left pending by a same-family binding renewal
// that Control refused: once Control recovers, the same key passes the
// current destination checks, completes the renewal and sends, once. It is
// never held at outcome-only.
#[tokio::test]
async fn a_reply_awaiting_its_own_renewal_resumes_after_control_recovers() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_reply_awaiting_its_own_renewal_resumes_after_control_recovers"
    )) {
        return;
    }
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "777"))
        .unwrap();
    seed_unclaimed(&h, &agent, "777");
    // A fresh token that binds, then is refused on the send (401). The
    // registration renews, and Control is down for the new token's binding:
    // the journaled reply is left awaiting its own same-family renewal.
    swap_in_unbound_token(&h, &model, "rg_codex-api_fresh");
    {
        let mut g = model.state.lock().unwrap();
        g.expire_after_binding = true;
        g.control_down_on_register = true;
    }
    let body = json!({"to": "alice", "text": "resume", "reply_to": "777"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "resume").await),
        (504, "send_in_doubt".into())
    );
    {
        let mut g = model.state.lock().unwrap();
        g.control_down = false;
        g.control_down_on_register = false;
        g.expire_after_binding = false;
    }
    let sent = socket_send(&h, body, "resume").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2, "one message");
    let replies = requests(&seen, "/v1/messages/777/replies", Some("resume"));
    assert_eq!(replies.len(), 2, "refused once, then sent once");
    assert_eq!(replies[0].body, replies[1].body);
    h.stop().await;
}

// A stale positive hint reaches a lock-held Peek that journals nothing.
// The normal fresh admission then journals and sends the valid reply once.
#[tokio::test]
async fn a_stale_positive_hint_peeks_without_journaling_then_fresh_admission_sends() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_stale_positive_hint_peeks_without_journaling_then_fresh_admission_sends"
    )) {
        return;
    }
    let (h, agent, private, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| {
            if r.path == "/v1/messages/999/replies" {
                support::op_sender_tls::ok(
                    json!({"id":"500000000000000090","message":{"id":"500000000000000090"}}),
                )
            } else {
                support::op_sender_tls::enrollment(r)
            }
        }),
    )
    .await;
    h.core
        .store
        .update(|s| record_private_dm_route(s, &agent, "999"))
        .unwrap();
    seed_unclaimed(&h, &agent, "999");
    let hint = crate::relay::outbound::ForcedJournalHint::new("phantom");
    let sent = socket_send(
        &h,
        json!({"to":"alice","text":"x","reply_to":"999"}),
        "phantom",
    )
    .await
    .unwrap();
    assert_eq!(sent["message_id"], "500000000000000090");
    assert_eq!(hint.observations(), (1, 1), "the retained route reached the stale hint and a lock-held absent Peek before normal fresh admission");
    assert_eq!(
        std::fs::read_dir(private.join("op-sender-outbox"))
            .unwrap()
            .count(),
        1,
        "only the normal fresh admission journaled"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/999/replies", Some("phantom")).len(),
        1
    );
    h.stop().await;
}

// An ordinary agent's sends never depend on the OP runtime keys: a broken
// key directory (a dangling symlink, whose sync is a real I/O error) does
// not stop them. A protected actor would still be refused.
#[cfg(unix)]
#[tokio::test]
async fn an_ordinary_send_does_not_depend_on_the_runtime_key_directory() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_ordinary_send_does_not_depend_on_the_runtime_key_directory"
    )) {
        return;
    }
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    std::os::unix::fs::symlink(private.join("gone"), private.join("op-sender-keys")).unwrap();
    for key in [None, Some("ordinary-keys")] {
        let body = json!({"to": "alice", "text": "ordinary"});
        let sent = match key {
            Some(key) => socket_send(&h, body, key).await,
            None => h.call(IN_CODEX, "POST", "/send", body).await,
        }
        .unwrap();
        assert!(sent["message_id"].is_string(), "{sent}");
    }
    h.stop().await;
}

// An unkeyed send by an ordinary agent can be no retry of a journaled
// operation, so a broken journal directory (a dangling symlink) does not
// stop it. A keyed send may be such a retry: it stays fail-closed, in
// doubt.
#[cfg(unix)]
#[tokio::test]
async fn an_unkeyed_ordinary_send_does_not_depend_on_the_journal() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_unkeyed_ordinary_send_does_not_depend_on_the_journal"
    )) {
        return;
    }
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    std::os::unix::fs::symlink(private.join("gone"), private.join("op-sender-outbox")).unwrap();
    let body = json!({"to": "alice", "text": "ordinary"});
    let sent = h
        .call(IN_CODEX, "POST", "/send", body.clone())
        .await
        .unwrap();
    assert!(sent["message_id"].is_string(), "{sent}");
    assert_eq!(
        code(socket_send(&h, body, "keyed-journal").await),
        (504, "send_in_doubt".into())
    );
    h.stop().await;
}

// A send whose request runs out of time while its protected dispatch is
// still running keeps the Gate renewal lock until that blocking work ends:
// no renewal can replace the bearer under it.
#[tokio::test]
async fn a_timed_out_send_keeps_the_renewal_lock_until_its_dispatch_ends() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_timed_out_send_keeps_the_renewal_lock_until_its_dispatch_ends"
    )) {
        return;
    }
    let (h, model, _, _, _, _fake) = gate_over_https().await;
    // The send is held at the fake (arrived, unanswered) until released, so
    // the request's deadline passes while its dispatch is surely running.
    let hold = Arc::new(support::op_sender_tls::SendHold::default());
    model.state.lock().unwrap().send_hold = Some(hold.clone());
    // Declared after the harness and fake: dropped first, even on a panic.
    let _release = hold.release_on_drop();
    crate::relay::outbound::send_trace::set_test_deadline("slowsend", Duration::from_secs(2));
    let doubt = socket_send(&h, json!({"to": "alice", "text": "slow"}), "slowsend")
        .await
        .expect_err("timed out");
    assert_eq!(doubt.code, "send_in_doubt");
    assert!(hold.arrived(Duration::ZERO), "its dispatch is running");
    assert!(
        hold.holding(),
        "the actual fake request remains held, not safety-expired"
    );
    let lock = h.core.gate_locks.get("codex-api");
    assert!(lock.try_lock().is_err(), "held by the running dispatch");
    hold.release();
    let released = async {
        while lock.try_lock().is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), released)
        .await
        .expect("released once it ended");
    h.stop().await;
}

// A journaled DM retry (its first attempt accepted, the answer lost) never
// claims an automatic answer: a newer eligible one from the same peer stays
// as it is while the retry learns the original.
#[tokio::test]
async fn a_journaled_dm_retry_never_claims_a_newer_answer() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_journaled_dm_retry_never_claims_a_newer_answer"
    )) {
        return;
    }
    use support::op_sender_tls as tls;
    let known = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let k = known.clone();
    let accepted: Arc<Mutex<Option<String>>> = Arc::default();
    let acc = accepted.clone();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            "/v1/dm" => {
                *acc.lock().unwrap() = Some("500000000000000077".into());
                None
            }
            "/v1/agent/sender-incarnation/outcome"
                if k.load(std::sync::atomic::Ordering::SeqCst) =>
            {
                match acc.lock().unwrap().clone() {
                    Some(id) => tls::ok(json!({
                        "status": "accepted", "message_id": id, "outcome": {"id": id},
                    })),
                    None => tls::ok(json!({"status": "missing"})),
                }
            }
            "/v1/agent/sender-incarnation/outcome" => tls::fail(503, "unavailable"),
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let body = json!({"to": "alice", "text": "dm"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "jd").await),
        (504, "send_in_doubt".into())
    );
    let initial_posts = requests(&seen, "/v1/dm", Some("jd"));
    assert_eq!(
        initial_posts.len(),
        1,
        "the original POST, before outcome is enabled"
    );
    assert_eq!(
        accepted.lock().unwrap().as_deref(),
        Some("500000000000000077")
    );
    let original = initial_posts[0].clone();
    assert!(original.header("Relay-Sender-Proof").is_some());
    assert!(original.header("Relay-Sender-Incarnation").is_some());
    // A newer automatic answer to alice becomes eligible.
    seed_unclaimed(&h, &agent_id, "4243");
    known.store(true, std::sync::atomic::Ordering::SeqCst);
    let retry_start = seen.lock().unwrap().len();
    let recovered = socket_send(&h, body, "jd").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000077");
    assert_eq!(claim_of(&h, "4243"), None, "the newer answer is untouched");
    // An unchanged same-bound Pending retry may POST the same frozen bytes
    // before its canonical outcome lookup. That is legitimate; changing the
    // body/key/proof/epoch or claiming the newer answer is not.
    let retried: Vec<_> = seen.lock().unwrap()[retry_start..]
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/v1/dm")
        .cloned()
        .collect();
    for post in retried {
        assert_eq!(post.body, original.body);
        for header in [
            "Idempotency-Key",
            "Relay-Sender-Proof",
            "Relay-Sender-Incarnation",
        ] {
            assert_eq!(post.header(header), original.header(header), "{header}");
        }
    }
    assert_eq!(
        accepted.lock().unwrap().as_deref(),
        Some("500000000000000077")
    );
    h.stop().await;
}

// MARK: Actual relaygate + Engine through an external sidecar (manual)

/// The sidecar's manifest (`OP_ACTUAL_GATE_MANIFEST`): a loopback HTTPS
/// origin serving the actual pinned relaygate and Engine apps with FAKE
/// Control and device introspection, its PUBLIC TEST CA, and the header
/// its `/__op_test/*` routes need. Test authority only.
struct BridgeManifest {
    origin: String,
    ca_der: Vec<u8>,
    control_header: (String, String),
    pins: Value,
}

fn hex40(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|v| v.len() == 40 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl BridgeManifest {
    /// Reads and validates the manifest; any problem fails the test (a
    /// missing manifest is never a pass).
    fn load() -> BridgeManifest {
        let path = std::env::var_os("OP_ACTUAL_GATE_MANIFEST")
            .expect("OP_ACTUAL_GATE_MANIFEST must name the sidecar's manifest");
        let path = std::path::PathBuf::from(path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::metadata(&path).expect("the manifest");
            assert_eq!(
                meta.mode() & 0o077,
                0,
                "the manifest must be private (0600)"
            );
            assert_eq!(
                meta.uid(),
                crate::relay::peer::current_uid(),
                "an owned manifest"
            );
        }
        let raw = std::fs::read(&path).expect("the manifest");
        assert!(raw.len() < 64 * 1024);
        let m: Value = serde_json::from_slice(&raw).expect("a JSON manifest");
        assert_eq!(m["test_only"], true, "a test-only manifest");
        let origin = m["origin"].as_str().expect("origin").to_string();
        let url = url::Url::parse(&origin).expect("an origin URL");
        assert_eq!(url.scheme(), "https", "HTTPS only");
        assert!(
            matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
            "loopback only"
        );
        assert!(url.port().is_some() && url.origin().ascii_serialization() == origin);
        let ca_path = std::path::PathBuf::from(m["ca_der"].as_str().expect("ca_der"));
        assert!(ca_path.is_absolute());
        let ca_der = std::fs::read(&ca_path).expect("the test CA");
        assert!(!ca_der.is_empty() && ca_der.len() < 16 * 1024);
        let header = m["control_header"].as_object().expect("control_header");
        assert_eq!(header.len(), 1);
        let (name, value) = header.iter().next().unwrap();
        let value = value.as_str().expect("a header value").to_string();
        assert!(name.starts_with("x-op-test-") && value.contains("PUBLIC-TEST"));
        let pins = m["pins"].clone();
        for pin in ["core", "gate", "publishedGate", "engine"] {
            assert!(hex40(&pins[pin]), "pin {pin}");
        }
        assert_eq!(
            pins["publishedGate"],
            "b784293731b3c546d46c74a0887449db86726af0"
        );
        assert_eq!(pins["engine"], "3c3a3792064c8589e9a892dbf08ee74982dae760");
        // This diagnostic uses the exact merged and qualified Gate source.
        assert_eq!(
            pins["gate"], pins["publishedGate"],
            "the pinned Gate commit"
        );
        BridgeManifest {
            origin,
            ca_der,
            control_header: (name.clone(), value),
            pins,
        }
    }
}

/// The sidecar's test-control routes, over the same origin, trusting only
/// its CA (registered for that origin by the caller).
struct BridgeControl {
    client: reqwest::Client,
    origin: String,
    header: (String, String),
}

impl BridgeControl {
    fn new(m: &BridgeManifest) -> BridgeControl {
        let tls = crate::relay::test_tls::for_origin(&m.origin).expect("trust registered");
        BridgeControl {
            client: reqwest::Client::builder()
                .use_preconfigured_tls((*tls).clone())
                .redirect(reqwest::redirect::Policy::none())
                // A stalled sidecar fails the diagnostic, never hangs it.
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .unwrap(),
            origin: m.origin.clone(),
            header: m.control_header.clone(),
        }
    }

    async fn call(&self, path: &str, body: Option<Value>) -> Value {
        let url = format!("{}/__op_test/{path}", self.origin);
        let request = match body {
            Some(body) => self.client.post(url).json(&body),
            None => self.client.get(url),
        };
        let response = request
            .header(self.header.0.as_str(), self.header.1.as_str())
            .send()
            .await
            .expect("the sidecar");
        let status = response.status().as_u16();
        let value: Value = response.json().await.expect("a JSON answer");
        assert!(
            (200..300).contains(&status),
            "test control {path}: {status}"
        );
        value
    }

    /// The sidecar's sanitized protected-route events (no bearer, body or
    /// raw proof: hashes and public ids only).
    async fn events(&self) -> Vec<Value> {
        let state = self.call("state", None).await;
        assert_eq!(state["test_only"], true);
        state["events"]
            .as_array()
            .expect("sidecar state must contain an explicit events array")
            .clone()
    }
}

/// A public message id, whether the answer gave it as text or a number.
fn id_of(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_u64().map(|n| n.to_string()))
}

fn is_send(event: &Value) -> bool {
    event["method"] == "POST"
        && event["path"].as_str().is_some_and(|p| {
            p == "/v1/dm" || (p.starts_with("/v1/messages/") && p.ends_with("/replies"))
        })
}

/// Events that are part of OP or registration (not delivery polling).
fn op_events(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|e| {
            is_send(e)
                || e["path"].as_str().is_some_and(|p| {
                    p == "/v1/register" || p.starts_with("/v1/agent/sender-incarnation")
                })
        })
        .cloned()
        .collect()
}

/// Independent queue polling and settlement may continue while a cached
/// operation answers. Identity, participant, enrollment and send requests
/// remain observed; only independent queue reads, exact delivery ACKs and
/// agent heartbeats are excluded.
fn foreground_events(events: &[Value]) -> usize {
    events
        .iter()
        .filter(|e| {
            let path = e["path"].as_str().unwrap_or("");
            let queue_read = e["method"] == "GET" && path == "/v1/deliveries";
            let delivery_ack = e["method"] == "POST"
                && path
                    .strip_prefix("/v1/deliveries/")
                    .and_then(|p| p.strip_suffix("/ack"))
                    .is_some_and(|id| !id.is_empty() && !id.contains('/'));
            let heartbeat = e["method"] == "POST" && path == "/v1/agents/heartbeat";
            !queue_read && !delivery_ack && !heartbeat
        })
        .count()
}

/// Compare independent successful HTTP events with the committed operation
/// claims and sender rows. Iterating claims alone cannot detect an omitted
/// claim whose message row was also omitted from the sidecar's projection.
fn validate_committed_sends(state: &Value) -> Result<(), &'static str> {
    use std::collections::{BTreeMap, BTreeSet};
    let events = state["events"].as_array().ok_or("missing events")?;
    let mut observed_keys = BTreeSet::new();
    let mut successful = BTreeMap::new();
    for event in events.iter().filter(|event| is_send(event)) {
        let key = event["request_key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .ok_or("send without request key")?;
        observed_keys.insert(key);
        let status = event["status"].as_u64().ok_or("send without status")?;
        if (200..300).contains(&status) {
            let id = id_of(&event["message_id"])
                .filter(|id| !id.is_empty())
                .ok_or("success without message id")?;
            if successful.get(key).is_some_and(|previous| previous != &id) {
                return Err("one operation returned different message ids");
            }
            successful.insert(key, id);
        }
    }
    let claims = state["committed"]["claims"]
        .as_array()
        .ok_or("missing committed claims")?;
    let mut claim_keys = BTreeSet::new();
    let mut committed = BTreeMap::new();
    for claim in claims {
        let key = claim["request_key"]
            .as_str()
            .filter(|key| !key.is_empty())
            .ok_or("claim without request key")?;
        if !claim_keys.insert(key) {
            return Err("duplicate committed claim key");
        }
        let ids = claim["message_ids"].as_array().ok_or("missing claim ids")?;
        if ids.len() > 1 {
            return Err("multiple messages for one claim");
        }
        if let Some(id) = ids.first() {
            let id = id_of(id)
                .filter(|id| !id.is_empty())
                .ok_or("invalid committed message id")?;
            committed.insert(key, id);
        }
    }
    if claim_keys != observed_keys {
        return Err("committed operation keys do not match observed sends");
    }
    if committed != successful {
        return Err("committed claims do not match successful key and message id map");
    }
    let expected: BTreeSet<_> = successful.values().cloned().collect();
    if expected.len() != successful.len() {
        return Err("one message belongs to multiple operations");
    }
    let rows = state["committed"]["sender_message_ids"]
        .as_array()
        .ok_or("missing committed sender rows")?;
    let mut actual = BTreeSet::new();
    for row in rows {
        let id = id_of(row)
            .filter(|id| !id.is_empty())
            .ok_or("invalid sender message id")?;
        if !actual.insert(id) {
            return Err("duplicate sender row");
        }
    }
    if actual != expected {
        return Err("sender rows do not match successful operation messages");
    }
    Ok(())
}

/// Remove one accepted operation's claim and sender row without changing
/// independent HTTP evidence. IDs may be numeric or string encoded.
fn omit_committed_operation(state: &Value, key: &str) -> Value {
    let events = state["events"].as_array().expect("events");
    let id = sends_for(events, key)
        .into_iter()
        .find(|event| {
            event["status"]
                .as_u64()
                .is_some_and(|s| (200..300).contains(&s))
        })
        .and_then(|event| id_of(&event["message_id"]))
        .expect("accepted operation message id");
    let mut omitted = state.clone();
    omitted["committed"]["claims"]
        .as_array_mut()
        .unwrap()
        .retain(|claim| claim["request_key"] != key);
    omitted["committed"]["sender_message_ids"]
        .as_array_mut()
        .unwrap()
        .retain(|row| id_of(row).as_ref() != Some(&id));
    omitted
}

fn committed_audit_fixture() -> Value {
    json!({
        "events": [
            {"method":"POST","path":"/v1/dm","status":201,"request_key":"dm","message_id":"sent-dm"},
            {"method":"POST","path":"/v1/messages/parent/replies","status":201,"request_key":"reply","message_id":"sent-reply"},
            {"method":"POST","path":"/v1/dm","status":503,"request_key":"pending","message_id":null}
        ],
        "committed": {
            "claims": [
                {"request_key":"dm","message_ids":["sent-dm"]},
                {"request_key":"reply","message_ids":["sent-reply"]},
                {"request_key":"pending","message_ids":[]}
            ],
            "sender_message_ids":["sent-dm","sent-reply"]
        }
    })
}

#[test]
fn committed_send_audit_requires_every_successful_key_and_message_id() {
    let valid = committed_audit_fixture();
    assert_eq!(validate_committed_sends(&valid), Ok(()));
    let mut omitted = valid.clone();
    omitted["committed"]["claims"]
        .as_array_mut()
        .unwrap()
        .remove(1);
    omitted["committed"]["sender_message_ids"]
        .as_array_mut()
        .unwrap()
        .remove(1);
    assert_eq!(omitted["events"], valid["events"], "receipts preserved");
    assert_eq!(
        validate_committed_sends(&omitted),
        Err("committed operation keys do not match observed sends")
    );
    let mut wrong_id = valid;
    wrong_id["committed"]["claims"][1]["message_ids"][0] = json!("other");
    wrong_id["committed"]["sender_message_ids"][1] = json!("other");
    assert_eq!(
        validate_committed_sends(&wrong_id),
        Err("committed claims do not match successful key and message id map")
    );
}

#[test]
fn committed_send_audit_rejects_duplicate_claim_keys_and_sender_rows() {
    let valid = committed_audit_fixture();
    let mut duplicate = valid.clone();
    let claim = duplicate["committed"]["claims"][1].clone();
    duplicate["committed"]["claims"]
        .as_array_mut()
        .unwrap()
        .push(claim);
    assert_eq!(
        validate_committed_sends(&duplicate),
        Err("duplicate committed claim key")
    );
    let mut rows = valid.clone();
    rows["committed"]["sender_message_ids"]
        .as_array_mut()
        .unwrap()
        .push(json!("sent-reply"));
    assert_eq!(validate_committed_sends(&rows), Err("duplicate sender row"));
    let mut extra = valid;
    extra["committed"]["sender_message_ids"]
        .as_array_mut()
        .unwrap()
        .push(json!("unclaimed"));
    assert_eq!(
        validate_committed_sends(&extra),
        Err("sender rows do not match successful operation messages")
    );
}

fn sends_for<'a>(events: &'a [Value], key: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| is_send(e) && e["request_key"] == key)
        .collect()
}

fn accepted(events: &[&Value]) -> usize {
    events
        .iter()
        .filter(|e| {
            e["status"]
                .as_u64()
                .is_some_and(|s| (200..300).contains(&s))
        })
        .map(|e| {
            id_of(&e["message_id"])
                .filter(|id| !id.is_empty())
                .expect("successful sends have message ids")
        })
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

#[test]
fn committed_send_audit_normalizes_ids_and_deduplicates_exact_successful_retries() {
    let mut state = committed_audit_fixture();
    state["events"][0]["message_id"] = json!(42);
    state["committed"]["claims"][0]["message_ids"][0] = json!("42");
    state["committed"]["sender_message_ids"][0] = json!(42);
    let mut retry = state["events"][0].clone();
    retry["message_id"] = json!("42");
    state["events"].as_array_mut().unwrap().push(retry);
    assert_eq!(validate_committed_sends(&state), Ok(()));
    let omitted = omit_committed_operation(&state, "dm");
    assert_eq!(omitted["events"], state["events"]);
    assert_eq!(
        omitted["committed"]["sender_message_ids"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "numeric sender row removed"
    );
    assert_eq!(
        validate_committed_sends(&omitted),
        Err("committed operation keys do not match observed sends")
    );
    assert_eq!(
        accepted(&sends_for(state["events"].as_array().unwrap(), "dm")),
        1
    );
    state["events"][3]["message_id"] = json!(43);
    assert_eq!(
        validate_committed_sends(&state),
        Err("one operation returned different message ids")
    );
}

/// Core (this successor) through the actual session socket against the
/// actual relaygate b784293731b3c546d46c74a0887449db86726af0 and Engine 3c3a3792064c8589e9a892dbf08ee74982dae760 apps behind an external loopback
/// HTTPS sidecar, with FAKE canonical Control and device introspection.
/// Manual only:
///
/// ```sh
/// env -u SSL_CERT_FILE -u SSL_CERT_DIR OP_ACTUAL_GATE_MANIFEST="/path/to/owned/connection.json" cargo test -p agent-relay-node --lib \
///   relay::op_sender::socket_tests::actual_gate_engine_external_bridge \
///   -- --ignored --exact --nocapture --test-threads=1
/// ```
///
/// Never prints a bearer, key, raw proof or message text.
#[tokio::test]
#[ignore = "manual: needs the external actual Gate+Engine sidecar (OP_ACTUAL_GATE_MANIFEST)"]
async fn actual_gate_engine_external_bridge() {
    use super::{http, KeyStore, Operation, SenderStates};
    use crate::relay::store::{Destination, Reply};
    let m = BridgeManifest::load();
    // The sidecar's CA, for its exact origin only, while this test runs.
    let _trust = crate::relay::test_tls::trust(&m.origin, &m.ca_der);
    let control = BridgeControl::new(&m);
    let boot = control.call("bootstrap", None).await;
    assert_eq!(boot["test_only"], true);
    assert_eq!(boot["pins"], m.pins, "the manifest's pins");
    let s = |k: &str| {
        boot[k]
            .as_str()
            .unwrap_or_else(|| panic!("bootstrap {k}"))
            .to_string()
    };
    let (gate_agent, gate_token, device, recovery) = (
        s("gate_agent_id"),
        s("gate_token"),
        s("device_token"),
        s("recovery"),
    );
    let (workspace, engine_actor, approved_ref) = (
        s("workspace_id"),
        s("engine_actor_id"),
        s("approved_enrollment_ref"),
    );
    let (sender, recipient) = (s("sender_name"), s("recipient_name"));
    assert!(
        engine_actor.bytes().all(|b| b.is_ascii_digit()),
        "a numeric Engine actor"
    );
    assert_ne!(
        gate_agent, engine_actor,
        "the Gate id is not the Engine actor"
    );
    assert!(gate_token.starts_with("rg_") && device.starts_with("sh_at_"));

    // A test-owned Core registration for the manifest's actor: its Gate id,
    // the sidecar origin, its Gate token and recovery, and the sidecar's
    // test device credential for Gate renewal.
    let h = Harness::start_gate().await;
    *h.gate_cloud.as_ref().unwrap().device_token.lock().unwrap() =
        Some(crate::relay::workspace::Secret::new(device.clone()));
    h.register(IN_CODEX, json!({"name": sender})).await;
    {
        let (sender, origin, gate_agent, token, recovery) = (
            sender.clone(),
            m.origin.clone(),
            gate_agent.clone(),
            gate_token.clone(),
            recovery.clone(),
        );
        h.core
            .store
            .update(move |st| {
                for r in st.registrations.iter_mut().filter(|r| r.name == sender) {
                    r.agent_id = gate_agent.clone();
                    r.base_url = origin.clone();
                    let gate = r.gate.as_mut().expect("a gate registration");
                    gate.recovery = Some(crate::relay::workspace::Secret::new(recovery.clone()));
                    gate.expires_at = "2099-01-01T00:00:00Z".into();
                    gate.renew_at = "2099-01-01T00:00:00Z".into();
                }
                st.tokens.insert(
                    sender.clone(),
                    crate::relay::workspace::Secret::new(token.clone()),
                );
            })
            .unwrap();
    }
    let agent = gate_agent.clone();
    let private = h.core.store.path().parent().unwrap().to_path_buf();

    // Opt in; create the runtime key in Core's own test state and have the
    // FAKE Control approve only its PUBLIC half; enroll with the Gate token.
    SenderStates::new(&private)
        .set_approved_ref(&agent, Some(&approved_ref))
        .unwrap();
    let public_key = KeyStore::new(&private).create(&agent).unwrap().public_key();
    control
        .call("approve", Some(json!({"runtime_public_key": public_key})))
        .await;
    let (dir, a, origin, token) = (
        private.clone(),
        agent.clone(),
        m.origin.clone(),
        gate_token.clone(),
    );
    tokio::task::spawn_blocking(move || {
        let client = http::Client::new(&origin, &token).unwrap();
        super::run(
            &SenderStates::new(&dir),
            &KeyStore::new(&dir),
            &a,
            Operation::Enroll,
            &client,
        )
    })
    .await
    .unwrap()
    .expect("enrollment through the actual Gate");
    let enrolled = sender_state(&private, &agent)
        .incarnation
        .expect("an incarnation");
    assert_eq!(enrolled.workspace_id, workspace);
    assert_eq!(
        enrolled.agent_id, engine_actor,
        "the signed intent names the Engine actor"
    );
    assert_eq!(enrolled.runtime_public_key, public_key);
    let epoch = enrolled.id.clone();

    // 1. A protected DM: its Engine id, a qualified send with the epoch.
    let dm = json!({"to": recipient, "text": "PUBLIC TEST protected DM"});
    let sent = socket_send(&h, dm.clone(), "bridge-dm")
        .await
        .expect("a protected DM");
    let dm_id = sent["message_id"].as_str().unwrap().to_string();
    let events = control.events().await;
    let dms = sends_for(&events, "bridge-dm");
    assert_eq!(dms.len(), 1);
    assert_eq!(dms[0]["qualified"], true);
    assert_eq!(dms[0]["incarnation"], epoch.as_str());
    assert_eq!(id_of(&dms[0]["message_id"]), Some(dm_id.clone()));
    // Replay: the journal's answer, no request.
    let before = foreground_events(&control.events().await);
    let again = socket_send(&h, dm, "bridge-dm").await.unwrap();
    assert_eq!(again["message_id"], dm_id.as_str());
    assert_eq!(
        foreground_events(&control.events().await),
        before,
        "cached replay makes no identity or operation request"
    );

    // 2. An exact-parent reply beneath an actual Gate DM to this actor, with
    //    an eligible unclaimed automatic answer; its replay claims nothing.
    let answer = control.call("parent", Some(json!({}))).await;
    let parent = id_of(&answer["data"]["id"]).expect("an actual parent id");
    // The actual parent's own conversation and sender, as its answer gives
    // them: relay#2331 binding confirms that conversation is private to the
    // two agents before a protected reply.
    let data = &answer["data"];
    let conversation = data["conversation_id"]
        .as_str()
        .or_else(|| data["message"]["conversation_id"].as_str())
        .map(str::to_string);
    let peer_id = id_of(&data["agent_id"])
        .or_else(|| id_of(&data["from_agent_id"]))
        .or_else(|| id_of(&data["message"]["agent_id"]))
        .or_else(|| id_of(&data["message"]["from_agent_id"]));
    eprintln!(
        "bridge parent: conversation id {}, sender id {}",
        if conversation.is_some() {
            "present"
        } else {
            "absent"
        },
        if peer_id.is_some() {
            "present"
        } else {
            "absent"
        },
    );
    let seed = |claimed: Option<bool>| {
        let (agent, parent, recipient) = (agent.clone(), parent.clone(), recipient.clone());
        let (conversation, peer_id) = (conversation.clone(), peer_id.clone());
        h.core
            .store
            .update(move |st| {
                // Test-owned seed of the delivered parent's route: a DM from
                // the recipient in its own conversation.
                let routes = st.reply_routes.get_or_insert_with(Vec::new);
                routes.retain(|r| !(r.agent_id == agent && r.message_id == parent));
                routes.push(crate::relay::store::ReplyRoute {
                    agent_id: agent.clone(),
                    message_id: parent.clone(),
                    peer_name: Some(recipient.clone()),
                    peer_id,
                    kind: Some("dm".into()),
                    channel_id: conversation
                        .as_deref()
                        .map(|c| format!("dmch_{}", c.strip_prefix("dm_").unwrap_or(c))),
                    ..Default::default()
                });
                if let Some(claims) = st.reply_claims.as_mut() {
                    claims.retain(|c| !(c.agent_id == agent && c.message_id == parent));
                }
                let replies = st.replies.get_or_insert_with(Vec::new);
                replies.retain(|x| x.message_id != parent);
                replies.push(Reply {
                    agent_id: agent.clone(),
                    message_id: parent.clone(),
                    destination: Destination::thread(&parent),
                    claimed,
                    sender_name: Some(recipient.clone()),
                    sender_address: None,
                    channel_id: None,
                    routing_version: Some(1),
                });
            })
            .unwrap();
    };
    let claim = || {
        h.core.store.read(|st| {
            st.replies
                .iter()
                .flatten()
                .find(|r| r.message_id == parent)
                .map(|r| r.claimed)
                .expect("the automatic answer exists")
        })
    };
    seed(None);
    let reply = json!({"to": recipient, "text": "PUBLIC TEST reply", "reply_to": parent});
    {
        let replied = socket_send(&h, reply.clone(), "bridge-reply")
            .await
            .expect("an accepted protected exact-parent reply through actual Gate and Engine");
        let events = control.events().await;
        let replies = sends_for(&events, "bridge-reply");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["path"], format!("/v1/messages/{parent}/replies"));
        assert_eq!(replies[0]["qualified"], true);
        // Receipt identity: one present id from the accepted event, the
        // receipt and its replay.
        assert_eq!(
            claim(),
            Some(true),
            "the fresh reply claimed its automatic answer"
        );
        let event_id = id_of(&replies[0]["message_id"]).expect("the accepted event's id");
        let receipt_id = id_of(&replied["message_id"]).expect("the receipt's id");
        assert_eq!(receipt_id, event_id);
        seed(None);
        let before = foreground_events(&events);
        let cached = socket_send(&h, reply, "bridge-reply").await.unwrap();
        assert_eq!(
            id_of(&cached["message_id"]).expect("the replay's id"),
            event_id
        );
        assert_eq!(
            foreground_events(&control.events().await),
            before,
            "cached replay makes no identity or operation request"
        );
        assert_eq!(claim(), None, "a completed replay claims nothing");
        // The replay probe deliberately made this answered parent appear
        // unclaimed. Restore its consumed state before testing unrelated
        // plain DMs, which otherwise select that artificial answer target.
        seed(Some(true));
        assert_eq!(claim(), Some(true));
    }
    // Nothing unsigned went to the ordinary fake.
    assert!(
        h.fake
            .calls("POST", &format!("/v1/messages/{parent}/replies"))
            .is_empty(),
        "never an unsigned reply"
    );

    // 3. The Gate token revoked: one actual Gate registration renewal with
    //    the device credential, a same-key runtime renewal binding the new
    //    token (same epoch and key), and the identical frozen request.
    control.call("revoke_bearer", Some(json!({}))).await;
    let registers = |events: &[Value]| {
        events
            .iter()
            .filter(|e| e["path"] == "/v1/register")
            .count()
    };
    let before = control.events().await;
    let renewed = socket_send(
        &h,
        json!({"to": recipient, "text": "PUBLIC TEST after revoke"}),
        "bridge-renew",
    )
    .await
    .expect("sent after renewal");
    assert!(renewed["message_id"].is_string());
    let after = control.events().await;
    assert_eq!(
        registers(&after),
        registers(&before) + 1,
        "one registration renewal"
    );
    let attempts = sends_for(&after, "bridge-renew");
    assert!(
        attempts.len() >= 2 && attempts[0]["status"] == 401,
        "refused, then resent"
    );
    assert_eq!(accepted(&attempts), 1);
    let accepted_id = attempts
        .iter()
        .find(|e| {
            e["status"]
                .as_u64()
                .is_some_and(|s| (200..300).contains(&s))
        })
        .and_then(|e| id_of(&e["message_id"]))
        .expect("the accepted renewed message id");
    assert_eq!(id_of(&renewed["message_id"]), Some(accepted_id));
    for e in &attempts {
        for field in ["body_sha256", "proof_sha256"] {
            assert!(
                e[field].as_str().is_some_and(|h| !h.is_empty()),
                "{field} present"
            );
            assert_eq!(e[field], attempts[0][field]);
        }
        assert_eq!(e["incarnation"], epoch.as_str());
        assert_eq!(e["qualified"], true);
    }
    let state = sender_state(&private, &agent);
    assert_eq!(
        state.incarnation.as_ref().unwrap().id,
        epoch,
        "the same epoch"
    );
    assert_eq!(
        state.incarnation.as_ref().unwrap().runtime_public_key,
        public_key,
        "the same key"
    );
    let new_token = h
        .core
        .store
        .read(|st| st.tokens.get(&sender).cloned())
        .unwrap();
    // Compared without printing either bearer on failure.
    assert!(
        new_token.expose() != gate_token,
        "expected a renewed Gate token"
    );
    assert_eq!(
        state.bound_bearer_sha256,
        Some(super::sha256_hex(new_token.expose().as_bytes()))
    );

    // 4. Accepted, its answer lost: the same key's original receipt.
    control.call("drop_next_success", Some(json!({}))).await;
    let lost = socket_send(
        &h,
        json!({"to": recipient, "text": "PUBLIC TEST lost answer"}),
        "bridge-lost",
    )
    .await
    .expect("the original receipt");
    let lost_path = private.join("op-sender-outbox").join(format!(
        "{}-{}.json",
        agent,
        &super::sha256_hex(b"bridge-lost")[..32]
    ));
    let lost_states = SenderStates::new(&private);
    let lost_until = std::time::Instant::now() + Duration::from_secs(5);
    let lost_owner = loop {
        match lost_states.lock(&agent) {
            Ok(owner) => break owner,
            Err(super::EnrollError::Busy) if std::time::Instant::now() < lost_until => {
                tokio::time::sleep(Duration::from_millis(1)).await
            }
            _ => panic!("lost original journal actor did not settle"),
        }
    };
    lost_states.settle().unwrap();
    super::settle_dir(&private.join("op-sender-outbox"), super::sync_dir).unwrap();
    let lost_entry: Value = serde_json::from_slice(&std::fs::read(lost_path).unwrap()).unwrap();
    let lost_intent: super::Intent = serde_json::from_value(lost_entry["intent"].clone()).unwrap();
    assert_eq!(lost_intent.request_key, "bridge-lost");
    let lost_lookup_hash = super::sha256_hex(
        &serde_json::to_vec(&json!({
            "request_key":"bridge-lost", "incarnation_id":lost_entry["incarnation_id"],
            "original_proof_sha256":lost_intent.digest(),
        }))
        .unwrap(),
    );
    drop(lost_owner);
    let events = control.events().await;
    let attempts = sends_for(&events, "bridge-lost");
    assert_eq!(accepted(&attempts), 1, "one accepted message");
    // Evidence the success answer was dropped (an ordinary send would also
    // give one acceptance): after it, Core recovered the same key by a
    // further attempt or an outcome lookup.
    let accepted_at = events
        .iter()
        .position(|e| {
            is_send(e)
                && e["request_key"] == "bridge-lost"
                && e["status"]
                    .as_u64()
                    .is_some_and(|s| (200..300).contains(&s))
        })
        .expect("the accepted attempt");
    assert!(
        events[accepted_at + 1..].iter().any(|e| {
            (is_send(e) && e["request_key"] == "bridge-lost")
                || (e["method"] == "POST"
                    && e["path"] == "/v1/agent/sender-incarnation/outcome"
                    && e["body_sha256"] == lost_lookup_hash)
        }),
        "the dropped answer was recovered, not answered directly"
    );
    let original = attempts
        .iter()
        .find(|e| {
            e["status"]
                .as_u64()
                .is_some_and(|s| (200..300).contains(&s))
        })
        .and_then(|e| id_of(&e["message_id"]));
    let original = original.expect("the accepted event's message id");
    let returned = id_of(&lost["message_id"]).expect("the receipt's message id");
    assert_eq!(returned, original, "the original message's id");

    // 5. FAKE Control refuses the authority: nothing accepted, in doubt.
    //    A retry at another origin makes no request; restored and approved
    //    again, the same key sends the same frozen request once.
    control
        .call("authority", Some(json!({"active": false})))
        .await;
    let held = json!({"to": recipient, "text": "PUBLIC TEST held"});
    let doubt = socket_send(&h, held.clone(), "bridge-auth")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    let authority_off_events = control.events().await;
    let refused_attempts = sends_for(&authority_off_events, "bridge-auth");
    assert_eq!(accepted(&refused_attempts), 0);
    let refused = refused_attempts
        .iter()
        .copied()
        .find(|e| {
            e["status"]
                .as_u64()
                .is_some_and(|status| (300..=599).contains(&status))
        })
        .expect("authority OFF produced an actual numeric HTTP refusal POST")
        .clone();
    assert!(
        id_of(&refused["message_id"]).is_none_or(|id| id.is_empty()),
        "no accepted message on refusal"
    );
    for field in ["body_sha256", "proof_sha256"] {
        assert!(
            refused[field].as_str().is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            }),
            "the refused POST has a validated {field}"
        );
    }
    // A test-owned replacement origin (trusted for itself only) that
    // records every request it is sent and answers none.
    let replacement = support::op_sender_tls::start(Box::new(|_| None));
    let moved = replacement.url.clone();
    let set_origin = |origin: String| {
        let sender = sender.clone();
        h.core
            .store
            .update(move |st| {
                for r in st.registrations.iter_mut().filter(|r| r.name == sender) {
                    r.base_url = origin.clone();
                }
            })
            .unwrap();
    };
    set_origin(moved);
    // Drain only this test Core's independent push-token minting before
    // measuring every foreground request at the two origins.
    h.core.sync_push(Vec::new()).await;
    let before = foreground_events(&control.events().await);
    let elsewhere = socket_send(&h, held.clone(), "bridge-auth")
        .await
        .expect_err("refused");
    assert_eq!(
        (elsewhere.status, elsewhere.code.as_str()),
        (504, "send_in_doubt")
    );
    assert_eq!(
        foreground_events(&control.events().await),
        before,
        "no request at the original origin"
    );
    assert_eq!(
        replacement
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                let path = r.path.split('?').next().unwrap_or("");
                !(r.method == "GET" && path == "/v1/deliveries"
                    || r.method == "POST" && path == "/v1/agents/heartbeat"
                    || r.method == "POST"
                        && path
                            .strip_prefix("/v1/deliveries/")
                            .and_then(|p| p.strip_suffix("/ack"))
                            .is_some_and(|id| !id.is_empty() && !id.contains('/')))
            })
            .count(),
        0,
        "no identity, enrollment, lookup or operation request at the replacement origin"
    );
    set_origin(m.origin.clone());
    control
        .call("authority", Some(json!({"active": true})))
        .await;
    let restored_receipt = socket_send(&h, held, "bridge-auth")
        .await
        .expect("sent once approved");
    let restored_events = control.events().await;
    assert!(
        restored_events.len() >= authority_off_events.len(),
        "event log did not shrink"
    );
    assert_eq!(
        &restored_events[..authority_off_events.len()],
        authority_off_events.as_slice(),
        "authority OFF event snapshot is an immutable prefix"
    );
    let attempts = sends_for(&restored_events, "bridge-auth");
    assert_eq!(accepted(&attempts), 1);
    let success = restored_events[authority_off_events.len()..]
        .iter()
        .find(|e| {
            is_send(e)
                && e["request_key"] == "bridge-auth"
                && e["status"]
                    .as_u64()
                    .is_some_and(|status| (200..300).contains(&status))
        })
        .expect("a distinct successful POST occurred after authority restoration");
    let accepted_id = id_of(&success["message_id"])
        .filter(|id| !id.is_empty())
        .expect("the accepted event has a message id");
    let returned_id = id_of(&restored_receipt["message_id"])
        .filter(|id| !id.is_empty())
        .expect("the restored socket receipt has a message id");
    assert_eq!(
        returned_id, accepted_id,
        "the socket caller received the accepted original"
    );
    for field in ["body_sha256", "proof_sha256"] {
        assert_eq!(
            success[field], refused[field],
            "success reused the refused {field}"
        );
        for attempt in &attempts {
            assert_eq!(
                attempt[field], refused[field],
                "every attempt reused the refused {field}"
            );
        }
    }

    // One more operation left pending (Control refusing) for step 7.
    control
        .call("authority", Some(json!({"active": false})))
        .await;
    let pending = json!({"to": recipient, "text": "PUBLIC TEST pending"});
    assert_eq!(
        code(socket_send(&h, pending.clone(), "bridge-pend").await),
        (504, "send_in_doubt".into())
    );
    let pending_events = control.events().await;
    assert!(
        sends_for(&pending_events, "bridge-pend")
            .iter()
            .any(|e| e["method"] == "POST"),
        "bridge-pend actually crossed dispatch before retirement"
    );
    let pending_path = private.join("op-sender-outbox").join(format!(
        "{}-{}.json",
        agent,
        &super::sha256_hex(b"bridge-pend")[..32]
    ));
    let pending_entry: Value = {
        let pending_states = SenderStates::new(&private);
        let _actor = pending_states
            .lock(&agent)
            .expect("bridge-pend dispatch has relinquished its actor guard");
        pending_states.settle().unwrap();
        super::settle_dir(&private.join("op-sender-outbox"), super::sync_dir).unwrap();
        serde_json::from_slice(&std::fs::read(&pending_path).expect("bridge-pend journal exists"))
            .unwrap()
    };
    assert_eq!(pending_entry["status"], "pending");
    assert_eq!(pending_entry["may_have_sent"], true);
    let pending_intent: super::Intent =
        serde_json::from_value(pending_entry["intent"].clone()).unwrap();
    assert_eq!(pending_intent.request_key, "bridge-pend");
    let pending_lookup_hash = super::sha256_hex(
        &serde_json::to_vec(&json!({
            "request_key":"bridge-pend", "incarnation_id":pending_entry["incarnation_id"],
            "original_proof_sha256":pending_intent.digest(),
        }))
        .unwrap(),
    );
    control
        .call("authority", Some(json!({"active": true})))
        .await;

    // 6. A signed retirement through the actual Gate; afterwards a new
    //    protected send is refused locally, with no request and no
    //    unsigned fallback.
    let (dir, a, origin, token) = (
        private.clone(),
        agent.clone(),
        m.origin.clone(),
        new_token.expose().to_string(),
    );
    tokio::task::spawn_blocking(move || {
        let client = http::Client::new(&origin, &token).unwrap();
        super::run(
            &SenderStates::new(&dir),
            &KeyStore::new(&dir),
            &a,
            Operation::Retire,
            &client,
        )
    })
    .await
    .unwrap()
    .expect("a signed retirement");
    assert!(sender_state(&private, &agent).incarnation.is_none());
    let before = foreground_events(&control.events().await);
    assert_eq!(
        code(
            socket_send(
                &h,
                json!({"to": recipient, "text": "PUBLIC TEST retired"}),
                "bridge-retired"
            )
            .await
        ),
        (409, "sender_proof_unconfigured".into())
    );
    assert_eq!(
        foreground_events(&control.events().await),
        before,
        "no foreground request, including current-agent/privacy reads"
    );

    // 7. The device credential refused while the bearer is revoked: the
    //    pending operation's outcome lookup is refused, the registration
    //    renewal fails, and it stays in doubt; nothing is sent.
    control.call("device", Some(json!({"active": false}))).await;
    control.call("revoke_bearer", Some(json!({}))).await;
    // Past Core's spacing between Gate renewals (scenario 3 renewed moments
    // ago), so the registration renewal is actually attempted and refused.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let before = control.events().await;
    assert_eq!(
        code(socket_send(&h, pending, "bridge-pend").await),
        (504, "send_in_doubt".into())
    );
    let after = control.events().await;
    assert_eq!(
        sends_for(&after, "bridge-pend").len(),
        sends_for(&before, "bridge-pend").len(),
        "nothing resent"
    );
    let recovery_events = &after[before.len()..];
    let outcome_at = recovery_events
        .iter()
        .position(|e| {
            e["method"] == "POST"
                && e["path"] == "/v1/agent/sender-incarnation/outcome"
                && e["body_sha256"] == pending_lookup_hash
        })
        .expect("exact bridge-pend original lookup");
    let register_at = recovery_events
        .iter()
        .position(|e| e["method"] == "POST" && e["path"] == "/v1/register")
        .expect("actual registration request");
    assert!(
        outcome_at < register_at,
        "the exact original is queried before registration is attempted"
    );
    let attempted: Vec<&Value> = after[before.len()..]
        .iter()
        .filter(|e| e["path"] == "/v1/register")
        .collect();
    assert!(
        !attempted.is_empty(),
        "a registration renewal was attempted"
    );
    assert!(
        attempted.iter().all(|e| e["status"].as_u64() == Some(401)),
        "and refused by the device check: relaygate's 401 for a device credential \
         it does not accept, not an outage or other failure"
    );

    // Throughout: every protected send was qualified, and no operation was
    // accepted twice. Nothing reached the ordinary (HTTP fake) Relaycast.
    let final_state = control.call("state", None).await;
    assert_eq!(final_state["test_only"], true);
    let all = final_state["events"].as_array().cloned().expect("events");
    assert!(
        all.iter()
            .filter(|e| is_send(e))
            .all(|e| e["qualified"] == true),
        "never unsigned"
    );
    let mut keys: Vec<String> = all
        .iter()
        .filter(|e| is_send(e))
        .filter_map(|e| e["request_key"].as_str().map(str::to_string))
        .collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        assert!(
            accepted(&sends_for(&all, &key)) <= 1,
            "one acceptance per operation"
        );
    }
    // Exact equality in both directions: a successful reply cannot disappear
    // from the claim and sender-row projections together and still pass.
    validate_committed_sends(&final_state).expect("exact successful/committed operation map");
    let omitted_reply = omit_committed_operation(&final_state, "bridge-reply");
    assert!(
        omitted_reply["events"] == final_state["events"],
        "receipts preserved"
    );
    assert_eq!(
        validate_committed_sends(&omitted_reply),
        Err("committed operation keys do not match observed sends"),
        "omitting both the actual reply claim and row must fail the audit"
    );
    assert!(
        h.fake.calls("POST", "/v1/dm").is_empty(),
        "never through the ordinary path"
    );
    h.stop().await;
}

// MARK: Independent review 6141738562 (CORE2DD at 2dde6cfb)

fn shared_listing(me: &str) -> Value {
    json!([{
        "id": format!("dm_{PRIVATE_PAIR}"), "type": "1:1", "unread_count": 0,
        "participants": [
            {"agent_id": me, "agent_name": "codex-api"},
            {"agent_id": ALICE_ID, "agent_name": "alice"},
            {"agent_id": "agent-carol", "agent_name": "carol"},
        ],
    }])
}

// Recovery of an accepted original precedes any second claim or POST.
#[tokio::test]
async fn an_original_receipt_after_gate_renewal_precedes_a_second_claim() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_original_receipt_after_gate_renewal_precedes_a_second_claim"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    seed_unclaimed(&h, &agent, "4101");
    let store = h.core.store.path();
    let before = claim_save_failures::protected_hits(&store);
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("cdd1".into());
        g.expire_on_accept = true;
        let path = store.clone();
        g.on_register = Some(Box::new(move || claim_save_failures::arm(&path, true)));
    }
    let body = json!({"to": "alice", "text": "cdd1"});
    let recovered = socket_send(&h, body, "cdd1").await.unwrap();
    let original = model
        .state
        .lock()
        .unwrap()
        .accepted
        .get("cdd1")
        .cloned()
        .unwrap();
    assert_eq!(recovered["message_id"], original.as_str());
    assert_eq!(model.state.lock().unwrap().registers, 1);
    assert_eq!(
        claim_save_failures::protected_hits(&store),
        before,
        "no second claim before original outcome recovery"
    );
    assert_eq!(requests(&seen, "/v1/dm", Some("cdd1")).len(), 1);
    claim_save_failures::arm(&store, false);
    model.state.lock().unwrap().on_register = None;
    h.stop().await;
}

#[tokio::test]
async fn a_proven_missing_original_hits_the_second_claim_fault_without_resending() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_proven_missing_original_hits_the_second_claim_fault_without_resending"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    seed_unclaimed(&h, &agent, "4101");
    let store = h.core.store.path();
    let before = claim_save_failures::protected_hits(&store);
    {
        let mut g = model.state.lock().unwrap();
        g.refuse_send_once.insert("cdd1-missing".into());
        let path = store.clone();
        g.on_register = Some(Box::new(move || claim_save_failures::arm(&path, true)));
    }
    let body = json!({"to": "alice", "text": "cdd1 missing"});
    let doubt = socket_send(&h, body.clone(), "cdd1-missing")
        .await
        .expect_err("claim save failed after initial HTTP");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(!doubt.message.contains("nothing was sent"));
    assert!(
        claim_save_failures::protected_hits(&store) > before,
        "the actual second-claim fault fired"
    );
    assert!(
        !model
            .state
            .lock()
            .unwrap()
            .accepted
            .contains_key("cdd1-missing"),
        "the original really was not accepted"
    );
    assert_eq!(requests(&seen, "/v1/dm", Some("cdd1-missing")).len(), 1);
    claim_save_failures::arm(&store, false);
    model.state.lock().unwrap().on_register = None;
    let accepted = socket_send(&h, body, "cdd1-missing").await.unwrap();
    assert_eq!(
        accepted["message_id"],
        model.state.lock().unwrap().accepted["cdd1-missing"]
    );
    assert_eq!(requests(&seen, "/v1/dm", Some("cdd1-missing")).len(), 2);
    h.stop().await;
}

// CORE2DD-2: a reply refused (401) on its first send; the conversation
// gains a third participant during the Gate renewal. It is never resent:
// with the renewed credential the parent is no longer private, so only its
// original outcome is asked (none: in doubt with the same key).
#[tokio::test]
async fn a_reply_resent_after_a_gate_renewal_rechecks_its_destination() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_reply_resent_after_a_gate_renewal_rechecks_its_destination"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let engine_actor = crate::relay::op_sender::SenderStates::new(&private)
        .load(&agent)
        .unwrap()
        .incarnation
        .unwrap()
        .agent_id;
    assert_ne!(
        engine_actor, agent,
        "Gate-local and authenticated Engine domains stay distinct"
    );
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "892"))
        .unwrap();
    seed_unclaimed(&h, &agent, "892");
    swap_in_unbound_token(&h, &model, "rg_codex-api_cdd2");
    {
        let mut g = model.state.lock().unwrap();
        g.expire_after_binding = true;
        g.conversations_after_register = Some(shared_listing(&engine_actor));
    }
    let body = json!({"to": "alice", "text": "cdd2", "reply_to": "892"});
    let doubt = socket_send(&h, body, "cdd2").await.expect_err("not resent");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(model.state.lock().unwrap().registers, 1, "one renewal");
    assert_eq!(
        requests(&seen, "/v1/messages/892/replies", Some("cdd2")).len(),
        1,
        "the refused send only: no resend"
    );
    assert!(model.state.lock().unwrap().accepted.get("cdd2").is_none());
    let renewed = gate_token_of(&h);
    let snapshot = seen.lock().unwrap().clone();
    let registered = snapshot
        .iter()
        .rposition(|r| r.method == "POST" && r.path == "/v1/register")
        .expect("actual Gate renewal request");
    assert!(
        snapshot[registered + 1..].iter().any(|r| {
            r.method == "GET"
                && r.path == "/v1/dm/conversations"
                && r.header("Authorization") == Some(format!("Bearer {renewed}").as_str())
        }),
        "the renewed credential actually rechecks the now-three-participant destination"
    );
    h.stop().await;
}

// CORE2DD-3: the pre-lock hint missed a same-key operation that was
// journaled and accepted (as when another request with that key raced this
// one). A destination refusal is then checked under the lock: the original
// result is returned, never a definitive refusal or a second send. A fresh
// key is still refused.
#[tokio::test]
async fn a_keyed_destination_refusal_rechecks_the_journal_under_the_lock() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_keyed_destination_refusal_rechecks_the_journal_under_the_lock"
    )) {
        return;
    }
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use support::op_sender_tls as tls;
    let shared = Arc::new(AtomicBool::new(false));
    let sh = shared.clone();
    let me_id: Arc<Mutex<String>> = Arc::default();
    let mi = me_id.clone();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            "/v1/messages/893/replies" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000068", "message": {"id": "500000000000000068"}}})
                    .to_string(),
            )),
            "/v1/dm/conversations" if sh.load(SeqCst) => {
                tls::ok(shared_listing(&mi.lock().unwrap()))
            }
            _ => tls::enrollment(r),
        }),
    )
    .await;
    *me_id.lock().unwrap() = agent_id.clone();
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent, "893"))
        .unwrap();
    seed_unclaimed(&h, &agent_id, "893");
    let body = json!({"to": "alice", "text": "raced", "reply_to": "893"});
    let first = socket_send(&h, body.clone(), "raced").await.unwrap();
    assert_eq!(first["message_id"], "500000000000000068");
    shared.store(true, SeqCst);
    let checks_before = requests(&seen, "/v1/dm/conversations", None).len();
    let absent = crate::relay::outbound::ForcedAbsentHint::new("raced");
    let again = socket_send(&h, body.clone(), "raced").await.unwrap();
    assert_eq!(again["message_id"], "500000000000000068");
    assert_eq!(
        absent.observations(),
        (1, 1),
        "the false-negative hint and the lock-held recovery both ran"
    );
    assert_eq!(
        requests(&seen, "/v1/dm/conversations", None).len(),
        checks_before + 1,
        "the shared destination was actually read and refused before locked recovery"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/893/replies", None).len(),
        1,
        "no second send"
    );
    assert_eq!(
        code(socket_send(&h, body, "fresh-893").await),
        (409, "reply_target_not_direct".into())
    );
    h.stop().await;
}

// CORE2DD-4: a reply whose first attempt had no eligible automatic answer
// (none queued, no automatic policy) fixes "none". An answer for that
// parent queued before the retry is not the operation's: the retry sends
// and leaves it unclaimed.
#[tokio::test]
async fn a_reply_with_no_eligible_answer_at_first_claims_none_on_retry() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_reply_with_no_eligible_answer_at_first_claims_none_on_retry"
    )) {
        return;
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use support::op_sender_tls as tls;
    let (sends, outcome) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (sn, oc) = (sends.clone(), outcome.clone());
    let (h, agent_id, _, _, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            // The first send's answer is lost; a resend is answered.
            "/v1/messages/894/replies" => (sn.fetch_add(1, SeqCst) > 0).then(|| {
                (
                    201,
                    json!({"ok": true, "data": {"id": "500000000000000069", "message": {"id": "500000000000000069"}}})
                        .to_string(),
                )
            }),
            "/v1/agent/sender-incarnation/outcome" if !oc.load(SeqCst) => {
                tls::fail(503, "sender_incarnation_unavailable")
            }
            "/v1/agent/sender-incarnation/outcome" => tls::ok(json!({"status": "missing"})),
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent, "894"))
        .unwrap();
    let body = json!({"to": "alice", "text": "late", "reply_to": "894"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "late").await),
        (504, "send_in_doubt".into())
    );
    seed_unclaimed(&h, &agent_id, "894");
    outcome.store(true, SeqCst);
    let sent = socket_send(&h, body, "late").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000069");
    assert_eq!(claim_of(&h, "894"), None, "the later answer is not claimed");
    h.stop().await;
}

// CORE2DD-8: a Gate agent's channel-thread reply waits for a running
// renewal (the renewal lock) and sends with the token read under it, never
// one read before the renewal.
#[tokio::test]
async fn a_gate_channel_thread_reply_uses_the_token_current_under_the_renewal_lock() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_gate_channel_thread_reply_uses_the_token_current_under_the_renewal_lock"
    )) {
        return;
    }
    let h = Harness::start_gate().await;
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let agent_id = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    // A thread parent that exists at the fake.
    let parent = h
        .call(
            IN_CODEX,
            "POST",
            "/send",
            json!({"to": "alice", "text": "parent"}),
        )
        .await
        .unwrap()["message_id"]
        .as_str()
        .unwrap()
        .to_string();
    let route = crate::relay::outbound::channels::thread_route("swarm", &parent);
    h.core
        .store
        .update(move |s| {
            s.reply_routes
                .get_or_insert_with(Vec::new)
                .push(crate::relay::store::ReplyRoute {
                    agent_id,
                    message_id: route,
                    ..Default::default()
                });
        })
        .unwrap();
    let stale = gate_token_of(&h);
    let lock = h.core.gate_locks.get("codex-api").lock_owned().await;
    let hr = &h;
    let store = h.core.store.path();
    let renew = async move {
        // Renewed only once the reply has read its first credential and is
        // waiting for the renewal lock (bounded).
        let waiting = async {
            while !crate::relay::outbound::channels::RENEWAL_WAITS
                .lock()
                .unwrap()
                .contains(&store)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the reply reached the renewal lock");
        let renewal = hr
            .core
            .renew_gate_locked(
                "codex-api",
                Some(&crate::relay::workspace::Secret::new(stale)),
            )
            .await;
        drop(lock);
        renewal
    };
    let reply = h.call(
        IN_CODEX,
        "POST",
        "/send",
        json!({"channel": "swarm", "thread_id": parent, "text": "after renewal"}),
    );
    let (sent, renewal) = tokio::join!(reply, renew);
    assert_eq!(renewal, crate::relay::agents::Renewal::Renewed);
    assert!(sent.is_ok(), "{sent:?}");
    let renewed = gate_token_of(&h);
    let calls = h
        .fake
        .calls("POST", &format!("/v1/messages/{parent}/replies"));
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .authorization
            .as_deref()
            .is_some_and(|a| a.ends_with(&renewed)),
        "sent with the renewed token"
    );
    h.stop().await;
}

// cubic 4762068605: an operation that fixed no eligible answer touches no
// claim state, so a claim store that cannot be saved never stops it.
#[tokio::test]
async fn a_send_with_no_answer_to_claim_needs_no_claim_save() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_send_with_no_answer_to_claim_needs_no_claim_save"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    let (h, _, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000070", "message": {"id": "500000000000000070"}}})
                    .to_string(),
            )),
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    let store = h.core.store.path().to_path_buf();
    claim_save_failures::arm(&store, true);
    let sent = socket_send(&h, json!({"to": "alice", "text": "no answer"}), "unowed").await;
    claim_save_failures::arm(&store, false);
    assert_eq!(sent.unwrap()["message_id"], "500000000000000070");
    assert_eq!(requests(&seen, "/v1/dm", Some("unowed")).len(), 1);
    h.stop().await;
}

// COREB212-4: an accepted DM whose answer was lost, retried after a refusal
// without a documented code (a proxy's 404): that refusal is no answer, so
// the outcome is asked and the original receipt returned. Nothing records
// it as refused.
#[tokio::test]
async fn an_undocumented_refusal_after_a_lost_answer_recovers_the_original() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_undocumented_refusal_after_a_lost_answer_recovers_the_original"
    )) {
        return;
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use support::op_sender_tls as tls;
    let (posts, outcome) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (ps, oc) = (posts.clone(), outcome.clone());
    let (h, _, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            // Accepted, its answer lost; later attempts meet a proxy's 404.
            "/v1/dm" => match ps.fetch_add(1, SeqCst) {
                0 => None,
                _ => tls::fail(404, "not_found"),
            },
            "/v1/agent/sender-incarnation/outcome" if !oc.load(SeqCst) => {
                tls::fail(503, "sender_incarnation_unavailable")
            }
            // Accepted only if the original POST arrived.
            "/v1/agent/sender-incarnation/outcome" if ps.load(SeqCst) > 0 => tls::ok(json!({
                "status": "accepted", "message_id": "500000000000000071",
                "outcome": {"id": "500000000000000071"},
            })),
            "/v1/agent/sender-incarnation/outcome" => tls::ok(json!({"status": "missing"})),
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let body = json!({"to": "alice", "text": "proxied"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "proxied").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(posts.load(SeqCst), 1, "the original POST arrived");
    // Still unknown: the 404 is no refusal of the original.
    let outcomes = || requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
    let asked = outcomes();
    let retry_start = seen.lock().unwrap().len();
    assert_eq!(
        code(socket_send(&h, body.clone(), "proxied").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(posts.load(SeqCst), 2, "the retry reached the proxy's 404");
    assert!(outcomes() > asked, "and then asked the outcome");
    {
        let seen = seen.lock().unwrap();
        let retry = &seen[retry_start..];
        let posted = retry
            .iter()
            .position(|r| r.path == "/v1/dm")
            .expect("retry POST");
        assert!(
            retry[posted + 1..]
                .iter()
                .any(|r| r.path == "/v1/agent/sender-incarnation/outcome"),
            "outcome after this retry's proxy response"
        );
    }
    outcome.store(true, SeqCst);
    let recovered = socket_send(&h, body, "proxied").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000071");
    h.stop().await;
}

// MARK: Independent review 6142345853 (COREB212 at b2124af2)

// COREB212-1: the reply's parent route is pruned while the Gate
// registration renews after a refused (401) first send. The renewed check
// reads the route again: gone, so only the original outcome may answer
// (none: in doubt), never a resend.
#[tokio::test]
async fn a_parent_pruned_during_a_gate_renewal_is_never_resent() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_parent_pruned_during_a_gate_renewal_is_never_resent"
    )) {
        return;
    }
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "896"))
        .unwrap();
    seed_unclaimed(&h, &agent, "896");
    swap_in_unbound_token(&h, &model, "rg_codex-api_b1");
    {
        let core = h.core.clone();
        let pruned_agent = agent.clone();
        let mut g = model.state.lock().unwrap();
        g.expire_after_binding = true;
        g.on_register = Some(Box::new(move || {
            let agent = pruned_agent.clone();
            core.store
                .update(move |s| {
                    if let Some(routes) = s.reply_routes.as_mut() {
                        routes.retain(|r| !(r.agent_id == agent && r.message_id == "896"));
                    }
                })
                .unwrap();
        }));
    }
    let body = json!({"to": "alice", "text": "b1", "reply_to": "896"});
    let doubt = socket_send(&h, body, "b1").await.expect_err("not resent");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(model.state.lock().unwrap().registers, 1, "one renewal");
    assert_eq!(
        requests(&seen, "/v1/messages/896/replies", Some("b1")).len(),
        1,
        "the refused send only"
    );
    model.state.lock().unwrap().on_register = None;
    h.stop().await;
}

// An accepted pending original with a newly valid bearer is recovered before
// an unnecessary binding (which would be refused) or post-renewal privacy
// hooks. It returns the original id without a new send.
#[tokio::test]
async fn an_accepted_original_precedes_an_unnecessary_admission_renewal() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_accepted_original_precedes_an_unnecessary_admission_renewal"
    )) {
        return;
    }
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "898"))
        .unwrap();
    seed_unclaimed(&h, &agent, "898");
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("edge".into());
        g.outcome_down = true;
    }
    let body = json!({"to": "alice", "text": "edge", "reply_to": "898"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "edge").await),
        (504, "send_in_doubt".into())
    );
    let original = model
        .state
        .lock()
        .unwrap()
        .accepted
        .get("edge")
        .cloned()
        .expect("accepted");
    swap_in_unbound_token(&h, &model, "rg_codex-api_edge");
    {
        let mut g = model.state.lock().unwrap();
        g.outcome_down = false;
        g.refuse_binding.insert("rg_codex-api_edge".into());
        g.conversations_after_register = Some(shared_listing(&agent));
    }
    let sends = requests(&seen, "/v1/messages/898/replies", Some("edge")).len();
    let recovered = socket_send(&h, body, "edge").await.unwrap();
    assert_eq!(recovered["message_id"], original.as_str());
    assert_eq!(
        model.state.lock().unwrap().registers,
        0,
        "no unnecessary renewal"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/898/replies", Some("edge")).len(),
        sends,
        "no new send"
    );
    h.stop().await;
}

// COREB212-2: the answer claim is saved but cannot be made durable: nothing
// is sent. A retry finding its own claim already visible still settles it
// first (still failing: nothing sent); once it can, the send goes out.
#[tokio::test]
async fn a_claim_that_cannot_be_made_durable_sends_nothing() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_claim_that_cannot_be_made_durable_sends_nothing"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000072", "message": {"id": "500000000000000072"}}})
                    .to_string(),
            )),
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    seed_unclaimed(&h, &agent_id, "4201");
    let store = h.core.store.path().to_path_buf();
    let body = json!({"to": "alice", "text": "durable"});
    let dms = || requests(&seen, "/v1/dm", Some("durable")).len();
    claim_save_failures::arm_settle(&store, true);
    let unsaved = socket_send(&h, body.clone(), "durable").await.unwrap_err();
    assert_eq!(
        (unsaved.status, unsaved.code.as_str()),
        (503, "save_failed")
    );
    assert!(unsaved
        .message
        .contains("This protected admission did not send"));
    assert!(unsaved
        .message
        .contains("Prior use of this Idempotency-Key may have delivered"));
    assert!(unsaved.message.contains("same key"));
    assert!(!unsaved
        .message
        .to_ascii_lowercase()
        .contains("nothing was sent"));
    assert_eq!(dms(), 0, "nothing sent on an unsettled claim");
    let saved = crate::relay::store::StoreHandle::open(store.clone(), "test");
    assert!(saved.read(|s| s
        .replies
        .iter()
        .flatten()
        .any(|r| r.message_id == "4201" && r.claimed == Some(true))));
    assert!(saved.read(|s| s
        .reply_claims
        .iter()
        .flatten()
        .any(|c| c.message_id == "4201"
            && c.owner == "durable"
            && c.journal_actor_id.as_deref() == Some(agent_id.as_str()))));

    assert_eq!(
        code(socket_send(&h, body.clone(), "durable").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(dms(), 0, "a no-op retry still settles first");
    claim_save_failures::arm_settle(&store, false);
    let sent = socket_send(&h, body, "durable").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000072");
    assert_eq!(dms(), 1);
    assert_eq!(claim_of(&h, "4201"), Some(true));
    h.stop().await;
}

// COREB212-3: the answer an operation fixed is claimed by the automatic
// reply before the operation's send: that answer was given, so the
// operation sends nothing; its ownerless claimed bit stays uncertain (504).
// The operation's own earlier claim, by
// contrast, lets its retry send.
#[tokio::test]
async fn an_answer_the_automatic_reply_took_is_never_answered_twice() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_answer_the_automatic_reply_took_is_never_answered_twice"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let dm_posts = Arc::new(AtomicUsize::new(0));
    let dp = dm_posts.clone();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            "/v1/messages/897/replies" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000073", "message": {"id": "500000000000000073"}}})
                    .to_string(),
            )),
            // The first DM's answer is lost; the resend is answered.
            "/v1/dm" => (dp.fetch_add(1, SeqCst) > 0).then(|| {
                (
                    201,
                    json!({"ok": true, "data": {"id": "500000000000000074", "message": {"id": "500000000000000074"}}})
                        .to_string(),
                )
            }),
            "/v1/agent/sender-incarnation/outcome" => {
                support::op_sender_tls::fail(503, "sender_incarnation_unavailable")
            }
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent, "897"))
        .unwrap();
    seed_unclaimed(&h, &agent_id, "897");
    let store = h.core.store.path().to_path_buf();
    let body = json!({"to": "alice", "text": "taken", "reply_to": "897"});
    claim_save_failures::arm(&store, true);
    assert_eq!(
        code(socket_send(&h, body.clone(), "taken").await),
        (503, "save_failed".into())
    );
    claim_save_failures::arm(&store, false);
    // The automatic reply claims (and gives) that answer meanwhile.
    h.core
        .store
        .update(|s| {
            for r in s.replies.iter_mut().flatten() {
                if r.message_id == "897" {
                    r.claimed = Some(true);
                }
            }
        })
        .unwrap();
    assert_eq!(
        code(socket_send(&h, body, "taken").await),
        (504, "send_in_doubt".into())
    );
    assert!(requests(&seen, "/v1/messages/897/replies", None).is_empty());
    // Its own claim: a DM claims 4202, its answer is lost (in doubt), and
    // the retry finds its own claim and sends the identical request.
    seed_unclaimed(&h, &agent_id, "4202");
    let dm = json!({"to": "alice", "text": "own"});
    assert_eq!(
        code(socket_send(&h, dm.clone(), "own").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(claim_of(&h, "4202"), Some(true));
    let sent = socket_send(&h, dm, "own").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000074");
    h.stop().await;
}

#[tokio::test]
async fn a_lost_reply_with_legacy_owner_omission_recovers_without_a_second_send() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_lost_reply_with_legacy_owner_omission_recovers_without_a_second_send"
    )) {
        return;
    }
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    h.core
        .store
        .update(|s| record_private_dm_route(s, &agent, "899"))
        .unwrap();
    seed_unclaimed(&h, &agent, "899");
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("legacy-owner".into());
        g.outcome_down = true;
    }
    let body = json!({"to":"alice","text":"legacy recovery","reply_to":"899"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "legacy-owner").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(claim_of(&h, "899"), Some(true));
    let original = model
        .state
        .lock()
        .unwrap()
        .accepted
        .get("legacy-owner")
        .cloned()
        .unwrap();
    // Simulate a legacy/mixed writer retaining the claimed row but omitting
    // the optional ownership field, then read the saved current store.
    h.core
        .store
        .update(|s| {
            s.reply_claims = None;
        })
        .unwrap();
    let reopened = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
    assert!(reopened.read(|s| s.reply_claims.is_none()));
    let unavailable_posts = requests(&seen, "/v1/messages/899/replies", Some("legacy-owner")).len();
    assert_eq!(
        code(socket_send(&h, body.clone(), "legacy-owner").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(
        requests(&seen, "/v1/messages/899/replies", Some("legacy-owner")).len(),
        unavailable_posts,
        "ownerless fence applies before any accepted outcome is available"
    );
    model.state.lock().unwrap().outcome_down = false;
    let before = requests(&seen, "/v1/messages/899/replies", Some("legacy-owner")).len();
    let sent = socket_send(&h, body, "legacy-owner").await.unwrap();
    assert_eq!(sent["message_id"], original.as_str());
    assert_eq!(
        requests(&seen, "/v1/messages/899/replies", Some("legacy-owner")).len(),
        before,
        "outcome only, no second POST"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_retained_protected_reply_recovers_after_explicit_legacy_authority_erasure() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_retained_protected_reply_recovers_after_explicit_legacy_authority_erasure"
    )) {
        return;
    }
    use crate::relay::store::{Destination, Reply};
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    h.core
        .store
        .update(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap()
                .reply_with_final_answer = Some(true);
            record_private_dm_route(s, &agent, "900");
        })
        .unwrap();
    seed_unclaimed(&h, &agent, "900");
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("retained-original".into());
        g.outcome_down = true;
    }
    let first = json!({"to":"alice","text":"original pending reply","reply_to":"900"});
    assert_eq!(
        code(socket_send(&h, first.clone(), "retained-original").await),
        (504, "send_in_doubt".into())
    );
    let original = model
        .state
        .lock()
        .unwrap()
        .accepted
        .get("retained-original")
        .cloned()
        .unwrap();
    let original_posts = requests(&seen, "/v1/messages/900/replies", Some("retained-original"))
        .iter()
        .filter(|r| r.method == "POST")
        .count();
    assert!(
        original_posts > 0,
        "original uncertainty follows an actual POST"
    );
    let protected = h.core.store.read(|s| {
        (
            s.replies
                .iter()
                .flatten()
                .filter(|r| r.agent_id == agent && r.message_id == "900")
                .cloned()
                .collect::<Vec<_>>(),
            s.reply_claims
                .iter()
                .flatten()
                .filter(|c| c.agent_id == agent && c.message_id == "900")
                .cloned()
                .collect::<Vec<_>>(),
        )
    });
    assert_eq!(protected.0.len(), 1);
    assert_eq!(protected.0[0].claimed, Some(true));
    assert_eq!(protected.1.len(), 1);
    assert_eq!(protected.1[0].owner, "retained-original");
    assert!(protected.1[0].journal_actor_id.is_some());
    h.core
        .store
        .update(|s| {
            // Overflow the ordinary completed-history cap. Protected ownership
            // is retained until explicit authorized answer-row retirement.
            for n in 0..=crate::relay::store::REMEMBERED_REPLIES {
                s.replies.get_or_insert_with(Vec::new).push(Reply {
                    agent_id: agent.clone(),
                    message_id: format!("retained-{n}"),
                    destination: Destination::thread("other"),
                    claimed: Some(true),
                    sender_name: Some("bob".into()),
                    sender_address: None,
                    channel_id: None,
                    routing_version: Some(1),
                });
            }
            s.prune_replies();
        })
        .unwrap();
    let after_cap = h.core.store.read(|s| {
        (
            s.replies
                .iter()
                .flatten()
                .filter(|r| r.agent_id == agent && r.message_id == "900")
                .cloned()
                .collect::<Vec<_>>(),
            s.reply_claims
                .iter()
                .flatten()
                .filter(|c| c.agent_id == agent && c.message_id == "900")
                .cloned()
                .collect::<Vec<_>>(),
        )
    });
    assert_eq!(
        after_cap, protected,
        "cap preserves the exact row and protected owner/actor"
    );
    assert!(
        h.core.store.read(|s| s
            .replies
            .iter()
            .flatten()
            .all(|r| r.message_id != "retained-0")),
        "ordinary history actually exceeded and exercised the cap"
    );
    let retained_followup = socket_send(
        &h,
        json!({"to":"alice","text":"manual followup with original owner retained","reply_to":"900"}),
        "while-owner-retained",
    ).await.unwrap();
    assert_ne!(retained_followup["message_id"], original.as_str());
    assert_eq!(
        h.core.store.read(|s| {
            (
                s.replies
                    .iter()
                    .flatten()
                    .filter(|r| r.agent_id == agent && r.message_id == "900")
                    .cloned()
                    .collect::<Vec<_>>(),
                s.reply_claims
                    .iter()
                    .flatten()
                    .filter(|c| c.agent_id == agent && c.message_id == "900")
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        }),
        protected,
        "fresh explicit-parent followup claims nothing and cannot steal the retained owner"
    );

    assert_eq!(
        requests(&seen, "/v1/messages/900/replies", Some("retained-original"))
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        original_posts,
        "retained followup did not replay the original operation"
    );

    // Compatibility fixture ONLY: an exact legacy/mixed-writer authority
    // erasure, not ordinary pruning, a supported operator action or inferred
    // completion. Remove this parent row and its claim explicitly, leaving
    // its journal, delivered route and all unrelated Store state intact.
    h.core
        .store
        .update(|s| {
            if let Some(rows) = &mut s.replies {
                rows.retain(|r| r.agent_id != agent || r.message_id != "900");
            }
            if let Some(claims) = &mut s.reply_claims {
                claims.retain(|c| c.agent_id != agent || c.message_id != "900");
            }
        })
        .unwrap();
    let reopened = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
    assert!(reopened.read(|s| s
        .replies
        .iter()
        .flatten()
        .all(|r| r.agent_id != agent || r.message_id != "900")));
    assert!(reopened.read(|s| s
        .reply_claims
        .iter()
        .flatten()
        .all(|c| c.agent_id != agent || c.message_id != "900")));
    assert!(
        reopened.read(|s| s.reply_route(&agent, "900").is_some()),
        "the delivered parent route survives exact authority erasure"
    );
    // With no row and requester-final-answer policy still on, this NEW key
    // creates a pre-queue target for the explicit parent and may claim it.
    let followup = socket_send(
        &h,
        json!({"to":"alice","text":"manual followup after exact authority erasure","reply_to":"900"}),
        "after-authority-erasure",
    )
    .await
    .unwrap();
    assert_ne!(
        followup["message_id"],
        original.as_str(),
        "fresh manual followup after exact legacy erasure remains permitted"
    );
    assert!(h.core.store.read(|s| s
        .reply_claims
        .iter()
        .flatten()
        .any(|c| c.message_id == "900" && c.owner == "after-authority-erasure")));
    assert_eq!(
        requests(&seen, "/v1/messages/900/replies", Some("retained-original"))
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        original_posts,
        "foreign-owner followup did not replay the original operation"
    );
    // A current foreign owner must not turn unavailable original outcome
    // into a terminal claim that the original never sent.
    assert_eq!(
        code(socket_send(&h, first.clone(), "retained-original").await),
        (504, "send_in_doubt".into())
    );
    model.state.lock().unwrap().outcome_down = false;
    let recovered = socket_send(&h, first, "retained-original").await.unwrap();
    assert_eq!(recovered["message_id"], original.as_str());
    assert_eq!(
        requests(&seen, "/v1/messages/900/replies", Some("retained-original"))
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        original_posts,
        "original A is never POSTed again"
    );
    assert!(
        h.core.store.read(
            |s| s.reply_claims.iter().flatten().any(|c| c.agent_id == agent
                && c.message_id == "900"
                && c.owner == "after-authority-erasure")
        ),
        "original outcome-only recovery cannot replace the current foreign owner"
    );
    assert_eq!(
        requests(
            &seen,
            "/v1/messages/900/replies",
            Some("while-owner-retained")
        )
        .iter()
        .filter(|r| r.method == "POST")
        .count(),
        1
    );
    assert_eq!(
        requests(
            &seen,
            "/v1/messages/900/replies",
            Some("after-authority-erasure")
        )
        .iter()
        .filter(|r| r.method == "POST")
        .count(),
        1
    );
    h.stop().await;
}

// MARK: Independent review 6142834858 (CORED3 at d3a17f6)

// CORED3-1: an operation whose fixed answer the automatic reply gave is
// recorded as answered: after explicit test-controlled answer-row retirement,
// it still sends nothing. Normal cap pruning retains protected owners. An operation that claimed its
// own answer (and may have sent) is recovered, never told it is unsent.
#[tokio::test]
async fn an_answer_given_elsewhere_stays_answered_after_explicit_authority_erasure() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_answer_given_elsewhere_stays_answered_after_explicit_authority_erasure"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let own_posts = Arc::new(AtomicUsize::new(0));
    let op = own_posts.clone();
    let known = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let kn = known.clone();
    let original: Arc<Mutex<Option<support::op_sender_tls::AcceptedOperation>>> = Arc::default();
    let accepted_original = original.clone();
    let public_key: Arc<Mutex<Option<String>>> = Arc::default();
    let enrolled_key = public_key.clone();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            // The own operation's answer is lost (accepted as ...75).
            "/v1/dm" if r.header("Idempotency-Key") == Some("own-4302") => {
                let accepted = support::op_sender_tls::AcceptedOperation::from_verified_send(
                    r,
                    enrolled_key.lock().unwrap().as_deref().expect("enrolled key"),
                    "500000000000000075",
                ).expect("verified original POST");
                let mut recorded = accepted_original.lock().unwrap();
                if let Some(prior) = recorded.as_ref() {
                    assert_eq!(prior, &accepted, "same frozen operation on any retry");
                } else {
                    *recorded = Some(accepted);
                }
                op.fetch_add(1, SeqCst);
                None
            }
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000076", "message": {"id": "500000000000000076"}}})
                    .to_string(),
            )),
            "/v1/agent/sender-incarnation/outcome"
                if kn.load(SeqCst)
                    && serde_json::from_slice::<Value>(&r.body).unwrap_or_default()
                        ["request_key"]
                        == "own-4302" =>
            {
                let lookup: Value = serde_json::from_slice(&r.body).unwrap();
                match accepted_original.lock().unwrap().as_ref() {
                    Some(prior) if prior.matches_lookup(&lookup) => {
                        support::op_sender_tls::ok(json!({
                            "status": "accepted", "message_id": prior.message_id,
                            "outcome": {"id": prior.message_id},
                        }))
                    }
                    _ => support::op_sender_tls::fail(409, "sender_incarnation_conflict"),
                }
            }
            "/v1/agent/sender-incarnation/outcome" => {
                support::op_sender_tls::fail(503, "sender_incarnation_unavailable")
            }
            "/v1/agent/sender-incarnation/enroll" => {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                *enrolled_key.lock().unwrap() = body["runtime_public_key"].as_str().map(str::to_string);
                support::op_sender_tls::enrollment(r)
            }
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    seed_unclaimed(&h, &agent_id, "4301");
    let store = h.core.store.path().to_path_buf();
    let body = json!({"to": "alice", "text": "given"});
    claim_save_failures::arm(&store, true);
    assert_eq!(
        code(socket_send(&h, body.clone(), "given").await),
        (503, "save_failed".into())
    );
    claim_save_failures::arm(&store, false);
    // Another protected operation owns 4301.
    h.core
        .store
        .update(|s| {
            s.reply_claims
                .get_or_insert_with(Vec::new)
                .push(crate::relay::store::ReplyClaim {
                    agent_id: agent_id.clone(),
                    message_id: "4301".into(),
                    owner: "other-producer".into(),
                    journal_actor_id: Some(agent_id.clone()),
                });
            for r in s.replies.iter_mut().flatten() {
                if r.message_id == "4301" {
                    r.claimed = Some(true);
                }
            }
        })
        .unwrap();
    assert_eq!(
        code(socket_send(&h, body.clone(), "given").await),
        (409, "reply_already_answered".into())
    );
    // Its own claim: 4302 claimed by "own-4302", the answer lost.
    seed_unclaimed(&h, &agent_id, "4302");
    let own = json!({"to": "alice", "text": "own"});
    assert_eq!(
        code(socket_send(&h, own.clone(), "own-4302").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(
        own_posts.load(SeqCst),
        1,
        "the original POST arrived before retention"
    );
    let original_before_prune = original.lock().unwrap().clone().expect("accepted original");
    assert_eq!(original_before_prune.message_id, "500000000000000075");
    assert_eq!(original_before_prune.request_key, "own-4302");
    // Explicit test-controlled authority erasure, not normal cap pruning:
    // protected owners remain retained until authorized row retirement.
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| {
            let replies = s.replies.get_or_insert_with(Vec::new);
            for n in 0..crate::relay::store::REMEMBERED_REPLIES {
                replies.push(crate::relay::store::Reply {
                    agent_id: agent.clone(),
                    message_id: format!("9{n:05}"),
                    destination: crate::relay::store::Destination::thread("x"),
                    claimed: Some(true),
                    sender_name: Some("bob".into()),
                    sender_address: None,
                    channel_id: None,
                    routing_version: Some(1),
                });
            }
            replies.push(crate::relay::store::Reply {
                agent_id: "unrelated-owner".into(),
                message_id: "4302".into(),
                destination: crate::relay::store::Destination::thread("x"),
                claimed: Some(true),
                sender_name: Some("bob".into()),
                sender_address: None,
                channel_id: None,
                routing_version: Some(1),
            });
            replies.retain(|r| {
                !(r.agent_id == agent && matches!(r.message_id.as_str(), "4301" | "4302"))
            });
            s.prune_replies();
        })
        .unwrap();
    assert!(h.core.store.read(|s| s
        .replies
        .iter()
        .flatten()
        .all(|r| r.agent_id != agent_id || (r.message_id != "4301" && r.message_id != "4302"))));
    assert!(
        h.core.store.read(|s| s
            .replies
            .iter()
            .flatten()
            .any(|r| r.agent_id == "unrelated-owner" && r.message_id == "4302")),
        "explicit authority erasure never removes another owner's same-parent row"
    );
    let dms = requests(&seen, "/v1/dm", Some("given")).len();
    assert_eq!(
        code(socket_send(&h, body, "given").await),
        (409, "reply_already_answered".into())
    );
    assert_eq!(
        requests(&seen, "/v1/dm", Some("given")).len(),
        dms,
        "still nothing sent"
    );
    assert_eq!(dms, 0);
    // The operation that may have sent, its answer's record gone, may only
    // learn its original outcome: recovered from it, never sent again.
    known.store(true, SeqCst);
    let sent = socket_send(&h, own, "own-4302").await.unwrap();
    assert_eq!(
        sent["message_id"],
        original_before_prune.message_id.as_str()
    );
    assert_eq!(
        original.lock().unwrap().as_ref(),
        Some(&original_before_prune)
    );
    assert_eq!(own_posts.load(SeqCst), 1, "no second POST");
    h.stop().await;
}

// CORED3-3: another store handle (another process) gives the answer; this
// handle's copy is stale. The claim is decided against the store as it is
// on disk, under its lock: taken, nothing sent.
#[tokio::test]
async fn a_claim_is_decided_against_the_store_on_disk_not_a_stale_copy() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_claim_is_decided_against_the_store_on_disk_not_a_stale_copy"
    )) {
        return;
    }
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000077", "message": {"id": "500000000000000077"}}})
                    .to_string(),
            )),
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    seed_unclaimed(&h, &agent_id, "4401");
    // The operation fixes 4401 (its first claim fails, nothing sent) ...
    let store = h.core.store.path().to_path_buf();
    crate::relay::delivery::claim_save_failures::arm(&store, true);
    assert_eq!(
        code(socket_send(&h, json!({"to": "alice", "text": "stale"}), "stale").await),
        (503, "save_failed".into())
    );
    crate::relay::delivery::claim_save_failures::arm(&store, false);
    // ... then another handle (another process) gives it.
    let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
    other
        .update(|s| {
            s.reply_claims
                .get_or_insert_with(Vec::new)
                .push(crate::relay::store::ReplyClaim {
                    agent_id: agent_id.clone(),
                    message_id: "4401".into(),
                    owner: "other-producer".into(),
                    journal_actor_id: Some(agent_id.clone()),
                });
            for r in s.replies.iter_mut().flatten() {
                if r.message_id == "4401" {
                    r.claimed = Some(true);
                }
            }
        })
        .unwrap();
    // This handle still sees it unclaimed.
    assert_eq!(claim_of(&h, "4401"), None);
    assert_eq!(
        code(socket_send(&h, json!({"to": "alice", "text": "stale"}), "stale").await),
        (409, "reply_already_answered".into())
    );
    assert!(requests(&seen, "/v1/dm", Some("stale")).is_empty());
    h.stop().await;
}

// CORED3-3: one owner per answer. A second protected owner is refused, and
// a conflicting merge preserves both tuples and cannot elect a winner.
#[test]
fn an_answer_has_one_claim_owner() {
    use crate::relay::links::Endpoint;
    use crate::relay::store::{Destination, Reply, ReplyClaim, Store, TargetClaim};
    let mut store = Store::default();
    store.replies = Some(vec![Reply {
        agent_id: "a".into(),
        message_id: "m".into(),
        destination: Destination::thread("m"),
        claimed: None,
        sender_name: Some("alice".into()),
        sender_address: None,
        channel_id: None,
        routing_version: Some(1),
    }]);
    let alice = Endpoint::Name("alice".into());
    let base = store.clone();
    assert_eq!(
        store.claim_socket_reply_target("a", &alice, None, Some("m"), "x", false, "a"),
        TargetClaim::Claimed
    );
    assert_eq!(
        store.claim_socket_reply_target("a", &alice, None, Some("m"), "x", false, "a"),
        TargetClaim::Owned
    );
    assert_eq!(
        store.claim_socket_reply_target("a", &alice, None, Some("m"), "y", false, "a"),
        TargetClaim::Taken
    );
    let mut theirs = base.clone();
    assert_eq!(
        theirs.claim_socket_reply_target("a", &alice, None, Some("m"), "y", false, "a"),
        TargetClaim::Claimed
    );
    let mut merged = Store::merged(&base, &store, &theirs);
    let owners: Vec<&ReplyClaim> = merged.reply_claims.iter().flatten().collect();
    assert_eq!(owners.len(), 2, "{owners:?}");
    for key in ["x", "y"] {
        assert_eq!(
            merged.claim_socket_reply_target("a", &alice, None, Some("m"), key, false, "a"),
            TargetClaim::Taken
        );
    }
}

// CORED3-2: a post-send Gate renewal spends this /send's one renewal: a
// renewed token refused again during the post-renewal destination check
// (after the renewal spacing) renews nothing more. Only the original
// outcome may answer (none: in doubt).
#[tokio::test]
async fn a_post_send_renewal_spends_the_one_renewal() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_post_send_renewal_spends_the_one_renewal"
    )) {
        return;
    }
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "901"))
        .unwrap();
    seed_unclaimed(&h, &agent, "901");
    swap_in_unbound_token(&h, &model, "rg_codex-api_d32");
    {
        let mut g = model.state.lock().unwrap();
        g.expire_after_binding = true;
        g.conversations_refused_after_register = Some(Duration::from_millis(1_300));
    }
    let registration_attempts_before = requests(&seen, "/v1/register", None).len();
    let body = json!({"to": "alice", "text": "d32", "reply_to": "901"});
    let doubt = socket_send(&h, body, "d32").await.expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(model.state.lock().unwrap().registers, 1, "one renewal only");
    assert_eq!(
        requests(&seen, "/v1/register", None).len(),
        registration_attempts_before + 1,
        "one registration attempt, including any refused attempt"
    );
    let renewed = format!("Bearer {}", gate_token_of(&h));
    let snapshot = seen.lock().unwrap().clone();
    let refused_send = snapshot
        .iter()
        .position(|r| {
            r.method == "POST"
                && r.path == "/v1/messages/901/replies"
                && r.header("Idempotency-Key") == Some("d32")
        })
        .expect("the original reply POST reached the configured 401");
    let registered = snapshot
        .iter()
        .enumerate()
        .skip(refused_send + 1)
        .find(|(_, r)| r.method == "POST" && r.path == "/v1/register")
        .map(|(index, _)| index)
        .expect("registration followed the refused POST");
    let destination = snapshot[registered + 1..]
        .iter()
        .find(|r| {
            r.method == "GET"
                && r.path == "/v1/dm/conversations"
                && r.header("Authorization") == Some(renewed.as_str())
        })
        .expect("the renewed bearer reached the configured destination 401 after registration");
    assert_eq!(destination.header("Relay-Sender-Proof"), None);
    assert_eq!(destination.header("Relay-Sender-Incarnation"), None);
    assert_eq!(
        requests(&seen, "/v1/messages/901/replies", Some("d32")).len(),
        1,
        "no resend"
    );
    h.stop().await;
}

// CORED3-5: the parent is pruned while the post-renewal destination check
// is awaited (after the route was read, before the answer). The admission
// decides against the route as it is now: only the original outcome, never
// a resend.
#[tokio::test]
async fn a_parent_pruned_during_the_awaited_check_is_never_resent() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_parent_pruned_during_the_awaited_check_is_never_resent"
    )) {
        return;
    }
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "902"))
        .unwrap();
    seed_unclaimed(&h, &agent, "902");
    swap_in_unbound_token(&h, &model, "rg_codex-api_d35");
    {
        let core = h.core.clone();
        let pruned = agent.clone();
        let mut g = model.state.lock().unwrap();
        g.expire_after_binding = true;
        g.on_conversations_after_register = Some(Box::new(move || {
            let agent = pruned.clone();
            core.store
                .update(move |s| {
                    if let Some(routes) = s.reply_routes.as_mut() {
                        routes.retain(|r| !(r.agent_id == agent && r.message_id == "902"));
                    }
                })
                .unwrap();
        }));
    }
    let body = json!({"to": "alice", "text": "d35", "reply_to": "902"});
    let doubt = socket_send(&h, body, "d35").await.expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(
        model
            .state
            .lock()
            .unwrap()
            .on_conversations_after_register
            .is_none(),
        "the prune ran during the awaited check"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/902/replies", Some("d35")).len(),
        1,
        "the refused send only"
    );
    h.stop().await;
}

// Control for the explicit-parent semantics (withdrawn CORED3-6): an answer
// already given before the reply was prepared is no opportunity for it; a
// fresh manual follow-up beneath that parent is sent and claims nothing.
#[tokio::test]
async fn a_follow_up_beneath_an_already_answered_parent_is_sent() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_follow_up_beneath_an_already_answered_parent_is_sent"
    )) {
        return;
    }
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/messages/903/replies" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000078", "message": {"id": "500000000000000078"}}})
                    .to_string(),
            )),
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent, "903"))
        .unwrap();
    seed_unclaimed(&h, &agent_id, "903");
    h.core
        .store
        .update(|s| {
            for r in s.replies.iter_mut().flatten() {
                if r.message_id == "903" {
                    r.claimed = Some(true);
                }
            }
        })
        .unwrap();
    let sent = socket_send(
        &h,
        json!({"to": "alice", "text": "follow-up", "reply_to": "903"}),
        "follow-up",
    )
    .await
    .unwrap();
    assert_eq!(sent["message_id"], "500000000000000078");
    assert_eq!(requests(&seen, "/v1/messages/903/replies", None).len(), 1);
    assert!(
        h.core.store.read(|s| s.reply_claims.is_none()),
        "nothing claimed"
    );
    h.stop().await;
}

// MARK: Independent review 6143199016 (CORE401 at 40135c3)

/// A reply refused (401) on its first send; during the post-renewal
/// destination check (after the route was read, before the answer) its
/// local route is replaced by `kind` in `channel`. Returns the number of
/// reply POSTs and the result.
async fn replaced_during_the_check(
    parent: &'static str,
    key: &'static str,
    kind: &'static str,
    channel: &'static str,
) -> (usize, Result<Value, OutboundError>) {
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, parent))
        .unwrap();
    seed_unclaimed(&h, &agent, parent);
    swap_in_unbound_token(&h, &model, &format!("rg_codex-api_{key}"));
    {
        let core = h.core.clone();
        let replaced = agent.clone();
        let mut g = model.state.lock().unwrap();
        g.expire_after_binding = true;
        g.on_conversations_after_register = Some(Box::new(move || {
            let agent = replaced.clone();
            core.store
                .update(move |s| record_route(s, &agent, parent, kind, channel))
                .unwrap();
        }));
    }
    let body = json!({"to": "alice", "text": key, "reply_to": parent});
    let result = socket_send(&h, body, key).await;
    assert!(model
        .state
        .lock()
        .unwrap()
        .on_conversations_after_register
        .is_none());
    let posts = requests(&seen, &format!("/v1/messages/{parent}/replies"), Some(key)).len();
    h.stop().await;
    (posts, result)
}

// CORE401-1: the route replaced by another direct conversation during the
// check: the admission decides against the exact route verified, so the
// reply is not sent under the changed one.
#[tokio::test]
async fn a_route_rebound_to_another_conversation_during_the_check_is_never_sent() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_route_rebound_to_another_conversation_during_the_check_is_never_sent"
    )) {
        return;
    }
    let (posts, result) = replaced_during_the_check("905", "rebound", "dm", "dmch_other").await;
    assert_eq!(code(result), (504, "send_in_doubt".into()));
    assert_eq!(posts, 1, "the refused send only");
}

// CORE401-1: the route replaced by a channel-thread one during the check:
// a thread route never inherits the direct verification.
#[tokio::test]
async fn a_route_replaced_by_a_thread_during_the_check_is_never_sent() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_route_replaced_by_a_thread_during_the_check_is_never_sent"
    )) {
        return;
    }
    let (posts, result) =
        replaced_during_the_check("906", "threaded", "mention", "ch_general").await;
    assert_eq!(code(result), (504, "send_in_doubt".into()));
    assert_eq!(posts, 1, "the refused send only");
}

// CORE401-1 positive: the route unchanged (rewritten identically) during
// the check: the identical frozen reply is admitted and sent again. (This
// fake refuses every freshly bound bearer, so the resend is refused too:
// the second POST is what shows it was admitted.)
#[tokio::test]
async fn an_unchanged_route_during_the_check_resends_the_reply() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_unchanged_route_during_the_check_resends_the_reply"
    )) {
        return;
    }
    let channel: &'static str = Box::leak(format!("dmch_{PRIVATE_PAIR}").into_boxed_str());
    let (posts, result) = replaced_during_the_check("907", "unchanged", "dm", channel).await;
    assert_eq!(code(result), (504, "send_in_doubt".into()));
    assert_eq!(posts, 2, "refused once, then sent again");
}

// Original recovery precedes a binding/renewal that would fail, so its
// post-renewal privacy/pruning hook is never needed. Actual privacy-race
// fences remain exercised by the unchanged-route/pruned-route resend tests.
#[tokio::test]
async fn original_recovery_precedes_unnecessary_binding_and_post_renewal_privacy_hooks() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "original_recovery_precedes_unnecessary_binding_and_post_renewal_privacy_hooks"
    )) {
        return;
    }
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "904"))
        .unwrap();
    seed_unclaimed(&h, &agent, "904");
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("d42".into());
        g.outcome_down = true;
    }
    let body = json!({"to": "alice", "text": "d42", "reply_to": "904"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "d42").await),
        (504, "send_in_doubt".into())
    );
    let original = model
        .state
        .lock()
        .unwrap()
        .accepted
        .get("d42")
        .cloned()
        .expect("accepted");
    swap_in_unbound_token(&h, &model, "rg_codex-api_d42");
    {
        let core = h.core.clone();
        let pruned = agent.clone();
        let mut g = model.state.lock().unwrap();
        g.outcome_down = false;
        g.expire_after_binding = true;
        g.control_down_on_register = true;
        g.on_conversations_after_register = Some(Box::new(move || {
            let agent = pruned.clone();
            core.store
                .update(move |s| {
                    if let Some(routes) = s.reply_routes.as_mut() {
                        routes.retain(|r| !(r.agent_id == agent && r.message_id == "904"));
                    }
                })
                .unwrap();
        }));
    }
    let enrolls = requests(&seen, ENROLL, None).len();
    let recovered = socket_send(&h, body, "d42").await.unwrap();
    assert_eq!(recovered["message_id"], original.as_str());
    assert_eq!(
        requests(&seen, ENROLL, None).len(),
        enrolls,
        "original recovery needs no binding"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/904/replies", Some("d42")).len(),
        1,
        "the original and the refused retry; no new send"
    );
    h.stop().await;
}

// MARK: Root consolidated review 6143522722 (COREF828 at f8283a3)

// COREF828-1: the fixed answer is given by the automatic reply and then
// pruned by retention with no retry in between, so no Taken was ever seen.
// The operation's answer is gone: it may only learn its original outcome
// (none: in doubt), never send.
#[tokio::test]
async fn a_fixed_answer_pruned_before_any_retry_never_permits_a_send() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_fixed_answer_pruned_before_any_retry_never_permits_a_send"
    )) {
        return;
    }
    check_pruned_answer(false, false).await;
}

#[tokio::test]
async fn a_frozen_explicit_answer_requires_its_original_row() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_frozen_explicit_answer_requires_its_original_row"
    )) {
        return;
    }
    check_pruned_answer(true, false).await;
}

#[tokio::test]
async fn an_explicit_reply_can_claim_before_the_automatic_row_is_queued() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_explicit_reply_can_claim_before_the_automatic_row_is_queued"
    )) {
        return;
    }
    let (h, agent, _, seen, _fake) = opted_in_over_https(false, Box::new(|r| {
        if r.path == "/v1/messages/4502/replies" {
            Some((201, json!({"ok":true,"data":{"id":"500000000000000079","message":{"id":"500000000000000079"}}}).to_string()))
        } else {
            support::op_sender_tls::enrollment(r)
        }
    })).await;
    h.core
        .store
        .update(|s| {
            record_private_dm_route(s, &agent, "4502");
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap()
                .reply_with_final_answer = Some(true);
        })
        .unwrap();
    let body = json!({"to":"alice","text":"early","reply_to":"4502"});
    let sent = socket_send(&h, body, "early-answer").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000079");
    assert_eq!(claim_of(&h, "4502"), Some(true));
    assert_eq!(
        requests(&seen, "/v1/messages/4502/replies", Some("early-answer")).len(),
        1
    );
    h.stop().await;
}

#[tokio::test]
async fn a_pre_queue_answer_loses_eligibility_when_the_winner_is_pruned() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_pre_queue_answer_loses_eligibility_when_the_winner_is_pruned"
    )) {
        return;
    }
    check_pruned_answer(true, true).await;
}

async fn check_pruned_answer(explicit: bool, pre_queue: bool) {
    use crate::relay::delivery::claim_save_failures;
    let (mut h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000079", "message": {"id": "500000000000000079"}}})
                    .to_string(),
            )),
            "/v1/agent/sender-incarnation/outcome" => {
                support::op_sender_tls::ok(json!({"status": "missing"}))
            }
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    if !pre_queue {
        seed_unclaimed(&h, &agent_id, "4501");
    }
    let store = h.core.store.path().to_path_buf();
    let mut body = json!({"to": "alice", "text": "pruned first"});
    let path = if explicit {
        h.core
            .store
            .update(|s| {
                record_private_dm_route(s, &agent_id, "4501");
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == agent_id)
                    .unwrap()
                    .reply_with_final_answer = Some(true);
            })
            .unwrap();
        body["reply_to"] = json!("4501");
        "/v1/messages/4501/replies"
    } else {
        "/v1/dm"
    };
    claim_save_failures::arm(&store, true);
    assert_eq!(
        code(socket_send(&h, body.clone(), "pruned-first").await),
        (503, "save_failed".into())
    );
    claim_save_failures::arm(&store, false);
    assert!(requests(&seen, path, Some("pruned-first")).is_empty());
    if pre_queue {
        seed_unclaimed(&h, &agent_id, "4501");
    }
    // The automatic reply gives 4501; retention then forgets it.
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| {
            for r in s.replies.iter_mut().flatten() {
                if r.message_id == "4501" {
                    r.claimed = Some(true);
                }
            }
            let replies = s.replies.get_or_insert_with(Vec::new);
            for n in 0..crate::relay::store::REMEMBERED_REPLIES {
                replies.push(crate::relay::store::Reply {
                    agent_id: agent.clone(),
                    message_id: format!("8{n:05}"),
                    destination: crate::relay::store::Destination::thread("x"),
                    claimed: Some(true),
                    sender_name: Some("bob".into()),
                    sender_address: None,
                    channel_id: None,
                    routing_version: Some(1),
                });
            }
            s.prune_replies();
        })
        .unwrap();
    if explicit {
        h.restart_after(|_| {}).await;
        assert!(h.core.reply_route("codex-api", "4501").is_some());
    }
    assert!(h
        .core
        .store
        .read(|s| s.replies.iter().flatten().all(|r| r.message_id != "4501")));
    assert_eq!(
        code(socket_send(&h, body, "pruned-first").await),
        (504, "send_in_doubt".into())
    );
    assert!(
        requests(&seen, path, Some("pruned-first")).is_empty(),
        "never sent"
    );
    h.stop().await;
}

// COREF828-2: a same-key operation holds the actor lock after its admission
// but before it is journaled; the parent's route is pruned; the same key
// again is decided under the lock (busy: in doubt), never a final "not
// delivered". The first also stops before POST while the route is absent,
// stays Pending, and completes with the same key after the route is restored.
#[tokio::test]
async fn a_missing_parent_retry_never_refuses_an_operation_still_being_prepared() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_missing_parent_retry_never_refuses_an_operation_still_being_prepared"
    )) {
        return;
    }
    let (h, agent_id, private, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/messages/908/replies" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000080", "message": {"id": "500000000000000080"}}})
                    .to_string(),
            )),
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent, "908"))
        .unwrap();
    let body = json!({"to": "alice", "text": "racing", "reply_to": "908"});
    let (entered, release) = super::hook::test_hold::arm(&private);
    let first = socket_send(&h, body.clone(), "racing");
    let second = async {
        let waited = tokio::task::spawn_blocking(move || {
            entered.recv_timeout(Duration::from_secs(10)).is_ok()
        })
        .await
        .unwrap();
        assert!(waited, "the first operation reached its hold");
        let agent = agent_id.clone();
        h.core
            .store
            .update(move |s| {
                if let Some(routes) = s.reply_routes.as_mut() {
                    routes.retain(|r| !(r.agent_id == agent && r.message_id == "908"));
                }
            })
            .unwrap();
        let retried = socket_send(&h, body.clone(), "racing").await;
        let _ = release.send(());
        retried
    };
    let (first, retried) = tokio::join!(first, second);
    assert_eq!(code(retried), (504, "send_in_doubt".into()));
    assert_eq!(code(first), (504, "send_in_doubt".into()));
    assert_eq!(requests(&seen, "/v1/messages/908/replies", None).len(), 0);
    let pending = super::journal::Outbox::new(&private)
        .pending_plan(&agent_id, "racing")
        .unwrap()
        .expect("route loss leaves the prepared operation pending, never refused");
    assert_eq!(pending.2, "/v1/messages/908/replies");
    assert_eq!(
        pending.4,
        Some(false),
        "the first operation never reached POST"
    );
    assert_eq!(
        code(socket_send(&h, body.clone(), "racing").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(requests(&seen, "/v1/messages/908/replies", None).len(), 0);
    let agent = agent_id.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &agent, "908"))
        .unwrap();
    let completed = socket_send(&h, body.clone(), "racing").await.unwrap();
    assert_eq!(completed["message_id"], "500000000000000080");
    let recovered = socket_send(&h, body, "racing").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000080");
    assert_eq!(requests(&seen, "/v1/messages/908/replies", None).len(), 1);
    h.stop().await;
}

// COREF828-3: another store handle (another process) recorded an eligible
// answer this handle's copy has not seen. The new operation's answer is
// selected from the store on disk: that answer is fixed and claimed.
#[tokio::test]
async fn the_answer_is_selected_from_the_store_on_disk_not_a_stale_copy() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "the_answer_is_selected_from_the_store_on_disk_not_a_stale_copy"
    )) {
        return;
    }
    let (h, agent_id, _, _, _fake) = opted_in_over_https(
        false,
        Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "500000000000000081", "message": {"id": "500000000000000081"}}})
                    .to_string(),
            )),
            _ => support::op_sender_tls::enrollment(r),
        }),
    )
    .await;
    let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
    let agent = agent_id.clone();
    other
        .update(move |s| {
            s.replies
                .get_or_insert_with(Vec::new)
                .push(crate::relay::store::Reply {
                    agent_id: agent,
                    message_id: "4601".into(),
                    destination: crate::relay::store::Destination::thread("4601"),
                    claimed: None,
                    sender_name: Some("alice".into()),
                    sender_address: None,
                    channel_id: None,
                    routing_version: Some(1),
                });
        })
        .unwrap();
    // This handle has not seen it.
    assert!(h
        .core
        .store
        .read(|s| s.replies.iter().flatten().all(|r| r.message_id != "4601")));
    let sent = socket_send(&h, json!({"to": "alice", "text": "fresh"}), "fresh")
        .await
        .unwrap();
    assert_eq!(sent["message_id"], "500000000000000081");
    let fresh = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
    assert_eq!(
        fresh.read(|s| s
            .replies
            .iter()
            .flatten()
            .find(|r| r.message_id == "4601")
            .map(|r| r.claimed)),
        Some(Some(true)),
        "the answer on disk was fixed and claimed"
    );
    h.stop().await;
}

// COREF828-4: a keyed reply to a parent this session lacks is charged to
// the session once, before any reply-route or journal lookup: once the
// budget is spent, it is 429 before the lookup's 403.
#[tokio::test]
async fn a_missing_parent_request_is_charged_before_any_lookup() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_missing_parent_request_is_charged_before_any_lookup"
    )) {
        return;
    }
    let (h, _, _, _, _fake) =
        opted_in_over_https(false, Box::new(support::op_sender_tls::enrollment)).await;
    let missing = json!({"to": "alice", "text": "x", "reply_to": "999"});
    // The fixture's own warm-up spent nothing on this socket session.
    let lookups = crate::relay::outbound::LookupProbe::new(&h.core.store.path());
    for n in 0..crate::relay::outbound::RATE_LIMIT {
        assert_eq!(
            code(socket_send(&h, missing.clone(), &format!("missing-{n}")).await),
            (403, "reply_target_not_allowed".into()),
            "budget slot {n}"
        );
    }
    let before = lookups.count();
    assert!(
        before > 0,
        "the permitted requests actually reached lookups"
    );
    assert_eq!(
        code(socket_send(&h, missing, "missing-last").await),
        (429, "rate_limited".into())
    );
    assert_eq!(
        lookups.count(),
        before,
        "429 precedes route and journal admission lookups"
    );
    h.stop().await;
}

// COREF828-8: a reply downgraded to a recovery under the actor lock (its
// parent pruned while its destination was checked) stays one through a Gate
// renewal, even when that renewal finds the route again: no binding, no
// send, only the original outcome (none: in doubt).
#[tokio::test]
async fn a_recovery_decided_under_the_lock_survives_a_gate_renewal() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_recovery_decided_under_the_lock_survives_a_gate_renewal"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    let (h, model, _, seen, agent, _fake) = gate_over_https().await;
    let route_agent = agent.clone();
    h.core
        .store
        .update(move |s| record_private_dm_route(s, &route_agent, "909"))
        .unwrap();
    seed_unclaimed(&h, &agent, "909");
    let store = h.core.store.path().to_path_buf();
    let body = json!({"to": "alice", "text": "fence", "reply_to": "909"});
    // Journaled, nothing sent (its first claim failed).
    claim_save_failures::arm(&store, true);
    assert_eq!(
        code(socket_send(&h, body.clone(), "fence").await),
        (503, "save_failed".into())
    );
    claim_save_failures::arm(&store, false);
    {
        let (prune_core, restore_core) = (h.core.clone(), h.core.clone());
        let (pruned, restored) = (agent.clone(), agent.clone());
        let mut g = model.state.lock().unwrap();
        // Pruned while the destination is checked ...
        g.on_next_conversations = Some(Box::new(move || {
            let agent = pruned.clone();
            prune_core
                .store
                .update(move |s| {
                    if let Some(routes) = s.reply_routes.as_mut() {
                        routes.retain(|r| !(r.agent_id == agent && r.message_id == "909"));
                    }
                })
                .unwrap();
        }));
        // ... the outcome lookup refused (401) once ...
        g.refuse_outcome_once = true;
        // ... and the route found again during the renewal.
        g.on_register = Some(Box::new(move || {
            let agent = restored.clone();
            restore_core
                .store
                .update(move |s| record_private_dm_route(s, &agent, "909"))
                .unwrap();
        }));
    }
    let enrolls = requests(&seen, ENROLL, None).len();
    let doubt = socket_send(&h, body, "fence").await.expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(model.state.lock().unwrap().registers, 1, "the one renewal");
    assert_eq!(requests(&seen, ENROLL, None).len(), enrolls, "no binding");
    assert!(
        requests(&seen, "/v1/messages/909/replies", Some("fence")).is_empty(),
        "never sent"
    );
    let renewed = gate_token_of(&h);
    let snapshot = seen.lock().unwrap().clone();
    let registered = snapshot
        .iter()
        .rposition(|r| r.method == "POST" && r.path == "/v1/register")
        .expect("actual Gate renewal request");
    assert!(
        snapshot[registered + 1..].iter().any(|r| {
            r.method == "POST"
                && r.path == "/v1/agent/sender-incarnation/outcome"
                && r.header("Authorization") == Some(format!("Bearer {renewed}").as_str())
                && serde_json::from_slice::<Value>(&r.body)
                    .is_ok_and(|b| b["request_key"] == "fence")
        }),
        "the renewed credential actually continues exact original recovery after route restoration"
    );
    model.state.lock().unwrap().on_register = None;
    h.stop().await;
}

// A reservation belongs to the exact actor/key whose journal can resume it.
// A competing invalid request or manual follow-up cannot steal a pending
// reservation. Actual journal-save faults have separate hit-witness coverage.
#[tokio::test]
async fn competing_pre_queue_requests_preserve_the_pending_original() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "competing_pre_queue_requests_preserve_the_pending_original"
    )) {
        return;
    }
    for variant in 0..2 {
        use crate::relay::delivery::claim_save_failures;
        let (h, model, private, seen, agent, _fake) = gate_over_https().await;
        h.core
            .store
            .update(|s| {
                record_private_dm_route(s, &agent, "4701");
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == agent)
                    .unwrap()
                    .reply_with_final_answer = Some(true);
            })
            .unwrap();
        let body_a = json!({"to":"alice", "text":"original", "reply_to":"4701"});
        let path = h.core.store.path();
        claim_save_failures::arm(&path, true);
        assert_eq!(
            code(socket_send(&h, body_a.clone(), "reserved-a").await),
            (503, "save_failed".into())
        );
        claim_save_failures::arm(&path, false);
        assert!(requests(&seen, "/v1/messages/4701/replies", Some("reserved-a")).is_empty());
        let body_b = json!({"to":"alice", "text":"follow-up", "reply_to":"4701"});
        match variant {
            0 => {
                assert_eq!(
                    code(socket_send(&h, body_b.clone(), &"k".repeat(256)).await),
                    (400, "sender_proof_unsupported".into())
                );
            }
            _ => {
                assert_eq!(
                    code(socket_send(&h, body_b.clone(), "reserved-b").await),
                    (409, "reply_answer_pending".into())
                );
                assert!(
                    requests(&seen, "/v1/messages/4701/replies", Some("reserved-b")).is_empty()
                );
                assert!(!crate::relay::op_sender::journal::Outbox::new(&private)
                    .has_entry(&agent, "reserved-b")
                    .unwrap());
            }
        }
        let reservation = h.core.store.read(|s| s.pre_queue_intents.clone().unwrap());
        assert_eq!(reservation.len(), 1);
        assert_eq!(reservation[0].owner, "reserved-a");
        assert_eq!(
            reservation[0].journal_actor_id.as_deref(),
            Some(agent.as_str())
        );
        let original = socket_send(&h, body_a, "reserved-a").await.unwrap();
        assert_eq!(
            original["message_id"],
            model.state.lock().unwrap().accepted["reserved-a"]
        );
        assert_eq!(
            requests(&seen, "/v1/messages/4701/replies", Some("reserved-a")).len(),
            1
        );
        assert_eq!(claim_of(&h, "4701"), Some(true));
        if variant == 1 {
            socket_send(&h, body_b, "reserved-b").await.unwrap();
            assert_eq!(
                requests(&seen, "/v1/messages/4701/replies", Some("reserved-b")).len(),
                1,
                "a fresh manual follow-up is allowed after A actually owns the claimed row"
            );
        }
        h.stop().await;
    }
}

#[tokio::test]
async fn an_unjournaled_pre_queue_reservation_can_be_reclaimed() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_unjournaled_pre_queue_reservation_can_be_reclaimed"
    )) {
        return;
    }
    let (h, _, private, seen, agent, _fake) = gate_over_https().await;
    h.core
        .store
        .update(|s| {
            record_private_dm_route(s, &agent, "4702");
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap()
                .reply_with_final_answer = Some(true);
        })
        .unwrap();
    let body = json!({"to":"alice", "text":"answer", "reply_to":"4702"});
    {
        let failure =
            crate::relay::op_sender::journal::test_save_failure::arm(&private, "orphan-a");
        assert_eq!(
            code(socket_send(&h, body.clone(), "orphan-a").await),
            (503, "save_failed".into())
        );
        assert!(failure.hits() > 0, "the actual journal-save fault fired");
    }
    assert!(requests(&seen, "/v1/messages/4702/replies", Some("orphan-a")).is_empty());
    let saved = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
    assert!(saved.read(|s| s
        .pre_queue_intents
        .iter()
        .flatten()
        .any(|c| c.message_id == "4702"
            && c.owner == "orphan-a"
            && c.journal_actor_id.as_deref() == Some(agent.as_str()))));
    assert!(!crate::relay::op_sender::journal::Outbox::new(&private)
        .has_entry(&agent, "orphan-a")
        .unwrap());
    socket_send(&h, body, "replacement-b").await.unwrap();
    assert_eq!(claim_of(&h, "4702"), Some(true));
    assert!(h.core.store.read(|s| s
        .reply_claims
        .iter()
        .flatten()
        .any(|c| c.message_id == "4702" && c.owner == "replacement-b")));
    h.stop().await;
}

#[tokio::test]
async fn a_binding_wait_rechecks_the_route_for_frozen_none_and_legacy_missing_plans() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_binding_wait_rechecks_the_route_for_frozen_none_and_legacy_missing_plans"
    )) {
        return;
    }
    for legacy in [false, true] {
        for change in ["same", "prune", "rebind"] {
            let (h, model, private, seen, agent, _fake) = gate_over_https().await;
            h.core
                .store
                .update(|s| record_private_dm_route(s, &agent, "4731"))
                .unwrap();
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            {
                let mut g = model.state.lock().unwrap();
                g.refuse_send_once.insert("binding-fence".into());
                if legacy {
                    let path = private.join("op-sender-outbox").join(format!(
                        "{}-{}.json",
                        agent,
                        &super::sha256_hex(b"binding-fence")[..32]
                    ));
                    g.on_register = Some(Box::new(move || {
                        let mut value: Value =
                            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                        assert!(
                            value.as_object_mut().unwrap().remove("answer").is_some(),
                            "legacy writer omits an actual existing plan"
                        );
                        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
                    }));
                }
                let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
                let actor = agent.clone();
                let ran = fired.clone();
                g.on_next_binding = Some(Box::new(move || {
                    other
                        .update_current(|s| {
                            if change == "prune" {
                                s.reply_routes
                                    .as_mut()
                                    .unwrap()
                                    .retain(|r| !(r.agent_id == actor && r.message_id == "4731"));
                            } else if change == "rebind" {
                                let r = s
                                    .reply_routes
                                    .as_mut()
                                    .unwrap()
                                    .iter_mut()
                                    .find(|r| r.agent_id == actor && r.message_id == "4731")
                                    .unwrap();
                                r.peer_id = Some("different-agent".into());
                            }
                        })
                        .unwrap();
                    ran.store(true, std::sync::atomic::Ordering::SeqCst);
                }));
            }
            let body = json!({"to":"alice", "text":"binding route fence", "reply_to":"4731"});
            let result = socket_send(&h, body.clone(), "binding-fence").await;
            assert!(
                fired.load(std::sync::atomic::Ordering::SeqCst),
                "binding hook actually ran"
            );
            assert_eq!(
                requests(&seen, "/v1/messages/4731/replies", Some("binding-fence")).len(),
                if change == "same" { 2 } else { 1 },
                "only same route allows a POST after the real401"
            );
            if change == "same" {
                assert!(result.is_ok(), "{result:?}");
            } else {
                assert_eq!(code(result), (504, "send_in_doubt".into()));
                assert!(
                    !model
                        .state
                        .lock()
                        .unwrap()
                        .accepted
                        .contains_key("binding-fence"),
                    "the original401 was never accepted"
                );
                h.core
                    .store
                    .update_current(|s| record_private_dm_route(s, &agent, "4731"))
                    .unwrap();
                socket_send(&h, body.clone(), "binding-fence")
                    .await
                    .unwrap();
            }
            let original = model.state.lock().unwrap().accepted["binding-fence"].clone();
            h.core
                .store
                .update_current(|s| {
                    s.reply_routes
                        .as_mut()
                        .unwrap()
                        .retain(|r| !(r.agent_id == agent && r.message_id == "4731"))
                })
                .unwrap();
            // Push reconnection can mint a node token after the real401
            // renewal. Drain this private fixture transport rather than
            // excluding token requests from the negative witness.
            h.core.sync_push(Vec::new()).await;
            let before = op_requests(&seen);
            let observed_before = seen.lock().unwrap().len();
            let recovered = socket_send(&h, body, "binding-fence").await.unwrap();
            assert_eq!(recovered["message_id"], original);
            assert_eq!(
                op_requests(&seen),
                before,
                "cached original bypasses all foreground route/identity/operation requests; added={:?}",
                seen.lock().unwrap()[observed_before..].iter().map(|r| (&r.method, &r.path)).collect::<Vec<_>>()
            );
            h.stop().await;
        }
    }
}

#[tokio::test]
async fn another_store_handle_pruning_during_privacy_check_prevents_a_pending_resend() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "another_store_handle_pruning_during_privacy_check_prevents_a_pending_resend"
    )) {
        return;
    }
    for prune in [false, true] {
        let (h, model, _, seen, agent, _fake) = gate_over_https().await;
        // No automatic-answer row: the journal freezes target=None, so
        // claim lookup cannot accidentally mask a stale route admission.
        h.core
            .store
            .update(|s| record_private_dm_route(s, &agent, "4703"))
            .unwrap();
        {
            let mut g = model.state.lock().unwrap();
            g.drop_answer.insert("route-fence".into());
            g.outcome_down = true;
        }
        let body = json!({"to":"alice", "text":"route fence", "reply_to":"4703"});
        assert_eq!(
            code(socket_send(&h, body.clone(), "route-fence").await),
            (504, "send_in_doubt".into())
        );
        let posts = requests(&seen, "/v1/messages/4703/replies", Some("route-fence")).len();
        let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
        let actor = agent.clone();
        model.state.lock().unwrap().on_next_conversations = Some(Box::new(move || {
            other
                .update(|s| {
                    if prune {
                        s.reply_routes
                            .as_mut()
                            .unwrap()
                            .retain(|r| !(r.agent_id == actor && r.message_id == "4703"));
                    }
                })
                .unwrap();
        }));
        let retry = socket_send(&h, body.clone(), "route-fence").await;
        if prune {
            assert_eq!(code(retry), (504, "send_in_doubt".into()));
        } else {
            assert_eq!(
                retry.unwrap()["reply"]["recipient_checked"],
                true,
                "a current checked resend retains current attempt metadata"
            );
        }
        assert!(model.state.lock().unwrap().on_next_conversations.is_none());
        assert_eq!(
            requests(&seen, "/v1/messages/4703/replies", Some("route-fence")).len(),
            posts + usize::from(!prune),
            "only the unchanged route permits a resend while outcome is unavailable"
        );
        let original = model.state.lock().unwrap().accepted["route-fence"].clone();
        model.state.lock().unwrap().outcome_down = false;
        let final_posts = requests(&seen, "/v1/messages/4703/replies", Some("route-fence")).len();
        let recovered = socket_send(&h, body, "route-fence").await.unwrap();
        assert_eq!(recovered["message_id"], original);
        assert!(recovered.get("reply").is_none());
        assert_eq!(
            requests(&seen, "/v1/messages/4703/replies", Some("route-fence")).len(),
            final_posts
        );
        h.stop().await;
    }
}

#[tokio::test]
async fn terminal_renewal_preserves_operator_guidance_and_original_recovery() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "terminal_renewal_preserves_operator_guidance_and_original_recovery"
    )) {
        return;
    }
    // A socket error is not an ownership-completion signal. Keep the next
    // phase separate from queued/running Core writers, then observe the real
    // actor lock become available. This never retries an HTTP operation.
    async fn settled_actor(h: &Harness, private: &std::path::Path, agent: &str) {
        assert!(
            tokio::time::timeout(Duration::from_secs(10), h.core.blocking_writes_stopped())
                .await
                .expect("previous Core writers completed"),
            "previous Core writers remained healthy"
        );
        let states = super::SenderStates::new(private);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match states.lock(agent) {
                    Ok(owner) => {
                        drop(owner);
                        break;
                    }
                    Err(super::EnrollError::Busy) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(error) => panic!("actor readiness failed: {error:?}"),
                }
            }
        })
        .await
        .expect("the actual previous actor owner released its lock");
    }
    for after_401 in [false, true] {
        let (h, model, private, seen, agent, _fake) = gate_over_https().await;
        let body = json!({"to":"alice", "text":"terminal renewal"});
        {
            let mut g = model.state.lock().unwrap();
            g.drop_answer.insert("terminal-guide".into());
            g.outcome_down = true;
            if after_401 {
                g.expire_on_accept = true;
                g.renew_changes_epoch = true;
            }
        }
        let initial = socket_send(&h, body.clone(), "terminal-guide")
            .await
            .expect_err("uncertain original");
        assert_eq!(
            (initial.status, initial.code.as_str()),
            (504, "send_in_doubt")
        );
        assert!(!initial.message.contains("nothing was sent"));
        settled_actor(&h, &private, &agent).await;
        // Outcome-unavailable is not proof of a changed epoch. Establish a
        // real terminal renewal separately, then test its retained guidance.
        swap_in_unbound_token(&h, &model, "rg_terminal_explicit");
        model.state.lock().unwrap().renew_changes_epoch = true;
        let url = h.core.store.read(|s| {
            s.registrations
                .iter()
                .find(|r| r.agent_id == agent)
                .unwrap()
                .base_url
                .clone()
        });
        assert!(fixture_renewal_is_refused(&private, &agent, &url, &gate_token_of(&h)).await);
        let terminal = sender_state(&private, &agent)
            .pending
            .expect("real renewal persisted");
        assert_eq!(terminal.operation, super::Operation::Renew);
        assert!(
            terminal.terminal,
            "a Busy refusal cannot establish terminal renewal"
        );
        let error = socket_send(&h, body.clone(), "terminal-guide")
            .await
            .expect_err("operator intervention");
        assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
        assert!(error.message.contains("operator"), "{}", error.message);
        assert!(error.message.contains("same Idempotency-Key"));
        assert!(!error.message.contains("nothing was sent"));
        settled_actor(&h, &private, &agent).await;
        let original = model.state.lock().unwrap().accepted["terminal-guide"].clone();
        model.state.lock().unwrap().outcome_down = false;
        let posts = requests(&seen, "/v1/dm", Some("terminal-guide")).len();
        let recovered = socket_send(&h, body, "terminal-guide").await.unwrap();
        assert_eq!(recovered["message_id"], original);
        assert_eq!(
            requests(&seen, "/v1/dm", Some("terminal-guide")).len(),
            posts
        );
        h.stop().await;
    }
}

#[tokio::test]
async fn a_pending_key_for_another_parent_does_not_keep_an_orphan_reservation() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_pending_key_for_another_parent_does_not_keep_an_orphan_reservation"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    let (h, _, private, _, agent, _fake) = gate_over_https().await;
    h.core
        .store
        .update(|s| {
            record_private_dm_route(s, &agent, "4704");
            record_private_dm_route(s, &agent, "4705");
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap()
                .reply_with_final_answer = Some(true);
        })
        .unwrap();
    {
        let _failure =
            crate::relay::op_sender::journal::test_save_failure::arm(&private, "orphan-reused");
        assert_eq!(
            code(
                socket_send(
                    &h,
                    json!({"to":"alice", "text":"old", "reply_to":"4704"}),
                    "orphan-reused"
                )
                .await
            ),
            (503, "save_failed".into())
        );
    }
    // The key never journaled P1 and may legitimately first journal P2.
    let path = h.core.store.path();
    claim_save_failures::arm(&path, true);
    assert_eq!(
        code(
            socket_send(
                &h,
                json!({"to":"alice", "text":"new", "reply_to":"4705"}),
                "orphan-reused"
            )
            .await
        ),
        (503, "save_failed".into())
    );
    assert!(claim_save_failures::protected_hits(&path) > 0);
    claim_save_failures::arm(&path, false);
    let saved = crate::relay::store::StoreHandle::open(path.clone(), "test");
    assert!(saved.read(|s| s
        .pre_queue_intents
        .iter()
        .flatten()
        .any(|intent| intent.agent_id == agent
            && intent.message_id == "4704"
            && intent.owner == "orphan-reused"
            && intent.journal_actor_id.as_deref() == Some(agent.as_str()))));
    let (journal_actor, key, journal_path, answer, witness) =
        crate::relay::op_sender::journal::Outbox::new(&private)
            .pending_plan(&agent, "orphan-reused")
            .unwrap()
            .expect("the different-parent pending operation exists");
    assert_eq!(journal_actor, agent);
    assert_eq!(key, "orphan-reused");
    assert_eq!(journal_path, "/v1/messages/4705/replies");
    assert_eq!(answer.target.as_deref(), Some("4705"));
    assert_eq!(witness, Some(false));
    socket_send(
        &h,
        json!({"to":"alice", "text":"replacement", "reply_to":"4704"}),
        "original-parent-b",
    )
    .await
    .unwrap();
    assert_eq!(claim_of(&h, "4704"), Some(true));
    assert!(h.core.store.read(|s| s
        .reply_claims
        .iter()
        .flatten()
        .any(|c| c.message_id == "4704" && c.owner == "original-parent-b")));
    h.stop().await;
}

#[tokio::test]
async fn aliases_preserve_the_actual_journal_actor_and_its_prejournal_lock() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "aliases_preserve_the_actual_journal_actor_and_its_prejournal_lock"
    )) {
        return;
    }
    for pending in [false, true] {
        use crate::relay::delivery::claim_save_failures;
        let (h, _, private, _, actor_a, _fake) = gate_over_https().await;
        let token_a = gate_token_of(&h);
        let canonical = "canonical-reply-owner";
        // The original fixture's enrolled actor is now alias A, underneath
        // a DIFFERENT canonical reply owner R. R has no journal or lock.
        h.core
            .store
            .update(|s| {
                let registration = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.agent_id == actor_a)
                    .unwrap();
                let gate = registration.gate.clone();
                registration.agent_id = canonical.into();
                registration.reply_with_final_answer = Some(true);
                registration.alias = Some(crate::relay::store::AgentAlias {
                    name: "alias-a".into(),
                    agent_id: actor_a.clone(),
                    token: crate::relay::workspace::Secret::new(token_a.clone()),
                    registered_at: "2026-12-02T10:00:00Z".into(),
                    gate,
                });
                record_private_dm_route(s, canonical, "4706");
            })
            .unwrap();
        let states = crate::relay::op_sender::SenderStates::new(&private);
        assert_ne!(actor_a, canonical);
        assert!(!crate::relay::op_sender::journal::Outbox::new(&private)
            .has_entry(canonical, "same-key")
            .unwrap());
        let endpoint = crate::relay::links::Endpoint::Name("alice".into());
        let mut original_guard = None;
        if pending {
            let path = h.core.store.path();
            claim_save_failures::arm(&path, true);
            assert_eq!(
                code(
                    socket_send(
                        &h,
                        json!({"to":"alice", "text":"A", "reply_to":"4706"}),
                        "same-key"
                    )
                    .await
                ),
                (503, "save_failed".into())
            );
            claim_save_failures::arm(&path, false);
        } else {
            let guard = states.lock(&actor_a).unwrap();
            let plan = h
                .core
                .socket_reply_target("alias-a", &endpoint, Some("4706"), "same-key", &guard)
                .unwrap();
            assert!(plan.pre_queue);
            original_guard = Some(guard);
        }
        h.core
            .store
            .update(|s| {
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == canonical)
                    .unwrap()
                    .alias = Some(crate::relay::store::AgentAlias {
                    name: "alias-b".into(),
                    agent_id: "actor-b".into(),
                    token: crate::relay::workspace::Secret::new("at_alias_b"),
                    registered_at: "2026-12-02T10:00:00Z".into(),
                    gate: None,
                });
            })
            .unwrap();
        let guard_b = states.lock("actor-b").unwrap();
        let plan =
            h.core
                .socket_reply_target("alias-b", &endpoint, Some("4706"), "same-key", &guard_b);
        assert!(
            matches!(
                plan,
                Err(crate::relay::op_sender::http::SendError::AnswerReserved)
            ),
            "same raw key in B cannot own A; probing R would incorrectly reclaim"
        );
        assert!(h.core.store.read(|s| s
            .pre_queue_intents
            .iter()
            .flatten()
            .any(|c| c.agent_id == canonical
                && c.journal_actor_id.as_deref() == Some(actor_a.as_str()))));
        drop(original_guard);
        if !pending {
            let replacement = h
                .core
                .socket_reply_target("alias-b", &endpoint, Some("4706"), "same-key", &guard_b)
                .unwrap();
            assert_eq!(
                replacement.target.as_deref(),
                Some("4706"),
                "only an unlocked, absent A journal permits reclaim"
            );
        }
        drop(guard_b);
        h.stop().await;
    }
}

#[tokio::test]
async fn a_real_automatic_401_with_failed_cleanup_reserves_until_the_protected_winner_claims() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_real_automatic_401_with_failed_cleanup_reserves_until_the_protected_winner_claims"
    )) {
        return;
    }
    use crate::relay::delivery::policy::MessageRef;
    let weak: Arc<Mutex<Option<std::sync::Weak<crate::relay::daemon::Core>>>> = Arc::default();
    let fault_core = weak.clone();
    let automatic_posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let auto_count = automatic_posts.clone();
    let (h, agent, _, seen, _fake) = opted_in_with_automatic(true, Box::new(move |r| {
        if r.path == "/v1/messages/4732/replies" {
            if r.header("Relay-Sender-Proof").is_none() {
                auto_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                fault_core.lock().unwrap().as_ref().unwrap().upgrade().unwrap().store.fail_writes(true);
                return support::op_sender_tls::fail(401, "relaygate_unauthenticated");
            }
            return Some((201, json!({"ok":true,"data":{"id":"500000000000000092","message":{"id":"500000000000000092"}}}).to_string()));
        }
        support::op_sender_tls::enrollment(r)
    }), Some(("4732", "automatic candidate"))).await;
    *weak.lock().unwrap() = Some(Arc::downgrade(&h.core));
    h.core
        .store
        .update(|s| {
            record_private_dm_route(s, &agent, "4732");
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap()
                .reply_with_final_answer = Some(true);
        })
        .unwrap();
    seed_unclaimed(&h, &agent, "4732");
    h.injector
        .answers
        .lock()
        .unwrap()
        .insert(MessageRef::of("4732"), "automatic candidate".into());
    h.core.check_replies().await;
    assert_eq!(automatic_posts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(h.core.store.read(
        |s| s.automatic_reply_attempts.as_ref().unwrap()[0].may_have_sent
            && s.automatic_reply_releases.0.len() == 1
    ));
    h.core.store.fail_writes(false);
    let guard = h.core.automatic_owner_lock(&agent).unwrap();
    let body = json!({"to":"alice", "text":"protected winner", "reply_to":"4732"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "401-winner").await),
        (409, "reply_answer_pending".into())
    );
    assert_eq!(requests(&seen, "/v1/messages/4732/replies", None).len(), 1);
    drop(guard);
    let reads = h.injector.answer_reads.lock().unwrap().len();
    h.core.check_replies().await;
    assert_eq!(
        h.injector.answer_reads.lock().unwrap().len(),
        reads,
        "401 cleanup does not extract"
    );
    assert!(h.core.store.read(|s| s.automatic_reply_attempts.is_none()));
    let guard = h.core.automatic_owner_lock(&agent).unwrap();
    socket_send(&h, body, "401-winner").await.unwrap();
    drop(guard);
    h.core.check_replies().await;
    assert_eq!(
        automatic_posts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no automatic duplicate after the protected claim"
    );
    assert_eq!(requests(&seen, "/v1/messages/4732/replies", None).len(), 2);
    socket_send(
        &h,
        json!({"to":"alice", "text":"legitimate later followup", "reply_to":"4732"}),
        "401-followup",
    )
    .await
    .unwrap();
    assert_eq!(
        requests(&seen, "/v1/messages/4732/replies", None).len(),
        3,
        "completed no-attempt row permits claim-free followup"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_failed_pre_http_rollback_recovers_only_the_live_frozen_attempt() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_failed_pre_http_rollback_recovers_only_the_live_frozen_attempt"
    )) {
        return;
    }
    use crate::relay::delivery::{claim_save_failures, policy::MessageRef};
    for restart in [false, true] {
        let (mut h, agent, _, seen, _fake) = opted_in_with_automatic(false, Box::new(|r| {
            if r.path == "/v1/messages/4730/replies" {
                support::op_sender_tls::ok(json!({"id":"500000000000000091", "agent_id":"fixture-automatic", "agent_name":"codex-api", "text":"frozen rollback answer", "blocks":null, "created_at":"2026-12-02T00:00:00Z"}))
            } else { support::op_sender_tls::enrollment(r) }
        }), Some(("4730", "frozen rollback answer"))).await;
        h.core
            .store
            .update(|s| {
                record_private_dm_route(s, &agent, "4730");
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == agent)
                    .unwrap()
                    .reply_with_final_answer = Some(true);
            })
            .unwrap();
        seed_unclaimed(&h, &agent, "4730");
        h.injector
            .answers
            .lock()
            .unwrap()
            .insert(MessageRef::of("4730"), "frozen rollback answer".into());
        let path = h.core.store.path();
        claim_save_failures::arm_settle(&path, true);
        claim_save_failures::arm_rollback(&path, true);
        h.core.check_replies().await;
        let attempt = h
            .core
            .store
            .read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].clone());
        assert!(attempt.may_have_sent, "rollback write actually failed");
        assert!(h.core.store.read(|s| matches!(
            s.automatic_reply_releases.0[0].recovery,
            crate::relay::store::AutomaticReplyRecovery::RestoreUnsent
        )));
        assert!(requests(&seen, "/v1/messages/4730/replies", None).is_empty());
        assert!(
            crate::relay::store::StoreHandle::open(path.clone(), "test")
                .read(|s| s.automatic_reply_releases.0.is_empty()),
            "other handles cannot inherit zero-HTTP knowledge"
        );
        claim_save_failures::arm_rollback(&path, false);
        claim_save_failures::arm_settle(&path, false);
        h.core.store.fail_writes(false);
        h.injector.answers.lock().unwrap().insert(
            MessageRef::of("4730"),
            "changed transcript must not replace frozen body".into(),
        );
        if restart {
            h.restart_after(|_| {}).await;
            h.core.check_replies().await;
            assert!(
                requests(&seen, "/v1/messages/4730/replies", None).is_empty(),
                "restart lost the memo; uncertain true never replays"
            );
            assert!(h
                .core
                .store
                .read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].may_have_sent));
        } else {
            let reads = h.injector.answer_reads.lock().unwrap().len();
            h.core.check_replies().await;
            assert_eq!(
                h.injector.answer_reads.lock().unwrap().len(),
                reads,
                "cleanup does not extract"
            );
            let restored = h
                .core
                .store
                .read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].clone());
            let mut expected = attempt.clone();
            expected.may_have_sent = false;
            assert_eq!(restored, expected);
            assert!(h
                .core
                .store
                .read(|s| s.automatic_reply_releases.0.is_empty()));
            h.core.check_replies().await;
            assert_eq!(
                h.injector.answer_reads.lock().unwrap().len(),
                reads,
                "retry reuses frozen text"
            );
            let posts = requests(&seen, "/v1/messages/4730/replies", None);
            assert_eq!(posts.len(), 1);
            assert_eq!(
                serde_json::from_slice::<Value>(&posts[0].body).unwrap()["text"],
                "frozen rollback answer"
            );
            assert_eq!(
                posts[0].header("Idempotency-Key"),
                Some(attempt.request_key.as_str())
            );
            assert!(h.core.activity_list(None).iter().any(|a| a.outcome
                == crate::relay::delivery::DeliveryOutcome::Answered
                && a.preview == "frozen rollback answer"));
        }
        h.stop().await;
    }
}

#[tokio::test]
async fn an_automatic_claim_sync_failure_keeps_one_frozen_owned_attempt_across_restart() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_automatic_claim_sync_failure_keeps_one_frozen_owned_attempt_across_restart"
    )) {
        return;
    }
    use crate::relay::delivery::{claim_save_failures, policy::MessageRef};
    let accepted_automatic = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accepted_count = accepted_automatic.clone();
    let (mut h, agent, _, seen, _fake) = opted_in_with_automatic(
        false,
        Box::new(move |r| {
            if r.path == "/v1/messages/4710/replies" {
                accepted_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                support::op_sender_tls::ok(json!({"id":"500000000000000091", "agent_id":"fixture-automatic", "agent_name":"codex-api", "text":"frozen automatic answer", "blocks":null, "created_at":"2026-12-02T00:00:00Z"}))
            } else {
                support::op_sender_tls::enrollment(r)
            }
        }),
        Some(("4710", "frozen automatic answer")),
    )
    .await;
    h.core
        .store
        .update(|s| {
            record_private_dm_route(s, &agent, "4710");
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap()
                .reply_with_final_answer = Some(true);
        })
        .unwrap();
    seed_unclaimed(&h, &agent, "4710");
    let path = h.core.store.path();
    let body = json!({"to":"alice", "text":"protected candidate", "reply_to":"4710"});
    claim_save_failures::arm(&path, true);
    assert_eq!(
        code(socket_send(&h, body.clone(), "auto-competitor").await),
        (503, "save_failed".into())
    );
    claim_save_failures::arm(&path, false);
    claim_save_failures::arm_settle(&path, true);
    h.injector
        .answers
        .lock()
        .unwrap()
        .insert(MessageRef::of("4710"), "frozen automatic answer".into());
    h.core.check_replies().await;
    let saved = crate::relay::store::StoreHandle::open(path.clone(), "test");
    assert!(saved.read(|s| s
        .replies
        .iter()
        .flatten()
        .any(|r| r.message_id == "4710" && r.claimed == Some(true))));
    let reserved = saved.read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].clone());
    assert!(!reserved.may_have_sent);
    assert_eq!(reserved.text, "frozen automatic answer");
    assert_eq!(reserved.sender_agent_id, agent);
    assert!(
        requests(&seen, "/v1/messages/4710/replies", None).is_empty(),
        "zero automatic or protected POST on sync failure"
    );
    assert_eq!(
        code(socket_send(&h, body.clone(), "auto-competitor").await),
        (504, "send_in_doubt".into())
    );
    assert!(requests(&seen, "/v1/messages/4710/replies", None).is_empty());
    // A fresh protected operation and an opted-out ordinary send must both
    // respect unfinished automatic ownership, even when its phase is true.
    // Write through a different handle so this also tests fresh selection.
    let private = path.parent().unwrap();
    let states = super::SenderStates::new(private);
    let approved = states
        .load(&agent)
        .unwrap()
        .approved_enrollment_ref
        .unwrap();
    let automatic_guard = crate::platform::fs::try_lock_exclusive(&private.join(format!(
        "automatic-reply-{}.lock",
        super::sha256_hex(agent.as_bytes())
    )))
    .unwrap()
    .unwrap();
    claim_save_failures::arm_settle(&path, false);
    for ordinary in [false, true] {
        states
            .set_approved_ref(&agent, if ordinary { None } else { Some(&approved) })
            .unwrap();
        for may_have_sent in [false, true] {
            let other = crate::relay::store::StoreHandle::open(path.clone(), "test");
            other
                .update_current(|s| {
                    s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = may_have_sent;
                })
                .unwrap();
            let key = format!("fresh-reserved-{ordinary}-{may_have_sent}");
            // Protected fresh admission has a durable fresh-key decision.
            // Ordinary keyed admission cannot disprove an earlier acceptance
            // under that key, even though this invocation makes no POST.
            let expected = if ordinary {
                (504, "send_in_doubt".into())
            } else {
                (409, "reply_answer_pending".into())
            };
            assert_eq!(
                code(socket_send(&h, body.clone(), &key).await),
                expected,
                "ordinary={ordinary}, may_have_sent={may_have_sent}"
            );
            assert!(requests(&seen, "/v1/messages/4710/replies", None).is_empty());
        }
    }
    states.set_approved_ref(&agent, Some(&approved)).unwrap();
    crate::relay::store::StoreHandle::open(path.clone(), "test")
        .update_current(|s| {
            s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = false;
        })
        .unwrap();
    claim_save_failures::arm_settle(&path, true);
    drop(automatic_guard);
    h.injector.answers.lock().unwrap().clear();
    h.restart_after(|_| {}).await;
    let reopened = h
        .core
        .store
        .read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].clone());
    assert_eq!(reopened, reserved);
    let lock_name = format!(
        "automatic-reply-{}.lock",
        crate::relay::op_sender::sha256_hex(agent.as_bytes())
    );
    let other_producer =
        crate::platform::fs::try_lock_exclusive(&path.parent().unwrap().join(lock_name))
            .unwrap()
            .unwrap();
    claim_save_failures::arm_settle(&path, false);
    h.core.check_replies().await;
    assert!(
        requests(&seen, "/v1/messages/4710/replies", None).is_empty(),
        "another automatic producer's OS lock prevents admission"
    );
    drop(other_producer);
    h.core.check_replies().await;
    eventually("frozen automatic reply completed", || {
        requests(&seen, "/v1/messages/4710/replies", None).len() == 1
            && h.core.store.read(|s| s.automatic_reply_attempts.is_none())
    })
    .await;
    assert_eq!(
        accepted_automatic.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the exact ordinary request reached the accepting responder"
    );
    assert!(
        h.core.activity_list(None).iter().any(|a| a.outcome
            == crate::relay::delivery::DeliveryOutcome::Answered
            && a.preview == "frozen automatic answer"),
        "a rejected POST cannot satisfy the successful automatic outcome"
    );
    let posts = requests(&seen, "/v1/messages/4710/replies", None);
    assert_eq!(posts.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&posts[0].body).unwrap()["text"],
        "frozen automatic answer"
    );
    assert_eq!(
        posts[0].header("Idempotency-Key"),
        Some(reserved.request_key.as_str())
    );
    assert!(h.core.store.read(|s| s.automatic_reply_attempts.is_none()));
    h.injector
        .answers
        .lock()
        .unwrap()
        .insert(MessageRef::of("4710"), "a later changed transcript".into());
    h.core.check_replies().await;
    assert_eq!(requests(&seen, "/v1/messages/4710/replies", None).len(), 1);
    assert_eq!(
        code(socket_send(&h, body, "auto-competitor").await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(requests(&seen, "/v1/messages/4710/replies", None).len(), 1);
    let token = h
        .core
        .store
        .read(|s| s.credential_named("codex-api").unwrap().1);
    for (parent, text, key) in [
        ("4710", "wrong body", reserved.request_key.as_str()),
        ("4710", "frozen automatic answer", "wrong-key"),
        (
            "4711",
            "frozen automatic answer",
            reserved.request_key.as_str(),
        ),
    ] {
        let error = crate::relay::client::reply(&_fake.url, &token, parent, text, Some(key.into()))
            .await
            .unwrap_err();
        assert_eq!(
            error.status(),
            Some(403),
            "the configured ordinary exception is exact"
        );
    }
    let config = crate::relay::test_tls::for_origin(&_fake.url).unwrap();
    let forged = reqwest::Client::builder()
        .use_preconfigured_tls((*config).clone())
        .build()
        .unwrap()
        .post(format!("{}/v1/messages/4710/replies", _fake.url))
        .bearer_auth(token.expose())
        .header("Idempotency-Key", &reserved.request_key)
        .header("Relay-Sender-Proof", "malformed")
        .json(&json!({"text":"frozen automatic answer"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        forged.status().as_u16(),
        403,
        "a malformed protected proof cannot use the ordinary exception"
    );
    assert_eq!(
        accepted_automatic.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    h.stop().await;
}
#[tokio::test]
async fn an_ended_launch_keeps_its_gate_while_its_owned_automatic_answer_is_unsent() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_ended_launch_keeps_its_gate_while_its_owned_automatic_answer_is_unsent"
    )) {
        return;
    }
    use crate::relay::delivery::{claim_save_failures, policy::MessageRef};
    use crate::relay::store::{GateEnrolment, LaunchGate, SpawnOrigin};
    let (h, agent, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(|r| {
            if r.method == "DELETE" && r.path == "/v1/agent" {
                support::op_sender_tls::ok(json!({}))
            } else {
                support::op_sender_tls::enrollment(r)
            }
        }),
    )
    .await;
    let (base_url, token) = h.core.store.read(|s| {
        let (r, token) = s.credential_named("codex-api").unwrap();
        (r.base_url, token)
    });
    h.core.store.update(|s| {
        record_private_dm_route(s, &agent, "4711");
        let owner = s.registrations.iter_mut().find(|r| r.agent_id == agent).unwrap();
        owner.reply_with_final_answer = Some(true);
        owner.spawn = Some(serde_json::from_value::<SpawnOrigin>(json!({
            "nodeID":"node", "nodeName":"host", "invocationID":"launch-owned", "harness":"codex", "gateLaunch":true
        })).unwrap());
    }).unwrap();
    h.core.store.launch_gates(|gates| {
        gates.0.insert(
            "codex-api".into(),
            LaunchGate {
                invocation_id: "launch-owned".into(),
                gate_url: base_url,
                agent_id: agent.clone(),
                token,
                gate: GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                },
            },
        );
    });
    seed_unclaimed(&h, &agent, "4711");
    h.injector
        .answers
        .lock()
        .unwrap()
        .insert(MessageRef::of("4711"), "frozen launch answer".into());
    let path = h.core.store.path();
    claim_save_failures::arm_settle(&path, true);
    h.core.check_replies().await;
    let disk = crate::relay::store::StoreHandle::open(path.clone(), "test");
    disk.read(|s| {
        assert_eq!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
        assert!(!s.automatic_reply_attempts.as_ref().unwrap()[0].may_have_sent);
        assert!(s.owes_automatic_reply(&agent));
    });
    assert!(requests(&seen, "/v1/messages/4711/replies", None).is_empty());
    h.core
        .release_ended_launch_gate("codex-api", "launch-owned", &agent)
        .await;
    assert!(h.core.store.launch_gates(|g| g.0.contains_key("codex-api")));
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "DELETE" && r.path == "/v1/agent")
            .count(),
        0
    );
    claim_save_failures::arm_settle(&path, false);
    h.core.check_replies().await;
    eventually("owned launch answer attempted once", || {
        requests(&seen, "/v1/messages/4711/replies", None).len() == 1
            && h.core.store.read(|s| s.automatic_reply_attempts.is_none())
    })
    .await;
    assert_eq!(requests(&seen, "/v1/messages/4711/replies", None).len(), 1);
    // The protected fake refuses an unsigned ordinary POST. This proves
    // retention/attempt/terminal cleanup, not Engine automatic acceptance.
    h.core
        .release_ended_launch_gate("codex-api", "launch-owned", &agent)
        .await;
    assert!(!h.core.store.launch_gates(|g| g.0.contains_key("codex-api")));
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "DELETE" && r.path == "/v1/agent")
            .count(),
        1
    );
    h.stop().await;
}

#[tokio::test]
async fn a_valid_replacement_bearer_recovers_originals_without_recreating_a_missing_runtime_key() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_valid_replacement_bearer_recovers_originals_without_recreating_a_missing_runtime_key"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    for outcome in ["accepted", "deleted", "missing", "unavailable"] {
        let (h, model, private, seen, agent, _fake) = gate_over_https().await;
        let key = format!("lost-runtime-{outcome}");
        seed_unclaimed(&h, &agent, "4721");
        let body = json!({"to":"alice","text":"original immutable answer"});
        if matches!(outcome, "accepted" | "deleted") {
            let mut g = model.state.lock().unwrap();
            g.drop_answer.insert(key.clone());
            g.outcome_down = true;
            drop(g);
            assert_eq!(
                code(socket_send(&h, body.clone(), &key).await),
                (504, "send_in_doubt".into())
            );
            assert!(model.state.lock().unwrap().accepted.contains_key(&key));
        } else {
            claim_save_failures::arm(&h.core.store.path(), true);
            assert_eq!(
                code(socket_send(&h, body.clone(), &key).await),
                (503, "save_failed".into())
            );
            claim_save_failures::arm(&h.core.store.path(), false);
            assert!(
                !model.state.lock().unwrap().accepted.contains_key(&key),
                "canonical missing is truthful: zero accepted POSTs"
            );
        }
        let posts_before = requests(&seen, "/v1/dm", Some(&key)).len();
        let enroll_before = requests(&seen, ENROLL, None).len();
        let registers_before = requests(&seen, "/v1/register", None).len();
        let challenges_before =
            requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len();
        swap_in_unbound_token(&h, &model, &format!("rg_codex-api_{outcome}"));
        let key_path = private
            .join("op-sender-keys")
            .join(format!("{agent}.pkcs8"));
        assert!(key_path.exists());
        std::fs::remove_file(&key_path).unwrap();
        {
            let mut g = model.state.lock().unwrap();
            g.outcome_down = outcome == "unavailable";
            if outcome == "deleted" {
                g.deleted_originals.insert(key.clone());
            }
        }
        let outcomes_before = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
        let result = socket_send(&h, body, &key).await;
        let outcomes = requests(&seen, "/v1/agent/sender-incarnation/outcome", None);
        assert!(
            outcomes.len() > outcomes_before,
            "{outcome}: the real outcome route was attempted"
        );
        let requested: Value = serde_json::from_slice(&outcomes.last().unwrap().body).unwrap();
        assert_eq!(requested["request_key"], key);

        if outcome == "accepted" {
            let receipt = result.unwrap();
            assert_eq!(
                receipt["message_id"],
                model.state.lock().unwrap().accepted[&key]
            );
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.status,
                if outcome == "deleted" { 410 } else { 504 },
                "{outcome}: {}",
                error.code
            );
        }
        assert!(
            !key_path.exists(),
            "original recovery never fabricates a runtime key"
        );
        assert_eq!(
            requests(&seen, "/v1/dm", Some(&key)).len(),
            posts_before,
            "no answer POST on {outcome}"
        );
        assert_eq!(
            requests(&seen, ENROLL, None).len(),
            enroll_before,
            "no enrollment/renewal POST on {outcome}"
        );
        assert_eq!(
            requests(&seen, "/v1/register", None).len(),
            registers_before,
            "no registration attempt on {outcome}"
        );
        assert_eq!(
            requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len(),
            challenges_before,
            "no standalone challenge on {outcome}"
        );
        h.stop().await;
    }
}

#[tokio::test]
async fn a_definite_automatic_401_retries_only_its_live_cleanup_and_settles_before_fresh_send() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_definite_automatic_401_retries_only_its_live_cleanup_and_settles_before_fresh_send"
    )) {
        return;
    }
    use crate::relay::delivery::{claim_save_failures, policy::MessageRef};
    use support::op_sender_tls as tls;
    for phase in ["write", "settle", "foreign", "restart"] {
        let mut h = Harness::start_inner_using(
            true,
            false,
            true,
            true,
            true,
            daemon::run_with_manual_replies,
        )
        .await;
        h.register(IN_CODEX, json!({"name":"codex-api"})).await;
        let agent = h.core.store.read(|s| {
            s.registrations
                .iter()
                .find(|r| r.name == "codex-api")
                .unwrap()
                .agent_id
                .clone()
        });
        let path = h.core.store.path();
        let current_bearer = Arc::new(Mutex::new(format!("Bearer {}", gate_token_of(&h))));
        let allowed = current_bearer.clone();
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = posts.clone();
        let weak = Arc::downgrade(&h.core);
        let fault_path = path.clone();
        let owner = agent.clone();
        let fake = tls::start(Box::new(move |r| {
            if r.path == "/v1/agent" {
                return tls::ok(json!({"id":owner}));
            }
            if r.method != "POST" || r.path != "/v1/messages/4722/replies" {
                return None;
            }
            assert_eq!(
                r.header("Authorization"),
                Some(allowed.lock().unwrap().as_str())
            );
            assert_eq!(
                r.header("Relay-Sender-Proof"),
                None,
                "automatic messages remain ordinary"
            );
            assert_eq!(
                r.header("Idempotency-Key"),
                Some(format!("desktop-reply-{owner}-4722").as_str())
            );
            let turn = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if turn == 0 {
                if phase == "settle" {
                    claim_save_failures::arm_settle(&fault_path, true);
                } else {
                    weak.upgrade().unwrap().store.fail_writes(true);
                }
                return tls::fail(401, "relaygate_unauthenticated");
            }
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(body["text"], "fresh answer after proven rejection");
            tls::ok(
                json!({"id":"500000000000000099", "agent_id":owner, "agent_name":"codex-api", "text":"fresh answer after proven rejection", "blocks":null, "created_at":"2026-12-02T00:00:00Z"}),
            )
        }));
        h.core
            .store
            .update(|s| {
                let r = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.agent_id == agent)
                    .unwrap();
                r.base_url = fake.url.clone();
                r.reply_with_final_answer = Some(true);
            })
            .unwrap();
        seed_unclaimed(&h, &agent, "4722");
        h.injector
            .answers
            .lock()
            .unwrap()
            .insert(MessageRef::of("4722"), "old rejected body".into());
        h.core.check_replies().await;
        assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(h.core.store.read(|s| s.automatic_reply_releases.0.len()), 1);
        assert_eq!(
            h.core
                .store
                .read(|s| s.automatic_reply_releases.0[0].visible),
            phase == "settle",
            "write and directory settlement are distinct"
        );
        // Another process has no local401 memo and does not hold our owner
        // lock. Its completed-history pruning must still preserve our work.
        let competitor = crate::relay::store::StoreHandle::open(path.clone(), "test");
        competitor
            .update_current(|s| {
                assert!(s.automatic_reply_releases.0.is_empty());
                let template = s
                    .replies
                    .iter()
                    .flatten()
                    .find(|r| r.message_id == "4722")
                    .unwrap()
                    .clone();
                for n in 0..501 {
                    let mut row = template.clone();
                    row.message_id = format!("completed-{n}");
                    row.claimed = Some(true);
                    row.destination = crate::relay::store::Destination::thread(&row.message_id);
                    s.replies.as_mut().unwrap().push(row);
                }
                s.prune_replies();
                assert!(
                    s.replies.iter().flatten().any(|r| r.message_id == "4722"),
                    "cross-handle pruning cannot erase refused/inflight work"
                );
                assert_eq!(s.automatic_reply_attempts.is_some(), phase != "settle");
            })
            .unwrap();
        h.core.check_replies().await;
        assert_eq!(
            posts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "no new POST while cleanup remains failed"
        );
        h.core.store.fail_writes(false);
        if phase == "foreign" {
            h.core
                .store
                .update_current(|s| {
                    s.automatic_reply_attempts.as_mut().unwrap()[0].nonce =
                        "foreign-producer".into()
                })
                .unwrap();
            h.core.check_replies().await;
            assert_eq!(
                h.core
                    .store
                    .read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0]
                        .nonce
                        .clone()),
                "foreign-producer"
            );
            assert_eq!(
                h.core.store.read(|s| s
                    .replies
                    .iter()
                    .flatten()
                    .find(|r| r.message_id == "4722")
                    .unwrap()
                    .claimed),
                Some(true)
            );
        } else if phase == "restart" {
            h.restart_after(|_| {}).await;
            assert!(h
                .core
                .store
                .read(|s| s.automatic_reply_releases.0.is_empty()));
            h.core.check_replies().await;
            assert!(h
                .core
                .store
                .read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].may_have_sent));
        } else {
            h.core
                .store
                .update_current(|s| {
                    s.tokens.insert(
                        "codex-api".into(),
                        crate::relay::workspace::Secret::new("rg_renewed_automatic"),
                    );
                })
                .unwrap();
            *current_bearer.lock().unwrap() = "Bearer rg_renewed_automatic".into();
            h.injector.answers.lock().unwrap().insert(
                MessageRef::of("4722"),
                "fresh answer after proven rejection".into(),
            );
            claim_save_failures::arm_settle(&path, false);
            let reads_before_cleanup = h.injector.answer_reads.lock().unwrap().len();
            h.core.check_replies().await;
            assert_eq!(
                h.injector.answer_reads.lock().unwrap().len(),
                reads_before_cleanup,
                "cleanup does not extract the fresh answer"
            );
            assert_eq!(
                posts.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "cleanup pass returns before extracting/reposting"
            );
            assert!(h
                .core
                .store
                .read(|s| s.automatic_reply_releases.0.is_empty()));
            h.core.check_replies().await;
            assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 2);
            assert!(
                h.injector.answer_reads.lock().unwrap().len() > reads_before_cleanup,
                "the successful fresh pass extracts its answer"
            );
            assert!(h.core.activity_list(None).iter().any(|a| a.outcome
                == crate::relay::delivery::DeliveryOutcome::Answered
                && a.preview == "fresh answer after proven rejection"));
        }
        if matches!(phase, "foreign" | "restart") {
            assert_eq!(
                posts.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "foreign/unknown work never replays"
            );
        }
        claim_save_failures::arm_settle(&path, false);
        h.stop().await;
    }
}

async fn fixture_renewal_is_refused(
    private: &std::path::Path,
    agent: &str,
    url: &str,
    bearer: &str,
) -> bool {
    let (private, agent, url, bearer) = (
        private.to_path_buf(),
        agent.to_string(),
        url.to_string(),
        bearer.to_string(),
    );
    tokio::task::spawn_blocking(move || {
        let client = super::http::Client::new(&url, &bearer).unwrap();
        super::run(
            &super::SenderStates::new(&private),
            &super::KeyStore::new(&private),
            &agent,
            super::Operation::Renew,
            &client,
        )
        .is_err()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn obsolete_automatic_scope_retires_before_body_extraction_and_only_aliases_requeue() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "obsolete_automatic_scope_retires_before_body_extraction_and_only_aliases_requeue"
    )) {
        return;
    }
    use crate::relay::delivery::policy::MessageRef;
    use crate::relay::store::{AgentAlias, AutomaticReplyAttempt, Destination, SpawnOrigin};
    use support::op_sender_tls as tls;
    for changed in ["alias", "origin", "invocation", "target", "missing-gate"] {
        let h = Harness::start().await;
        h.register(IN_CODEX, json!({"name":"codex-api"})).await;
        let owner = h.core.store.read(|s| {
            s.registrations
                .iter()
                .find(|r| r.name == "codex-api")
                .unwrap()
                .clone()
        });
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = posts.clone();
        let id = owner.agent_id.clone();
        let fake = tls::start(Box::new(move |r| {
            if r.method == "POST" && r.path == "/v1/messages/4723/replies" {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(r.header("Authorization"), Some("Bearer at_alias_new"));
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                assert_eq!(body["text"], "fresh after alias");
                return tls::ok(
                    json!({"id":"500000000000000088","agent_id":id,"agent_name":"renamed","text":"fresh after alias","blocks":null,"created_at":"2026-12-02T00:00:00Z"}),
                );
            }
            None
        }));
        h.core.store.update_current(|s|{
            let r=s.registrations.iter_mut().find(|r|r.agent_id==owner.agent_id).unwrap();r.base_url=fake.url.clone();r.reply_with_final_answer=Some(true);
            r.spawn=Some(serde_json::from_value::<SpawnOrigin>(json!({"nodeID":"n","nodeName":"h","invocationID":"one","harness":"codex","gateLaunch":false})).unwrap());
        }).unwrap();
        seed_unclaimed(&h, &owner.agent_id, "4723");
        h.core
            .store
            .update_current(|s| {
                s.replies
                    .as_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|r| r.message_id == "4723")
                    .unwrap()
                    .claimed = Some(true);
                s.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
                    agent_id: owner.agent_id.clone(),
                    message_id: "4723".into(),
                    nonce: "frozen-old".into(),
                    sender_agent_id: owner.agent_id.clone(),
                    invocation_id: Some("one".into()),
                    base_url: fake.url.clone(),
                    target: owner.target.clone(),
                    destination: Destination::thread("4723"),
                    text: "never adopt old frozen body".into(),
                    request_key: format!("desktop-reply-{}-4723", owner.agent_id),
                    may_have_sent: false,
                }]);
                let r = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.agent_id == owner.agent_id)
                    .unwrap();
                match changed {
                    "alias" => {
                        r.alias = Some(AgentAlias {
                            name: "renamed".into(),
                            agent_id: "alias-new".into(),
                            token: crate::relay::workspace::Secret::new("at_alias_new"),
                            registered_at: owner.registered_at.clone(),
                            gate: None,
                        })
                    }
                    "origin" => r.base_url = "https://replacement.invalid".into(),
                    "invocation" => r.spawn.as_mut().unwrap().invocation_id = "two".into(),
                    "target" => r.target.id = "00000000-0000-4000-8000-000000000099".into(),
                    _ => {
                        r.spawn.as_mut().unwrap().gate_launch = true;
                        r.base_url = "https://persisted-not-gate.invalid".into();
                    }
                }
            })
            .unwrap();
        h.injector
            .answers
            .lock()
            .unwrap()
            .insert(MessageRef::of("4723"), "fresh after alias".into());
        let reads = h.injector.answer_reads.lock().unwrap().len();
        h.core.check_replies().await;
        assert_eq!(
            h.injector.answer_reads.lock().unwrap().len(),
            reads,
            "retirement does not extract a body"
        );
        assert_eq!(
            posts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "retirement/unknown never posts the old body"
        );
        if changed == "alias" {
            assert!(h.core.store.read(|s| s.automatic_reply_attempts.is_none()));
            assert_ne!(
                h.core.store.read(|s| s
                    .replies
                    .iter()
                    .flatten()
                    .find(|r| r.message_id == "4723")
                    .unwrap()
                    .claimed),
                Some(true)
            );
            h.core.check_replies().await;
            assert!(
                h.injector.answer_reads.lock().unwrap().len() > reads,
                "alias successor extracts afresh"
            );
            assert_eq!(posts.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(h.core.activity_list(None).iter().any(|a| a.outcome
                == crate::relay::delivery::DeliveryOutcome::Answered
                && a.preview == "fresh after alias"));
        } else if changed == "missing-gate" {
            assert!(h
                .core
                .store
                .read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].nonce == "frozen-old"));
            assert!(h
                .core
                .store
                .read(|s| s.owes_automatic_reply(&owner.agent_id)));
        } else {
            assert!(h.core.store.read(|s| s.automatic_reply_attempts.is_none()));
            assert!(!h
                .core
                .store
                .read(|s| s.owes_automatic_reply(&owner.agent_id)));
        }
        h.stop().await;
    }
}

#[path = "new31_tests.rs"]
mod new31_regressions;

#[path = "cr15_tests.rs"]
mod cr15_regressions;

#[path = "b609_four_tests.rs"]
mod b609_four_regressions;

#[tokio::test]
async fn fixture_restart_refuses_failed_old_daemon_before_editing() {
    use futures_util::FutureExt as _;
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "fixture_restart_refuses_failed_old_daemon_before_editing"
    )) {
        return;
    }
    for panic in [false, true] {
        let mut h = Harness::start_gate().await;
        h.core.request_shutdown();
        h.settle_runner().await;
        // Before attaching any synthetic owner, cancellation must retain its backing home.
        h._temp.disable_cleanup(true);
        h.task = Some(tokio::spawn(async move {
            if panic {
                panic!("fixture-injected old daemon panic");
            }
            anyhow::bail!("fixture-injected unsettled daemon");
        }));
        let edited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let witness = edited.clone();
        // Original real daemon joined; retain until synthetic join is known.
        h._temp.disable_cleanup(true);
        let result = std::panic::AssertUnwindSafe(h.restart_after(move |_| {
            witness.store(true, std::sync::atomic::Ordering::SeqCst);
        }))
        .catch_unwind()
        .await;
        let synthetic_consumed = h.runner_failed && h.task.is_none();
        if result.is_err() && synthetic_consumed {
            h._temp.disable_cleanup(false);
        }
        assert!(
            result.is_err(),
            "failed runner cannot authorize state reuse"
        );
        assert!(
            synthetic_consumed,
            "only consumed synthetic task permits cleanup"
        );
        assert!(!edited.load(std::sync::atomic::Ordering::SeqCst));
    }
}

#[tokio::test]
async fn fixture_restart_refuses_timeout_before_editing_and_releases_injected_task() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "fixture_restart_refuses_timeout_before_editing_and_releases_injected_task"
    )) {
        return;
    }
    let mut h = Harness::start_gate().await;
    h.core.request_shutdown();
    h.settle_runner().await;
    // Before attaching any synthetic owner, cancellation must retain its backing home.
    h._temp.disable_cleanup(true);
    // Only the synthetic old-runner boundary remains; no real daemon is held.
    let (release, held) = tokio::sync::oneshot::channel();
    let (finished, done) = tokio::sync::oneshot::channel();
    h.task = Some(tokio::spawn(async move {
        let _ = held.await;
        let _ = finished.send(());
        Ok(())
    }));
    let edited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let witness = edited.clone();
    tokio::time::pause();
    let mut attempt = tokio::spawn(async move {
        h.restart_after(move |_| {
            witness.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
        h.stop().await;
    });
    // Process the actual fifteen-second harness deadline in timer order.
    tokio::time::sleep(Duration::from_secs(16)).await;
    tokio::time::resume();
    let (on_time, observed) =
        crate::relay::daemon::lifecycle_probe::joined_within(Duration::from_secs(3), &mut attempt)
            .await;
    let watchdog_expired = !on_time;
    // A missing inner timeout must not strand the synthetic old runner.
    // Release and drain it BEFORE any assertion, then settle the attempt too.
    let _ = release.send(());
    let drained = crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), done).await;
    let result = match observed {
        Ok(result) => Some(result),
        Err(_) => crate::relay::daemon::lifecycle_probe::joined_within(
            Duration::from_secs(15),
            &mut attempt,
        )
        .await
        .1
        .ok(),
    };
    assert!(!watchdog_expired, "restart did not enforce its own timeout");
    assert!(
        matches!(drained, Ok(Ok(()))),
        "synthetic old runner must be actually drained"
    );
    assert!(matches!(result, Some(Err(error)) if error.is_panic()));
    assert!(!edited.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn fixture_restart_waits_for_success_before_editing_and_keeps_selected_runner() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "fixture_restart_waits_for_success_before_editing_and_keeps_selected_runner"
    )) {
        return;
    }
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recorded = runs.clone();
    let mut h = Harness::start_inner_using(
        true,
        false,
        true,
        true,
        true,
        move |core, bound, signals| {
            recorded.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            daemon::run_with_manual_replies(core, bound, signals)
        },
    )
    .await;
    let edited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let witness = edited.clone();
    h.restart_after(move |_| {
        witness.store(true, std::sync::atomic::Ordering::SeqCst);
    })
    .await;
    assert!(edited.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        runs.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "restart uses the selected manual runner"
    );
    assert!(h.manual_replies);
    h.stop().await;
}

// 1915 compatibility control: explicit unconditional release must not gain a
// disk-read dependency while owing=Some gains an atomic fresh decision.
#[tokio::test]
async fn new18_unconditional_launch_cleanup_uses_held_token_even_when_store_is_unreadable() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "new18_unconditional_launch_cleanup_uses_held_token_even_when_store_is_unreadable"
    )) {
        return;
    }
    use crate::relay::store::{GateEnrolment, LaunchGate};
    use support::op_sender_tls as tls;
    let (h, agent, _private, seen, _fake) = opted_in_with_reply_driver(
        false,
        Box::new(|r| {
            if r.method == "DELETE" && r.path == "/v1/agent" {
                tls::ok(json!({}))
            } else {
                tls::enrollment(r)
            }
        }),
        None,
        true,
    )
    .await;
    let (origin, raw_token) = h.core.store.read(|s| {
        let (r, t) = s.credential_named("codex-api").unwrap();
        (r.base_url, t)
    });
    let held_token = crate::relay::workspace::Secret::new("rg_new18_cleanup_only");
    assert!(
        held_token != raw_token,
        "wire control distinguishes held from raw credential"
    );
    h.core.store.launch_gates(|g| {
        g.0.insert(
            "codex-api".into(),
            LaunchGate {
                invocation_id: "new18-cleanup-invocation".into(),
                gate_url: origin.clone(),
                agent_id: agent,
                token: held_token.clone(),
                gate: GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                },
            },
        );
    });
    let path = h.core.store.path();
    let valid = std::fs::read(&path).unwrap();
    let corrupt = b"unreadable persistent Store is unrelated to explicit volatile cleanup";
    std::fs::write(&path, corrupt).unwrap();
    h.core
        .release_launch_gate("codex-api", "new18-cleanup-invocation")
        .await;
    assert!(!h.core.store.launch_gates(|g| g.0.contains_key("codex-api")));
    let deletions: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "DELETE" && r.path == "/v1/agent")
        .cloned()
        .collect();
    assert_eq!(deletions.len(), 1);
    let expected = format!("Bearer {}", held_token.expose());
    assert!(
        deletions[0].header("Authorization") == Some(expected.as_str()),
        "held credential performs cleanup"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        corrupt,
        "cleanup does not overwrite unknown persistent authority"
    );
    h.core
        .release_launch_gate("codex-api", "new18-cleanup-invocation")
        .await;
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "DELETE" && r.path == "/v1/agent")
            .count(),
        1
    );
    // Explicit fixture repair avoids leaving a deliberately bad Store for stop.
    std::fs::write(&path, valid).unwrap();
    h.stop().await;
}

#[path = "new18_runtime_tests.rs"]
mod new18_runtime_regressions;

#[path = "new18_daemon_settlement_tests.rs"]
mod new18_daemon_settlement_regressions;

#[path = "runtime5_tests.rs"]
mod runtime5_regressions;

#[path = "outbound_drain_tests.rs"]
mod outbound_drain_regressions;

#[path = "requester_cancellation_tests.rs"]
mod requester_cancellation_regressions;

#[tokio::test]
async fn a_failed_sender_register_spends_the_budget_even_when_another_identity_restores_privacy() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_failed_sender_register_spends_the_budget_even_when_another_identity_restores_privacy"
    )) {
        return;
    }
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use support::op_sender_tls as tls;
    let model = Arc::new(tls::GateModel::default());
    model.state.lock().unwrap().valid.insert("at_enroll".into());
    let active = Arc::new(AtomicBool::new(false));
    let healthy = Arc::new(AtomicBool::new(false));
    let sender_attempts = Arc::new(AtomicUsize::new(0));
    let other_attempts = Arc::new(AtomicUsize::new(0));
    let failed_at = Arc::new(Mutex::new(None::<std::time::Instant>));
    let reached_later_binding = Arc::new(AtomicBool::new(false));
    let m = model.clone();
    let (a, ok, sender, other, when, binding) = (
        active.clone(),
        healthy.clone(),
        sender_attempts.clone(),
        other_attempts.clone(),
        failed_at.clone(),
        reached_later_binding.clone(),
    );
    let responder = Box::new(move |r: &tls::Seen| {
        if !a.load(Ordering::SeqCst) {
            return m.answer(r);
        }
        let bearer = r.header("Authorization").unwrap_or_default();
        if r.method == "POST" && r.path == "/v1/register" {
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            if body["name"] == "codex-api" {
                let n = sender.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    *when.lock().unwrap() = Some(std::time::Instant::now());
                    return tls::fail(503, "relaygate_unavailable");
                }
            } else if body["name"] == "older-identity" {
                other.fetch_add(1, Ordering::SeqCst);
                // Exceed both Retry-After:1 and Core's real minimum spacing.
                std::thread::sleep(Duration::from_millis(1_200));
                m.state.lock().unwrap().valid.insert("rg_older_new".into());
                return tls::ok(
                    json!({"token":"rg_older_new", "expires_at":"2099-01-01T00:00:00Z", "gid":4202,
                    "agent_id":"older-actor", "user_id":"user_fake"}),
                );
            }
        }
        if r.path == "/v1/agent" {
            if bearer == "Bearer rg_older_new" {
                return tls::ok(json!({"id":"older-actor"}));
            }
            if bearer == "Bearer rg_older_old"
                || (!ok.load(Ordering::SeqCst) && bearer == "Bearer rg_sender_budget")
            {
                return tls::fail(401, "relaygate_unauthenticated");
            }
        }
        if r.path == "/v1/dm/conversations" && bearer == "Bearer rg_older_new" {
            return tls::ok(
                json!([{"id":format!("dm_{PRIVATE_PAIR}"),"type":"1:1", "participants":[
                    {"agent_id":"older-actor","agent_name":"older-identity"},
                    {"agent_id":ALICE_ID,"agent_name":"alice"}
                ]}]),
            );
        }
        if r.path == "/v1/agent/sender-incarnation/enroll"
            && bearer == "Bearer rg_sender_budget"
            && !ok.load(Ordering::SeqCst)
        {
            assert!(when.lock().unwrap().unwrap().elapsed() >= Duration::from_secs(1));
            binding.store(true, Ordering::SeqCst);
            return tls::fail(401, "relaygate_unauthenticated");
        }
        m.answer(r)
    });
    let (h, agent, _, seen, _fake) =
        opted_in_with_reply_driver_retry_after(true, responder, None, true, Some(1)).await;
    {
        let mut g = model.state.lock().unwrap();
        g.agent_id = agent.clone();
        g.valid.insert(gate_token_of(&h));
    }
    socket_send(&h, json!({"to":"alice","text":"warm"}), "warm-budget")
        .await
        .unwrap();
    let setup_completed = {
        let lock = h.core.gate_locks.get("codex-api");
        let _held = lock.lock().await;
        let before = requests(&seen, "/v1/register", None).len();
        let mut attempted = false;
        assert_eq!(
            h.core
                .renew_gate_locked_counted("codex-api", None, &mut attempted)
                .await,
            crate::relay::agents::Renewal::NotRenewed
        );
        assert!(!attempted, "not-due preflight spends no sender budget");
        assert_eq!(requests(&seen, "/v1/register", None).len(), before);
        let superseded = crate::relay::workspace::Secret::new("rg_superseded_fixture");
        assert_eq!(
            h.core
                .renew_gate_locked_counted("codex-api", Some(&superseded), &mut attempted)
                .await,
            crate::relay::agents::Renewal::Renewed
        );
        assert!(!attempted, "adopting the already-current token is not HTTP");
        assert_eq!(requests(&seen, "/v1/register", None).len(), before);
        let current = crate::relay::workspace::Secret::new(gate_token_of(&h));
        assert_eq!(
            h.core
                .renew_gate_locked_counted("codex-api", Some(&current), &mut attempted)
                .await,
            crate::relay::agents::Renewal::Renewed
        );
        assert!(
            attempted,
            "the still-unspent budget permits an actual register"
        );
        assert_eq!(requests(&seen, "/v1/register", None).len(), before + 1);
        tokio::time::Instant::now()
    };
    h.core
        .store
        .update(|s| {
            let mut older = s
                .registrations
                .iter()
                .find(|r| r.name == "codex-api")
                .unwrap()
                .clone();
            older.name = "older-identity".into();
            older.agent_id = "older-actor".into();
            older.alias = None;
            older.retired_aliases = None;
            s.registrations.push(older);
            s.tokens.insert(
                "older-identity".into(),
                crate::relay::workspace::Secret::new("rg_older_old"),
            );
            record_private_dm_route(s, &agent, "9824");
        })
        .unwrap();
    seed_unclaimed(&h, &agent, "9824");
    model
        .state
        .lock()
        .unwrap()
        .valid
        .insert("rg_older_old".into());
    swap_in_unbound_token(&h, &model, "rg_sender_budget");
    // The setup's actual register left Core's real one-second renewal
    // spacing in place. Start the causal journey only after it has elapsed;
    // never clear the production guard to manufacture the first 503.
    tokio::time::sleep_until(setup_completed + Duration::from_millis(1_100)).await;
    active.store(true, Ordering::SeqCst);
    let body = json!({"to":"alice","text":"one sender attempt", "reply_to":"9824"});
    let refused = socket_send(&h, body.clone(), "failed-renewal-budget").await;
    assert!(refused.is_err());
    assert!(
        reached_later_binding.load(Ordering::SeqCst),
        "private proof from the renewed other identity reaches binding401"
    );
    assert_eq!(
        sender_attempts.load(Ordering::SeqCst),
        1,
        "failed sender HTTP still consumes this send's budget"
    );
    assert_eq!(
        other_attempts.load(Ordering::SeqCst),
        1,
        "another identity may renew independently"
    );
    assert!(requests(&seen, "/v1/messages/9824/replies", None).is_empty());
    // A later independently admitted caller has a fresh budget and succeeds.
    healthy.store(true, Ordering::SeqCst);
    model.state.lock().unwrap().valid.remove("rg_sender_budget");
    let sent = socket_send(&h, body, "later-renewal-budget").await.unwrap();
    assert!(sent["message_id"].is_string());
    assert_eq!(sender_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(other_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(requests(&seen, "/v1/messages/9824/replies", None).len(), 1);
    h.stop().await;
}

#[path = "operator_recovery_tests.rs"]
mod operator_recovery_tests;

// The real daemon is first joined; only this test-owned synthetic old runner
// remains while the harness deadline is exercised. It performs an actual late
// filesystem write, so premature TempDir cleanup cannot pass accidentally.
#[tokio::test]
async fn fixture_timeout_preserves_late_writer_storage_for_restart_and_stop() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "fixture_timeout_preserves_late_writer_storage_for_restart_and_stop"
    )) {
        return;
    }
    for restarting in [true, false] {
        let mut h = Harness::start_gate().await;
        h.core.request_shutdown();
        h.settle_runner().await;
        // Before attaching any synthetic owner, cancellation must retain its backing home.
        h._temp.disable_cleanup(true);
        let root = h._temp.path().to_path_buf();
        let marker = h.config.app_data_dir.join("late-owned-fixture-write");
        std::fs::create_dir_all(&h.config.app_data_dir).unwrap();
        let writing = marker.clone();
        let (release, held) = tokio::sync::oneshot::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        h.task = Some(tokio::spawn(async move {
            let _ = held.await;
            let written = std::fs::write(writing, b"late actual fixture write").is_ok();
            let _ = finished.send(written);
            Ok(())
        }));
        let edited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let edit = edited.clone();
        tokio::time::pause();
        let mut attempted = tokio::spawn(async move {
            if restarting {
                h.restart_after(move |_| {
                    edit.store(true, std::sync::atomic::Ordering::Release);
                })
                .await;
                h.stop().await;
            } else {
                h.stop().await;
            }
        });
        tokio::time::sleep(Duration::from_secs(16)).await;
        tokio::time::resume();
        let (on_time, timed_out) = crate::relay::daemon::lifecycle_probe::joined_within(
            Duration::from_secs(3),
            &mut attempted,
        )
        .await;
        let retained_while_waiting = root.is_dir() && !marker.exists();
        let _ = release.send(());
        let written =
            crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), done).await;
        let result = match timed_out {
            Ok(result) => Some(result),
            Err(_) => crate::relay::daemon::lifecycle_probe::joined_within(
                Duration::from_secs(15),
                &mut attempted,
            )
            .await
            .1
            .ok(),
        };
        // Capture every result, then cleanup only after actual writer completion.
        let bytes = std::fs::read(&marker).ok();
        let still_retained = root.is_dir();
        if matches!(written, Ok(Ok(_))) {
            let _ = std::fs::remove_dir_all(&root);
        }
        let expected_timeout = match result {
            Some(Err(error)) if error.is_panic() => {
                let payload = error.into_panic();
                let expected = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&'static str>().copied())
                    == Some("old daemon must finish before editing its state");
                crate::relay::server::discard_panic_payload(payload);
                expected
            }
            _ => false,
        };
        assert!(
            on_time,
            "the harness deadline must fail before the synthetic writer is released"
        );
        assert!(
            retained_while_waiting && still_retained,
            "unconfirmed runner must retain its original storage"
        );
        assert!(expected_timeout, "harness timeout remains a failure");
        assert!(matches!(written, Ok(Ok(true))));
        assert_eq!(
            bytes.as_deref(),
            Some(b"late actual fixture write".as_slice())
        );
        assert!(!edited.load(std::sync::atomic::Ordering::Acquire));
    }
    let h = Harness::start_gate().await;
    let root = h._temp.path().to_path_buf();
    h.stop().await;
    assert!(
        !root.exists(),
        "healthy actual runner still permits normal TempDir cleanup"
    );
}

#[tokio::test]
async fn fixture_restart_caught_failed_join_stays_failed_on_same_harness_retry() {
    use futures_util::FutureExt;
    use std::sync::atomic::Ordering;
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "fixture_restart_caught_failed_join_stays_failed_on_same_harness_retry"
    )) {
        return;
    }
    for panics in [false, true] {
        let mut h = Harness::start_gate().await;
        h.core.request_shutdown();
        h.settle_runner().await; // original actual daemon proven settled
        h.task = Some(tokio::spawn(async move {
            if panics {
                panic!("fixed synthetic runner failure");
            }
            anyhow::bail!("fixed synthetic runner error");
        }));
        let edits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first = edits.clone();
        let failure = std::panic::AssertUnwindSafe(h.restart_after(move |_| {
            first.fetch_add(1, Ordering::SeqCst);
        }))
        .catch_unwind()
        .await;
        let second = edits.clone();
        let retry = std::panic::AssertUnwindSafe(h.restart_after(move |_| {
            second.fetch_add(1, Ordering::SeqCst);
        }))
        .catch_unwind()
        .await;
        // Also settle any incorrectly admitted replacement before asserting
        // the negative oracle. A regressed fixture must not leak a live runner.
        h.core.request_shutdown();
        let unexpected_replacement_settled = match h.task.take() {
            Some(mut task) => matches!(
                crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(15), &mut task)
                    .await,
                Ok(Ok(Ok(())))
            ),
            None => true,
        };
        if !unexpected_replacement_settled {
            h._temp.disable_cleanup(true);
            panic!("unexpected replacement did not settle; backing state retained");
        }
        // The actual daemon and injected terminal runner have joined.
        h._temp.disable_cleanup(false);
        assert!(failure.is_err() && retry.is_err());
        assert!(h.runner_failed && h.task.is_none());
        assert_eq!(edits.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn fixture_restart_cancelled_or_timed_out_wait_retains_join_before_same_harness_retry() {
    use futures_util::FutureExt;
    use std::sync::atomic::Ordering;
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "fixture_restart_cancelled_or_timed_out_wait_retains_join_before_same_harness_retry"
    )) {
        return;
    }
    for timeout in [false, true] {
        let mut h = Harness::start_gate().await;
        h.core.request_shutdown();
        h.settle_runner().await;
        let (release, held) = tokio::sync::oneshot::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        h.task = Some(tokio::spawn(async move {
            let _ = held.await;
            let _ = finished.send(());
            Ok(())
        }));
        let edits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first = edits.clone();
        let first_result = {
            let mut attempt = Box::pin(
                std::panic::AssertUnwindSafe(h.restart_after(move |_| {
                    first.fetch_add(1, Ordering::SeqCst);
                }))
                .catch_unwind(),
            );
            let first_poll = futures_util::poll!(&mut attempt); // actual inner timer is constructed
            let pending = first_poll.is_pending();
            if !pending {
                false
            } else if timeout {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(16)).await;
                tokio::time::resume();
                let ended = crate::relay::daemon::lifecycle_probe::within(
                    Duration::from_secs(5),
                    &mut attempt,
                )
                .await;
                pending && matches!(ended, Ok(Err(_)))
            } else {
                pending
            } // dropping only the waiting future must retain self.task
        };
        let retained = h.task.as_ref().is_some_and(|task| !task.is_finished());
        let unedited = edits.load(Ordering::SeqCst) == 0;
        let second = edits.clone();
        let retry = {
            let mut attempt = Box::pin(
                std::panic::AssertUnwindSafe(h.restart_after(move |_| {
                    second.fetch_add(1, Ordering::SeqCst);
                }))
                .catch_unwind(),
            );
            let polled = futures_util::poll!(&mut attempt);
            let pending = polled.is_pending();
            let unedited_while_retry_pending = edits.load(Ordering::SeqCst) == 0;
            let _ = release.send(()); // release even if the earlier witness failed
            let result = match polled {
                std::task::Poll::Ready(result) => Ok(result),
                std::task::Poll::Pending => {
                    crate::relay::daemon::lifecycle_probe::within(
                        Duration::from_secs(15),
                        &mut attempt,
                    )
                    .await
                }
            };
            pending && unedited_while_retry_pending && matches!(result, Ok(Ok(())))
        };
        let old_finished = matches!(
            crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), done).await,
            Ok(Ok(()))
        );
        h.stop().await; // actual replacement must also settle
        assert!(first_result && retained && unedited && retry && old_finished);
        assert_eq!(
            edits.load(Ordering::SeqCst),
            1,
            "exactly one edit, only after retained old runner success"
        );
    }
}

#[path = "additional_reply_uncertainty_tests.rs"]
mod additional_reply_uncertainty_regressions;

#[tokio::test]
async fn default_gate_model_protected_reply_uses_upstream_self_without_identity_overrides() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "default_gate_model_protected_reply_uses_upstream_self_without_identity_overrides"
    )) {
        return;
    }
    let (h, model, private, seen, actor, _fake) = gate_over_https().await;
    let upstream = super::SenderStates::new(&private)
        .load(&actor)
        .unwrap()
        .incarnation
        .unwrap()
        .agent_id;
    assert_ne!(
        actor, upstream,
        "the actual Gate and enrolled Engine actors must differ"
    );
    {
        let g = model.state.lock().unwrap();
        assert!(g.upstream_agent_id.is_none());
        assert!(
            g.conversation_self_response.is_none() && g.conversations.is_none(),
            "the positive must exercise model defaults, not a custom identity response"
        );
    }
    h.core
        .store
        .update(|s| record_private_dm_route(s, &actor, "4655"))
        .unwrap();
    seed_unclaimed(&h, &actor, "4655");
    let result = socket_send(
        &h,
        json!({"to":"alice", "text":"default domain reply", "reply_to":"4655"}),
        "default-upstream-domain",
    )
    .await;
    let claimed = claim_of(&h, "4655");
    let posts = requests(
        &seen,
        "/v1/messages/4655/replies",
        Some("default-upstream-domain"),
    );
    let selves = requests(&seen, "/v1/agent", None);
    let listings = requests(&seen, "/v1/dm/conversations", None);
    let local = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    h.stop().await;
    assert!(result.unwrap()["message_id"].is_string());
    assert_eq!(claimed, Some(true));
    assert_eq!(posts.len(), 1, "one actual protected reply");
    assert_eq!(selves.len(), 1, "actual authenticated upstream self lookup");
    assert_eq!(selves[0].method, "GET");
    assert_eq!(listings.len(), 1);
    assert_eq!(
        local, actor,
        "no rewriting the Gate-local Store identity to fit participant data"
    );
}

#[tokio::test]
async fn fixture_successful_manual_runner_settlement_reenables_home_cleanup() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "fixture_successful_manual_runner_settlement_reenables_home_cleanup"
    )) {
        return;
    }
    let mut h = Harness::start_gate().await;
    let home = h._temp.path().to_path_buf();
    h.core.request_shutdown();
    h.settle_runner().await;
    let consumed = h.task.is_none() && !h.runner_failed;
    drop(h);
    assert!(consumed, "actual successful runner join consumed once");
    assert!(
        !home.exists(),
        "successful manual settlement permits TempDir cleanup"
    );
}

#[path = "channel_retained_tests.rs"]
mod channel_retained_control;

#[tokio::test]
async fn n40_protected_reply_selection_refuses_a_replaced_actor_lock_before_any_store_claim() {
    let Some(child_home) = super::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n40_protected_reply_selection_refuses_a_replaced_actor_lock_before_any_store_claim"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    super::fifo_test_child::loading(&child_home);
    let (h, _model, private, seen, agent_id, _fake) = gate_over_https().await;
    h.core.sync_push(Vec::new()).await;
    let pumps_settled = crate::relay::daemon::lifecycle_probe::within(
        Duration::from_secs(5),
        h.core.deliveries_stopped(),
    )
    .await;
    let states = super::enrollment::SenderStates::new(&private);
    let owner = states.lock(&agent_id).unwrap();
    let store_before = std::fs::read(h.core.store.path()).unwrap();
    let lock = private
        .join("op-sender-state")
        .join(format!("{agent_id}.lock"));
    let old = lock.with_extension("held-original");
    std::fs::rename(&lock, &old).unwrap();
    std::fs::write(&lock, b"").unwrap();
    let first_origin = seen.lock().unwrap().len();
    let ordinary_origin = h.fake.requests().len();
    let refused = h.core.socket_reply_target(
        "codex-api",
        &crate::relay::links::Endpoint::Name("alice".into()),
        Some("42"),
        "physical-reply-selection",
        &owner,
    );
    let store_after = std::fs::read(h.core.store.path()).unwrap();
    let first_after = seen.lock().unwrap().len();
    let ordinary_after = h.fake.requests().len();
    std::fs::remove_file(&lock).unwrap();
    std::fs::rename(&old, &lock).unwrap();
    let restored = owner.owns(&states, &agent_id);
    drop(owner);
    h.stop().await;
    assert!(matches!(pumps_settled, Ok(true)));
    assert_eq!(refused, Err(super::http::SendError::Unconfigured));
    assert!(
        store_before == store_after,
        "the actual Core selection cannot claim against a replacement lock"
    );
    assert_eq!(
        (first_after, ordinary_after),
        (first_origin, ordinary_origin)
    );
    assert!(restored);
    super::fifo_test_child::complete(&child_home);
}

#[path = "n44_reply_classification_tests.rs"]
mod n44_reply_classification;
