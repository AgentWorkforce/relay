//! The relay-send socket: sessions on this computer send, list the
//! workspace, put themselves on the relay and run agent-led setup.
//!
//! A session the core registered holds no Relaycast credential; the core
//! does. So the core serves a private HTTP/1.1-over-Unix socket, and a
//! session sends through it with nothing but a recipient and text:
//!
//! ```sh
//! curl -s --unix-socket "$XDG_RUNTIME_DIR/agent-relay/relay.sock" \
//!   'http://relay/send?address=alice@laptop' --data-raw 'On it.'
//! ```
//!
//! On Windows the same HTTP/1.1 is served on the named pipe
//! `relay::transport` derives from the socket path. curl cannot reach a
//! pipe, so every command handed to a session there is the probe's own
//! client (`agent-relay-node send` and the other `session_cli`
//! commands, [`probe_client`]).
//!
//! The caller is never taken at its word. The kernel reports the connecting
//! process (`SO_PEERCRED`; `LOCAL_PEERPID` and `getpeereid` on macOS;
//! `GetNamedPipeClientProcessId` on Windows, whose DACL admits only this
//! user); the
//! session directory walks up from it to the live session it runs inside,
//! and the core acts with that session's own registration. A request naming
//! a sender, a process outside every supported session and another user are
//! refused, and each session may make 30 requests a minute. No key or token
//! appears in a route's answer, except a webhook's secret, once, to the
//! session that created it. See "The relay-send socket" in
//! docs/relay-core.md.

use crate::relay::activity::publication::roster_rows;
use crate::relay::client;
use crate::relay::connect::{
    connect_id, join_request_hash_at, ConnectAvailability, ConnectSession,
};
use crate::relay::connect_presence::RosterEntry;
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::peer::current_uid;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::sdk_gaps;
use crate::relay::sessions::{CallerMiss, DiscoveredSession, UnreadableSessionFile};
use crate::relay::setup::{DirectDelivery, Setup};
use crate::relay::state::{now_ms, Level};
use crate::relay::store::{Registration, SessionKind};
use crate::relay::transport::{self, CoreListener, CoreStream};
use crate::relay::workspace::Secret;
use fs2::FileExt;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub mod channels;
mod connect_send;
mod delegation;
pub(crate) mod fetch;
mod hints;
mod hooks;
mod http;
mod mobile_handoff;
mod mobile_handoff_permission;
mod mobile_handoff_result;
mod ordinary_send;
mod question;
mod send_files;
pub(crate) mod send_trace;
mod session_routes;
mod settings;
mod socket_path;
use connect_send::ConnectSendKey;
pub use hints::shell_quote;
pub(crate) use hints::{
    curl_hint, probe_session_command, probe_socket_command, probe_socket_command_with_body,
    query_encode,
};
pub use hints::{fetch_hint, reply_hint, reply_hint_with_token};
use http::connection;
pub use http::payload;
use send_files::{requested_files, upload_files};
pub use session_routes::SESSION_ROUTES;
pub(crate) use socket_path::is_development;
#[cfg(test)]
use socket_path::socket_for;
pub use socket_path::{default_socket, pointer_directory, pointer_path, Build};

pub const SOCKET_NAME: &str = "relay.sock";
/// The largest request body.
pub const MAX_BODY_BYTES: usize = 128 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Requests per session per window.
pub const RATE_LIMIT: usize = 30;
pub const RATE_WINDOW: Duration = Duration::from_secs(60);
/// How long a workspace roster read serves `GET /agents`.
pub const ROSTER_CACHE: Duration = Duration::from_secs(30);
/// How long `GET /agents` waits on Relaycast for a roster read. Past it the
/// last roster read answers, marked `stale`, while the read finishes in the
/// background for the next request; with none yet, the route says Relaycast
/// is slow. The SDK's own limit (30 s, with retries) is far past what a
/// session's command waits.
pub const ROSTER_WAIT: Duration = Duration::from_secs(5);
/// A connection that stalls mid-request is dropped.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// `sockaddr_un.sun_path` capacity including the terminating NUL.
#[cfg(target_os = "macos")]
const SUN_PATH_CAPACITY: usize = 104;
#[cfg(not(target_os = "macos"))]
const SUN_PATH_CAPACITY: usize = 108;

/// Whether `path` fits a Unix socket address. Every path fits on Windows,
/// where it only names the pipe.
fn fits_unix_socket(path: &Path) -> bool {
    cfg!(windows) || path.as_os_str().len() < SUN_PATH_CAPACITY
}

/// Whether a command handed to a session must use the probe's own socket
/// client instead of curl: always on Windows, where curl cannot reach a
/// named pipe; on macOS when the caller says so (`needs_probe`), because
/// Apple's curl hides the session's environment from the core.
pub fn probe_client(needs_probe: bool) -> bool {
    cfg!(windows) || (cfg!(target_os = "macos") && needs_probe)
}

/// Whether a session of `kind` is handed the probe's own socket client on
/// every platform, falling back to curl only when the probe's path is
/// unknown: Claude Code, whose permission rules from Agent Relay
/// (`claude::session_hook::PermissionRules`) allow exactly this probe's
/// self-limiting session commands (`session_cli`) on this core's socket, so
/// it reads and answers a relayed message without an approval prompt.
pub fn prefers_probe_client(kind: SessionKind) -> bool {
    matches!(kind, SessionKind::ClaudeTerminal | SessionKind::ClaudeCloud)
}

/// How the core serves the relay-send socket.
pub struct RelaySend {
    pub socket: PathBuf,
    pub pointer: PathBuf,
    pub direct_delivery: Arc<dyn DirectDelivery>,
    /// Shared with the injector, which offers reply commands only while
    /// the socket serves.
    pub serving: ServingPath,
    /// Apply the agent-led setup defaults when the socket starts serving,
    /// not only when a setup route asks: the headless service has no UI to
    /// choose them.
    pub agent_led_defaults_at_start: bool,
}

/// The socket path a session is told to use, once the socket serves, and
/// this build's pointer to it.
#[derive(Clone, Default)]
pub struct ServingPath(Arc<Mutex<Serving>>);

#[derive(Default)]
struct Serving {
    path: Option<PathBuf>,
    /// This build's own pointer file and the identity of the copy this
    /// core last wrote (`None` when it could not be written).
    pointer: Option<(PathBuf, Option<Identity>)>,
}

/// What [`ServingPath::reclaim_pointer`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reclaimed {
    /// The socket is not serving, so there is no pointer to keep.
    NotServing,
    /// The pointer already names this core's socket.
    Current,
    /// The pointer was missing or named another socket and was rewritten.
    Rewritten,
    /// The pointer needed rewriting and could not be written.
    Failed,
}

impl ServingPath {
    pub fn get(&self) -> Option<PathBuf> {
        self.0.lock().unwrap().path.clone()
    }

    fn set(&self, path: Option<PathBuf>) {
        let mut serving = self.0.lock().unwrap();
        serving.path = path;
        if serving.path.is_none() {
            serving.pointer = None;
        }
    }

    fn start(&self, path: &Path, pointer: &Path, identity: Option<Identity>) {
        let mut serving = self.0.lock().unwrap();
        serving.path = Some(path.to_path_buf());
        serving.pointer = Some((pointer.to_path_buf(), identity));
    }

    fn pointer_identity(&self) -> Option<Identity> {
        self.0
            .lock()
            .unwrap()
            .pointer
            .as_ref()
            .and_then(|(_, identity)| *identity)
    }

    /// Rewrites this build's own pointer when it no longer names the socket
    /// this core serves: another process (an older copy of this build, or a
    /// build that wrote the wrong pointer before builds had their own)
    /// replaced or removed it. Only this build's pointer file is ever
    /// written; another build's pointer is never read or touched.
    pub fn reclaim_pointer(&self) -> Reclaimed {
        let mut serving = self.0.lock().unwrap();
        let Serving {
            path: Some(socket),
            pointer: Some((pointer, identity)),
        } = &mut *serving
        else {
            return Reclaimed::NotServing;
        };
        let names_ours = fs::read_to_string(&*pointer)
            .is_ok_and(|text| text.trim() == socket.display().to_string());
        if names_ours {
            return Reclaimed::Current;
        }
        match write_pointer(pointer, socket) {
            Ok(written) => {
                *identity = Some(written);
                Reclaimed::Rewritten
            }
            Err(_) => Reclaimed::Failed,
        }
    }
}

/// A refusal, as the socket reports it:
/// `{"ok":false,"error":{"code","message"}}` with an HTTP status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundError {
    pub status: u16,
    pub code: String,
    pub message: String,
    /// Sent as `Retry-After` (seconds) when the failure says when to retry.
    pub retry_after_secs: Option<u64>,
}

impl OutboundError {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> OutboundError {
        OutboundError {
            status,
            code: code.into(),
            message: message.into(),
            retry_after_secs: None,
        }
    }

    fn not_this_user() -> OutboundError {
        OutboundError::new(
            403,
            "not_this_user",
            "Only this user's sessions can send through this app.",
        )
    }

    pub fn not_a_session() -> OutboundError {
        OutboundError::new(
            403,
            "not_a_relay_session",
            "This command is not running inside a supported live Agent Relay session.",
        )
    }

    /// The caller's nearest session is a running Claude Code session whose
    /// registry file does not parse, so it cannot be named.
    fn session_file_unreadable(file: &UnreadableSessionFile) -> OutboundError {
        OutboundError::new(
            409,
            "session_file_unreadable",
            format!(
                "This Claude Code session is running, but its session file {} cannot be read ({}). \
                 Claude Code writes that file when a session starts: exit this session and resume it \
                 with `claude --resume` so it is written again.",
                file.path.display(),
                file.error
            ),
        )
    }

    pub fn not_registered() -> OutboundError {
        OutboundError::new(
            403,
            "not_a_relay_session",
            "This session is not on the relay. Use POST /register or turn it on in the Agent Relay app first.",
        )
    }

    /// A Relaycast failure: its status and code, never its message, which
    /// can carry a provider body.
    pub(crate) fn relaycast(error: &relaycast::RelayError) -> OutboundError {
        let status = error
            .status()
            .filter(|status| (400..600).contains(status))
            .unwrap_or(502);
        let code = error.code().unwrap_or("relaycast_error");
        OutboundError::new(status, code, RpcError::from_relaycast(error).message)
    }

    /// A core failure, by its kind.
    pub fn from_rpc(error: &RpcError, fallback_code: &str) -> OutboundError {
        let (status, code) = match error.data.kind {
            ErrorKind::InvalidParams => (400, "invalid_request"),
            ErrorKind::NotSignedIn => (401, "not_signed_in"),
            ErrorKind::Unauthorized => (401, "unauthorized"),
            ErrorKind::NotFound => (404, "not_found"),
            ErrorKind::Conflict => (409, "conflict"),
            ErrorKind::Busy => (409, "busy"),
            ErrorKind::Refused => (409, "refused"),
            ErrorKind::RateLimited => (429, "rate_limited"),
            ErrorKind::PlanLimitExceeded => (429, "plan_limit_exceeded"),
            ErrorKind::StoreFailed => (500, "save_failed"),
            ErrorKind::ShuttingDown => (503, "shutting_down"),
            ErrorKind::MethodNotFound => (503, "setup_unavailable"),
            ErrorKind::FleetUnavailable => (503, "fleet_unavailable"),
            _ => (502, fallback_code),
        };
        let mut outbound = OutboundError::new(status, code, error.message.clone());
        outbound.retry_after_secs = error.retry_after_secs;
        outbound
    }
}

/// A refused connection is known to have failed before Relaycast received the
/// request. Other HTTP transport errors are ambiguous and must not turn an
/// unkeyed mutation into a possible second message.
fn retry_unkeyed_after(error: &relaycast::RelayError) -> bool {
    matches!(error, relaycast::RelayError::Http(source) if source.is_connect())
}

// Ordinary HTTP has no durable acceptance journal. The SDK-backed branches
// can hide earlier keyed5xx behind any later result (including rejoin errors),
// whereas send_ordinary_once's live outer loop retains that history itself.
fn ordinary_send_uncertain(error: &relaycast::RelayError, keyed: bool, sdk_backed: bool) -> bool {
    use relaycast::RelayError;
    match error {
        RelayError::Url(_) => false,
        RelayError::Http(error) if error.is_builder() => false,
        RelayError::Http(error) => (sdk_backed && keyed) || !error.is_connect(),
        RelayError::Api {
            code,
            status,
            details,
            ..
        } => {
            // Exact local node-destination constructor, before HTTP. The SDK
            // preserves a received API envelope in details, even for403.
            if *status == 403
                && code == crate::relay::node_credential::SCOPE_DENIED
                && details.is_none()
            {
                return false;
            }
            (sdk_backed && keyed)
                || matches!(
                    code.as_str(),
                    "invalid_response_body" | "response_too_large"
                )
                || ((500..=599).contains(status)
                    && !matches!(
                        code.as_str(),
                        "workspace_busy" | "workspace_admission_unavailable"
                    ))
        }
        RelayError::Json(_) => true, // typed response decode; request bodies here are infallible values/strings
        RelayError::InvalidResponse(reason) => {
            // These are the current raw-send/pinned SDK post-response data
            // constructors. The distinct local platform-root refusal stays
            // prewrite; do not turn a constructor failure into an acceptance.
            matches!(
                reason.as_str(),
                "Send response requires a data field" | "Response missing data field"
            )
        }
        _ => false,
    }
}

fn protected_admission_stopped(keyed: bool) -> OutboundError {
    if keyed {
        OutboundError::new(504, "send_in_doubt",
            "Protected admission ended unexpectedly. Earlier use of this Idempotency-Key may have delivered; preserve the same key, recipient, parent and text for any exact retry.")
    } else {
        OutboundError::new(500, "send_failed", "The protected send stopped.")
    }
}

fn ordinary_uncertain_error(keyed: bool) -> OutboundError {
    let advice = if keyed {
        "Preserve the same Idempotency-Key, recipient, parent and text for any exact retry."
    } else {
        "No idempotency key was supplied; inspect the conversation before deciding whether to send again."
    };
    OutboundError::new(
        504,
        "send_in_doubt",
        format!(
        "This ordinary send may have been accepted, but its outcome was not confirmed. {advice}"
    ),
    )
}

fn ordinary_history_error(key: &str, existing_key: bool, conflicting: bool) -> OutboundError {
    if existing_key || conflicting {
        OutboundError::new(504, "send_in_doubt", format!(
            "The ordinary key's recorded scope is unavailable or different. Idempotency-Key: {key}\nThis attempt did not start a new send. Inspect the original conversation and preserve the exact original key, route/mode, recipient, parent and text; no new protected operation is authorized."
        ))
    } else {
        OutboundError::new(503, "save_failed",
            "The initial connection was refused and the generated ordinary fallback could not record its local provenance. The fallback did not start; nothing was sent by this attempt.")
    }
}

// Only passive evidence is recorded here. Each returned Start is strictly
// settled in the current file before any applicable fallback HTTP. Direct
// ordinary claims settle their co-saved Start in their own retained owner.
#[allow(clippy::too_many_arguments)]
async fn begin_ordinary_fallback_history(
    core: &Arc<Core>,
    actor: &str,
    origin: &str,
    key: &str,
    operation: &Value,
    only_if_tracked: bool,
) -> Result<Option<crate::relay::store::ordinary_fallbacks::Attempt>, OutboundError> {
    begin_ordinary_fallback_history_with_uploaded(
        core,
        actor,
        origin,
        key,
        operation,
        only_if_tracked,
        None,
        None,
    )
    .await
}

// Channel prewrite work remains owned until a cancelled/refused exact Start
// can close. Only lock acquisition is cancellable; no caller-key history is
// created when this request was not already generated/tracked.
async fn begin_ordinary_fallback_history_waiting(
    core: &Arc<Core>,
    actor: &str,
    origin: &str,
    key: &str,
    operation: &Value,
    waiting: Arc<std::sync::atomic::AtomicBool>,
    deadline: send_trace::AdmissionDeadline,
) -> Result<Option<crate::relay::store::ordinary_fallbacks::Attempt>, OutboundError> {
    begin_ordinary_fallback_history_with_uploaded(
        core,
        actor,
        origin,
        key,
        operation,
        true,
        None,
        Some((waiting, deadline)),
    )
    .await
}
#[allow(clippy::too_many_arguments)]
async fn begin_ordinary_fallback_history_with_uploaded(
    core: &Arc<Core>,
    actor: &str,
    origin: &str,
    key: &str,
    operation: &Value,
    only_if_tracked: bool,
    uploaded: Option<crate::relay::store::ordinary_fallbacks::Uploaded>,
    waiting: Option<(
        Arc<std::sync::atomic::AtomicBool>,
        send_trace::AdmissionDeadline,
    )>,
) -> Result<Option<crate::relay::store::ordinary_fallbacks::Attempt>, OutboundError> {
    use crate::relay::store::ordinary_fallbacks::{BeginError, History, Prior, Scope};
    let scope = Scope::for_send(actor, origin, key, operation)
        .map_err(|_| ordinary_history_error(key, only_if_tracked, true))?;
    let writer = core.clone();
    let joined = core
        .spawn_blocking_write(move || {
            let change = |store: &mut crate::relay::store::Store| {
                if only_if_tracked && store.ordinary_fallback_history.is_none() {
                    return Ok(None);
                }
                let mut staged = store
                    .ordinary_fallback_history
                    .clone()
                    .unwrap_or_else(History::default);
                let attempt = staged.begin_with_uploaded(scope, only_if_tracked, uploaded)?;
                if attempt.is_some() {
                    store.ordinary_fallback_history = Some(staged);
                }
                Ok(attempt)
            };
            let saved = match &waiting {
                Some((waiting, deadline)) => writer
                    .store
                    .update_current_while(
                        || waiting.load(std::sync::atomic::Ordering::Acquire) && deadline.live(),
                        change,
                    )
                    .map(|result| result.unwrap_or(Ok(None))),
                None => writer.store.update_current(change),
            }?;
            if let Ok(Some(attempt)) = &saved {
                // The ordinary save may have published a visible rename while
                // tolerating failed parent sync. Never send on that alone.
                let settled = match &waiting {
                    Some((waiting, deadline)) => writer
                        .store
                        .settle_ordinary_history_start_while(attempt, || {
                            waiting.load(std::sync::atomic::Ordering::Acquire) && deadline.live()
                        })?
                        .unwrap_or(false),
                    None => writer.store.settle_ordinary_history_start(attempt)?,
                };
                if !settled {
                    // Only this retained channel prewrite owner passes a
                    // cancellation flag. HTTP cannot have started. If its
                    // exact Start saved before cancellation won settlement
                    // acquisition, close ONLY that generation. Failed closure
                    // retains conservative uncertainty and the original error.
                    if waiting.as_ref().is_some_and(|(flag, deadline)| {
                        !flag.load(std::sync::atomic::Ordering::Acquire) || !deadline.live()
                    }) {
                        let _ = writer.store.update_current(|store| {
                            store
                                .ordinary_fallback_history
                                .as_mut()
                                .ok_or(())
                                .and_then(|history| history.not_written(attempt))
                        });
                    }
                    return Err(crate::relay::store::StoreError::Write {
                        path: writer.store.path(),
                        reason: "ordinary history Start no longer confirmed".into(),
                    });
                }
            }
            Ok(saved)
        })
        .await;
    match joined {
        Ok(Ok(Ok(attempt))) => Ok(attempt),
        Ok(Ok(Err(BeginError::Capacity(Prior::Untracked)))) if !only_if_tracked => {
            Err(OutboundError::new(503, "ordinary_history_full",
                "The initial connection was refused and local ordinary history is full. The generated fallback did not start; nothing was sent by this attempt. No recovery operation was created for this new key."))
        }
        Ok(Ok(Err(_))) => Err(ordinary_history_error(key, only_if_tracked, true)),
        Ok(Err(_)) => Err(ordinary_history_error(key, only_if_tracked, false)),
        Err(error) => {
            if error.is_panic() {
                crate::relay::server::discard_panic_payload(error.into_panic());
            }
            Err(ordinary_history_error(key, only_if_tracked, false))
        }
    }
}
// Record the exact generated recovery identity before an owned Store writer
// can outlive the request's wait. This helper itself never starts HTTP.
#[cfg(all(test, unix))]
async fn begin_generated_ordinary_fallback_history(
    core: &Arc<Core>,
    actor: &str,
    origin: &str,
    key: &str,
    operation: &Value,
) -> Result<Option<crate::relay::store::ordinary_fallbacks::Attempt>, OutboundError> {
    begin_generated_ordinary_fallback_history_with_uploaded(
        core, actor, origin, key, operation, None,
    )
    .await
}
async fn begin_generated_ordinary_fallback_history_with_uploaded(
    core: &Arc<Core>,
    actor: &str,
    origin: &str,
    key: &str,
    operation: &Value,
    uploaded: Option<crate::relay::store::ordinary_fallbacks::Uploaded>,
) -> Result<Option<crate::relay::store::ordinary_fallbacks::Attempt>, OutboundError> {
    send_trace::retry_key(key);
    let result = begin_ordinary_fallback_history_with_uploaded(
        core, actor, origin, key, operation, false, uploaded, None,
    )
    .await;
    if let Err(error) = &result {
        send_trace::retry_not_written(error);
    }
    result
}
async fn finish_unwritten_fallback_history(
    core: &Arc<Core>,
    attempt: crate::relay::store::ordinary_fallbacks::Attempt,
) {
    let writer = core.clone();
    let joined = core
        .spawn_blocking_write(move || {
            writer.store.update_current(|store| {
                store
                    .ordinary_fallback_history
                    .as_mut()
                    .ok_or(())?
                    .not_written(&attempt)
            })
        })
        .await;
    // A failed terminal save must not hide the original prewrite error or
    // erase the durable possible-send record. Store keeps its save error.
    if let Err(error) = joined {
        if error.is_panic() {
            crate::relay::server::discard_panic_payload(error.into_panic());
        }
    }
}
fn generated_ordinary_uncertain(key: &str) -> OutboundError {
    OutboundError::new(504, "send_in_doubt", format!(
        "The recorded ordinary keyed operation may have been accepted. Idempotency-Key: {key}\nRetry only with this exact key, recipient, parent and text on the same ordinary route/mode to recover its outcome; do not start a new unkeyed send. Preserve the complete original request, including the same files/attachments."
    ))
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

#[derive(Clone)]
struct CachedRoster {
    expires: Instant,
    fetched_at_ms: i64,
    items: Vec<Value>,
}

/// A roster read in flight, which every request for the same roster joins.
type RosterRead = Shared<BoxFuture<'static, Result<(i64, Vec<Value>), OutboundError>>>;

/// The workspace rosters `GET /agents` read: the last answer for each
/// origin, key and idle choice, kept past its cache window as the
/// last-known roster, and the reads in flight.
#[derive(Default)]
struct Rosters {
    cached: HashMap<String, CachedRoster>,
    reading: HashMap<String, RosterRead>,
}

/// A roster for `GET /agents`: its items, when they were read, and whether
/// they are the last-known roster because a fresh read did not finish.
pub(crate) struct RosterAnswer {
    fetched_at_ms: i64,
    pub(crate) items: Vec<Value>,
    stale: bool,
}

/// Whether a failed roster read may be answered with the last-known roster:
/// a timeout, a transport failure or a server error. A refusal (a revoked
/// key) is reported, never hidden behind an old answer.
fn transient(error: &OutboundError) -> bool {
    error.status >= 500
}

/// The routes' rules, apart from the socket, so they are tested without
/// one: caller identification, admission, rate limits and the roster cache.
pub struct Outbound {
    pub core: Arc<Core>,
    setup: Arc<Setup>,
    uid: u32,
    clock: Clock,
    sent: Mutex<HashMap<String, VecDeque<Instant>>>,
    rosters: Arc<Mutex<Rosters>>,
    connect_broadcasts: connect_send::Broadcasts,
    mobile_permissions: mobile_handoff_permission::Tickets,
    copilot_identities: Mutex<HashMap<String, String>>,
}

/// A request: its query (for `GET /agents` and `?to=` sends) and body.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

pub enum Purpose {
    Send,
    Register,
    Json,
}

fn is_supported_kind(kind: SessionKind) -> bool {
    use SessionKind::{Antigravity, ClaudeTerminal, Codex, CursorCli, Devin};
    matches!(
        kind,
        Codex | ClaudeTerminal | Devin | CursorCli | Antigravity
    )
}

fn connect_gone_error(code: &str, message: String) -> OutboundError {
    OutboundError::new(
        if code == "connect_not_found" {
            404
        } else {
            410
        },
        code,
        message,
    )
}

/// Tests only: keys whose pre-lock journal hint says "journaled" whatever the
/// journal holds.
#[cfg(test)]
static FORCED_JOURNAL_HINTS: Mutex<Vec<(String, usize, usize)>> = Mutex::new(Vec::new());

/// Tests only: the stores whose /send reached the Gate renewal-lock wait.
#[cfg(test)]
pub(crate) static GATE_LOCK_WAITS: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

/// Tests only: hides journal entries from the pre-lock hint (as a same-key
/// operation journaled after the hint was read would be).
#[cfg(test)]
static FORCED_ABSENT_HINTS: Mutex<Vec<(String, usize, usize)>> = Mutex::new(Vec::new());

/// Tests only: forces an absent hint for `key` until dropped.
#[cfg(test)]
pub(crate) struct ForcedAbsentHint(String);

#[cfg(test)]
impl ForcedAbsentHint {
    pub(crate) fn new(key: &str) -> ForcedAbsentHint {
        FORCED_ABSENT_HINTS
            .lock()
            .unwrap()
            .push((key.to_string(), 0, 0));
        ForcedAbsentHint(key.to_string())
    }
    pub(crate) fn observations(&self) -> (usize, usize) {
        let entries = FORCED_ABSENT_HINTS.lock().unwrap();
        let (_, hints, locked_recoveries) =
            entries.iter().find(|(key, _, _)| key == &self.0).unwrap();
        (*hints, *locked_recoveries)
    }
}

#[cfg(test)]
impl Drop for ForcedAbsentHint {
    fn drop(&mut self) {
        FORCED_ABSENT_HINTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(key, _, _)| key != &self.0);
    }
}

