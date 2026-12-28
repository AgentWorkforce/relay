//! The relay-send socket: sessions on this computer send, list the
//! workspace, put themselves on the relay and run agent-led setup.
//!
//! A session the core registered holds no Relaycast credential; the core
//! does. So the core serves a private HTTP/1.1-over-Unix socket, and a
//! session sends through it with nothing but a recipient and text:
//!
//! ```sh
//! curl -s --unix-socket "$XDG_RUNTIME_DIR/agent-relay/relay.sock" \
//!   'http://relay/send?address=alice@laptop' --data-binary 'On it.'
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
use crate::relay::process::ProcessInfo;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::sdk_gaps;
use crate::relay::sessions::{CallerMiss, DiscoveredSession, UnreadableSessionFile};
use crate::relay::setup::{DirectDelivery, Setup};
use crate::relay::state::now_ms;
use crate::relay::store::{Registration, SessionKind, Target};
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

mod caller;
pub(crate) use caller::WAIT as CALLER_CONTEST_WAIT;
pub mod channels;
mod connect_send;
mod credential_lease;
mod delegation;
pub(crate) use delegation::identity as delegation_identity;
pub(crate) mod fetch;
mod hints;
mod hooks;
mod http;
mod mobile_handoff;
mod mobile_handoff_permission;
mod mobile_handoff_result;
pub(crate) mod owner_question;
mod question;
mod send_files;
pub(crate) mod send_trace;
mod session_routes;
mod settings;
mod socket_path;
pub(crate) use caller::caller_session;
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
    #[track_caller]
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> OutboundError {
        // Some registration/setup/credential gates construct this code
        // directly rather than using not_a_session(). Cover those too.
        if code == "not_a_relay_session" {
            let at = std::panic::Location::caller();
            crate::relay::diagnostics::write(format_args!(
                "session attribution: not_a_relay_session callsite={}:{}",
                at.file(),
                at.line()
            ));
        }
        OutboundError {
            status,
            code: code.into(),
            message: message.into(),
            retry_after_secs: None,
        }
    }

    pub(super) fn owner_question_rate_limit(scope: &str, retry_after_secs: Option<u64>) -> Self {
        let wait = match retry_after_secs {
            Some(seconds) => format!("Wait {seconds} seconds before trying again."),
            None => "Report the rate limit before trying again.".to_owned(),
        };
        let mut error = Self::new(
            429,
            "rate_limited",
            format!("{scope} owner questions are rate-limited (HTTP 429). {wait}"),
        );
        error.retry_after_secs = retry_after_secs;
        error
    }

    fn not_this_user() -> OutboundError {
        OutboundError::new(
            403,
            "not_this_user",
            "Only this user's sessions can send through this app.",
        )
    }

    #[track_caller]
    pub fn not_a_session() -> OutboundError {
        OutboundError::new(
            403,
            "not_a_relay_session",
            "This command is not running inside a supported live Agent Relay session.",
        )
    }

    /// Published Connect clients recognize this exact wire status/code as a
    /// live probe rejecting its caller. Keep the reason separate from that
    /// compatibility discriminator so a refusal cannot trigger an install.
    #[track_caller]
    pub(crate) fn codex_witness_refused(
        pid: i32,
        refusal: crate::relay::sessions::CodexWitnessRefusal,
    ) -> OutboundError {
        let (reason, detail) = refusal.diagnostic();
        crate::relay::diagnostics::attribution_refused(pid, reason);
        OutboundError::new(
            403,
            "not_a_relay_session",
            format!("Agent Relay cannot verify this Codex caller ({reason}). {detail}"),
        )
    }

    fn codex_history_unavailable() -> OutboundError {
        OutboundError::new(
            409,
            "codex_history_unavailable",
            "Codex is holding a chat whose history is unavailable, so Agent Relay cannot verify \
             which chat sent this command. Fully quit and reopen the app running your Codex \
             chats (ChatGPT if that is where they run), then retry. Restarting Agent Relay alone \
             does not release those chat locks.",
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

    #[track_caller]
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
        match code {
            "connect_not_found" => 404,
            "connect_removed" => 403,
            _ => 410,
        },
        code,
        message,
    )
}

