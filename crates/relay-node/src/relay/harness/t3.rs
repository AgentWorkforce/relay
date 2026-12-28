//! T3 Code, driven through its own backend. A spawned agent is a T3 Code
//! thread that Agent Relay launches through the `/mcp` server of a running
//! T3 Code (`t3 serve`, the desktop app's bundled server, or the background
//! service), and messages, watches and stops through the same server. Opt-in
//! and off by default: the registry has this adapter only when a build of
//! the core installs a [`T3CodeAccess`] plugin (`install`), which no build
//! does yet. The apps are never told about it (`harness::OPT_IN`).
//!
//! Everything here is read from T3 Code's source (pingdotgg/t3code
//! 79af041, server 0.1.14) and checked against a fake `/mcp` server in the
//! unit tests, never against a live T3 Code.
//!
//! - **Route.** MCP over streamable HTTP, protocol `2025-06-18`:
//!   `initialize`, `notifications/initialized`, `tools/list`, then
//!   `tools/call`. Not the `t3 thread` CLI: it mints a two-minute session
//!   of its own, takes no `clientRequestId` and no runtime mode, so a retry
//!   can start a thread twice.
//! - **Credential.** An MCP client session T3 Code issued by OAuth (browser
//!   approval or a `t3 auth pairing create` code): a plain bearer for
//!   `/mcp` only, valid for 30 days, with no refresh grant. The plugin holds
//!   it (the desktop's keychain, never the core's store); this module never
//!   writes, logs or sends it anywhere but that `/mcp`.
//! - **Loopback only, plain HTTP.** `http://127.0.0.1`, `http://[::1]`, or
//!   `http://localhost` when every address it resolves to is loopback.
//! - **Gate.** `serverInfo.version` at least [`VERSION_FLOOR`] and every tool
//!   in [`REQUIRED_TOOLS`] listed; otherwise the harness is unusable, with
//!   the reason.
//! - **Identity.** A thread is `<environmentId>/<threadId>`
//!   (`SessionKind::T3`). Every connection reads the server's environment
//!   (`t3_environment_read`); a server that is another environment is
//!   never sent anything for the thread.
//! - **Full access only.** T3 Code's MCP server cannot approve a permission
//!   request (`t3_pending_request` "cannot approve a permission request"), so
//!   a thread that asked would wait for a person forever. A thread starts
//!   in `full-access`, and only once the plugin says the person agreed.
//! - **Claude only.** A Claude thread's process carries `T3CODE_THREAD_ID`,
//!   which is how discovery leaves the threads this adapter owns to it
//!   ([`owns_thread`], `claude::app::is_t3_chat`). T3 Code's Codex threads
//!   share one app-server whose environment names no thread, so they cannot
//!   be told apart, and are never started.
//! - **Sending.** `t3_thread_send` in `queue` mode with the delivery's id as
//!   `clientRequestId`. T3 Code dedupes that id only within one OAuth
//!   sign-in, so a send whose answer was lost is in doubt and never sent
//!   again, by this adapter or after a sign-in again.

#[cfg(test)]
mod tests;
pub(crate) mod ui;

use super::{
    Builtin, Descriptor, FullAccess, HarnessAdapter, HarnessContext, HarnessId, Installed,
    SpawnFacet,
};
use crate::relay::inject::InjectOutcome;
use crate::relay::spawn::intents::Intent;
use crate::relay::spawn::launch::{
    Launch, LaunchError, Launched, Message, SpawnedProcess, Started, TaskHandoff,
};
use crate::relay::spawn::lifecycle::Observation;
use crate::relay::spawn::observe::Watched;
use crate::relay::state::{ProcessLiveness, WorkState};
use crate::relay::store::{SessionKind, Target};
use crate::relay::workspace::Secret;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

pub const ID: HarnessId = HarnessId("t3");

pub const DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    label: "T3 Code",
    full_access: Some(FullAccess {
        detail: "Spawned T3 Code threads run in T3 Code's Full access mode. Off is not offered yet: T3 Code's MCP server cannot answer approval requests.",
        default: true,
    }),
    billing: false,
};

pub const BUILTIN: Builtin = Builtin {
    descriptor: &DESCRIPTOR,
    adapter,
};

fn adapter(cx: &HarnessContext) -> Arc<dyn HarnessAdapter> {
    T3Adapter::for_context(cx).expect("T3 adapter requires the access plugin")
}

/// The variable T3 Code sets in each Claude thread's process to that
/// thread's id (`PortScanner.AGENT_THREAD_ENV`).
pub const THREAD_ENV: &str = "T3CODE_THREAD_ID";

/// The oldest T3 Code server whose tools this adapter was written against.
pub const VERSION_FLOOR: (u64, u64, u64) = (0, 1, 14);

