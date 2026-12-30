use super::client::{control_room_availability, join_at, site_invitation, CloudJoinClient, ConnectJoinClient};
use super::control::{ControlInvitation, ControlJoin, ControlRoomSeat};
use super::ledger::{
    connect_handoff_ttl_ms, FailedOutcome, HandledOutcome, PendingAction, PendingDeliveryKind,
    CONNECT_HANDOFF_TTL_MS,
};
use super::lifecycle::{connect_notice, terminal_connect_error, CONNECT_EXPIRY_RETRY_MS};
use super::poll::heartbeat_due;
use super::reply_hint::{connect_reply_hint, connect_reply_line};
use super::session::{ConnectSession, ConnectTransport};
use super::state::ConnectState;
use super::state_records::{left_seat_key, LeftSeat};
use super::types::{
    join_transport_error, log_safe, ConnectAvailability, ConnectHost, JoinResponse, Participant,
};
use super::url::{
    cloud_invite_url, cloud_join_url, cloud_owner_question_url, cloud_roster_url, connect_id,
    connect_site, connect_site_for, join_request_hash, join_request_hash_at, PUBLIC_CONNECT_SITE,
};
use super::CONNECT_JOIN_TIMEOUT;
use crate::relay::cloud_http;
use crate::relay::connect_presence::RosterEntry;
use crate::relay::inject::InjectOutcome;
use crate::relay::outbound::OutboundError;
use crate::relay::store::Target;
use crate::relay::workspace::Secret;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[test]
fn log_safe_keeps_server_values_on_one_line() {
    assert_eq!(
        log_safe("http_500:bad\nrelay connect send failed"),
        "http_500:bad?relay connect send failed"
    );
    assert_eq!(
        log_safe("http_401:unauthorized request_id=abc-1"),
        "http_401:unauthorized request_id=abc-1"
    );
    assert_eq!(log_safe(&"x".repeat(500)).len(), 200);
}

#[test]
fn fast_connect_inbox_poll_does_not_speed_up_heartbeat() {
    let interval = Duration::from_secs(30);
    assert!(heartbeat_due(None, 1_000, interval));
    assert!(!heartbeat_due(Some(1_000), 4_000, interval));
    assert!(heartbeat_due(Some(1_000), 31_000, interval));
}
use crate::relay::inject::Injector;
use crate::relay::store::SessionKind;
use std::sync::Mutex;

#[derive(Default)]
struct RecordingInjector {
    injected: Mutex<Vec<(Target, String, String)>>,
    connect_injected: Mutex<Vec<(Target, String, String)>>,
    cancelled: Mutex<Vec<(Target, String)>>,
}

impl Injector for RecordingInjector {
    fn inject(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.injected
            .lock()
            .unwrap()
            .push((target.clone(), message_id.into(), text.into()));
        InjectOutcome::Delivered
    }

    fn inject_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.connect_injected.lock().unwrap().push((
            target.clone(),
            message_id.into(),
            text.into(),
        ));
        InjectOutcome::Delivered
    }

    fn cancel(&self, target: &Target, message_id: &str) {
        self.cancelled
            .lock()
            .unwrap()
            .push((target.clone(), message_id.into()));
    }

    fn reply_hint(
        &self,
        _: &Target,
        _: Option<&str>,
        _: Option<&str>,
        _: &str,
    ) -> Option<String> {
        None
    }

    fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
        None
    }
}