impl Outbound {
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
        if let Some(claimed) = request.header(ASIDE_SESSION_HEADER) {
            if !ASIDE_ROUTES.contains(&(request.method.as_str(), request.path.as_str())) {
                return Err(OutboundError::new(
                    403,
                    "aside_route_not_allowed",
                    "An Aside chat's bridge can use only GET /whoami, GET /agents and POST /send.",
                ));
            }
            return ASIDE_CLAIM
                .scope(claimed.to_string(), Box::pin(self.route(pid, uid, request)))
                .await;
        }
        // Boxed: every route's state lives on the heap, so a caller (a
        // connection task, a test driving many requests) holds only a
        // pointer instead of the largest route's whole state machine.
        Box::pin(self.route(pid, uid, request)).await
    }

    async fn route(&self, pid: i32, uid: u32, request: &Request) -> Result<Value, OutboundError> {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/connect/ready") => Ok(json!({"ready": true})),
            ("GET", "/connect/local-state") => self.connect_local_state(pid, uid).await,
            ("POST", "/connect/join") => {
                let fields = payload(request, Purpose::Json)?;
                self.connect_join(pid, uid, &fields).await
            }
            ("POST", "/connect/send") => self.connect_send(pid, uid, request).await,
            ("GET", "/connect/status") => self.connect_status(pid, uid).await,
            ("GET", "/connect/claim") => self.connect_claim(pid, uid).await,
            ("POST", "/connect/leave") => self.connect_leave(pid, uid).await,
            ("GET", "/whoami") => self.whoami(pid, uid).await,
            ("GET", "/agents") => self.agents(pid, uid, &request.query).await,
            ("POST", "/attachments/fetch") => self.fetch_attachment(pid, uid, &request.query).await,
            ("GET", "/messages") => self.read_message(pid, uid, &request.query).await,
            ("POST", "/messages/consume") => {
                let fields = payload(request, Purpose::Json)?;
                self.consume_message(pid, uid, &Value::Object(fields)).await
            }
            ("POST", "/send") => self.send_route(pid, uid, request).await,
            ("POST" | "GET", "/owner/questions") => {
                self.owner_question(pid, uid, request, false).await
            }
            ("POST" | "GET", "/connect/owner/questions") => {
                self.owner_question(pid, uid, request, true).await
            }
            ("POST", "/delegation/withdraw") => {
                self.withdraw_delegation_route(pid, uid, &request.query)
                    .await
            }
            ("POST", "/delegation/redeem") => {
                self.redeem_delegation_route(pid, uid, &request.query).await
            }
            ("POST", "/credentials/lease") => self.lease_credential_route(pid, uid, request).await,
            ("POST", "/credentials/list") => self.list_credential_leases_route(pid, uid).await,
            ("POST", "/credentials/revoke") => {
                self.revoke_credential_lease_route(pid, uid, &request.query)
                    .await
            }
            ("POST", "/end") => {
                // Keep the session proved by the kernel lookup. A second
                // caller lookup could lose attribution and serve as person.
                let (session, _, _) = self.authorize(pid, uid).await?;
                self.admit(&session.target.key())?;
                let fields = payload(request, Purpose::Json)?;
                let raw = Value::Object(fields);
                let approved_id = crate::relay::person_guard::redeem_agent_end_for_session(
                    &self.core, &session, &raw,
                )
                .await
                .map_err(|error| OutboundError::new(403, "end_refused", error.message))?;
                let name = raw["name"].as_str().ok_or_else(|| {
                    OutboundError::new(400, "invalid_end", "Name the agent to end.")
                })?;
                crate::relay::usage::action(
                    &self.core,
                    crate::relay::usage::UsageEvent::started(
                        crate::relay::usage::UsageOperation::AgentUnregister,
                    ),
                    self.core.end_spawned_agent_if_id(name, Some(&approved_id)),
                )
                .await
                .map_err(|error| OutboundError::new(403, "end_refused", error.message))?;
                Ok(json!({}))
            }
            ("POST", "/register") => self.register_route(pid, uid, request).await,
            ("POST", "/relink") => self.relink(pid, uid, request).await,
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
            ("POST", "/antigravity/wake") => self.hook_route(pid, uid, request).await,
            ("POST", "/copilot/mcp") => self.hook_route(pid, uid, request).await,
            ("POST", "/devin/acp") => self.hook_route(pid, uid, request).await,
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
        if let Ok(claimed) = ASIDE_CLAIM.try_with(Clone::clone) {
            return self.aside_caller(pid, claimed).await;
        }
        let give_up = tokio::time::Instant::now() + caller::WAIT;
        let has_token = SEND_TOKEN
            .try_with(|token| token.is_some())
            .unwrap_or(false);
        let original = if has_token {
            let directory = self.core.plugins.sessions.clone();
            tokio::task::spawn_blocking(move || directory.caller_process(pid))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        match caller_session(&self.core, pid).await {
            Ok(session) => Ok(session),
            Err(CallerMiss::Unreadable(file)) => Err(OutboundError::session_file_unreadable(&file)),
            Err(CallerMiss::CodexHistoryUnavailable) => match self.token_caller(original).await {
                Some(session) => Ok(session),
                None => Err(OutboundError::codex_history_unavailable()),
            },
            Err(CallerMiss::CodexWitness(refusal)) => match self.token_caller(original).await {
                Some(session) => Ok(session),
                None => Err(OutboundError::codex_witness_refused(pid, refusal)),
            },
            Err(CallerMiss::Unattributed) => match self.token_caller(original).await {
                Some(session) => Ok(session),
                None => {
                    crate::relay::diagnostics::attribution_refused(
                        pid,
                        "socket_caller_unattributed",
                    );
                    Err(OutboundError::not_a_session())
                }
            },
            // The token is not tried again after the wait. A token-bearing
            // request whose caller changed during the first look is refused.
            Err(CallerMiss::Contested(contest)) => {
                if has_token && original != Some(contest.caller) {
                    crate::relay::diagnostics::attribution_refused(
                        pid,
                        "socket_contested_caller_changed",
                    );
                    return Err(OutboundError::not_a_session());
                }
                match self.token_caller(original).await {
                    Some(session) => Ok(session),
                    None => caller::settled(&self.core.plugins.sessions, *contest, give_up)
                        .await
                        .map_err(|_| {
                            crate::relay::diagnostics::attribution_refused(
                                pid,
                                "socket_contested_caller_unsettled",
                            );
                            OutboundError::not_a_session()
                        }),
                }
            }
            Err(CallerMiss::NotASession) => {
                crate::relay::diagnostics::attribution_refused(pid, "socket_no_session_ancestor");
                Err(OutboundError::not_a_session())
            }
        }
    }

    /// The registered Aside chat the bridge `pid` says it acts for. A request
    /// that makes a claim is that chat's or nobody's: a claim that does not
    /// check out never falls back to who the caller is otherwise.
    async fn aside_caller(
        &self,
        pid: i32,
        claimed: String,
    ) -> Result<DiscoveredSession, OutboundError> {
        let directory = self.core.plugins.sessions.clone();
        if let Some(reason) = directory.aside_bridge_unsupported() {
            return Err(OutboundError::new(403, "aside_not_supported", reason));
        }
        let session =
            tokio::task::spawn_blocking(move || directory.aside_bridge_caller(pid, &claimed))
                .await
                .ok()
                .flatten()
                .ok_or_else(|| {
                    OutboundError::new(
                        403,
                        "aside_session_not_verified",
                        "Agent Relay could not verify that this comes from an Aside chat with a \
                         turn running now.",
                    )
                })?;
        let registered = self
            .core
            .store
            .read(|store| store.registration_for(&session.target).is_some());
        if !registered {
            return Err(OutboundError::new(
                403,
                "not_a_relay_session",
                "This Aside chat is not on the relay. The person can turn it on in the Agent \
                 Relay app.",
            ));
        }
        Ok(session)
    }

    /// The session a send token names (`relay::session_tokens`), for a
    /// caller the kernel leaves unattributed: only on a send route that
    /// carried one (`SEND_TOKEN`), only while `session_send_tokens` is on,
    /// only for the registration the token was minted for, and only when
    /// that session is one the caller's own host process holds
    /// (`SessionDirectory::caller_among_held`). Anything else names nobody.
    async fn token_caller(&self, original: Option<ProcessInfo>) -> Option<DiscoveredSession> {
        let original = original?;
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
        tokio::task::spawn_blocking(move || directory.caller_among_held(original, &target))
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
        if fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "link" | "name" | "host_claim" | "seat_token" | "replace_only"
            )
        }) {
            return Err(OutboundError::new(
                400,
                "invalid_request",
                "Use link, optional name, and optional host_claim or seat_token.",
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
            // The loosest rule a room has (a self-hosted room's); a hosted
            // room's stricter one is applied below once the invitation says
            // which this is.
            Some(Value::String(value)) => {
                let lowered = value.trim().to_lowercase();
                let name = lowered.strip_prefix('@').unwrap_or(&lowered);
                if !crate::relay::connect::control::valid_agent_name(name) {
                    return Err(OutboundError::new(
                        400,
                        "invalid_name",
                        "Use 2–48 lowercase letters, digits and dashes, starting and ending with a letter or digit.",
                    ));
                }
                Some(name.to_owned())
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
        // A self-hosted room's host bearer that `connect create` already
        // received: the core adopts that seat without joining.
        let seat_token = match fields.get("seat_token") {
            None | Some(Value::Null) => None,
            Some(Value::String(value))
                if !value.is_empty() && value.len() <= 512 && claim.is_none() =>
            {
                Some(Secret::new(value.clone()))
            }
            _ => {
                return Err(OutboundError::new(
                    400,
                    "invalid_seat_token",
                    "seat_token must be a non-empty string, without host_claim.",
                ))
            }
        };
        let replace_only = match fields.get("replace_only") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::Bool(true)) if seat_token.is_some() => true,
            _ => {
                return Err(OutboundError::new(
                    400,
                    "invalid_request",
                    "replace_only must be true, and only with a seat_token.",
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
        let mut replacing: Option<ConnectSession> = None;
        let mut rotation_guard = None;
        let current = self.core.connect_for(&session.target);
        // `replace_only`: a host CLI refreshing the bearer of the seat this
        // session holds. It never joins anew, so a seat the session left, or
        // another room it joined since, is left alone.
        if replace_only
            && current.as_ref().is_none_or(|current| {
                current.connect_id != requested_id || current.site() != issuing_site
            })
        {
            return Err(OutboundError::new(
                409,
                "connect_not_held",
                "This session no longer holds that Connect, so its bearer was not adopted.",
            ));
        }
        if let Some(mut current) = current {
            // A host's create retry rotates its room bearer: the new bearer
            // is checked first, against the room itself (the old one was
            // revoked, so it cannot confirm an extension), and a failure
            // leaves this seat as it is.
            let rotated = current.connect_id == requested_id
                && current.site() == issuing_site
                && current.is_control_room()
                && seat_token
                    .as_ref()
                    .is_some_and(|token| token != &current.token);
            // A host may have extended the room since this session joined:
            // confirm a passed expiry with Cloud before discarding it.
            let mut gone = false;
            if rotated {
                // The seat's delivery lock is held from here until the
                // replacement is saved, so the background poll cannot expire
                // and close the old seat (deleting its ledger, sending a
                // notice) while the new bearer is checked. Lock order: the
                // target lock (`_changing`, above), then this agent lock;
                // the poll takes only the agent lock.
                rotation_guard = Some(
                    self.core
                        .agent_locks
                        .get(&format!("connect:{}", current.agent_id))
                        .lock_owned()
                        .await,
                );
                // The seat as it is under the lock.
                match self.core.connect_for(&session.target) {
                    Some(locked) if locked.agent_id == current.agent_id => replacing = Some(locked),
                    _ => {
                        return Err(OutboundError::new(
                            409,
                            "connect_changed",
                            "This session's Connect changed meanwhile. Retry the same command.",
                        ))
                    }
                }
            } else if current.expired() {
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
            if gone || replacing.is_some() {
                // Closed: join the requested Connect below; or rotated: adopt
                // the new bearer in place of the one it invalidated.
            } else if current.connect_id == requested_id && current.site() == issuing_site {
                return Ok(repeated_join(self.connect_join_result(&session, &current)));
            } else {
                return Err(OutboundError::new(
                    409,
                    "connect_already_joined",
                    "Leave the current Connect before joining another.",
                ));
            }
        }
        let joiner = self.core.plugins.connect_cloud.clone();
        // A room whose invitation advertises control-room-v1 is a
        // self-hosted Control room; any other keeps the hosted path below.
        let invitation = {
            let joiner = joiner.clone();
            let id = requested_id.clone();
            tokio::task::spawn_blocking(move || joiner.invitation(issuing_site, &id))
                .await
                .map_err(|_| crate::relay::connect::connect_internal_error("join", &requested_id))?
        };
        match invitation {
            Some(Err(error)) => return Err(error),
            Some(Ok(invitation)) => {
                return self
                    .core
                    .connect_join_control(
                        &session.target,
                        issuing_site,
                        &requested_id,
                        name,
                        claim,
                        seat_token,
                        invitation,
                        replacing,
                        rotation_guard,
                    )
                    .await;
            }
            None if seat_token.is_some() => {
                return Err(OutboundError::new(
                    400,
                    "seat_token_unsupported",
                    "Only a self-hosted Relay Connect room accepts a seat token.",
                ))
            }
            None => {
                if name
                    .as_deref()
                    .is_some_and(|name| crate::relay::agents::normalize_name(name).is_none())
                {
                    return Err(OutboundError::new(
                        400,
                        "invalid_name",
                        "Use 2–48 lowercase letters, digits and single dashes.",
                    ));
                }
            }
        }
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
        let adopted = ConnectSession::from_hosted_join(
            session.target.clone(),
            issuing_site,
            &requested_id,
            joined,
        )?;
        let result = self.connect_join_result(&session, &adopted);
        self.core.save_connect_seat(adopted, None)?;
        Ok(result)
    }
}

impl Core {
    /// Joins, or adopts a host seat of, a self-hosted Control room
    /// (`control-room-v1`). A guest joins through the invitation's public
    /// join URL with a private idempotency key persisted before the call, so
    /// a retry after a lost answer recovers the same seat (Control rotates
    /// its bearer) instead of taking a second one. A host hands over the
    /// bearer `connect create` received; it is confirmed with the room's
    /// status instead of joining.
    ///
    /// A guest join sends the attempt key `ConnectState::begin_join_attempt`
    /// keeps for 15 minutes, so a retry inside that window gets the same seat
    /// back. A retry after it, when the first answer was lost, sends a new
    /// key: Control then sees the orphaned seat and answers 409
    /// (`connect_guest_seat_taken` or `connect_name_taken`). That is left as
    /// is; the person asks the host for a new link.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn connect_join_control(
        &self,
        target: &Target,
        site: &str,
        connect_id: &str,
        name: Option<String>,
        claim: Option<String>,
        seat_token: Option<Secret>,
        invitation: crate::relay::connect::control::ControlInvitation,
        replacing: Option<ConnectSession>,
        rotation_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<Value, OutboundError> {
        let adopted = self
            .control_seat(
                target,
                site,
                connect_id,
                name,
                claim,
                seat_token,
                invitation,
                replacing.as_ref(),
            )
            .await?;
        let result = adopted.join_public();
        self.save_connect_seat(adopted, rotation_guard)?;
        Ok(result)
    }

    /// The seat [`Self::connect_join_control`] joins or adopts, checked but
    /// not yet saved: a seat adopted from a site's notice
    /// (`connect::desktop_seat`) is saved by its caller once the notice's
    /// delivery consent is checked again.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn control_seat(
        &self,
        target: &Target,
        site: &str,
        connect_id: &str,
        name: Option<String>,
        claim: Option<String>,
        seat_token: Option<Secret>,
        invitation: crate::relay::connect::control::ControlInvitation,
        replacing: Option<&ConnectSession>,
    ) -> Result<ConnectSession, OutboundError> {
        use crate::relay::connect::control::{
            ControlJoin, ControlRequest, ControlRoomSeat, CONTROL_TIMEOUT,
        };
        if claim.is_some() {
            return Err(OutboundError::new(
                400,
                "invalid_host_claim",
                "A self-hosted Relay Connect room has no host claim; connect create hands its host the seat.",
            ));
        }
        let client = self.plugins.connect_cloud.clone();
        let call = |request: ControlRequest| {
            let client = client.clone();
            async move {
                tokio::task::spawn_blocking(move || client.control(request))
                    .await
                    .unwrap_or_else(|_| {
                        Err(crate::relay::connect::connect_internal_error(
                            "join", connect_id,
                        ))
                    })
            }
        };
        let status_with = |token: &Secret| ControlRequest {
            method: "GET",
            url: crate::relay::connect::control::control_url(
                &invitation.api_origin,
                connect_id,
                "status",
            ),
            bearer: Some(token.clone()),
            body: None,
            timeout: CONTROL_TIMEOUT,
        };
        let mut adopted = match seat_token {
            Some(token) => {
                let status = call(status_with(&token)).await?;
                let role = status["role"].as_str().unwrap_or_default().to_string();
                let roster = crate::relay::connect::control::roster(&status);
                // The seat is the bearer's: a name must be a participant
                // with the role the room gives that bearer, and without one
                // the only participant with that role is it.
                let agent_name = match name {
                    Some(name) => roster
                        .iter()
                        .any(|(known, r)| *known == name && *r == role)
                        .then_some(name),
                    None => {
                        let mut same_role = roster.iter().filter(|(_, r)| *r == role);
                        match (same_role.next(), same_role.next()) {
                            (Some((name, _)), None) => Some(name.clone()),
                            _ => None,
                        }
                    }
                }
                .ok_or_else(|| {
                    OutboundError::new(
                        502,
                        "invalid_join_response",
                        "Relay Connect did not list this seat in its room.",
                    )
                })?;
                let seat = ControlRoomSeat {
                    saved_by_default: status["saved"]
                        .as_bool()
                        .unwrap_or(invitation.saved_by_default),
                    ..ControlRoomSeat::default()
                };
                ConnectSession::from_control(
                    target.clone(),
                    site,
                    connect_id,
                    &invitation,
                    token,
                    seat,
                    (role, agent_name),
                    invitation.expires_at.clone(),
                    Some(&status),
                )?
            }
            None => {
                let cloud_site = (site != crate::relay::links::built_in_site_url()).then_some(site);
                let request_hash =
                    join_request_hash_at(cloud_site, connect_id, name.as_deref(), None);
                // `probe-v1-<uuid>`: 45 base64url characters, private to this
                // core's 0600 state, as Control requires (at least 32).
                let idempotency_key = self
                    .connect
                    .lock()
                    .unwrap()
                    .begin_join_attempt(target, &request_hash)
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
                            "A previous join has an unknown outcome. Retry with the same link and name.",
                        )
                    })?;
                let mut body = json!({"idempotency_key": idempotency_key});
                if let Some(name) = &name {
                    body["agent_name"] = json!(name);
                }
                let answer = call(ControlRequest {
                    method: "POST",
                    url: invitation.join_url.clone(),
                    bearer: None,
                    body: Some(body),
                    timeout: crate::relay::connect::CONNECT_JOIN_TIMEOUT,
                })
                .await;
                let answer = match answer {
                    Ok(answer) => answer,
                    Err(error) => {
                        crate::relay::connect::log_connect_failure(
                            "join",
                            connect_id,
                            &error.code,
                            &format!("http_{}", error.status),
                        );
                        // Only a definite refusal frees the key; an unknown
                        // outcome keeps it, so the retry recovers the seat.
                        if error.status < 500 && error.status != 429 {
                            self.connect
                                .lock()
                                .unwrap()
                                .clear_join_attempt(target, &idempotency_key);
                        }
                        return Err(match error.code.as_str() {
                            "connect_timeout" => OutboundError::new(
                                504,
                                "connect_join_timeout",
                                "Relay Connect join timed out. Retry the same join; it is safe to retry.",
                            ),
                            "connect_unreachable" => OutboundError::new(
                                503,
                                "connect_unreachable",
                                "Relay Connect could not be reached. Retry the same join; it is safe to retry.",
                            ),
                            _ => error,
                        });
                    }
                };
                let joined = ControlJoin::parse(&answer)?;
                if joined.connect_id != connect_id {
                    return Err(OutboundError::new(
                        502,
                        "invalid_join_response",
                        "Relay Connect returned a different Connect.",
                    ));
                }
                crate::relay::request_log::mark_connect_credential(joined.token.expose());
                // The roster is best effort: the join already holds the seat.
                let status = call(status_with(&joined.token)).await.ok();
                ConnectSession::from_control(
                    target.clone(),
                    site,
                    connect_id,
                    &invitation,
                    joined.token,
                    joined.seat,
                    (joined.role, joined.agent_name),
                    joined.expires_at,
                    status.as_ref(),
                )?
            }
        };
        if adopted.expired() {
            return Err(OutboundError::new(
                410,
                "connect_expired",
                "This Connect has expired.",
            ));
        }
        // A rotated bearer is the same seat: keep its delivery ledger. Its
        // caller ([`Outbound::connect_join`]) holds the seat's delivery lock
        // from before the new bearer was checked through this save.
        if let Some(previous) = replacing {
            adopted.agent_id = previous.agent_id.clone();
            adopted.notice_sender_id = previous.notice_sender_id.clone();
            if let (Some(previous), crate::relay::connect::ConnectTransport::ControlRoom(seat)) =
                (previous.control_seat(), &mut adopted.transport)
            {
                if seat.claim_secret.is_none() {
                    seat.claim_secret = previous.claim_secret.clone();
                    seat.claim_expires_at = previous.claim_expires_at.clone();
                    seat.keep_link = previous.keep_link.clone();
                }
            }
        }
        Ok(adopted)
    }
}

impl Outbound {
    fn connect_join_result(&self, caller: &DiscoveredSession, room: &ConnectSession) -> Value {
        let mut result = room.join_public();
        // A self-hosted Control room's seat bearer is Control's alone: it
        // never goes to Cloud's room owner-question route.
        if room.is_control_room() {
            return result;
        }
        if let Some(socket) = self
            .core
            .plugins
            .relay_send
            .as_ref()
            .and_then(|relay| relay.serving.get())
        {
            let probe = fetch::probe_executable();
            if let Some(rule) =
                crate::relay::hosted_mcp::socket_owner_rule(&socket, probe.as_deref(), true)
            {
                result["owner_question_instructions"] = json!(
                    crate::relay::hosted_mcp::with_socket_shell_guidance(rule, caller.target.kind)
                );
            }
        }
        result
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
        if joined.is_control_room() {
            return self
                .connect_send_control(&joined, to, text, request.header("idempotency-key"))
                .await;
        }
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

    /// The calling session's own saved-chat claim for its self-hosted seat,
    /// while it lasts: the private way back to what its first join showed.
    /// Only this seat's own session reaches it; status, diagnostics and
    /// other seats never carry it.
    async fn connect_claim(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        // The caller's own session, not its room: a claim outlasts a room
        // that ended or expired, until the claim's own expiry.
        let session = self.identify(pid, uid).await?;
        let claim = self
            .core
            .connect
            .lock()
            .unwrap()
            .claim_for(&session.target)
            .ok_or_else(|| {
                OutboundError::new(
                    404,
                    "connect_no_claim",
                    "This session has no saved-chat claim to show: its room is hosted, it holds the host's seat, or the claim expired.",
                )
            })?;
        Ok(json!({
            "connect_id": claim.connect_id,
            "claim_secret": claim.claim_secret.expose(),
            "claim_expires_at": claim.claim_expires_at,
            "keep_link": claim.keep_link.as_ref().map(Secret::expose),
            "note": "Private to this seat: pass it only to your own person. It lets them keep the saved chat after signing in.",
        }))
    }

    async fn connect_status(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let (session, joined) = self.connect_session(pid, uid).await?;
        if joined.is_control_room() {
            let mut status = match self.control_status(&joined).await? {
                Some(status) => joined.status_public_control(&status),
                // Unreadable for now: what this session knows, presence unknown.
                None => {
                    let mut status = joined.status_public(None);
                    status["protocol"] =
                        json!(crate::relay::connect::control::CONTROL_ROOM_PROTOCOL);
                    status
                }
            };
            if let Some(delivery) = self.core.connect_delivery_public(&joined) {
                status["delivery"] = delivery;
            }
            return Ok(status);
        }
        let roster = self.connect_roster(&session, &joined).await?;
        let mut status = joined.status_public(roster.as_deref());
        if let Some(delivery) = self.core.connect_delivery_public(&joined) {
            status["delivery"] = delivery;
        }
        Ok(status)
    }

    async fn connect_local_state(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        let connect = self.core.connect.lock().unwrap();
        let active = connect.sessions.contains_key(&session.target.key())
            || connect.has_join_attempt(&session.target);
        // An Antigravity conversation takes Connect messages only through the
        // hooks that call this core, so `connect join` keeps it here.
        let hooks = session.target.kind == SessionKind::Antigravity;
        Ok(json!({"active": active, "antigravity_hooks": hooks}))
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
        // A self-hosted room's guest frees its seat there first, so the link
        // works for someone else; a failure keeps the local seat to retry.
        // Its host cannot leave its own room, only end it.
        let mut claim_expires_at = Value::Null;
        if joined.is_control_room() && joined.role != "host" {
            match self
                .core
                .control_call(
                    &joined,
                    "POST",
                    "leave",
                    Some(json!({})),
                    crate::relay::connect::control::CONTROL_TIMEOUT,
                )
                .await
            {
                Ok(left) => claim_expires_at = left["claim_expires_at"].clone(),
                Err(error)
                    if crate::relay::connect::control::terminal(&error)
                        || error.code == "connect_unauthorized" => {}
                Err(error) => return Err(error),
            }
        }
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
        let mut left = json!({"left": true, "connect_id": joined.connect_id});
        if joined.is_control_room() {
            if joined.role == "host" {
                left["note"] = json!("The room stays open for its guest until it expires. Run connect end to close it.");
            } else if !claim_expires_at.is_null() {
                left["claim_expires_at"] = claim_expires_at;
            }
        }
        Ok(left)
    }

    /// A self-hosted room's status, read with the seat's bearer. A room
    /// that is over, or a seat the host removed, closes the local session;
    /// `None` when the room could not be read now.
    async fn control_status(
        &self,
        joined: &ConnectSession,
    ) -> Result<Option<Value>, OutboundError> {
        self.core.wake_connect_inbox(joined);
        let error = match self
            .core
            .control_call(
                joined,
                "GET",
                "status",
                None,
                crate::relay::connect::control::CONTROL_TIMEOUT,
            )
            .await
        {
            Ok(status) => return Ok(Some(status)),
            Err(error) => error,
        };
        if crate::relay::connect::control::terminal(&error) {
            self.close_connect_serialized(joined, &error.code).await;
            return Err(connect_gone_error(&error.code, error.message));
        }
        if error.code == "connect_unauthorized" {
            if let Ok(ConnectAvailability::Gone { code, message }) =
                self.core.connect_availability(joined).await
            {
                self.close_connect_serialized(joined, &code).await;
                return Err(connect_gone_error(&code, message));
            }
        }
        Ok(None)
    }

    /// Sends in a self-hosted room: one message to `to`, or one to everyone
    /// else when `to` is absent. Control has no send idempotency, so an
    /// answer lost in transit is reported as unknown rather than retried.
    async fn connect_send_control(
        &self,
        joined: &ConnectSession,
        to: Option<&str>,
        text: &str,
        key: Option<&str>,
    ) -> Result<Value, OutboundError> {
        use crate::relay::connect::{control_send_hash, control_send_slot, ControlSendStart};
        if to == Some(joined.agent_name.as_str()) {
            return Err(OutboundError::new(
                400,
                "invalid_recipient",
                "Cannot send to this session itself.",
            ));
        }
        // Control's send takes no idempotency key: a caller's key is kept
        // here instead, so repeating it within the record's 24 hours never
        // sends the message twice.
        let slot = key.map(|key| control_send_slot(joined, key));
        if let Some(slot) = &slot {
            let start = self
                .core
                .connect
                .lock()
                .unwrap()
                .begin_control_send(slot, &control_send_hash(to, text));
            match start {
                Ok(ControlSendStart::Send) => {}
                Ok(ControlSendStart::Replay(answer)) => return Ok(answer),
                Ok(ControlSendStart::Unresolved) => return Err(control_outcome_unknown(503)),
                Ok(ControlSendStart::Conflict) => {
                    return Err(OutboundError::new(
                        409,
                        "idempotency_key_reused",
                        "This Idempotency-Key was already used for a different message.",
                    ))
                }
                Err(_) => {
                    return Err(OutboundError::new(
                        503,
                        "connect_state_unavailable",
                        "The send could not be recorded, so it was not sent. Retry it.",
                    ))
                }
            }
        }
        let result = self.connect_send_control_once(joined, to, text).await;
        if let Some(slot) = &slot {
            let settled = match &result {
                Ok(answer) => Some(Some(answer.clone())),
                // Unknown: stays unresolved, and a repeat reports that.
                Err(error) if error.code == "connect_outcome_unknown" => None,
                // Refused before anything was stored: the key is free again.
                Err(_) => Some(None),
            };
            if let Some(answer) = settled {
                self.core
                    .connect
                    .lock()
                    .unwrap()
                    .finish_control_send(slot, answer);
            }
        }
        result
    }

    async fn connect_send_control_once(
        &self,
        joined: &ConnectSession,
        to: Option<&str>,
        text: &str,
    ) -> Result<Value, OutboundError> {
        let mut body = json!({"text": text});
        if let Some(to) = to {
            body["to"] = json!(to);
        }
        let answer = self
            .core
            .control_call(
                joined,
                "POST",
                "send",
                Some(body),
                crate::relay::connect::control::CONTROL_TIMEOUT,
            )
            .await;
        let sent = match answer {
            Ok(sent) => sent,
            Err(error) if crate::relay::connect::control::terminal(&error) => {
                self.close_connect_serialized(joined, &error.code).await;
                return Err(connect_gone_error(&error.code, error.message));
            }
            Err(error) if error.code == "connect_recipient_not_found" => {
                return Err(OutboundError::new(
                    404,
                    "participant_not_found",
                    "That participant is not in this Connect.",
                ))
            }
            Err(error) if error.code == "connect_unauthorized" => {
                return Err(match self.core.connect_availability(joined).await {
                    Ok(ConnectAvailability::Gone { code, message }) => {
                        self.close_connect_serialized(joined, &code).await;
                        connect_gone_error(&code, message)
                    }
                    _ => OutboundError::new(
                        503,
                        "connect_auth_rejected",
                        "Relay Connect refused this session's room credential although the Connect is still open.",
                    ),
                });
            }
            // Refused before anything was stored: safe to send again.
            Err(error) if error.code == "connect_busy" => return Err(error),
            Err(error) if error.status >= 500 => return Err(control_outcome_unknown(error.status)),
            Err(error) => return Err(error),
        };
        // A success must carry a readable receipt: an empty or broken body
        // says nothing of whether the message was stored, so it is not
        // reported as sent to nobody. An empty `deliveries` list is valid.
        let message_id = sent["message_id"].as_str().filter(|id| !id.is_empty());
        let names: Option<Vec<&str>> = sent["deliveries"].as_array().and_then(|deliveries| {
            deliveries
                .iter()
                .map(|delivery| delivery["to"].as_str())
                .collect()
        });
        let (Some(message_id), Some(names)) = (message_id, names) else {
            crate::relay::connect::log_connect_failure(
                "send",
                &joined.connect_id,
                "connect_outcome_unknown",
                "unreadable_receipt",
            );
            return Err(control_outcome_unknown(502));
        };
        let receipts: Vec<Value> = names
            .into_iter()
            .map(|name| crate::relay::connect_presence::send_receipt(name, Some(message_id), None))
            .collect();
        self.core.wake_connect_inbox(joined);
        let mut result = json!({"sent": receipts});
        if receipts.is_empty() {
            result["warning"] =
                json!("Nobody else is in this Connect yet, so nobody received the message.");
        }
        Ok(result)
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
            .ok_or_else(|| OutboundError::not_registered())?;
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
                let Some(route) = self.core.reply_route(&registration.name, parent) else {
                    return Err(OutboundError::new(
                        403,
                        "reply_target_not_allowed",
                        "This message was not delivered to the calling session.",
                    ));
                };
                Some((parent.to_string(), route))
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
        self.admit(&session.target.key())?;
        // A gate agent's token is read again under its renewal lock, held
        // through the uploads and the send: a renewal revokes the token it
        // replaces, and a send refused with that one would leave a claimed
        // automatic answer unsent. A workspace-key agent takes no lock.
        let _renewals = match &registration.gate {
            Some(_) => Some(
                self.core
                    .gate_locks
                    .get(&registration.name)
                    .lock_owned()
                    .await,
            ),
            None => None,
        };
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
                .ok_or_else(|| OutboundError::not_registered())
        };
        let mut token = match &registration.gate {
            Some(_) => gate_token()?,
            None => token,
        };
        // Checked under the renewal lock with the current token, after the
        // session's rate limit and before anything is uploaded, claimed or
        // sent (relay#2331).
        let reply_binding = match (&reply_to, &endpoint) {
            (Some((_, route)), Some(endpoint)) => {
                use crate::relay::store::ReplyBinding;
                let refuse = |code: &str, why: &str| Err(OutboundError::new(409, code, why));
                let route = &self
                    .core
                    .with_confirmed_address(&registration, route, endpoint)
                    .await;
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
                    ReplyBinding::SharedThread => {
                        return refuse(
                            "reply_target_not_direct",
                            "That reply parent is in a channel thread others read, so the reply would not go only to that address. Answer in the thread with \"channel\" and \"thread_id\" or the sender's name, or send a new message without \"reply_to\".",
                        )
                    }
                    ReplyBinding::Thread => false,
                    ReplyBinding::DirectCandidate { peer_id, channel } => {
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
                        let identities: Vec<(Registration, Secret)> = std::iter::once((
                            registration.clone(),
                            token.clone(),
                        ))
                        .chain(self.core.store.read(|s| s.credentials()).into_iter().filter(
                            |(other, _)| {
                                other.target == registration.target
                                    && other.agent_id != registration.agent_id
                                    && other.base_url == registration.base_url
                                    && other.workspace_key == registration.workspace_key
                            },
                        ))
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
                                    .pair_conversation_checked(
                                        identity,
                                        secret,
                                        &peer_id,
                                        Some(&channel),
                                    )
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
                                        && self
                                            .core
                                            .renew_gate_locked(&registration.name, Some(&token))
                                            .await
                                            == crate::relay::agents::Renewal::Renewed
                                    {
                                        token = gate_token()?;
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
                                let Ok(_other_renewal) =
                                    self.core.gate_locks.get(&other.name).try_lock_owned()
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
        };
        let reply_to = reply_to.map(|(parent, _)| parent);
        // Every file is uploaded before anything is claimed or sent: a file
        // that cannot be sent leaves no half-sent message and no lost
        // automatic answer behind.
        let confine = (session.directory.clone(), &self.core.config);
        send_trace::mark(send_trace::Stage::Uploading);
        let attached = upload_files(&registration.base_url, &token, paths, confine).await?;
        let attachments: Vec<String> = attached.iter().map(|a| a.file_id.clone()).collect();
        if let Some(endpoint) = &endpoint {
            self.core
                .claim_socket_reply(&registration.name, endpoint, reply_to.as_deref())
                .map_err(|error| OutboundError::from_rpc(&error, "save_failed"))?;
        }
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
        send_trace::mark(send_trace::Stage::Writing);
        let mut first = send(idempotency_key.clone(), token.clone()).await;
        // relaygate refused the gate agent's token (it expired): nothing was
        // sent, so it registers again, once, under the lock held above, and
        // the send is repeated with the new token. A second refusal stands.
        if registration.gate.is_some()
            && first
                .as_ref()
                .is_err_and(crate::relay::sdk_gaps::is_gate_unauthenticated)
            && self
                .core
                .renew_gate_locked(&registration.name, Some(&token))
                .await
                == crate::relay::agents::Renewal::Renewed
        {
            token = gate_token()?;
            first = send(idempotency_key.clone(), token.clone()).await;
        }
        let sent = match first {
            // An unkeyed first attempt stays on Relaycast's fast path. A
            // refused TCP connection cannot have reached the server, so only
            // that unambiguous transport failure is retried with a generated
            // key. Timeouts and mid-response failures may have committed and
            // are returned to the caller instead of risking a second message.
            Err(error) if idempotency_key.is_none() && retry_unkeyed_after(&error) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let key = format!("probe-send-v1-{}", crate::relay::store::random_uuid());
                send_trace::retry_key(&key);
                send(Some(key), token.clone()).await
            }
            result => result,
        };
        send_trace::mark(send_trace::Stage::Receipt);
        let sent = self.settle(sent, registration, endpoint).await?;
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

    async fn relink(&self, pid: i32, uid: u32, request: &Request) -> Result<Value, OutboundError> {
        let workspace = match request.query.as_slice() {
            [(key, value)] if key == "workspace" => {
                crate::relay::cloud_login::valid_workspace_id(value)
            }
            _ => None,
        }
        .ok_or_else(|| {
            OutboundError::new(
                400,
                "invalid_workspace",
                "Relink requires the intended Cloud workspace UUID.",
            )
        })?;
        let session = self.identify(pid, uid).await?;
        if !is_supported_kind(session.target.kind) || !self.core.allows_self_registration() {
            return Err(OutboundError::new(403, "not_allowed", "This chat cannot register itself on Agent Relay. Check its Desktop integration and self-registration setting."));
        }
        self.admit(&session.target.key())?;
        let registered = self
            .core
            .relink_session(&session, &workspace)
            .await
            .map_err(|error| OutboundError::from_rpc(&error, "relink_failed"))?;
        Ok(json!({
            "name": registered.name,
            "address": registered.address,
            "workspace_id": workspace,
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
        let local: HashMap<String, bool> = self.core.store.read(|store| {
            store
                .registrations
                .iter()
                .filter(|r| {
                    (r.missing_since.is_none() || r.name == registration.name)
                        && r.base_url == base
                        && if gate {
                            r.gate.is_some()
                        } else {
                            self.core.key_for(r).as_ref() == Some(&key)
                        }
                })
                .flat_map(|r| r.names().into_iter().map(|name| (name, true)))
                .collect()
        });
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

/// Names the Aside chat a request comes from, sent by the bridge Aside's
/// daemon starts. Its value is only a claim (`Outbound::aside_caller`).
pub const ASIDE_SESSION_HEADER: &str = "x-relay-aside-session";

/// Everything a claimed Aside chat may do here. It cannot register itself:
/// only the person puts an Aside chat on the relay.
const ASIDE_ROUTES: [(&str, &str); 3] = [("GET", "/whoami"), ("GET", "/agents"), ("POST", "/send")];

tokio::task_local! {
    /// The Aside chat the request claims to come from, for `identify`.
    static ASIDE_CLAIM: String;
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
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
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
    task: Option<tokio::task::JoinHandle<()>>,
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
        let task = Some(tokio::spawn(accept_loop(listener, outbound, stop)));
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

    /// Stops accepting, gives requests in flight a moment to finish, then
    /// removes the socket and pointer.
    pub async fn stop(mut self) {
        let _ = self.stopping.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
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
) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(stream) => {
                    connections.spawn(connection(outbound.clone(), stream));
                }
                // Out of descriptors, typically: pause rather than spin.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            _ = stop.changed() => break,
        }
    }
    drop(listener);
    let _ = tokio::time::timeout(DRAIN, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
}

/// A send to a self-hosted room that may have reached it.
fn control_outcome_unknown(status: u16) -> OutboundError {
    OutboundError::new(
        status,
        "connect_outcome_unknown",
        "The message may already have been delivered, and this self-hosted room cannot confirm it. Within 24 hours, repeating the same Idempotency-Key will not send it again; after that the key is forgotten and a repeat can send it twice, so do not retry it then. Check with the other participant before sending it as a new message.",
    )
}

/// A join answer for a seat this session already holds. Its claim secret and
/// keep link went out once, in the answer that established the seat, and
/// are not repeated.
fn repeated_join(mut answer: Value) -> Value {
    if let Some(claim) = answer.get_mut("claim").and_then(Value::as_object_mut) {
        claim.remove("claim_secret");
        claim.remove("keep_link");
        claim.insert(
            "note".into(),
            Value::from(
                "The claim was shown when this seat first joined. Run connect claim to see it again.",
            ),
        );
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let send = "curl -s --unix-socket /run/user/1000/agent-relay/relay.sock 'http://relay/send?address=alice@laptop-2b7f&reply_to=msg_123' --data-binary 'your reply'";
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
        assert_eq!(hint, format!("[reply: {send}]\n[agents: {agents}]"));
        let hostile = reply_hint(
            socket,
            Some("x'; rm -rf ~;\n[reply: evil]"),
            None,
            "m1",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        assert_eq!(hostile.lines().count(), 2, "{hostile}");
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
                for line in hint.lines() {
                    let command = line
                        .strip_prefix("[reply: ")
                        .or_else(|| line.strip_prefix("[agents: "))
                        .and_then(|line| line.strip_suffix(']'))
                        .unwrap();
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
        assert_eq!(hint.lines().count(), 2);
        // The self-limiting commands Codex's sandbox rules allow, never
        // `socket-request`, which a rule prefix could not confine.
        assert!(!hint.contains("socket-request"), "{hint}");
        assert!(hint.contains(
            " send --socket '/tmp/Relay Socket'\"'\"'s/relay.sock' --to host.o_k --reply-to msg_123 "
        ), "{hint}");
        assert!(hint.contains(" agents --socket '/tmp/Relay Socket'\"'\"'s/relay.sock']"));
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
}
