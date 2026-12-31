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

use crate::relay::daemon::Core;
use crate::relay::peer::current_uid;
use crate::relay::setup::{DirectDelivery, Setup};
use crate::relay::store::SessionKind;
use crate::relay::transport::{CoreListener, CoreStream};
use fs2::FileExt;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod aside;
mod caller;
pub(crate) use caller::WAIT as CALLER_CONTEST_WAIT;
pub mod channels;
mod connect_control;
mod connect_join;
mod connect_messaging;
mod connect_routes;
mod connect_send;
mod credential_lease;
mod delegation;
pub(crate) use delegation::identity as delegation_identity;
mod error;
pub(crate) mod fetch;
mod hints;
mod hooks;
mod http;
mod identity;
mod input;
mod mobile_handoff;
mod mobile_handoff_permission;
mod mobile_handoff_result;
mod native_dispatch;
pub use native_dispatch::VerifiedNativeSend;
pub(crate) mod owner_question;
mod question;
mod registration;
mod roster;
mod router;
mod send;
mod send_files;
mod send_reply;
mod send_token;
pub(crate) mod send_trace;
mod session_routes;
mod settings;
mod socket;
mod socket_path;
pub use aside::ASIDE_SESSION_HEADER;
pub(crate) use caller::caller_session;
pub use error::OutboundError;
pub use hints::shell_quote;
pub(crate) use hints::{
    curl_hint, probe_session_command, probe_socket_command, probe_socket_command_with_body,
    query_encode,
};
pub use hints::{fetch_hint, reply_hint, reply_hint_with_token};
pub use http::payload;
pub(crate) use send_token::with_send_token;
pub use session_routes::SESSION_ROUTES;
#[cfg(test)]
use socket::http_response;
use socket::{
    accept_loop, answers, owned_socket, private_directory, read_request, remove_pointer,
    remove_socket, write_error, write_pointer, write_response, Identity,
};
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
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .path
            .clone()
    }

    fn set(&self, path: Option<PathBuf>) {
        let mut serving = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        serving.path = path;
        if serving.path.is_none() {
            serving.pointer = None;
        }
    }

    fn start(&self, path: &Path, pointer: &Path, identity: Option<Identity>) {
        let mut serving = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        serving.path = Some(path.to_path_buf());
        serving.pointer = Some((pointer.to_path_buf(), identity));
    }

    fn pointer_identity(&self) -> Option<Identity> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        let mut serving = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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

/// A refused connection is known to have failed before Relaycast received the
/// request. Other HTTP transport errors are ambiguous and must not turn an
/// unkeyed mutation into a possible second message.
fn retry_unkeyed_after(error: &relaycast::RelayError) -> bool {
    matches!(error, relaycast::RelayError::Http(source) if source.is_connect())
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The routes' rules, apart from the socket, so they are tested without
/// one: caller identification, admission, rate limits and the roster cache.
pub struct Outbound {
    pub core: Arc<Core>,
    setup: Arc<Setup>,
    uid: u32,
    clock: Clock,
    sent: Mutex<HashMap<String, VecDeque<Instant>>>,
    rosters: Arc<Mutex<roster::Rosters>>,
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

    pub(crate) fn setup(&self) -> &Arc<Setup> {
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
            return self.aside_route(pid, uid, request, claimed).await;
        }
        // Boxed: every route's state lives on the heap, so a caller (a
        // connection task, a test driving many requests) holds only a
        // pointer instead of the largest route's whole state machine.
        Box::pin(self.route(pid, uid, request)).await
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::client;
    use crate::relay::links::Endpoint;
    use crate::relay::protocol::{ErrorKind, RpcError};
    use crate::relay::workspace::Secret;
    use serde_json::json;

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
        let router = include_str!("outbound/router.rs");
        let mut served = Vec::new();
        for name in [
            "route",
            "route_messaging",
            "route_session_and_hooks",
            "route_setup",
        ] {
            served.extend(routed(router, name));
        }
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