/// The MCP protocol revision spoken; T3 Code serves it with sessions.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// The tools this adapter calls. A server missing one is unusable.
pub const REQUIRED_TOOLS: [&str; 7] = [
    "t3_environment_read",
    "t3_project_list",
    "orchestrator_capabilities",
    "t3_thread_launch",
    "t3_thread_send",
    "t3_thread_read",
    "t3_thread_interrupt",
];

/// T3 Code's driver kind for Claude (`contracts/model.ts`).
pub const CLAUDE_DRIVER: &str = "claudeAgent";

/// Why a launch is refused when only other providers could run it.
pub const CLAUDE_ONLY: &str = "Codex threads in T3 Code can't be kept from double delivery yet, so Agent Relay starts only Claude threads there, and this T3 Code has no Claude provider";

/// Why a thread cannot be opened in the app on Windows.
pub const NO_WINDOWS_LINKS: &str =
    "T3 Code registers no t3code:// link handler on Windows, so a thread cannot be opened in the app from Agent Relay there";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a sign-in T3 Code refused keeps messages waiting before the
/// next try, doubling up to `AUTH_BACKOFF_MAX` while it stays refused.
const AUTH_BACKOFF: Duration = Duration::from_secs(60);
const AUTH_BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);
/// How long a passed or failed gate is believed.
const GATE_TTL: Duration = Duration::from_secs(5 * 60);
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
    /// The environment verified when this sign-in was authorized. When
    /// bound, a different environment at the same URL cannot use this
    /// pairing for discovery, delivery or Full access launches.
    pub expected_environment: Option<String>,
    /// The person agreed that threads Agent Relay starts in T3 Code run in
    /// Full access.
    pub full_access: bool,
}

static INSTALLED: RwLock<Option<Arc<dyn T3CodeAccess>>> = RwLock::new(None);

/// Installs a build's T3 Code access: harness contexts made after this
/// (`HarnessContext::system`) carry it, so their registries offer T3 Code.
pub fn install(access: Arc<dyn T3CodeAccess>) {
    *INSTALLED.write().unwrap_or_else(|e| e.into_inner()) = Some(access);
}

/// The installed T3 Code access, if a build installed one.
pub fn installed() -> Option<Arc<dyn T3CodeAccess>> {
    INSTALLED.read().unwrap_or_else(|e| e.into_inner()).clone()
}

// ---------------------------------------------------------------------------
// Owned threads, which discovery leaves alone.

static OWNED_THREADS: RwLock<BTreeSet<String>> = RwLock::new(BTreeSet::new());

/// Whether `thread_id` is a T3 Code thread this core started and still
/// drives: its Claude process is this adapter's agent, never a session of
/// its own (`claude::app::is_t3_chat`). Relay's detection of T3 Code chats
/// it did not start is unchanged.
pub fn owns_thread(thread_id: &str) -> bool {
    OWNED_THREADS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .contains(thread_id)
}

pub(crate) fn note_owned(thread_id: &str, owned: bool) {
    let mut threads = OWNED_THREADS.write().unwrap_or_else(|e| e.into_inner());
    if owned {
        threads.insert(thread_id.to_string());
    } else {
        threads.remove(thread_id);
    }
}

/// One thread this adapter started, as the owned-threads file keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedThread {
    pub environment_id: String,
    pub thread_id: String,
    /// The link T3 Code gave for the thread, when it gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct OwnedFile {
    threads: Vec<OwnedThread>,
}

/// The threads this adapter started, kept in a private file under the app
/// data folder and swapped into place whole (`platform::fs::write_private`:
/// 0600 in 0700 folders on Unix; on Windows the app data folder's inherited
/// access list, as for the core's other private files).
struct Owned {
    path: PathBuf,
    threads: Mutex<BTreeMap<String, OwnedThread>>,
}

