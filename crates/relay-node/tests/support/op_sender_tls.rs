//! A fake OP sender Engine over HTTPS, for tests only.
//!
//! It serves a server certificate for 127.0.0.1 issued by a TEST CA whose
//! private key was deleted after issuing it (tests/fixtures/op-sender-tls).
//! Only a protected client in a test build, after
//! `op_sender::http::trust_test_root(CA_DER)`, trusts it; nothing touches a
//! machine trust store and no production build can.
#![allow(dead_code)]

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

pub const CA_DER: &[u8] = include_bytes!("../fixtures/op-sender-tls/ca.der");
const SERVER_DER: &[u8] = include_bytes!("../fixtures/op-sender-tls/server.der");
const SERVER_KEY_DER: &[u8] = include_bytes!("../fixtures/op-sender-tls/server.key.der");

#[derive(Clone, Debug)]
pub struct Seen {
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

/// Answers a request with `(status, JSON body)`, or `None` to drop the
/// connection without answering (a lost response).
pub type Responder = Box<dyn Fn(&Seen) -> Option<(u16, String)> + Send>;

/// Starts the fake on 127.0.0.1; returns its HTTPS origin and the log of
/// requests it received.
pub fn start(responder: Responder) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(SERVER_DER.to_vec())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(SERVER_KEY_DER.to_vec())),
    )
    .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "https://127.0.0.1:{}",
        listener.local_addr().unwrap().port()
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(tcp) = stream else { continue };
            let Ok(conn) = rustls::ServerConnection::new(config.clone()) else {
                continue;
            };
            let mut reader = BufReader::new(rustls::StreamOwned::new(conn, tcp));
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let path = line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            let mut headers = Vec::new();
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).is_err() {
                    break;
                }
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
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            let request = Seen {
                path,
                headers,
                body,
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
    (url, seen)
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
        serde_json::json!({"ok": false, "error": {"code": code}}).to_string(),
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
