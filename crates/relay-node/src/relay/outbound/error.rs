//! Errors reported by the relay-send socket.

use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::sessions::UnreadableSessionFile;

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

impl std::fmt::Display for OutboundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "{} ({})", self.code, self.status)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for OutboundError {}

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

    pub(crate) fn owner_question_rate_limit(scope: &str, retry_after_secs: Option<u64>) -> Self {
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

    pub(super) fn not_this_user() -> OutboundError {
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

    pub(super) fn codex_history_unavailable() -> OutboundError {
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
    pub(super) fn session_file_unreadable(file: &UnreadableSessionFile) -> OutboundError {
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

pub(super) fn closed() -> OutboundError {
    OutboundError::new(400, "closed", "The connection closed mid-request.")
}

pub(super) fn connect_gone_error(code: &str, message: String) -> OutboundError {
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

/// A send to a self-hosted room that may have reached it.
pub(super) fn control_outcome_unknown(status: u16) -> OutboundError {
    OutboundError::new(
        status,
        "connect_outcome_unknown",
        "The message may already have been delivered, and this self-hosted room cannot confirm it. Within 24 hours, repeating the same Idempotency-Key will not send it again; after that the key is forgotten and a repeat can send it twice, so do not retry it then. Check with the other participant before sending it as a new message.",
    )
}

/// A credential-free description of a failed Relaycast call, for the log.
pub(super) fn relaycast_failure_cause(error: &relaycast::RelayError) -> String {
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