/// Tests only: forces the hint for `key` until dropped (panic included).
#[cfg(test)]
#[must_use]
pub(crate) struct ForcedJournalHint(String);

#[cfg(test)]
impl ForcedJournalHint {
    pub(crate) fn new(key: &str) -> ForcedJournalHint {
        FORCED_JOURNAL_HINTS
            .lock()
            .unwrap()
            .push((key.to_string(), 0, 0));
        ForcedJournalHint(key.to_string())
    }
    pub(crate) fn observations(&self) -> (usize, usize) {
        let entries = FORCED_JOURNAL_HINTS.lock().unwrap();
        let (_, hits, absent_peeks) = entries.iter().find(|(key, _, _)| key == &self.0).unwrap();
        (*hits, *absent_peeks)
    }
}

#[cfg(test)]
impl Drop for ForcedJournalHint {
    fn drop(&mut self) {
        FORCED_JOURNAL_HINTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(key, _, _)| key != &self.0);
    }
}

#[cfg(test)]
static LOOKUP_PROBES: Mutex<Vec<(std::path::PathBuf, Arc<std::sync::atomic::AtomicUsize>)>> =
    Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) struct LookupProbe(std::path::PathBuf, Arc<std::sync::atomic::AtomicUsize>);
#[cfg(test)]
impl LookupProbe {
    pub(crate) fn new(path: &Path) -> Self {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        LOOKUP_PROBES
            .lock()
            .unwrap()
            .push((path.into(), count.clone()));
        Self(path.into(), count)
    }
    pub(crate) fn count(&self) -> usize {
        self.1.load(std::sync::atomic::Ordering::SeqCst)
    }
}
#[cfg(test)]
impl Drop for LookupProbe {
    fn drop(&mut self) {
        LOOKUP_PROBES
            .lock()
            .unwrap()
            .retain(|(path, count)| path != &self.0 || !Arc::ptr_eq(count, &self.1));
    }
}
#[cfg(test)]
fn observe_lookup(path: &Path) {
    for (_, count) in LOOKUP_PROBES
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p == path)
    {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Preserve detailed same-key uncertainty guidance from protected admission;
/// every other post-dispatch error must remain an uncertain original outcome.
fn op_recovery_error(error: OutboundError) -> OutboundError {
    if error.status == 504 && error.code == "send_in_doubt" {
        error
    } else {
        op_send_error(crate::relay::op_sender::http::SendError::InDoubt, true)
    }
}

/// A Gate sender's renewal lock, held for one `/send` and shared with the
/// blocking work it starts (None for a workspace-key agent).
type RenewalGuard = Arc<Option<tokio::sync::OwnedMutexGuard<()>>>;

/// How a protected `/send` is admitted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Admit {
    /// A send that may go out (with every current check).
    New,
    /// Recovery only: a journaled operation answered from its journal or
    /// original outcome, never sent again; no binding renewal.
    Recover,
    /// Before any network destination check: a journaled operation that
    /// answers without sending is kept (as a recovery); anything else is
    /// dropped (lock released) for the normal path.
    Peek,
}

/// A reply parent this session was never given (or whose route is gone,
/// with no journaled operation to recover).
fn not_delivered() -> OutboundError {
    OutboundError::new(
        403,
        "reply_target_not_allowed",
        "This message was not delivered to the calling session.",
    )
}

/// A protected-send failure as a `/send` answer. `dispatched` says whether
/// this operation may already have reached Relaycast: in this call, or in an
/// earlier one under the same key (a journaled operation, or a key whose
/// journal could not be read). Without a journal, refusal describes this
/// protected admission only: an earlier ordinary use of the same key may
/// have delivered. Known protected uncertainty retains same-key recovery.
fn op_send_error(
    error: crate::relay::op_sender::http::SendError,
    dispatched: bool,
) -> OutboundError {
    use crate::relay::op_sender::http::SendError;
    use crate::relay::op_sender::Refusal;
    const IN_DOUBT: (u16, &str, &str) = (504, "send_in_doubt", "The protected send may have been accepted; retry with the same Idempotency-Key to recover it.");
    const ANSWERED: (u16, &str, &str) = (
        409,
        "reply_already_answered",
        "Another sender already claimed this automatic answer, so this protected attempt did not send. Prior use of this Idempotency-Key may have delivered; preserve the same key and exact recipient, parent and text for any retry.",
    );
    if let SendError::Configuration(problem) = &error {
        return if dispatched {
            OutboundError::new(504, "send_in_doubt", format!("{} Earlier delivery remains uncertain; retry with the same Idempotency-Key after correcting the transport configuration.", problem.message()))
        } else {
            OutboundError::new(
                409,
                if matches!(
                    problem,
                    crate::relay::op_sender::http::ClientConfigurationError::UnsafeTrust
                ) {
                    "sender_proof_tls"
                } else {
                    "sender_proof_transport"
                },
                format!("This protected admission did not send. {} Prior use of this Idempotency-Key may have delivered; preserve the same key for any retry. Earlier delivery remains uncertain.", problem.message()),
            )
        };
    }
    if dispatched {
        let (status, code, message) = match error {
            SendError::LifecycleUnsigned => (504, "send_in_doubt", "Earlier delivery remains uncertain. An operator can inspect sender_proof.status and explicitly abandon safe pending work with sender_proof.abandon_pending through agent-relay-node call; reuse the same Idempotency-Key to recover the original outcome."),
            SendError::LifecycleTerminal => (504, "send_in_doubt", "Earlier delivery remains uncertain. An operator must explicitly clear the definitively failed enroll or renew before resending; retry with the same Idempotency-Key to recover the original outcome."),
            SendError::AnswerTaken => ANSWERED,
            SendError::Refused(Refusal::RateLimited) => (
                504,
                "send_in_doubt",
                "This protected attempt was rate-limited and was not accepted. Earlier use of this Idempotency-Key may have delivered; preserve the same key, recipient, parent and text for any exact retry.",
            ),
            SendError::Refused(refusal)
                if !matches!(
                    refusal,
                    Refusal::Unauthorized | Refusal::Forbidden | Refusal::RateLimited
                ) =>
            {
                (
                    409,
                    "sender_proof_refused",
                    "Relaycast refused the protected send.",
                )
            }
            SendError::OriginalUnavailable => (
                410,
                "sender_original_unavailable",
                "The original message is no longer available.",
            ),
            _ => IN_DOUBT,
        };
        return OutboundError::new(status, code, message);
    }
    let (status, code, message) = match error {
        SendError::Configuration(_) => unreachable!("handled above"),
        SendError::Unconfigured => (409, "sender_proof_unconfigured", "This protected admission has no usable enrollment and did not send. Prior use of this Idempotency-Key may have delivered; retry with the same key to recover it."),
        SendError::LifecycleUnsigned => (409, "sender_proof_pending", "This protected admission did not send because an unsigned enroll or renew is pending. Use agent-relay-node call sender_proof.status, then sender_proof.abandon_pending with the exact local actor and pending request IDs. Prior use of this Idempotency-Key may have delivered; retry with the same key."),
        SendError::LifecyclePending => (409, "sender_proof_pending", "This protected admission did not send because an enrollment operation is pending. Prior use of this Idempotency-Key may have delivered; retry with the same key to recover it."),
        SendError::LifecycleTerminal => (409, "sender_proof_pending", "This protected admission did not send because an enrollment operation failed definitively. Inspect agent-relay-node call sender_proof.status and explicitly abandon the matching safe operation with sender_proof.abandon_pending. Prior use of this Idempotency-Key may have delivered; retry with the same key."),
        SendError::Busy => (409, "sender_proof_busy", "This protected admission did not send because another protected send or enrollment change is running. Prior use of this Idempotency-Key may have delivered; retry with the same key."),
        SendError::Proof(_) => (400, "sender_proof_unsupported", "This protected admission cannot send this request. Prior use of this Idempotency-Key may have delivered; preserve the same key for recovery."),
        SendError::Refused(_) => (409, "sender_proof_refused", "Relaycast refused the protected send."),
        SendError::OriginalUnavailable => (410, "sender_original_unavailable", "The original message is no longer available."),
        SendError::Storage => (503, "save_failed", "This protected admission did not send because it could not be saved. Prior use of this Idempotency-Key may have delivered; retry with the same key."),
        SendError::ClaimNotSaved => (503, "save_failed", "This protected admission did not send because its answer claim could not be saved. Prior use of this Idempotency-Key may have delivered; retry with the same key."),
        SendError::AnswerTaken => ANSWERED,
        SendError::AnswerReserved => (409, "reply_answer_pending", "An unfinished operation still reserves this unanswered message. This protected attempt did not send; wait for that answer to settle and retry with the same Idempotency-Key. Prior use of the key may have delivered."),
        SendError::NotAccepted
        | SendError::InDoubt
        | SendError::OutcomeRefused(_)
        | SendError::AnswerUnknown => IN_DOUBT,
    };
    OutboundError::new(status, code, message)
}

/// Admission has performed no send RPC. A missing caller key cannot name an
/// earlier protected operation; do not invent a same-key recovery instruction.
/// Keyed calls keep the original phase-specific uncertainty classification.
fn op_admission_error(
    error: crate::relay::op_sender::http::SendError,
    request_key: Option<&str>,
    dispatched: bool,
) -> OutboundError {
    let mut answer = op_send_error(error, dispatched);
    if request_key.is_none() {
        answer.message = match answer.code.as_str() {
            "sender_proof_busy" => "This unkeyed admission did not send because another protected send or enrollment change is running; try again.",
            "save_failed" => "This unkeyed admission did not send because local sender state could not be read or made durable. Correct the local storage problem before retrying.",
            _ => "This unkeyed admission was refused before sending. Correct the local sender setup before retrying.",
        }.into();
    }
    answer
}

fn keyed_destination_refusal(mut refusal: OutboundError) -> OutboundError {
    refusal.message = "This attempt did not send because its reply destination could not be verified. Earlier delivery with this Idempotency-Key remains uncertain; preserve the same key and exact recipient, parent and text for any retry.".into();
    refusal
}

impl Outbound {
    /// OP#106 admission for one `/send` (see `op_sender::hook`), with its
    /// directory settlement and journal writes off the async runtime: the
    /// prepared protected operation, or the ordinary admission to hold
    /// (shared actor lock) until the ordinary send completes. An error
    /// also says whether relaygate refused the bearer itself (401) while
    /// binding it: nothing of this operation was sent with it, and the Gate
    /// registration may be renewed once.
    #[allow(clippy::too_many_arguments)]
    async fn admit_op_sender_renewable(
        &self,
        registration: &Registration,
        token: &crate::relay::workspace::Secret,
        channel: Option<&str>,
        endpoint: Option<&Endpoint>,
        reply_to: Option<&str>,
        text: &str,
        files: bool,
        owner_approval: bool,
        non_direct_reply: bool,
        idempotency_key: Option<&str>,
        mode: Admit,
        renewals: &RenewalGuard,
        // A new operation fixes its automatic answer under the actor lock.
        fixes_answer: bool,
        // A reply that may be sent: the exact parent route whose
        // destination was verified (checked again under the actor lock).
        verified_route: Option<crate::relay::store::ReplyRoute>,
    ) -> Result<
        (
            Option<crate::relay::op_sender::hook::ProtectedOp>,
            Option<crate::relay::op_sender::hook::Admission>,
            // The key names an operation journaled before this call (lock-
            // held), whether or not an operation is returned.
            bool,
        ),
        (OutboundError, bool),
    > {
        use crate::relay::op_sender::hook;
        use crate::relay::op_sender::http::SendError;
        use crate::relay::op_sender::Refusal;
        let Some(dir) = self.core.store.path().parent().map(Path::to_path_buf) else {
            return Ok((None, None, false));
        };
        // 0 name, 1 address, 2 reply; resolved inside the blocking task.
        let target = match (reply_to, endpoint) {
            (Some(parent), _) => Some((2u8, parent.to_string())),
            (None, Some(Endpoint::Name(name))) => Some((0, name.clone())),
            (None, Some(Endpoint::Address(address))) => Some((1, address.clone())),
            (None, None) => None,
        };
        // A reply whose parent is not a verified private conversation with
        // the recipient (a channel mention or thread reply) is a channel-thread
        // reply: unsupported, like an explicit channel.
        let unsupported = channel.is_some() || files || owner_approval;
        // Only a send that may go out binds a renewed bearer.
        let gate = registration.gate.is_some() && mode == Admit::New;
        let (agent, base, bearer, text, key) = (
            registration.agent_id.clone(),
            registration.base_url.clone(),
            token.expose().to_string(),
            text.to_string(),
            idempotency_key.map(str::to_string),
        );
        let plain = |error: OutboundError| (error, false);
        let renewals = renewals.clone();
        let route_registration = registration.clone();
        let (core, name, answer_endpoint, answer_parent) = (
            self.core.clone(),
            registration.name.clone(),
            endpoint.cloned(),
            reply_to.map(str::to_string),
        );
        self.core.spawn_blocking_write(move || {
            let _renewals = renewals;
            // Until the lock-held lookup says otherwise, a keyed request may
            // be the retry of an operation already sent: no promise that
            // nothing was sent.
            #[cfg(test)]
            observe_lookup(&core.store.path());
            let admission = hook::admit(&dir, &agent, key.as_deref())
                .map_err(|error| {
                    #[cfg(test)]
                    eprintln!("[op-admit] namespace={} phase=admission category={error:?}", &crate::relay::op_sender::sha256_hex(dir.to_string_lossy().as_bytes())[..16]);
                    plain(op_admission_error(error, key.as_deref(), key.is_some()))
                })?;
            #[cfg(test)]
            if mode == Admit::Recover {
                if let Some((_, _, recoveries)) = FORCED_ABSENT_HINTS.lock().unwrap().iter_mut().find(|(k, _, _)| Some(k.as_str()) == key.as_deref()) {
                    *recoveries += 1;
                }
            }
            if admission.mode == hook::Mode::Ordinary {
                return match mode {
                    Admit::Recover => Err(plain(if key.is_some() {
                        keyed_destination_refusal(not_delivered())
                    } else {
                        not_delivered()
                    })),
                    // Nothing journaled to recover: the normal path decides.
                    Admit::Peek => Ok((None, None, false)),
                    Admit::New => Ok((None, Some(admission), false)),
                };
            }
            // Only actual durable ordinary provenance can veto this new
            // protected operation. A caller's key spelling supplies no history.
            // Existing exact protected journals retain their recovery path.
            if mode == Admit::New && !admission.journaled() {
                if let Some(key) = key.as_deref() {
                    use crate::relay::store::ordinary_fallbacks::Prior;
                    let prior = core.store.update_current(|store| {
                        store.ordinary_fallback_history.as_ref().map_or(Ok(Prior::Untracked), |history| history.prior(&agent, key))
                    });
                    match prior {
                        Ok(Ok(Prior::Untracked | Prior::KnownUnsent)) => (),
                        Ok(Ok(Prior::PossiblySent)) => return Err(plain(OutboundError::new(504, "send_in_doubt",
                            "This key has recorded ordinary fallback history whose outcome may already have been accepted. The sender is now protected; no new protected operation was prepared. Inspect the original conversation and restore the same ordinary route/mode before any same-key recovery; do not start a new send."))),
                        _ => return Err(plain(op_admission_error(SendError::Storage, Some(key), true))),
                    }
                }
            }
            // A protected reply that may be sent is decided against its
            // parent's route as it is now, under this lock: only the exact
            // route whose destination was verified (kind, peer, conversation)
            // may send. A route pruned, replaced or rebound meanwhile permits
            // only the original operation's recovery, never a send.
            let mode = match (mode, &answer_parent) {
                (Admit::New, Some(_)) if non_direct_reply && admission.journaled() => Admit::Recover,
                (Admit::New, Some(parent)) => {
                    match core.reply_route_current(&route_registration, parent) {
                        Ok(current) if current.is_some() && current == verified_route => Admit::New,
                        Ok(_) => Admit::Recover,
                        // An unreadable current route cannot authorize a new
                        // dispatch, but must not hide an existing original.
                        Err(_) if admission.journaled() => Admit::Recover,
                        Err(_) => return Err(plain(op_admission_error(SendError::Storage, key.as_deref(), false))),
                    }
                }
                (mode, _) => mode,
            };
            // A recovery binds nothing: it only learns the original outcome.
            let gate = gate && mode == Admit::New;
            // A recovery or peek never prepares a fresh operation: without a
            // lock-held journal entry, nothing may be journaled from a hint.
            if mode != Admit::New && !admission.journaled() {
                #[cfg(test)]
                if mode == Admit::Peek {
                    if let Some((_, _, absent_peeks)) = FORCED_JOURNAL_HINTS.lock().unwrap().iter_mut().find(|(k, _, _)| Some(k.as_str()) == key.as_deref()) {
                        *absent_peeks += 1;
                    }
                }
                return match mode {
                    Admit::Peek => Ok((None, None, false)),
                    _ => Err(plain(not_delivered())),
                };
            }
            if unsupported || (non_direct_reply && mode != Admit::Recover) {
                return Err(plain(OutboundError::new(
                    409,
                    "sender_proof_unsupported",
                    "This agent sends only protected direct messages and replies to them: no channel posts, channel-thread replies, files or owner approvals.",
                )));
            }
            // The caller's own key is the operation's recovery identity.
            let Some(request_key) = key else {
                return Err(plain(OutboundError::new(
                    400,
                    "idempotency_key_required",
                    "Protected messages require one caller-chosen stable Idempotency-Key. Use send --idempotency-key <key> with the session helper, idempotency_key with the MCP tool, or the Idempotency-Key HTTP header. Keep that same key and exact recipient, parent and text on any retry; do not generate a fresh key for each attempt.",
                )));
            };
            let Some((kind, value)) = target else {
                return Err(plain(OutboundError::new(400, "invalid_recipient", "No recipient.")));
            };
            let target = match kind {
                0 => hook::Target::Name(&value),
                1 => hook::Target::Address(&value),
                _ => hook::Target::Reply(&value),
            };
            // Journal presence preserves known protected uncertainty. Absence
            // cannot rule out earlier ordinary delivery under the same key.
            let journaled = admission.journaled();
            // A new operation fixes the automatic answer it will claim.
            let mut admission = admission;
            if !journaled {
                crate::relay::op_sender::bounded(&request_key, "request_key")
                    .map_err(|error| plain(op_send_error(SendError::Proof(error), false)))?;
                admission.answer = Some(match (&answer_endpoint, fixes_answer) {
                    (Some(endpoint), true) => core
                        .socket_reply_target(&name, endpoint, answer_parent.as_deref(), &request_key, admission.actor_lock().map_err(|error| plain(op_send_error(error, false)))?)
                        .map_err(|error| plain(op_send_error(error, false)))?,
                    _ => crate::relay::op_sender::journal::AnswerPlan { target: None, pre_queue: false },
                });
            }
            let op = hook::prepare(admission, &base, &bearer, &target, &text, &request_key, gate)
                .map_err(|error| {
                    let refused = matches!(error, SendError::Refused(Refusal::Unauthorized)
                        | SendError::OutcomeRefused(Refusal::Unauthorized));
                    (op_send_error(error, journaled), refused)
                })?;
            match mode {
                Admit::New => Ok((Some(op), None, journaled)),
                // Only an operation journaled before this call may be
                // recovered without its parent's current route.
                Admit::Recover => match op.recovery_only() {
                    Some(op) => Ok((Some(op), None, true)),
                    None => Err(plain(not_delivered())),
                },
                // Kept only when it answers without sending; otherwise the
                // lock is released and the normal checks run, knowing an
                // earlier attempt exists.
                // One awaiting its own renewal first learns its original
                // outcome here, before any destination check.
                Admit::Peek => {
                    let op = op.reconcile_awaiting();
                    if op.answers_without_sending() {
                        Ok((op.recovery_only(), None, true))
                    } else {
                        Ok((None, None, true))
                    }
                }
            }
        })
        .await
        .map_err(|error| {
            if error.is_panic() {
                crate::relay::server::discard_panic_payload(error.into_panic());
            }
            plain(protected_admission_stopped(idempotency_key.is_some()))
        })?
    }

    /// A reply about to be sent again after a Gate renewal: its parent is
    /// still this session's to answer (the route is read again, so one
    /// pruned or rebound meanwhile permits only recovery), and its
    /// conversation is still confirmed private to the recipient by the same
    /// identity checks as before the first send, with the renewed
    /// credential. Not a reply: `Some(None)`. Confirmed: `Some(route)`, the
    /// exact route verified (checked again at admission). Anything
    /// unconfirmed: `None`.
    #[allow(clippy::too_many_arguments)]
    async fn reply_still_direct(
        &self,
        registration: &Registration,
        token: &mut Secret,
        registration_renewed: &mut bool,
        gate_token: &(dyn Fn() -> Result<Secret, OutboundError> + Sync),
        reply_binding: Option<&(crate::relay::store::ReplyRoute, bool)>,
        endpoint: Option<&Endpoint>,
    ) -> Option<Option<crate::relay::store::ReplyRoute>> {
        let (Some((route, _)), Some(endpoint)) = (reply_binding, endpoint) else {
            return Some(None);
        };
        let current = self
            .core
            .reply_route(&registration.name, &route.message_id)?;
        match current.binding(endpoint) {
            crate::relay::store::ReplyBinding::DirectCandidate { peer_id, channel } => matches!(
                self.session_pair_conversation(
                    registration,
                    token,
                    registration_renewed,
                    gate_token,
                    &peer_id,
                    &channel,
                )
                .await,
                Ok(crate::relay::spawn::drive::PairConversation::Private)
            )
            .then_some(Some(current)),
            _ => None,
        }
    }

    /// Whether the conversation of a direct reply parent (`peer_id` in
    /// `channel`) is private to this session and the recipient, asked of
    /// this session's sender and its earlier identities at the same
    /// Relaycast and workspace. A refused sender token is renewed at most
    /// once per /send (`registration_renewed`), under the renewal lock the
    /// caller holds.
    async fn session_pair_conversation(
        &self,
        registration: &Registration,
        token: &mut Secret,
        registration_renewed: &mut bool,
        gate_token: &(dyn Fn() -> Result<Secret, OutboundError> + Sync),
        peer_id: &str,
        channel: &str,
    ) -> Result<crate::relay::spawn::drive::PairConversation, OutboundError> {
        use crate::relay::spawn::drive::PairConversation;
        // A DM parent may be in a group, or a 1:1 a third
        // agent joined: confirm before anything is sent. The
        // parent may have reached any of this session's
        // agents (a renamed session keeps its earlier ones),
        // so each is asked about that one conversation. Only
        // agents at this send's own Relaycast and workspace
        // count: conversation and agent ids mean nothing
        // across servers, so another origin's answer is never
        // permission to send here.
        let identities: Vec<(Registration, Secret)> =
            std::iter::once((registration.clone(), token.clone()))
                .chain(
                    self.core
                        .store
                        .read(|s| s.credentials())
                        .into_iter()
                        .filter(|(other, _)| {
                            other.target == registration.target
                                && other.agent_id != registration.agent_id
                                && other.base_url == registration.base_url
                                && other.workspace_key == registration.workspace_key
                        }),
                )
                .collect();
        let mut identities = identities;
        let mut seen = PairConversation::Unknown;
        for attempt in 0..2 {
            seen = PairConversation::Unknown;
            // Identities whose token relaygate refused.
            let mut refused: Vec<usize> = Vec::new();
            for (index, (identity, secret)) in identities.iter().enumerate() {
                let (answer, unauthenticated) = self
                    .core
                    .pair_conversation_checked(identity, secret, peer_id, Some(channel))
                    .await;
                if unauthenticated {
                    refused.push(index);
                }
                match answer {
                    PairConversation::Private => {
                        seen = PairConversation::Private;
                        break;
                    }
                    PairConversation::Shared => {
                        seen = PairConversation::Shared;
                        break;
                    }
                    other => {
                        if seen == PairConversation::Unknown {
                            seen = other;
                        }
                    }
                }
            }
            // A gate agent's token may have expired or been
            // replaced: renew each refused one once and ask
            // again before refusing. Only relaygate refusing a
            // token is renewed; an outage stays a refusal.
            if seen == PairConversation::Private
                || seen == PairConversation::Shared
                || attempt > 0
                || refused.is_empty()
            {
                break;
            }
            let mut renewed = false;
            for index in refused {
                if index == 0 {
                    // This session's sender, under the lock
                    // already held.
                    if registration.gate.is_some()
                        && !*registration_renewed
                        && self
                            .core
                            .renew_gate_locked_counted(
                                &registration.name,
                                Some(&*token),
                                registration_renewed,
                            )
                            .await
                            == crate::relay::agents::Renewal::Renewed
                    {
                        *token = gate_token()?;
                        identities[0].1 = token.clone();
                        renewed = true;
                    }
                    continue;
                }
                // An earlier identity of the session: its own
                // lock, taken only if free, so two sends never
                // wait on each other's locks. A busy lock
                // leaves the refusal standing.
                let (other, stale) = identities[index].clone();
                if other.gate.is_none() {
                    continue;
                }
                let Ok(_other_renewal) = self.core.gate_locks.get(&other.name).try_lock_owned()
                else {
                    continue;
                };
                if self.core.renew_gate_locked(&other.name, Some(&stale)).await
                    != crate::relay::agents::Renewal::Renewed
                {
                    continue;
                }
                if let Some(current) = self
                    .core
                    .store
                    .read(|s| s.credential_named(&other.name))
                    .filter(|(current, _)| {
                        current.agent_id == other.agent_id
                            && current.target == other.target
                            && current.base_url == other.base_url
                            && current.workspace_key == other.workspace_key
                    })
                {
                    identities[index] = current;
                    renewed = true;
                }
            }
            if renewed {
                continue;
            }
            break;
        }
        Ok(seen)
    }

