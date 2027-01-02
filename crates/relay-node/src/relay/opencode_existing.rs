//! Native delivery to an already-running authenticated OpenCode server.
//!
//! This module deliberately does not discover a TUI by title or inject
//! keystrokes. A binding names one kernel process (PID + start time + UID),
//! one loopback listener, one session, and the session's immutable workspace
//! identity. The process must still be that exact `opencode serve` process and
//! its Basic-auth password is read from that process's environment only after
//! the binding is verified.
//!
//! OpenCode's `prompt_async` response is only an acceptance response. Delivery
//! is complete when the session transcript holds the exact user message, under
//! the deterministic message ID and text sent here; the receipt is
//! `opencode:<that id>`. The turn it starts may run as long as it needs: the
//! answer is read back separately, as the assistant message whose `parentID`
//! is that ID. A durable pending/accepted record prevents a crash, timeout,
//! cancellation, or lost response from becoming a blind resend.
//!
//! The same route also reaches a plain OpenCode TUI through Agent Relay's
//! OpenCode plugin (`relay::opencode`). Such a binding's endpoint is
//! `unix:<runtime>/<pid>.sock`: the process is proven the same way, the
//! socket must sit in a private directory with the exact pinned inode, and
//! every connection checks that the kernel's peer is the bound pid and this
//! user. The plugin needs no password, since only this user can reach it.

mod answers;
mod auth;
mod http;
mod injector;
mod journal;
mod metadata;
mod native;
mod types;
mod v2;

#[cfg(test)]
use auth::exact_process_credentials;
pub use auth::route_authorization;
pub(crate) use auth::{prove_route_authorization, RouteProofFailure};
#[cfg(test)]
use http::parse_http_response;
pub use http::SystemHttp;
#[cfg(unix)]
use http::{
    check_socket_error, classify_connect_error, classify_poll_result, ConnectAction, PollOutcome,
};
pub use injector::OpenCodeInjector;
#[cfg(test)]
use journal::Claim;
use journal::Journal;
pub use metadata::{inspect_session, inspect_session_metadata, SessionMetadata};
pub(crate) use types::credential_reference;
use types::{binding_valid, completion, printable, session_matches, MAX_BODY};
pub use types::{
    transport, Binding, Clock, Failure, HttpResponse, HttpTransport, Outcome, ReplyOutcome,
    Request, SystemClock,
};
pub use v2::{v2_rule, Api, V2Http};

use crate::relay::existing_session::platform::{self, MetadataExt};
#[cfg(test)]
use crate::relay::process::ProcessTable;
use crate::relay::store::random_hex;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::json;
use serde_json::Value;
use std::fs;
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;

/// Connects to a Unix socket within `timeout`: a process that is alive but
/// not accepting (a full backlog) must not hold delivery forever, and the
/// standard library has no connect timeout for Unix sockets.
#[cfg(unix)]
fn connect_unix(path: &Path, timeout: Duration) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let length = (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Owned from here, so every return closes it.
    let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    stream.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + timeout;
    let needs_poll = loop {
        let status = unsafe {
            libc::connect(
                fd,
                &address as *const libc::sockaddr_un as *const libc::sockaddr,
                length,
            )
        };
        if status == 0 {
            break false;
        }
        let error = std::io::Error::last_os_error();
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match classify_connect_error(error, remaining)? {
            ConnectAction::Connected => break false,
            ConnectAction::Retry => continue,
            ConnectAction::Poll => break true,
        }
    };
    if needs_poll {
        // Wait for the connection, the deadline intact across a signal (a
        // child exiting is enough to interrupt `poll`).
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let wait = left.as_millis().min(i32::MAX as u128) as libc::c_int;
            let ready = unsafe { libc::poll(&mut poll, 1, wait) };
            match classify_poll_result(ready, left)? {
                PollOutcome::Ready => break,
                PollOutcome::Retry => continue,
            }
        }
        let mut pending: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let read = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut pending as *mut libc::c_int as *mut libc::c_void,
                &mut size,
            )
        };
        check_socket_error(read, pending)?;
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

// Unix sockets, `pre_exec` and file modes throughout; the OpenCode routes
// are not available on Windows.
#[cfg(test)]
#[cfg(unix)]
mod tests {