impl Owned {
    fn load(path: PathBuf) -> Owned {
        let threads: BTreeMap<String, OwnedThread> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<OwnedFile>(&bytes).ok())
            .map(|file| {
                file.threads
                    .into_iter()
                    .map(|thread| (target_id(&thread.environment_id, &thread.thread_id), thread))
                    .collect()
            })
            .unwrap_or_default();
        for thread in threads.values() {
            note_owned(&thread.thread_id, true);
        }
        Owned {
            path,
            threads: Mutex::new(threads),
        }
    }

    fn get(&self, target_id: &str) -> Option<OwnedThread> {
        self.threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(target_id)
            .cloned()
    }

    fn contains(&self, target_id: &str) -> bool {
        self.get(target_id).is_some()
    }

    /// Records `thread`, on disk first: a thread the file does not hold is
    /// not claimed.
    fn add(&self, thread: OwnedThread) -> Result<(), String> {
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = threads.clone();
        next.insert(
            target_id(&thread.environment_id, &thread.thread_id),
            thread.clone(),
        );
        self.write(&next)?;
        *threads = next;
        note_owned(&thread.thread_id, true);
        Ok(())
    }

    fn remove(&self, target_id: &str) {
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        let Some(thread) = threads.get(target_id).cloned() else {
            return;
        };
        let mut next = threads.clone();
        next.remove(target_id);
        // A file that cannot be rewritten keeps the thread owned: delivery
        // stops, but discovery still leaves its process alone.
        if self.write(&next).is_ok() {
            *threads = next;
            note_owned(&thread.thread_id, false);
        }
    }

    fn write(&self, threads: &BTreeMap<String, OwnedThread>) -> Result<(), String> {
        let file = OwnedFile {
            threads: threads.values().cloned().collect(),
        };
        let bytes = serde_json::to_vec_pretty(&file).map_err(|error| error.to_string())?;
        crate::platform::fs::write_private(&self.path, &bytes)
    }
}

// ---------------------------------------------------------------------------
// Identity.

/// `<environmentId>/<threadId>`, a `SessionKind::T3` target's id.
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
// HTTP and MCP.

/// One HTTP reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    /// `Mcp-Session-Id`.
    pub session: Option<String>,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Why a POST has no reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostError {
    /// The request certainly never reached the server (nothing listens,
    /// the address cannot be used).
    NotSent(String),
    /// It may have reached the server, which may have acted on it.
    Lost(String),
}

/// POSTs to `/mcp`; the seam the tests replace only to break connections.
pub trait McpHttp: Send + Sync {
    fn post(
        &self,
        url: &str,
        token: &Secret,
        session: Option<&str>,
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpReply, PostError>;
}

/// HTTP/1.1 with `ureq`: no proxy, no redirects.
pub struct SystemMcpHttp;

impl McpHttp for SystemMcpHttp {
    fn post(
        &self,
        url: &str,
        token: &Secret,
        session: Option<&str>,
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpReply, PostError> {
        use std::io::Read;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(timeout.min(Duration::from_secs(5)))
            .timeout(timeout)
            .redirects(0)
            .build();
        let mut request = agent
            .post(url)
            .set("authorization", &format!("Bearer {}", token.expose()))
            .set("content-type", "application/json")
            .set("accept", "application/json, text/event-stream")
            .set("mcp-protocol-version", PROTOCOL_VERSION);
        if let Some(session) = session {
            request = request.set("mcp-session-id", session);
        }
        let response = match request.send_bytes(body) {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(transport)) => {
                let message = transport.kind().to_string();
                return Err(match transport.kind() {
                    ureq::ErrorKind::Dns
                    | ureq::ErrorKind::ConnectionFailed
                    | ureq::ErrorKind::InvalidUrl
                    | ureq::ErrorKind::UnknownScheme
                    | ureq::ErrorKind::InsecureRequestHttpsOnly => PostError::NotSent(message),
                    _ => PostError::Lost(message),
                });
            }
        };
        let status = response.status();
        let session = response.header("mcp-session-id").map(str::to_string);
        let content_type = response.content_type().to_string();
        let mut body = Vec::new();
        response
            .into_reader()
            .take(MAX_REPLY)
            .read_to_end(&mut body)
            .map_err(|error| PostError::Lost(error.kind().to_string()))?;
        Ok(HttpReply {
            status,
            session,
            content_type,
            body,
        })
    }
}

/// Why a call to T3 Code failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The request never reached T3 Code: it is not running there.
    NotSent(String),
    /// T3 Code refused the sign-in (401 or 403): nothing was done.
    SignIn(u16),
    /// A preceding sign-in refusal is still in backoff.
    SignInBackoff,
    /// The request may have reached T3 Code and been acted on.
    Lost(String),
    /// T3 Code answered, refusing the request: nothing was done.
    Refused(String),
    /// The tool ran and failed, with T3 Code's code and message.
    Tool { code: String, message: String },
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::NotSent(why) => write!(f, "T3 Code is not reachable ({why})"),
            CallError::SignIn(status) => write!(
                f,
                "T3 Code refused Agent Relay's sign-in (HTTP {status}); connect T3 Code again"
            ),
            CallError::SignInBackoff => f.write_str(SIGN_IN_NEEDED),
            CallError::Lost(why) => write!(f, "T3 Code's answer was lost ({why})"),
            CallError::Refused(why) => write!(f, "T3 Code refused the request ({why})"),
            CallError::Tool { code, message } => write!(f, "T3 Code: {message} ({code})"),
        }
    }
}