    /// Whether `key` may name a protected operation already journaled for
    /// `registration` (a hint before the actor lock; admission decides). An
    /// unreadable journal may hold it.
    /// The journal lookup runs off the async runtime (a stalled filesystem
    /// must not hold a worker); a lookup that cannot finish may hold it.
    async fn journaled_key(&self, registration: &Registration, key: Option<&str>) -> bool {
        let (Some(key), Some(dir)) = (key, self.core.store.path().parent().map(Path::to_path_buf))
        else {
            return false;
        };
        // Tests only: a hint that is wrong (as after a transient lookup error).
        #[cfg(test)]
        if let Some((_, hits, _)) = FORCED_JOURNAL_HINTS
            .lock()
            .unwrap()
            .iter_mut()
            .find(|(k, _, _)| k == key)
        {
            *hits += 1;
            return true;
        }
        #[cfg(test)]
        if let Some((_, hits, _)) = FORCED_ABSENT_HINTS
            .lock()
            .unwrap()
            .iter_mut()
            .find(|(k, _, _)| k == key)
        {
            *hits += 1;
            return false;
        }
        let (agent, key) = (registration.agent_id.clone(), key.to_string());
        tokio::task::spawn_blocking(move || {
            crate::relay::op_sender::journal::Outbox::new(&dir)
                .has_entry(&agent, &key)
                .unwrap_or(true)
        })
        .await
        .unwrap_or(true)
    }

    pub fn new(core: Arc<Core>, direct_delivery: Arc<dyn DirectDelivery>) -> Outbound {
        Outbound::with_clock(core, direct_delivery, Arc::new(Instant::now))
    }

    pub fn with_clock(
        core: Arc<Core>,
        direct_delivery: Arc<dyn DirectDelivery>,
        clock: Clock,
    ) -> Outbound {
        Outbound {
            setup: Arc::new(Setup::new(core.clone(), direct_delivery)),
            core,
            uid: current_uid(),
            clock,
            sent: Mutex::default(),
            rosters: Arc::default(),
            connect_broadcasts: connect_send::Broadcasts::default(),
            mobile_permissions: mobile_handoff_permission::Tickets::default(),
            copilot_identities: Mutex::default(),
        }
    }

    pub fn setup(&self) -> &Arc<Setup> {
        &self.setup
    }

    /// Answers one request from the process `pid` of user `uid`.
    pub async fn handle(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let _activity = self.core.connect_lifetime.enter().ok_or_else(|| {
            OutboundError::new(
                503,
                "relay_stopping",
                "The temporary relay is stopping; retry the command.",
            )
        })?;
        // Boxed: every route's state lives on the heap, so a caller (a
        // connection task, a test driving many requests) holds only a
        // pointer instead of the largest route's whole state machine.
        Box::pin(self.route(pid, uid, request)).await
    }

