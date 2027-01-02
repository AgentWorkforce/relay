//! One JSON request to Agent Relay Cloud.
//!
//! Requests never follow a redirect, so a bearer stays with the origin it
//! was issued for; only https origins (http for `localhost`/`127.0.0.1`)
//! are called; bodies are bounded; and a provider's body never reaches an
//! error beyond Cloud's own one-line `message`.

use serde_json::Value;
use std::error::Error;
use std::io::Read;
use std::time::Duration;

/// The largest body read from Cloud.
const MAX_BODY: u64 = 4 * 1024 * 1024;

/// What Cloud answered: any status, with its JSON body (`Null` when empty or
/// unreadable).
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
    pub retry_after_secs: Option<u64>,
}

impl Answer {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The body, or its `data` object when Cloud wrapped it in an envelope.
    pub fn inner(&self) -> &Value {
        match self.body.get("data") {
            Some(data) if data.is_object() => data,
            _ => &self.body,
        }
    }

    /// Cloud's own one-line message for a failure, when it sent one.
    pub fn message(&self) -> Option<String> {
        let body = &self.body;
        let message = body["error"]["message"]
            .as_str()
            .or(body["message"].as_str())
            .or(body["error"].as_str())?
            .trim();
        (!message.is_empty() && message.len() <= 300 && !message.contains('\n'))
            .then(|| message.to_string())
    }
}

/// Cloud could not be reached, or the address is not one a credential may
/// be sent to. When Cloudflare Access turned the request away, it carries
/// the message saying what to set ([`super::cf_access::blocked_message`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unreachable {
    access_blocked: Option<String>,
}

impl Unreachable {
    /// Why Cloudflare Access refused the request, when that is why.
    pub fn access_blocked(&self) -> Option<&str> {
        self.access_blocked.as_deref()
    }

    /// The error for a request to `url` that failed with `error`.
    pub fn from_raw(url: &str, error: RawError) -> Unreachable {
        Unreachable {
            access_blocked: (error == RawError::AccessBlocked)
                .then(|| super::cf_access::blocked_message(url)),
        }
    }
}

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            self.access_blocked()
                .unwrap_or("Agent Relay Cloud could not be reached."),
        )
    }
}

impl Error for Unreachable {}

/// Whether `url` may carry a credential: https, or http on loopback.
pub fn sendable(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1"));
    parsed.scheme() == "https" || (parsed.scheme() == "http" && local)
}

/// One request with a raw body: any status, with at most 4 MiB of body.
pub struct Raw {
    pub status: u16,
    pub body: Vec<u8>,
    /// The answer's `Retry-After` in whole seconds, when it gave one.
    pub retry_after: Option<Duration>,
}

/// Why a raw request got no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawError {
    /// No answer. The cause names the step that failed (`dns`, `connect`,
    /// `io`, ...) for the log; it never carries the URL or a credential.
    Unreachable(&'static str),
    TimedOut,
    /// The body is larger than 4 MiB.
    Oversized,
    /// Cloudflare Access refused the client: its login redirect or block
    /// page ([`super::cf_access::blocked_message`] says what to set).
    AccessBlocked,
}

impl std::fmt::Display for RawError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RawError::Unreachable(cause) => write!(f, "request unreachable: {cause}"),
            RawError::TimedOut => f.write_str("request timed out"),
            RawError::Oversized => f.write_str("response body exceeded 4 MiB"),
            RawError::AccessBlocked => f.write_str("blocked by Cloudflare Access"),
        }
    }
}

impl Error for RawError {}

fn is_timeout(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(candidate) = current {
        if candidate
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
        {
            return true;
        }
        current = candidate.source();
    }
    false
}

impl RawError {
    /// A short, credential-free name for the log.
    pub fn cause(&self) -> &'static str {
        match self {
            RawError::Unreachable(cause) => cause,
            RawError::TimedOut => "timeout",
            RawError::Oversized => "oversized",
            RawError::AccessBlocked => "cloudflare_access",
        }
    }
}

