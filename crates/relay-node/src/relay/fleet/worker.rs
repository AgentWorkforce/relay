//! Broker worker records and loopback HTTP client for `GET /api/spawned` and release.

use super::{non_empty, BrokerSource, RELEASE_REASON};
use crate::relay::store::{is_uuid, SessionKind, Target};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::io::Read;
use std::time::Duration;

/// The largest broker answer read; a worker list is a few kilobytes.
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

/// One worker as the broker reports it on `GET /api/spawned`. Every field but
/// `name` is optional, and a field of an unexpected type reads as absent:
/// older and newer brokers add or change keys, and a worker this core cannot
/// fully describe still lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Worker {
    pub name: String,
    /// The provider CLI the broker launched: `codex`, `claude`, `devin`, …
    pub cli: Option<String>,
    pub model: Option<String>,
    /// The headless provider name, where the runtime uses one.
    pub provider: Option<String>,
    pub runtime: Option<String>,
    /// `pty` | `headless` | `native`.
    pub runtime_kind: Option<String>,
    /// The provider session the worker runs (a Codex thread, a Claude Code
    /// session); absent for providers without one.
    pub session_id: Option<String>,
    /// The provider process reported by a PTY harness. This is only a hint
    /// until the kernel proves its uid, executable, start and session.
    pub pid: Option<u32>,
    /// The broker-owned wrapper process. Kept for diagnostics; delivery
    /// never treats it as provider authority.
    pub worker_pid: Option<u32>,
    pub channels: Vec<String>,
    /// True only after the broker observed the worker ready.
    pub ready: Option<bool>,
    /// Immutable identity for the generation-checked release.
    pub generation: Option<String>,
    /// `last_activity_at` (RFC 3339) as epoch milliseconds.
    pub last_activity_at_ms: Option<i64>,
    /// Milliseconds since the worker last acted, by the broker's clock.
    pub idle_ms: Option<u64>,
    /// `working` | `idle` | `blocked_on_send`.
    pub current_state: Option<String>,
    /// Messages queued for the worker but not yet delivered to it.
    pub pending_messages: Option<u64>,
}

/// What a worker is doing, as the broker last saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "unknown"))]
pub enum WorkerState {
    /// Spawned, not yet seen ready.
    Starting,
    Working,
    Idle,
    /// `blocked_on_send`: alive and held up mid-turn.
    Waiting,
    /// The broker did not say; the worker still lists.
    Unknown,
}

impl Worker {
    /// The broker's `{"agents": [...]}` envelope. A missing `agents` is an
    /// empty list; anything else that is not the contract — including a
    /// worker without a name, which could be neither shown nor released — is
    /// `BadResponse`.
    pub fn decode_list(bytes: &[u8]) -> Result<Vec<Worker>, BrokerError> {
        let envelope: Value =
            serde_json::from_slice(bytes).map_err(|_| BrokerError::BadResponse)?;
        let agents = match envelope
            .as_object()
            .ok_or(BrokerError::BadResponse)?
            .get("agents")
        {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Array(agents)) => agents,
            Some(_) => return Err(BrokerError::BadResponse),
        };
        agents
            .iter()
            .map(|entry| Worker::from_json(entry).ok_or(BrokerError::BadResponse))
            .collect()
    }

    fn from_json(value: &Value) -> Option<Worker> {
        let text = |key: &str| non_empty(value, key);
        Some(Worker {
            name: text("name")?,
            cli: text("cli"),
            model: text("model"),
            provider: text("provider"),
            runtime: text("runtime"),
            runtime_kind: text("runtime_kind"),
            session_id: text("sessionId"),
            pid: positive_pid(value, "pid"),
            worker_pid: positive_pid(value, "workerPid"),
            channels: value
                .get("channels")
                .and_then(Value::as_array)
                .map(|channels| {
                    channels
                        .iter()
                        .filter_map(|channel| channel.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            ready: value.get("ready").and_then(Value::as_bool),
            generation: text("generation"),
            last_activity_at_ms: text("last_activity_at").and_then(|raw| parse_timestamp(&raw)),
            idle_ms: value.get("last_activity_ms").and_then(Value::as_u64),
            current_state: text("current_state"),
            pending_messages: value.get("pending_messages").and_then(Value::as_u64),
        })
    }

    /// The provider key: the launched CLI, then the headless provider, then
    /// the runtime — never a made-up name.
    pub fn provider_key(&self) -> String {
        self.cli
            .as_deref()
            .or(self.provider.as_deref())
            .or(self.runtime.as_deref())
            .unwrap_or("agent")
            .to_lowercase()
    }

    /// The provider's display name; an unknown provider is capitalized
    /// rather than left blank.
    pub fn provider_label(&self) -> String {
        let key = self.provider_key();
        let known = match key.as_str() {
            "codex" => "Codex",
            "claude" | "claude-code" | "claudecode" => "Claude",
            "devin" => "Devin",
            "cursor" | "cursor-agent" => "Cursor",
            "opencode" => "OpenCode",
            "grok" => "Grok",
            "gemini" => "Gemini",
            "copilot" => "Copilot",
            "amp" => "Amp",
            "droid" => "Droid",
            _ => {
                let mut chars = key.chars();
                return match chars.next() {
                    Some(first) => first.to_uppercase().chain(chars).collect(),
                    None => key,
                };
            }
        };
        known.to_string()
    }

    pub fn activity(&self) -> WorkerState {
        if self.ready == Some(false) {
            return WorkerState::Starting;
        }
        match self.current_state.as_deref() {
            Some("working") => WorkerState::Working,
            Some("idle") => WorkerState::Idle,
            Some("blocked_on_send") => WorkerState::Waiting,
            _ if self.ready == Some(true) => WorkerState::Idle,
            _ => WorkerState::Unknown,
        }
    }

    /// The local session this worker *is*, when its provider runs a session
    /// kind this computer also discovers on its own. A fleet Codex worker is
    /// its Codex thread; its fleet name is the canonical address, so the
    /// session must not also be offered as an injectable agent.
    pub fn managed_target(&self) -> Option<Target> {
        let session = self.session_id.as_deref().filter(|id| is_uuid(id))?;
        let kind = match self.provider_key().as_str() {
            "codex" => SessionKind::Codex,
            "claude" | "claude-code" | "claudecode" => SessionKind::ClaudeTerminal,
            "grok" => SessionKind::Grok,
            _ => return None,
        };
        // Codex threads have one spelling in targets: lowercase, as
        // discovery and caller identification write them.
        let id = match kind {
            SessionKind::Codex | SessionKind::Grok => session.to_lowercase(),
            _ => session.to_string(),
        };
        Some(Target::new(kind, id))
    }

    /// When the worker last acted, as epoch milliseconds: the broker's
    /// absolute timestamp, else its relative clock against `now_ms`.
    pub fn last_activity_ms(&self, now_ms: i64) -> Option<i64> {
        self.last_activity_at_ms.or_else(|| {
            self.idle_ms
                .map(|idle| now_ms.saturating_sub(i64::try_from(idle).unwrap_or(i64::MAX)))
        })
    }
}

fn positive_pid(value: &Value, key: &str) -> Option<u32> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid != 0)
}

