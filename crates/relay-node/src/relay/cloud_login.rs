//! Device sign-in, as Relay Connect hosts use it: OAuth device authorization.
//!
//! The device code never leaves `DeviceLogin`; callers get only the link, the
//! human code and timing. A link naming another origin than the site being
//! signed in to is refused before anything is shown or kept.

use crate::relay::cloud_http;
use crate::relay::cloud_session::{api_base, iso};
use crate::relay::contract::account::SignInLink;
use crate::relay::store::CloudSession;
use crate::relay::workspace::{validated_base_url, Secret};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

/// Why a sign-in did not finish. `state` is `denied`, `expired`, `cancelled`,
/// `no_workspace` or `error`; `message` is safe to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginError {
    pub state: &'static str,
    pub message: String,
}

impl LoginError {
    fn error(message: impl Into<String>) -> LoginError {
        LoginError {
            state: "error",
            message: message.into(),
        }
    }

    /// The account belongs to no workspace: the person creates one in the
    /// dashboard, then signs in again.
    pub fn no_workspace() -> LoginError {
        LoginError {
            state: "no_workspace",
            message: "Your Agent Relay account has no workspace yet. Create one in your dashboard, then try again.".into(),
        }
    }
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LoginError {}

/// The name Cloud shows for this computer's device sign-in.
pub fn client_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Agent Relay for macOS"
    } else {
        "Agent Relay for Linux"
    }
}

/// The validated origin of an absolute URL, or `None` for one with user
/// info or that is not an origin credentials may go to.
fn origin_of(text: &str) -> Option<String> {
    let url = url::Url::parse(text).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    validated_base_url(&format!("{}://{}{port}", url.scheme(), url.host_str()?))
}