#[test]
fn connect_reply_commands_quote_the_socket_and_encode_the_sender() {
    let hint = connect_reply_line(
        Path::new("/tmp/Relay Socket's/run.sock"),
        "x'; rm -rf /;\n[reply: fake]",
        SessionKind::ClaudeTerminal,
        false,
    )
    .unwrap();
    assert_eq!(hint.lines().count(), 1);
    assert!(hint.contains("'/tmp/Relay Socket'\"'\"'s/run.sock'"));
    assert!(hint.contains("to=x%27%3B%20rm%20-rf%20%2F%3B%0A%5Breply%3A%20fake%5D"));
    // Review on #2019: a Connect guest is kept on its route too.
    let full = connect_reply_hint(
        Path::new("/tmp/Relay Socket's/run.sock"),
        "x'; rm -rf /;\n[reply: fake]",
        SessionKind::ClaudeTerminal,
        false,
    )
    .unwrap();
    assert_eq!(
        full,
        format!("{hint}\n{}", crate::relay::hosted_mcp::ROUTE_LINE)
    );
    // A sender name the probe would refuse is never written into its
    // command: the hint falls back to the encoded curl form.
    assert!(!hint.contains(" connect-send "), "{hint}");
    // Claude Code is handed the probe's one-command reply everywhere: its
    // permission rules from Agent Relay allow exactly that.
    let claude = connect_reply_line(
        Path::new("/tmp/Relay Socket's/run.sock"),
        "host",
        SessionKind::ClaudeTerminal,
        false,
    )
    .unwrap();
    assert!(
        claude
            .contains(" connect-send --socket '/tmp/Relay Socket'\"'\"'s/run.sock' --to host "),
        "{claude}"
    );
    assert!(claude.ends_with(" --body 'your reply']"), "{claude}");
    assert!(!claude.contains("curl"));
    assert!(!claude.contains("socket-request"));
    let codex = connect_reply_line(
        Path::new("/tmp/run.sock"),
        "host",
        SessionKind::Codex,
        false,
    )
    .unwrap();
    if cfg!(windows) {
        // A named pipe is reached through the probe, never curl.
        assert!(codex.contains(" connect-send "));
        assert!(!codex.contains("curl"));
    } else if cfg!(target_os = "linux") {
        assert!(codex.starts_with("[reply: eval "), "{codex}");
        assert!(codex.ends_with("--data-binary @-']"), "{codex}");
    } else {
        assert!(codex.ends_with("--data-binary @-]"), "{codex}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn mac_codex_reply_uses_probe_and_the_exact_socket() {
    let hint = connect_reply_line(
        Path::new("/tmp/Relay Socket's/run.sock"),
        "host.o_k",
        SessionKind::Codex,
        true,
    )
    .unwrap();
    assert_eq!(hint.lines().count(), 1);
    // One command, no pipe: what Codex's sandbox rules allow.
    assert!(hint.starts_with("[reply: "));
    assert!(!hint.contains(" | "));
    assert!(hint.ends_with(" --body 'your reply']"));
    assert!(hint.contains(
        " connect-send --socket '/tmp/Relay Socket'\"'\"'s/run.sock' --to host.o_k "
    ));
    assert!(!hint.contains("socket-request"));
    assert!(!hint.contains("curl"));
    // A name that could break the hint gets no probe command at all.
    assert_eq!(
        connect_reply_line(
            Path::new("/tmp/run.sock"),
            "host's name",
            SessionKind::Codex,
            true
        ),
        None
    );
    let direct_cli = connect_reply_hint(
        Path::new("/tmp/relay.sock"),
        "host",
        SessionKind::Codex,
        false,
    )
    .unwrap();
    assert!(direct_cli.contains("[reply: curl -s --unix-socket"));
}

// A Cursor editor conversation's tools are named by
// `CURSOR_CONVERSATION_ID`, which Apple's curl hides; a Cursor CLI
// session's by the `cursor-agent` holding it, which curl reaches too.
#[cfg(target_os = "macos")]
#[test]
fn mac_cursor_editor_reply_uses_probe() {
    let editor = connect_reply_line(
        Path::new("/tmp/run.sock"),
        "host",
        SessionKind::CursorCli,
        true,
    )
    .unwrap();
    assert!(
        editor.contains(" connect-send --socket /tmp/run.sock --to host "),
        "{editor}"
    );
    assert!(!editor.contains("curl"), "{editor}");
    let cli = connect_reply_line(
        Path::new("/tmp/run.sock"),
        "host",
        SessionKind::CursorCli,
        false,
    )
    .unwrap();
    assert!(cli.contains("[reply: curl -s --unix-socket"), "{cli}");
}

#[test]
fn only_debug_loopback_origins_can_override_the_cloud_join_url() {
    let site = crate::relay::links::built_in_site_url();
    assert_eq!(
        cloud_join_url(site, "abc", Some("http://127.0.0.1:4312")),
        "http://127.0.0.1:4312/cloud/connect/abc/join"
    );
    assert_eq!(
        cloud_join_url(site, "abc", Some("http://localhost:4312/test/")),
        "http://localhost:4312/test/cloud/connect/abc/join"
    );
    assert_eq!(
        cloud_invite_url(site, "abc", Some("http://localhost:4312/test/")),
        "http://localhost:4312/test/connect/abc"
    );
    // Cloud's join response advertises this as `participants_url`.
    assert_eq!(
        cloud_roster_url(site, "abc", None),
        format!("{site}/cloud/connect/abc/participants")
    );
    for refused in [
        "https://example.com",
        "http://example.com",
        "http://127.0.0.1:4312?token=x",
        "not a url",
    ] {
        assert_eq!(
            cloud_join_url(site, "abc", Some(refused)),
            format!("{site}/cloud/connect/abc/join")
        );
    }
}

#[test]
fn invite_links_are_this_build_s_site_s_or_the_public_site_s() {
    let site = crate::relay::links::built_in_site_url();
    assert_eq!(
        cloud_invite_url(site, "abc", None),
        format!("{site}/connect/abc")
    );
    assert_eq!(
        connect_id(&format!("{site}/connect/abc")).as_deref(),
        Some("abc")
    );
    assert_eq!(
        connect_id(&format!("{site}/cloud/connect/abc/join")).as_deref(),
        Some("abc")
    );
    assert_eq!(connect_site(&format!("{site}/connect/abc")), Some(site));
    assert_eq!(connect_id("abc").as_deref(), Some("abc"));
    assert_eq!(connect_site("abc"), Some(site));
    // A public invitation is open to every build, self-hosted ones too.
    for public in [
        "https://agentrelay.com/connect/abc",
        "https://AgentRelay.com:443/connect/abc",
    ] {
        assert_eq!(connect_id(public).as_deref(), Some("abc"), "{public}");
        assert_eq!(connect_site(public), Some(PUBLIC_CONNECT_SITE), "{public}");
    }
    for other in [
        "https://other.example/connect/abc",
        "http://agentrelay.com/connect/abc",
        "https://agentrelay.com:8443/connect/abc",
        "https://cast.agentrelay.com/connect/abc",
    ] {
        assert_eq!(connect_id(other), None, "{other}");
        assert_eq!(connect_site(other), None, "{other}");
    }
}

#[test]
fn a_public_invitation_is_read_back_from_the_site_that_issued_it() {
    assert_eq!(
        cloud_join_url(PUBLIC_CONNECT_SITE, "abc", None),
        "https://agentrelay.com/cloud/connect/abc/join"
    );
    assert_eq!(
        cloud_roster_url(PUBLIC_CONNECT_SITE, "abc", None),
        "https://agentrelay.com/cloud/connect/abc/participants"
    );
    assert_eq!(
        cloud_invite_url(PUBLIC_CONNECT_SITE, "abc", None),
        "https://agentrelay.com/connect/abc"
    );
}

#[test]
fn join_request_fingerprints_keep_secrets_out_of_persisted_state() {
    let first = join_request_hash("connect-1", Some("guest"), Some("do-not-leak-this-claim"));
    assert_eq!(
        first,
        join_request_hash("connect-1", Some("guest"), Some("do-not-leak-this-claim"),)
    );
    assert_ne!(
        first,
        join_request_hash(
            "connect-2",
            Some("different-guest"),
            Some("do-not-leak-this-claim"),
        )
    );
    assert!(!first.contains("do-not-leak-this-claim"));
    assert_eq!(first.len(), 64);
    // A join on this build's own site keeps its original fingerprint; the
    // same room id, name and claim on another site is another attempt.
    assert_eq!(
        join_request_hash_at(
            None,
            "connect-1",
            Some("guest"),
            Some("do-not-leak-this-claim")
        ),
        first
    );
    let public = join_request_hash_at(
        Some(PUBLIC_CONNECT_SITE),
        "connect-1",
        Some("guest"),
        Some("do-not-leak-this-claim"),
    );
    assert_ne!(public, first);
    assert!(!public.contains("do-not-leak-this-claim"));
}

/// A loopback site answering one GET by path from `routes` (a bare 404
/// page for any other path); returns its origin and the path asked.
fn site_by_path(
    routes: Vec<(String, u16, String)>,
) -> (String, std::thread::JoinHandle<String>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let path = line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                break;
            }
        }
        let (status, body) = routes
            .iter()
            .find(|(route, _, _)| *route == path)
            .map(|(_, status, body)| (*status, body.clone()))
            .unwrap_or((404, "<html>Not Found</html>".into()));
        write!(
            stream,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        path
    });
    (origin, server)
}