    async fn route(&self, pid: i32, uid: u32, request: &Request) -> Result<Value, OutboundError> {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/connect/join") => {
                let fields = payload(request, Purpose::Json)?;
                self.connect_join(pid, uid, &fields).await
            }
            ("POST", "/connect/send") => self.connect_send(pid, uid, request).await,
            ("GET", "/connect/status") => self.connect_status(pid, uid).await,
            ("POST", "/connect/leave") => self.connect_leave(pid, uid).await,
            ("GET", "/whoami") => self.whoami(pid, uid).await,
            ("GET", "/agents") => self.agents(pid, uid, &request.query).await,
            ("POST", "/attachments/fetch") => self.fetch_attachment(pid, uid, &request.query).await,
            ("GET", "/messages") => self.read_message(pid, uid, &request.query).await,
            ("POST", "/send") => self.send_route(pid, uid, request).await,
            ("POST", "/delegation/withdraw") => {
                self.withdraw_delegation_route(pid, uid, &request.query)
                    .await
            }
            ("POST", "/delegation/redeem") => {
                self.redeem_delegation_route(pid, uid, &request.query).await
            }
            ("POST", "/register") => self.register_route(pid, uid, request).await,
            ("POST", "/channels") => self.create_channel_route(pid, uid, request).await,
            ("POST" | "DELETE", "/channels/subscribe") => {
                self.channel_subscription(pid, uid, request).await
            }
            ("DELETE", "/register") => self.unregister(pid, uid).await,
            ("GET" | "PATCH", "/settings") => self.settings_route(pid, uid, request).await,
            ("POST", "/codex/stop-hook" | "/claude/attestation" | "/copilot/hook") => {
                self.hook_route(pid, uid, request).await
            }
            ("POST", "/antigravity/hook") => self.hook_route(pid, uid, request).await,
            ("POST", "/copilot/mcp") => self.hook_route(pid, uid, request).await,
            ("POST", "/turn-end/take" | "/turn-end/shown") => {
                self.turn_end_route(pid, uid, request).await
            }
            ("POST", "/claude/question") => self.question_route(pid, uid, request).await,
            ("GET", "/setup/status") => {
                // The SessionStart hook only reads. Applying the agent-led
                // defaults here would turn automatic activation on, which is
                // the choice that hook exists so a person can avoid.
                if request.header(crate::relay::claude::session_hook::OBSERVE_HEADER)
                    == Some(crate::relay::claude::session_hook::OBSERVE_VALUE)
                {
                    self.observe_setup_status(pid, uid).await
                } else {
                    self.setup_route(pid, uid, "GET /setup/status", Map::new())
                        .await
                }
            }
            ("POST", "/setup/sign-in")
            | ("POST", "/setup/sharing")
            | ("POST", "/setup/auto-activate")
            | ("POST", "/setup/direct-delivery")
            | ("POST", "/webhooks")
            | ("DELETE", "/webhooks")
            | ("POST", "/integrations/subscribe")
            | ("DELETE", "/integrations/subscribe") => {
                let fields = payload(request, Purpose::Json)?;
                let route = format!("{} {}", request.method, request.path);
                self.setup_route(pid, uid, &route, fields).await
            }
            _ => self.boxed_mobile_handoff_route(pid, uid, request).await,
        }
    }

    /// [`Self::mobile_handoff_route`], built outside [`Self::handle`]'s poll
    /// frame and awaited boxed. Its permission long-poll is the deepest call
    /// under `handle`; built inline, its future's temporaries sat in that
    /// frame and took a test thread's 2 MiB stack past its end in debug
    /// builds.
    fn boxed_mobile_handoff_route<'a>(
        &'a self,
        pid: i32,
        uid: u32,
        request: &'a Request,
    ) -> futures_util::future::BoxFuture<'a, Result<Value, OutboundError>> {
        Box::pin(self.mobile_handoff_route(pid, uid, request))
    }

    /// The supported live session the caller runs inside, registered or
    /// not.
    pub async fn identify(&self, pid: i32, uid: u32) -> Result<DiscoveredSession, OutboundError> {
        if uid != self.uid {
            return Err(OutboundError::not_this_user());
        }
        match caller_session(&self.core, pid).await {
            Ok(session) => Ok(session),
            Err(CallerMiss::Unreadable(file)) => Err(OutboundError::session_file_unreadable(&file)),
            Err(CallerMiss::Unattributed) => match self.token_caller(pid).await {
                Some(session) => Ok(session),
                None => Err(OutboundError::not_a_session()),
            },
            Err(CallerMiss::NotASession) => Err(OutboundError::not_a_session()),
        }
    }

    /// The session a send token names (`relay::session_tokens`), for a
    /// caller the kernel leaves unattributed: only on a send route that
    /// carried one (`SEND_TOKEN`), only while `session_send_tokens` is on,
    /// only for the registration the token was minted for, and only when
    /// that session is one the caller's own host process holds
    /// (`SessionDirectory::caller_among_held`). Anything else names nobody.
    async fn token_caller(&self, pid: i32) -> Option<DiscoveredSession> {
        let token = SEND_TOKEN.try_with(Clone::clone).ok().flatten()?;
        if !crate::relay::session_tokens::well_formed(&token)
            || !self.core.store.read(|store| store.session_send_tokens_on())
        {
            return None;
        }
        let (target, agent_id) = self.core.session_tokens.target_of(&token)?;
        let current = self
            .core
            .store
            .read(|store| store.registration_for(&target).map(|r| r.agent_id.clone()));
        if current.as_deref() != Some(agent_id.as_str()) {
            return None;
        }
        let directory = self.core.plugins.sessions.clone();
        tokio::task::spawn_blocking(move || directory.caller_among_held(pid, &target))
            .await
            .ok()
            .flatten()
    }

    async fn connect_join(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        if fields
            .keys()
            .any(|key| !matches!(key.as_str(), "link" | "name" | "host_claim"))
        {
            return Err(OutboundError::new(
                400,
                "invalid_request",
                "Use link, optional name and optional host_claim.",
            ));
        }
        let link = fields
            .get("link")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                OutboundError::new(400, "invalid_link", "link must be a Connect link or id.")
            })?;
        let requested_id = connect_id(link).ok_or_else(|| {
            OutboundError::new(400, "invalid_link", "link must be a Connect link or id.")
        })?;
        let issuing_site = crate::relay::connect::connect_site(link).ok_or_else(|| {
            OutboundError::new(400, "invalid_link", "link must be a Connect link or id.")
        })?;
        let name = match fields.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => {
                Some(crate::relay::agents::normalize_name(value).ok_or_else(|| {
                    OutboundError::new(
                        400,
                        "invalid_name",
                        "Use 2–48 lowercase letters, digits and single dashes.",
                    )
                })?)
            }
            _ => {
                return Err(OutboundError::new(
                    400,
                    "invalid_name",
                    "name must be a string.",
                ))
            }
        };
        let claim = match fields.get("host_claim") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
            _ => {
                return Err(OutboundError::new(
                    400,
                    "invalid_host_claim",
                    "host_claim must be a non-empty string.",
                ))
            }
        };
        let session = self.identify(pid, uid).await?;
        if !is_supported_kind(session.target.kind) || !session.live {
            return Err(OutboundError::new(
                403,
                "not_a_relay_session",
                "This session is not running or cannot receive injected messages.",
            ));
        }
        self.admit(&session.target.key())?;
        let lock = self.core.target_locks.get(&session.target.key());
        let _changing = lock.lock().await;
        if let Some(mut current) = self.core.connect_for(&session.target) {
            // A host may have extended the room since this session joined:
            // confirm a passed expiry with Cloud before discarding it.
            let mut gone = false;
            if current.expired() {
                let delivery = self
                    .core
                    .agent_locks
                    .get(&format!("connect:{}", current.agent_id));
                let _delivery = delivery.lock().await;
                match self.core.confirm_connect_expiry(&current).await {
                    crate::relay::connect::ExpiryCheck::Open(open) => current = *open,
                    crate::relay::connect::ExpiryCheck::Gone(code) => {
                        self.core.close_connect(&current, &code);
                        gone = true;
                    }
                }
            }
            if gone {
                // Closed: join the requested Connect below.
            } else if current.connect_id == requested_id && current.site() == issuing_site {
                return Ok(current.join_public());
            } else {
                return Err(OutboundError::new(
                    409,
                    "connect_already_joined",
                    "Leave the current Connect before joining another.",
                ));
            }
        }
        let joiner = self.core.plugins.connect_cloud.clone();
        let cloud_site =
            (issuing_site != crate::relay::links::built_in_site_url()).then_some(issuing_site);
        let request_hash =
            join_request_hash_at(cloud_site, &requested_id, name.as_deref(), claim.as_deref());
        let idempotency_key = self
            .core
            .connect
            .lock()
            .unwrap()
            .begin_join_attempt(&session.target, &request_hash)
            .map_err(|_| {
                OutboundError::new(
                    500,
                    "connect_save_failed",
                    "This Connect join attempt could not be saved locally.",
                )
            })?
            .ok_or_else(|| {
                OutboundError::new(
                    409,
                    "connect_join_pending",
                    "A previous join has an unknown outcome. Retry with the same link, name, and host claim.",
                )
            })?;
        let link = link.to_string();
        let request_idempotency_key = idempotency_key.clone();
        let joined = tokio::task::spawn_blocking(move || {
            joiner.join(
                &link,
                name.as_deref(),
                claim.as_deref(),
                &request_idempotency_key,
            )
        })
        .await
        .map_err(|_| crate::relay::connect::connect_internal_error("join", &requested_id))?;
        let joined = match joined {
            Ok(joined) => joined,
            Err(error) => {
                if error.status >= 500
                    && !matches!(
                        error.code.as_str(),
                        "connect_unreachable" | "connect_join_timeout"
                    )
                {
                    // Transport failures were logged with their cause.
                    crate::relay::connect::log_connect_failure(
                        "join",
                        &requested_id,
                        &error.code,
                        &if error.code == "invalid_join_response" {
                            // Cloud answered; the body failed local validation.
                            "malformed_response".to_owned()
                        } else {
                            format!("http_{}", error.status)
                        },
                    );
                }
                if error.status < 500 && error.status != 429 {
                    self.core
                        .connect
                        .lock()
                        .unwrap()
                        .clear_join_attempt(&session.target, &idempotency_key);
                }
                return Err(error);
            }
        };
        if joined.connect_id != requested_id {
            return Err(OutboundError::new(
                502,
                "invalid_join_response",
                "Relay Connect returned a different Connect.",
            ));
        }
        let adopted =
            ConnectSession::from_join(session.target.clone(), joined)?.issued_by(issuing_site);
        if adopted.expired() {
            return Err(OutboundError::new(
                410,
                "connect_expired",
                "This Connect has expired.",
            ));
        }
        let result = adopted.join_public();
        self.core
            .connect
            .lock()
            .unwrap()
            .insert(adopted)
            .map_err(|_| {
                OutboundError::new(
                    500,
                    "connect_save_failed",
                    "This Connect could not be saved locally.",
                )
            })?;
        if let Some(core) = self.core.arc() {
            tokio::spawn(async move {
                core.poll_connects().await;
            });
        }
        Ok(result)
    }

    async fn connect_session(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<(DiscoveredSession, ConnectSession), OutboundError> {
        let session = self.identify(pid, uid).await?;
        let joined = self.core.connect_for(&session.target).ok_or_else(|| {
            OutboundError::new(
                404,
                "connect_not_joined",
                "This session has not joined a Connect.",
            )
        })?;
        if !joined.expired() {
            return Ok((session, joined));
        }
        // Confirm and close under the credential's lock, as the poll loop
        // does, so an overlapping check cannot close a room the other just
        // found extended.
        let lock = self
            .core
            .agent_locks
            .get(&format!("connect:{}", joined.agent_id));
        let _checking = lock.lock().await;
        let joined = match self.core.confirm_connect_expiry(&joined).await {
            crate::relay::connect::ExpiryCheck::Open(joined) => *joined,
            crate::relay::connect::ExpiryCheck::Gone(code) => {
                self.core.close_connect(&joined, &code);
                let (status, message) = match code.as_str() {
                    "connect_not_found" => (404, "This Connect no longer exists."),
                    "connect_ended" => (410, "This Connect has ended."),
                    _ => (410, "This Connect has expired."),
                };
                return Err(OutboundError::new(status, &code, message));
            }
        };
        Ok((session, joined))
    }

    async fn connect_send(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let (to, text) = connect_send::parse_request(request)?;
        let (session, joined) = self.connect_session(pid, uid).await?;
        self.admit(&session.target.key())?;
        let roster = self.connect_roster(&session, &joined).await?;
        let participant_names = joined.participant_names(roster.as_deref());
        let key = ConnectSendKey::from_header(request.header("idempotency-key"));
        let recipients = self.connect_broadcasts.recipients(
            &joined,
            &key,
            to,
            (self.clock)(),
            connect_send::recipients(to, &joined.agent_name, &participant_names)?,
        );
        let mut sent: Vec<Value> = Vec::new();
        for name in recipients {
            let idempotency_key = key.for_recipient(&name);
            let outcome: Result<_, OutboundError> = async {
                Ok(match client::send_dm(
                &joined.base_url,
                &joined.token,
                &Endpoint::Name(name.clone()),
                text,
                Some(idempotency_key),
            )
            .await
            {
                Ok(sent) => sent,
                Err(error) if connect_send::retry_history_is_ambiguous(&error) => {
                    // A final rejection describes only the last SDK attempt.
                    // An earlier retryable 5xx may have followed a persisted
                    // message, so auth/not-found/admission final states cannot
                    // erase that ambiguous history.
                    crate::relay::connect::log_connect_failure(
                        "send",
                        &joined.connect_id,
                        "connect_upstream_error",
                        &relaycast_failure_cause(&error),
                    );
                    return Err(key.exhausted_retry_error(&error, &name));
                }
                Err(error @ relaycast::RelayError::Api { status: 404, .. })
                    if matches!(error.code(), Some("agent_not_found" | "address_not_found")) =>
                {
                    return Err(OutboundError::relaycast(&error));
                }
                Err(relaycast::RelayError::Api {
                    status: 404 | 410, ..
                }) => {
                    self.close_connect_serialized(&joined, "connect_ended")
                        .await;
                    return Err(OutboundError::new(
                        410,
                        "connect_ended",
                        "This Connect expired or ended.",
                    ));
                }
                Err(error) if error.is_auth_rejection() => {
                    match self.core.connect_availability(&joined).await {
                        Ok(ConnectAvailability::Gone { code, message }) => {
                            self.close_connect_serialized(&joined, &code).await;
                            return Err(connect_gone_error(&code, message));
                        }
                        Ok(ConnectAvailability::Active) => {
                            crate::relay::connect::log_connect_failure(
                                "send",
                                &joined.connect_id,
                                "connect_auth_rejected",
                                &relaycast_failure_cause(&error),
                            );
                            return Err(OutboundError::new(
                                503,
                                "connect_auth_rejected",
                                "Relay Connect refused this session's credential although the Connect is still open. This can happen briefly after the host changes; retry once.",
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) if error.status().is_none() => {
                    crate::relay::connect::log_connect_failure(
                        "send",
                        &joined.connect_id,
                        "connect_unreachable",
                        &relaycast_failure_cause(&error),
                    );
                    return Err(OutboundError::new(
                        503,
                        "connect_unreachable",
                        format!(
                            "Relay Connect could not be reached; the delivery outcome for the message to {name} is unknown. {}",
                            key.retry_instruction()
                        ),
                    ));
                }
                Err(error) if error.status().is_some_and(|status| status >= 500) => {
                    crate::relay::connect::log_connect_failure(
                        "send",
                        &joined.connect_id,
                        "connect_upstream_error",
                        &relaycast_failure_cause(&error),
                    );
                    let retry = key.retry_instruction();
                    return Err(OutboundError::new(
                        502,
                        "connect_upstream_error",
                        format!(
                            "Relay Connect's server failed (HTTP {}, {}); the delivery outcome for the message to {name} is unknown. {retry}",
                            error.status().unwrap_or_default(),
                            error.code().unwrap_or("unknown_error")
                        ),
                    ));
                }
                Err(error) => return Err(OutboundError::relaycast(&error)),
                })
            }
            .await;
            let message = match outcome {
                Ok(message) => message,
                Err(error) => return Err(key.after_partial_delivery(error, &sent)),
            };
            let online = crate::relay::connect_presence::recipient_online(roster.as_deref(), &name);
            sent.push(crate::relay::connect_presence::send_receipt(
                &name,
                message.message_id.as_deref(),
                online,
            ));
        }
        // A reply can follow only once the message is out: wake the inbox
        // again now, so a pass that ran between the roster read and the
        // send does not leave the reply to the slow cadence.
        if !sent.is_empty() {
            self.core.wake_connect_inbox(&joined);
        }
        let offline: Vec<&str> = sent
            .iter()
            .filter(|receipt| receipt["recipient_online"] == false)
            .filter_map(|receipt| receipt["to"].as_str())
            .collect();
        let mut result = json!({"sent": sent});
        if let Some(warning) = crate::relay::connect_presence::offline_warning(&offline) {
            result["warning"] = json!(warning);
        }
        Ok(result)
    }

    async fn connect_status(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let (session, joined) = self.connect_session(pid, uid).await?;
        let roster = self.connect_roster(&session, &joined).await?;
        let mut status = joined.status_public(roster.as_deref());
        if let Some(delivery) = self.core.connect_delivery_public(&joined) {
            status["delivery"] = delivery;
        }
        Ok(status)
    }

    async fn connect_leave(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let (session, joined) = self.connect_session(pid, uid).await?;
        self.admit(&session.target.key())?;
        let lock = self.core.target_locks.get(&session.target.key());
        let _changing = lock.lock().await;
        let delivery = self
            .core
            .agent_locks
            .get(&format!("connect:{}", joined.agent_id));
        let _delivery = delivery.lock().await;
        self.core
            .leave_connect(&session.target, &joined.agent_id)
            .map_err(|_| {
                OutboundError::new(
                    500,
                    "connect_save_failed",
                    "This Connect could not be removed locally.",
                )
            })?
            .ok_or_else(|| {
                OutboundError::new(
                    404,
                    "connect_not_joined",
                    "This session has not joined a Connect.",
                )
            })?;
        Ok(json!({"left": true, "connect_id": joined.connect_id}))
    }

    /// Reads Cloud's roster of this Connect with the participant token.
    /// A refused or unreachable roster makes presence unknown; a gone
    /// Connect removes the local credential, as delivery and send do.
    async fn connect_roster(
        &self,
        _session: &DiscoveredSession,
        joined: &ConnectSession,
    ) -> Result<Option<Vec<RosterEntry>>, OutboundError> {
        let error = match self.core.connect_cloud_roster(joined).await {
            Ok(roster) => return Ok(Some(roster)),
            Err(error) => error,
        };
        let gone = matches!(error.status, 404 | 410)
            && matches!(
                error.code.as_str(),
                "connect_not_found" | "connect_ended" | "connect_expired"
            );
        if gone {
            self.close_connect_serialized(joined, &error.code).await;
            return Err(connect_gone_error(&error.code, error.message));
        }
        if matches!(error.status, 401 | 403) {
            if let Ok(ConnectAvailability::Gone { code, message }) =
                self.core.connect_availability(joined).await
            {
                self.close_connect_serialized(joined, &code).await;
                return Err(connect_gone_error(&code, message));
            }
        }
        Ok(None)
    }

    async fn close_connect_serialized(&self, joined: &ConnectSession, code: &str) {
        let lock = self
            .core
            .agent_locks
            .get(&format!("connect:{}", joined.agent_id));
        let _delivery = lock.lock().await;
        self.core.close_connect(joined, code);
    }

    /// The caller's session, its registration and the token it acts with.
    async fn authorize(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<(DiscoveredSession, Registration, Secret), OutboundError> {
        let session = self.identify(pid, uid).await?;
        let registration = self
            .core
            .once_spawns_save(|store| store.registration_for(&session.target).cloned())
            .await
            .ok_or_else(OutboundError::not_registered)?;
        let (registration, token) =
            self.core
                .agent_credential(&registration.name)
                .ok_or_else(|| {
                    OutboundError::new(
                        403,
                        "not_a_relay_session",
                        format!("@{} has no token in this app.", registration.name),
                    )
                })?;
        Ok((session, registration, token))
    }

    fn admit(&self, session_key: &str) -> Result<(), OutboundError> {
        let now = (self.clock)();
        let mut sent = self.sent.lock().unwrap();
        let recent = sent.entry(session_key.to_string()).or_default();
        while recent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= RATE_WINDOW)
        {
            recent.pop_front();
        }
        if recent.len() >= RATE_LIMIT {
            return Err(OutboundError::new(
                429,
                "rate_limited",
                format!(
                    "This session made {RATE_LIMIT} relay requests in the last minute; wait a moment."
                ),
            ));
        }
        recent.push_back(now);
        Ok(())
    }

    pub async fn send(
        &self,
        pid: i32,
        uid: u32,
        request: &Map<String, Value>,
        idempotency_key: Option<String>,
    ) -> Result<Value, OutboundError> {
        if request.contains_key("from") {
            return Err(OutboundError::new(
                400,
                "sender_not_allowed",
                "The sender is the calling session; do not name one.",
            ));
        }
        let recipient_error = || {
            OutboundError::new(
                400,
                "invalid_recipient",
                "Name exactly one destination: \"to\" (agent name), \"address\" (agent@machine), or \"channel\".",
            )
        };
        let by_address = request.contains_key("address");
        let by_name = request.contains_key("to");
        let by_channel = request.contains_key("channel");
        if usize::from(by_address) + usize::from(by_name) + usize::from(by_channel) != 1 {
            return Err(recipient_error());
        }
        let channel = if by_channel {
            let raw = request["channel"]
                .as_str()
                .map(str::trim)
                .map(|value| value.strip_prefix('#').unwrap_or(value))
                .filter(|value| {
                    !value.is_empty()
                        && !value.starts_with('#')
                        && value.chars().count() <= 200
                        && !value
                            .chars()
                            .any(|character| character.is_whitespace() || character.is_control())
                })
                .ok_or_else(recipient_error)?;
            Some(raw.to_string())
        } else {
            None
        };
        let endpoint = if by_channel {
            None
        } else {
            let raw = request[if by_address { "address" } else { "to" }]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(recipient_error)?;
            let endpoint = Endpoint::parse(raw).map_err(|error| {
                let code = if by_address {
                    "invalid_address"
                } else {
                    "invalid_recipient"
                };
                OutboundError::new(400, code, error.to_string())
            })?;
            if by_address && !endpoint.is_address() {
                return Err(OutboundError::new(
                    400,
                    "invalid_address",
                    "An address must be of the form \"agent@machine\".",
                ));
            }
            Some(endpoint)
        };
        let text = request
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| OutboundError::new(400, "invalid_text", "The message has no text."))?;
        match (&channel, &endpoint) {
            (Some(channel), _) => send_trace::recipient(&format!("#{channel}")),
            (None, Some(endpoint)) => send_trace::recipient(endpoint.value()),
            (None, None) => {}
        }
        let paths = requested_files(request)?;
        let owner_approval = delegation::requested_owner_approval(request)?;
        if owner_approval.is_some() && request.contains_key("reply_to") {
            return Err(OutboundError::new(
                400,
                "invalid_owner_approval",
                "An owner approval goes on a direct message or channel post, not a reply.",
            ));
        }
        let (session, registration, token) = self.authorize_sender(pid, uid).await?;
        if channel.is_some() && request.contains_key("reply_to") {
            return Err(OutboundError::new(
                400,
                "invalid_reply_target",
                "A channel post cannot carry \"reply_to\"; reply in its thread with \"thread_id\".",
            ));
        }
        // The session's send budget first, before any reply-route or
        // journal lookup (one charge per request).
        self.admit(&session.target.key())?;
        let mut recovery_only = false;
        let reply_to = match request.get("reply_to") {
            None => None,
            Some(value) => {
                let parent = value
                    .as_str()
                    .filter(|p| !p.is_empty() && p.chars().count() <= 200)
                    .ok_or_else(|| {
                        OutboundError::new(
                            400,
                            "invalid_reply_target",
                            "The reply parent is invalid.",
                        )
                    })?;
                // One read authorizes the parent and yields its route, so a
                // parent pruned meanwhile cannot pass unchecked (relay#2331).
                #[cfg(test)]
                observe_lookup(&self.core.store.path());
                match self.core.reply_route(&registration.name, parent) {
                    Some(route) => Some((parent.to_string(), route)),
                    // The route may have been pruned while a protected reply
                    // under this key is journaled: that operation may only be
                    // recovered (its saved answer or original outcome; never
                    // a new send), which needs no route. Confirmed under the
                    // actor lock at admission.
                    // Only the lock-held admission can tell whether the key
                    // names an operation (journaled, or still being prepared
                    // under the actor lock): a keyed request is decided
                    // there, as a recovery (its saved answer or original
                    // outcome, or in doubt while another holds the lock;
                    // never a new send), never from an unlocked hint. An
                    // unkeyed request cannot name one.
                    None if idempotency_key.is_some() => {
                        recovery_only = true;
                        Some((
                            parent.to_string(),
                            crate::relay::store::ReplyRoute {
                                agent_id: registration.agent_id.clone(),
                                message_id: parent.to_string(),
                                ..Default::default()
                            },
                        ))
                    }
                    None => {
                        return Err(OutboundError::new(
                            403,
                            "reply_target_not_allowed",
                            "This message was not delivered to the calling session.",
                        ))
                    }
                }
            }
        };
        // relay#2331: a reply goes beneath its parent, wherever that is, and
        // Relaycast's reply call carries no recipient. The requested
        // recipient is checked against the recorded parent below, before
        // anything is claimed, uploaded or sent; a parent whose destination
        // was not recorded is refused.
        if reply_to.is_some() && !paths.is_empty() {
            // Relaycast thread replies carry no attachments; the files would
            // upload and then silently not arrive.
            return Err(OutboundError::new(
                400,
                "invalid_files",
                "Files cannot be attached to a reply; send them in a message without \"reply_to\".",
            ));
        }
        // A gate agent's token is read again under its renewal lock, held
        // through the uploads and the send: a renewal revokes the token it
        // replaces, and a send refused with that one would leave a claimed
        // automatic answer unsent. A workspace-key agent takes no lock.
        // Shared with any blocking preparation or dispatch this send starts:
        // a cancelled or timed-out request cannot release the lock while that
        // work, which may still use the token, runs on.
        let renewals: RenewalGuard = Arc::new(match &registration.gate {
            Some(_) => {
                #[cfg(test)]
                GATE_LOCK_WAITS.lock().unwrap().push(self.core.store.path());
                Some(
                    self.core
                        .gate_locks
                        .get(&registration.name)
                        .lock_owned()
                        .await,
                )
            }
            None => None,
        });
        // The sender may be an alias, with a token of its own. Read after
        // the lock wait: only while the name is still this session's agent,
        // never another session that took the name up meanwhile.
        let gate_token = || {
            self.core
                .store
                .read(|s| s.credential_named(&registration.name))
                .filter(|(current, _)| {
                    current.agent_id == registration.agent_id
                        && current.target == registration.target
                })
                .map(|(_, token)| token)
                .ok_or_else(OutboundError::not_registered)
        };
        let mut token = match &registration.gate {
            Some(_) => gate_token()?,
            None => token,
        };
        // Checked under the renewal lock with the current token, after the
        // session's rate limit and before anything is uploaded, claimed or
        // sent (relay#2331).
        // One Gate registration renewal of this sender per /send, whichever
        // phase needs it (reply verification, binding, the send itself);
        // a session's other identities keep their own.
        let mut registration_renewed = false;
        // A journaled protected reply that answers without a new send (its
        // saved answer, or its original outcome) is recovered before any
        // network destination check, which decides only sends that may go
        // out (relay#2331). Decided under the actor lock.
        let mut early_op = None;
        // A dropped peek of a journaled key: an earlier attempt may have
        // been accepted, so a destination refusal of this attempt must not
        // promise that nothing was sent.
        let mut retry_of_journaled = false;
        if let Some((parent, _)) = reply_to.as_ref().filter(|_| !recovery_only) {
            if self
                .journaled_key(&registration, idempotency_key.as_deref())
                .await
            {
                let (op, _, journaled) = self
                    .admit_op_sender_renewable(
                        &registration,
                        &token,
                        None,
                        endpoint.as_ref(),
                        Some(parent),
                        text,
                        false,
                        false,
                        false,
                        idempotency_key.as_deref(),
                        Admit::Peek,
                        &renewals,
                        false,
                        None,
                    )
                    .await
                    .map_err(|(error, _)| error)?;
                if op.is_some() {
                    recovery_only = true;
                    early_op = op;
                } else {
                    retry_of_journaled = journaled;
                }
            }
        }
        // Inside an async block so a destination refusal of a journaled
        // retry can still be answered by its original outcome (below).
        let reply_binding: Result<Option<_>, OutboundError> = async {
            Ok(match (&reply_to, &endpoint) {
            // A recovery needs no destination check: nothing new is sent.
            _ if recovery_only => None,
            (Some((_, route)), Some(endpoint)) => {
                use crate::relay::store::ReplyBinding;
                let refuse = |code: &str, why: &str| {
                    if retry_of_journaled {
                        Err(op_send_error(
                            crate::relay::op_sender::http::SendError::InDoubt,
                            true,
                        ))
                    } else {
                        Err(OutboundError::new(409, code, why))
                    }
                };
                let verified_direct = match route.binding(endpoint) {
                    ReplyBinding::Mismatched => {
                        return refuse(
                            "reply_target_mismatch",
                            "That reply parent did not come from the requested recipient, so the reply would not reach them. Send a new message without \"reply_to\", or answer a channel thread with \"thread_id\".",
                        )
                    }
                    ReplyBinding::Unrecorded => {
                        return refuse(
                            "reply_target_unknown",
                            "Where that reply parent lives was not recorded, so the reply's destination cannot be established. Send a new message without \"reply_to\".",
                        )
                    }
                    ReplyBinding::Unverifiable => {
                        return refuse(
                            "reply_target_unverified",
                            "The requested recipient cannot be confirmed as this reply parent's only other participant. Reply with the sender's name in a direct conversation, or send a new message without \"reply_to\".",
                        )
                    }
                    ReplyBinding::Thread => false,
                    ReplyBinding::DirectCandidate { peer_id, channel } => {
                        use crate::relay::spawn::drive::PairConversation;
                        let seen = self
                            .session_pair_conversation(
                                &registration,
                                &mut token,
                                &mut registration_renewed,
                                &gate_token,
                                &peer_id,
                                &channel,
                            )
                            .await?;
                        match seen {
                            PairConversation::Private => true,
                            PairConversation::Shared => {
                                return refuse(
                                    "reply_target_not_direct",
                                    "That reply parent's conversation has other participants, so the reply would not go only to the requested recipient. Send a new message without \"reply_to\".",
                                )
                            }
                            PairConversation::Absent => {
                                return refuse(
                                    "reply_target_unverified",
                                    "The reply parent's conversation could not be confirmed as private to the requested recipient. Send a new message without \"reply_to\".",
                                )
                            }
                            PairConversation::Unknown => {
                                return refuse(
                                    "reply_target_unverified",
                                    "The reply parent's conversation could not be checked: Relaycast could not be reached or refused this session's credential. Nothing was sent; try again, or send a new message without \"reply_to\".",
                                )
                            }
                        }
                    }
                };
                Some((route.clone(), verified_direct))
            }
            _ => None,
            })
        }
        .await;
        let reply_binding = match reply_binding {
            Ok(binding) => binding,
            // The current destination checks block a resend of a journaled
            // reply, but an earlier attempt may have been accepted: its
            // original outcome alone may still answer it (never a new send
            // or claim). Otherwise it stays in doubt, as refused above.
            // An empty protected journal cannot exclude earlier ordinary
            // delivery with this key. Preserve destination refusal without
            // recommending a new message/key; journaled recovery stays first.
            Err(refused) if retry_of_journaled || idempotency_key.is_some() => {
                let recovered = self
                    .admit_op_sender_renewable(
                        &registration,
                        &token,
                        None,
                        endpoint.as_ref(),
                        reply_to.as_ref().map(|(parent, _)| parent.as_str()),
                        text,
                        false,
                        false,
                        false,
                        idempotency_key.as_deref(),
                        Admit::Recover,
                        &renewals,
                        false,
                        None,
                    )
                    .await;
                match recovered {
                    Ok((Some(op), _, _)) => {
                        recovery_only = true;
                        early_op = Some(op);
                        None
                    }
                    // Confirmed only: no protected operation under this key.
                    Err((error, _)) if error.code == not_delivered().code => {
                        return Err(keyed_destination_refusal(refused))
                    }
                    // The journal could not be read: it may hold one.
                    Err((error, _)) => return Err(error),
                    Ok(_) => return Err(keyed_destination_refusal(refused)),
                }
            }
            Err(refused) => return Err(refused),
        };
        let reply_to = reply_to.map(|(parent, _)| parent);
        // Checked above and allowed as a thread reply, but not confirmed
        // private to the recipient: never a protected reply.
        let non_direct_reply = reply_binding
            .as_ref()
            .is_some_and(|(_, verified_direct)| !verified_direct);
        // OP#106 admission, before any upload, claim or send: the actor's
        // settled mode under its lock. Ordinary sends hold the lock shared
        // until they finish; a protected one is prepared durably here (every
        // deterministic check included) so the claim below follows a
        // recoverable operation, never a local refusal.
        let admit = |token: Secret, verified: Option<crate::relay::store::ReplyRoute>| {
            let renewals = &renewals;
            let (registration, channel, endpoint, reply_to) =
                (&registration, &channel, &endpoint, &reply_to);
            let (paths, owner_approval, idempotency_key) =
                (&paths, &owner_approval, &idempotency_key);
            async move {
                self.admit_op_sender_renewable(
                    registration,
                    &token,
                    channel.as_deref(),
                    endpoint.as_ref(),
                    reply_to.as_deref(),
                    text,
                    !paths.is_empty(),
                    owner_approval.is_some(),
                    non_direct_reply,
                    idempotency_key.as_deref(),
                    if recovery_only {
                        Admit::Recover
                    } else {
                        Admit::New
                    },
                    renewals,
                    !recovery_only,
                    verified,
                )
                .await
            }
        };
        // The parent route whose destination was verified above.
        let mut verified_route = reply_binding.as_ref().map(|(route, _)| route.clone());
        let (protected_op, mut _ordinary_admission) = match early_op.take() {
            Some(op) => (Some(op), None),
            None => match admit(token.clone(), verified_route.clone()).await {
                Ok((op, admission, _)) => (op, admission),
                // relaygate refused the gate agent's bearer while binding it to
                // the runtime: nothing of this operation went out with it. Renew
                // the registration once (under the lock held above) and admit
                // again, which binds the new token.
                Err((error, true)) if registration.gate.is_some() && !registration_renewed => {
                    if self
                        .core
                        .renew_gate_locked_counted(
                            &registration.name,
                            Some(&token),
                            &mut registration_renewed,
                        )
                        .await
                        != crate::relay::agents::Renewal::Renewed
                    {
                        return Err(error);
                    }
                    token = gate_token()?;
                    // Admitted again only while a reply's parent conversation
                    // is still confirmed private with the renewed credential.
                    // Otherwise only an operation already journaled under the
                    // key may be answered, by its original outcome alone,
                    // decided under the actor lock; with none, in doubt, and
                    // a same-key retry runs every check again.
                    let verified = self
                        .reply_still_direct(
                            &registration,
                            &mut token,
                            &mut registration_renewed,
                            &gate_token,
                            reply_binding.as_ref(),
                            endpoint.as_ref(),
                        )
                        .await;
                    if let Some(verified) = verified {
                        let (op, _, _) = admit(token.clone(), verified.clone())
                            .await
                            .map_err(|(error, _)| error)?;
                        // A binding refusal established protected intent for
                        // this request. Operator opt-out during renewal may
                        // allow a later ordinary request, never downgrade this one.
                        let Some(op) = op else {
                            return Err(op_send_error(
                                crate::relay::op_sender::http::SendError::InDoubt,
                                true,
                            ));
                        };
                        verified_route = verified;
                        (Some(op), None)
                    } else {
                        let in_doubt = || {
                            op_send_error(crate::relay::op_sender::http::SendError::InDoubt, true)
                        };
                        let (op, _, _) = self
                            .admit_op_sender_renewable(
                                &registration,
                                &token,
                                None,
                                endpoint.as_ref(),
                                reply_to.as_deref(),
                                text,
                                false,
                                false,
                                false,
                                idempotency_key.as_deref(),
                                Admit::Recover,
                                &renewals,
                                false,
                                None,
                            )
                            .await
                            .map_err(|(error, _)| op_recovery_error(error))?;
                        let Some(op) = op else {
                            return Err(in_doubt());
                        };
                        recovery_only = true;
                        (Some(op), None)
                    }
                }
                Err((error, _)) => return Err(error),
            },
        };
        // A recovery decided anywhere (here, or under the actor lock) stays
        // one for the rest of this request: no later re-admission may send.
        if protected_op
            .as_ref()
            .is_some_and(crate::relay::op_sender::hook::ProtectedOp::outcome_only)
        {
            recovery_only = true;
        }
        // A keyed ordinary request has no protected journal proving it was
        // never dispatched. Preserve uncertainty about an earlier ordinary
        // attempt; only a fresh protected or unkeyed request is known unsent.
        let journaled = protected_op
            .as_ref()
            .is_some_and(crate::relay::op_sender::hook::ProtectedOp::journaled);
        send_trace::earlier_attempt(
            journaled || (protected_op.is_none() && idempotency_key.is_some()),
        );
        // Every file is uploaded before anything is claimed or sent: a file
        // that cannot be sent leaves no half-sent message and no lost
        // automatic answer behind.
        let confine = (session.directory.clone(), &self.core.config);
        send_trace::mark(send_trace::Stage::Uploading);
        let retry_uploads = if protected_op.is_none() {
            idempotency_key
                .as_deref()
                .map(|key| (&self.core, registration.agent_id.as_str(), key))
        } else {
            None
        };
        let attached = upload_files(&registration.base_url, &token, paths, confine, retry_uploads)
            .await
            .map_err(|mut error| {
                if idempotency_key.is_some() {
                    // Upload failure rules out a message only for this attempt.
                    // An earlier invocation under this key may have delivered.
                    error.message = format!(
                        "{} This attempt did not send a message. Earlier use of this Idempotency-Key may have delivered; preserve the same key and exact request, including files, for any retry.",
                        error.message.trim_end_matches(" Nothing was sent.")
                    );
                }
                error
            })?;
        let attachments: Vec<String> = attached.iter().map(|a| a.file_id.clone()).collect();
        // A protected send already answered from the journal takes no new
        // side effect: no automatic-answer claim.
        // An ordinary send claims its automatic answer here. A protected one
        // claims inside its dispatch, exactly the answer its journal fixed,
        // and only immediately before an actual send: never for a cached
        // answer or an outcome lookup, never a newer answer on a retry.
        // Hash the captured semantic/wire inputs, never mutable title/credit or
        // a secret. No raw operation is serialized into the evidence journal.
        let ordinary_operation = json!({
            "sender_target":registration.target,
            "channel":channel,
            "endpoint":endpoint.as_ref().map(|value| match value {
                Endpoint::Name(name) => json!({"name":name}),
                Endpoint::Address(address) => json!({"address":address}),
            }),
            "parent":reply_to,
            "verified_reply_route":reply_binding,
            "text":text, "attachments":attachments, "owner_approval":owner_approval,
        });
        // Retain known retry evidence across the passive read -> fresh claim
        // interval. It is a veto only: missing newer evidence cannot silently
        // downgrade reused uploaded IDs into a fresh answer claim/send.
        let replay_scope = attached.first().and_then(|file| file.replay_scope.as_ref());
        let require_tracked_upload_history = replay_scope.is_some();
        if let Some(observed) = replay_scope {
            let rebuilt = crate::relay::store::ordinary_fallbacks::Scope::for_send(
                &registration.agent_id,
                &registration.base_url,
                idempotency_key.as_deref().unwrap_or_default(),
                &ordinary_operation,
            )
            .map_err(|_| {
                ordinary_history_error(idempotency_key.as_deref().unwrap_or_default(), true, true)
            })?;
            if observed != &rebuilt {
                return Err(ordinary_history_error(
                    idempotency_key.as_deref().unwrap_or_default(),
                    true,
                    true,
                ));
            }
        }
        let mut ordinary_history_attempt = None;
        let ordinary_send = if let (Some(endpoint), None) = (&endpoint, &protected_op) {
            Some(ordinary_send::start(
                self.core.clone(),
                registration.clone(),
                endpoint.clone(),
                reply_to.clone(),
                registration.base_url.clone(),
                token.clone(),
                text.to_string(),
                attachments.clone(),
                owner_approval.clone(),
                idempotency_key.clone(),
                ordinary_operation.clone(),
                require_tracked_upload_history,
                renewals.clone(),
                _ordinary_admission.take(),
            ))
        } else {
            None
        };
        let base = &registration.base_url;
        let (channel, endpoint, reply_to, attachments, registration) =
            (&channel, &endpoint, &reply_to, &attachments, &registration);
        let owner_approval = &owner_approval;
        let send = |key: Option<String>, token: Secret| async move {
            // A delegate's owner approval goes to Relaycast beside the text,
            // exactly as the session gave it (`relay::delegation`).
            if let Some(approval) = owner_approval {
                use client::ApprovalDestination;
                let destination = match (channel, endpoint) {
                    (Some(channel), _) => ApprovalDestination::Channel(channel),
                    (None, Some(endpoint)) => ApprovalDestination::Direct(endpoint),
                    (None, None) => unreachable!("one send destination is required"),
                };
                let sent = client::send_with_owner_approval(
                    base,
                    &token,
                    destination,
                    text,
                    attachments,
                    approval,
                    key.clone(),
                )
                .await;
                return match (sent, channel) {
                    (Err(error), Some(channel)) if channels::not_a_member(&error) => {
                        client::join_channel(base, &token, channel).await?;
                        self.leave_as_forwarder(registration, channel).await;
                        client::send_with_owner_approval(
                            base,
                            &token,
                            ApprovalDestination::Channel(channel),
                            text,
                            attachments,
                            approval,
                            key,
                        )
                        .await
                    }
                    (sent, _) => sent,
                };
            }
            if let Some(channel) = channel {
                self.post(registration, &token, channel, text, attachments, key)
                    .await
            } else {
                let endpoint = endpoint.as_ref().expect("a direct-message endpoint");
                match (reply_to, attachments.is_empty()) {
                    (Some(parent), _) => client::reply(base, &token, parent, text, key).await,
                    (None, true) => client::send_dm(base, &token, endpoint, text, key).await,
                    (None, false) => {
                        client::send_dm_with_attachments(
                            base,
                            &token,
                            endpoint,
                            text,
                            attachments,
                            key,
                        )
                        .await
                    }
                }
            }
        };
        let was_protected = protected_op.is_some();
        if ordinary_send.is_none() {
            if !was_protected {
                if let Some(key) = idempotency_key.as_deref() {
                    ordinary_history_attempt = begin_ordinary_fallback_history(
                        &self.core,
                        &registration.agent_id,
                        base,
                        key,
                        &ordinary_operation,
                        true,
                    )
                    .await?;
                    if require_tracked_upload_history && ordinary_history_attempt.is_none() {
                        return Err(ordinary_history_error(key, true, true));
                    }
                }
            }
            send_trace::mark(send_trace::Stage::Writing);
        }
        let mut ordinary_sdk_backed = ordinary_send.is_none();
        let attempted_send = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dispatch_recovery_only = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut first =
            match protected_op {
                Some(op) => {
                    use crate::relay::op_sender::http::SendError;
                    use crate::relay::op_sender::Refusal;
                    // From here the request may have reached Relaycast: any
                    // failure that is not a definite answer is in doubt, and the
                    // same key recovers it.
                    let in_doubt = || op_send_error(SendError::InDoubt, true);
                    let dispatch =
                    |op: crate::relay::op_sender::hook::ProtectedOp,
                     verified_route: Option<crate::relay::store::ReplyRoute>| {
                        let attempted_send = attempted_send.clone();
                        let dispatch_recovery_only = dispatch_recovery_only.clone();
                        let renewals = renewals.clone();
                        let core = self.core.clone();
                        let (name, endpoint, reply_to, owner) = (
                            registration.name.clone(),
                            endpoint.clone(),
                            reply_to.clone(),
                            idempotency_key.clone().unwrap_or_default(),
                        );
                        async move {
                            // This flag belongs to the attempt producing the
                            // result, not an earlier A attempt before renewal.
                            attempted_send.store(false, std::sync::atomic::Ordering::SeqCst);
                            self.core.spawn_blocking_write(move || {
                                let _renewals = renewals;
                                let plan = op.answer_plan();
                                let journal_actor = op.journal_actor().to_string();
                                // Every actual reply POST rechecks the verified
                                // route after all binding/outcome waits. A frozen
                                // None plan still requires that fresh decision.
                                let outcome_observer = dispatch_recovery_only.clone();
                                op.dispatch_with_recovery_observer(
                                    &mut || {
                                        if reply_to.is_some() && verified_route.is_none() {
                                            dispatch_recovery_only
                                                .store(true, std::sync::atomic::Ordering::SeqCst);
                                            return Err(SendError::AnswerUnknown);
                                        }
                                        let claim = match &endpoint {
                                            Some(endpoint) => core
                                                .claim_socket_reply_target_on_route(
                                                    &name,
                                                    endpoint,
                                                    reply_to.as_deref(),
                                                    plan.as_ref().and_then(|p| p.target.as_deref()),
                                                    &owner,
                                                    plan.as_ref().is_some_and(|p| p.pre_queue),
                                                    &journal_actor,
                                                    verified_route.as_ref(),
                                                )
                                                .map_err(|error| {
                                                    match error {
                                            crate::relay::delivery::TargetClaimError::Reserved => {
                                                SendError::AnswerReserved
                                            }
                                            crate::relay::delivery::TargetClaimError::Taken => {
                                                SendError::AnswerTaken
                                            }
                                            crate::relay::delivery::TargetClaimError::Gone => {
                                                SendError::AnswerUnknown
                                            }
                                            crate::relay::delivery::TargetClaimError::NotSaved => {
                                                SendError::ClaimNotSaved
                                            }
                                        }
                                                }),
                                            _ => Ok(()),
                                        };
                                        if matches!(
                                            claim,
                                            Err(SendError::AnswerUnknown
                                                | SendError::AnswerTaken
                                                | SendError::AnswerReserved)
                                        ) {
                                            dispatch_recovery_only
                                                .store(true, std::sync::atomic::Ordering::SeqCst);
                                        }
                                        claim?;
                                        attempted_send
                                            .store(true, std::sync::atomic::Ordering::SeqCst);
                                        Ok(())
                                    },
                                    &mut || {
                                        outcome_observer
                                            .store(true, std::sync::atomic::Ordering::SeqCst);
                                    },
                                )
                            })
                            .await
                            .map_err(|_| in_doubt())
                        }
                    };
                    let mut redispatched = false;
                    let mut result = dispatch(op, verified_route.clone()).await?;
                    recovery_only |=
                        dispatch_recovery_only.load(std::sync::atomic::Ordering::SeqCst);
                    // relaygate refused the gate agent's bearer (401, on the send
                    // or the outcome lookup; not a 403). The journal entry stays
                    // pending. Renew the registration once (under the lock held
                    // above), bind the new token to the same runtime incarnation,
                    // and send the identical frozen request with it. If either
                    // step fails, the operation stays pending and in doubt.
                    if registration.gate.is_some()
                        && !registration_renewed
                        && matches!(
                            result,
                            Err(SendError::Refused(Refusal::Unauthorized)
                                | SendError::OutcomeRefused(Refusal::Unauthorized))
                        )
                    {
                        if self
                            .core
                            .renew_gate_locked_counted(
                                &registration.name,
                                Some(&token),
                                &mut registration_renewed,
                            )
                            .await
                            != crate::relay::agents::Renewal::Renewed
                        {
                            return Err(in_doubt());
                        }
                        token = gate_token().map_err(|_| in_doubt())?;
                        // This /send's one renewal is spent: no check below may
                        // renew this sender again.
                        // The first dispatch may have reached Relaycast: no
                        // later failure of this request may report it unsent.
                        redispatched = true;
                        // A reply is resent only while its parent conversation
                        // is still confirmed private to the recipient with the
                        // renewed credential; otherwise it may only learn its
                        // original outcome (a same-key retry runs every check).
                        let verified = if recovery_only {
                            // Outcome-only recovery has no destination authority
                            // to acquire and must not depend on privacy lookup.
                            None
                        } else {
                            self.reply_still_direct(
                                registration,
                                &mut token,
                                &mut registration_renewed,
                                &gate_token,
                                reply_binding.as_ref(),
                                endpoint.as_ref(),
                            )
                            .await
                        };
                        let still_direct = verified.is_some();
                        // A recovery stays one: re-admitted as such, it can only
                        // learn the original outcome, never send.
                        let (again, _, _) = self
                            .admit_op_sender_renewable(
                                registration,
                                &token,
                                None,
                                endpoint.as_ref(),
                                reply_to.as_deref(),
                                text,
                                false,
                                false,
                                false,
                                idempotency_key.as_deref(),
                                if recovery_only || !still_direct {
                                    Admit::Recover
                                } else {
                                    Admit::New
                                },
                                &renewals,
                                false,
                                verified.clone().flatten(),
                            )
                            .await
                            .map_err(|(error, _)| op_recovery_error(error))?;
                        let Some(again) = again else {
                            return Err(in_doubt());
                        };
                        if again.outcome_only() {
                            recovery_only = true;
                        }
                        // Admission and the final pre-POST claim must use the
                        // same freshly verified route, including benign metadata.
                        verified_route = verified.flatten();
                        result = dispatch(again, verified_route.clone()).await?;
                        recovery_only |=
                            dispatch_recovery_only.load(std::sync::atomic::Ordering::SeqCst);
                    }
                    match result {
                        Ok(receipt) => Ok(client::Sent {
                            conversation_id: receipt
                                .receipt
                                .get("conversation_id")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            recipients: receipt
                                .receipt
                                .get("recipients")
                                .filter(|v| v.is_array())
                                .cloned(),
                            delivery: receipt
                                .receipt
                                .get("delivery")
                                .filter(|v| v.is_object())
                                .cloned(),
                            message_id: Some(receipt.message_id),
                            to: None,
                        }),
                        // The first attempt's own claim could not be saved: it
                        // sent nothing.
                        Err(SendError::ClaimNotSaved) if !journaled && !redispatched => {
                            return Err(op_send_error(SendError::ClaimNotSaved, false))
                        }
                        Err(SendError::AnswerReserved) if !journaled && !redispatched => {
                            return Err(op_send_error(SendError::AnswerReserved, false))
                        }
                        Err(error) => return Err(op_send_error(error, true)),
                    }
                }
                None => match ordinary_send {
                    Some(pending) => {
                        let (result, admission, history) = pending.finish().await?;
                        _ordinary_admission = admission;
                        ordinary_history_attempt = history;
                        result
                    }
                    None => send(idempotency_key.clone(), token.clone()).await,
                },
            };
        // Preserve the pinned SDK's finite live-request retry policy (three
        // total attempts): keyed 5xx or a known pre-handler admission denial.
        // Only this still-live request owns retries, never the retained owner.
        // A current refusal describes only this invocation. Capture the
        // older operation's passive uncertainty before explanation can await;
        // its exact key must also survive a deadline during that explanation.
        let prior_ordinary_possible = ordinary_history_attempt
            .as_ref()
            .is_some_and(|attempt| attempt.prior_possible());
        if prior_ordinary_possible {
            if let Some(key) = idempotency_key.as_deref() {
                send_trace::ordinary_retry_key(key);
            }
        }
        let mut earlier_ordinary_uncertain = false;
        if !was_protected && endpoint.is_some() {
            for (attempt, backoff_ms) in [200, 400].into_iter().enumerate() {
                let delay_ms = match &first {
                    Err(relaycast::RelayError::Api {
                        status,
                        code,
                        retry_after_ms,
                        ..
                    }) if ((500..=599).contains(status) && idempotency_key.is_some())
                        || matches!(
                            code.as_str(),
                            "workspace_busy" | "workspace_admission_unavailable"
                        ) =>
                    {
                        retry_after_ms.unwrap_or(backoff_ms).min(5000)
                    }
                    _ => break,
                };
                // A later rejection only describes that later attempt. Keep
                // any earlier keyed 5xx whose commit was never confirmed.
                earlier_ordinary_uncertain |= idempotency_key.is_some()
                    && first.as_ref().is_err_and(|error| matches!(error,
                        relaycast::RelayError::Api { status: 500..=599, code, .. }
                            if !matches!(code.as_str(), "workspace_busy" | "workspace_admission_unavailable")));
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                first = client::send_ordinary_once(
                    base,
                    &token,
                    endpoint.as_ref().expect("ordinary direct send"),
                    reply_to.as_deref(),
                    text,
                    attachments,
                    owner_approval.as_ref(),
                    idempotency_key.clone(),
                    attempt == 0 && idempotency_key.is_some(),
                )
                .await;
                if let Err(relaycast::RelayError::Api { attempts, .. }) = &mut first {
                    *attempts = (attempt + 2) as u32;
                }
            }
        }
        // relaygate refused the gate agent's token (it expired): nothing was
        // sent, so it registers again, once, under the lock held above, and
        // the send is repeated with the new token. A second refusal stands.
        if registration.gate.is_some()
            && !registration_renewed
            && first
                .as_ref()
                .is_err_and(crate::relay::sdk_gaps::is_gate_unauthenticated)
            && self
                .core
                .renew_gate_locked_counted(
                    &registration.name,
                    Some(&token),
                    &mut registration_renewed,
                )
                .await
                == crate::relay::agents::Renewal::Renewed
        {
            token = gate_token()?;
            ordinary_sdk_backed = true;
            first = send(idempotency_key.clone(), token.clone()).await;
        }
        let mut generated_key = None;
        let sent = match first {
            // An unkeyed first attempt stays on Relaycast's fast path. A
            // refused TCP connection cannot have reached the server, so only
            // that unambiguous transport failure is retried with a generated
            // key. Timeouts and mid-response failures may have committed and
            // are returned to the caller instead of risking a second message.
            Err(error) if idempotency_key.is_none() && retry_unkeyed_after(&error) => {
                #[cfg(test)]
                ordinary_claim_probe::observe_after_connect_refusal(&self.core.store.path());
                tokio::time::sleep(Duration::from_millis(50)).await;
                let key = format!("probe-send-v1-{}", crate::relay::store::random_uuid());
                ordinary_history_attempt =
                    match begin_generated_ordinary_fallback_history_with_uploaded(
                        &self.core,
                        &registration.agent_id,
                        base,
                        &key,
                        &ordinary_operation,
                        send_files::uploaded_snapshot(&attached),
                    )
                    .await
                    {
                        Ok(attempt) => attempt,
                        Err(storage) => {
                            // No fallback SDK call exists to settle; preserve the
                            // initial definitely-refused connection's normal path.
                            let _ = self.settle(Err(error), registration, endpoint).await;
                            return Err(storage);
                        }
                    };
                generated_key = Some(key.clone());
                ordinary_sdk_backed = true;
                send(Some(key), token.clone()).await
            }
            result => result,
        };
        send_trace::mark(send_trace::Stage::Receipt);
        let uncertain = !was_protected && sent.as_ref().is_err_and(|error| {
            ordinary_send_uncertain(error, idempotency_key.is_some() || generated_key.is_some(), ordinary_sdk_backed)
                // A channel helper may have POSTed, joined and POSTed again.
                // A constructor error from its later subcall cannot close
                // recorded history for an earlier possibly accepted POST.
                || (ordinary_sdk_backed && channel.is_some()
                    && (generated_key.is_some() || ordinary_history_attempt.is_some()))
        });
        if !earlier_ordinary_uncertain && !uncertain {
            if let Err(error) = &sent {
                if generated_key.is_some() {
                    send_trace::retry_not_written(&OutboundError::relaycast(error));
                }
                if let Some(history) = ordinary_history_attempt.take() {
                    finish_unwritten_fallback_history(&self.core, history).await;
                }
            }
        }
        let recovery_key = generated_key.as_deref().or_else(|| {
            prior_ordinary_possible
                .then_some(idempotency_key.as_deref())
                .flatten()
        });
        let outcome_error = if uncertain || (prior_ordinary_possible && sent.is_err()) {
            Some(recovery_key.map_or_else(
                || ordinary_uncertain_error(idempotency_key.is_some()),
                generated_ordinary_uncertain,
            ))
        } else if earlier_ordinary_uncertain && sent.is_err() {
            Some(OutboundError::new(504, "send_in_doubt",
                "An earlier send attempt may have been accepted. Retry with the same Idempotency-Key, recipient, parent and text to recover its outcome."))
        } else {
            None
        };
        // Always process an actual SDK/HTTP Result through the ordinary
        // recipient settlement before exposing its conservative outcome.
        // This helper is diagnostic/recipient handling, not a claim write.
        let settled = self.settle(sent, registration, endpoint).await;
        if let Some(error) = outcome_error {
            return Err(error);
        }
        let sent = settled?;
        let reply_binding = if was_protected {
            verified_route.map(|route| (route, true))
        } else {
            reply_binding
        };
        let mut answer = match (&channel, &endpoint) {
            (Some(channel), _) => json!({
                "from": registration.name,
                "channel": channel,
                "message_id": sent.message_id,
            }),
            (None, Some(endpoint)) => {
                let mut answer = json!({
                    "from": registration.name,
                    // The caller's requested recipient. For a reply this is
                    // not a resolved route; see "reply" below.
                    "to": endpoint.value(),
                    "message_id": sent.message_id,
                    "conversation_id": sent.conversation_id,
                    "recipients": sent.recipients,
                    "delivery": sent.delivery,
                });
                if let (Some(parent), Some((route, verified_direct))) = (&reply_to, &reply_binding)
                {
                    if !was_protected
                        || (!recovery_only
                            && attempted_send.load(std::sync::atomic::Ordering::SeqCst))
                    {
                        answer["reply"] = json!({
                            "parent": parent,
                            "requested_to": endpoint.value(),
                            // Only a conversation Relaycast confirmed private to
                            // the recipient is direct; otherwise the parent's own.
                            "destination": if *verified_direct { "direct" } else { route.destination() },
                            "parent_kind": route.kind,
                            "channel_id": route.channel_id,
                            "recipient_checked": verified_direct,
                        });
                    }
                }
                answer
            }
            _ => unreachable!("one send destination is required"),
        };
        if !attached.is_empty() {
            answer["attachments"] = attached
                .iter()
                .map(|a| {
                    json!({"file_id": a.file_id, "filename": a.filename,
                        "content_type": a.content_type, "size_bytes": a.size_bytes})
                })
                .collect();
        }
        Ok(answer)
    }

    pub async fn register(
        &self,
        pid: i32,
        uid: u32,
        request: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        if request
            .keys()
            .any(|key| key != "name" && key != "description")
        {
            return Err(OutboundError::new(
                400,
                "invalid_request",
                "POST /register accepts only optional name and description fields.",
            ));
        }
        let raw_name = match request.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) if !name.trim().is_empty() => Some(name.clone()),
            Some(_) => {
                return Err(OutboundError::new(
                    400,
                    "invalid_name",
                    "name must be a non-empty string when provided.",
                ))
            }
        };
        let description = match request.get("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => {
                Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                    .filter(|text| !text.is_empty())
            }
            Some(_) => {
                return Err(OutboundError::new(
                    400,
                    "invalid_description",
                    "description must be a string when provided.",
                ))
            }
        };
        let session = self.identify(pid, uid).await?;
        if !is_supported_kind(session.target.kind) {
            return Err(OutboundError::new(
                400,
                "unsupported_session_kind",
                "This kind of session cannot register itself on the relay.",
            ));
        }
        self.admit(&session.target.key())?;
        if !self.core.allows_self_registration() {
            return Err(OutboundError::new(
                403,
                "not_allowed",
                "Turn on \"Let sessions put themselves on the relay\" in Agent Relay Settings first.",
            ));
        }
        let name = match &raw_name {
            Some(raw) => Some(crate::relay::agents::normalize_name(raw).ok_or_else(|| {
                OutboundError::new(
                    400,
                    "invalid_name",
                    "Use 2–48 lowercase letters, digits and single dashes.",
                )
            })?),
            None => None,
        };
        let registered = self
            .core
            .store
            .read(|store| store.registration_for(&session.target).is_some());
        if !registered {
            // The kernel already named the exact session; its fleet
            // ownership is read fresh, never from a listing that may lag.
            let directory = self.core.plugins.sessions.clone();
            let target = session.target.clone();
            let owned = tokio::task::spawn_blocking(move || directory.fleet_owned(&target))
                .await
                .unwrap_or_else(|_| Err("The fleet could not be read.".into()));
            match owned {
                Ok(false) => {}
                Ok(true) => {
                    return Err(OutboundError::new(
                        403,
                        "not_a_relay_session",
                        "This session is already managed by this computer's relay.",
                    ))
                }
                Err(message) => return Err(OutboundError::new(503, "fleet_unavailable", message)),
            }
        }
        let registered = self
            .core
            .register_session(&session, name.as_deref(), description.as_deref(), true)
            .await
            .map_err(|error| match error.data.kind {
                ErrorKind::Conflict => OutboundError::new(409, "name_taken", error.message),
                ErrorKind::InvalidParams => OutboundError::new(400, "invalid_name", error.message),
                _ => OutboundError::from_rpc(&error, "registration_failed"),
            })?;
        Ok(json!({
            "name": registered.name,
            "address": registered.address,
            "session_id": session.target.id,
            "direct_delivery": self.setup.session_delivers_directly(session.target.kind),
            "already_registered": registered.already_registered,
        }))
    }

    pub async fn unregister(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        self.admit(&session.target.key())?;
        // A registration of this session still being created finishes
        // first, so it is removed rather than missed; the lock is released
        // before removal, which takes it again.
        let registration = {
            let lock = self.core.target_locks.get(&session.target.key());
            let _settled = lock.lock().await;
            self.core
                .store
                .read(|store| store.registration_for(&session.target).cloned())
        };
        let Some(registration) = registration else {
            return Ok(json!({"registered": false, "already_unregistered": true}));
        };
        self.core
            .unregister(&registration.name)
            .await
            .map_err(|error| OutboundError::from_rpc(&error, "unregistration_failed"))?;
        Ok(json!({"registered": false, "already_unregistered": false}))
    }

    /// `GET /agents`: the workspace the caller's own registration is in,
    /// read with that registration's key (so a session never sees a
    /// workspace the app switched to later), cached for 30 s.
    pub async fn agents(
        &self,
        pid: i32,
        uid: u32,
        query: &[(String, String)],
    ) -> Result<Value, OutboundError> {
        let filter = |key: &str| {
            query
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        let (session, registration, _) = self.authorize(pid, uid).await?;
        self.admit(&session.target.key())?;
        // A gate agent has no workspace key: relaygate answers the roster
        // to its own token, filtered to the agents it may reach.
        let gate = registration.gate.is_some();
        let key = if gate {
            self.core.store.read(|s| s.token(&registration.name))
        } else {
            self.core.key_for(&registration)
        }
        .ok_or_else(|| {
            OutboundError::new(
                401,
                "not_signed_in",
                "Agent Relay is not signed in to a workspace.",
            )
        })?;
        let where_runs = filter("where").filter(|w| !w.is_empty());
        if where_runs.is_some_and(|w| !["this_computer", "cloud", "other_desktop"].contains(&w)) {
            return Err(OutboundError::new(
                400,
                "invalid_where",
                "where must be this_computer, cloud, or other_desktop.",
            ));
        }
        let include_idle = filter("include_idle") == Some("1");
        let base = registration.base_url.clone();
        let RosterAnswer {
            fetched_at_ms,
            items,
            stale,
        } = if gate {
            self.gate_roster(&base, &registration.name, &key, include_idle)
                .await?
        } else {
            self.roster(&base, &key, include_idle).await?
        };

        // This computer's agents are the registrations whose sessions the
        // delivery pass last found running (`missing_since` unset), and the
        // caller itself. Discovering every session here instead waited on
        // the Codex app's owner discovery, tens of seconds on a busy
        // computer, on every request.
        let local = local_roster_membership(&self.core, &registration.name, &base, &key, gate);
        let mut agents = roster_rows(&self.core, &items, &local, None);
        if !agents.iter().any(|a| a.name == registration.display_name()) {
            agents.push(self.core.own_roster_row(&registration));
        }
        let q = filter("q").unwrap_or_default().trim().to_lowercase();
        let rows: Vec<Value> = agents
            .into_iter()
            .filter_map(|agent| {
                let is_self = registration.answers_to(&agent.name);
                let location = if is_self {
                    "this_computer"
                } else {
                    agent.where_runs.as_str()
                };
                let status = if is_self {
                    "active".to_string()
                } else {
                    agent.status.clone()
                };
                if !include_idle && status != "active" {
                    return None;
                }
                if where_runs.is_some_and(|w| w != location) {
                    return None;
                }
                if !q.is_empty()
                    && !agent.name.to_lowercase().contains(&q)
                    && !agent.description.to_lowercase().contains(&q)
                {
                    return None;
                }
                let mut row = json!({
                    "name": agent.name,
                    "address": agent.address,
                    "kind": agent.kind,
                    "where": location,
                    "status": status,
                    "last_seen_ms": agent.last_seen_ms,
                    "description": agent.description,
                    "is_self": is_self,
                });
                // What a live agent is doing, only when its desktop says.
                if let Some(activity) = agent.activity {
                    row["activity"] = json!(activity);
                }
                Some(row)
            })
            .collect();
        // This computer's agents not reading their relay messages are marked.
        let rows = self.core.mark_inbox_stalls(rows);
        Ok(json!({"agents": rows, "fetched_at_ms": fetched_at_ms, "stale": stale}))
    }

    /// The workspace's agents, cached per origin, key and idle choice; the
    /// cache window starts when a read completes. One read per roster runs
    /// at a time, and a request waits on it for at most `ROSTER_WAIT`: past
    /// that, or when the read fails transiently, the last-known roster
    /// answers, marked stale.
    pub(crate) async fn roster(
        &self,
        base: &str,
        key: &Secret,
        include_idle: bool,
    ) -> Result<RosterAnswer, OutboundError> {
        let cache_key = format!("{base}\n{}\n{include_idle}", key.expose());
        self.roster_cached_as(base, key, cache_key, include_idle)
            .await
    }

    /// [`Outbound::roster`] read with a gate agent's `rg_` token, cached
    /// under the agent's name instead: the token changes at every renewal,
    /// and one copy per agent is kept, not one per token it ever held.
    async fn gate_roster(
        &self,
        base: &str,
        name: &str,
        token: &Secret,
        include_idle: bool,
    ) -> Result<RosterAnswer, OutboundError> {
        let cache_key = format!("{base}\ngate:{name}\n{include_idle}");
        self.roster_cached_as(base, token, cache_key, include_idle)
            .await
    }

    async fn roster_cached_as(
        &self,
        base: &str,
        key: &Secret,
        cache_key: String,
        include_idle: bool,
    ) -> Result<RosterAnswer, OutboundError> {
        let (last, read) = {
            let mut rosters = self.rosters.lock().unwrap();
            let last = rosters.cached.get(&cache_key).cloned();
            if let Some(cached) = &last {
                if cached.expires > (self.clock)() {
                    return Ok(RosterAnswer {
                        fetched_at_ms: cached.fetched_at_ms,
                        items: cached.items.clone(),
                        stale: false,
                    });
                }
            }
            let read = rosters
                .reading
                .entry(cache_key.clone())
                .or_insert_with(|| self.start_roster_read(&cache_key, base, key, include_idle))
                .clone();
            (last, read)
        };
        let failure = match tokio::time::timeout(ROSTER_WAIT, read).await {
            Ok(Ok((fetched_at_ms, items))) => {
                return Ok(RosterAnswer {
                    fetched_at_ms,
                    items,
                    stale: false,
                })
            }
            Ok(Err(error)) if !transient(&error) => return Err(error),
            Ok(Err(error)) => error,
            Err(_) => OutboundError::new(
                504,
                "relaycast_slow",
                format!(
                    "Agent Relay did not list the workspace's agents within {} s; retry in a moment.",
                    ROSTER_WAIT.as_secs()
                ),
            ),
        };
        match last {
            Some(cached) => Ok(RosterAnswer {
                fetched_at_ms: cached.fetched_at_ms,
                items: cached.items,
                stale: true,
            }),
            None => Err(failure),
        }
    }

    /// Starts reading one roster on its own task, so a request that stops
    /// waiting does not cancel it: its answer is cached for the next one.
    fn start_roster_read(
        &self,
        cache_key: &str,
        base: &str,
        key: &Secret,
        include_idle: bool,
    ) -> RosterRead {
        let rosters = self.rosters.clone();
        let core = self.core.clone();
        let clock = self.clock.clone();
        let (cache_key, base, key) = (cache_key.to_string(), base.to_string(), key.clone());
        let task = tokio::spawn(async move {
            let result = async {
                let workspace = core.relaycast_scope(&base, &key);
                if !core.relaycast_poll_allowed(&workspace) {
                    return Err(OutboundError::new(
                        429,
                        "rate_limited",
                        "The workspace's agent roster is paused while its request limit recovers.",
                    ));
                }
                let http = sdk_gaps::http(&base, &key).map_err(|e| OutboundError::relaycast(&e))?;
                let read =
                    sdk_gaps::list_agents(&http, if include_idle { "all" } else { "active" }).await;
                core.observe_relaycast_result(&workspace, &read);
                read.map_err(|e| OutboundError::relaycast(&e))
            }
            .await;
            let mut rosters = rosters.lock().unwrap();
            rosters.reading.remove(&cache_key);
            let items = result?;
            let fetched_at_ms = now_ms();
            rosters.cached.insert(
                cache_key,
                CachedRoster {
                    expires: clock() + ROSTER_CACHE,
                    fetched_at_ms,
                    items: items.clone(),
                },
            );
            Ok((fetched_at_ms, items))
        });
        async move {
            task.await.unwrap_or_else(|_| {
                Err(OutboundError::new(
                    502,
                    "relaycast_error",
                    "The workspace's agents could not be read.",
                ))
            })
        }
        .boxed()
        .shared()
    }

    /// `GET /setup/status` for a caller that must not change settings. The
    /// same body as status, without the agent-led defaults.
    async fn observe_setup_status(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        self.admit(&session.target.key())?;
        let mut status = self.setup.status(&session).await;
        // The probe the rules and hints name (the space-free link when it is
        // in use), so the SessionStart hook's commands match Claude's rules:
        // the hook runs in a process of its own, which cannot tell.
        if let (Some(fields), Some(probe)) = (status.as_object_mut(), fetch::probe_executable()) {
            fields.insert("probe".into(), json!(probe.to_string_lossy()));
        }
        Ok(status)
    }

    async fn setup_route(
        &self,
        pid: i32,
        uid: u32,
        route: &str,
        request: Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        self.admit(&session.target.key())?;
        self.setup.handle(&session, route, request).await
    }
}

/// The supported live session the process `pid` runs inside, as the
/// session directory walks up to it. The relay-send socket names its caller
/// with this, and the bridge uses it to keep sessions from sending as the
/// person (`relay::person_guard`). A walk that could not finish names no
/// session.
pub(crate) async fn caller_session(core: &Core, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
    let directory = core.plugins.sessions.clone();
    tokio::task::spawn_blocking(move || directory.caller(pid))
        .await
        .unwrap_or(Err(CallerMiss::NotASession))
}

tokio::task_local! {
    /// The send token a send route's request carried, for `identify`.
    static SEND_TOKEN: Option<String>;
}

/// Runs `body` with `token` as the send token `identify` may use.
pub(crate) async fn with_send_token<T>(
    token: Option<String>,
    body: impl std::future::Future<Output = T>,
) -> T {
    SEND_TOKEN.scope(token, body).await
}

/// Reads one HTTP/1.1 request; `None` when the peer closed without one (a
/// liveness probe).
async fn read_request(stream: &mut CoreStream) -> Result<Option<Request>, OutboundError> {
    let mut data = Vec::new();
    let header_end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        if data.len() > MAX_HEADER_BYTES {
            return Err(OutboundError::new(
                400,
                "bad_request",
                "HTTP headers are too large.",
            ));
        }
        let mut buffer = [0u8; 8192];
        let read = stream.read(&mut buffer).await.map_err(|_| closed())?;
        if read == 0 {
            return if data.is_empty() {
                Ok(None)
            } else {
                Err(closed())
            };
        }
        data.extend_from_slice(&buffer[..read]);
    };
    let head = String::from_utf8_lossy(&data[..header_end - 4]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let parts: Vec<&str> = first.split_whitespace().collect();
    let [method, target, version] = parts.as_slice() else {
        return Err(OutboundError::new(
            400,
            "bad_request",
            "Invalid HTTP request line.",
        ));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(OutboundError::new(
            400,
            "bad_request",
            "Invalid HTTP request line.",
        ));
    }
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_lowercase(), value.trim().to_string());
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err(OutboundError::new(
            400,
            "bad_request",
            "Chunked request bodies are not supported.",
        ));
    }
    let too_large = || {
        OutboundError::new(
            413,
            "too_large",
            format!("Send at most {MAX_BODY_BYTES} bytes."),
        )
    };
    let length = match headers.get("content-length") {
        None => 0,
        Some(raw) => raw.parse::<usize>().map_err(|_| too_large())?,
    };
    if length > MAX_BODY_BYTES {
        return Err(too_large());
    }
    let mut body = data[header_end..].to_vec();
    while body.len() < length {
        let mut buffer = vec![0u8; (length - body.len()).min(8192)];
        let read = stream.read(&mut buffer).await.map_err(|_| closed())?;
        if read == 0 {
            return Err(closed());
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(length);
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (*target, ""),
    };
    Ok(Some(Request {
        method: method.to_uppercase(),
        path: path.to_string(),
        query: url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect(),
        headers,
        body,
    }))
}

