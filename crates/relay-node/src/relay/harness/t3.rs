//! Paired T3 Code UI threads, discovered and messaged over loopback MCP.
//! Hosts install T3CodeAccess; credentials stay in the host credential store.
//! No threads are launched or stopped by this adapter.

mod mcp;
#[cfg(test)]
mod tests;
pub(crate) mod ui;
pub use mcp::{reply_message, CallError, Connection, HttpReply, McpHttp, PostError, SystemMcpHttp};

use super::HarnessContext;
use crate::relay::inject::InjectOutcome;
use crate::relay::store::{SessionKind, Target};
use crate::relay::workspace::Secret;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// The variable T3 Code sets in each Claude thread's process to that
/// thread's id (`PortScanner.AGENT_THREAD_ENV`).
pub const THREAD_ENV: &str = "T3CODE_THREAD_ID";

/// The oldest T3 Code server whose tools this adapter was written against.
pub const VERSION_FLOOR: (u64, u64, u64) = (0, 1, 14);

/// The MCP protocol revision spoken; T3 Code serves it with sessions.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// The tools this adapter calls. A server missing one is unusable.
pub const REQUIRED_TOOLS: [&str; 5] = [
    "t3_environment_read",
    "t3_project_list",
    "t3_thread_list",
    "t3_thread_send",
    "t3_thread_read",
];

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a sign-in T3 Code refused keeps messages waiting before the
/// next try, doubling up to `AUTH_BACKOFF_MAX` while it stays refused.
const AUTH_BACKOFF: Duration = Duration::from_secs(60);
const AUTH_BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);
/// At most this many bytes of one reply are read.
const MAX_REPLY: u64 = 8 << 20;

// ---------------------------------------------------------------------------
// The plugin seam.

/// What a build of the core gives the T3 Code adapter: an unsupported
/// internal seam, like the daemon's other plugins
/// (`daemon::plugins::AccountPlugin`). The build keeps the credential (the
/// desktop in its keychain); the core never stores it.
pub trait T3CodeAccess: Send + Sync + 'static {
    /// The `/mcp` sign-in to use now, or `None` while the person has not
    /// connected T3 Code or turned it off. Called before every operation,
    /// so a sign-in again takes effect at once.
    fn credential(&self) -> Option<T3Credential>;
}

/// One `/mcp` sign-in.
#[derive(Clone, Debug)]
pub struct T3Credential {
    /// T3 Code's MCP endpoint on this computer, such as
    /// `http://127.0.0.1:3773/mcp`.
    pub mcp_url: String,
    /// The OAuth access token T3 Code issued for an MCP client.
    pub token: Secret,
    /// Names the OAuth sign-in `token` belongs to, never the token itself:
    /// T3 Code dedupes a `clientRequestId` only within one sign-in.
    pub sign_in: String,
}

static INSTALLED: RwLock<Option<Arc<dyn T3CodeAccess>>> = RwLock::new(None);

/// Installs a build's T3 Code access: harness contexts made after this
/// (`HarnessContext::system`) carry it for discovery and inbound delivery.
pub fn install(access: impl T3CodeAccess) {
    *INSTALLED.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(access));
}

/// The installed T3 Code access, if a build installed one.
pub(super) fn installed() -> Option<Arc<dyn T3CodeAccess>> {
    INSTALLED.read().unwrap_or_else(|e| e.into_inner()).clone()
}

// ---------------------------------------------------------------------------
pub fn target_id(environment_id: &str, thread_id: &str) -> String {
    format!("{environment_id}/{thread_id}")
}

pub(crate) fn split_target(id: &str) -> Option<(&str, &str)> {
    let (environment, thread) = id.split_once('/')?;
    (is_part(environment) && is_part(thread)).then_some((environment, thread))
}