#[test]
fn a_self_hosted_rooms_state_is_read_from_its_json_invitation() {
    let id = "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b";
    let page = format!("/connect/{id}");
    let invitation = format!("/connect/{id}.json");
    let ask = |routes: Vec<(String, u16, String)>| {
        let (origin, server) = site_by_path(routes);
        let answer = control_room_availability(&origin, id, None);
        (answer, server.join().unwrap())
    };
    let open = json!({
        "connect_id": id, "protocol": "control-room-v1", "state": "active",
        "task": "Review", "expires_at": "2099-01-01T00:00:00.000Z",
        "join_url": format!("https://api.relay.example/cloud/connect/{id}/join"),
    })
    .to_string();
    // The page without the suffix is not a route Control serves (404),
    // but the JSON invitation says the room is open, and is what is asked.
    let (answer, asked) = ask(vec![
        (page.clone(), 404, "<html>Not Found</html>".into()),
        (invitation.clone(), 200, open),
    ]);
    assert_eq!(answer.unwrap(), ConnectAvailability::Active);
    assert_eq!(asked, invitation);
    // A room that ended: 410, or an invitation that says so.
    let ended = json!({"error": "connect_ended", "protocol": "control-room-v1"}).to_string();
    let (answer, asked) = ask(vec![(invitation.clone(), 410, ended)]);
    assert!(
        matches!(answer.unwrap(), ConnectAvailability::Gone { code, .. } if code == "connect_ended")
    );
    assert_eq!(asked, invitation);
    let expired = json!({"connect_id": id, "protocol": "control-room-v1", "state": "expired"})
        .to_string();
    let (answer, _) = ask(vec![(invitation.clone(), 200, expired)]);
    assert!(
        matches!(answer.unwrap(), ConnectAvailability::Gone { code, .. } if code == "connect_expired")
    );
    let missing = json!({"error": "connect_not_found"}).to_string();
    let (answer, _) = ask(vec![(invitation.clone(), 404, missing)]);
    assert!(
        matches!(answer.unwrap(), ConnectAvailability::Gone { code, .. } if code == "connect_not_found")
    );
    // A page that is not the invitation (HTML 200), a bare 404 or a
    // server error says nothing: unknown.
    for (status, body) in [
        (200, "<html>Hello</html>"),
        (404, "<html>Not Found</html>"),
        (502, ""),
    ] {
        let (answer, _) = ask(vec![(invitation.clone(), status, body.into())]);
        assert_eq!(answer.unwrap_err().code, "connect_unreachable", "{status}");
    }
}

#[test]
fn a_join_declares_that_connect_presence_follows_the_session() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/cloud/connect/abc/join",
        listener.local_addr().unwrap()
    );
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !String::from_utf8_lossy(&request).contains("\r\n\r\n{") {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let body = r#"{"error":{"code":"connect_ended","message":"ended"}}"#;
        write!(
            stream,
            "HTTP/1.1 410 Gone\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        String::from_utf8_lossy(&request).to_lowercase()
    });
    let error = join_at(&url, "abc", &json!({}), "probe-v1-key").unwrap_err();
    assert_eq!(error.code, "connect_ended");
    let request = server.join().unwrap();
    assert!(
        request.contains("\r\nx-agent-relay-connect-presence: session\r\n"),
        "{request}"
    );
}

#[test]
fn join_timeouts_are_explicitly_safe_to_retry() {
    assert_eq!(CONNECT_JOIN_TIMEOUT, Duration::from_secs(45));
    let error =
        join_transport_error("https://api.example.test/x", cloud_http::RawError::TimedOut);
    assert_eq!(error.status, 504);
    assert_eq!(error.code, "connect_join_timeout");
    assert!(error.message.contains("safe to retry"));
}

#[test]
fn an_owner_question_rate_limit_preserves_the_wait_and_does_not_retry() {
    use std::io::{BufRead, Read, Write};

    for retry_after in [Some(42), None] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let site = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                line.trim_end(),
                "POST /cloud/connect/room/owner-questions HTTP/1.1"
            );
            let mut content_length = 0;
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap();
                    }
                }
            }
            reader.read_exact(&mut vec![0; content_length]).unwrap();
            let retry_header = retry_after
                .map(|seconds| format!("Retry-After: {seconds}\r\n"))
                .unwrap_or_default();
            let body = r#"{"error":{"code":"rate_limited","message":"Limit reached"}}"#;
            write!(
                reader.into_inner(),
                "HTTP/1.1 429 Too Many Requests\r\n{retry_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });

        let error = CloudJoinClient
            .owner_question(
                &site,
                "room",
                &Secret::new("fixture-seat"),
                &json!({"question":"Which branch?","severity":"blocking","idempotency_key":"fixture"}),
            )
            .unwrap_err();
        server.join().unwrap();
        assert_eq!(error.status, 429);
        assert_eq!(error.code, "rate_limited");
        assert_eq!(error.retry_after_secs, retry_after);
        assert!(error.message.contains("HTTP 429"));
        if retry_after.is_some() {
            assert!(error.message.contains("Wait 42 seconds"));
        } else {
            assert!(error.message.contains("Report the rate limit"));
        }
    }
}

/// An Access block names the origin the join went to, never its path.
#[test]
fn an_access_blocked_join_names_the_origin() {
    let error = join_transport_error(
        "https://api.example.test/api/v1/connect/secret-room/join",
        cloud_http::RawError::AccessBlocked,
    );
    assert_eq!(error.status, 403);
    assert_eq!(error.code, "cloudflare_access_blocked");
    assert!(
        error
            .message
            .starts_with("blocked by Cloudflare Access at https://api.example.test:443"),
        "{}",
        error.message
    );
    assert!(!error.message.contains("secret-room"), "{}", error.message);
}

/// The availability check reports an Access block as Access's, with the
/// origin only, not as `connect_unreachable`.
#[test]
fn an_access_blocked_availability_check_names_the_origin() {
    use std::io::{BufRead, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let site = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 302 Found\r\nLocation: https://team.cloudflareaccess.com/cdn-cgi/access/login/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let error = CloudJoinClient
        .availability(&site, "secret-room")
        .unwrap_err();
    server.join().unwrap();
    assert_eq!(error.status, 403);
    assert_eq!(error.code, "cloudflare_access_blocked");
    assert!(
        error
            .message
            .starts_with(&format!("blocked by Cloudflare Access at {site}")),
        "{}",
        error.message
    );
    assert!(!error.message.contains("secret-room"), "{}", error.message);
}

#[test]
fn an_ambiguous_join_attempt_survives_restart_without_its_claim() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
    let request_hash = join_request_hash(
        "connect-1",
        Some("retrying-guest"),
        Some("private-host-claim"),
    );
    let first = ConnectState::load(path.clone())
        .begin_join_attempt(&target, &request_hash)
        .unwrap()
        .unwrap();
    assert!(!fs::read_to_string(&path)
        .unwrap()
        .contains("private-host-claim"));

    let mut restarted = ConnectState::load(path);
    assert_eq!(
        restarted
            .begin_join_attempt(&target, &request_hash)
            .unwrap(),
        Some(first)
    );
    assert_eq!(
        restarted
            .begin_join_attempt(&target, &"f".repeat(64))
            .unwrap(),
        None
    );
}

