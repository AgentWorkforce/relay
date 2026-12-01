//! OP sender v3 over HTTP: the Engine enrollment routes, protected DM and
//! DM-thread reply sends, and the outcome lookup after a lost answer.
//!
//! Opt-in and unwired: nothing in the running core builds a `Client` yet.
//! Every call authenticates with the actor's existing bearer (direct, or
//! the Gate's agent token); the proof headers ride beside it.

use super::enrollment::{
    Challenge, ChallengeRequest, EnrollRequest, EnrollmentTransport, Incarnation, TransportError,
};
use super::{check_path, Intent, KeyStore, ProofError, INCARNATION_HEADER, PROOF_HEADER};
use serde_json::Value;
use std::time::Duration;

/// One actor's authenticated path to the Engine (or the Gate in front of it).
pub struct Client {
    base_url: String,
    bearer: String,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(base_url: &str, bearer: &str) -> Client {
        Client {
            base_url: base_url.trim_end_matches('/').to_string(),
            bearer: bearer.to_string(),
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(20))
                .redirects(0)
                .build(),
        }
    }

    /// POSTs exact `body` bytes. `Ok` carries the 2xx JSON; `Err` is a
    /// refusal code, or `Unavailable` when no answer came.
    fn post(
        &self,
        path: &str,
        body: &[u8],
        headers: &[(&str, &str)],
    ) -> Result<Value, TransportError> {
        let mut request = self
            .agent
            .post(&format!("{}{path}", self.base_url))
            .set("Authorization", &format!("Bearer {}", self.bearer))
            .set("Content-Type", "application/json");
        for (name, value) in headers {
            request = request.set(name, value);
        }
        match request.send_bytes(body) {
            Ok(response) => response
                .into_json::<Value>()
                .map_err(|_| TransportError::Unavailable),
            Err(ureq::Error::Status(status, response)) => {
                let code = response
                    .into_json::<Value>()
                    .ok()
                    .and_then(|v| {
                        v.get("error")
                            .and_then(|e| e.get("code").or(Some(e)))
                            .or_else(|| v.get("code"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| format!("http_{status}"));
                if status == 503 || code == "sender_incarnation_unavailable" {
                    return Err(TransportError::Unavailable);
                }
                if code == "sender_challenge_expired" {
                    return Err(TransportError::ChallengeExpired);
                }
                Err(TransportError::Refused(code))
            }
            Err(ureq::Error::Transport(_)) => Err(TransportError::Unavailable),
        }
    }

    fn post_json(&self, path: &str, body: &impl serde::Serialize) -> Result<Value, TransportError> {
        let bytes = serde_json::to_vec(body).expect("request always serializes");
        self.post(path, &bytes, &[])
    }
}

fn field(value: &Value, name: &str) -> Result<String, TransportError> {
    value[name]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| TransportError::Refused("malformed_response".into()))
}

impl EnrollmentTransport for Client {
    fn challenge(&self, request: &ChallengeRequest) -> Result<Challenge, TransportError> {
        let reply = self.post_json("/v1/agent/sender-incarnation/challenge", request)?;
        Ok(Challenge {
            challenge_id: field(&reply, "challenge_id")?,
            challenge: field(&reply, "challenge")?,
            workspace_id: field(&reply, "workspace_id")?,
            agent_id: field(&reply, "agent_id")?,
        })
    }

    fn enroll(&self, request: &EnrollRequest) -> Result<Incarnation, TransportError> {
        let reply = self.post_json("/v1/agent/sender-incarnation/enroll", request)?;
        let issued = &reply["sender_incarnation"];
        Ok(Incarnation {
            id: field(issued, "id")?,
            issued_at: field(issued, "issued_at")?,
            workspace_id: field(issued, "workspace_id")?,
            agent_id: field(issued, "agent_id")?,
            approved_enrollment_ref: field(issued, "approved_enrollment_ref")?,
            runtime_public_key: field(issued, "runtime_public_key")?,
        })
    }
}

/// A protected send, built once and frozen: the exact body bytes, the
/// incarnation it was signed under, its Idempotency-Key and both proof
/// headers. Every attempt sends exactly these; nothing is ever re-signed
/// under a newer incarnation.
#[derive(Clone, Debug)]
pub struct ProtectedSend {
    pub path: String,
    pub body: Vec<u8>,
    pub intent: Intent,
    incarnation_header: String,
    proof_header: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    /// The actor has no enrolled incarnation or no runtime key: OP sending
    /// is unconfigured. Ordinary messaging is a separate, unqualified path.
    Unconfigured,
    Proof(ProofError),
    /// The Engine refused (`sender_incarnation_stale`, `…_invalid`,
    /// `idempotency_key_reused`, …). Never retried under another epoch.
    Refused(String),
    /// No answer, and the outcome lookup found no accepted message: the
    /// same frozen request may be sent again.
    NotAccepted,
    /// No answer, and the outcome could not be learned either.
    InDoubt,
    /// The original was accepted and later deleted.
    OriginalUnavailable,
}

impl ProtectedSend {
    /// Freezes a send for `agent` (Core-local id) from its stored
    /// incarnation and key. `body` is serialized here once.
    pub fn build(
        states: &super::SenderStates,
        keys: &KeyStore,
        agent: &str,
        path: &str,
        body: &Value,
        request_key: &str,
    ) -> Result<ProtectedSend, SendError> {
        check_path(path).map_err(SendError::Proof)?;
        let incarnation = states
            .load(agent)
            .map_err(|_| SendError::Unconfigured)?
            .incarnation
            .ok_or(SendError::Unconfigured)?;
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

    /// Sends the frozen request. After a lost answer it asks for the
    /// original's outcome (same incarnation and digest) instead of guessing.
    pub fn send(&self, client: &Client) -> Result<Value, SendError> {
        let headers = [
            ("Idempotency-Key", self.intent.request_key.as_str()),
            (INCARNATION_HEADER, self.incarnation_header.as_str()),
            (PROOF_HEADER, self.proof_header.as_str()),
        ];
        match client.post(&self.path, &self.body, &headers) {
            Ok(receipt) => Ok(receipt),
            Err(TransportError::Refused(code)) => Err(SendError::Refused(code)),
            Err(_) => self.outcome(client),
        }
    }

    /// `POST /v1/agent/sender-incarnation/outcome` for this frozen request.
    pub fn outcome(&self, client: &Client) -> Result<Value, SendError> {
        let lookup = serde_json::json!({
            "request_key": self.intent.request_key,
            "incarnation_id": self.intent.incarnation_id,
            "original_proof_sha256": self.intent.digest(),
        });
        match client.post_json("/v1/agent/sender-incarnation/outcome", &lookup) {
            Ok(reply) => match reply["status"].as_str() {
                Some("accepted") => Ok(reply["outcome"].clone()),
                Some("missing") => Err(SendError::NotAccepted),
                _ => Err(SendError::InDoubt),
            },
            Err(TransportError::Refused(code)) if code == "sender_original_unavailable" => {
                Err(SendError::OriginalUnavailable)
            }
            Err(TransportError::Refused(code)) => Err(SendError::Refused(code)),
            Err(_) => Err(SendError::InDoubt),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::enrollment::{run, Operation, SenderStates};
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    struct Seen {
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    type Responder = Box<dyn Fn(&Seen) -> Option<(u16, String)> + Send>;

    /// A one-connection-at-a-time fake Engine. A responder returning `None`
    /// drops the connection without answering (a lost response).
    fn fake_engine(responder: Responder) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let mut headers = Vec::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((n, v)) = h.split_once(':') {
                        headers.push((n.trim().to_string(), v.trim().to_string()));
                    }
                }
                let length = headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request = Seen {
                    path,
                    headers,
                    body,
                };
                log.lock().unwrap().push(request.clone());
                if let Some((status, json)) = responder(&request) {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                }
            }
        });
        (url, seen)
    }

    /// Answers the enrollment routes like the Engine (echoing key and ref).
    fn enrollment_answer(request: &Seen) -> Option<(u16, String)> {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        match request.path.as_str() {
            "/v1/agent/sender-incarnation/challenge" => Some((
                200,
                r#"{"challenge_id":"ch-1","challenge":"nonce","expires_at":"x","workspace_id":"4242","agent_id":"300000000000000001"}"#.into(),
            )),
            "/v1/agent/sender-incarnation/enroll" => Some((
                200,
                serde_json::json!({"sender_incarnation": {
                    "id": "si_1", "issued_at": "2026-12-01T09:00:00.000Z",
                    "workspace_id": "4242", "agent_id": "300000000000000001",
                    "approved_enrollment_ref": body["approved_enrollment_ref"],
                    "runtime_public_key": body["runtime_public_key"],
                }})
                .to_string(),
            )),
            _ => None,
        }
    }

    fn enrolled(url: &str) -> (tempfile::TempDir, SenderStates, KeyStore, Client) {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::new(folder.path());
        let keys = KeyStore::new(folder.path());
        states
            .set_approved_ref("local-1", Some("enrollment-test"))
            .unwrap();
        let client = Client::new(url, "at_test");
        run(&states, &keys, "local-1", Operation::Enroll, &client).unwrap();
        (folder, states, keys, client)
    }

    #[test]
    fn enrollment_over_http_sends_the_wire_fields_and_stores_the_answer() {
        let (url, seen) = fake_engine(Box::new(enrollment_answer));
        let (_f, states, keys, _client) = enrolled(&url);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].header("Authorization"), Some("Bearer at_test"));
        let challenge: Value = serde_json::from_slice(&seen[0].body).unwrap();
        assert_eq!(challenge["operation"], "enroll");
        assert!(challenge["expected_current_id"].is_null());
        let enroll: Value = serde_json::from_slice(&seen[1].body).unwrap();
        assert_eq!(enroll["challenge_id"], "ch-1");
        assert_eq!(
            enroll["enrollment_request_id"],
            challenge["enrollment_request_id"]
        );
        // The opaque, numeric Engine workspace id is kept as given.
        let incarnation = states.load("local-1").unwrap().incarnation.unwrap();
        assert_eq!(
            (incarnation.id.as_str(), incarnation.workspace_id.as_str()),
            ("si_1", "4242")
        );
        assert!(keys.load("local-1").unwrap().is_some());
    }

    #[test]
    fn a_protected_send_carries_exact_bytes_and_a_proof_over_them() {
        let (url, seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((200, r#"{"message_id":"m_1"}"#.into())),
            _ => enrollment_answer(r),
        }));
        let (_f, states, keys, client) = enrolled(&url);
        let body = serde_json::json!({"to": "worker", "text": "approved dev canary"});
        let send = ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &body, "request-001")
            .unwrap();
        assert_eq!(send.send(&client).unwrap()["message_id"], "m_1");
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
        assert_eq!(proof["workspace_id"], "4242");
        assert_eq!(proof["agent_id"], "300000000000000001");
        assert_eq!(proof["path"], "/v1/dm");
    }

    #[test]
    fn a_lost_answer_asks_for_the_original_outcome_and_never_resigns() {
        let calls = Arc::new(Mutex::new(0));
        let count = calls.clone();
        let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/messages/77/replies" => {
                *count.lock().unwrap() += 1;
                None // the answer is lost
            }
            "/v1/agent/sender-incarnation/outcome" => Some((
                200,
                r#"{"status":"accepted","message_id":"m_9","outcome":{"message_id":"m_9"}}"#.into(),
            )),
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
        assert_eq!(send.send(&client).unwrap()["message_id"], "m_9");
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "the send is not repeated blindly"
        );
        let lookup = seen.lock().unwrap().last().unwrap().clone();
        let lookup: Value = serde_json::from_slice(&lookup.body).unwrap();
        assert_eq!(lookup["incarnation_id"], "si_1");
        assert_eq!(lookup["original_proof_sha256"], send.intent.digest());
        // A retry of the frozen request is byte-identical, never re-signed.
        let again = ProtectedSend::build(
            &states,
            &keys,
            "local-1",
            "/v1/messages/77/replies",
            &body,
            "k-1",
        )
        .unwrap();
        assert_eq!(again.proof_header, send.proof_header);
    }

    #[test]
    fn refusals_are_surfaced_and_unconfigured_actors_cannot_send() {
        let (url, _seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                409,
                r#"{"error":{"code":"sender_incarnation_stale"}}"#.into(),
            )),
            "/v1/agent/sender-incarnation/outcome" => {
                Some((410, r#"{"code":"sender_original_unavailable"}"#.into()))
            }
            _ => enrollment_answer(r),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let body = serde_json::json!({"to": "worker", "text": "x"});
        let send = ProtectedSend::build(&states, &keys, "local-1", "/v1/dm", &body, "k-2").unwrap();
        assert_eq!(
            send.send(&client),
            Err(SendError::Refused("sender_incarnation_stale".into()))
        );
        assert_eq!(send.outcome(&client), Err(SendError::OriginalUnavailable));
        // No incarnation: unconfigured, nothing built.
        let other = SenderStates::new(folder.path());
        assert_eq!(
            ProtectedSend::build(&other, &keys, "local-2", "/v1/dm", &body, "k").map(|_| ()),
            Err(SendError::Unconfigured)
        );
        assert!(matches!(
            ProtectedSend::build(
                &states,
                &keys,
                "local-1",
                "/v1/channels/x/messages",
                &body,
                "k"
            ),
            Err(SendError::Proof(ProofError::UnsupportedPath))
        ));
    }
}