/// The JSON-RPC message answering request `id` in a reply body: the body
/// itself, or one of its `text/event-stream` events.
pub fn reply_message(reply: &HttpReply, id: u64) -> Option<Value> {
    let text = String::from_utf8_lossy(&reply.body);
    if reply.content_type.starts_with("text/event-stream") {
        let mut data = String::new();
        let mut found = None;
        let mut flush = |data: &mut String| {
            if found.is_none() && !data.is_empty() {
                if let Ok(message) = serde_json::from_str::<Value>(data) {
                    if message.get("id").and_then(Value::as_u64) == Some(id) {
                        found = Some(message);
                    }
                }
            }
            data.clear();
        };
        for line in text.lines() {
            if line.is_empty() {
                flush(&mut data);
            } else if let Some(value) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value.strip_prefix(' ').unwrap_or(value));
            }
        }
        flush(&mut data);
        found
    } else {
        serde_json::from_str::<Value>(&text)
            .ok()
            .filter(|message| message.get("id").and_then(Value::as_u64) == Some(id))
    }
}

/// One MCP session with one T3 Code server.
pub struct Connection<'a> {
    http: &'a dyn McpHttp,
    url: String,
    token: Secret,
    session: Option<String>,
    next_id: u64,
    timeout: Duration,
    /// `serverInfo.version`.
    pub version: String,
}

impl<'a> Connection<'a> {
    /// Opens a session: `initialize` then `notifications/initialized`.
    pub fn open(
        http: &'a dyn McpHttp,
        credential: &T3Credential,
        timeout: Duration,
    ) -> Result<Connection<'a>, CallError> {
        let url = loopback_url(&credential.mcp_url).map_err(CallError::Refused)?;
        let mut connection = Connection {
            http,
            url,
            token: credential.token.clone(),
            session: None,
            next_id: 1,
            timeout,
            version: String::new(),
        };
        let initialized = connection.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "agent-relay", "version": env!("CARGO_PKG_VERSION")},
            }),
        )?;
        connection.version = initialized
            .pointer("/serverInfo/version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        connection.notify("notifications/initialized")?;
        Ok(connection)
    }

    fn post(&mut self, body: &Value) -> Result<HttpReply, CallError> {
        let bytes =
            serde_json::to_vec(body).map_err(|error| CallError::Refused(error.to_string()))?;
        let reply = self
            .http
            .post(
                &self.url,
                &self.token,
                self.session.as_deref(),
                &bytes,
                self.timeout,
            )
            .map_err(|error| match error {
                PostError::NotSent(why) => CallError::NotSent(why),
                PostError::Lost(why) => CallError::Lost(why),
            })?;
        if let Some(session) = &reply.session {
            self.session = Some(session.clone());
        }
        match reply.status {
            200..=299 => Ok(reply),
            401 | 403 => Err(CallError::SignIn(reply.status)),
            // A server error may come after the tool acted.
            500..=599 => Err(CallError::Lost(format!("HTTP {}", reply.status))),
            status => Err(CallError::Refused(format!("HTTP {status}"))),
        }
    }

    fn notify(&mut self, method: &str) -> Result<(), CallError> {
        self.post(&json!({"jsonrpc": "2.0", "method": method}))
            .map(|_| ())
    }

    /// One JSON-RPC request's `result`.
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, CallError> {
        let id = self.next_id;
        self.next_id += 1;
        let reply =
            self.post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let Some(message) = reply_message(&reply, id) else {
            return Err(CallError::Lost(
                "no answer to the request in T3 Code's reply".into(),
            ));
        };
        if let Some(error) = message.get("error") {
            let text = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("JSON-RPC error");
            return Err(CallError::Refused(text.to_string()));
        }
        message
            .get("result")
            .cloned()
            .ok_or_else(|| CallError::Lost("an answer without a result".into()))
    }

    /// Every tool name the server lists.
    pub fn tool_names(&mut self) -> Result<BTreeSet<String>, CallError> {
        let mut names = BTreeSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = self.request("tools/list", params)?;
            for tool in page
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(name) = tool.get("name").and_then(Value::as_str) {
                    names.insert(name.to_string());
                }
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(names)
    }

    /// Calls `tool`: its structured result, or its failure.
    pub fn call(&mut self, tool: &str, arguments: Value) -> Result<Value, CallError> {
        let result = self.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
        let payload = result.get("structuredContent").cloned().or_else(|| {
            result
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .and_then(|text| serde_json::from_str(text).ok())
        });
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let text = || {
                result
                    .pointer("/content/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or("the tool failed")
                    .to_string()
            };
            let field = |key: &str| {
                payload
                    .as_ref()
                    .and_then(|payload| payload.get(key))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            return Err(CallError::Tool {
                code: field("code").unwrap_or_else(|| "tool_failed".into()),
                message: field("message").unwrap_or_else(text),
            });
        }
        payload.ok_or_else(|| CallError::Lost(format!("{tool} answered without a result")))
    }
}