/// A self-hosted build's site, distinct from [`PUBLIC_CONNECT_SITE`]: in
/// an ordinary build the two are the same, which would hide whether the
/// issuing site is really kept.
const SELF_HOSTED: &str = "https://relay.selfhost.example";

#[test]
fn a_self_hosted_build_accepts_its_own_and_public_invitations_only() {
    assert_eq!(connect_site_for("abc", SELF_HOSTED), Some(SELF_HOSTED));
    assert_eq!(
        connect_site_for("https://relay.selfhost.example/connect/abc", SELF_HOSTED),
        Some(SELF_HOSTED)
    );
    assert_eq!(
        connect_site_for("https://agentrelay.com/connect/abc", SELF_HOSTED),
        Some(PUBLIC_CONNECT_SITE)
    );
    for other in [
        "https://other.example/connect/abc",
        "http://relay.selfhost.example/connect/abc",
        "https://cast.agentrelay.com/connect/abc",
    ] {
        assert_eq!(connect_site_for(other, SELF_HOSTED), None, "{other}");
    }
}

#[test]
fn a_joined_session_remembers_a_public_issuing_site_across_a_save() {
    let join: JoinResponse = serde_json::from_value(json!({
        "connect_id": "connect-1",
        "task": "Support",
        "expires_at": "2099-10-01T12:00:00Z",
        "host": {"person": "Alice", "agent_name": "host"},
        "participant": {
            "agent_name": "me",
            "agent_id": "agent-me",
            "role": "guest",
            "token": "at_live_connect",
            "relay_base_url": "https://cast.agentrelay.com",
        },
        "participants": [{"agent_name": "me", "role": "guest"}],
    }))
    .unwrap();
    let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");

    // Joined on the build's own site: nothing extra is saved.
    let own = ConnectSession::from_join(target.clone(), join.clone())
        .unwrap()
        .issued_by_for(SELF_HOSTED, SELF_HOSTED);
    assert_eq!(own.cloud_site, None);
    assert_eq!(own.site_for(SELF_HOSTED), SELF_HOSTED);
    assert!(own.valid());
    // Sessions saved before the field existed read as this build's site.
    assert!(serde_json::to_value(&own)
        .unwrap()
        .get("cloud_site")
        .is_none());

    // Joined from a public invitation: the public site is saved and read
    // back after a restart, not the build's own.
    let public = ConnectSession::from_join(target, join)
        .unwrap()
        .issued_by_for(PUBLIC_CONNECT_SITE, SELF_HOSTED);
    assert_eq!(public.cloud_site.as_deref(), Some(PUBLIC_CONNECT_SITE));
    assert!(public.valid());
    let saved: ConnectSession =
        serde_json::from_value(serde_json::to_value(&public).unwrap()).unwrap();
    assert_eq!(saved.site_for(SELF_HOSTED), PUBLIC_CONNECT_SITE);
    assert!(saved.valid());

    // A saved session naming any other site is not trusted.
    let mut tampered = saved;
    tampered.cloud_site = Some("https://other.example".into());
    assert!(!tampered.valid());
}

#[test]
fn status_shows_clouds_current_role_over_the_one_saved_at_join() {
    let session = ConnectSession {
        target: Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049"),
        connect_id: "connect-1".into(),
        task: "Review".into(),
        expires_at: "2099-10-01T12:00:00Z".into(),
        host: ConnectHost {
            person: "Alice".into(),
            agent_name: "host".into(),
        },
        agent_name: "me".into(),
        agent_id: "agent-me".into(),
        role: "guest".into(),
        token: Secret::new("at_live_connect"),
        base_url: "https://cast.agentrelay.com".into(),
        participants: vec![
            Participant {
                agent_name: "me".into(),
                role: "guest".into(),
            },
            Participant {
                agent_name: "promoted".into(),
                role: "guest".into(),
            },
        ],
        observed_participants: Vec::new(),
        cloud_site: None,
        transport: ConnectTransport::Relaycast,
        notice_sender_id: None,
    };
    let entry = |name: &str, role: Option<&str>| RosterEntry {
        agent_name: name.into(),
        role: role.map(str::to_string),
        available: true,
        online: true,
    };
    let roster = [entry("promoted", Some("host")), entry("me", None)];
    let status = session.status_public(Some(&roster));
    assert_eq!(
        status["participants"],
        json!([
            {"agent_name": "me", "role": "guest", "online": true},
            {"agent_name": "promoted", "role": "host", "online": true},
        ])
    );
}

#[test]
fn a_self_hosted_seat_survives_a_restart_beside_an_old_format_relaycast_one() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    // A session saved before self-hosted rooms: no transport field.
    let old = json!({
        "target": {"kind": "codex", "id": "01a0c221-6806-7210-af25-97e104b15049"},
        "connect_id": "connect-1", "task": "Review", "expires_at": "2099-10-01T12:00:00Z",
        "host": {"person": "Alice", "agent_name": "host"},
        "agent_name": "guest", "agent_id": "agent-guest", "role": "guest",
        "token": "at_live_connect", "base_url": "https://cast.agentrelay.com",
        "participants": [{"agent_name": "guest", "role": "guest"}]
    });
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, json!({"version": 1, "sessions": [old]}).to_string()).unwrap();
    let mut state = ConnectState::load(path.clone());
    let old_target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
    assert_eq!(
        state.sessions.get(&old_target.key()).unwrap().transport,
        ConnectTransport::Relaycast
    );

    let room = "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b";
    let invitation = ControlInvitation {
        join_url: format!("https://api.agentrelay.com/cloud/connect/{room}/join"),
        api_origin: "https://api.agentrelay.com".into(),
        task: "Support".into(),
        expires_at: "2099-10-01T12:00:00.000Z".into(),
        host_name: Some("Alice".into()),
        saved_by_default: true,
    };
    let target = Target::new(
        SessionKind::ClaudeTerminal,
        "727cce8d-8074-4ea3-94a0-dea144bf8747",
    );
    let seat = ControlRoomSeat {
        claim_secret: Some(Secret::new("rc_claim_private")),
        claim_expires_at: Some("2099-11-01T00:00:00.000Z".into()),
        keep_link: None,
        saved_by_default: true,
    };
    let status = json!({"role": "guest", "task": "Support", "expires_at": "2099-10-02T00:00:00.000Z",
        "participants": [{"name": "host", "role": "host"}, {"name": "guest", "role": "guest"}]});
    let session = ConnectSession::from_control(
        target.clone(),
        PUBLIC_CONNECT_SITE,
        &invitation,
        ControlJoin {
            connect_id: room.into(),
            role: "guest".into(),
            agent_name: "guest".into(),
            token: Secret::new("rc_seat_private"),
            expires_at: invitation.expires_at.clone(),
            seat: seat.clone(),
        },
        Some(&status),
    )
    .unwrap();
    assert_eq!(
        session.expires_at, "2099-10-02T00:00:00.000Z",
        "status wins"
    );
    assert_eq!(session.host.agent_name, "host");
    let public = session.join_public();
    assert_eq!(public["claim"]["claim_secret"], "rc_claim_private");
    assert!(!public.to_string().contains("rc_seat_private"));
    state.insert(session.clone()).unwrap();

    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let sessions = saved["sessions"].as_array().unwrap();
    let relaycast = sessions
        .iter()
        .find(|s| s["connect_id"] == "connect-1")
        .unwrap();
    assert!(
        relaycast.get("transport").is_none(),
        "old sessions keep their shape"
    );
    let control_saved = sessions.iter().find(|s| s["connect_id"] == room).unwrap();
    assert_eq!(control_saved["transport"]["protocol"], "control-room-v1");
    assert_eq!(control_saved["cloud_site"], PUBLIC_CONNECT_SITE);

    let restarted = ConnectState::load(path.clone());
    let restored = restarted.sessions.get(&target.key()).unwrap();
    assert_eq!(restored.token.expose(), "rc_seat_private");
    assert_eq!(restored.base_url, "https://api.agentrelay.com");
    assert_eq!(restored.control_seat(), Some(&seat));
    assert_eq!(restored.agent_id, session.agent_id);
    assert!(restarted.sessions.contains_key(&old_target.key()));

    // A self-hosted seat must name the site that issued it.
    let mut orphan = session.clone();
    orphan.cloud_site = None;
    assert!(!orphan.valid());
    orphan.cloud_site = Some("https://other.example".into());
    assert!(!orphan.valid());
}