fn is_part(part: &str) -> bool {
    (1..=128).contains(&part.len())
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

/// Whether `id` has a T3 Code thread target's shape.
pub fn is_target_id(id: &str) -> bool {
    split_target(id).is_some()
}

// ---------------------------------------------------------------------------
// Loopback and version.

/// `url` with its host as the loopback address to connect to, or why it is
/// refused: only plain `http` to `127.0.0.1`, `[::1]`, or `localhost` when
/// every address it resolves to is loopback.
pub fn loopback_url(url: &str) -> Result<String, String> {
    loopback_url_with(url, &|host, port| {
        (host, port)
            .to_socket_addrs()
            .map(|addrs| addrs.collect())
            .unwrap_or_default()
    })
}

pub(crate) fn loopback_url_with(
    url: &str,
    resolve: &dyn Fn(&str, u16) -> Vec<SocketAddr>,
) -> Result<String, String> {
    let refused = |why: &str| {
        Err(format!(
            "T3 Code's MCP address must be plain HTTP on this computer's loopback ({why})"
        ))
    };
    let Some(rest) = url.strip_prefix("http://") else {
        return refused("not an http:// address");
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.contains('@') || path.contains('#') {
        return refused("credentials or a fragment in the address");
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, after)) = bracketed.split_once(']') else {
            return refused("a malformed host");
        };
        let port = match after.strip_prefix(':') {
            Some(port) => port,
            None if after.is_empty() => "80",
            None => return refused("a malformed port"),
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, port),
            None => (authority, "80"),
        }
    };
    let Ok(port) = port.parse::<u16>() else {
        return refused("a malformed port");
    };
    let address: IpAddr = match host {
        "127.0.0.1" => IpAddr::from([127, 0, 0, 1]),
        "::1" => IpAddr::from([0u16, 0, 0, 0, 0, 0, 0, 1]),
        host if host.eq_ignore_ascii_case("localhost") => {
            let addresses = resolve("localhost", port);
            if addresses.is_empty() {
                return refused("localhost resolves to no address");
            }
            if !addresses.iter().all(|address| address.ip().is_loopback()) {
                return refused("localhost resolves to an address that is not loopback");
            }
            addresses
                .iter()
                .find(|address| address.is_ipv4())
                .unwrap_or(&addresses[0])
                .ip()
        }
        _ => return refused("not 127.0.0.1, ::1 or localhost"),
    };
    Ok(match address {
        IpAddr::V4(v4) => format!("http://{v4}:{port}{path}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}{path}"),
    })
}

/// The leading `major.minor.patch` of a version string.
pub fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().trim_start_matches('v').splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch: String = parts
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some((major, minor, patch.parse().ok()?))
}

// ---------------------------------------------------------------------------
// The adapter.

/// T3 Code on this computer, through its installed access plugin.
pub struct T3Adapter {
    pub access: Option<Arc<dyn T3CodeAccess>>,
    pub http: Arc<dyn McpHttp>,
    pub timeout: Duration,
    ui_threads: Mutex<ui::UiThreads>,
    ui_directories: Mutex<ui::UiDirectories>,
    /// The last target attempted by the bounded UI archive scan.
    ui_archive_after: Mutex<Option<Target>>,
    /// While set, T3 Code refused the sign-in: nothing is sent until then
    /// unless the sign-in changes.
    signed_out: Mutex<Option<SignedOut>>,
}

struct SignedOut {
    pairing: String,
    until: Instant,
    backoff: Duration,
}

impl T3Adapter {
    /// One adapter is shared by the session directory and message injector.
    pub(crate) fn for_context(cx: &HarnessContext) -> Option<Arc<Self>> {
        Some(Arc::new(Self::with(
            Some(cx.t3_code.clone()?),
            Arc::new(SystemMcpHttp),
        )))
    }

    fn with(access: Option<Arc<dyn T3CodeAccess>>, http: Arc<dyn McpHttp>) -> Self {
        Self {
            access,
            http,
            timeout: REQUEST_TIMEOUT,
            ui_threads: Default::default(),
            ui_directories: Default::default(),
            ui_archive_after: Default::default(),
            signed_out: Default::default(),
        }
    }

    fn credential(&self) -> Option<T3Credential> {
        self.access.as_ref()?.credential()
    }

    fn gate_key(credential: &T3Credential) -> String {
        format!("{}\n{}", credential.mcp_url, credential.sign_in)
    }

    /// Whether a refused sign-in still holds messages back.
    fn held_back(&self, credential: &T3Credential) -> bool {
        let mut signed_out = self.signed_out.lock().unwrap_or_else(|e| e.into_inner());
        match signed_out.as_ref() {
            Some(state) if state.pairing != Self::gate_key(credential) => {
                *signed_out = None;
                false
            }
            Some(state) => Instant::now() < state.until,
            None => false,
        }
    }

    fn note_sign_in(&self, credential: &T3Credential, refused: bool) {
        let mut signed_out = self.signed_out.lock().unwrap_or_else(|e| e.into_inner());
        if !refused {
            *signed_out = None;
            return;
        }
        let backoff = match signed_out.as_ref() {
            Some(state) if state.pairing == Self::gate_key(credential) => {
                (state.backoff * 2).min(AUTH_BACKOFF_MAX)
            }
            _ => AUTH_BACKOFF,
        };
        *signed_out = Some(SignedOut {
            pairing: Self::gate_key(credential),
            until: Instant::now() + backoff,
            backoff,
        });
    }

    /// A gated connection: the server's version and tools pass, and its
    /// environment id, which is returned.
    fn connect(&self, credential: &T3Credential) -> Result<(Connection<'_>, String), CallError> {
        if self.held_back(credential) {
            return Err(CallError::SignInBackoff);
        }
        let result = self.open_checked(credential);
        self.auth_result(credential, &result);
        result
    }