fn transport_cause(error: &ureq::Transport) -> &'static str {
    match error.kind() {
        ureq::ErrorKind::Dns => "dns",
        ureq::ErrorKind::ConnectionFailed => "connect",
        ureq::ErrorKind::Io => "io",
        ureq::ErrorKind::BadStatus | ureq::ErrorKind::BadHeader => "bad_response",
        ureq::ErrorKind::TooManyRedirects => "redirect",
        ureq::ErrorKind::ProxyConnect
        | ureq::ErrorKind::ProxyUnauthorized
        | ureq::ErrorKind::InvalidProxyUrl => "proxy",
        _ => "transport",
    }
}

/// The headers that tell Cloudflare Access's answers apart, kept before the
/// body is read.
struct AccessAnswer {
    location: Option<String>,
    server: Option<String>,
}

impl AccessAnswer {
    fn of(response: &ureq::Response) -> AccessAnswer {
        AccessAnswer {
            location: response.header("location").map(str::to_string),
            server: response.header("server").map(str::to_string),
        }
    }

    fn blocks(&self, url: &str, status: u16, body: &[u8]) -> bool {
        super::cf_access::is_access_block(
            url,
            status,
            self.location.as_deref(),
            self.server.as_deref(),
            body,
        )
    }
}

fn http_agent(timeout: Duration, tls: std::sync::Arc<rustls::ClientConfig>) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .tls_config(tls)
        .redirects(0)
        .timeout(timeout)
        .build()
}

/// Sends one request with `headers` and a raw body. Blocking.
pub fn send_raw_blocking(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<Raw, RawError> {
    send_raw_with_access(
        super::cf_access::config(),
        method,
        url,
        bearer,
        headers,
        body,
        timeout,
    )
}

/// [`send_raw_blocking`] with the Cloudflare Access configuration given.
fn send_raw_with_access(
    access: Option<&super::cf_access::Config>,
    method: &str,
    url: &str,
    bearer: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<Raw, RawError> {
    let request = body
        .and_then(|body| serde_json::from_slice::<Value>(body).ok())
        .unwrap_or(Value::Null);
    let mut capture =
        super::request_log::Capture::start("Cloud", method, url, &request, bearer.unwrap_or(""));
    let mut received_status = None;
    let result = (|| {
        if !sendable(url) {
            return Err(RawError::Unreachable("unsendable_url"));
        }
        if !super::websocket_tls::platform_root_environment_is_safe() {
            return Err(RawError::Unreachable("tls_roots"));
        }
        let agent = http_agent(timeout, super::websocket_tls::client_config());
        let mut request = agent
            .request(method, url)
            .set("Accept", "application/json")
            .set(
                "User-Agent",
                &format!("AgentRelayDesktop/{}", crate::version()),
            );
        if let Some(bearer) = bearer {
            request = request.set("Authorization", &format!("Bearer {bearer}"));
        }
        for (name, value) in headers {
            request = request.set(name, value);
        }
        // The agent follows no redirect, so these stay with the site's origin.
        request = super::cf_access::hops::with_headers(request, access, url);
        let response = match body {
            Some(body) => request.send_bytes(body),
            None => request.call(),
        };
        let response = match response {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(error)) if is_timeout(&error) => {
                return Err(RawError::TimedOut)
            }
            Err(ureq::Error::Transport(error)) => {
                return Err(RawError::Unreachable(transport_cause(&error)))
            }
        };
        let status = response.status();
        received_status = Some(status);
        let retry_after = response.header("Retry-After").and_then(retry_after_seconds);
        let access_answer = AccessAnswer::of(&response);
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::TimedOut {
                    RawError::TimedOut
                } else {
                    RawError::Unreachable("read")
                }
            })?;
        if bytes.len() as u64 > MAX_BODY {
            return Err(RawError::Oversized);
        }
        if access_answer.blocks(url, status, &bytes) {
            super::cf_access::report_block(url);
            return Err(RawError::AccessBlocked);
        }
        Ok(Raw {
            status,
            body: bytes,
            retry_after,
        })
    })();
    match &result {
        Ok(raw) => capture.finish(Some(raw.status), !(200..300).contains(&raw.status), &serde_json::from_slice::<Value>(&raw.body).unwrap_or_else(|_| serde_json::json!({"result": "Non-JSON response", "excerpt": String::from_utf8_lossy(&raw.body), "bytes": raw.body.len()}))),
        Err(error) => capture.finish(received_status, true, &serde_json::json!({"error": format!("{error:?}")})),
    }
    result
}