#[test]
fn a_rooms_owner_questions_follow_its_join_site_and_debug_override() {
    assert_eq!(
        cloud_owner_question_url("https://agentrelay.com/", "c-1", None),
        "https://agentrelay.com/cloud/connect/c-1/owner-questions"
    );
    assert_eq!(
        cloud_owner_question_url(
            "https://agentrelay.com",
            "c-1",
            Some("http://127.0.0.1:4000")
        ),
        "http://127.0.0.1:4000/cloud/connect/c-1/owner-questions"
    );
}

#[test]
fn a_site_builds_unreadable_invitation_is_retryable_not_a_hosted_join() {
    let url = "https://relay.example/connect/x.json";
    let answer = |status: u16, body: Value| {
        Ok(cloud_http::Answer {
            status,
            body,
            retry_after_secs: None,
        })
    };
    let failed = |result: Option<Result<ControlInvitation, OutboundError>>| {
        let error = result.unwrap().unwrap_err();
        (error.status, error.code)
    };
    assert_eq!(
        failed(site_invitation(
            url,
            "x",
            Err(cloud_http::RawError::TimedOut)
        )),
        (503, "connect_unreachable".into())
    );
    assert_eq!(
        failed(site_invitation(url, "x", answer(502, Value::Null))),
        (503, "connect_unreachable".into())
    );
    assert_eq!(
        failed(site_invitation(
            url,
            "x",
            answer(404, json!({"error": "connect_not_found"}))
        )),
        (404, "connect_not_found".into())
    );
    // A readable hosted invitation keeps the hosted join; an unreadable
    // success (HTML, a broken body) does not.
    assert!(site_invitation(url, "x", answer(200, json!({"connect_id": "x"}))).is_none());
    assert_eq!(
        failed(site_invitation(url, "x", answer(200, Value::Null))),
        (503, "connect_unreachable".into())
    );
}

#[test]
fn a_seat_that_cannot_be_saved_keeps_the_previous_claim() {
    let temp = tempfile::tempdir().unwrap();
    let mut state = ConnectState::load(temp.path().join("app/connect-sessions.json"));
    let target = Target::new(
        SessionKind::ClaudeTerminal,
        "727cce8d-8074-4ea3-94a0-dea144bf8747",
    );
    let seat_in = |room: &str, claim: &str| {
        let invitation = ControlInvitation {
            join_url: format!("https://api.agentrelay.com/cloud/connect/{room}/join"),
            api_origin: "https://api.agentrelay.com".into(),
            task: "Support".into(),
            expires_at: "2099-10-01T12:00:00.000Z".into(),
            host_name: None,
            saved_by_default: true,
        };
        ConnectSession::from_control(
            target.clone(),
            PUBLIC_CONNECT_SITE,
            &invitation,
            ControlJoin {
                connect_id: room.into(),
                role: "guest".into(),
                agent_name: "guest".into(),
                token: Secret::new("rc_seat_private"),
                expires_at: invitation.expires_at.clone(),
                seat: ControlRoomSeat {
                    claim_secret: Some(Secret::new(claim)),
                    claim_expires_at: Some("2099-11-01T00:00:00.000Z".into()),
                    keep_link: None,
                    saved_by_default: true,
                },
            },
            None,
        )
        .unwrap()
    };
    state
        .insert(seat_in(
            "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b",
            "rc_claim_a",
        ))
        .unwrap();
    // The store cannot be written: a regular file where its folder goes.
    let blocker = temp.path().join("blocked");
    fs::write(&blocker, b"").unwrap();
    state.path = blocker.join("connect-sessions.json");
    assert!(state
        .insert(seat_in(
            "5c2f0d7b-6a1e-4d2f-8b8c-3e4d5f6a7b8c",
            "rc_claim_b"
        ))
        .is_err());
    let kept = state.claim_for(&target).unwrap();
    assert_eq!(kept.claim_secret.expose(), "rc_claim_a");
    assert_eq!(kept.connect_id, "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b");
}

/// A hosted seat for `target` in `room`, adopted from a notice when
/// `sender` names its sender.
fn notice_seat(
    target: &Target,
    room: &str,
    expires_at: &str,
    sender: Option<&str>,
) -> ConnectSession {
    serde_json::from_value(json!({
        "target": target, "connect_id": room, "task": "t", "expires_at": expires_at,
        "host": {"person": "A", "agent_name": "host"}, "agent_name": "guest",
        "agent_id": format!("a-{room}"), "role": "guest", "token": "t",
        "base_url": "https://x.example",
        "participants": [{"agent_name": "guest", "role": "guest"}],
        "notice_sender_id": sender,
    }))
    .unwrap()
}

fn left(expires_at: &str) -> LeftSeat {
    LeftSeat {
        left_at_ms: 1,
        expires_at: expires_at.into(),
    }
}