fn inner(value: &Value) -> &Value {
    match value.get("data") {
        Some(data) if data.is_object() => data,
        _ => value,
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value[key]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// A device sign-in waiting for the person's approval.
pub struct DeviceLogin {
    pub site_url: String,
    device_code: Secret,
    /// The desktop proof, kept here until the poll; none for a sign-in that
    /// is not this desktop installation (Relay Connect's host).
    verifier: Option<Secret>,
    pub verification_url: String,
    pub verification_url_complete: Option<String>,
    pub user_code: Option<String>,
    pub expires_at_ms: i64,
    /// Seconds between polls.
    pub interval: u64,
    /// `web_session_hash` of the web session Cloud accepted the start with,
    /// so a Claude Code on the web session with that id may approve this
    /// code itself (`approve_relay_device`); none when the start was unbound.
    web_session: Option<String>,
}

/// What a device sign-in may name when it starts, beyond the client: the
/// Claude Code on the web session it runs in (`CLAUDE_CODE_REMOTE_SESSION_ID`,
/// `cse_...`), so that session may approve its own code, and the workspace it
/// wants. Neither grants anything by itself. A value that is not well formed
/// is left out of the request rather than refused, so a stray environment
/// value never stops a sign-in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceStartBinding {
    pub web_session_id: Option<String>,
    pub workspace_id: Option<String>,
}

impl DeviceStartBinding {
    /// The fields a start sends: only the well-formed ones.
    fn fields(&self) -> (Option<String>, Option<String>) {
        (
            self.web_session_id
                .as_deref()
                .and_then(valid_web_session_id),
            self.workspace_id.as_deref().and_then(valid_workspace_id),
        )
    }

    /// Whether a start would name a web session.
    pub fn names_web_session(&self) -> bool {
        self.fields().0.is_some()
    }
}

/// A Claude Code on the web session id as Cloud accepts it:
/// `^cse_[A-Za-z0-9]{8,64}$`, after trimming.
pub fn valid_web_session_id(value: &str) -> Option<String> {
    let value = value.trim();
    let rest = value.strip_prefix("cse_")?;
    ((8..=64).contains(&rest.len()) && rest.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .then(|| value.to_string())
}

/// A short, stable name for a web session id that is safe to show and log:
/// `sha256:` and the first 12 hex digits of its SHA-256, never the id.
pub fn web_session_hash(id: &str) -> String {
    let hex: String = Sha256::digest(id.as_bytes())
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// A workspace id as Cloud accepts it: a UUID in its 8-4-4-4-12 hex form.
pub fn valid_workspace_id(value: &str) -> Option<String> {
    let value = value.trim();
    let groups: Vec<&str> = value.split('-').collect();
    (groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, length)| {
            group.len() == length && group.bytes().all(|byte| byte.is_ascii_hexdigit())
        }))
    .then(|| value.to_string())
}

fn device_start_body(
    desktop: Option<(&str, &Secret)>,
    web_session_id: Option<&str>,
    workspace_id: Option<&str>,
) -> Value {
    let mut body = match desktop {
        Some((host_name, verifier)) => json!({ "client_name": client_name(),
            "desktop_code_challenge": base64_url(&Sha256::digest(verifier.expose().as_bytes())),
            "desktop_code_challenge_method": "S256", "desktop_host_name": host_name }),
        None => json!({ "client_name": client_name() }),
    };
    if let Some(id) = web_session_id {
        body["web_session_id"] = json!(id);
    }
    if let Some(id) = workspace_id {
        body["workspace_id"] = json!(id);
    }
    body
}

fn device_poll_body(device_code: &Secret, verifier: Option<&Secret>) -> Value {
    let mut body = json!({ "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
        "device_code": device_code.expose() });
    if let Some(verifier) = verifier {
        body["desktop_code_verifier"] = json!(verifier.expose());
    }
    body
}

impl DeviceLogin {
    /// Starts a device sign-in on `site_url`. With `desktop_host`, it is this
    /// desktop installation's sign-in: it carries a proof Cloud records, and
    /// the approval page names the host. Without it (Relay Connect's host
    /// sign-in), an ordinary device login.
    pub async fn begin(
        site_url: &str,
        desktop_host: Option<&str>,
    ) -> Result<DeviceLogin, LoginError> {
        Self::begin_with(site_url, desktop_host, &DeviceStartBinding::default()).await
    }

    /// `begin`, naming `binding`'s well-formed fields in the start. Cloud
    /// that does not know them ignores them. One that refuses the start
    /// because of them (400) gets the same start again without them, so the
    /// binding can only add to a sign-in, never break it;
    /// `web_session_bound` tells which happened.
    pub async fn begin_with(
        site_url: &str,
        desktop_host: Option<&str>,
        binding: &DeviceStartBinding,
    ) -> Result<DeviceLogin, LoginError> {
        let site = validated_base_url(site_url).ok_or_else(|| {
            LoginError::error("The Agent Relay site is not a trusted https origin.")
        })?;
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes)
            .map_err(|_| LoginError::error("Could not start local sign-in. Try again."))?;
        let verifier = Secret::new(base64_url(&bytes));
        let desktop_host = match desktop_host {
            Some(host_name) => Some(valid_desktop_host(host_name).ok_or_else(|| {
                LoginError::error("Could not identify this computer for sign-in.")
            })?),
            None => None,
        };
        let desktop_host = desktop_host.as_deref();
        let (web_session_id, workspace_id) = binding.fields();
        let bound = web_session_id.is_some() || workspace_id.is_some();
        let start = |bind: bool| {
            cloud_http::send(
                "POST",
                format!("{}/auth/device/start", api_base(&site)),
                None,
                Some(device_start_body(
                    desktop_host.map(|host| (host, &verifier)),
                    web_session_id.as_deref().filter(|_| bind),
                    workspace_id.as_deref().filter(|_| bind),
                )),
                Duration::from_secs(30),
            )
        };
        let unreachable = |error: cloud_http::Unreachable| {
            LoginError::error(
                error
                    .access_blocked()
                    .unwrap_or("Could not reach Agent Relay Cloud."),
            )
        };
        let mut answer = start(bound).await.map_err(unreachable)?;
        let mut web_session = web_session_id.as_deref().map(web_session_hash);
        if bound && answer.status == 400 {
            answer = start(false).await.map_err(unreachable)?;
            web_session = None;
        }
        let grant = inner(&answer.body);
        let unsafe_start =
            || LoginError::error("Agent Relay Cloud did not start a safe device login.");
        if !matches!(answer.status, 200 | 201) {
            return Err(unsafe_start());
        }
        let device_code = text(grant, "device_code").ok_or_else(unsafe_start)?;
        let verification = text(grant, "verification_uri")
            .filter(|url| origin_of(url).as_deref() == Some(site.as_str()))
            .ok_or_else(unsafe_start)?;
        let complete = text(grant, "verification_uri_complete");
        if complete
            .as_deref()
            .is_some_and(|url| origin_of(url).as_deref() != Some(site.as_str()))
        {
            return Err(LoginError::error(
                "Agent Relay Cloud returned an approval link on another site.",
            ));
        }
        // Cloud (#6898) and relay-control (#392) answer a bound start exactly
        // as an unbound one, so a 2xx is the only sign the binding took. A
        // Cloud that says outright it did not bind is believed.
        if grant["web_session_bound"] == false {
            web_session = None;
        }
        let seconds = grant["expires_in"].as_i64().unwrap_or(600).clamp(1, 900);
        Ok(DeviceLogin {
            site_url: site,
            device_code: Secret::new(device_code),
            verifier: desktop_host.map(|_| verifier),
            verification_url: verification,
            verification_url_complete: complete,
            user_code: text(grant, "user_code"),
            expires_at_ms: crate::relay::state::now_ms() + seconds * 1000,
            interval: grant["interval"].as_u64().unwrap_or(5).clamp(1, 60),
            web_session,
        })
    }

    /// Whether this sign-in's start named a web session and Cloud took it:
    /// that session may then approve the code itself. Cloud's answer to a
    /// start does not confirm the binding (one saying `web_session_bound:
    /// false` is the exception), and Cloud that predates it takes the start
    /// and ignores the name, so this says what was sent and accepted, not
    /// that approval from the session will work: `approve_relay_device` then
    /// refuses with `device_not_bound` and the person approves as before.
    pub fn web_session_bound(&self) -> bool {
        self.web_session.is_some()
    }

    /// What the person needs to approve this computer.
    pub fn public(&self) -> SignInLink {
        SignInLink {
            verification_url: Some(self.verification_url.clone()),
            verification_url_complete: self.verification_url_complete.clone(),
            user_code: self.user_code.clone(),
            expires_at: Some(iso(self.expires_at_ms)),
            interval: Some(self.interval),
            web_session: self.web_session.clone(),
        }
    }

    fn session_from_token(&self, api: &str, value: &Value) -> Result<CloudSession, LoginError> {
        let access = text(value, "access_token").ok_or_else(|| {
            LoginError::error("Agent Relay Cloud did not return a sign-in session.")
        })?;
        if value["api_url"]
            .as_str()
            .is_some_and(|url| url.trim_end_matches('/') != api)
        {
            return Err(LoginError::error(
                "Agent Relay Cloud changed origin during sign-in.",
            ));
        }
        let expires_at = text(value, "access_token_expires_at").or_else(|| {
            value["expires_in"]
                .as_f64()
                .map(|seconds| iso(crate::relay::state::now_ms() + (seconds * 1000.0) as i64))
        });
        Ok(CloudSession {
            access_token: Secret::new(access),
            access_token_expires_at: expires_at,
            refresh_token: text(value, "refresh_token").map(Secret::new),
            refresh_token_expires_at: text(value, "refresh_token_expires_at"),
            site_url: self.site_url.clone(),
        })
    }

    fn interpret_poll_answer(
        &self,
        api: &str,
        status: u16,
        body: &Value,
        delay: &mut u64,
    ) -> Option<Result<CloudSession, LoginError>> {
        let value = inner(body);
        if status == 200 {
            return Some(self.session_from_token(api, value));
        }
        let code = value["error"].as_str();
        if status == 429 || code == Some("slow_down") {
            *delay = (*delay + 5).min(60);
            return None;
        }
        if status >= 500 || code == Some("authorization_pending") {
            return None;
        }
        Some(Err(LoginError {
            state: if code == Some("access_denied") {
                "denied"
            } else {
                "expired"
            },
            message: "Device sign-in was declined or expired. Start sign-in again.".into(),
        }))
    }

    /// Waits for the approval. Dropping the future cancels it.
    pub async fn poll(&self) -> Result<CloudSession, LoginError> {
        let mut delay = self.interval;
        let api = format!("{}/cloud", self.site_url);
        loop {
            let left = self.expires_at_ms - crate::relay::state::now_ms();
            if left <= 0 {
                break;
            }
            // Never sleeps past the approval's lifetime.
            tokio::time::sleep(Duration::from_secs(delay).min(Duration::from_millis(left as u64)))
                .await;
            if crate::relay::state::now_ms() >= self.expires_at_ms {
                break;
            }
            let answer = match cloud_http::send(
                "POST",
                format!("{}/auth/device/token", api_base(&self.site_url)),
                None,
                Some(device_poll_body(&self.device_code, self.verifier.as_ref())),
                Duration::from_secs(30),
            )
            .await
            {
                Ok(answer) => answer,
                // Access turning the poll away does not pass by itself:
                // say which setting to check instead of polling until the
                // sign-in expires.
                Err(error) => match error.access_blocked() {
                    Some(blocked) => return Err(LoginError::error(blocked)),
                    None => continue,
                },
            };
            if let Some(outcome) =
                self.interpret_poll_answer(&api, answer.status, &answer.body, &mut delay)
            {
                return outcome;
            }
        }
        Err(LoginError {
            state: "expired",
            message: "Device sign-in expired. Start sign-in again.".into(),
        })
    }
}

