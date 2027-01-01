//! `agent-relay-node call`: one request to a running core, for
//! scripts and support. It speaks the same bridge as the apps.

use crate::relay::daemon::SafeError;
use crate::relay::delivery::policy::relayfile_glob;
use crate::relay::files::FETCH_TIMEOUT;
use crate::relay::integrations::CONNECT_WAIT;
use crate::relay::outbound::Build;
use crate::relay::paths::{self, CorePaths};
use crate::relay::peer::current_uid;
use crate::relay::protocol::{Response, BRIDGE_VERSION, MAX_REPLY_BYTES};
use crate::relay::transport::BlockingCoreStream;
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

mod hooks;
mod provider_hooks;
mod socket_request;

pub use hooks::{
    claude_question_hook, claude_session_hook, claude_stop_hook, codex_stop_hook,
    session_hook_socket,
};
#[cfg(test)]
use hooks::{codex_hook_answer, write_codex_hook_answer};
#[cfg(test)]
pub(crate) use hooks::{hook_start_margin, session_start_timeout, CODEX_HOOK_WRITE_FAILED};
pub(crate) use hooks::{QUESTION_HOOK_WAIT, SESSION_START_TIMEOUT};
pub use provider_hooks::{cursor_hook, devin_hook};
pub use socket_request::socket_request;
#[cfg(test)]
use socket_request::socket_request_allowed;

/// Sends `hello` then `method` with `params`, and returns the result.
pub fn call(
    socket: Option<&Path>,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let home = paths::home()?;
    let paths = CorePaths::resolve(socket, |key| std::env::var(key).ok(), &home)
        .map_err(|error| SafeError(error.to_string()))?;
    let stream = BlockingCoreStream::connect(&paths.socket).map_err(|_| {
        SafeError(format!(
            "Agent Relay core is not running at {}.",
            paths.socket.display()
        ))
    })?;
    // The same trust boundary as the daemon's admission: only a daemon run
    // by this user is spoken to.
    if stream.peer_credentials().map(|peer| peer.uid).ok() != Some(current_uid()) {
        return Err(SafeError(format!(
            "{} is not served by your own Agent Relay core.",
            paths.socket.display()
        ))
        .into());
    }
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut request = |id: u64, method: &str, params: Value| -> Result<Value> {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writer.write_all(format!("{line}\n").as_bytes())?;
        loop {
            let mut line = Vec::new();
            (&mut reader)
                .take(MAX_REPLY_BYTES as u64 + 2)
                .read_until(b'\n', &mut line)?;
            if line.is_empty() {
                return Err(SafeError("Agent Relay core closed the connection.".into()).into());
            }
            if line.last() != Some(&b'\n') || line.len() - 1 > MAX_REPLY_BYTES {
                return Err(SafeError("Agent Relay core sent an oversized reply.".into()).into());
            }
            let value: Value = serde_json::from_slice(&line)?;
            // Events can arrive between responses; only this id answers.
            if value.get("id") != Some(&json!(id)) {
                continue;
            }
            let response: Response = serde_json::from_value(value)?;
            return match (response.result, response.error) {
                (Some(result), _) => Ok(result),
                (None, Some(error)) => Err(SafeError(error.message).into()),
                (None, None) => Ok(Value::Null),
            };
        }
    };
    // `daemon.shutdown` needs no handshake, so a stale daemon on another
    // bridge version can still be retired.
    if method != "daemon.shutdown" {
        request(1, "hello", json!({"bridge_version": BRIDGE_VERSION}))?;
    }
    request(2, method, params)
}

/// `read <ref>`: prints a relayed message this session was handed as a
/// pointer, then its note (`message_pointer::read_note`). Like the other
/// session commands (`session_cli`), the session is told from this process,
/// so it reads only its own messages.
/// When Core attests an explicit read, separately acknowledge only after
/// complete output and flush. A failed acknowledgment returns an error even
/// if text was shown. Legacy reads without a ticket keep their print behavior.
pub fn read_message(socket: &Path, message_ref: &str) -> Result<()> {
    read_message_to(socket, message_ref, &mut std::io::stdout().lock())
}

fn read_message_to(socket: &Path, message_ref: &str, output: &mut impl Write) -> Result<()> {
    let (text, framing, ticket) = read_text_with_ticket(socket, message_ref)?;
    show_read(&text, framing, output, || {
        let Some(ticket) = ticket else {
            return Ok(());
        };
        // Ticket stays in the authenticated socket body, never argv/output.
        // A write/flush failure above cannot reach this acknowledgment.
        let body = serde_json::to_vec(&json!({"ref": message_ref, "ticket": ticket}))?;
        let (status, body) =
            socket_response(socket, "POST", "/messages/consume", &body, SOCKET_TIMEOUT)?;
        let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
        if (200..300).contains(&status) && answer["data"]["consume_queued"] == true {
            return Ok(());
        }
        Err(SafeError(
            "Message text was shown, but its verified consumption could not be saved.".into(),
        )
        .into())
    })
}

fn show_read(
    text: &str,
    framing: crate::relay::message_pointer::Framing,
    output: &mut impl Write,
    acknowledge: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let note = crate::relay::message_pointer::read_note(framing);
    output.write_all(format!("{text}\n\n{note}\n").as_bytes())?;
    output.flush()?;
    acknowledge()
}