// ---------------------------------------------------------------------------
// The adapter.

/// A gate verdict: the address and sign-in it is for, when it was reached,
/// and the environment id or why T3 Code there is unusable.
type Gate = (String, Instant, Result<String, String>);

/// T3 Code on this computer, through its installed access plugin.
pub struct T3Adapter {
    pub access: Option<Arc<dyn T3CodeAccess>>,
    pub http: Arc<dyn McpHttp>,
    pub timeout: Duration,
    owned: Owned,
    ui_threads: Mutex<ui::UiThreads>,
    ui_directories: Mutex<ui::UiDirectories>,
    /// The last gate verdict, by MCP address and sign-in: the environment
    /// id, or why T3 Code there is unusable.
    gate: Mutex<Option<Gate>>,
    /// While set, T3 Code refused the sign-in: nothing is sent until then
    /// unless the sign-in changes.
    signed_out: Mutex<Option<SignedOut>>,
    /// Whether this computer runs Windows, where T3 Code has no link handler.
    pub windows: bool,
}

struct SignedOut {
    sign_in: String,
    until: Instant,
    backoff: Duration,
}

/// Where the owned-threads file lives under the app data folder.
pub fn owned_path(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("t3-code").join("owned-threads.json")
}

impl T3Adapter {
    /// Share claims and auth backoff across the spawner, lifecycle observer,
    /// session directory and local injector for this core.
    pub(crate) fn for_context(cx: &HarnessContext) -> Option<Arc<Self>> {
        static ADAPTERS: Mutex<BTreeMap<PathBuf, Weak<T3Adapter>>> = Mutex::new(BTreeMap::new());

        let access = cx.t3_code.as_ref()?;
        let mut adapters = ADAPTERS.lock().unwrap_or_else(|e| e.into_inner());
        adapters.retain(|_, adapter| adapter.strong_count() > 0);
        if let Some(adapter) = adapters.get(&cx.app_data_dir).and_then(Weak::upgrade) {
            return Some(adapter);
        }
        let adapter = Arc::new(Self::with(
            Some(access.clone()),
            Arc::new(SystemMcpHttp),
            &cx.app_data_dir,
        ));
        adapters.insert(cx.app_data_dir.clone(), Arc::downgrade(&adapter));
        Some(adapter)
    }

    pub fn with(
        access: Option<Arc<dyn T3CodeAccess>>,
        http: Arc<dyn McpHttp>,
        app_data_dir: &Path,
    ) -> T3Adapter {
        T3Adapter {
            access,
            http,
            timeout: REQUEST_TIMEOUT,
            owned: Owned::load(owned_path(app_data_dir)),
            ui_threads: Mutex::new(ui::UiThreads::default()),
            ui_directories: Mutex::new(ui::UiDirectories::default()),
            gate: Mutex::new(None),
            signed_out: Mutex::new(None),
            windows: cfg!(windows),
        }
    }

    fn credential(&self) -> Option<T3Credential> {
        self.access.as_ref()?.credential()
    }

    fn launch_allowed(&self, credential: &T3Credential) -> bool {
        self.credential().is_some_and(|current| {
            current.full_access && Self::gate_key(&current) == Self::gate_key(credential)
        })
    }

    fn gate_key(credential: &T3Credential) -> String {
        format!("{}\n{}", credential.mcp_url, credential.sign_in)
    }

    /// The last gate failure still believed, for `detect`.
    fn gate_failure(&self, credential: &T3Credential) -> Option<String> {
        let gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        match gate.as_ref() {
            Some((key, at, Err(reason)))
                if *key == Self::gate_key(credential) && at.elapsed() < GATE_TTL =>
            {
                Some(reason.clone())
            }
            _ => None,
        }
    }