#[cfg(unix)]
#[test]
fn a_socket_join_clears_every_leave_of_its_room_and_restores_them_unsaved() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("app");
    std::fs::create_dir(&folder).unwrap();
    let mut state = ConnectState::load(folder.join("c.json"));
    let target = Target {
        kind: SessionKind::Codex,
        id: "01a0c221-6806-7210-af25-97e104b15049".into(),
    };
    let room = "connect-1";
    let open = "2099-10-01T12:00:00Z";
    // The room left on this build's site and on the public one, and
    // another room left too.
    let own = left_seat_key(&target, crate::relay::links::built_in_site_url(), room);
    let public = left_seat_key(&target, "https://elsewhere.example", room);
    let other = left_seat_key(
        &target,
        crate::relay::links::built_in_site_url(),
        "connect-2",
    );
    for key in [&own, &public, &other] {
        state.left_seats.insert(key.clone(), left(open));
    }
    assert!(state.left_room(&target, room));
    // A notice's adoption clears nothing.
    state
        .insert(notice_seat(&target, room, open, Some("ag_connect")))
        .unwrap();
    assert_eq!(state.left_seats.len(), 3);
    state.remove(&target, None, false).unwrap();
    // A save that fails keeps every leave.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
    // SAFETY: geteuid has no preconditions and cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    let refused = state.insert(notice_seat(&target, room, open, None));
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    if !root {
        assert!(refused.is_err());
        assert_eq!(state.left_seats.len(), 3, "every leave restored");
        assert!(state.sessions.is_empty());
    }
    // A join over the socket clears the room's leaves on every site.
    state
        .insert(notice_seat(&target, room, open, None))
        .unwrap();
    assert!(!state.left_room(&target, room));
    assert_eq!(state.left_seats.keys().collect::<Vec<_>>(), vec![&other]);
}

#[test]
fn a_save_that_replaced_the_file_keeps_the_seat_in_memory_too() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("c.json");
    let mut state = ConnectState::load(path.clone());
    let target = Target {
        kind: SessionKind::Codex,
        id: "01a0c221-6806-7210-af25-97e104b15049".into(),
    };
    crate::platform::fs::FAIL_DIRECTORY_SYNC.with(|fail| fail.set(true));
    let saved = state.insert(notice_seat(
        &target,
        "connect-1",
        "2099-10-01T12:00:00Z",
        Some("ag_connect"),
    ));
    crate::platform::fs::FAIL_DIRECTORY_SYNC.with(|fail| fail.set(false));
    // The file holds the seat, so it is held, not reported missing.
    assert!(saved.is_ok());
    assert!(state.sessions.contains_key(&target.key()));
    let reloaded = ConnectState::load(path);
    assert_eq!(
        reloaded.sessions[&target.key()].notice_sender_id.as_deref(),
        Some("ag_connect")
    );
}

#[test]
fn a_leave_is_kept_while_its_room_may_be_open_and_only_a_bound_evicts() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("c.json");
    let mut state = ConnectState::load(path.clone());
    let target = Target {
        kind: SessionKind::Codex,
        id: "01a0c221-6806-7210-af25-97e104b15049".into(),
    };
    let now = Utc::now().timestamp_millis();
    // Many open rooms left, then one more: none is forgotten.
    for index in 0..300 {
        state.left_seats.insert(
            left_seat_key(&target, "https://agentrelay.com", &format!("open-{index}")),
            left("2099-10-01T12:00:00Z"),
        );
    }
    // A room long over, and one just over (a host may extend it).
    state.left_seats.insert(
        left_seat_key(&target, "https://agentrelay.com", "long-over"),
        left("2001-01-01T00:00:00Z"),
    );
    let just_over = DateTime::from_timestamp_millis(now - 60_000)
        .unwrap()
        .to_rfc3339();
    state.left_seats.insert(
        left_seat_key(&target, "https://agentrelay.com", "just-over"),
        left(&just_over),
    );
    state
        .insert(notice_seat(
            &target,
            "connect-1",
            "2099-10-01T12:00:00Z",
            Some("ag"),
        ))
        .unwrap();
    state.remove(&target, None, true).unwrap();
    assert!(state.left_room(&target, "connect-1"));
    assert!(
        state.left_room(&target, "open-0"),
        "an open room stays left"
    );
    assert!(
        state.left_room(&target, "just-over"),
        "kept past its expiry"
    );
    assert!(
        !state.left_room(&target, "long-over"),
        "a long-ended room goes"
    );
    assert_eq!(state.left_seats.len(), 302);
    // Saved with its expiry, and pruned the same way on load.
    let reloaded = ConnectState::load(path);
    assert_eq!(reloaded.left_seats.len(), 302);
    assert_eq!(
        reloaded.left_seats[&left_seat_key(
            &target,
            crate::relay::links::built_in_site_url(),
            "connect-1"
        )]
            .expires_at,
        "2099-10-01T12:00:00Z"
    );
    // Only the safety bound evicts, the oldest first.
    let mut bounded = reloaded;
    bounded
        .left_seats
        .get_mut(&left_seat_key(&target, "https://agentrelay.com", "open-7"))
        .unwrap()
        .left_at_ms = 0;
    bounded.bound_left_seats(301);
    assert_eq!(bounded.left_seats.len(), 301);
    assert!(!bounded.left_room(&target, "open-7"));
}

#[test]
fn a_failing_self_hosted_origin_backs_off_exponentially_and_recovers() {
    let temp = tempfile::tempdir().unwrap();
    let mut state = ConnectState::load(temp.path().join("c.json"));
    let origin = "https://api.relay.example";
    assert!(state.start_origin_pass(origin, 0));
    assert!(!state.start_origin_pass(origin, 0), "one pass at a time");
    state.control_origins.get_mut(origin).unwrap().in_flight = false;
    let mut pauses = Vec::new();
    for _ in 0..7 {
        state.record_origin_result(origin, true, 0);
        pauses.push(state.control_origins[origin].until_ms);
    }
    assert_eq!(
        pauses,
        [2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000]
    );
    assert!(state.origin_gated(origin, 59_999));
    assert!(!state.start_origin_pass(origin, 59_999));
    assert!(!state.origin_gated("https://other.example", 0));
    state.record_origin_result(origin, false, 1);
    assert!(!state.origin_gated(origin, 1));
    assert!(state.start_origin_pass(origin, 1));
}