/// RFC 3339, with or without a fraction (the broker writes nanoseconds), as
/// epoch milliseconds.
pub(super) fn parse_timestamp(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// Why one broker request failed. The messages are fixed sentences: a
/// broker's own response body never reaches them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrokerError {
    /// The broker API is not where its connection file says — usually the
    /// process exited — or it missed the deadline.
    Unreachable,
    /// The broker answered with a non-success status (a refused redirect
    /// included).
    Api(u16),
    /// The broker answered, but not with the spawned-agent contract.
    BadResponse,
    /// A release without the worker's generation would be an unchecked
    /// delete; it is refused before any request goes out.
    NoGeneration,
}

impl fmt::Display for BrokerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BrokerError::Unreachable => f.write_str("The broker is not reachable."),
            BrokerError::Api(status) => write!(f, "The broker answered HTTP {status}."),
            BrokerError::BadResponse => {
                f.write_str("The broker answered with something this app does not understand.")
            }
            BrokerError::NoGeneration => {
                f.write_str("This worker's generation is unknown, so it can't be released safely.")
            }
        }
    }
}

impl std::error::Error for BrokerError {}

/// The HTTP side of one broker: `GET /api/spawned` and the
/// generation-checked `DELETE /api/spawned/{name}`.
pub struct BrokerClient<'a> {
    source: &'a BrokerSource,
    agent: ureq::Agent,
}

impl<'a> BrokerClient<'a> {
    /// A client whose every request finishes within `timeout` and never
    /// follows a redirect, so `X-API-Key` cannot be carried to a target that
    /// was never validated. Proxies from the environment are not used.
    pub fn new(source: &'a BrokerSource, timeout: Duration) -> BrokerClient<'a> {
        BrokerClient {
            source,
            agent: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout(timeout)
                .build(),
        }
    }

    /// The workers this broker is running.
    pub fn workers(&self) -> Result<Vec<Worker>, BrokerError> {
        let (status, body) = self.send("GET", &["api", "spawned"], None)?;
        if status != 200 {
            return Err(BrokerError::Api(status));
        }
        Worker::decode_list(&body)
    }

    /// Releases `name` only while it is still `generation`, so a same-named
    /// replacement is never stopped by accident.
    pub fn release(&self, name: &str, generation: Option<&str>) -> Result<(), BrokerError> {
        let generation = generation
            .filter(|generation| !generation.is_empty())
            .ok_or(BrokerError::NoGeneration)?;
        let body = json!({"reason": RELEASE_REASON, "expected_generation": generation});
        let (status, _) = self.send("DELETE", &["api", "spawned", name], Some(body))?;
        match status {
            200 | 204 => Ok(()),
            status => Err(BrokerError::Api(status)),
        }
    }

    /// `segments` are percent-encoded one by one, so a worker name can never
    /// change the request's path.
    fn send(
        &self,
        method: &str,
        segments: &[&str],
        body: Option<Value>,
    ) -> Result<(u16, Vec<u8>), BrokerError> {
        let mut url = self.source.origin.clone();
        url.path_segments_mut()
            .map_err(|_| BrokerError::Unreachable)?
            .clear()
            .extend(segments);
        let mut request = self
            .agent
            .request_url(method, &url)
            .set("Accept", "application/json");
        if let Some(key) = &self.source.api_key {
            request = request.set("X-API-Key", key.expose());
        }
        let response = match body {
            Some(body) => request.send_json(body),
            None => request.call(),
        };
        let response = match response {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(_)) => return Err(BrokerError::Unreachable),
        };
        let status = response.status();
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take(MAX_RESPONSE_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|_| BrokerError::Unreachable)?;
        Ok((status, bytes))
    }
}