    fn remember_gate(&self, credential: &T3Credential, verdict: Result<String, String>) {
        *self.gate.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Self::gate_key(credential), Instant::now(), verdict));
    }

    /// Whether a refused sign-in still holds messages back.
    fn held_back(&self, credential: &T3Credential) -> bool {
        let mut signed_out = self.signed_out.lock().unwrap_or_else(|e| e.into_inner());
        match signed_out.as_ref() {
            Some(state) if state.sign_in != credential.sign_in => {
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
            Some(state) if state.sign_in == credential.sign_in => {
                (state.backoff * 2).min(AUTH_BACKOFF_MAX)
            }
            _ => AUTH_BACKOFF,
        };
        *signed_out = Some(SignedOut {
            sign_in: credential.sign_in.clone(),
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

    fn auth_result<T>(&self, credential: &T3Credential, result: &Result<T, CallError>) {
        match result {
            Ok(_) => self.note_sign_in(credential, false),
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
            self.remember_gate(credential, Err(reason.clone()));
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
            self.remember_gate(credential, Err(reason.clone()));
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
        if credential
            .expected_environment
            .as_ref()
            .is_some_and(|expected| expected != &environment_id)
        {
            let reason = "The local T3 Code environment changed. Reconnect T3 Code in Settings.";
            self.remember_gate(credential, Err(reason.into()));
            return Err(CallError::Refused(reason.into()));
        }
        self.remember_gate(credential, Ok(environment_id.clone()));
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

    /// The project whose workspace root is `directory`.
    fn project_for(
        &self,
        connection: &mut Connection,
        directory: &Path,
    ) -> Result<Value, LaunchError> {
        let mut cursor: Option<u64> = None;
        for _ in 0..100 {
            let mut arguments = json!({"limit": 100});
            if let Some(cursor) = cursor {
                arguments["cursor"] = json!(cursor);
            }
            let page = connection
                .call("t3_project_list", arguments)
                .map_err(launch_error)?;
            for project in page
                .get("projects")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let root = project
                    .get("workspaceRoot")
                    .and_then(Value::as_str)
                    .map(Path::new);
                if root.is_some_and(|root| same_folder(root, directory)) {
                    return Ok(project.clone());
                }
            }
            cursor = page.get("nextCursor").and_then(Value::as_u64);
            if cursor.is_none() {
                break;
            }
        }
        Err(LaunchError::Unavailable(format!(
            "{} is not a project in T3 Code; add it there first",
            directory.display()
        )))
    }

    /// A Claude model to run the thread with: the project's default when it
    /// is Claude, else the first Claude provider's favorite or first model.
    fn claude_model(
        &self,
        connection: &mut Connection,
        project: &Value,
    ) -> Result<Value, LaunchError> {
        let capabilities = connection
            .call("orchestrator_capabilities", json!({}))
            .map_err(launch_error)?;
        let claude: Vec<&Value> = capabilities
            .get("providers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|provider| {
                provider.get("driverKind").and_then(Value::as_str) == Some(CLAUDE_DRIVER)
            })
            .collect();
        let instance = |provider: &Value| {
            provider
                .get("providerInstanceId")
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        if let Some(default) = project
            .get("defaultModelSelection")
            .filter(|value| value.is_object())
        {
            let id = default.get("instanceId").and_then(Value::as_str);
            if id.is_some()
                && claude
                    .iter()
                    .any(|provider| instance(provider).as_deref() == id)
            {
                return Ok(default.clone());
            }
        }
        for provider in claude {
            let models: Vec<&Value> = provider
                .get("models")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .collect();
            let model = models
                .iter()
                .find(|model| model.get("favorite").and_then(Value::as_bool) == Some(true))
                .or(models.first())
                .and_then(|model| model.get("id").and_then(Value::as_str));
            if let (Some(instance), Some(model)) = (instance(provider), model) {
                return Ok(json!({"instanceId": instance, "model": model}));
            }
        }
        Err(LaunchError::Unavailable(CLAUDE_ONLY.into()))
    }

    /// The thread's status as an observation.
    fn observe_one(&self, connection: Option<&mut Connection>, agent: &Watched) -> Observation {
        let unknown = Observation {
            process: ProcessLiveness::Unknown,
            work: WorkState::Unknown,
            turn_in_progress: false,
        };
        let exited = Observation {
            process: ProcessLiveness::Exited,
            work: WorkState::Unknown,
            turn_in_progress: false,
        };
        if !self.owned.contains(&agent.target.id) {
            return exited;
        }
        let (Some(connection), Some((_, thread))) = (connection, split_target(&agent.target.id))
        else {
            return unknown;
        };
        let read = connection.call("t3_thread_read", json!({"threadId": thread, "limit": 1}));
        let detail = match read {
            Ok(read) => read.get("thread").cloned().unwrap_or(Value::Null),
            Err(CallError::Tool { code, .. }) if code.contains("not_found") => return exited,
            Err(_) => return unknown,
        };
        if detail.get("archived").and_then(Value::as_bool) == Some(true) {
            return exited;
        }
        let pending = detail
            .get("pendingRequestCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let work = thread_work(
            detail.get("status").and_then(Value::as_str).unwrap_or(""),
            pending,
        );
        Observation {
            process: ProcessLiveness::Running,
            work,
            turn_in_progress: matches!(work, WorkState::Working | WorkState::Waiting),
        }
    }

    /// Asks T3 Code to stop the thread as its Stop button does. `Ok` once
    /// T3 Code confirmed, or the thread is gone.
    fn interrupt(&self, target: &Target) -> Result<(), String> {
        let credential = self
            .credential()
            .ok_or("T3 Code is not connected to Agent Relay")?;
        let (mut connection, thread) = self
            .connect_to(&credential, target)
            .map_err(|refusal| refusal.to_string())?;
        let answer = connection.call(
            "t3_thread_interrupt",
            json!({
                "threadId": thread,
                "stop": true,
                "reason": "Released from Agent Relay",
                "clientRequestId": format!("relay-stop-{}", crate::relay::store::random_uuid()),
            }),
        );
        match answer {
            Ok(_) => Ok(()),
            Err(CallError::Tool { code, .. }) if code.contains("not_found") => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// The link that opens `target`'s thread in T3 Code, or why there is none.
    pub fn open_link(&self, target: &Target) -> Result<String, String> {
        if self.windows {
            return Err(NO_WINDOWS_LINKS.into());
        }
        self.owned
            .get(&target.id)
            .and_then(|thread| thread.link)
            .ok_or_else(|| "T3 Code gave no link for this thread".into())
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

/// What a T3 Code thread status means for its agent (`OrchestratorMcpThreadStatus`).
pub fn thread_work(status: &str, pending_requests: u64) -> WorkState {
    match status {
        "preparing" | "queued" | "starting" | "running" => WorkState::Working,
        // A run waits for its checkpoint, or for a person's answer.
        "waiting" if pending_requests > 0 => WorkState::Waiting,
        "waiting" => WorkState::Working,
        "idle" | "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back" => {
            WorkState::Idle
        }
        _ => WorkState::Unknown,
    }
}

fn same_folder(a: &Path, b: &Path) -> bool {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(a) == canonical(b)
}

fn launch_error(error: CallError) -> LaunchError {
    match error {
        CallError::Lost(_) => LaunchError::Failed(error.to_string()),
        _ => LaunchError::Unavailable(error.to_string()),
    }
}

impl HarnessAdapter for T3Adapter {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    /// No network: not connected is `No`; an address that is not loopback,
    /// or a gate that last failed, is `Unusable` with the reason.
    fn detect(&self) -> Installed {
        let Some(credential) = self.credential() else {
            return Installed::No;
        };
        if let Err(reason) = loopback_url(&credential.mcp_url) {
            return Installed::Unusable(reason);
        }
        if let Some(reason) = self.gate_failure(&credential) {
            return Installed::Unusable(reason);
        }
        Installed::Yes
    }

    fn spawn(&self) -> Option<&dyn SpawnFacet> {
        Some(self)
    }
}

impl SpawnFacet for T3Adapter {
    fn owns(&self, target: &Target) -> bool {
        target.kind == SessionKind::T3
    }

    /// `t3_thread_send` is the thread's own user turn.
    fn native_input(&self, target: &Target) -> bool {
        self.owns(target)
    }

    fn launch(&self, launch: &Launch, started: Started) -> Result<Launched, LaunchError> {
        let Some(credential) = self.credential() else {
            return Err(LaunchError::Unavailable(
                "T3 Code is not connected to Agent Relay".into(),
            ));
        };
        if !credential.full_access {
            return Err(LaunchError::Unavailable(
                "Agent Relay starts T3 Code threads only in Full access for now, and that was not agreed to".into(),
            ));
        }
        if launch.fork.is_some() {
            return Err(LaunchError::Unavailable(
                "a T3 Code thread cannot start as a copy of another session yet".into(),
            ));
        }
        let (mut connection, environment_id) = self.connect(&credential).map_err(launch_error)?;
        let project = self.project_for(&mut connection, &launch.directory)?;
        let Some(project_id) = project.get("id").and_then(Value::as_str) else {
            return Err(LaunchError::Failed(
                "T3 Code listed a project without an id".into(),
            ));
        };
        let model = self.claude_model(&mut connection, &project)?;
        let arguments = json!({
            "projectId": project_id,
            "title": format!("@{}", launch.name),
            "runtimeMode": "full-access",
            "modelSelection": model,
            "message": launch.text,
            "clientRequestId": launch.message_id,
        });
        if !self.launch_allowed(&credential) {
            return Err(LaunchError::Unavailable(
                "The T3 Code pairing or its Full access consent changed before launch.".into(),
            ));
        }
        // A lost answer is asked once more with the same clientRequestId,
        // which T3 Code answers with the same thread, but only within the
        // same sign-in; after that the launch is in doubt and not retried.
        let launched = match connection.call("t3_thread_launch", arguments.clone()) {
            Err(CallError::Lost(first)) => {
                let retried = self
                    .launch_allowed(&credential)
                    .then(|| self.connect(&credential).ok())
                    .flatten()
                    .filter(|(_, current)| current == &environment_id && self.launch_allowed(&credential))
                    .ok_or(CallError::Lost(first))
                    .and_then(|(mut again, _)| again.call("t3_thread_launch", arguments));
                match retried {
                    Err(CallError::Lost(_) | CallError::NotSent(_) | CallError::SignIn(_)) => {
                        return Err(LaunchError::Failed(
                            "T3 Code may have started this agent's thread but did not say so; it is not started again (in doubt)".into(),
                        ))
                    }
                    other => other,
                }
            }
            other => other,
        }
        .map_err(launch_error)?;
        let Some(thread_id) = launched
            .get("threadId")
            .and_then(Value::as_str)
            .filter(|id| is_part(id))
        else {
            return Err(LaunchError::Failed(
                "T3 Code started a thread without a usable id".into(),
            ));
        };
        let target = Target::new(SessionKind::T3, target_id(&environment_id, thread_id));
        let ran = launched
            .pointer("/modelSelection/instanceId")
            .and_then(Value::as_str);
        if ran.is_some() && ran != model.get("instanceId").and_then(Value::as_str) {
            let _ = self.interrupt(&target);
            return Err(LaunchError::Failed(format!(
                "T3 Code ran the thread with {} instead of Claude; it was stopped",
                ran.unwrap_or("another provider")
            )));
        }
        self.owned
            .add(OwnedThread {
                environment_id,
                thread_id: thread_id.to_string(),
                link: launched
                    .get("link")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .map_err(|error| {
                let _ = self.interrupt(&target);
                LaunchError::Failed(format!("the T3 Code thread could not be recorded: {error}"))
            })?;
        started(&target, None);
        let task = if launched.get("runId").is_some_and(Value::is_string) {
            TaskHandoff::Confirmed
        } else {
            TaskHandoff::Unconfirmed("t3_no_run")
        };
        Ok(Launched {
            target,
            process: None,
            task,
        })
    }

    /// A launch interrupted before T3 Code named its thread left nothing
    /// this core can find: that thread, if T3 Code made one, is not driven.
    fn find(&self, intent: &Intent) -> Option<(Target, Option<SpawnedProcess>)> {
        intent
            .target
            .clone()
            .filter(|target| self.owned.contains(&target.id))
            .map(|target| (target, None))
    }

    /// Alive while this core drives the thread: stopping it hands it back.
    fn alive(&self, target: &Target, _: Option<&SpawnedProcess>) -> bool {
        self.owns(target) && self.owned.contains(&target.id)
    }

    /// Stops the thread; it is handed back only once T3 Code confirmed.
    fn stop(&self, target: &Target, _: Option<&SpawnedProcess>) {
        if self.interrupt(target).is_ok() {
            self.owned.remove(&target.id);
        }
    }

    fn release(&self, target: &Target, _: Option<&SpawnedProcess>) -> Result<(), String> {
        self.interrupt(target)?;
        self.owned.remove(&target.id);
        Ok(())
    }

    fn observe(&self, agents: &[Watched]) -> Vec<Observation> {
        let connected = self
            .credential()
            .and_then(|credential| self.connect(&credential).ok());
        let (mut connection, environment) = match connected {
            Some((connection, environment)) => (Some(connection), Some(environment)),
            None => (None, None),
        };
        agents
            .iter()
            .map(|agent| {
                let here = split_target(&agent.target.id)
                    .is_some_and(|(env, _)| Some(env) == environment.as_deref());
                let connection = if here { connection.as_mut() } else { None };
                self.observe_one(connection, agent)
            })
            .collect()
    }

    fn deliver(&self, target: &Target, message: &Message) -> Option<InjectOutcome> {
        if !self.owns(target) {
            return None;
        }
        if !self.owned.contains(&target.id) {
            return Some(InjectOutcome::Refused(
                "Agent Relay no longer drives this T3 Code thread".into(),
            ));
        }
        let Some(credential) = self.credential() else {
            return Some(InjectOutcome::Waiting(
                "T3 Code is not connected to Agent Relay".into(),
            ));
        };
        if self.held_back(&credential) {
            return Some(InjectOutcome::Waiting(SIGN_IN_NEEDED.into()));
        }
        let (mut connection, thread) = match self.connect_to(&credential, target) {
            Ok(connected) => connected,
            Err(Refusal::Permanent(why)) => return Some(InjectOutcome::Refused(why)),
            Err(Refusal::Call(error)) => return Some(not_sent(error)),
        };
        Some(self.queue_message(
            &mut connection,
            &credential,
            &thread,
            message.delivery_id,
            message.text,
        ))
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