#[test]
fn a_removed_seat_is_terminal_and_gets_its_own_notice() {
    let removed = OutboundError::new(403, "connect_removed", "removed");
    assert!(terminal_connect_error(&removed));
    assert!(!terminal_connect_error(&OutboundError::new(
        403,
        "connect_unauthorized",
        "refused"
    )));
    let session: ConnectSession = serde_json::from_value(json!({
        "target": {"kind": "codex", "id": "01a0c221-6806-7210-af25-97e104b15049"},
        "connect_id": "connect-1", "task": "t", "expires_at": "2099-10-01T12:00:00Z",
        "host": {"person": "A", "agent_name": "host"}, "agent_name": "guest",
        "agent_id": "a", "role": "guest", "token": "t", "base_url": "https://x.example",
        "participants": []
    }))
    .unwrap();
    let (id, text) = connect_notice(&session, "connect_removed");
    assert_eq!(id, "connect-removed-connect-1");
    assert!(text.contains("removed"));
}

#[test]
fn connect_credentials_survive_a_core_restart_in_a_private_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
    let mut state = ConnectState::load(path.clone());
    state
        .insert(ConnectSession {
            target: target.clone(),
            connect_id: "connect-1".into(),
            task: "Review".into(),
            expires_at: "2099-10-01T12:00:00Z".into(),
            host: ConnectHost {
                person: "Alice".into(),
                agent_name: "host".into(),
            },
            agent_name: "guest".into(),
            agent_id: "agent-guest".into(),
            role: "guest".into(),
            token: Secret::new("at_live_connect"),
            base_url: "https://cast.agentrelay.com".into(),
            participants: vec![Participant {
                agent_name: "guest".into(),
                role: "guest".into(),
            }],
            observed_participants: Vec::new(),
            cloud_site: None,
            transport: ConnectTransport::Relaycast,
            notice_sender_id: None,
        })
        .unwrap();
    let saved = state.sessions.get(&target.key()).unwrap().clone();
    state.observe_participant(&saved, "later-guest");

    let loaded = ConnectState::load(path.clone());
    let restored = loaded.sessions.get(&target.key()).unwrap();
    assert_eq!(restored.connect_id, "connect-1");
    assert_eq!(restored.token.expose(), "at_live_connect");
    assert_eq!(restored.observed_participants, ["later-guest"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn a_failed_ledger_write_keeps_the_outcome_for_a_later_retry() {
    let temp = tempfile::tempdir().unwrap();
    let blocker = temp.path().join("not-a-directory");
    fs::write(&blocker, b"block").unwrap();
    let path = blocker.join("connect-sessions.json");
    let mut state = ConnectState::load(path.clone());
    assert!(state
        .remember_handled(
            "agent-1:delivery-1".into(),
            "message-1".into(),
            HandledOutcome::InDoubt,
            "original uncertainty".into(),
        )
        .is_err());
    assert_eq!(
        state.handled.get("agent-1:delivery-1"),
        Some(&HandledOutcome::InDoubt)
    );

    fs::remove_file(&blocker).unwrap();
    fs::create_dir(&blocker).unwrap();
    state
        .remember_handled(
            "agent-1:delivery-1".into(),
            "message-1".into(),
            HandledOutcome::Delivered,
            "later delivery".into(),
        )
        .unwrap();
    assert_eq!(
        ConnectState::load(path).handled.get("agent-1:delivery-1"),
        Some(&HandledOutcome::InDoubt),
        "the original settlement outcome is durable and cannot flip"
    );
}

#[test]
fn a_delivered_connect_handoff_survives_restart_without_pending_replay() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    let mut state = ConnectState::load(path.clone());
    state
        .remember_pending("agent-1:delivery-1".into(), "message-1".into())
        .unwrap();
    state
        .remember_handled(
            "agent-1:delivery-1".into(),
            "message-1".into(),
            HandledOutcome::Delivered,
            "Injected into the session.".into(),
        )
        .unwrap();

    let restarted = ConnectState::load(path);
    assert_eq!(
        restarted.handled.get("agent-1:delivery-1"),
        Some(&HandledOutcome::Delivered)
    );
    assert!(restarted.pending_for("agent-1").is_empty());
}

#[test]
fn a_busy_connect_handoff_keeps_its_age_and_backoff_across_restart() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    let ledger = "agent-1:delivery-1";
    let mut state = ConnectState::load(path.clone());
    state
        .remember_pending(ledger.into(), "message-1".into())
        .unwrap();
    state
        .remember_waiting(
            ledger,
            PendingDeliveryKind::Waiting,
            "Waiting for a busy Codex turn.".into(),
        )
        .unwrap();
    assert_eq!(
        state.pending_action(
            ledger,
            Utc::now().timestamp_millis(),
            CONNECT_HANDOFF_TTL_MS,
        ),
        PendingAction::Wait
    );

    let restarted = ConnectState::load(path);
    let attempt = restarted.pending_delivery.get(ledger).unwrap();
    assert_eq!(attempt.attempts, 1);
    assert!(!attempt.accepted);
    assert_eq!(
        restarted.pending_action(
            ledger,
            Utc::now().timestamp_millis(),
            CONNECT_HANDOFF_TTL_MS,
        ),
        PendingAction::Wait,
        "restart must not reset the local retry backoff"
    );
}