fn closed() -> OutboundError {
    OutboundError::new(400, "closed", "The connection closed mid-request.")
}

async fn write_response(stream: &mut CoreStream, status: u16, payload: &Value) {
    write_response_after(stream, status, payload, None).await;
}

async fn write_response_after(
    stream: &mut CoreStream,
    status: u16,
    payload: &Value,
    retry_after_secs: Option<u64>,
) {
    let response = http_response(status, payload, retry_after_secs);
    // The handler has already finished its durable bookkeeping. A caller
    // that stops reading may lose this response, never hold the daemon open.
    // Bound the actual write+shutdown future; do not cancel admitted effects.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    })
    .await;
}

/// One complete HTTP/1.1 response; `Retry-After` only when the failure
/// named one, so a caller backs off as long as the upstream asked.
fn http_response(status: u16, payload: &Value, retry_after_secs: Option<u64>) -> String {
    let body = format!("{payload}\n");
    let retry_after = retry_after_secs
        .map(|secs| format!("Retry-After: {secs}\r\n"))
        .unwrap_or_default();
    format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\n{retry_after}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        http::reason(status),
        body.len()
    )
}

/// A credential-free description of a failed Relaycast call, for the log.
fn relaycast_failure_cause(error: &relaycast::RelayError) -> String {
    match error {
        relaycast::RelayError::Api {
            status,
            code,
            request_id,
            ..
        } => match request_id {
            Some(request_id) => format!("http_{status}:{code} request_id={request_id}"),
            None => format!("http_{status}:{code}"),
        },
        relaycast::RelayError::Http(error) if error.is_timeout() => "timeout".into(),
        relaycast::RelayError::Http(error) if error.is_connect() => "connect".into(),
        relaycast::RelayError::Http(error) if error.is_body() || error.is_decode() => "read".into(),
        relaycast::RelayError::Http(_) => "http".into(),
        relaycast::RelayError::Json(_) => "invalid_response".into(),
        _ => "transport".into(),
    }
}