    #[test]
    fn a_unix_connect_gives_up_at_its_deadline_and_connects_to_a_listener() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.sock");
        // Nothing listening: refused at once, not after the timeout.
        let started = std::time::Instant::now();
        assert!(connect_unix(&path, Duration::from_secs(5)).is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let stream = connect_unix(&path, Duration::from_secs(1)).unwrap();
        // Blocking again for the request that follows.
        assert!(stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .is_ok());
    }

    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses, SystemProcesses};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeHttp {
        responses: Mutex<VecDeque<Option<HttpResponse>>>,
        calls: Mutex<Vec<(String, String, String, Vec<u8>)>>,
        cancel_after_prompt_acceptance: Mutex<Option<Arc<AtomicBool>>>,
    }

    impl FakeHttp {
        fn push(&self, status: u16, body: impl Into<Vec<u8>>) {
            self.responses.lock().unwrap().push_back(Some(HttpResponse {
                status,
                body: body.into(),
            }));
        }
    }

    impl HttpTransport for FakeHttp {
        fn request(
            &self,
            method: &str,
            url: &str,
            authorization: &str,
            _: &Path,
            body: Option<&[u8]>,
            _: Duration,
        ) -> Option<HttpResponse> {
            self.calls.lock().unwrap().push((
                method.into(),
                url.into(),
                authorization.into(),
                body.unwrap_or_default().to_vec(),
            ));
            let response = self.responses.lock().unwrap().pop_front().flatten();
            if method == "POST"
                && response
                    .as_ref()
                    .is_some_and(|response| response.status == 204)
            {
                if let Some(cancelled) = self.cancel_after_prompt_acceptance.lock().unwrap().take()
                {
                    cancelled.store(true, Ordering::SeqCst);
                }
            }
            response
        }
    }

    include!("opencode_existing/native_tests.rs");

    struct FakeClock(Mutex<Instant>);

    impl FakeClock {
        fn new() -> Self {
            Self(Mutex::new(Instant::now()))
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }

        fn sleep(&self, duration: Duration) {
            *self.0.lock().unwrap() += duration;
        }
    }

    fn table() -> Arc<FakeProcesses> {
        let table = Arc::new(FakeProcesses::default());
        let executable = std::env::current_exe().unwrap();
        table.insert(
            42,
            FakeProcess {
                parent: 1,
                uid: crate::relay::peer::current_uid(),
                start: 777,
                executable: Some(executable),
                arguments: vec![
                    "opencode".into(),
                    "serve".into(),
                    "--hostname".into(),
                    "127.0.0.1".into(),
                    "--port".into(),
                    "4096".into(),
                ],
                environment: [
                    ("OPENCODE_SERVER_USERNAME".into(), "relay".into()),
                    ("OPENCODE_SERVER_PASSWORD".into(), "super-secret".into()),
                    (
                        "AGENT_RELAY_MANAGED_SESSION_MARKER".into(),
                        "probe-marker".into(),
                    ),
                ]
                .into(),
                tcp_listeners: vec![("127.0.0.1".into(), 4096)],
                ..FakeProcess::default()
            },
        );
        table
    }

    fn binding() -> Binding {
        let mut binding = Binding {
            relay_workspace_id: "rw_exact".into(),
            owner_id: "owner-exact".into(),
            session_id: "ses_exact".into(),
            endpoint: "http://127.0.0.1:4096/".into(),
            server_pid: 42,
            server_start: 777,
            server_uid: crate::relay::peer::current_uid(),
            executable: std::env::current_exe().unwrap(),
            directory: PathBuf::from("/work/project"),
            project_id: "prj_exact".into(),
            model_options: Default::default(),
            opencode_workspace_id: Some("wrk_exact".into()),
            api: Default::default(),
            credential_reference: String::new(),
        };
        binding.credential_reference = credential_reference(&binding, "probe-marker");
        binding
    }

    fn request<'a>(binding: &'a Binding, cancelled: &'a AtomicBool) -> Request<'a> {
        Request {
            binding,
            relay_workspace_id: "rw_exact",
            delivery_id: "delivery-1",
            message_id: "relay-message-1",
            text: "please inspect this",
            timeout: Duration::from_secs(2),
            cancelled,
        }
    }

    fn session() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "id": "ses_exact",
            "projectID": "prj_exact",
            "workspaceID": "wrk_exact",
            "directory": "/work/project",
            "time": {"created": 1, "updated": 2}
        }))
        .unwrap()
    }

    fn injector(
        directory: &Path,
        table: Arc<FakeProcesses>,
        http: Arc<FakeHttp>,
    ) -> OpenCodeInjector {
        OpenCodeInjector::new(table, http, Arc::new(FakeClock::new()), directory).unwrap()
    }

    #[test]
    fn old_bindings_keep_defaults_and_prompt_settings_are_part_of_replay_identity() {
        let prior = serde_json::to_value(binding()).unwrap();
        assert!(prior.get("model_options").is_none());
        let mut binding: Binding = serde_json::from_value(prior).unwrap();
        let cancel = AtomicBool::new(false);
        let before = Journal::request_hash(&request(&binding, &cancel));
        binding.model_options.reasoning_effort = Some("low".into());
        assert_ne!(before, Journal::request_hash(&request(&binding, &cancel)));
        binding.model_options.model = Some("missing-provider".into());
        assert!(!OpenCodeInjector::valid_request(&request(
            &binding, &cancel
        )));
    }

    #[test]
    fn exact_prompt_and_parent_receipt_complete_once_without_leaking_basic_secret() {
        let temp = tempfile::tempdir().unwrap();
        let http = Arc::new(FakeHttp::default());
        http.push(200, session());
        http.push(200, br#"{}"#.to_vec());
        http.push(204, Vec::new());
        let cancelled = AtomicBool::new(false);
        let mut binding = binding();
        binding.model_options.model = Some("router/owner/model".into());
        binding.model_options.reasoning_effort = Some("high".into());
        let binding: Binding =
            serde_json::from_value(serde_json::to_value(binding).unwrap()).unwrap();
        let request = request(&binding, &cancelled);
        let user_id = OpenCodeInjector::message_id(&request);
        http.push(
            200,
            serde_json::to_vec(&json!({
                "info": {"id": user_id, "sessionID": "ses_exact", "role": "user"},
                "parts": []
            }))
            .unwrap(),
        );
        http.push(
            200,
            serde_json::to_vec(&json!({
                "info": {"id": user_id, "sessionID": "ses_exact", "role": "user"},
                "parts": [{"type": "text", "text": "please inspect this"}]
            }))
            .unwrap(),
        );
        // Delivered once OpenCode holds the exact message; the turn it starts
        // is not waited for.
        let receipt = Outcome::Completed {
            receipt_id: format!("opencode:{user_id}"),
        };
        let injector = injector(&temp.path().join("journal"), table(), http.clone());
        assert_eq!(injector.inject(&request), receipt);
        assert_eq!(injector.inject(&request), receipt);
        let calls = http.calls.lock().unwrap();
        assert_eq!(calls.len(), 5, "restart/replay must not contact OpenCode");
        let prompt = &calls[2];
        assert_eq!(prompt.0, "POST");
        assert!(prompt.1.ends_with("/session/ses_exact/prompt_async"));
        assert!(!String::from_utf8_lossy(&prompt.3).contains("super-secret"));
        let payload: Value = serde_json::from_slice(&prompt.3).unwrap();
        assert_eq!(
            payload["model"],
            json!({"providerID":"router","modelID":"owner/model"})
        );
        assert_eq!(payload["variant"], "high");
        assert!(prompt.2.starts_with("Basic "));
    }

    #[test]
    fn stale_deterministic_temp_file_cannot_wedge_journal_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let journal = Journal::new(&temp.path().join("journal")).unwrap();
        let cancelled = AtomicBool::new(false);
        let binding = binding();
        let request = request(&binding, &cancelled);
        assert_eq!(journal.claim(&request).unwrap(), Claim::Send);
        let stale = journal.directory.join(format!(
            ".{}.tmp",
            Journal::digest(&[request.delivery_id, "completed", "opencode:assistant"])
        ));
        fs::write(stale, b"stale").unwrap();

        journal
            .replace(&request, "completed", Some("opencode:assistant"))
            .unwrap();
        assert_eq!(
            journal.claim(&request).unwrap(),
            Claim::Completed("opencode:assistant".into())
        );
    }

    #[test]
    fn stale_wrong_workspace_busy_and_wrong_auth_fail_before_prompt() {
        let cases = ["workspace", "stale", "busy", "auth"];
        for case in cases {
            let temp = tempfile::tempdir().unwrap();
            let http = Arc::new(FakeHttp::default());
            let table = table();
            let cancelled = AtomicBool::new(false);
            let mut binding = binding();
            let mut attempt = request(&binding, &cancelled);
            let expected = match case {
                "workspace" => {
                    attempt.relay_workspace_id = "rw_other";
                    Outcome::Refused(Failure::InvalidBinding)
                }
                "stale" => {
                    binding.server_start = 778;
                    attempt = request(&binding, &cancelled);
                    Outcome::Refused(Failure::StaleServer)
                }
                "busy" => {
                    http.push(200, session());
                    http.push(200, br#"{"ses_exact":{"type":"busy"}}"#.to_vec());
                    Outcome::Waiting(Failure::SessionBusy)
                }
                "auth" => {
                    http.push(401, Vec::new());
                    Outcome::Refused(Failure::AuthenticationRefused)
                }
                _ => unreachable!(),
            };
            let injector = injector(&temp.path().join("journal"), table, http.clone());
            assert_eq!(injector.inject(&attempt), expected, "{case}");
            assert!(
                http.calls
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|call| call.0 != "POST"),
                "{case} must not prompt"
            );
        }
    }

    #[test]
    fn timeout_disconnect_and_post_acceptance_cancel_are_in_doubt_and_never_resent() {
        for mode in [
            "timeout",
            "disconnect",
            "rate-limit",
            "server-error",
            "cancel",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let http = Arc::new(FakeHttp::default());
            http.push(200, session());
            http.push(200, br#"{}"#.to_vec());
            let cancelled = Arc::new(AtomicBool::new(false));
            if mode == "disconnect" {
                http.responses.lock().unwrap().push_back(None);
            } else if mode == "rate-limit" {
                http.push(429, Vec::new());
            } else if mode == "server-error" {
                http.push(500, Vec::new());
            } else {
                http.push(204, Vec::new());
                if mode == "cancel" {
                    *http.cancel_after_prompt_acceptance.lock().unwrap() = Some(cancelled.clone());
                } else {
                    for _ in 0..25 {
                        http.push(404, Vec::new());
                    }
                }
            }
            let binding = binding();
            let request = request(&binding, cancelled.as_ref());
            let injector = injector(&temp.path().join("journal"), table(), http.clone());
            let outcome = injector.inject(&request);
            if mode == "cancel" {
                assert_eq!(outcome, Outcome::InDoubt(Failure::CancelledAfterAcceptance));
                let count = http.calls.lock().unwrap().len();
                let posts = http
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| call.0 == "POST")
                    .count();
                assert_eq!(
                    injector.inject(&request),
                    Outcome::InDoubt(Failure::PriorAttemptUncertain)
                );
                assert!(http.calls.lock().unwrap().len() >= count);
                assert_eq!(
                    http.calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|call| call.0 == "POST")
                        .count(),
                    posts
                );
            } else {
                assert!(
                    matches!(outcome, Outcome::InDoubt(_)),
                    "{mode}: {outcome:?}"
                );
                let count = http.calls.lock().unwrap().len();
                let posts = http
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| call.0 == "POST")
                    .count();
                assert_eq!(
                    injector.inject(&request),
                    Outcome::InDoubt(Failure::PriorAttemptUncertain)
                );
                assert!(http.calls.lock().unwrap().len() >= count, "{mode}");
                assert_eq!(
                    http.calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|call| call.0 == "POST")
                        .count(),
                    posts,
                    "{mode}"
                );
            }
        }
    }

    #[test]
    fn accepted_turn_reconciles_by_readback_after_restart_without_resending() {
        let temp = tempfile::tempdir().unwrap();
        let first_http = Arc::new(FakeHttp::default());
        first_http.push(200, session());
        first_http.push(200, br#"{}"#.to_vec());
        first_http.push(204, Vec::new());
        for _ in 0..25 {
            first_http.push(404, Vec::new());
        }
        let cancelled = AtomicBool::new(false);
        let binding = binding();
        let attempt = request(&binding, &cancelled);
        let journal = temp.path().join("journal");
        let first = injector(&journal, table(), first_http.clone());
        assert_eq!(first.inject(&attempt), Outcome::InDoubt(Failure::TimedOut));
        assert_eq!(
            first_http
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.0 == "POST")
                .count(),
            1
        );

        let second_http = Arc::new(FakeHttp::default());
        second_http.push(200, session());
        let user_id = OpenCodeInjector::message_id(&attempt);
        second_http.push(
            200,
            serde_json::to_vec(&json!({
                "info": {"id": user_id, "sessionID": "ses_exact", "role": "user"},
                "parts": [{"type": "text", "text": "please inspect this"}]
            }))
            .unwrap(),
        );
        let restarted = injector(&journal, table(), second_http.clone());
        assert_eq!(
            restarted.inject(&attempt),
            Outcome::Completed {
                receipt_id: format!("opencode:{user_id}")
            }
        );
        assert!(second_http
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|call| call.0 == "GET"));
    }

    #[test]
    fn an_existing_pending_record_or_changed_identity_never_resends() {
        let temp = tempfile::tempdir().unwrap();
        let http = Arc::new(FakeHttp::default());
        http.push(200, session());
        http.push(200, br#"{}"#.to_vec());
        http.responses.lock().unwrap().push_back(None);
        let cancelled = AtomicBool::new(false);
        let binding = binding();
        let request = request(&binding, &cancelled);
        let injector = injector(&temp.path().join("journal"), table(), http.clone());
        assert!(matches!(injector.inject(&request), Outcome::InDoubt(_)));
        let mut changed_binding = binding.clone();
        changed_binding.directory = "/work/other".into();
        let changed = Request {
            binding: &changed_binding,
            ..request
        };
        assert_eq!(
            injector.inject(&changed),
            Outcome::Refused(Failure::SessionMismatch)
        );
        assert!(
            http.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.0 == "POST")
                .count()
                <= 1
        );
    }

    #[test]
    fn user_or_assistant_identity_mismatch_cannot_fabricate_completion() {
        let temp = tempfile::tempdir().unwrap();
        let http = Arc::new(FakeHttp::default());
        http.push(200, session());
        http.push(200, br#"{}"#.to_vec());
        http.push(204, Vec::new());
        http.push(
            200,
            serde_json::to_vec(&json!({
                "info": {"id": "msg_wrong", "sessionID": "ses_exact", "role": "user"},
                "parts": [{"type": "text", "text": "please inspect this"}]
            }))
            .unwrap(),
        );
        let cancelled = AtomicBool::new(false);
        let binding = binding();
        let injector = injector(&temp.path().join("journal"), table(), http);
        assert_eq!(
            injector.inject(&request(&binding, &cancelled)),
            Outcome::InDoubt(Failure::SessionMismatch)
        );

        let unrelated = serde_json::to_vec(&json!([{
            "info": {"id": "msg_assistant", "role": "assistant", "parentID": "msg_other", "finish": "stop"}
        }]))
        .unwrap();
        assert_eq!(completion(&unrelated, "ses_exact", "msg_expected"), None);
    }

    #[test]
    fn finish_string_without_provider_terminal_evidence_is_not_completion() {
        let only_finish = serde_json::to_vec(&json!([{
            "info": {
                "id": "msg_assistant",
                "sessionID": "ses_exact",
                "role": "assistant",
                "parentID": "msg_relay",
                "finish": "stop"
            },
            "parts": []
        }]))
        .unwrap();
        assert_eq!(completion(&only_finish, "ses_exact", "msg_relay"), None);

        let wrong_session = serde_json::to_vec(&json!([{
            "info": {
                "id": "msg_assistant",
                "sessionID": "ses_other",
                "role": "assistant",
                "parentID": "msg_relay",
                "finish": "stop",
                "time": {"created": 1, "completed": 2}
            },
            "parts": [{
                "id": "prt_finish",
                "sessionID": "ses_other",
                "messageID": "msg_assistant",
                "type": "step-finish",
                "reason": "stop"
            }]
        }]))
        .unwrap();
        assert_eq!(completion(&wrong_session, "ses_exact", "msg_relay"), None);

        let tool_then_final = serde_json::to_vec(&json!([
            {
                "info": {
                    "id": "msg_assistant_tool",
                    "sessionID": "ses_exact",
                    "role": "assistant",
                    "parentID": "msg_relay",
                    "finish": "tool-calls",
                    "time": {"created": 1, "completed": 2}
                },
                "parts": [{
                    "id": "prt_finish_tool",
                    "sessionID": "ses_exact",
                    "messageID": "msg_assistant_tool",
                    "type": "step-finish",
                    "reason": "tool-calls"
                }]
            },
            {
                "info": {
                    "id": "msg_assistant_stop_tool",
                    "sessionID": "ses_exact",
                    "role": "assistant",
                    "parentID": "msg_relay",
                    "finish": "stop",
                    "time": {"created": 3, "completed": 4}
                },
                "parts": [
                    {
                        "id": "prt_tool_stop",
                        "sessionID": "ses_exact",
                        "messageID": "msg_assistant_stop_tool",
                        "type": "tool",
                        "tool": "read",
                        "state": {"status": "completed"}
                    },
                    {
                        "id": "prt_finish_stop_tool",
                        "sessionID": "ses_exact",
                        "messageID": "msg_assistant_stop_tool",
                        "type": "step-finish",
                        "reason": "stop"
                    }
                ]
            },
            {
                "info": {
                    "id": "msg_assistant_final",
                    "sessionID": "ses_exact",
                    "role": "assistant",
                    "parentID": "msg_relay",
                    "finish": "stop",
                    "time": {"created": 5, "completed": 6}
                },
                "parts": [{
                    "id": "prt_finish_final",
                    "sessionID": "ses_exact",
                    "messageID": "msg_assistant_final",
                    "type": "step-finish",
                    "reason": "stop"
                }]
            }
        ]))
        .unwrap();
        assert_eq!(
            completion(&tool_then_final, "ses_exact", "msg_relay"),
            Some(Ok("opencode:msg_assistant_final".into()))
        );
    }

    #[test]
    fn endpoint_must_be_exact_loopback_and_match_serve_arguments() {
        let table = table();
        for endpoint in [
            "http://example.com:4096/",
            "http://localhost:4096/",
            "https://127.0.0.1:4096/",
            "http://user:secret@127.0.0.1:4096/",
            "http://127.0.0.1:4097/",
            "http://127.0.0.1:4096/path",
        ] {
            let mut binding = binding();
            binding.endpoint = endpoint.into();
            assert!(
                exact_process_credentials(&*table, &binding).is_err(),
                "{endpoint}"
            );
        }
    }

    #[test]
    fn exact_process_must_own_the_listener_before_authorization_is_sent() {
        let temp = tempfile::tempdir().unwrap();
        let table = table();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&42)
            .unwrap()
            .tcp_listeners
            .clear();
        let http = Arc::new(FakeHttp::default());
        let cancelled = AtomicBool::new(false);
        let binding = binding();
        let injector = injector(&temp.path().join("journal"), table, http.clone());

        assert_eq!(
            injector.inject(&request(&binding, &cancelled)),
            Outcome::Refused(Failure::StaleServer)
        );
        assert!(
            http.calls.lock().unwrap().is_empty(),
            "a listener squatter must never receive the Authorization header"
        );
    }

    const CLAIMED_SERVER: &str = "AGENT_RELAY_TEST_CLAIMED_SERVER";

    /// The body of the claimed server below: this test binary, run as its
    /// own child, waits on stdin. Run normally, it returns at once.
    #[test]
    fn claimed_server_process() {
        if std::env::var_os(CLAIMED_SERVER).is_some() {
            let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
        }
    }

    /// A real process that claims to be `opencode serve` on `listener`'s
    /// port. It owns the listener only when `owns` is set. The process is
    /// this test binary rather than a shell: macOS withholds a platform
    /// binary's environment, and a shell may exec its command, so neither
    /// keeps the exact executable, argv and environment a provider has.
    fn claimed_server(
        listener: std::net::TcpListener,
        owns: bool,
    ) -> (std::process::Child, Binding, SystemProcesses) {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let port = listener.local_addr().unwrap().port();
        let port_text = port.to_string();
        let marker = "real-listener-marker";
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "relay::opencode_existing::tests::claimed_server_process",
                "--",
                "opencode",
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port_text,
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .env(CLAIMED_SERVER, "1")
            .env("AGENT_RELAY_MANAGED_SESSION_MARKER", marker)
            .env("OPENCODE_SERVER_USERNAME", "relay")
            .env("OPENCODE_SERVER_PASSWORD", "secret");
        if owns {
            let descriptor = listener.as_raw_fd();
            // SAFETY: runs after fork and before exec, and calls only the
            // async-signal-safe `fcntl(2)` so the child inherits the listener.
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(descriptor, libc::F_SETFD, 0) == -1 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        let child = command.spawn().unwrap();
        // Only the child can still own the listener from here on.
        drop(listener);
        let table = SystemProcesses::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let process = loop {
            if let Some(process) = table.process(child.id() as i32) {
                if table
                    .environment_var(process.pid, "OPENCODE_SERVER_PASSWORD")
                    .is_some()
                {
                    break process;
                }
            }
            assert!(Instant::now() < deadline, "claimed server did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut binding = Binding {
            relay_workspace_id: "rw_exact".into(),
            owner_id: "owner-exact".into(),
            session_id: "ses_exact".into(),
            endpoint: format!("http://127.0.0.1:{port}/"),
            server_pid: process.pid,
            server_start: process.start,
            server_uid: process.uid,
            executable: table.executable(process.pid).unwrap(),
            directory: std::env::current_dir().unwrap(),
            project_id: "prj_exact".into(),
            model_options: Default::default(),
            api: Default::default(),
            opencode_workspace_id: None,
            credential_reference: String::new(),
        };
        binding.credential_reference = credential_reference(&binding, marker);
        (child, binding, table)
    }

    #[test]
    fn real_listener_owned_by_another_pid_is_not_a_credential_route() {
        // The test process keeps the listener; the claimed provider does not.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let held = listener.try_clone().unwrap();
        let (mut child, binding, table) = claimed_server(listener, false);
        let squatted = exact_process_credentials(&table, &binding).map_err(Failure::from);
        let _ = child.kill();
        let _ = child.wait();
        drop(held);
        assert!(
            matches!(squatted, Err(Failure::StaleServer)),
            "the endpoint listener belongs to the test process, not the claimed provider pid"
        );
    }

    #[test]
    fn real_listener_owned_by_the_claimed_pid_is_a_credential_route() {
        // The positive control for the squatter test: the same claimed
        // provider passes every check once it owns the listener itself.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut child, binding, table) = claimed_server(listener, true);
        let owned = exact_process_credentials(&table, &binding);
        let _ = child.kill();
        let _ = child.wait();
        let credentials = owned.unwrap_or_else(|failure| panic!("{failure:?}"));
        assert_eq!(credentials.username, "relay");
        assert_eq!(credentials.password.expose(), "secret");
    }

    /// A plugin socket served by this test process, so the kernel's peer is
    /// this pid, answering each request from `answer` and counting POSTs.
    struct PluginServer {
        _temp: tempfile::TempDir,
        runtime: PathBuf,
        socket: PathBuf,
        posts: Arc<std::sync::atomic::AtomicUsize>,
    }

    fn plugin_server(
        answer: impl Fn(&str, &str, &[u8]) -> (u16, Vec<u8>) + Send + Sync + 'static,
    ) -> PluginServer {
        use std::os::unix::fs::PermissionsExt;
        // A Unix socket path is limited to 104 bytes on macOS.
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = temp.path().join("rt");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = runtime.join(format!("{}.sock", std::process::id()));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = posts.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut raw = Vec::new();
                let mut buffer = [0u8; 4096];
                let (head_end, length) = loop {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break (None, 0);
                    }
                    raw.extend_from_slice(&buffer[..read]);
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..end]).to_string();
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|value| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        break (Some(end), length);
                    }
                };
                let Some(end) = head_end else { continue };
                while raw.len() < end + 4 + length {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buffer[..read]);
                }
                let head = String::from_utf8_lossy(&raw[..end]).to_string();
                let mut line = head.lines().next().unwrap().split(' ');
                let method = line.next().unwrap().to_string();
                let path = line.next().unwrap().to_string();
                if method == "POST" {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
                let (status, body) = answer(&method, &path, &raw[end + 4..]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        PluginServer {
            _temp: temp,
            runtime,
            socket,
            posts,
        }
    }

    /// The test process as the OpenCode holding the socket: its executable
    /// reached through a link named `opencode`.
    fn plugin_table(server: &PluginServer) -> (Arc<FakeProcesses>, PathBuf) {
        let link = server.runtime.parent().unwrap().join("opencode");
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &link).unwrap();
        let table = Arc::new(FakeProcesses::default());
        table.insert(
            std::process::id() as i32,
            FakeProcess {
                parent: 1,
                uid: crate::relay::peer::current_uid(),
                start: 555,
                executable: Some(link.clone()),
                arguments: vec!["opencode".into()],
                ..FakeProcess::default()
            },
        );
        (table, link)
    }

    fn plugin_process(
        server: &PluginServer,
        executable: &Path,
    ) -> crate::relay::opencode::OpenProcess {
        crate::relay::opencode::OpenProcess {
            pid: std::process::id() as i32,
            start: 555,
            uid: crate::relay::peer::current_uid(),
            executable: executable.to_path_buf(),
            socket: server.socket.clone(),
            sessions: Vec::new(),
        }
    }

    fn held() -> crate::relay::opencode::HeldSession {
        crate::relay::opencode::HeldSession {
            session_id: "ses_exact".into(),
            title: None,
            directory: PathBuf::from("/work/project"),
            updated_at_ms: None,
        }
    }

    #[test]
    fn http_responses_are_framed_by_length_chunks_or_close() {
        assert_eq!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}junk"),
            Some(HttpResponse {
                status: 200,
                body: b"{}".to_vec()
            })
        );
        assert_eq!(
            parse_http_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n"
            ),
            Some(HttpResponse { status: 200, body: b"abcde".to_vec() })
        );
        assert_eq!(
            parse_http_response(b"HTTP/1.1 204 No Content\r\n\r\n"),
            Some(HttpResponse {
                status: 204,
                body: Vec::new()
            })
        );
        assert_eq!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}"),
            None
        );
        assert_eq!(parse_http_response(b"SSH-2.0\r\n\r\n"), None);
        assert_eq!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n9\r\nabc"),
            None
        );
    }

    #[test]
    fn chunked_response_rejects_overflow_after_a_valid_chunk() {
        // Adding the two CRLF bytes to MAX - 2 fits. Adding the three decoded bytes overflows.
        for size in [usize::MAX - 2, usize::MAX] {
            let raw = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                 3\r\nabc\r\n{size:x};x=y\r\ndef\r\n0\r\n\r\n"
            );
            assert_eq!(parse_http_response(raw.as_bytes()), None, "size {size:x}");
        }
    }

    #[test]
    fn chunked_response_rejects_overflowing_chunk_size_without_panicking() {
        let max_hex = format!("{:x}", usize::MAX);
        let max_minus_one_hex = format!("{:x}", usize::MAX - 1);
        for size in [max_hex, max_minus_one_hex] {
            let raw = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{size}\r\nabc\r\n0\r\n\r\n"
            );
            assert_eq!(parse_http_response(raw.as_bytes()), None);
        }
    }

    #[test]
    fn chunked_response_enforces_cumulative_max_body_boundary() {
        let first = MAX_BODY / 2;
        let second = MAX_BODY - first;
        let make_response = |chunks: &[usize]| {
            let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for &len in chunks {
                raw.extend_from_slice(format!("{len:x}\r\n").as_bytes());
                raw.resize(raw.len() + len, b'a');
                raw.extend_from_slice(b"\r\n");
            }
            raw.extend_from_slice(b"0\r\n\r\n");
            raw
        };

        let at_limit = parse_http_response(&make_response(&[first, second])).unwrap();
        assert_eq!(at_limit.status, 200);
        assert_eq!(at_limit.body.len(), MAX_BODY);

        assert_eq!(
            parse_http_response(&make_response(&[first, second + 1])),
            None
        );
    }

    #[test]
    fn a_plugin_socket_answers_only_when_its_peer_is_the_named_pid() {
        let server = plugin_server(|_, path, _| (200, path.as_bytes().to_vec()));
        let url = format!("unix:{}/session/status", server.socket.display());
        assert_eq!(
            SystemHttp.request(
                "GET",
                &url,
                "",
                Path::new("/w"),
                None,
                Duration::from_secs(5)
            ),
            Some(HttpResponse {
                status: 200,
                body: b"/session/status".to_vec()
            })
        );
        // The same listener under another pid's name is refused.
        let other = server.runtime.join("1.sock");
        std::os::unix::fs::symlink(&server.socket, &other).unwrap();
        let url = format!("unix:{}/session/status", other.display());
        assert_eq!(
            SystemHttp.request(
                "GET",
                &url,
                "",
                Path::new("/w"),
                None,
                Duration::from_secs(5)
            ),
            None
        );
        // A request path is never smuggled with whitespace.
        let url = format!("unix:{}/session/status HTTP/1.1", server.socket.display());
        assert_eq!(
            SystemHttp.request(
                "GET",
                &url,
                "",
                Path::new("/w"),
                None,
                Duration::from_secs(5)
            ),
            None
        );
    }

    #[test]
    fn a_plugin_route_is_pinned_to_its_process_directory_and_socket() {
        use std::os::unix::fs::PermissionsExt;
        let server = plugin_server(|_, _, _| (200, session()));
        let (table, executable) = plugin_table(&server);
        let process = plugin_process(&server, &executable);
        let binding = crate::relay::opencode::binding(
            &*table,
            &SystemHttp,
            &process,
            &held(),
            "rw_exact",
            "owner-exact",
        )
        .unwrap();
        assert_eq!(
            binding.endpoint,
            format!("unix:{}", server.socket.display())
        );
        assert_eq!(binding.project_id, "prj_exact");
        assert_eq!(binding.opencode_workspace_id.as_deref(), Some("wrk_exact"));
        assert!(binding_valid(&binding, "rw_exact"));
        assert_eq!(route_authorization(&*table, &binding), Ok(String::new()));

        // Another start of the same pid is another process.
        let mut restarted = binding.clone();
        restarted.server_start = 556;
        assert_eq!(
            route_authorization(&*table, &restarted),
            Err(Failure::StaleServer)
        );
        // A socket not named for the pid is not a plugin route.
        let mut renamed = binding.clone();
        renamed.endpoint = format!("unix:{}", server.runtime.join("1.sock").display());
        assert_eq!(
            route_authorization(&*table, &renamed),
            Err(Failure::InvalidBinding)
        );
        // A directory others can enter is not private.
        fs::set_permissions(&server.runtime, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            route_authorization(&*table, &binding),
            Err(Failure::StaleServer)
        );
        fs::set_permissions(&server.runtime, fs::Permissions::from_mode(0o700)).unwrap();
        // A socket bound again has a new inode: the old binding is stale.
        fs::remove_file(&server.socket).unwrap();
        let _again = std::os::unix::net::UnixListener::bind(&server.socket).unwrap();
        assert_eq!(
            route_authorization(&*table, &binding),
            Err(Failure::StaleServer)
        );
    }

    #[test]
    fn a_plugin_delivery_completes_once_and_is_never_resent() {
        let temp = tempfile::tempdir().unwrap();
        let prompted = Arc::new(Mutex::new(None::<Value>));
        let seen = prompted.clone();
        let server = plugin_server(move |method, path, body| {
            let prompt = seen.lock().unwrap().clone();
            let user_id = prompt
                .as_ref()
                .and_then(|value| value["messageID"].as_str().map(str::to_string));
            match (method, path) {
                ("GET", "/session/ses_exact") => (200, session()),
                ("GET", "/session/status") => (200, br#"{}"#.to_vec()),
                ("POST", "/session/ses_exact/prompt_async") => {
                    *seen.lock().unwrap() = serde_json::from_slice(body).ok();
                    (204, Vec::new())
                }
                ("GET", "/session/ses_exact/message") => (
                    200,
                    serde_json::to_vec(&json!([{
                        "info": {"id": "msg_assistant", "sessionID": "ses_exact", "role": "assistant", "parentID": user_id, "finish": "stop", "time": {"created": 1, "completed": 2}},
                        "parts": [
                            {"type": "text", "text": "done"},
                            {"sessionID": "ses_exact", "messageID": "msg_assistant", "type": "step-finish", "reason": "stop"}
                        ]
                    }]))
                    .unwrap(),
                ),
                ("GET", other) if user_id.as_deref().is_some_and(|id| other.ends_with(id)) => (
                    200,
                    serde_json::to_vec(&json!({
                        "info": {"id": user_id, "sessionID": "ses_exact", "role": "user"},
                        "parts": [{"type": "text", "text": "please inspect this"}]
                    }))
                    .unwrap(),
                ),
                _ => (404, Vec::new()),
            }
        });
        let (table, executable) = plugin_table(&server);
        let binding = crate::relay::opencode::binding(
            &*table,
            &SystemHttp,
            &plugin_process(&server, &executable),
            &held(),
            "rw_exact",
            "owner-exact",
        )
        .unwrap();
        let injector = OpenCodeInjector::new(
            table,
            Arc::new(SystemHttp),
            Arc::new(SystemClock),
            &temp.path().join("journal"),
        )
        .unwrap();
        let cancelled = AtomicBool::new(false);
        let request = request(&binding, &cancelled);
        let completed = Outcome::Completed {
            receipt_id: format!("opencode:{}", OpenCodeInjector::message_id(&request)),
        };
        assert_eq!(injector.inject(&request), completed);
        let prompt = prompted.lock().unwrap().clone().unwrap();
        assert_eq!(
            prompt["messageID"],
            json!(OpenCodeInjector::message_id(&request))
        );
        assert_eq!(
            prompt["parts"],
            json!([{"type": "text", "text": "please inspect this"}])
        );
        // The receipt is replayed from the journal; OpenCode is not asked again.
        assert_eq!(injector.inject(&request), completed);
        assert_eq!(server.posts.load(Ordering::SeqCst), 1);
    }

    fn question_list() -> Vec<u8> {
        let fixture: Value = serde_json::from_str(include_str!(
            "fixtures/questions/opencode-1.18.31-question-list.json"
        ))
        .unwrap();
        // The captured list, its first question put in the bound session.
        let mut list = fixture["list"].clone();
        list[0]["id"] = json!("que_exact");
        list[0]["sessionID"] = json!("ses_exact");
        list[1]["id"] = json!("que_other_session");
        serde_json::to_vec(&list).unwrap()
    }

    /// The bound session's pending questions, from a server the binding
    /// still proves; another session's are left out.
    #[test]
    fn pending_questions_are_the_bound_sessions_own() {
        let temp = tempfile::tempdir().unwrap();
        let http = Arc::new(FakeHttp::default());
        http.push(200, session());
        http.push(200, question_list());
        let injector = injector(&temp.path().join("journal"), table(), http.clone());
        let pending = injector.pending_questions(&binding()).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["id"], "que_exact");
        let calls = http.calls.lock().unwrap();
        assert!(calls[1].1.ends_with("/question"), "{:?}", calls[1]);
        drop(calls);
        // Another session behind the binding, or a server that is gone.
        http.push(200, br#"{"id":"ses_wrong"}"#.to_vec());
        assert_eq!(
            injector.pending_questions(&binding()),
            Err(Failure::SessionMismatch)
        );
        http.responses.lock().unwrap().push_back(None);
        assert_eq!(
            injector.pending_questions(&binding()),
            Err(Failure::EndpointUnavailable)
        );
        let mut plugin = binding();
        plugin.endpoint = "unix:/run/x/42.sock".into();
        assert_eq!(
            injector.pending_questions(&plugin),
            Err(Failure::InvalidBinding)
        );
    }

    /// OpenCode 2: the form is read once, before `proceed`; the reply is
    /// the one request after it, carrying the form's session and field
    /// kinds, and a held reply sends nothing.
    #[test]
    fn an_opencode_2_reply_is_one_request_after_the_last_check() {
        let temp = tempfile::tempdir().unwrap();
        let http = Arc::new(FakeHttp::default());
        let injector = injector(&temp.path().join("journal"), table(), http.clone());
        let mut bound = binding();
        bound.api = Api::V2;
        bound.opencode_workspace_id = None;
        let session = || {
            serde_json::to_vec(
                &json!({"data": {"id": "ses_exact", "projectID": "prj_exact",
                "location": {"directory": "/work/project"}, "time": {"created": 1, "updated": 2}}}),
            )
            .unwrap()
        };
        let forms = || {
            serde_json::to_vec(&json!({"location": {"directory": "/work/project"}, "data": [{
                "id": "frm_exact", "sessionID": "ses_exact", "title": "Questions",
                "metadata": {"kind": "question"},
                "fields": [
                    {"key": "q0", "title": "Tool", "description": "Which?", "type": "string",
                     "options": [{"value": "pnpm", "label": "pnpm"}], "custom": true},
                    {"key": "q1", "title": "Checks", "description": "Run?", "type": "multiselect",
                     "options": [{"value": "Lint", "label": "Lint"}, {"value": "Test", "label": "Test"}], "custom": true},
                ],
            }]}))
            .unwrap()
        };
        let answers = json!([["pnpm"], ["Lint", "Test"]]);
        for _ in 0..2 {
            http.push(200, session());
        }
        http.push(200, forms());
        http.push(204, Vec::new());
        let checked_at = std::sync::Mutex::new(0);
        let proceed = || {
            *checked_at.lock().unwrap() = http.calls.lock().unwrap().len();
            true
        };
        assert_eq!(
            injector.reply_question(&bound, "frm_exact", &answers, &proceed),
            ReplyOutcome::Taken
        );
        let calls = http.calls.lock().unwrap().clone();
        let checked_at = *checked_at.lock().unwrap();
        assert_eq!(
            calls.len(),
            checked_at + 1,
            "only the reply after the check"
        );
        let post = calls.last().unwrap();
        assert_eq!(post.0, "POST");
        assert!(
            post.1
                .ends_with("/api/session/ses_exact/form/frm_exact/reply"),
            "{post:?}"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&post.3).unwrap(),
            json!({"answer": {"q0": "pnpm", "q1": ["Lint", "Test"]}})
        );

        // Held at the last check: no reply is sent.
        let before = http.calls.lock().unwrap().len();
        for _ in 0..2 {
            http.push(200, session());
        }
        http.push(200, forms());
        assert_eq!(
            injector.reply_question(&bound, "frm_exact", &answers, &|| false),
            ReplyOutcome::Held
        );
        assert!(http.calls.lock().unwrap()[before..]
            .iter()
            .all(|call| call.0 == "GET"));
    }

    /// A reply goes once to the exact pending question of the bound
    /// session; one that is no longer pending, or refused, is not retried.
    #[test]
    fn a_reply_goes_once_to_the_exact_pending_question() {
        let temp = tempfile::tempdir().unwrap();
        let http = Arc::new(FakeHttp::default());
        let injector = injector(&temp.path().join("journal"), table(), http.clone());
        let answers = json!([["pnpm"]]);
        for _ in 0..2 {
            http.push(200, session());
        }
        http.push(200, question_list());
        http.push(200, b"true".to_vec());
        assert_eq!(
            injector.reply_question(&binding(), "que_exact", &answers, &|| true),
            ReplyOutcome::Taken
        );
        let post = http.calls.lock().unwrap().last().cloned().unwrap();
        assert_eq!(post.0, "POST");
        assert!(post.1.ends_with("/question/que_exact/reply"), "{post:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&post.3).unwrap(),
            json!({"answers": [["pnpm"]]})
        );
        // Answered or dismissed in the session meanwhile: nothing is posted.
        let before = http.calls.lock().unwrap().len();
        for _ in 0..2 {
            http.push(200, session());
        }
        http.push(200, b"[]".to_vec());
        assert_eq!(
            injector.reply_question(&binding(), "que_exact", &answers, &|| true),
            ReplyOutcome::NoLongerPending
        );
        assert!(http.calls.lock().unwrap()[before..]
            .iter()
            .all(|call| call.0 == "GET"));
        // Another session's question, or an id that is not one.
        for _ in 0..2 {
            http.push(200, session());
        }
        http.push(200, question_list());
        assert_eq!(
            injector.reply_question(&binding(), "que_other_session", &answers, &|| true),
            ReplyOutcome::NoLongerPending
        );
        assert_eq!(
            injector.reply_question(&binding(), "../session", &answers, &|| true),
            ReplyOutcome::Unavailable
        );
        // Refused by OpenCode: one attempt.
        for _ in 0..2 {
            http.push(200, session());
        }
        http.push(200, question_list());
        http.push(500, Vec::new());
        assert_eq!(
            injector.reply_question(&binding(), "que_exact", &answers, &|| true),
            ReplyOutcome::Refused
        );
        // Gone after the reply was posted: OpenCode no longer waits on it.
        for _ in 0..2 {
            http.push(200, session());
        }
        http.push(200, question_list());
        http.push(404, Vec::new());
        assert_eq!(
            injector.reply_question(&binding(), "que_exact", &answers, &|| true),
            ReplyOutcome::NoLongerPending
        );
        // Posted, and no full answer came back: it may have landed.
        for _ in 0..2 {
            http.push(200, session());
        }
        http.push(200, question_list());
        http.responses.lock().unwrap().push_back(None);
        assert_eq!(
            injector.reply_question(&binding(), "que_exact", &answers, &|| true),
            ReplyOutcome::Unknown
        );
        // The server cannot be proven: nothing is sent.
        http.responses.lock().unwrap().push_back(None);
        assert_eq!(
            injector.reply_question(&binding(), "que_exact", &answers, &|| true),
            ReplyOutcome::Unavailable
        );
    }

    #[test]
    fn a_turn_longer_than_the_receipt_window_is_delivered_once_the_message_lands() {
        let temp = tempfile::tempdir().unwrap();
        let http = Arc::new(FakeHttp::default());
        http.push(200, session());
        http.push(200, br#"{}"#.to_vec());
        http.push(204, Vec::new());
        let cancelled = AtomicBool::new(false);
        let binding = binding();
        let request = request(&binding, &cancelled);
        let user_id = OpenCodeInjector::message_id(&request);
        // Not there yet, a dropped read and a busy server are read past...
        http.push(404, Vec::new());
        http.responses.lock().unwrap().push_back(None);
        http.push(503, Vec::new());
        // ...and the exact message lands while its turn has not finished:
        // no assistant message exists, and none is ever asked for.
        http.push(
            200,
            serde_json::to_vec(&json!({
                "info": {"id": user_id, "sessionID": "ses_exact", "role": "user"},
                "parts": [{"type": "text", "text": "please inspect this"}]
            }))
            .unwrap(),
        );
        let injector = injector(&temp.path().join("journal"), table(), http.clone());
        let delivered = Outcome::Completed {
            receipt_id: format!("opencode:{user_id}"),
        };
        assert_eq!(injector.inject(&request), delivered);
        assert_eq!(injector.inject(&request), delivered);
        let calls = http.calls.lock().unwrap();
        assert_eq!(calls.iter().filter(|call| call.0 == "POST").count(), 1);
        assert!(calls.iter().all(|call| !call.1.ends_with("/message")));
        assert!(http.responses.lock().unwrap().is_empty());
    }

    #[test]
    fn a_message_that_never_lands_stays_in_doubt_and_is_not_resent() {
        let temp = tempfile::tempdir().unwrap();
        let http = Arc::new(FakeHttp::default());
        http.push(200, session());
        http.push(200, br#"{}"#.to_vec());
        http.push(204, Vec::new());
        for _ in 0..20 {
            http.push(404, Vec::new());
        }
        let cancelled = AtomicBool::new(false);
        let binding = binding();
        let request = request(&binding, &cancelled);
        let injector = injector(&temp.path().join("journal"), table(), http.clone());
        assert_eq!(
            injector.inject(&request),
            Outcome::InDoubt(Failure::TimedOut)
        );
        // A later attempt reads, finds nothing proven, and never posts again.
        http.push(200, session());
        http.push(404, Vec::new());
        assert_eq!(
            injector.inject(&request),
            Outcome::InDoubt(Failure::PriorAttemptUncertain)
        );
        let posts = http
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.0 == "POST")
            .count();
        assert_eq!(posts, 1);
    }
}