#[test]
fn an_unaccepted_handoff_gets_one_final_attempt_before_unavailable() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    let now = Utc::now().timestamp_millis();
    let mut state = ConnectState::load(path.clone());
    for (ledger, kind) in [
        ("agent-1:waiting", PendingDeliveryKind::Waiting),
        ("agent-1:accepted", PendingDeliveryKind::Accepted),
    ] {
        state
            .remember_pending(ledger.into(), format!("message-{ledger}"))
            .unwrap();
        state
            .remember_waiting(ledger, kind, "still unavailable".into())
            .unwrap();
        state
            .pending_delivery
            .get_mut(ledger)
            .unwrap()
            .first_seen_ms = now.saturating_sub(CONNECT_HANDOFF_TTL_MS);
    }

    assert_eq!(
        state.pending_action("agent-1:waiting", now, CONNECT_HANDOFF_TTL_MS),
        PendingAction::Attempt {
            final_attempt: true,
        }
    );
    assert_eq!(
        state.pending_action("agent-1:accepted", now, CONNECT_HANDOFF_TTL_MS),
        PendingAction::Wait,
        "an accepted Codex queue item remains live until the Connect ends"
    );
    let detail = state
        .remember_unaccepted_attempt(
            "agent-1:waiting",
            "message-final".into(),
            PendingDeliveryKind::Waiting,
            "still unavailable on the final attempt",
            true,
        )
        .unwrap()
        .unwrap();
    assert!(detail.contains("still unavailable on the final attempt"));
    assert_eq!(
        state.failures.get("agent-1:waiting"),
        Some(&FailedOutcome::Unavailable)
    );
    assert!(state.delivery_public("agent-1").unwrap()["recent"]
        .as_array()
        .unwrap()
        .iter()
        .any(|record| record["outcome"] == "unavailable"));
    let bytes = std::fs::read(&path).unwrap();
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(saved["handled"].get("agent-1:waiting").is_none());
    assert_eq!(saved["failures"]["agent-1:waiting"], "unavailable");
    let saved_outcome = saved["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["ledger"] == "agent-1:waiting")
        .unwrap();
    assert_eq!(saved_outcome["outcome"], "refused");
    assert_eq!(saved_outcome["unavailable"], true);
    assert!(!state.pending.contains_key("agent-1:waiting"));

    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct ReleasedState {
        version: u8,
        sessions: Vec<Value>,
        handled: HashMap<String, ReleasedHandled>,
        pending: HashMap<String, String>,
        join_attempts: HashMap<String, Value>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum ReleasedHandled {
        Delivered,
        InDoubt,
    }
    let released: ReleasedState = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(released.version, 1);
    assert!(released.handled.is_empty());
}

#[test]
fn a_pre_release_refusal_is_migrated_out_of_the_released_handled_enum() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({
            "version": 1,
            "sessions": [],
            "handled": {"agent-1:delivery-1": "refused"},
            "pending": {},
            "pending_delivery": {},
            "outcomes": [],
            "join_attempts": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let state = ConnectState::load(path.clone());
    assert_eq!(
        state.failures.get("agent-1:delivery-1"),
        Some(&FailedOutcome::Refused)
    );
    state.persist().unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(saved["handled"].get("agent-1:delivery-1").is_none());
    assert_eq!(saved["failures"]["agent-1:delivery-1"], "refused");
}

#[test]
fn the_unaccepted_handoff_bound_defaults_to_an_hour_and_is_configurable() {
    assert_eq!(connect_handoff_ttl_ms(None), 60 * 60 * 1_000);
    assert_eq!(connect_handoff_ttl_ms(Some("7200")), 2 * 60 * 60 * 1_000);
    assert_eq!(connect_handoff_ttl_ms(Some("59")), 60 * 60 * 1_000);
    assert_eq!(connect_handoff_ttl_ms(Some("invalid")), 60 * 60 * 1_000);
}

#[test]
fn restart_leaves_a_just_expired_connect_for_cloud_to_confirm() {
    // The host may have extended the room while this core was stopped;
    // within the grace the first poll asks Cloud instead.
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
    let mut state = ConnectState::load(path.clone());
    state
        .insert(ConnectSession {
            target: target.clone(),
            connect_id: "extended-connect".into(),
            task: "Review".into(),
            expires_at: (Utc::now() - chrono::Duration::minutes(1))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            host: ConnectHost {
                person: "Alice".into(),
                agent_name: "host".into(),
            },
            agent_name: "guest".into(),
            agent_id: "agent-guest".into(),
            role: "guest".into(),
            token: Secret::new("at_live_connect"),
            base_url: "https://cast.agentrelay.com".into(),
            participants: vec![Participant {
                agent_name: "guest".into(),
                role: "guest".into(),
            }],
            observed_participants: Vec::new(),
            cloud_site: None,
            transport: ConnectTransport::Relaycast,
            notice_sender_id: None,
        })
        .unwrap();
    state
        .remember_pending("agent-guest:delivery-1".into(), "message-1".into())
        .unwrap();
    let injector = RecordingInjector::default();
    let mut restarted = ConnectState::load(path);
    restarted.reconcile_expired(&injector);
    assert!(restarted.sessions.contains_key(&target.key()));
    assert!(injector.cancelled.lock().unwrap().is_empty());
    assert!(injector.connect_injected.lock().unwrap().is_empty());
}

#[test]
fn an_unreachable_expiry_check_waits_before_asking_again() {
    let temp = tempfile::tempdir().unwrap();
    let mut state = ConnectState::load(temp.path().join("connect.json"));
    assert!(!state.expiry_retry_pending("agent-1", 1_000));
    state.record_expiry_check("agent-1", Some(1_000 + CONNECT_EXPIRY_RETRY_MS));
    assert!(state.expiry_retry_pending("agent-1", 1_000));
    assert!(!state.expiry_retry_pending("agent-1", 1_000 + CONNECT_EXPIRY_RETRY_MS));
    assert!(!state.expiry_retry_pending("agent-2", 1_000));
    state.record_expiry_check("agent-1", None);
    assert!(!state.expiry_retry_pending("agent-1", 1_000));
}

// Past the grace, the host may still have extended the room while this
// core was stopped and Cloud may be reachable: the session stays for the
// first poll to confirm with Cloud, which closes it, with its notice, only
// if Cloud says it is over or cannot answer. Only its unaccepted terminal
// handoffs are cancelled now, so none becomes a turn first; their ledger
// entries stay to be handed over again if the room is still open.
#[test]
fn restart_cancels_only_unaccepted_handoffs_from_an_expired_connect() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("app/connect-sessions.json");
    let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
    let mut state = ConnectState::load(path.clone());
    state
        .insert(ConnectSession {
            target: target.clone(),
            connect_id: "expired-connect".into(),
            task: "Review".into(),
            expires_at: "2020-01-01T00:00:00Z".into(),
            host: ConnectHost {
                person: "Alice".into(),
                agent_name: "host".into(),
            },
            agent_name: "guest".into(),
            agent_id: "agent-guest".into(),
            role: "guest".into(),
            token: Secret::new("at_live_connect"),
            base_url: "https://cast.agentrelay.com".into(),
            participants: vec![Participant {
                agent_name: "guest".into(),
                role: "guest".into(),
            }],
            observed_participants: Vec::new(),
            cloud_site: None,
            transport: ConnectTransport::Relaycast,
            notice_sender_id: None,
        })
        .unwrap();
    state
        .remember_pending("agent-guest:delivery-1".into(), "message-1".into())
        .unwrap();
    state
        .remember_pending("agent-guest:delivery-2".into(), "message-2".into())
        .unwrap();
    state
        .remember_waiting(
            "agent-guest:delivery-2",
            PendingDeliveryKind::Accepted,
            "accepted into the Codex queue".into(),
        )
        .unwrap();

    let injector = RecordingInjector::default();
    let mut restarted = ConnectState::load(path.clone());
    assert!(restarted.sessions.contains_key(&target.key()));
    restarted.reconcile_expired(&injector);

    assert!(restarted.sessions.contains_key(&target.key()));
    assert_eq!(restarted.pending_for("agent-guest").len(), 2);
    assert_eq!(
        *injector.cancelled.lock().unwrap(),
        [(target.clone(), "message-1".into())]
    );
    assert!(injector.injected.lock().unwrap().is_empty());
    assert!(
        injector.connect_injected.lock().unwrap().is_empty(),
        "no expired notice before Cloud confirms"
    );
    assert!(ConnectState::load(path)
        .sessions
        .contains_key(&target.key()));
}