async fn write_error(stream: &mut CoreStream, error: &OutboundError) {
    let payload = json!({"ok": false, "error": {"code": error.code, "message": error.message}});
    write_response_after(stream, error.status, &payload, error.retry_after_secs).await;
}

/// One file's identity, so cleanup removes only what this core created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    #[cfg(unix)]
    fn of(metadata: &fs::Metadata) -> Identity {
        Identity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    /// Windows' stable std has no file index: a file's creation and last
    /// write times tell a rewritten pointer (a new file, renamed into place)
    /// from the one this core wrote.
    #[cfg(windows)]
    fn of(metadata: &fs::Metadata) -> Identity {
        use std::os::windows::fs::MetadataExt;
        Identity {
            device: metadata.creation_time(),
            inode: metadata.last_write_time(),
        }
    }

    /// A named pipe has no file; it goes when its last instance closes.
    #[cfg(windows)]
    const PIPE: Identity = Identity {
        device: 0,
        inode: 0,
    };
}

/// This user's socket at `path`, if one is there; an error for anything
/// else, which is never deleted.
#[cfg(unix)]
fn owned_socket(path: &Path) -> Result<Option<Identity>, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
        Ok(metadata) if !metadata.file_type().is_socket() => Err(format!(
            "Refusing to replace non-socket entry at {}.",
            path.display()
        )),
        Ok(metadata) if metadata.uid() != current_uid() => Err(format!(
            "Refusing to replace a socket not owned by this user at {}.",
            path.display()
        )),
        Ok(metadata) => Ok(Some(Identity::of(&metadata))),
    }
}

/// No file stands for a named pipe, so nothing is ever there to replace.
#[cfg(windows)]
fn owned_socket(_path: &Path) -> Result<Option<Identity>, String> {
    Ok(None)
}

#[cfg(unix)]
fn remove_socket(path: &Path, expected: Identity) -> bool {
    owned_socket(path) == Ok(Some(expected)) && fs::remove_file(path).is_ok()
}

#[cfg(windows)]
fn remove_socket(_path: &Path, _expected: Identity) -> bool {
    true
}

fn answers(path: &Path) -> bool {
    transport::is_served(path)
}

/// A directory only this user owns, made private.
#[cfg(unix)]
fn private_directory(path: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| e.to_string())?;
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if metadata.file_type().is_symlink() {
        // A private runtime directory may be reached through a user-owned
        // link (for example when volatile state lives on tmpfs). Never
        // chmod through it, or accept a target another user can access.
        let target = fs::metadata(path).map_err(|e| e.to_string())?;
        if metadata.uid() == current_uid()
            && target.is_dir()
            && target.uid() == current_uid()
            && target.mode() & 0o077 == 0
        {
            return Ok(());
        }
        return Err(format!(
            "{} must link to a private directory this user owns.",
            path.display()
        ));
    }
    if !metadata.is_dir() || metadata.uid() != current_uid() {
        return Err(format!(
            "{} must be a directory this user owns.",
            path.display()
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())
}

/// A directory, created if missing. Windows has no mode bits to set: the
/// directory inherits the user profile's ACL, which is already private.
#[cfg(windows)]
fn private_directory(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| e.to_string())?;
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_dir() {
        return Err(format!("{} must be a directory.", path.display()));
    }
    Ok(())
}

fn write_pointer(pointer: &Path, socket: &Path) -> Result<Identity, String> {
    let directory = pointer.parent().ok_or("The pointer has no directory.")?;
    private_directory(directory)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".relay-socket.")
        .tempfile_in(directory)
        .map_err(|e| e.to_string())?;
    use std::io::Write;
    // Windows: the file inherits the user profile's private ACL.
    #[cfg(unix)]
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    writeln!(temporary, "{}", socket.display()).map_err(|e| e.to_string())?;
    temporary.as_file().sync_all().map_err(|e| e.to_string())?;
    temporary.persist(pointer).map_err(|e| e.to_string())?;
    let metadata = fs::symlink_metadata(pointer).map_err(|e| e.to_string())?;
    Ok(Identity::of(&metadata))
}

/// Removes the pointer only while it is still the file this core wrote and
/// still names its socket: a newer core's pointer stays.
fn remove_pointer(pointer: &Path, socket: &Path, expected: Identity) {
    let Ok(metadata) = fs::symlink_metadata(pointer) else {
        return;
    };
    let names_ours =
        fs::read_to_string(pointer).is_ok_and(|text| text.trim() == socket.display().to_string());
    if Identity::of(&metadata) == expected && names_ours {
        let _ = fs::remove_file(pointer);
    }
}

/// The serving relay-send socket. Stopping (or dropping) it removes the
/// socket and the pointer, each only while it is still this core's.
pub struct RelaySocket {
    path: PathBuf,
    pointer: PathBuf,
    socket_identity: Identity,
    /// Kept in `serving`, which a reclaim updates when it rewrites the
    /// pointer.
    serving: ServingPath,
    stopping: tokio::sync::watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<bool>>,
}

impl RelaySocket {
    /// Serves `outbound` at `path` and writes the pointer. A live socket
    /// another core or app serves is left alone (an error); an unresponsive
    /// one of this user's is replaced; anything that is not a socket is
    /// never deleted. Starting is serialized across processes by a lock
    /// beside the socket.
    pub fn start(
        outbound: Arc<Outbound>,
        path: &Path,
        pointer: &Path,
        serving: ServingPath,
    ) -> Result<RelaySocket, String> {
        let failed = |why: String| format!("Could not open {}: {why}", path.display());
        if !fits_unix_socket(path) {
            return Err(failed("the socket path is too long".into()));
        }
        let directory = path.parent().ok_or_else(|| failed("no directory".into()))?;
        private_directory(directory).map_err(failed)?;
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let lock = options
            .open(directory.join(format!(".{SOCKET_NAME}.lock")))
            .map_err(|e| failed(e.to_string()))?;
        let metadata = lock.metadata().map_err(|e| failed(e.to_string()))?;
        // Windows has no file uid; the directory is inside this user's
        // private profile.
        #[cfg(unix)]
        let owned = metadata.uid() == current_uid();
        #[cfg(windows)]
        let owned = true;
        if !metadata.is_file() || !owned {
            return Err(failed("the start lock is not this user's file".into()));
        }
        lock.lock_exclusive().map_err(|e| failed(e.to_string()))?;
        // A pipe has no file to find, so a live one is asked directly.
        #[cfg(windows)]
        if answers(path) {
            return Err(format!(
                "{} is already served by another Agent Relay app.",
                path.display()
            ));
        }
        if let Some(stale) = owned_socket(path).map_err(failed)? {
            if answers(path) {
                return Err(format!(
                    "{} is already served by another Agent Relay app.",
                    path.display()
                ));
            }
            if !remove_socket(path, stale) {
                return Err(failed("the old socket could not be removed".into()));
            }
        }
        let listener = CoreListener::bind(path).map_err(|e| failed(e.to_string()))?;
        #[cfg(unix)]
        let socket_identity = match owned_socket(path) {
            Ok(Some(identity)) => identity,
            _ => return Err(failed("the socket vanished after binding".into())),
        };
        #[cfg(unix)]
        if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            remove_socket(path, socket_identity);
            return Err(failed(error.to_string()));
        }
        #[cfg(windows)]
        let socket_identity = Identity::PIPE;
        // The pointer is a convenience for clients outside the core: a
        // session already given the socket's path keeps a working socket
        // even when ~/.agentworkforce cannot be written.
        let pointer_identity = write_pointer(pointer, path).ok();
        drop(lock);
        serving.start(path, pointer, pointer_identity);
        let (stopping, stop) = tokio::sync::watch::channel(false);
        let writes = crate::relay::daemon::SocketWrites::default();
        let task = Some(tokio::spawn(accept_loop(listener, outbound, stop, writes)));
        Ok(RelaySocket {
            path: path.to_path_buf(),
            pointer: pointer.to_path_buf(),
            socket_identity,
            serving,
            stopping,
            task,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stops accepting and drains admitted requests before removing the socket
    /// and pointer. False means an owned task failed; a grace timeout alone
    /// never cancels a request's durable bookkeeping.
    pub async fn stop(mut self) -> bool {
        self.stopping.send_replace(true);
        match self.task.take() {
            Some(task) => task.await.unwrap_or(false),
            None => false,
        }
    }
}

impl Drop for RelaySocket {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
        let pointer_identity = self.serving.pointer_identity();
        self.serving.set(None);
        remove_socket(&self.path, self.socket_identity);
        if let Some(identity) = pointer_identity {
            remove_pointer(&self.pointer, &self.path, identity);
        }
    }
}

/// How long a stopping socket waits for requests in flight.
const DRAIN: Duration = Duration::from_secs(1);

async fn accept_loop(
    mut listener: CoreListener,
    outbound: Arc<Outbound>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    writes: crate::relay::daemon::SocketWrites,
) -> bool {
    let mut connections = tokio::task::JoinSet::new();
    let mut calls_finished = true;
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(stream) => {
                    let writes = writes.clone();
                    let request = connection(outbound.clone(), stream, stop.clone());
                    connections.spawn(async move { writes.scope(request).await });
                }
                // Out of descriptors, typically: pause rather than spin.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                calls_finished &= result.is_ok();
            }
            _ = stop.changed() => break,
        }
    }
    drop(listener);
    #[cfg(test)]
    crate::relay::daemon::lifecycle_probe::outbound_draining(&outbound.core.store.path());
    {
        let mut drain = std::pin::pin!(async {
            while let Some(result) = connections.join_next().await {
                calls_finished &= result.is_ok();
            }
        });
        if tokio::time::timeout(DRAIN, &mut drain).await.is_err() {
            outbound.core.hub().activity(
                Level::Warning,
                "Waiting for admitted session requests to finish before stopping.",
            );
            drain.await;
        }
    }
    // A request deadline may have dropped its writer's await. Drain this
    // socket's admitted writes, including inherited nested helper work.
    // The daemon's separate Core-global fence still owns unrelated writers.
    #[cfg(test)]
    crate::relay::daemon::lifecycle_probe::outbound_writers_draining(&outbound.core.store.path());
    let writers_finished = writes.stopped().await;
    calls_finished && writers_finished
}

// Workspace publication/migration holds workspace before Store. Capture its
// legacy fallback before taking Store, preserving that same lock order.
fn local_roster_membership(
    core: &Core,
    caller: &str,
    base: &str,
    key: &Secret,
    gate: bool,
) -> HashMap<String, bool> {
    let workspace = if gate { None } else { core.workspace() };
    #[cfg(test)]
    local_roster_probe::before_store();
    core.store.read(|store| {
        #[cfg(test)]
        local_roster_probe::inside_store();
        store
            .registrations
            .iter()
            .filter(|r| {
                (r.missing_since.is_none() || r.name == caller)
                    && r.base_url == base
                    && if gate {
                        r.gate.is_some()
                    } else {
                        r.gate.is_none()
                            && r.workspace_key.as_ref().or_else(|| {
                                workspace
                                    .as_ref()
                                    .filter(|w| !w.is_gate_only() && w.base_url == r.base_url)
                                    .map(|w| &w.key)
                            }) == Some(key)
                    }
            })
            .flat_map(|r| r.names().into_iter().map(|name| (name, true)))
            .collect()
    })
}