/// Sends one JSON request and reads the answer. Blocking; async callers use
/// [`send`].
pub fn send_blocking(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Answer, Unreachable> {
    send_blocking_with_headers(method, url, bearer, &[], body, timeout)
        .map_err(|error| Unreachable::from_raw(url, error))
}

/// Sends one JSON request with additional headers. Blocking.
pub fn send_blocking_with_headers(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Answer, RawError> {
    let encoded = body.map(|body| serde_json::to_vec(body).unwrap_or_default());
    let mut headers = extra_headers.to_vec();
    if encoded.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    let raw = send_raw_blocking(method, url, bearer, &headers, encoded.as_deref(), timeout)?;
    Ok(answer_of(raw))
}

/// A `Retry-After` given as whole seconds (at most a day); an HTTP date or
/// anything else is ignored.
fn retry_after_seconds(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() || value.len() > 6 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value
        .parse::<u64>()
        .ok()
        .map(|seconds| Duration::from_secs(seconds.min(86_400)))
}

/// [`send`], also returning the answer's `Retry-After` (whole seconds), so a
/// caller retrying a 503 waits as long as the server asked.
pub async fn send_with_retry_after(
    method: &'static str,
    url: String,
    bearer: Option<String>,
    body: Option<Value>,
    timeout: Duration,
) -> Result<(Answer, Option<Duration>), Unreachable> {
    tokio::task::spawn_blocking(move || {
        let encoded = body
            .as_ref()
            .map(|body| serde_json::to_vec(body).unwrap_or_default());
        let headers: &[(&str, &str)] = if encoded.is_some() {
            &[("Content-Type", "application/json")]
        } else {
            &[]
        };
        let raw = send_raw_blocking(
            method,
            &url,
            bearer.as_deref(),
            headers,
            encoded.as_deref(),
            timeout,
        )
        .map_err(|error| Unreachable::from_raw(&url, error))?;
        let retry_after = raw.retry_after;
        Ok((answer_of(raw), retry_after))
    })
    .await
    .unwrap_or_else(|_| Err(Unreachable::default()))
}

fn answer_of(raw: Raw) -> Answer {
    let body = if raw.body.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        serde_json::from_slice(&raw.body).unwrap_or(Value::Null)
    };
    Answer {
        status: raw.status,
        body,
        retry_after_secs: raw.retry_after.map(|wait| wait.as_secs()),
    }
}

/// [`send_blocking`] on a blocking thread.
pub async fn send(
    method: &'static str,
    url: String,
    bearer: Option<String>,
    body: Option<Value>,
    timeout: Duration,
) -> Result<Answer, Unreachable> {
    tokio::task::spawn_blocking(move || {
        send_blocking(method, &url, bearer.as_deref(), body.as_ref(), timeout)
    })
    .await
    .unwrap_or_else(|_| Err(Unreachable::default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn test_tls() -> std::sync::Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(
                include_bytes!("../../tests/fixtures/platform-tls/ca.der").to_vec(),
            ))
            .unwrap();
        std::sync::Arc::new(
            crate::relay::websocket_tls::client_builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }

    fn certificate_rejection(error: &ureq::Error) -> Option<rustls::CertificateError> {
        let mut current: Option<&(dyn Error + 'static)> = Some(error);
        while let Some(error) = current {
            if let Some(rustls::Error::InvalidCertificate(cause)) =
                error.downcast_ref::<rustls::Error>()
            {
                return Some(cause.clone());
            }
            current = error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .map(|inner| inner as &(dyn Error + 'static))
                .or_else(|| error.source());
        }
        None
    }

    #[test]
    fn a_transport_timeout_is_not_certificate_rejection() {
        let timeout = ureq::Error::from(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "synthetic transport timeout",
        ));
        assert!(is_timeout(&timeout));
        assert_eq!(certificate_rejection(&timeout), None);
    }

    fn tls_server() -> (std::net::SocketAddr, thread::JoinHandle<bool>) {
        tls_server_waiting(Duration::from_secs(3))
    }

    fn tls_server_waiting(
        accept_timeout: Duration,
    ) -> (std::net::SocketAddr, thread::JoinHandle<bool>) {
        let cert = rustls::pki_types::CertificateDer::from(
            include_bytes!("../../tests/fixtures/platform-tls/localhost.der").to_vec(),
        );
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
            include_bytes!("../../tests/fixtures/platform-tls/localhost-key.der").to_vec(),
        );
        let config = std::sync::Arc::new(
            crate::relay::websocket_tls::server_builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key.into())
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let deadline = std::time::Instant::now() + accept_timeout;
            let tcp = loop {
                match listener.accept() {
                    Ok((tcp, _)) => break tcp,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return false;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return false,
                }
            };
            tcp.set_nonblocking(false).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            tcp.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
            let session = rustls::ServerConnection::new(config).unwrap();
            let mut stream = rustls::StreamOwned::new(session, tcp);
            let mut bytes = [0; 4096];
            if !matches!(stream.read(&mut bytes), Ok(n) if n > 0) {
                return false;
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
            true
        });
        (address, server)
    }

    #[test]
    fn tls_diagnostic_default_sdk_client_preserves_root_environment() {
        let names = ["SSL_CERT_FILE", "SSL_CERT_DIR"];
        let before = names.map(std::env::var_os);
        let _client = relaycast::RelayCast::new(
            relaycast::RelayCastOptions::new("rk_synthetic_diagnostic")
                .with_base_url("http://127.0.0.1:1"),
        )
        .unwrap();
        let after = names.map(std::env::var_os);
        for (index, name) in names.iter().enumerate() {
            eprintln!(
                "TLS default SDK client {name} before_present={} after_present={}",
                before[index]
                    .as_ref()
                    .is_some_and(|value| !value.is_empty()),
                after[index].as_ref().is_some_and(|value| !value.is_empty())
            );
        }
        assert!(
            before == after,
            "constructing the default SDK HTTP client changed file-root environment"
        );
    }

    #[test]
    fn tls_diagnostic_server_finishes_when_refusal_precedes_connection() {
        for name in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
            eprintln!(
                "TLS test process {name} present={}",
                std::env::var_os(name).is_some_and(|value| !value.is_empty())
            );
        }
        let (_address, server) = tls_server_waiting(Duration::from_millis(50));
        assert!(!server.join().unwrap());
    }

    #[test]
    fn verified_tls_matches_host_and_refuses_wrong_host_or_untrusted_ca() {
        let (address, server) = tls_server();
        let answer = http_agent(Duration::from_secs(3), test_tls())
            .get(&format!("https://localhost:{}/", address.port()))
            .call()
            .unwrap();
        assert_eq!(answer.status(), 200);
        assert!(server.join().unwrap());

        let (address, server) = tls_server();
        let rejected = http_agent(Duration::from_secs(3), test_tls())
            .get(&format!("https://127.0.0.1:{}/", address.port()))
            .call()
            .unwrap_err();
        assert!(
            matches!(
                certificate_rejection(&rejected),
                Some(
                    rustls::CertificateError::NotValidForName
                        | rustls::CertificateError::NotValidForNameContext { .. }
                )
            ),
            "expected hostname certificate rejection: {rejected:?}"
        );
        assert!(
            !server.join().unwrap(),
            "wrong hostname must send no HTTP request"
        );

        let (address, server) = tls_server();
        let rejected = http_agent(
            Duration::from_secs(3),
            super::super::websocket_tls::client_config(),
        )
        .get(&format!("https://localhost:{}/", address.port()))
        .call()
        .unwrap_err();
        assert_eq!(
            certificate_rejection(&rejected),
            Some(rustls::CertificateError::UnknownIssuer),
            "expected untrusted certificate rejection: {rejected:?}"
        );
        assert!(
            !server.join().unwrap(),
            "an untrusted CA must send no HTTP request"
        );
    }

    #[test]
    fn root_override_child_refuses_before_connect() {
        if std::env::var("RELAY_TLS_ENV_CHILD").as_deref() != Ok("1") {
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let result = send_raw_blocking(
            "GET",
            &format!("http://{}/", listener.local_addr().unwrap()),
            Some("synthetic-test-bearer"),
            &[],
            None,
            Duration::from_secs(1),
        );
        assert!(matches!(result, Err(RawError::Unreachable("tls_roots"))));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn file_trust_overrides_refuse_before_credentials_or_connection() {
        for name in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "relay::cloud_http::tests::root_override_child_refuses_before_connect",
                ])
                .env("RELAY_TLS_ENV_CHILD", "1")
                .env(name, "unused-root-override")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }
    }

    #[test]
    fn websocket_root_override_child_cannot_contaminate_later_http() {
        if std::env::var("RELAY_TLS_CACHE_CHILD").as_deref() != Ok("1") {
            return;
        }
        use base64::Engine;
        let directory = tempfile::tempdir().unwrap();
        let ca = directory.path().join("throwaway-test-ca.pem");
        let encoded = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("../../tests/fixtures/platform-tls/ca.der"));
        std::fs::write(
            &ca,
            format!("-----BEGIN CERTIFICATE-----\n{encoded}\n-----END CERTIFICATE-----\n"),
        )
        .unwrap();
        std::env::set_var("SSL_CERT_FILE", &ca);
        let _websocket = super::super::websocket_tls::connector();
        std::env::remove_var("SSL_CERT_FILE");
        let (address, server) = tls_server();
        let rejected = http_agent(
            Duration::from_secs(3),
            super::super::websocket_tls::client_config(),
        )
        .get(&format!("https://localhost:{}/", address.port()))
        .call()
        .unwrap_err();
        assert_eq!(
            certificate_rejection(&rejected),
            Some(rustls::CertificateError::UnknownIssuer),
            "expected untrusted certificate rejection: {rejected:?}"
        );
        assert!(
            !server.join().unwrap(),
            "a WebSocket must not seed file-derived trust for HTTP"
        );
    }

    #[test]
    fn shared_cache_never_retains_file_selected_roots() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "relay::cloud_http::tests::websocket_root_override_child_cannot_contaminate_later_http"])
            .env_remove("SSL_CERT_FILE").env_remove("SSL_CERT_DIR")
            .env("RELAY_TLS_CACHE_CHILD", "1").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    /// An operator can qualify the production client against an existing
    /// OS-trusted HTTPS health endpoint. No root file or credential is read.
    #[test]
    #[ignore = "requires an explicitly selected HTTPS endpoint trusted by the local OS"]
    fn operating_system_trust_reaches_selected_https_health_endpoint() {
        let url =
            std::env::var("RELAY_TLS_OS_PROBE_URL").expect("explicit HTTPS health URL required");
        assert!(url.starts_with("https://"));
        let response =
            send_raw_blocking("GET", &url, None, &[], None, Duration::from_secs(15)).unwrap();
        assert_eq!(response.status, 200);
    }

    #[test]
    fn only_https_or_loopback_http_carries_credentials() {
        assert!(sendable("https://agentrelay.com/cloud/api/v1/members"));
        assert!(sendable("http://127.0.0.1:4000/cloud"));
        assert!(sendable("http://localhost:4000/cloud"));
        assert!(!sendable("http://agentrelay.com/cloud"));
        assert!(!sendable("ftp://agentrelay.com"));
        assert!(!sendable("not a url"));
    }

    #[test]
    fn a_failure_keeps_only_cloud_s_one_line_message() {
        let answer = |body| Answer {
            status: 400,
            body,
            retry_after_secs: None,
        };
        assert_eq!(
            answer(json!({"error": {"message": "Workspace not found"}})).message(),
            Some("Workspace not found".into())
        );
        assert_eq!(
            answer(json!({"message": "Nope"})).message(),
            Some("Nope".into())
        );
        assert_eq!(
            answer(json!({"error": "denied"})).message(),
            Some("denied".into())
        );
        assert_eq!(answer(json!({"message": "line\nstack"})).message(), None);
        assert_eq!(answer(json!({"message": "x".repeat(400)})).message(), None);
        assert_eq!(answer(Value::Null).message(), None);
    }

    #[test]
    fn an_envelope_is_unwrapped() {
        let answer = Answer {
            status: 200,
            body: json!({"ok": true, "data": {"a": 1}}),
            retry_after_secs: None,
        };
        assert_eq!(answer.inner(), &json!({"a": 1}));
        let bare = Answer {
            status: 200,
            body: json!({"a": 2}),
            retry_after_secs: None,
        };
        assert_eq!(bare.inner(), &json!({"a": 2}));
    }

    #[test]
    fn json_requests_carry_additional_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // TCP can split headers and body across reads. Consume the full
            // request before closing so unread body bytes cannot reset the reply.
            let mut reader = std::io::BufReader::new(&mut stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                assert!(std::io::BufRead::read_line(&mut reader, &mut line).unwrap() > 0);
                let headers_done = line == "\r\n";
                request.push_str(&line);
                if headers_done {
                    break;
                }
            }
            let request = request.to_ascii_lowercase();
            assert!(request.contains("idempotency-key: retry-key-123456"));
            assert!(request.contains("content-length: 2\r\n"));
            let mut body = [0; 2];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"{}");
            drop(reader);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
        });
        let answer = send_blocking_with_headers(
            "POST",
            &format!("http://{address}/join"),
            None,
            &[("Idempotency-Key", "retry-key-123456")],
            Some(&json!({})),
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(answer.ok());
        server.join().unwrap();
        let entry = super::super::request_log::snapshot()
            .entries
            .into_iter()
            .find(|entry| entry.endpoint == format!("http://{address}/join"))
            .unwrap();
        assert_eq!(entry.status, Some(200));
        assert!(!entry.failed);
        assert_eq!(entry.response, "{}");
        assert_eq!(entry.method, "POST");
    }

    #[test]
    fn retry_after_is_whole_seconds_only() {
        assert_eq!(retry_after_seconds("7"), Some(Duration::from_secs(7)));
        assert_eq!(retry_after_seconds(" 0 "), Some(Duration::ZERO));
        assert_eq!(
            retry_after_seconds("999999"),
            Some(Duration::from_secs(86_400))
        );
        assert_eq!(retry_after_seconds("1234567"), None);
        assert_eq!(retry_after_seconds("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(retry_after_seconds("-1"), None);
        assert_eq!(retry_after_seconds(""), None);
    }

    #[tokio::test]
    async fn a_503_answer_keeps_its_body_and_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                assert!(std::io::BufRead::read_line(&mut reader, &mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            drop(reader);
            let body = br#"{"error":"unavailable","reason":"session_partial"}"#;
            let head = format!(
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 9\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });
        let (answer, retry_after) = send_with_retry_after(
            "GET",
            format!("http://{address}/events"),
            None,
            None,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        server.join().unwrap();
        assert_eq!(answer.status, 503);
        assert_eq!(answer.body["reason"], "session_partial");
        assert_eq!(retry_after, Some(Duration::from_secs(9)));
    }

    #[test]
    fn overall_request_timeouts_remain_distinguishable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(100));
        });
        assert!(matches!(
            send_raw_blocking(
                "GET",
                &format!("http://{address}/slow"),
                None,
                &[],
                None,
                Duration::from_millis(10),
            ),
            Err(RawError::TimedOut)
        ));
        server.join().unwrap();
        let entry = super::super::request_log::snapshot()
            .entries
            .into_iter()
            .find(|entry| entry.endpoint == format!("http://{address}/slow"))
            .unwrap();
        assert!(entry.failed);
        assert!(entry.response.contains("TimedOut"));
    }

    #[test]
    fn unanswered_requests_name_the_step_that_failed() {
        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = refused.local_addr().unwrap();
        drop(refused);
        let error = send_raw_blocking(
            "GET",
            &format!("http://{address}/"),
            None,
            &[],
            None,
            Duration::from_secs(2),
        )
        .err()
        .unwrap();
        assert_eq!(error.cause(), "connect");

        let error = send_raw_blocking(
            "GET",
            "http://example.com/",
            Some("token"),
            &[],
            None,
            Duration::from_secs(2),
        )
        .err()
        .unwrap();
        assert_eq!(error, RawError::Unreachable("unsendable_url"));
        assert_eq!(RawError::TimedOut.cause(), "timeout");
    }

    fn access_for(origin: &str) -> super::super::cf_access::Config {
        super::super::cf_access::Config::load(
            |name| match name {
                "AGENT_RELAY_CF_ACCESS_CLIENT_ID" => Some("synthetic-id.access".into()),
                "AGENT_RELAY_CF_ACCESS_CLIENT_SECRET" => Some("synthetic-secret".into()),
                _ => None,
            },
            |_| unreachable!(),
            Some(origin),
        )
        .unwrap()
        .unwrap()
    }

    /// Answers one GET with `reply`; returns the request's headers.
    fn answer_get(listener: TcpListener, reply: &'static [u8]) -> thread::JoinHandle<String> {
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&mut stream);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                assert!(std::io::BufRead::read_line(&mut reader, &mut line).unwrap() > 0);
                let done = line == "\r\n";
                request.push_str(&line);
                if done {
                    break;
                }
            }
            drop(reader);
            stream.write_all(reply).unwrap();
            request.to_ascii_lowercase()
        })
    }

    #[test]
    fn the_access_token_goes_only_to_the_site() {
        let site = TcpListener::bind("127.0.0.1:0").unwrap();
        let site_origin = format!("http://{}", site.local_addr().unwrap());
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let other_origin = format!("http://{}", other.local_addr().unwrap());
        let access = access_for(&site_origin);
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        let server = answer_get(site, ok);
        let raw = send_raw_with_access(
            Some(&access),
            "GET",
            &format!("{site_origin}/x"),
            None,
            &[],
            None,
            Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(raw.status, 200);
        let request = server.join().unwrap();
        assert!(request.contains("cf-access-client-id: synthetic-id.access"));
        assert!(request.contains("cf-access-client-secret: synthetic-secret"));
        let server = answer_get(other, ok);
        send_raw_with_access(
            Some(&access),
            "GET",
            &format!("{other_origin}/x"),
            None,
            &[],
            None,
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(!server.join().unwrap().contains("cf-access-client"));
    }

    #[test]
    fn a_cross_origin_redirect_is_not_followed_with_the_token() {
        let site = TcpListener::bind("127.0.0.1:0").unwrap();
        let site_origin = format!("http://{}", site.local_addr().unwrap());
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let reply: &'static [u8] = Box::leak(
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{}/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                target.local_addr().unwrap()
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let server = answer_get(site, reply);
        let raw = send_raw_with_access(
            Some(&access_for(&site_origin)),
            "GET",
            &format!("{site_origin}/x"),
            None,
            &[],
            None,
            Duration::from_secs(3),
        )
        .unwrap();
        assert_eq!(raw.status, 302);
        server.join().unwrap();
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn access_login_and_block_page_are_reported_as_access() {
        for reply in [
            &b"HTTP/1.1 302 Found\r\nLocation: https://team.cloudflareaccess.com/cdn-cgi/access/login/site\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..],
            &b"HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\nContent-Type: text/html\r\nContent-Length: 63\r\nConnection: close\r\n\r\n<html><head><title>Forbidden | Cloudflare Access</title></head>"[..],
        ] {
            let site = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/x", site.local_addr().unwrap());
            let server = answer_get(site, reply);
            let error = send_raw_with_access(None, "GET", &url, None, &[], None, Duration::from_secs(3)).err();
            server.join().unwrap();
            assert_eq!(error, Some(RawError::AccessBlocked));
        }
        assert_eq!(RawError::AccessBlocked.cause(), "cloudflare_access");
    }

    /// Callers of `send_blocking` (sign-in, refresh, whoami) see what to
    /// set, not a bare "unreachable".
    #[test]
    fn a_blocked_json_request_carries_the_access_message() {
        let page = include_str!("../../tests/fixtures/cloudflare-access/403-head.html");
        let reply: &'static [u8] = Box::leak(
            format!("HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len())
                .into_bytes()
                .into_boxed_slice(),
        );
        let site = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/cloud/api/v1/auth/whoami",
            site.local_addr().unwrap()
        );
        let server = answer_get(site, reply);
        let error = send_blocking("GET", &url, None, None, Duration::from_secs(3)).unwrap_err();
        server.join().unwrap();
        let message = error.access_blocked().unwrap();
        assert!(
            message.starts_with("blocked by Cloudflare Access"),
            "{message}"
        );
        assert_eq!(error.to_string(), message);
        let cloud = crate::relay::cloud_session::CloudError::from(error);
        assert!(cloud
            .to_string()
            .starts_with("blocked by Cloudflare Access"));
        assert_eq!(
            Unreachable::from_raw(&url, RawError::TimedOut).access_blocked(),
            None
        );
    }
}