/// This computer's name as a desktop sign-in sends it for the approval page
/// to show: trimmed, 1 to 80 UTF-16 units, no control characters.
fn valid_desktop_host(host_name: &str) -> Option<String> {
    let host_name = host_name.trim();
    (!host_name.is_empty()
        && host_name.encode_utf16().count() <= 80
        && !host_name.chars().any(char::is_control))
    .then(|| host_name.to_string())
}

fn base64_url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn device_proof_keeps_the_verifier_local_until_poll() {
        let verifier = Secret::new(base64_url(&[7u8; 32]));
        let start = device_start_body(Some(("test-mini", &verifier)), None, None);
        assert_eq!(start["desktop_code_challenge_method"], "S256");
        assert_eq!(start["desktop_host_name"], "test-mini");
        assert_eq!(
            start["desktop_code_challenge"],
            base64_url(&Sha256::digest(verifier.expose().as_bytes()))
        );
        assert!(!start.to_string().contains(verifier.expose()));
        let poll = device_poll_body(
            &Secret::new(String::from("synthetic-device-code")),
            Some(&verifier),
        );
        assert_eq!(poll["desktop_code_verifier"], verifier.expose());
        assert!(poll.get("desktop_host_name").is_none());
    }

    #[test]
    fn a_sign_in_that_is_not_the_desktop_carries_no_desktop_proof() {
        let start = device_start_body(None, None, None);
        assert!(start.get("desktop_code_challenge").is_none());
        assert!(start.get("desktop_host_name").is_none());
        let poll = device_poll_body(&Secret::new(String::from("synthetic-device-code")), None);
        assert!(poll.get("desktop_code_verifier").is_none());
    }

    const SESSION: &str = "cse_01ABCDEFghijkl";
    const WORKSPACE: &str = "6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4b";

    #[test]
    fn web_session_ids_are_checked_as_cloud_checks_them() {
        assert_eq!(valid_web_session_id(SESSION).as_deref(), Some(SESSION));
        assert_eq!(
            valid_web_session_id(&format!(" {SESSION}\n")).as_deref(),
            Some(SESSION)
        );
        assert!(valid_web_session_id("cse_1234567").is_none());
        assert!(valid_web_session_id(&format!("cse_{}", "a".repeat(64))).is_some());
        assert!(valid_web_session_id(&format!("cse_{}", "a".repeat(65))).is_none());
        assert!(valid_web_session_id("session_01ABCDEFghijkl").is_none());
        assert!(valid_web_session_id("cse_01ABCDEF-ghijkl").is_none());
        assert!(valid_web_session_id("cse_01ABCDEFghijklé").is_none());
        assert!(valid_web_session_id("").is_none());
        assert_eq!(valid_workspace_id(WORKSPACE).as_deref(), Some(WORKSPACE));
        assert!(valid_workspace_id(&WORKSPACE.to_uppercase()).is_some());
        assert!(valid_workspace_id("6f1c2a3b4d5e4f608a7b9c0d1e2f3a4b").is_none());
        assert!(valid_workspace_id("6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4").is_none());
        assert!(valid_workspace_id("6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4g").is_none());
    }

    #[test]
    fn a_web_session_hash_is_short_stable_and_not_the_id() {
        let hash = web_session_hash(SESSION);
        assert_eq!(hash, web_session_hash(SESSION));
        assert_ne!(hash, web_session_hash("cse_ZZZZZZZZ9999"));
        assert!(hash.starts_with("sha256:"));
        assert_eq!(hash.len(), "sha256:".len() + 12);
        assert!(hash["sha256:".len()..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit()));
        assert!(!hash.contains(&SESSION["cse_".len()..]));
    }

    #[test]
    fn a_start_names_only_well_formed_binding_fields() {
        let binding = DeviceStartBinding {
            web_session_id: Some(SESSION.into()),
            workspace_id: Some(WORKSPACE.into()),
        };
        assert!(binding.names_web_session());
        let (session, workspace) = binding.fields();
        let start = device_start_body(None, session.as_deref(), workspace.as_deref());
        assert_eq!(start["web_session_id"], SESSION);
        assert_eq!(start["workspace_id"], WORKSPACE);
        assert_eq!(start["client_name"], client_name());

        let malformed = DeviceStartBinding {
            web_session_id: Some("session_123".into()),
            workspace_id: Some("not-a-workspace".into()),
        };
        assert!(!malformed.names_web_session());
        assert_eq!(malformed.fields(), (None, None));
        assert!(!DeviceStartBinding::default().names_web_session());
    }

    #[test]
    fn an_unbound_start_is_the_body_older_cloud_always_got() {
        let verifier = Secret::new(base64_url(&[7u8; 32]));
        for desktop in [None, Some(("test-mini", &verifier))] {
            let start = device_start_body(desktop, None, None);
            assert!(start.get("web_session_id").is_none());
            assert!(start.get("workspace_id").is_none());
        }
        assert_eq!(
            device_start_body(None, None, None),
            json!({ "client_name": client_name() })
        );
    }

    /// A Cloud on loopback answering each device start with `statuses` in
    /// turn; it hands back the start bodies it read. 200 is a grant that
    /// says outright the binding did not take (`web_session_bound: false`);
    /// 201 is a grant as Cloud answers today.
    fn cloud(statuses: Vec<u16>) -> (String, std::thread::JoinHandle<Vec<Value>>) {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let site = format!("http://{}", listener.local_addr().unwrap());
        let link = format!("{site}/cloud/device");
        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            for status in statuses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(&mut stream);
                let mut length = 0;
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                assert!(line.starts_with("POST /cloud/api/v1/auth/device/start "));
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                bodies.push(serde_json::from_slice::<Value>(&body).unwrap());
                drop(reader);
                let reply = if matches!(status, 200 | 201) {
                    let mut grant = json!({ "device_code": "synthetic-device-code", "user_code": "ABCD-EFGH",
                        "verification_uri": link,
                        "verification_uri_complete": format!("{link}?user_code=ABCD-EFGH"),
                        "expires_in": 600, "interval": 5 });
                    if status == 200 {
                        grant["web_session_bound"] = json!(false);
                    }
                    grant
                } else {
                    json!({ "error": "invalid_request" })
                }
                .to_string();
                let reason = match status {
                    200 => "OK",
                    201 => "Created",
                    _ => "Bad Request",
                };
                write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
            bodies
        });
        (site, server)
    }

    #[tokio::test]
    async fn a_bound_start_names_the_web_session_and_workspace() {
        let (site, server) = cloud(vec![201]);
        let login = DeviceLogin::begin_with(
            &site,
            Some("test-mini"),
            &DeviceStartBinding {
                web_session_id: Some(SESSION.into()),
                workspace_id: Some(WORKSPACE.into()),
            },
        )
        .await
        .unwrap();
        assert!(login.web_session_bound());
        assert_eq!(login.user_code.as_deref(), Some("ABCD-EFGH"));
        let link = serde_json::to_value(login.public()).unwrap();
        assert_eq!(link["web_session"], web_session_hash(SESSION));
        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["web_session_id"], SESSION);
        assert_eq!(bodies[0]["workspace_id"], WORKSPACE);
        assert_eq!(bodies[0]["desktop_host_name"], "test-mini");
    }

    #[tokio::test]
    async fn begin_sends_no_binding() {
        let (site, server) = cloud(vec![201]);
        let login = DeviceLogin::begin(&site, None).await.unwrap();
        assert!(!login.web_session_bound());
        // The link reads as it always did: no new key for an unbound sign-in.
        let link = serde_json::to_value(login.public()).unwrap();
        assert!(link.get("web_session").is_none());
        let bodies = server.join().unwrap();
        assert_eq!(bodies, vec![json!({ "client_name": client_name() })]);
    }

    #[tokio::test]
    async fn a_cloud_that_refuses_the_binding_gets_the_start_without_it() {
        let (site, server) = cloud(vec![400, 201]);
        let login = DeviceLogin::begin_with(
            &site,
            None,
            &DeviceStartBinding {
                web_session_id: Some(SESSION.into()),
                workspace_id: None,
            },
        )
        .await
        .unwrap();
        assert!(!login.web_session_bound());
        assert_eq!(login.user_code.as_deref(), Some("ABCD-EFGH"));
        let bodies = server.join().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0]["web_session_id"], SESSION);
        assert_eq!(bodies[1], json!({ "client_name": client_name() }));
    }

    #[tokio::test]
    async fn a_malformed_web_session_is_left_out_not_refused() {
        let (site, server) = cloud(vec![201]);
        let login = DeviceLogin::begin_with(
            &site,
            None,
            &DeviceStartBinding {
                web_session_id: Some("session_not_cse".into()),
                workspace_id: None,
            },
        )
        .await
        .unwrap();
        assert!(!login.web_session_bound());
        let bodies = server.join().unwrap();
        assert_eq!(bodies, vec![json!({ "client_name": client_name() })]);
    }

    #[tokio::test]
    async fn a_cloud_that_says_it_did_not_bind_is_believed() {
        let (site, server) = cloud(vec![200]);
        let login = DeviceLogin::begin_with(
            &site,
            None,
            &DeviceStartBinding {
                web_session_id: Some(SESSION.into()),
                workspace_id: None,
            },
        )
        .await
        .unwrap();
        assert!(!login.web_session_bound());
        assert!(serde_json::to_value(login.public())
            .unwrap()
            .get("web_session")
            .is_none());
        assert_eq!(server.join().unwrap()[0]["web_session_id"], SESSION);
    }

    #[tokio::test]
    async fn an_unbound_start_refused_is_not_retried() {
        let (site, server) = cloud(vec![400]);
        assert!(DeviceLogin::begin(&site, None).await.is_err());
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn origins_carry_no_user_info() {
        assert_eq!(
            origin_of("https://agentrelay.com/device?code=1").as_deref(),
            Some("https://agentrelay.com")
        );
        assert_eq!(origin_of("https://user@agentrelay.com/device"), None);
        assert_eq!(
            origin_of("http://127.0.0.1:4000/x").as_deref(),
            Some("http://127.0.0.1:4000")
        );
        assert_eq!(origin_of("http://agentrelay.com/x"), None);
    }
}