#[cfg(test)]
mod local_roster_probe {
    thread_local! {
        pub(super) static BEFORE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
        pub(super) static INSIDE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }
    pub(super) fn before_store() {
        if let Some(f) = BEFORE.with(|s| s.borrow_mut().take()) {
            f();
        }
    }
    pub(super) fn inside_store() {
        if let Some(f) = INSIDE.with(|s| s.borrow_mut().take()) {
            f();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn n47_standalone_sockets_ignore_unrelated_core_writer_wait_and_failure() {
        use crate::relay::{daemon::lifecycle_probe, op_sender::fifo_test_child};
        struct Direct;
        impl DirectDelivery for Direct {
            fn delivers_directly(&self) -> bool {
                false
            }
            fn managed_value(&self) -> Option<String> {
                None
            }
            fn user_choice(&self) -> Option<String> {
                None
            }
            fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
                Ok(())
            }
        }
        let Some(home) = fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "n47_standalone_sockets_ignore_unrelated_core_writer_wait_and_failure"
            ),
            Duration::from_secs(20),
        ) else {
            return;
        };
        fifo_test_child::loading(&home);
        let (core, _push) = lifecycle_probe::core(&home, crate::relay::daemon::Plugins::default());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let unrelated = core.spawn_blocking_write(move || {
            let _ = entered_tx.send(());
            release_rx.recv_timeout(Duration::from_secs(5)).is_ok()
        });
        let entered = entered_rx.await.is_ok();
        let outbound = Arc::new(Outbound::new(core.clone(), Arc::new(Direct)));
        let mut stops = Vec::new();
        for id in ["first", "second"] {
            let socket = RelaySocket::start(
                outbound.clone(),
                &home.join(format!("{id}.sock")),
                &home.join(format!("{id}.pointer")),
                ServingPath::default(),
            )
            .unwrap();
            stops.push(tokio::spawn(socket.stop()));
        }
        let mut results = Vec::new();
        for stop in &mut stops {
            // Keep and consume the original result exactly once. Cleanup
            // after an initial timeout cannot turn its timeliness flag green.
            results.push(lifecycle_probe::joined_within(Duration::from_secs(2), stop).await);
        }
        let global_pending =
            tokio::time::timeout(Duration::from_millis(50), core.blocking_writes_stopped())
                .await
                .is_err();
        let _ = release_tx.send(());
        let unrelated_done = unrelated.await;
        for (stop, (_, result)) in stops.iter_mut().zip(results.iter()) {
            if result.is_err() {
                let _ = lifecycle_probe::joined_within(Duration::from_secs(2), stop).await;
            }
        }
        let global_healthy = core.blocking_writes_stopped().await;
        let panic_result = core
            .spawn_blocking_write(|| panic!("unrelated periodic fixture panic"))
            .await;
        if let Err(error) = panic_result {
            if error.is_panic() {
                crate::relay::server::discard_panic_payload(error.into_panic());
            }
        }
        let socket = RelaySocket::start(
            outbound,
            &home.join("after-panic.sock"),
            &home.join("after-panic.pointer"),
            ServingPath::default(),
        )
        .unwrap();
        let after_panic = socket.stop().await;
        let global_failed = !core.blocking_writes_stopped().await;
        core.stop().await;
        assert!(entered && global_pending && matches!(unrelated_done, Ok(true)) && global_healthy);
        assert!(
            results
                .iter()
                .all(|(timely, result)| *timely && matches!(result, Ok(Ok(true)))),
            "both actual empty sockets stop while unrelated Core work is still held"
        );
        assert!(
            after_panic && global_failed,
            "unrelated failure stays global and cannot poison a fresh socket"
        );
        fifo_test_child::complete(&home);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn n47_roster_legacy_snapshot_does_not_wait_for_workspace_while_holding_store() {
        use crate::relay::{
            op_sender::fifo_test_child,
            store::{GateEnrolment, Target},
            workspace::{Workspace, WorkspaceSource},
        };
        let Some(home) = fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "n47_roster_legacy_snapshot_does_not_wait_for_workspace_while_holding_store"
            ),
            Duration::from_secs(20),
        ) else {
            return;
        };
        fifo_test_child::loading(&home);
        let (core, _push) = crate::relay::daemon::lifecycle_probe::core(
            &home,
            crate::relay::daemon::Plugins::default(),
        );
        let key = Secret::new("rk_live_roster_snapshot");
        let newer = Secret::new("rk_live_roster_newer");
        let base = "https://roster.invalid";
        let workspace = Workspace {
            key: key.clone(),
            base_url: base.into(),
            workspace_id: Some("rw_roster".into()),
            source: WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        };
        *core.workspace.lock().unwrap() = Some(workspace);
        let template: Registration =
            serde_json::from_value(json!({"name":"legacy","agentID":"roster-legacy",
            "target":Target::new(SessionKind::Codex,"roster-session"),"baseURL":base,
            "registeredAt":"2026-12-04T00:00:00Z"}))
            .unwrap();
        core.store
            .update_current(|store| {
                let mut saved = template.clone();
                saved.name = "saved".into();
                saved.agent_id = "saved-actor".into();
                saved.target = Target::new(SessionKind::Codex, "roster-saved-session");
                saved.workspace_key = Some(key.clone());
                let mut different = saved.clone();
                different.name = "different-key".into();
                different.agent_id = "different-actor".into();
                different.target = Target::new(SessionKind::Codex, "roster-different-session");
                different.workspace_key = Some(newer.clone());
                let mut foreign = template.clone();
                foreign.name = "foreign-origin".into();
                foreign.agent_id = "foreign-actor".into();
                foreign.target = Target::new(SessionKind::Codex, "roster-foreign-session");
                foreign.base_url = "https://other.invalid".into();
                let mut gate = template.clone();
                gate.name = "gate".into();
                gate.agent_id = "gate-actor".into();
                gate.target = Target::new(SessionKind::Codex, "roster-gate-session");
                // Gate registrations have an agent token and no workspace key.
                gate.workspace_key = None;
                gate.gate = Some(GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2099-01-01T00:00:00Z".into(),
                });
                store.registrations = vec![template, saved, different, foreign, gate];
                store
                    .tokens
                    .insert("gate".into(), Secret::new("rg_roster_gate_fixture"));
            })
            .unwrap();
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (inside_tx, inside_rx) = std::sync::mpsc::channel();
        let worker_core = core.clone();
        let publisher = std::thread::spawn(move || {
            start_rx
                .recv_timeout(Duration::from_secs(3))
                .map_err(|_| ())?;
            let mut publication = worker_core.workspace.lock().unwrap();
            held_tx.send(()).map_err(|_| ())?;
            inside_rx
                .recv_timeout(Duration::from_secs(3))
                .map_err(|_| ())?;
            // Same actual workspace->Store ordering retained by verified key
            // migration. The roster must release Store without needing workspace.
            worker_core
                .store
                .update(|s| s.auto_activate = Some(false))
                .map_err(|_| ())?;
            publication.as_mut().unwrap().key = newer;
            Ok::<_, ()>(())
        });
        local_roster_probe::BEFORE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                start_tx.send(()).unwrap();
                held_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            }));
        });
        local_roster_probe::INSIDE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                inside_tx.send(()).unwrap();
            }));
        });
        let local = local_roster_membership(&core, "legacy", base, &key, false);
        let publisher_result = publisher.join();
        let gate_local = local_roster_membership(&core, "gate", base, &key, true);
        let after = local_roster_membership(&core, "saved", base, &key, false);
        let retained = core.store.read(|s| {
            s.registrations.len() == 5
                && s.registrations
                    .iter()
                    .map(|r| &r.target)
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == 5
                && s.registrations
                    .iter()
                    .map(|r| &r.agent_id)
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == 5
                && s.registrations
                    .iter()
                    .any(|r| r.name == "gate" && r.gate.is_some() && r.workspace_key.is_none())
                && s.tokens
                    .get("gate")
                    .is_some_and(|token| token == &Secret::new("rg_roster_gate_fixture"))
        });
        assert!(
            retained,
            "all distinct session registrations survive the actual publisher Store save"
        );
        assert!(
            matches!(publisher_result, Ok(Ok(()))),
            "actual workspace/Store owner settled within owned child"
        );
        assert_eq!(local.len(), 2);
        assert!(local.contains_key("legacy") && local.contains_key("saved"));
        assert_eq!(gate_local.len(), 1);
        assert!(gate_local.contains_key("gate"));
        assert_eq!(after.len(), 1);
        assert!(
            after.contains_key("saved"),
            "saved keys remain authoritative over changed legacy fallback"
        );
        assert_eq!(core.store.read(|s| s.auto_activate), Some(false));
        fifo_test_child::complete(&home);
    }

    #[tokio::test]
    async fn a_nonreading_peer_cannot_hold_a_completed_response_writer_forever() {
        use tokio::io::AsyncReadExt;
        let (mut writer, mut peer) = CoreStream::pair().await.unwrap();
        let large = "x".repeat(16 * 1024 * 1024);
        let payload = json!({"large_completed_listing":large});
        let mut writing = tokio::spawn(async move {
            // Post-handler boundary only. This never wraps/cancels an
            // admitted handler; existing actual signed-send drain covers it.
            write_response(&mut writer, 200, &payload).await;
        });
        let blocked = tokio::time::timeout(Duration::from_millis(50), &mut writing)
            .await
            .is_err();
        let finished = tokio::time::timeout(Duration::from_secs(3), &mut writing).await;
        let mut bytes = Vec::new();
        let eof = tokio::time::timeout(Duration::from_secs(2), peer.read_to_end(&mut bytes)).await;
        assert!(
            blocked,
            "real socket backpressure was reached before reading"
        );
        assert!(
            matches!(finished, Ok(Ok(()))),
            "actual write deadline ends the future"
        );
        assert!(matches!(eof, Ok(Ok(_))));
        assert!(
            bytes.len() < 16 * 1024 * 1024,
            "response was not secretly consumed by another reader"
        );

        let (mut writer, mut peer) = CoreStream::pair().await.unwrap();
        let writing = async {
            write_response(&mut writer, 200, &json!({"ready":true})).await;
        };
        let reading = async {
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                assert!(bytes.len() < 8192);
                bytes.push(peer.read_u8().await.unwrap());
            }
            let head = std::str::from_utf8(&bytes).unwrap();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: "))
                .unwrap()
                .parse()
                .unwrap();
            assert!(length <= 65_536);
            let mut body = vec![0; length];
            peer.read_exact(&mut body).await.unwrap();
            bytes.extend(body);
            String::from_utf8(bytes).unwrap()
        };
        let (_, response) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(writing, reading)
        })
        .await
        .expect("small response completes by its declared length, not peer EOF");
        assert!(response.starts_with("HTTP/1.1 200 ") && response.contains("\"ready\":true"));
    }

    #[test]
    fn local_tls_setup_guidance_is_distinct_and_preserves_same_key_uncertainty() {
        use crate::relay::op_sender::http::{ClientConfigurationError, SendError};
        for (problem, fresh_code, diagnostic) in [
            (
                ClientConfigurationError::InvalidOrigin,
                "sender_proof_transport",
                "HTTPS origin",
            ),
            (
                ClientConfigurationError::InvalidBearer,
                "sender_proof_transport",
                "visible-ASCII bearer",
            ),
            (
                ClientConfigurationError::UnsafeTrust,
                "sender_proof_tls",
                "SSL_CERT_FILE/SSL_CERT_DIR",
            ),
        ] {
            let fresh = op_send_error(SendError::Configuration(problem.clone()), false);
            assert_eq!((fresh.status, fresh.code.as_str()), (409, fresh_code));
            assert!(fresh.message.contains(diagnostic));
            assert!(fresh
                .message
                .contains("This protected admission did not send"));
            assert!(fresh
                .message
                .contains("Prior use of this Idempotency-Key may have delivered"));
            assert!(fresh.message.contains("same key"));
            assert!(!fresh
                .message
                .to_ascii_lowercase()
                .contains("nothing was sent"));
            let pending = op_send_error(SendError::Configuration(problem), true);
            let recovered = op_recovery_error(pending);
            assert_eq!(
                (recovered.status, recovered.code.as_str()),
                (504, "send_in_doubt")
            );
            assert!(recovered.message.contains(diagnostic));
            assert!(recovered
                .message
                .contains("Earlier delivery remains uncertain"));
            assert!(recovered.message.contains("same Idempotency-Key"));
            assert!(!recovered
                .message
                .to_ascii_lowercase()
                .contains("nothing was sent"));
        }
    }

    // curl carries the token in the query; the probe, which Windows always
    // uses and which needs an installed helper, carries `--session-token`
    // (`session_cli`'s own test).
    #[cfg(unix)]
    #[test]
    fn a_reply_hint_carries_a_session_token_only_when_one_is_given() {
        let socket = Path::new("/run/user/1000/agent-relay/relay.sock");
        let token = "cd".repeat(32);
        let hint = |token: Option<&str>| {
            reply_hint_with_token(
                socket,
                Some("alice"),
                None,
                "m1",
                SessionKind::Codex,
                false,
                token,
            )
            .unwrap()
        };
        assert!(hint(Some(&token)).contains(&format!("&session_token={token}")));
        assert!(!hint(None).contains("session_token"));
        assert!(!hint(Some("not a token")).contains("session_token"));
        assert_eq!(
            hint(None),
            reply_hint(socket, Some("alice"), None, "m1", SessionKind::Codex, false).unwrap()
        );
        let channel = channels::channel_reply_command_with_token(
            socket,
            "swarm",
            "123",
            SessionKind::Codex,
            false,
            Some(&token),
        )
        .unwrap();
        assert!(
            channel.contains(&format!("&session_token={token}")),
            "{channel}"
        );
    }

    #[test]
    fn a_core_failure_keeps_its_retry_after_and_plan_limit() {
        let mut limited = RpcError::new(ErrorKind::RateLimited, "slow down");
        limited.retry_after_secs = Some(30);
        let outbound = OutboundError::from_rpc(&limited, "integration_failed");
        assert_eq!(
            (outbound.status, outbound.code.as_str()),
            (429, "rate_limited")
        );
        assert_eq!(outbound.retry_after_secs, Some(30));
        let response = http_response(429, &json!({"ok": false}), Some(30));
        assert!(response.contains("\r\nRetry-After: 30\r\n"), "{response}");
        assert!(!http_response(502, &json!({"ok": false}), None).contains("Retry-After"));

        let full = RpcError::new(ErrorKind::PlanLimitExceeded, "full");
        let outbound = OutboundError::from_rpc(&full, "integration_failed");
        assert_eq!(
            (outbound.status, outbound.code.as_str()),
            (429, "plan_limit_exceeded")
        );
        assert_eq!(outbound.retry_after_secs, None);
    }

    /// The `(method, path)` arms of the router function `name` in `source`:
    /// each `("M", "/p")` or `("M" | "N", "/p")` pattern, until the
    /// function's catch-all arm.
    fn routed(source: &str, name: &str) -> Vec<(String, String)> {
        let start = source
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("{name} not found"));
        let body = &source[start..];
        let end = body.find("            _ =>").expect("a catch-all arm");
        let mut routes = Vec::new();
        for line in body[..end].lines() {
            let line = line.trim().trim_start_matches('|').trim();
            let Some(tuple) = line
                .strip_prefix('(')
                .and_then(|rest| rest.split_once(')'))
                .map(|(tuple, _)| tuple)
            else {
                continue;
            };
            let Some((methods, path)) = tuple.split_once(", ") else {
                continue;
            };
            if !path.starts_with("\"/") {
                continue;
            }
            // An arm can match several paths (`"/a" | "/b"`), as it can
            // several methods.
            for path in path.split('|') {
                let path = path.trim().trim_matches('"').to_string();
                for method in methods.split('|') {
                    routes.push((method.trim().trim_matches('"').to_string(), path.clone()));
                }
            }
        }
        routes
    }

    // The enumeration the sandbox rules are checked against is the router
    // itself: a route added to it without being listed fails here.
    #[test]
    fn session_routes_list_every_route_the_router_serves() {
        let mut served = routed(include_str!("outbound.rs"), "route");
        served.extend(routed(
            include_str!("outbound/mobile_handoff.rs"),
            "mobile_handoff_route",
        ));
        let mut served: Vec<(String, String)> = served;
        served.sort();
        served.dedup();
        let mut listed: Vec<(String, String)> = SESSION_ROUTES
            .iter()
            .map(|(m, p)| (m.to_string(), p.to_string()))
            .collect();
        listed.sort();
        assert_eq!(served, listed);
        assert!(listed.len() >= 30, "{listed:?}");
    }

    #[tokio::test]
    async fn only_a_refused_connection_is_safe_for_an_unkeyed_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let error = client::send_dm(
            &format!("http://{address}"),
            &Secret::new("at_test"),
            &Endpoint::parse("alice").unwrap(),
            "hello",
            None,
        )
        .await
        .unwrap_err();

        assert!(retry_unkeyed_after(&error), "{error:?}");
        assert!(!retry_unkeyed_after(&relaycast::RelayError::api(
            "unavailable",
            "try again",
            503,
        )));
    }

    #[test]
    fn linux_uses_the_runtime_directory_else_app_data() {
        let app = Path::new("/home/a/.local/share/com.agentrelay.desktop");
        let runtime = |key: &str| (key == "XDG_RUNTIME_DIR").then(|| "/run/user/1000".to_string());
        assert_eq!(
            socket_for(true, &runtime, app, 1000),
            PathBuf::from("/run/user/1000/agent-relay/relay.sock")
        );
        assert_eq!(
            socket_for(true, &|_| None, app, 1000),
            app.join("run/relay.sock")
        );
        // A runtime directory too long for a Unix socket is not used. Windows
        // names a pipe, so every path fits there.
        #[cfg(not(windows))]
        {
            let long =
                |key: &str| (key == "XDG_RUNTIME_DIR").then(|| format!("/{}", "r".repeat(120)));
            assert_eq!(
                socket_for(true, &long, app, 1000),
                app.join("run/relay.sock")
            );
        }
    }

    // OutboundTests.testLongSupportPathFallsBackToTemporaryDirectory.
    // Unix socket path lengths; on Windows every path names a pipe.
    #[cfg(unix)]
    #[test]
    fn a_long_mac_path_falls_back_to_a_short_temporary_directory() {
        let short = Path::new("/Users/a/Library/Application Support/com.agentrelay.desktop");
        assert_eq!(
            socket_for(false, &|_| None, short, 501),
            short.join("run/relay.sock")
        );
        let long = PathBuf::from(format!("/Users/{}/com.agentrelay.desktop", "a".repeat(90)));
        let temp = |key: &str| (key == "TMPDIR").then(|| "/var/folders/x/T".to_string());
        assert_eq!(
            socket_for(false, &temp, &long, 501),
            PathBuf::from("/var/folders/x/T/agent-relay-501/relay.sock")
        );
        let long_temp = |key: &str| (key == "TMPDIR").then(|| format!("/{}", "t".repeat(120)));
        assert_eq!(
            socket_for(false, &long_temp, &long, 501),
            PathBuf::from("/tmp/agent-relay-501/relay.sock")
        );
    }

    // OutboundTests.testDevelopmentBuildHasItsOwnSocketInEveryLocation.
    #[cfg(unix)]
    #[test]
    fn the_development_build_has_its_own_socket_everywhere() {
        let dev = PathBuf::from(format!(
            "/Users/{}/com.agentrelay.desktop.dev",
            "a".repeat(90)
        ));
        let temp = |key: &str| (key == "TMPDIR").then(|| "/var/folders/x/T".to_string());
        assert_eq!(
            socket_for(false, &temp, &dev, 501),
            PathBuf::from("/var/folders/x/T/agent-relay-dev-501/relay.sock")
        );
        let runtime = |key: &str| (key == "XDG_RUNTIME_DIR").then(|| "/run/user/1000".to_string());
        assert_eq!(
            socket_for(
                true,
                &runtime,
                Path::new("/d/com.agentrelay.desktop.dev"),
                1000
            ),
            PathBuf::from("/run/user/1000/agent-relay-dev/relay.sock")
        );
    }

    // The coexisting-build incident: a profile build (`build-app.sh
    // --coexist`, data directory `com.agentrelay.desktop.devaws`) wrote
    // Agent Relay's `relay-socket`. Each build names its own pointer, socket
    // directory and probe from its data directory.
    #[test]
    fn each_build_names_its_own_pointer_and_socket_directory() {
        let home = Path::new("/home/a");
        let support = Path::new("/Users/a/Library/Application Support");
        let cases = [
            (
                "com.agentrelay.desktop",
                Build::Production,
                "relay-socket",
                "agent-relay",
            ),
            (
                "com.agentrelay.desktop.dev",
                Build::Development,
                "relay-socket.dev",
                "agent-relay-dev",
            ),
            (
                "com.agentrelay.desktop.devaws",
                Build::Profile("devaws".into()),
                "relay-socket.devaws",
                "agent-relay-devaws",
            ),
            (
                "com.agentrelay.desktop.acme-2",
                Build::Profile("acme-2".into()),
                "relay-socket.acme-2",
                "agent-relay-acme-2",
            ),
        ];
        let runtime = |key: &str| (key == "XDG_RUNTIME_DIR").then(|| "/run/user/1000".to_string());
        for (name, build, pointer, directory) in cases {
            let app = support.join(name);
            assert_eq!(Build::of(&app), build, "{name}");
            assert_eq!(
                pointer_path(home, &app),
                PathBuf::from(format!("/home/a/.agentworkforce/desktop/{pointer}"))
            );
            assert_eq!(Build::of_pointer(pointer), Some(build.clone()));
            assert_eq!(
                socket_for(true, &runtime, &app, 1000),
                PathBuf::from(format!("/run/user/1000/{directory}/relay.sock"))
            );
        }
        // A name the id grammar cannot carry (upper case, `_`, dots) is
        // hashed; the hash is stable, distinct and accepted by `--profile`.
        for name in [
            "com.agentrelay.desktop.DevAWS",
            "com.example.relay",
            "app-data_2",
        ] {
            let Build::Profile(id) = Build::of(&support.join(name)) else {
                panic!("{name} is a profile build");
            };
            assert!(id.starts_with('_') && id.len() == 13, "{id}");
            assert_eq!(Build::profile_id(name), id);
            assert_eq!(
                Build::named(false, Some(&id)),
                Ok(Build::Profile(id.clone()))
            );
        }
        assert_ne!(
            Build::profile_id("com.agentrelay.desktop.DevAWS"),
            Build::profile_id("com.agentrelay.desktop.DEVAWS")
        );
        // Only a name with the `com.agentrelay.desktop.` prefix keeps its
        // readable id: a bare `foo` (a valid id on its own) is hashed, so it
        // never shares `com.agentrelay.desktop.foo`'s pointer or socket.
        let prefixed = Build::of(&support.join("com.agentrelay.desktop.foo"));
        let bare = Build::of(&support.join("foo"));
        assert_eq!(prefixed, Build::Profile("foo".into()));
        let Build::Profile(bare_id) = &bare else {
            panic!("foo is a profile build");
        };
        assert!(bare_id.starts_with('_') && bare_id.len() == 13, "{bare_id}");
        assert_ne!(prefixed, bare);
        assert_ne!(prefixed.pointer_name(), bare.pointer_name());
        assert_ne!(
            socket_for(
                true,
                &runtime,
                &support.join("com.agentrelay.desktop.foo"),
                1000
            ),
            socket_for(true, &runtime, &support.join("foo"), 1000)
        );
        // A hyphen-leading id is a valid profile id too.
        assert_eq!(
            Build::of(&support.join("com.agentrelay.desktop.-acme")),
            Build::Profile("-acme".into())
        );
        // Only Agent Relay's own data directory is Agent Relay.
        assert_eq!(
            Build::of(Path::new("/x/com.agentrelay.desktop.")),
            Build::Profile(Build::profile_id("com.agentrelay.desktop."))
        );
        assert_eq!(Build::of_pointer(".relay-socket.abc123"), None);
        assert_eq!(Build::of_pointer("relay-socket.Bad"), None);
        assert_eq!(
            Build::named(true, Some("devaws")),
            Err("Pass --dev or --profile, not both.")
        );
        assert!(Build::named(false, Some("../x")).is_err());
        assert!(Build::named(false, Some("dev")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_pointer_works_through_private_runtime_symlinks() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        // tempdir() takes the process umask (0755 under 022); the private
        // runtime target this test models is 0700.
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        symlink(state.path(), home.path().join(".agentworkforce")).unwrap();
        symlink(runtime.path(), state.path().join("desktop")).unwrap();
        let pointer = pointer_directory(home.path()).join("relay-socket");
        let socket = runtime.path().join("relay.sock");
        let mode = fs::metadata(runtime.path()).unwrap().mode();

        let identity = write_pointer(&pointer, &socket).unwrap();
        assert_eq!(
            crate::relay::cli::pointed_socket(home.path(), &Build::Production).unwrap(),
            socket,
            "unqualified session hooks must find the serving socket"
        );
        assert_eq!(fs::metadata(&pointer).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(runtime.path()).unwrap().mode(), mode);
        assert!(fs::symlink_metadata(pointer.parent().unwrap())
            .unwrap()
            .file_type()
            .is_symlink());

        let serving = ServingPath::default();
        serving.start(&socket, &pointer, Some(identity));
        fs::remove_file(&pointer).unwrap();
        assert_eq!(serving.reclaim_pointer(), Reclaimed::Rewritten);
        assert_eq!(serving.reclaim_pointer(), Reclaimed::Current);
        remove_pointer(&pointer, &socket, serving.pointer_identity().unwrap());
        assert!(!pointer.exists());
        assert!(runtime.path().is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn socket_pointer_refuses_accessible_symlink_targets_without_chmod() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        for mode in [0o755, 0o770, 0o777] {
            let target = tempfile::tempdir().unwrap();
            fs::set_permissions(target.path(), fs::Permissions::from_mode(mode)).unwrap();
            let link = home.path().join(format!("runtime-{mode:o}"));
            symlink(target.path(), &link).unwrap();
            let pointer = link.join("relay-socket");
            assert!(write_pointer(&pointer, Path::new("/private/relay.sock")).is_err());
            assert!(!pointer.exists());
            assert_eq!(fs::metadata(target.path()).unwrap().mode() & 0o777, mode);
        }
        let file = home.path().join("ordinary-file");
        fs::write(&file, b"keep").unwrap();
        let file_link = home.path().join("file-link");
        symlink(&file, &file_link).unwrap();
        assert!(private_directory(&file_link).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"keep");
        let broken = home.path().join("broken-link");
        symlink(home.path().join("absent"), &broken).unwrap();
        assert!(private_directory(&broken).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_build_reclaims_only_its_own_pointer() {
        let home = tempfile::tempdir().unwrap();
        let directory = pointer_directory(home.path());
        let ours = directory.join("relay-socket.devaws");
        let production = directory.join("relay-socket");
        let socket = home.path().join("devaws/run/relay.sock");
        let serving = ServingPath::default();
        assert_eq!(serving.reclaim_pointer(), Reclaimed::NotServing);

        let identity = write_pointer(&ours, &socket).unwrap();
        serving.start(&socket, &ours, Some(identity));
        // Agent Relay's pointer, naming its own socket, is never read or
        // written by the profile build.
        fs::write(&production, "/run/user/1000/agent-relay/relay.sock\n").unwrap();
        assert_eq!(serving.reclaim_pointer(), Reclaimed::Current);

        // Hijacked: another process wrote a different socket into it.
        fs::write(&ours, "/tmp/elsewhere/relay.sock\n").unwrap();
        assert_eq!(serving.reclaim_pointer(), Reclaimed::Rewritten);
        assert_eq!(
            fs::read_to_string(&ours).unwrap().trim(),
            socket.display().to_string()
        );
        // Removed: written back.
        fs::remove_file(&ours).unwrap();
        assert_eq!(serving.reclaim_pointer(), Reclaimed::Rewritten);
        assert_eq!(serving.reclaim_pointer(), Reclaimed::Current);
        assert_eq!(
            fs::read_to_string(&production).unwrap(),
            "/run/user/1000/agent-relay/relay.sock\n"
        );
        // The rewritten copy is the one this core removes when it stops.
        let rewritten = serving.pointer_identity().unwrap();
        assert_eq!(
            rewritten,
            Identity::of(&fs::symlink_metadata(&ours).unwrap())
        );
        remove_pointer(&ours, &socket, rewritten);
        assert!(!ours.exists());
        assert!(production.exists());

        serving.set(None);
        assert_eq!(serving.reclaim_pointer(), Reclaimed::NotServing);
    }

    // OutboundTests.testHintPercentEncodesRecipientAndShellQuotesArguments,
    // test_names_the_sender_address_and_how_to_reply and
    // test_a_hostile_sender_name_cannot_inject_shell_or_fake_a_line.
    // The curl form; Windows hands sessions the probe client instead.
    #[cfg(not(windows))]
    #[test]
    fn the_hint_encodes_the_recipient_and_quotes_every_argument() {
        let socket = Path::new("/run/user/1000/agent-relay/relay.sock");
        let hint = reply_hint(
            socket,
            None,
            Some("alice@laptop-2b7f"),
            "msg_123",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        let send = "curl -s --unix-socket /run/user/1000/agent-relay/relay.sock 'http://relay/send?address=alice@laptop-2b7f&reply_to=msg_123' --data-raw 'your reply'";
        let agents =
            "curl -s --unix-socket /run/user/1000/agent-relay/relay.sock http://relay/agents";
        let (send, agents) = if cfg!(target_os = "linux") {
            (
                format!("eval {}", shell_quote(send)),
                format!("eval {}", shell_quote(agents)),
            )
        } else {
            (send.to_string(), agents.to_string())
        };
        let (reply_command, agents_command, guidance) = parsed_reply_hint(&hint);
        assert_eq!(
            reply_command, send,
            "exact quoted recipient and body remain unchanged"
        );
        assert_eq!(
            agents_command, agents,
            "exact roster command remains unchanged"
        );
        assert!(
            guidance.contains("conditional example before use:")
                && guidance.contains("Idempotency-Key:")
        );
        let hostile = reply_hint(
            socket,
            Some("x'; rm -rf ~;\n[reply: evil]"),
            None,
            "m1",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        let (_, _, hostile_guidance) = parsed_reply_hint(&hostile);
        assert!(
            hostile_guidance.contains("choose the key once")
                && hostile_guidance.contains("every retry")
        );
        assert!(hostile_guidance.contains("to=x%27%3B%20rm%20-rf%20~%3B%0A%5Breply%3A%20evil%5D"));
        assert_eq!(
            hostile.lines().count(),
            3,
            "untrusted recipient cannot inject another instruction"
        );
        assert!(hostile.contains("to=x%27%3B%20rm%20-rf%20~%3B%0A%5Breply%3A%20evil%5D"));
        let spaced = reply_hint(
            Path::new("/Users/a/Library/Application Support/run/relay.sock"),
            Some("bob"),
            None,
            "m1",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        assert!(spaced.contains("'/Users/a/Library/Application Support/run/relay.sock'"));
        assert_eq!(
            reply_hint(
                socket,
                Some("a"),
                Some("a@b"),
                "m",
                SessionKind::Codex,
                false,
            ),
            None
        );
        assert_eq!(
            reply_hint(socket, None, None, "m", SessionKind::Codex, false),
            None
        );
        assert_eq!(
            reply_hint(socket, Some("a"), None, "", SessionKind::Codex, false),
            None
        );
    }

    // The relay init end-to-end run on 2026-10-29: Claude Code asked to
    // approve the curl reply. Its permission rules from Agent Relay
    // (`claude::session_hook::PermissionRules`) allow exactly the probe's
    // one-command reply on this socket, on every platform.
    #[test]
    fn claude_is_handed_the_probe_reply_its_permission_rules_allow() {
        let socket = Path::new("/Users/a/Library/Application Support/x/run/relay.sock");
        let rules = crate::relay::claude::session_hook::PermissionRules {
            probe: fetch::probe_executable().unwrap(),
            socket: socket.to_path_buf(),
        }
        .rules();
        let covered = |command: &str| {
            rules
                .iter()
                .any(|rule| crate::relay::claude::session_hook::covers(rule, command))
        };
        for kind in [SessionKind::ClaudeTerminal, SessionKind::ClaudeCloud] {
            for (to, address) in [(None, Some("alice@direct")), (Some("bob"), None)] {
                let hint = reply_hint(socket, to, address, "m1", kind, false).unwrap();
                assert!(!hint.contains("curl"), "{hint}");
                let (reply_command, agents_command, guidance) = parsed_reply_hint(&hint);
                assert!(guidance.contains("add --idempotency-key <stable-key> to send"));
                for command in [reply_command, agents_command] {
                    assert!(!command.contains(" | "), "{command}");
                    assert!(covered(command), "{command} is not covered by {rules:?}");
                }
                assert!(hint
                    .lines()
                    .next()
                    .unwrap()
                    .ends_with(" --body 'your reply']"));
            }
            let fetch = fetch_hint(socket, "file_1", kind, false).unwrap();
            assert!(covered(&fetch), "{fetch}");
            let thread =
                channels::channel_reply_command(socket, "swarm", "123", kind, false).unwrap();
            assert!(covered(&thread), "{thread}");
            // Joining or leaving a channel is one of the self-limiting
            // commands too (`subscribe-channel`).
            for join in [true, false] {
                let command =
                    channels::channel_subscription_command(socket, "swarm", join, kind, false)
                        .unwrap();
                assert!(command.contains(" subscribe-channel "), "{command}");
                assert!(covered(&command), "{command}");
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_codex_regular_hint_uses_the_probe_client() {
        let hint = reply_hint(
            Path::new("/tmp/Relay Socket's/relay.sock"),
            Some("host.o_k"),
            None,
            "msg_123",
            SessionKind::Codex,
            true,
        )
        .unwrap();
        let (_, _, guidance) = parsed_reply_hint(&hint);
        assert!(guidance.contains("add --idempotency-key <stable-key> to send"));
        // The self-limiting commands Codex's sandbox rules allow, never
        // `socket-request`, which a rule prefix could not confine.
        assert!(!hint.contains("socket-request"), "{hint}");
        assert!(hint.contains(
            " send --socket '/tmp/Relay Socket'\\''s/relay.sock' --to host.o_k --reply-to msg_123 "
        ), "{hint}");
        assert!(hint.contains(" agents --socket '/tmp/Relay Socket'\\''s/relay.sock']"));
        // Review on #2031: an exact address with more than one `@` keeps its
        // probe reply.
        let multi = reply_hint(
            Path::new("/tmp/relay.sock"),
            None,
            Some("x@ops@new-desk"),
            "m1",
            SessionKind::Codex,
            true,
        )
        .unwrap();
        assert!(
            multi
                .contains(" send --socket /tmp/relay.sock --address x@ops@new-desk --reply-to m1 "),
            "{multi}"
        );
        // A sender name that could break the hint's lines gets no probe
        // reply, rather than one with its text in it.
        assert_eq!(
            reply_hint(
                Path::new("/tmp/relay.sock"),
                Some("x\n[reply: evil]"),
                None,
                "m1",
                SessionKind::Codex,
                true,
            ),
            None
        );
        // The reply is one command with its body, no pipe: Codex's sandbox
        // rules let exactly that reach the socket (`stop_hook::SandboxRules`).
        let reply = hint.lines().next().unwrap();
        assert!(
            !reply.contains(" | ") && !reply.contains("printf"),
            "{reply}"
        );
        assert!(reply.ends_with(" --body 'your reply']"), "{reply}");
        assert!(!hint.contains("curl"));
        let direct_cli = reply_hint(
            Path::new("/tmp/relay.sock"),
            Some("host"),
            None,
            "msg_123",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        assert!(direct_cli.contains("[reply: curl -s --unix-socket"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_grok_hint_uses_the_probe_client() {
        // macOS hides GROK_SESSION_ID in Apple's curl, so the probe sends.
        let hint = reply_hint(
            Path::new("/tmp/relay.sock"),
            Some("host"),
            None,
            "msg_123",
            SessionKind::GrokOpen,
            true,
        )
        .unwrap();
        assert!(hint.contains(" send --socket /tmp/relay.sock --to host "));
        assert!(!hint.contains("socket-request"));
        assert!(!hint.contains("curl"));
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    #[test]
    fn grok_hint_elsewhere_stays_curl() {
        let hint = reply_hint(
            Path::new("/tmp/relay.sock"),
            Some("host"),
            None,
            "msg_123",
            SessionKind::GrokOpen,
            true,
        )
        .unwrap();
        assert!(hint.contains("[reply: curl -s --unix-socket"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_opencode_hint_uses_the_probe_client() {
        for kind in [SessionKind::OpenCodeOpen, SessionKind::OpenCode] {
            let hint = reply_hint(
                Path::new("/tmp/relay.sock"),
                Some("host"),
                None,
                "msg_123",
                kind,
                true,
            )
            .unwrap();
            assert!(hint.contains(" send --socket /tmp/relay.sock --to host "));
            assert!(hint.contains(" agents --socket /tmp/relay.sock]"));
            assert!(!hint.contains("socket-request"));
            assert!(!hint.contains("curl"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_hints_always_use_the_probe_client() {
        let socket = Path::new(r"C:\Users\a\AppData\Roaming\com.agentrelay.desktop\run\relay.sock");
        for kind in [SessionKind::ClaudeTerminal, SessionKind::Codex] {
            let hint = reply_hint(socket, Some("host"), None, "msg_123", kind, false).unwrap();
            assert!(hint.contains(" send --socket "), "{hint}");
            assert!(!hint.contains("curl"), "{hint}");
            let fetch = fetch_hint(socket, "file_1", kind, false).unwrap();
            assert!(fetch.contains(" fetch-attachment --socket "), "{fetch}");
        }
    }

    #[test]
    fn keyed_preparation_refusals_describe_only_this_admission_and_preserve_key_uncertainty() {
        use crate::relay::op_sender::http::SendError;
        for error in [
            SendError::Unconfigured,
            SendError::LifecyclePending,
            SendError::Busy,
            SendError::Storage,
            SendError::ClaimNotSaved,
            SendError::AnswerReserved,
        ] {
            let answer = op_send_error(error, false);
            assert!(answer.message.contains("Prior use of"));
            assert!(!answer.message.to_lowercase().contains("nothing was sent"));
            assert!(
                answer.message.contains("same key")
                    || answer.message.contains("same Idempotency-Key")
            );
        }
        let unconfigured = op_send_error(SendError::Unconfigured, false);
        assert_eq!(
            (unconfigured.status, unconfigured.code.as_str()),
            (409, "sender_proof_unconfigured")
        );
        let journaled = op_send_error(SendError::Unconfigured, true);
        assert_eq!(
            (journaled.status, journaled.code.as_str()),
            (504, "send_in_doubt")
        );
    }

    #[test]
    fn admission_diagnostics_require_a_real_key_before_offering_prior_key_recovery() {
        use crate::relay::op_sender::http::SendError;
        let cases: [(fn() -> SendError, u16, &str); 2] = [
            (|| SendError::Busy, 409, "sender_proof_busy"),
            (|| SendError::Storage, 503, "save_failed"),
        ];
        for (make_error, status, code) in cases {
            let unkeyed = op_admission_error(make_error(), None, false);
            assert_eq!((unkeyed.status, unkeyed.code.as_str()), (status, code));
            assert!(unkeyed
                .message
                .contains("This unkeyed admission did not send"));
            assert!(!unkeyed.message.contains("Idempotency-Key"));
            assert!(!unkeyed.message.contains("same key"));
            let known_fresh = op_admission_error(make_error(), Some("caller-key"), false);
            let expected = op_send_error(make_error(), false);
            assert_eq!(
                (known_fresh.status, known_fresh.code, known_fresh.message),
                (expected.status, expected.code, expected.message)
            );
            let unknown_prior = op_admission_error(make_error(), Some("caller-key"), true);
            assert_eq!(
                (unknown_prior.status, unknown_prior.code.as_str()),
                (504, "send_in_doubt")
            );
            assert!(unknown_prior.message.contains("same Idempotency-Key"));
        }
    }

    #[test]
    fn private_reply_hints_explain_stable_keys_without_minting_one_in_the_command() {
        let hint = reply_hint(
            Path::new("/run/user/1000/relay.sock"),
            Some("alice"),
            None,
            "123",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        assert!(hint.contains("protected sending:"));
        assert!(hint.contains("choose the key once") && hint.contains("every retry"));
        let command = hint.lines().next().unwrap();
        assert!(
            !command.contains("Idempotency-Key") && !command.contains("idempotency-key"),
            "ordinary generated command remains keyless; only caller chooses protected key"
        );
    }

    #[cfg(unix)]
    #[test]
    fn n41_key_substitution_changes_only_the_advised_header() {
        let socket = Path::new("/run/relay-<stable-key>/relay.sock");
        let hint = reply_hint(
            socket,
            Some("alice"),
            None,
            "123",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        let (_, _, advice) = parsed_reply_hint(&hint);
        assert!(advice
            .contains("Replace only the <stable-key> placeholder in the Idempotency-Key header"));
        let command = advice
            .split_once("conditional example before use: ")
            .unwrap()
            .1;
        let chosen = command.replacen(
            "Idempotency-Key: <stable-key>",
            "Idempotency-Key: chosen-key",
            1,
        );
        assert!(chosen.contains("/run/relay-<stable-key>/relay.sock"));
        assert!(chosen.contains("Idempotency-Key: chosen-key"));
        assert!(!chosen.contains("/run/relay-chosen-key/relay.sock"));
    }

    // Parse only the two executable hint lines as commands. The third line
    // is conditional advice, not an executable command or a permission rule.
    fn parsed_reply_hint(hint: &str) -> (&str, &str, &str) {
        let mut lines = hint.lines();
        let reply = lines
            .next()
            .unwrap()
            .strip_prefix("[reply: ")
            .and_then(|line| line.strip_suffix(']'))
            .unwrap();
        let agents = lines
            .next()
            .unwrap()
            .strip_prefix("[agents: ")
            .and_then(|line| line.strip_suffix(']'))
            .unwrap();
        let guidance = lines
            .next()
            .unwrap()
            .strip_prefix("[protected sending: ")
            .and_then(|line| line.strip_suffix(']'))
            .unwrap();
        assert!(
            lines.next().is_none(),
            "only two commands and one fixed advice line are allowed"
        );
        assert!(guidance.contains("choose the key once") && guidance.contains("every retry"));
        for command in [reply, agents] {
            assert!(
                !command.contains("Idempotency-Key:") && !command.contains("--idempotency-key"),
                "generated ordinary command must not mint or inject a protected key"
            );
        }
        (reply, agents, guidance)
    }
}

#[cfg(test)]
#[path = "outbound/ordinary_claim_probe.rs"]
pub(crate) mod ordinary_claim_probe;

#[cfg(test)]
mod uncertainty_scope_tests {
    use super::*;
    #[test]
    fn answer_taken_only_describes_the_current_protected_attempt() {
        for dispatched in [false, true] {
            let answer = op_send_error(
                crate::relay::op_sender::http::SendError::AnswerTaken,
                dispatched,
            );
            assert_eq!(
                (answer.status, answer.code.as_str()),
                (409, "reply_already_answered")
            );
            assert!(answer
                .message
                .contains("this protected attempt did not send"));
            assert!(answer
                .message
                .contains("Prior use of this Idempotency-Key may have delivered"));
            assert!(answer
                .message
                .contains("same key and exact recipient, parent and text"));
            assert!(!answer.message.contains("this message was not sent"));
            assert!(!answer.message.contains("new key"));
        }
    }
}

#[cfg(test)]
mod ordinary_uncertainty_tests {
    use super::*;
    #[test]
    fn ordinary_result_evidence_distinguishes_postdispatch_ambiguity_from_local_prewrite_refusal() {
        for (status, code, raw, sdk_keyed) in [
            (200, "invalid_response_body", true, true),
            (200, "response_too_large", true, true),
            (503, "internal_error", true, true),
            (401, "unauthorized", false, true),
            (403, "scope_denied", false, true),
            (503, "workspace_admission_unavailable", false, true),
            (429, "workspace_busy", false, true),
        ] {
            let mut error = relaycast::RelayError::api(code, "private response detail", status);
            if let relaycast::RelayError::Api {
                details, attempts, ..
            } = &mut error
            {
                *details = Some(json!({"ok":false,"error":{"code":code}}));
                *attempts = 2; // raw outer history is tracked separately; SDK history can be hidden
            }
            assert_eq!(
                ordinary_send_uncertain(&error, true, false),
                raw,
                "{status}/{code}/raw"
            );
            assert_eq!(
                ordinary_send_uncertain(&error, true, true),
                sdk_keyed,
                "{status}/{code}/sdk-keyed"
            );
            assert_eq!(
                ordinary_send_uncertain(&error, false, true),
                raw,
                "{status}/{code}/sdk-unkeyed"
            );
        }
        assert!(
            !ordinary_send_uncertain(&crate::relay::node_credential::unavailable(), true, true),
            "local node credential guard is before HTTP"
        );
        assert!(!ordinary_send_uncertain(
            &relaycast::RelayError::InvalidResponse(
                "Platform certificate file overrides are not supported".into()
            ),
            true,
            true
        ));
        for reason in [
            "Send response requires a data field",
            "Response missing data field",
        ] {
            assert!(ordinary_send_uncertain(
                &relaycast::RelayError::InvalidResponse(reason.into()),
                false,
                false
            ));
        }
        let json_error = serde_json::from_str::<Value>("not-json").unwrap_err();
        assert!(ordinary_send_uncertain(
            &relaycast::RelayError::Json(json_error),
            false,
            false
        ));
        let url_error = url::Url::parse("http://[").unwrap_err();
        assert!(!ordinary_send_uncertain(
            &relaycast::RelayError::Url(url_error),
            true,
            true
        ));
        let builder_error = reqwest::Client::new().get("http://[").build().unwrap_err();
        assert!(builder_error.is_builder());
        assert!(!ordinary_send_uncertain(
            &relaycast::RelayError::Http(builder_error),
            true,
            true
        ));
        for keyed in [false, true] {
            let error = ordinary_uncertain_error(keyed);
            assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
            assert!(!error.message.contains("private response detail"));
            if keyed {
                assert!(
                    error.message.contains("same Idempotency-Key")
                        && error.message.contains("recipient, parent and text")
                );
            } else {
                assert!(
                    error.message.contains("No idempotency key was supplied")
                        && error.message.contains("inspect the conversation")
                );
                assert!(!error.message.contains("Preserve the same"));
            }
        }
    }
}

#[cfg(test)]
mod current_attempt_guidance_tests {
    use super::*;
    #[test]
    fn admission_join_and_rate_limit_guidance_preserve_key_history_without_claiming_current_acceptance(
    ) {
        let keyed = protected_admission_stopped(true);
        assert_eq!((keyed.status, keyed.code.as_str()), (504, "send_in_doubt"));
        assert!(
            keyed.message.contains("Earlier use")
                && keyed
                    .message
                    .contains("same key, recipient, parent and text")
        );
        let unkeyed = protected_admission_stopped(false);
        assert_eq!(
            (unkeyed.status, unkeyed.code.as_str()),
            (500, "send_failed")
        );
        assert!(
            !unkeyed.message.contains("key") && !unkeyed.message.contains("may have delivered")
        );
        let limited = op_send_error(
            crate::relay::op_sender::http::SendError::Refused(
                crate::relay::op_sender::Refusal::RateLimited,
            ),
            true,
        );
        assert_eq!(
            (limited.status, limited.code.as_str()),
            (504, "send_in_doubt")
        );
        assert!(limited
            .message
            .contains("This protected attempt was rate-limited and was not accepted"));
        assert!(
            limited.message.contains("Earlier use")
                && limited
                    .message
                    .contains("same key, recipient, parent and text")
        );
        assert!(!limited
            .message
            .contains("protected send may have been accepted"));
        let unknown = op_send_error(crate::relay::op_sender::http::SendError::InDoubt, true);
        assert!(
            unknown.message.contains("may have been accepted"),
            "genuine unknown dispatch keeps original uncertainty"
        );
    }
}

#[cfg(all(test, unix))]
mod generated_history_store_deadline_tests {
    use super::*;
    use fs2::FileExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    struct LockOwner {
        release: Option<std::sync::mpsc::Sender<()>>,
        worker: Option<std::thread::JoinHandle<bool>>,
    }
    impl LockOwner {
        fn settle(&mut self) -> bool {
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            self.worker
                .take()
                .map_or(true, |worker| worker.join().unwrap_or(false))
        }
    }
    impl Drop for LockOwner {
        fn drop(&mut self) {
            let _ = self.settle();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn generated_history_wait_returns_the_key_without_starting_http() {
        use crate::relay::op_sender::{
            fifo_test_child,
            http::tests::{fake_engine, ok},
        };
        let Some(home) = fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "generated_history_wait_returns_the_key_without_starting_http"
            ),
            Duration::from_secs(20),
        ) else {
            return;
        };
        fifo_test_child::loading(&home);
        for blocked in [false, true] {
            let phase_home = home.join(if blocked { "blocked" } else { "healthy" });
            std::fs::create_dir_all(&phase_home).unwrap();
            let (core, _push) = crate::relay::daemon::lifecycle_probe::core(
                &phase_home,
                crate::relay::daemon::Plugins::default(),
            );
            core.store
                .update_current(|s| s.auto_activate = Some(false))
                .unwrap();
            let (base, seen) = fake_engine(Box::new(|r| {
                if r.path == "/v1/dm" {
                    ok(json!({"id":"500000000000009712"}))
                } else {
                    None
                }
            }));
            let held = Arc::new(AtomicBool::new(false));
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let lock_path = {
                let mut path = core.store.path().into_os_string();
                path.push(".lock");
                std::path::PathBuf::from(path)
            };
            let active = held.clone();
            let mut controller = if blocked {
                Some(LockOwner {
                    release: Some(release_tx),
                    worker: Some(std::thread::spawn(move || {
                        let result = (|| -> std::io::Result<()> {
                            let file = std::fs::OpenOptions::new()
                                .read(true)
                                .write(true)
                                .create(true)
                                .open(lock_path)?;
                            file.lock_exclusive()?;
                            active.store(true, Ordering::SeqCst);
                            let _ = entered_tx.send(());
                            // Independent wall-clock cleanup: starvation must fail
                            // the deadline witness finitely rather than hang.
                            let _ = release_rx.recv_timeout(Duration::from_secs(3));
                            let released = FileExt::unlock(&file);
                            active.store(false, Ordering::SeqCst);
                            released
                        })();
                        result.is_ok()
                    })),
                })
            } else {
                None
            };
            let entered = !blocked || entered_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            let key = "probe-send-v1-owned-store-deadline";
            let operation = json!({"to":"peer","text":"owned prewrite deadline"});
            let trace = send_trace::Trace::start(None);
            let budget = if blocked {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(5)
            };
            let result = trace
                .run(budget, async {
                    let _attempt = begin_generated_ordinary_fallback_history(
                        &core,
                        "fixture-actor",
                        &base,
                        key,
                        &operation,
                    )
                    .await?;
                    // Actual HTTP is reachable only after the SAME helper used
                    // by the generated fallback returns to this live future.
                    let sent = client::send_ordinary_once(
                        &base,
                        &Secret::new("fixture-agent-token"),
                        &Endpoint::Name("peer".into()),
                        None,
                        "owned prewrite deadline",
                        &[],
                        None,
                        Some(key.into()),
                        false,
                    )
                    .await
                    .map_err(|error| OutboundError::relaycast(&error))?;
                    Ok(json!({"message_id":sent.message_id}))
                })
                .await;
            let held_when_answered = held.load(Ordering::SeqCst);
            let writer_waiting = if blocked {
                tokio::time::timeout(Duration::from_millis(20), core.blocking_writes_stopped())
                    .await
                    .is_err()
            } else {
                false
            };
            let stopped_controller = controller.as_mut().map_or(true, LockOwner::settle);
            let writer = crate::relay::daemon::lifecycle_probe::within(
                Duration::from_secs(3),
                core.blocking_writes_stopped(),
            )
            .await;
            let reopened =
                crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix);
            let history = reopened.read(|s| s.ordinary_fallback_history.clone());
            let posts: Vec<_> = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.path == "/v1/dm")
                .cloned()
                .collect();
            core.stop().await;
            drop(seen); // joins the actual owned fake listener/worker
            assert!(
                entered && stopped_controller && matches!(writer, Ok(true)),
                "all owned work settled"
            );
            assert_eq!(
                history.as_ref().unwrap().prior("fixture-actor", key),
                Ok(crate::relay::store::ordinary_fallbacks::Prior::PossiblySent)
            );
            if blocked {
                let error = result.unwrap_err();
                assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
                assert!(
                    error.message.contains(&format!("Idempotency-Key: {key}"))
                        && error.message.contains("same ordinary route/mode")
                );
                assert!(
                    held_when_answered && writer_waiting,
                    "answer before owned flock release while writer unsettled"
                );
                assert!(
                    posts.is_empty(),
                    "cancelled continuation cannot send, including after Store unlock"
                );
            } else {
                assert_eq!(result.unwrap()["message_id"], "500000000000009712");
                assert_eq!(
                    posts.len(),
                    1,
                    "healthy helper reaches one actual HTTP send"
                );
                assert_eq!(posts[0].header("Idempotency-Key"), Some(key));
                assert_eq!(
                    serde_json::from_slice::<Value>(&posts[0].body).unwrap(),
                    json!({"to":"peer","text":"owned prewrite deadline","mode":"wait"})
                );
            }
        }
        fifo_test_child::complete(&home);
    }
}

#[cfg(test)]
mod generated_upload_start_tests {
    use super::*;
    #[tokio::test]
    async fn n42_generated_start_copersists_original_upload_identity_before_returning() {
        use crate::relay::store::ordinary_fallbacks::{Prior, Uploaded};
        use sha2::{Digest, Sha256};
        let home = tempfile::tempdir().unwrap();
        let (core, _push) = crate::relay::daemon::lifecycle_probe::core(
            home.path(),
            crate::relay::daemon::Plugins::default(),
        );
        let fingerprints = vec![format!(
            "{:x}",
            Sha256::digest(b"uploaded fixture bytes and metadata")
        )];
        let ids = vec!["file-original-generated".to_owned()];
        let key = "probe-send-v1-generated-upload-control";
        let operation = json!({"to":"alice","text":"private text","attachments":ids});
        let result = begin_generated_ordinary_fallback_history_with_uploaded(
            &core,
            "actor",
            "http://127.0.0.1:9",
            key,
            &operation,
            Some(Uploaded {
                fingerprints: fingerprints.clone(),
                file_ids: ids.clone(),
            }),
        )
        .await;
        let disk = crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix);
        let actual = disk.read(|s| s.ordinary_fallback_history.clone());
        let drained =
            tokio::time::timeout(Duration::from_secs(2), core.blocking_writes_stopped()).await;
        core.stop().await;
        assert!(
            matches!(drained, Ok(true)),
            "actual owned Store writer settled"
        );
        assert!(matches!(result, Ok(Some(_))));
        let history = actual.unwrap();
        assert_eq!(
            history.uploaded_for("actor", "http://127.0.0.1:9", key, &fingerprints),
            Ok(Some(ids))
        );
        assert_eq!(
            history.prior("actor", key),
            Ok(Prior::PossiblySent),
            "saved Start is uncertainty, not acceptance"
        );
    }
}

#[cfg(all(test, unix))]
mod ordinary_history_settlement_tests {
    use super::*;
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn n45_generated_history_strict_settlement_refuses_http_but_retains_visible_start() {
        use crate::relay::op_sender::{
            fifo_test_child,
            http::tests::{fake_engine, ok},
        };
        use crate::relay::store::{ordinary_fallbacks::Prior, StoreHandle};
        let Some(home) =
            fifo_test_child::home_with_clean_tls_budget(
                concat!(module_path!(),"::",
            "n45_generated_history_strict_settlement_refuses_http_but_retains_visible_start"),
                Duration::from_secs(30),
            )
        else {
            return;
        };
        fifo_test_child::loading(&home);
        for fail in [true, false] {
            let phase = home.join(if fail { "unconfirmed" } else { "settled" });
            std::fs::create_dir_all(&phase).unwrap();
            let (core, _push) = crate::relay::daemon::lifecycle_probe::core(
                &phase,
                crate::relay::daemon::Plugins::default(),
            );
            let (base, seen) = fake_engine(Box::new(|r| {
                if r.path == "/v1/dm" {
                    ok(json!({"id":"500000000000009752"}))
                } else {
                    None
                }
            }));
            core.store.fail_ordinary_history_settlement(fail);
            let key = "probe-send-v1-strict-start";
            let operation = json!({"to":"peer","text":"strict history"});
            let result = async {
                let _attempt = begin_generated_ordinary_fallback_history(
                    &core, "actor", &base, key, &operation,
                )
                .await?;
                let sent = client::send_ordinary_once(
                    &base,
                    &Secret::new("fixture-agent-token"),
                    &Endpoint::Name("peer".into()),
                    None,
                    "strict history",
                    &[],
                    None,
                    Some(key.into()),
                    false,
                )
                .await
                .map_err(|e| OutboundError::relaycast(&e))?;
                Ok::<_, OutboundError>(sent)
            }
            .await;
            core.store.fail_ordinary_history_settlement(false);
            let bytes = std::fs::read(core.store.path()).unwrap();
            let history = StoreHandle::open(core.store.path(), &core.machine_prefix)
                .read(|s| s.ordinary_fallback_history.clone());
            let drained = crate::relay::daemon::lifecycle_probe::within(
                Duration::from_secs(3),
                core.blocking_writes_stopped(),
            )
            .await;
            core.stop().await;
            let posts: Vec<_> = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                .cloned()
                .collect();
            drop(seen);
            assert!(matches!(drained, Ok(true)));
            assert!(!bytes.is_empty());
            assert_eq!(
                history.unwrap().prior("actor", key),
                Ok(Prior::PossiblySent)
            );
            if fail {
                assert!(matches!(result,Err(ref e) if e.status==503&&e.code=="save_failed"));
                assert!(posts.is_empty());
            } else {
                assert_eq!(
                    result.unwrap().message_id.as_deref(),
                    Some("500000000000009752")
                );
                assert_eq!(posts.len(), 1);
                assert_eq!(posts[0].header("Idempotency-Key"), Some(key));
                assert!(posts[0].header("Relay-Sender-Proof").is_none());
                assert_eq!(
                    serde_json::from_slice::<Value>(&posts[0].body).unwrap(),
                    json!({"to":"peer","text":"strict history","mode":"wait"})
                );
            }
        }
        fifo_test_child::complete(&home);
    }
}