/// The text of message `message_ref` kept for the calling session, and the
/// framing the core proved for it (a peer's when the core names none).
#[cfg(test)]
fn read_text(
    socket: &Path,
    message_ref: &str,
) -> Result<(String, crate::relay::message_pointer::Framing)> {
    read_text_with_ticket(socket, message_ref).map(|(text, framing, _)| (text, framing))
}

fn read_text_with_ticket(
    socket: &Path,
    message_ref: &str,
) -> Result<(
    String,
    crate::relay::message_pointer::Framing,
    Option<String>,
)> {
    let request = crate::relay::session_cli::SessionCommand::Read {
        message_ref: message_ref.to_string(),
    }
    .request()?;
    let (status, body) =
        socket_response(socket, request.method, &request.path, b"", SOCKET_TIMEOUT)?;
    let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
    match answer["data"]["text"].as_str() {
        Some(text) if (200..300).contains(&status) => Ok((
            text.to_string(),
            crate::relay::message_pointer::Framing::parse(answer["data"]["framing"].as_str()),
            answer["data"]["consume_ticket"]
                .as_str()
                .filter(|ticket| {
                    ticket.len() == 64 && ticket.bytes().all(|b| b.is_ascii_hexdigit())
                })
                .map(str::to_owned),
        )),
        _ => Err(SafeError(match answer["error"]["message"].as_str() {
            Some(message) => format!("Agent Relay could not read message {message_ref}: {message}"),
            None => format!("Agent Relay could not read message {message_ref} ({status})."),
        })
        .into()),
    }
}

fn socket_request_timeout(path: &str) -> Duration {
    if path.starts_with("/attachments/fetch?file_id=") {
        // The server may use the entire attachment-fetch budget. Leave time
        // for it to serialize the successful response instead of making the
        // recovery command report a client-side timeout first.
        FETCH_TIMEOUT.saturating_add(Duration::from_secs(10))
    } else {
        SOCKET_TIMEOUT
    }
}

/// How long `relay socket` waits for the core to answer. The core bounds its
/// own slow upstreams (a Relaycast roster read waits at most five seconds
/// before serving the last-known roster), so this only trips when the core
/// itself is stuck; it is long enough not to give up on a slow but working
/// answer.
pub const SOCKET_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether an I/O error is a socket read or write timing out. A timed-out
/// read reports `WouldBlock` on macOS and `TimedOut` on Linux.
fn timed_out(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// What to say when the core does not answer in time. It names the route
/// (without its query, which can carry addresses) and says this is not a
/// setup problem, so a caller retries instead of re-running setup.
fn timeout_error(method: &str, path: &str, timeout: Duration) -> SafeError {
    let route = path.split('?').next().unwrap_or(path);
    SafeError(format!(
        "Agent Relay did not answer {method} {route} within {} seconds. \
This is not a setup problem; the core is still running. Try again shortly.",
        timeout.as_secs()
    ))
}

/// What to say when the session socket cannot be reached. A refused
/// connection (`PermissionDenied`) is not a missing core: an agent's sandbox
/// refuses it that way, Codex's whenever a command is not one its Agent
/// Relay rules can read, as is a socket that belongs to another user.
/// Saying "unavailable" there sent agents to report a dead core.
fn connect_error(error: &std::io::Error, method: &str, path: &str, timeout: Duration) -> SafeError {
    if timed_out(error) {
        timeout_error(method, path, timeout)
    } else if error.kind() == std::io::ErrorKind::PermissionDenied {
        SafeError(format!(
            "Access to Agent Relay's session socket was refused; the core may still be running. \
Either the agent's sandbox refused the command, or the socket belongs to another user. In a \
sandbox: {}",
            crate::relay::hosted_mcp::QUOTING_RULE
        ))
    } else {
        SafeError("Agent Relay's session socket is unavailable.".into())
    }
}

/// How long a subscription may take. The core waits up to five minutes for
/// a person to connect the provider in the browser
/// (`integrations::CONNECT_WAIT`), then makes several cloud requests; a
/// shorter wait here would report a failure the core goes on to complete.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(CONNECT_WAIT.as_secs() + 120);

/// The request `subscribe` sends for `pull`, or why it names no pull
/// request. Checked here so a mistyped argument never reaches the socket.
fn pull_subscription(pull: &str) -> Result<Vec<u8>> {
    let pull = pull.trim();
    // Judged on the glob's shape, not on finding "pulls" in it: a whole
    // repository named `pulls`, or owned by `pulls`, is not a pull request.
    let numbered = !pull.starts_with('/')
        && relayfile_glob("github", pull).is_some_and(|glob| {
            matches!(
                glob.split('/').collect::<Vec<_>>()[..],
                ["", "github", "repos", _, _, "pulls", number, "**"]
                    if number.bytes().all(|byte| byte.is_ascii_digit())
            )
        });
    if !numbered {
        return Err(SafeError(
            "Name one pull request as owner/repo#123 or https://github.com/owner/repo/pull/123."
                .into(),
        )
        .into());
    }
    Ok(serde_json::to_vec(
        &json!({"provider": "github", "resource": pull}),
    )?)
}

/// The session socket named by `build`'s pointer file
/// (`outbound::pointer_path`): Agent Relay's `relay-socket`, Agent Relay
/// Dev's `relay-socket.dev` or a profile build's `relay-socket.<id>`. Which
/// build a session belongs to cannot be told from here, so another build's
/// pointer is never tried in its place; when this build's is missing, the
/// error names the build asked for and the builds that are running.
pub fn pointed_socket(home: &Path, build: &Build) -> Result<std::path::PathBuf> {
    let directory = crate::relay::outbound::pointer_directory(home);
    let path = std::fs::read_to_string(directory.join(build.pointer_name()))
        .map_err(|_| SafeError(missing_pointer(&directory, build)))?;
    let path = Path::new(path.trim());
    if !path.is_absolute() {
        return Err(SafeError(format!(
            "{}'s session socket pointer is unreadable.",
            build.describe()
        ))
        .into());
    }
    Ok(path.to_path_buf())
}

fn missing_pointer(directory: &Path, build: &Build) -> String {
    let mut message = format!(
        "{} is not running: its session socket pointer {} is missing.",
        build.describe(),
        build.pointer_name()
    );
    match other_builds_hint(directory, build) {
        Some(others) => {
            message.push(' ');
            message.push_str(&others);
        }
        None => message.push_str(" Start the app or service."),
    }
    message
}

/// The other builds with a pointer in `directory`, and the flag that names
/// each; `None` when `build` is the only one, or none has one.
pub(crate) fn other_builds_hint(directory: &Path, build: &Build) -> Option<String> {
    let mut others: Vec<Build> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Build::of_pointer(entry.file_name().to_str()?))
        .filter(|other| other != build)
        .collect();
    if others.is_empty() {
        return None;
    }
    others.sort_by_key(|other| other.pointer_name());
    let running = others
        .iter()
        .map(|other| format!("{} ({})", other.describe(), other.flag()))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Another build has a pointer: {running}. Pass that build's flag to go through it."
    ))
}