    // A successful handshake/catalog read cannot prove a previously refused
    // queue operation is authorized. Only an actual queued message clears
    // that history; a new URL/sign-in pairing starts fresh immediately.
    fn auth_result<T>(&self, credential: &T3Credential, result: &Result<T, CallError>) {
        match result {
            Err(CallError::SignIn(_)) => self.note_sign_in(credential, true),
            _ => {}
        }
    }

    fn open_checked(
        &self,
        credential: &T3Credential,
    ) -> Result<(Connection<'_>, String), CallError> {
        let mut connection = Connection::open(self.http.as_ref(), credential, self.timeout)?;
        let version_ok = parse_version(&connection.version).is_some_and(|v| v >= VERSION_FLOOR);
        if !version_ok {
            let (major, minor, patch) = VERSION_FLOOR;
            let reason = format!(
                "T3 Code {} is older than {major}.{minor}.{patch}, the oldest Agent Relay drives",
                if connection.version.is_empty() {
                    "of unknown version"
                } else {
                    &connection.version
                }
            );
            return Err(CallError::Refused(reason));
        }
        let tools = connection.tool_names()?;
        let missing: Vec<&str> = REQUIRED_TOOLS
            .iter()
            .copied()
            .filter(|tool| !tools.contains(*tool))
            .collect();
        if !missing.is_empty() {
            let reason = format!(
                "T3 Code {} does not offer {} to Agent Relay's sign-in",
                connection.version,
                missing.join(", ")
            );
            return Err(CallError::Refused(reason));
        }
        let environment = connection.call("t3_environment_read", json!({}))?;
        let Some(environment_id) = environment
            .get("environmentId")
            .and_then(Value::as_str)
            .filter(|id| is_part(id))
            .map(str::to_string)
        else {
            return Err(CallError::Refused("T3 Code named no environment".into()));
        };
        Ok((connection, environment_id))
    }

    /// A gated connection to the environment `target` belongs to.
    fn connect_to(
        &self,
        credential: &T3Credential,
        target: &Target,
    ) -> Result<(Connection<'_>, String), Refusal> {
        let Some((environment, thread)) = split_target(&target.id) else {
            return Err(Refusal::Permanent(format!(
                "{} is not a T3 Code thread",
                target.id
            )));
        };
        let (connection, current) = self.connect(credential).map_err(Refusal::Call)?;
        if current != environment {
            return Err(Refusal::Permanent(format!(
                "T3 Code at this address is environment {current}, not {environment}, where the thread runs"
            )));
        }
        Ok((connection, thread.to_string()))
    }
}

/// Why an operation on an existing thread cannot go ahead.
enum Refusal {
    /// It never can: the thread is not this server's.
    Permanent(String),
    Call(CallError),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Permanent(why) => f.write_str(why),
            Refusal::Call(error) => error.fmt(f),
        }
    }
}

impl T3Adapter {
    fn queue_message(
        &self,
        connection: &mut Connection<'_>,
        credential: &T3Credential,
        thread: &str,
        delivery_id: &str,
        text: &str,
    ) -> InjectOutcome {
        let sent = connection.call(
            "t3_thread_send",
            json!({
                "threadId": thread,
                "message": text,
                "mode": "queue",
                "clientRequestId": delivery_id,
            }),
        );
        if let Err(CallError::SignIn(_)) = sent {
            self.note_sign_in(credential, true);
        }
        match sent {
            Ok(answer)
                if answer["threadId"].as_str() == Some(thread)
                    && matches!(
                        answer["delivery"].as_str(),
                        Some("started" | "queued" | "steered" | "restarted")
                    ) =>
            {
                self.note_sign_in(credential, false);
                InjectOutcome::Delivered
            }
            Ok(_) => InjectOutcome::InDoubt("T3 Code returned an unexpected queue receipt.".into()),
            Err(CallError::Lost(why)) => InjectOutcome::InDoubt(format!(
                "T3 Code may have queued the message ({why}); it is not sent again"
            )),
            Err(CallError::Tool { code, message }) => {
                InjectOutcome::Refused(format!("T3 Code refused the message: {message} ({code})"))
            }
            Err(error) => not_sent(error),
        }
    }
}

/// Why messages wait while T3 Code refuses the sign-in. Signing in again
/// starts a new sign-in, whose `clientRequestId`s are new to T3 Code: a
/// message in doubt before it stays in doubt.
pub const SIGN_IN_NEEDED: &str = "T3 Code needs Agent Relay signed in again; messages wait until then (any message already in doubt stays in doubt)";

/// What a failure before anything was sent means for a message.
fn not_sent(error: CallError) -> InjectOutcome {
    match error {
        CallError::SignIn(_) | CallError::SignInBackoff => {
            InjectOutcome::Waiting(SIGN_IN_NEEDED.into())
        }
        CallError::NotSent(_) | CallError::Refused(_) => InjectOutcome::Waiting(error.to_string()),
        // Only reading the environment came before the send: nothing was sent.
        CallError::Lost(_) | CallError::Tool { .. } => InjectOutcome::Waiting(error.to_string()),
    }
}