pub fn subscribe(socket: &Path, pull: &str, remove: bool) -> Result<()> {
    let body = pull_subscription(pull)?;
    let method = if remove { "DELETE" } else { "POST" };
    socket_exchange(
        socket,
        method,
        "/integrations/subscribe",
        &body,
        SUBSCRIBE_TIMEOUT,
    )
}

pub(crate) fn socket_exchange(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<()> {
    let (status, response) = socket_response_with(socket, method, path, body, timeout, &[])?;
    std::io::stdout().write_all(&response)?;
    std::io::stdout().write_all(b"\n")?;
    if !(200..300).contains(&status) {
        return Err(SafeError(format!(
            "The session socket refused this request ({status})."
        ))
        .into());
    }
    Ok(())
}

pub fn socket_response(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, Vec<u8>)> {
    socket_response_with(socket, method, path, body, timeout, &[])
}

/// Sends one request to the session socket with additional bounded headers.
/// Callers own validation of header names and values before using this seam.
pub fn socket_response_with_headers(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<(u16, Vec<u8>)> {
    socket_response_with(socket, method, path, body, timeout, headers)
}

fn socket_response_with(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<(u16, Vec<u8>)> {
    socket_response_with_peer(socket, method, path, body, timeout, headers)
        .map(|(status, body, _)| (status, body))
}

/// Returns the peer verified on this exchange for callers that need its PID.
pub(crate) fn socket_response_with_peer(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<(u16, Vec<u8>, crate::relay::peer::PeerCredentials)> {
    socket_exchange_reading(socket, method, path, body, timeout, headers, false)
        .map(|(status, body, peer)| (status, body.to_vec(), peer))
}

/// The longest answer the session socket client reads.
const SOCKET_READ_LIMIT: usize = 4 * 1024 * 1024;

/// One request whose answer may carry a secret (a leased credential): the
/// read buffer is reserved at its full bound up front, so it never moves
/// and leaves an unzeroed copy behind, and the answer is returned in place,
/// zeroed when dropped.
pub(crate) fn socket_response_sensitive(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, zeroize::Zeroizing<Vec<u8>>)> {
    socket_exchange_reading(socket, method, path, body, timeout, &[], true)
        .map(|(status, body, _)| (status, body))
}

fn socket_exchange_reading(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    headers: &[(&str, &str)],
    sensitive: bool,
) -> Result<(
    u16,
    zeroize::Zeroizing<Vec<u8>>,
    crate::relay::peer::PeerCredentials,
)> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| timeout_error(method, path, timeout))?;
    let on_timeout = |error: std::io::Error| -> anyhow::Error {
        if timed_out(&error) {
            timeout_error(method, path, timeout).into()
        } else {
            error.into()
        }
    };
    let mut stream = BlockingCoreStream::connect_until(socket, deadline)
        .map_err(|error| connect_error(&error, method, path, timeout))?;
    let peer = stream
        .peer_credentials()
        .ok()
        .filter(|peer| peer.uid == current_uid())
        .ok_or_else(|| {
            SafeError("The session socket is not served by your own Agent Relay core.".into())
        })?;
    let content_type = if matches!(
        path,
        "/register"
            | "/integrations/subscribe"
            | "/connect/join"
            | "/codex/stop-hook"
            | "/copilot/mcp"
            | "/antigravity/hook"
            | "/settings"
            | "/messages/consume"
    ) {
        "application/json"
    } else {
        "text/plain; charset=utf-8"
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: relay\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n",
        body.len()
    )
    .map_err(on_timeout)?;
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n").map_err(on_timeout)?;
    }
    write!(stream, "Connection: close\r\n\r\n").map_err(on_timeout)?;
    stream.write_all(body).map_err(on_timeout)?;
    // Zeroed when dropped: an answer may carry a leased credential.
    let mut response = zeroize::Zeroizing::new(if sensitive {
        Vec::with_capacity(SOCKET_READ_LIMIT + 1)
    } else {
        Vec::new()
    });
    (&mut stream)
        .take(SOCKET_READ_LIMIT as u64 + 1)
        .read_to_end(&mut response)
        .map_err(on_timeout)?;
    if Instant::now() >= deadline {
        return Err(timeout_error(method, path, timeout).into());
    }
    if response.len() > SOCKET_READ_LIMIT {
        return Err(SafeError("The session socket response was too large.".into()).into());
    }
    let split = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .ok_or_else(|| SafeError("The session socket returned an unreadable response.".into()))?;
    let status = std::str::from_utf8(&response[..split])?
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| SafeError("The session socket returned an unreadable status.".into()))?;
    // In place: the head is drained without reallocating.
    response.drain(..split + 4);
    Ok((status, response, peer))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A Codex worker's send was refused by its sandbox (EPERM) and the probe
    // said the socket was unavailable, so the worker reported a dead core.
    #[test]
    fn a_refused_socket_is_not_reported_as_unavailable() {
        let wait = Duration::from_secs(5);
        let refused = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let text = connect_error(&refused, "POST", "/send?to=a", wait).0;
        assert!(text.starts_with("Access to Agent Relay's session socket was refused"));
        assert!(text.contains("the core may still be running"));
        assert!(text.contains(crate::relay::hosted_mcp::QUOTING_RULE));
        assert!(!text.contains("unavailable"));

        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::ConnectionRefused,
        ] {
            let text = connect_error(&kind.into(), "POST", "/send", wait).0;
            assert_eq!(
                text, "Agent Relay's session socket is unavailable.",
                "{kind:?}"
            );
        }
        let late = connect_error(
            &std::io::ErrorKind::TimedOut.into(),
            "POST",
            "/send?to=a",
            wait,
        )
        .0;
        assert!(late.starts_with("Agent Relay did not answer POST /send within 5 seconds."));
    }

    /// Codex's question hook with no core to reach prints `{}`, which Codex
    /// takes as allow: the question shows in its dialog, never lost.
    #[test]
    fn the_codex_question_hook_lets_the_dialog_show_when_the_core_is_unreachable() {
        let fixture: Value = serde_json::from_str(include_str!(
            "fixtures/questions/codex-0.154-pre-tool-use-request-user-input.json"
        ))
        .unwrap();
        let input = serde_json::to_vec(&fixture["input"]).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("no-core.sock");
        let not_a_socket = temp.path().join("plain-file.sock");
        std::fs::write(&not_a_socket, b"").unwrap();
        for socket in [&missing, &not_a_socket] {
            let (answer, receipt) = codex_hook_answer(
                &input,
                Some(socket),
                &Build::Production,
                SESSION_START_TIMEOUT,
            );
            assert_eq!(answer, json!({}), "{}", socket.display());
            assert!(receipt.is_none());
        }
        let (answer, _) = codex_hook_answer(
            b"not json",
            Some(&missing),
            &Build::Production,
            SESSION_START_TIMEOUT,
        );
        assert_eq!(answer, json!({}));
    }

    /// Failed writes/flushes must leave startup fallback available.
    #[test]
    fn codex_startup_ack_follows_successful_output_flush() {
        struct Output {
            bytes: Vec<u8>,
            fail_write: bool,
            fail_flush: bool,
        }
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.fail_write {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_flush {
                    Err(std::io::ErrorKind::BrokenPipe.into())
                } else {
                    Ok(())
                }
            }
        }
        for (fail_write, fail_flush) in [(false, false), (true, false), (false, true)] {
            let mut output = Output {
                bytes: Vec::new(),
                fail_write,
                fail_flush,
            };
            let mut acknowledged = false;
            let result =
                write_codex_hook_answer(&mut output, &json!({"hookSpecificOutput":{}}), || {
                    acknowledged = true
                });
            assert_eq!(result.is_ok(), !fail_write && !fail_flush);
            assert_eq!(acknowledged, result.is_ok());
            // cs#30: a hook whose output is gone says so, not "check your
            // connection" (`cli::main`'s generic line).
            if let Err(error) = result {
                assert_eq!(
                    error.downcast_ref::<SafeError>().unwrap().0,
                    CODEX_HOOK_WRITE_FAILED
                );
            }
        }
        assert_eq!(
            CODEX_HOOK_WRITE_FAILED,
            "Agent Relay hook could not write its answer to Codex (the hook was stopped or its \
             output closed)."
        );
    }

    /// cs#30: the whole SessionStart hook run stays within Codex's limit for
    /// it, with room for `cmd.exe` and the process start on Windows; other
    /// platforms keep their eight seconds.
    #[test]
    fn the_session_start_wait_stays_within_codex_hook_limit() {
        let limit = Duration::from_secs(crate::relay::codex::stop_hook::HOOK_TIMEOUT_SECS);
        for windows in [true, false] {
            let wait = session_start_timeout(windows);
            assert!(!wait.is_zero(), "windows={windows}");
            assert!(
                wait + hook_start_margin(windows) <= limit,
                "windows={windows}"
            );
        }
        assert!(hook_start_margin(true) >= Duration::from_secs(4));
        assert_eq!(session_start_timeout(true), Duration::from_secs(6));
        assert_eq!(session_start_timeout(false), Duration::from_secs(8));
        assert_eq!(SESSION_START_TIMEOUT, session_start_timeout(cfg!(windows)));
    }

    /// cs#30: a core that does not answer a SessionStart within the wait
    /// gets `{}` printed, and the hook succeeds (exit 0), so Codex goes on.
    #[test]
    fn a_session_start_past_its_wait_prints_an_empty_answer() {
        let (_directory, socket, held) = serve_once(|stream| async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(stream);
        });
        let input = serde_json::to_vec(
            &json!({"session_id": "019a0000-0000-7000-8000-000000000001",
            "hook_event_name": "SessionStart", "source": "compact", "cwd": "/w"}),
        )
        .unwrap();
        let started = Instant::now();
        let (answer, receipt) = codex_hook_answer(
            &input,
            Some(&socket),
            &Build::Production,
            Duration::from_millis(200),
        );
        assert!(started.elapsed() < Duration::from_millis(1500));
        assert_eq!(answer, json!({}));
        assert!(receipt.is_none());
        let mut output = Vec::new();
        write_codex_hook_answer(&mut output, &answer, || {}).unwrap();
        assert_eq!(output, b"{}\n");
        held.join().unwrap();
    }

    /// A SessionStart names its source to the core, which restores the
    /// reply guidance after a compaction; other events send no source.
    #[test]
    fn the_session_start_source_reaches_the_core() {
        for (event, source) in [("SessionStart", Some("compact")), ("Stop", None)] {
            let (_directory, socket, served) = serve_once(|stream| async move {
                let (read, mut write) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body)
                    .await
                    .unwrap();
                let answer = br#"{"ok":true,"data":{}}"#;
                write
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                            answer.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                write.write_all(answer).await.unwrap();
                serde_json::from_slice::<Value>(&body).unwrap()
            });
            let input = serde_json::to_vec(
                &json!({"session_id": "019a0000-0000-7000-8000-000000000001",
                "hook_event_name": event, "source": "compact"}),
            )
            .unwrap();
            let (answer, _) = codex_hook_answer(
                &input,
                Some(&socket),
                &Build::Production,
                Duration::from_secs(5),
            );
            assert_eq!(answer, json!({}));
            let sent = served.join().unwrap();
            assert_eq!(sent["hook_event_name"], event);
            assert_eq!(sent["source"].as_str(), source, "{event}");
        }
    }

    use crate::relay::transport::{CoreListener, CoreStream};
    use std::future::Future;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    /// Serves one connection at a fresh socket, on a runtime of its own in a
    /// thread, as `serve` decides.
    fn serve_once<F, Fut, T>(
        serve: F,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::thread::JoinHandle<T>,
    )
    where
        F: FnOnce(CoreStream) -> Fut + Send + 'static,
        Fut: Future<Output = T>,
        T: Send + 'static,
    {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("s.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut listener = {
            let _entered = runtime.enter();
            CoreListener::bind(&socket).unwrap()
        };
        let served = std::thread::spawn(move || {
            runtime.block_on(async move {
                let stream = listener.accept().await.unwrap();
                serve(stream).await
            })
        });
        (directory, socket, served)
    }

    #[test]
    fn native_copilot_transport_posts_json() {
        let (_directory, socket, served) = serve_once(|mut stream| async move {
            use tokio::io::AsyncReadExt;
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                assert!(head.len() < 4096);
                head.push(stream.read_u8().await.unwrap());
            }
            let mut body = [0; 2];
            stream.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"{}");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            String::from_utf8(head).unwrap()
        });
        let (status, _) = socket_response(
            &socket,
            "POST",
            "/copilot/mcp",
            b"{}",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(status, 200);
        let head = served.join().unwrap();
        assert!(head.starts_with("POST /copilot/mcp HTTP/1.1\r\n"));
        assert!(head.contains("\r\nContent-Type: application/json\r\n"));
    }

    #[test]
    fn a_trickling_response_cannot_renew_the_whole_request_deadline() {
        let (_directory, socket, served) = serve_once(|stream| async move {
            let (read, mut write) = stream.into_split();
            let mut reader = tokio::io::BufReader::new(read);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            for byte in b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}" {
                tokio::time::sleep(Duration::from_millis(25)).await;
                if write.write_all(&[*byte]).await.is_err() {
                    break;
                }
            }
        });
        let error = socket_response(
            &socket,
            "POST",
            "/copilot/hook",
            b"",
            Duration::from_millis(150),
        )
        .unwrap_err();
        assert!(error
            .downcast_ref::<SafeError>()
            .unwrap()
            .0
            .contains("POST /copilot/hook"));
        served.join().unwrap();
    }

    #[test]
    fn an_expired_session_deadline_never_attempts_connection_setup() {
        let error = match BlockingCoreStream::connect_until(Path::new("/unused"), Instant::now()) {
            Ok(_) => panic!("an expired deadline connected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_silent_core_times_out_as_a_named_route_not_a_setup_failure() {
        // Accept and hold the connection without ever answering.
        let (_directory, socket, held) = serve_once(|stream| async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            drop(stream);
        });
        let error = socket_response(
            &socket,
            "GET",
            "/agents?address=alice",
            b"",
            Duration::from_millis(200),
        )
        .unwrap_err();
        let safe = error
            .downcast_ref::<SafeError>()
            .expect("a timeout is reported as a SafeError");
        assert!(safe.0.contains("GET /agents"), "{}", safe.0);
        assert!(
            !safe.0.contains("alice"),
            "the query is not echoed: {}",
            safe.0
        );
        assert!(safe.0.contains("not a setup problem"), "{}", safe.0);
        held.join().unwrap();
    }

    /// A socket that answers one request with `status` and `body`, and
    /// hands back the request line it read.
    fn answer_once(
        status: u16,
        body: &str,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::thread::JoinHandle<String>,
    ) {
        let body = body.to_string();
        serve_once(move |stream| async move {
            let (read, mut write) = stream.into_split();
            let mut request = String::new();
            let mut reader = tokio::io::BufReader::new(read);
            reader.read_line(&mut request).await.unwrap();
            // Closing a Unix socket with unread request bytes can reset the
            // client's connection instead of delivering this fixture's error.
            loop {
                let mut header = String::new();
                assert_ne!(reader.read_line(&mut header).await.unwrap(), 0);
                if header == "\r\n" {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            write.write_all(response.as_bytes()).await.unwrap();
            request
        })
    }

    #[test]
    fn relay_read_prints_the_kept_message_or_says_why_not() {
        let text = "[via Agent Relay — from @alice · ref 0123456789ab]\n\nCheck CI.";
        let ok =
            json!({"ok": true, "data": {"message_id": "m1", "ref": "0123456789ab", "text": text}});
        let (_dir, socket, served) = answer_once(200, &ok.to_string());
        // A core that names no framing gives a peer's.
        assert_eq!(
            read_text(&socket, "0123456789ab").unwrap(),
            (
                text.to_string(),
                crate::relay::message_pointer::Framing::Peer
            )
        );
        assert!(served
            .join()
            .unwrap()
            .starts_with("GET /messages?ref=0123456789ab "));
        let owner = json!({"ok": true, "data": {"message_id": "m1", "ref": "0123456789ab",
            "text": text, "framing": "owner"}});
        let (_dir, socket, served) = answer_once(200, &owner.to_string());
        assert_eq!(
            read_text(&socket, "0123456789ab").unwrap().1,
            crate::relay::message_pointer::Framing::Owner
        );
        served.join().unwrap();

        let missing = json!({"ok": false, "error": {"code": "message_not_found",
            "message": "No message 0123456789ab was kept for this session, or it expired."}});
        let (_dir, socket, served) = answer_once(404, &missing.to_string());
        let error = read_text(&socket, "0123456789ab").unwrap_err();
        let safe = error.downcast_ref::<SafeError>().unwrap();
        assert!(safe.0.contains("was kept for this session"), "{}", safe.0);
        served.join().unwrap();

        let error = read_text(Path::new("/unused"), "../etc").unwrap_err();
        assert!(error
            .downcast_ref::<SafeError>()
            .unwrap()
            .0
            .contains("12-character ref"));
    }

    #[test]
    fn native_read_acknowledges_only_after_complete_successful_output_and_flush() {
        use crate::relay::message_pointer::Framing;
        struct Sink {
            fail_write: bool,
            fail_flush: bool,
            flushed: std::rc::Rc<std::cell::Cell<bool>>,
        }
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.fail_write {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_flush {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                self.flushed.set(true);
                Ok(())
            }
        }
        for (fail_write, fail_flush) in [(true, false), (false, true), (false, false)] {
            let flushed = std::rc::Rc::new(std::cell::Cell::new(false));
            let acknowledged = std::cell::Cell::new(false);
            let mut output = Sink {
                fail_write,
                fail_flush,
                flushed: flushed.clone(),
            };
            let result = show_read("complete message", Framing::Peer, &mut output, || {
                assert!(flushed.get());
                acknowledged.set(true);
                Ok(())
            });
            assert_eq!(result.is_ok(), !fail_write && !fail_flush);
            assert_eq!(acknowledged.get(), result.is_ok());
        }
    }

    async fn read_protocol(
        mut listener: CoreListener,
        replies: Vec<(u16, Value)>,
    ) -> Vec<(String, Vec<u8>)> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let mut requests = Vec::new();
        for (status, reply) in replies {
            let stream = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = tokio::io::BufReader::new(read);
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(read.read_line(&mut line).await.unwrap() > 0);
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length];
            read.read_exact(&mut body).await.unwrap();
            requests.push((head, body));
            let response = reply.to_string();
            let header = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len(),
            );
            write.write_all(header.as_bytes()).await.unwrap();
            write.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    }

    fn read_round_trip(
        ticket: Option<String>,
        ack_status: u16,
        ack_reply: Value,
    ) -> (Result<(), String>, String, Vec<(String, Vec<u8>)>) {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("s.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _entered = runtime.enter();
            CoreListener::bind(&socket).unwrap()
        };
        let mut data = json!({"text": "synthetic whole message", "framing": "peer"});
        let mut replies = Vec::new();
        if let Some(ticket) = ticket {
            data["consume_ticket"] = json!(ticket);
            replies.push((ack_status, ack_reply));
        }
        replies.insert(0, (200, json!({"ok": true, "data": data})));
        let served = std::thread::spawn(move || runtime.block_on(read_protocol(listener, replies)));
        let mut output = Vec::new();
        let result = read_message_to(&socket, "0123456789ab", &mut output)
            .map_err(|error| error.to_string());
        (
            result,
            String::from_utf8(output).unwrap(),
            served.join().unwrap(),
        )
    }

    #[test]
    fn native_read_helper_round_trip_keeps_ticket_out_of_output_and_posts_json() {
        let ticket = "b".repeat(64);
        let (result, output, requests) = read_round_trip(
            Some(ticket.clone()),
            200,
            json!({"ok": true, "data": {"consume_queued": true}}),
        );
        result.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].0.starts_with("GET /messages?ref=0123456789ab "));
        assert!(requests[1].0.starts_with("POST /messages/consume "));
        assert!(requests[1]
            .0
            .contains("\r\nContent-Type: application/json\r\n"));
        assert_eq!(
            serde_json::from_slice::<Value>(&requests[1].1).unwrap(),
            json!({"ref": "0123456789ab", "ticket": ticket})
        );
        assert!(output.starts_with("synthetic whole message\n\n"));
        assert!(!output.contains(&ticket));
    }

    #[test]
    fn native_read_helper_keeps_legacy_reads_and_reports_failed_admission() {
        let (result, output, requests) = read_round_trip(None, 200, Value::Null);
        result.unwrap();
        assert!(output.starts_with("synthetic whole message\n\n"));
        assert_eq!(requests.len(), 1, "no consume POST without a ticket");
        for (status, response) in [
            (
                409,
                json!({"ok": false, "error": {"code": "consume_unverified"}}),
            ),
            (
                503,
                json!({"ok": false, "error": {"code": "consume_save_unavailable"}}),
            ),
            (200, json!({"ok": true, "data": {}})),
        ] {
            let (result, output, requests) =
                read_round_trip(Some("b".repeat(64)), status, response);
            assert!(result.unwrap_err().contains("could not be saved"));
            assert!(output.starts_with("synthetic whole message\n\n"));
            assert_eq!(requests.len(), 2);
        }
    }

    #[test]
    fn the_socket_client_waits_longer_than_the_core_bounds_its_upstreams() {
        assert!(SOCKET_TIMEOUT >= Duration::from_secs(60));
    }

    #[test]
    fn socket_client_allows_only_named_session_routes() {
        for (method, path) in [
            ("POST", "/send"),
            ("POST", "/send?address=alice"),
            ("POST", "/attachments/fetch?file_id=file_1"),
            ("POST", "/connect/send"),
            ("POST", "/connect/send?to=alice"),
            ("POST", "/register"),
            ("DELETE", "/register"),
            ("POST", "/connect/leave"),
            ("POST", "/integrations/subscribe"),
            ("DELETE", "/integrations/subscribe"),
            ("POST", "/setup/sign-in"),
            ("POST", "/setup/sharing"),
            ("POST", "/setup/auto-activate"),
            ("POST", "/setup/direct-delivery"),
            ("POST", "/webhooks"),
            ("DELETE", "/webhooks"),
            ("GET", "/agents"),
            ("GET", "/setup/status"),
            ("GET", "/whoami"),
            ("GET", "/connect/status"),
            ("GET", "/messages?ref=0123456789ab"),
            ("GET", "/messages?sent_message_id=message_123"),
            ("GET", "/settings"),
            ("PATCH", "/settings"),
            ("POST", "/channels/subscribe?channel=swarm"),
            ("DELETE", "/channels/subscribe?channel=swarm"),
            ("POST", "/channels"),
            ("POST", "/channels?channel=swarm"),
            ("POST", "/channels?channel=swarm&topic=Release%20work"),
        ] {
            assert!(socket_request_allowed(method, path), "{method} {path}");
        }
        for (method, path) in [
            ("GET", "/setup/sign-in"),
            ("GET", "/setup/sharing"),
            ("POST", "/setup/sign-in?extra=1"),
            ("POST", "/setup/status"),
            ("GET", "/webhooks"),
            ("PATCH", "/webhooks"),
            ("POST", "/attachments/fetch"),
            ("GET", "/messages"),
            ("GET", "/messages?sent_message_id=.."),
            (
                "GET",
                "/messages?sent_message_id=message_123&ref=0123456789ab",
            ),
            ("POST", "/messages?sent_message_id=message_123"),
            ("POST", "/messages?ref=0123456789ab"),
            ("POST", "/connect/join"),
            ("POST", "/whoami"),
            ("DELETE", "/connect/leave"),
            ("GET", "/setup/status?extra=1"),
            ("POST", "/integrations/subscribe?extra=1"),
            ("GET", "/agents\r\nInjected: yes"),
            ("post", "/register"),
            ("PATCH", "/settings?extra=1"),
            ("PATCH", "/register"),
            ("PUT", "/settings"),
            ("POST", "/channels/subscribe"),
            ("GET", "/channels/subscribe?channel=swarm"),
            ("GET", "/channels"),
            ("DELETE", "/channels"),
            ("DELETE", "/channels?channel=swarm"),
            ("POST", "/channels?extra=1"),
            ("POST", "/channels/swarm"),
            ("POST", "/channels?channel=a b"),
        ] {
            assert!(!socket_request_allowed(method, path), "{method} {path}");
        }
        let error =
            socket_request(Path::new("/unused"), "GET", "/setup/sign-in", None).unwrap_err();
        assert!(error
            .to_string()
            .contains("Unsupported relay socket request"));
    }

    #[test]
    fn attachment_fetch_outlives_the_servers_fetch_budget() {
        assert!(socket_request_timeout("/attachments/fetch?file_id=file_1") > FETCH_TIMEOUT);
        assert_eq!(socket_request_timeout("/send?to=alice"), SOCKET_TIMEOUT);
    }

    #[test]
    fn subscribe_sends_only_one_named_pull_request() {
        for pull in [
            "acme/api#42",
            " acme/api#42 ",
            "https://github.com/acme/api/pull/42",
            "https://github.com/acme/api/pull/42/files",
        ] {
            let body: Value = serde_json::from_slice(&pull_subscription(pull).unwrap()).unwrap();
            assert_eq!(
                body,
                json!({"provider": "github", "resource": pull.trim()}),
                "{pull}"
            );
        }
        // A whole repository, another provider's tree, a raw glob and an
        // address elsewhere are refused before any socket is opened.
        for bad in [
            "",
            "acme/api",
            "acme/api#",
            "42",
            "pulls/api",
            "acme/pulls",
            "pulls/pulls",
            "https://github.com/acme/pulls",
            "/github/repos/acme/api/pulls/42/**",
            "/github/repos/acme/api/**",
            "https://example.com/acme/api/pull/42",
            "https://github.com/acme/api/issues/42",
            "acme/api#42\",\"to\":\"@other",
        ] {
            let error = pull_subscription(bad).unwrap_err().to_string();
            assert!(error.contains("owner/repo#123"), "{bad}: {error}");
            let error = subscribe(Path::new("/unused"), bad, false).unwrap_err();
            assert!(error.to_string().contains("owner/repo#123"), "{bad}");
        }
    }

    #[test]
    fn subscribe_accepts_a_pull_request_of_a_repository_named_pulls() {
        for pull in [
            "pulls/api#7",
            "acme/pulls#7",
            "https://github.com/pulls/pulls/pull/7",
        ] {
            assert!(pull_subscription(pull).is_ok(), "{pull}");
        }
    }

    #[test]
    fn subscribe_waits_longer_than_the_core_waits_for_a_provider() {
        assert!(SUBSCRIBE_TIMEOUT > CONNECT_WAIT + Duration::from_secs(60));
    }

    #[test]
    fn subscribe_finds_the_socket_through_its_own_builds_pointer() {
        let home = tempfile::tempdir().unwrap();
        let production = Build::Production;
        let development = Build::Development;
        let devaws = Build::Profile("devaws".into());
        let missing = pointed_socket(home.path(), &production)
            .unwrap_err()
            .to_string();
        assert_eq!(
            missing,
            "Agent Relay is not running: its session socket pointer relay-socket is missing. Start the app or service."
        );
        let directory = home.path().join(".agentworkforce/desktop");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("relay-socket"), "relative.sock\n").unwrap();
        let relative = pointed_socket(home.path(), &production)
            .unwrap_err()
            .to_string();
        assert_eq!(
            relative,
            "Agent Relay's session socket pointer is unreadable."
        );
        // Absolute on this platform.
        let absolute = |path: &str| {
            if cfg!(windows) {
                format!("C:{path}")
            } else {
                path.to_string()
            }
        };
        let live = absolute("/run/user/1/relay.sock");
        std::fs::write(directory.join("relay-socket"), format!("{live}\n")).unwrap();
        assert_eq!(
            pointed_socket(home.path(), &production).unwrap(),
            Path::new(&live)
        );
        // Another build's pointer is named, never used in its place.
        let other = pointed_socket(home.path(), &development)
            .unwrap_err()
            .to_string();
        assert_eq!(
            other,
            "Agent Relay Dev is not running: its session socket pointer relay-socket.dev is missing. Another build has a pointer: Agent Relay (neither --dev nor --profile). Pass that build's flag to go through it."
        );
        let dev = absolute("/tmp/dev/relay.sock");
        std::fs::write(directory.join("relay-socket.dev"), format!("{dev}\n")).unwrap();
        assert_eq!(
            pointed_socket(home.path(), &development).unwrap(),
            Path::new(&dev)
        );
        let profile = pointed_socket(home.path(), &devaws)
            .unwrap_err()
            .to_string();
        assert!(
            profile.starts_with("the devaws profile build of Agent Relay is not running: its session socket pointer relay-socket.devaws is missing."),
            "{profile}"
        );
        let aws = absolute("/tmp/aws/relay.sock");
        std::fs::write(directory.join("relay-socket.devaws"), format!("{aws}\n")).unwrap();
        assert_eq!(
            pointed_socket(home.path(), &devaws).unwrap(),
            Path::new(&aws)
        );
        // A profile build's pointer never answers for Agent Relay, and the
        // temporary files a write leaves are not builds.
        std::fs::remove_file(directory.join("relay-socket")).unwrap();
        std::fs::write(directory.join(".relay-socket.abc123"), "x").unwrap();
        let other = pointed_socket(home.path(), &production)
            .unwrap_err()
            .to_string();
        assert_eq!(
            other,
            "Agent Relay is not running: its session socket pointer relay-socket is missing. Another build has a pointer: Agent Relay Dev (--dev), the devaws profile build of Agent Relay (--profile=devaws). Pass that build's flag to go through it."
        );
    }
}

pub(crate) mod antigravity_hook;
pub use antigravity_hook::{antigravity_call, antigravity_hook};
mod antigravity_sidecar;
pub use antigravity_sidecar::antigravity_sidecar;
mod copilot_hook;
pub use copilot_hook::copilot_hook;
