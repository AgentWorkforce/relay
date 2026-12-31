//! Core types, transport wrapper, validation helpers, and transcript matching
//! for authenticated OpenCode bindings.

use super::v2::{Api, V2Http};
use crate::relay::workspace::Secret;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub(super) const MAX_BODY: usize = 2_000_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub relay_workspace_id: String,
    pub owner_id: String,
    pub session_id: String,
    pub endpoint: String,
    pub server_pid: i32,
    pub server_start: u64,
    pub server_uid: u32,
    pub executable: PathBuf,
    pub directory: PathBuf,
    pub project_id: String,
    #[serde(
        default,
        skip_serializing_if = "crate::relay::spawn::wire::ModelOptions::omitted"
    )]
    pub model_options: crate::relay::spawn::wire::ModelOptions,
    pub opencode_workspace_id: Option<String>,
    /// An opaque probe-owned marker. The Basic-auth password is never stored.
    pub credential_reference: String,
    /// The server the process runs: OpenCode 1 unless it says otherwise, so
    /// a binding written before OpenCode 2 reads, and writes, as it did.
    #[serde(default, skip_serializing_if = "Api::is_v1")]
    pub api: Api,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    InvalidBinding,
    StaleServer,
    AuthenticationUnavailable,
    AuthenticationRefused,
    SessionMismatch,
    SessionBusy,
    EndpointUnavailable,
    ProviderRefused,
    TimedOut,
    CancelledBeforeSend,
    CancelledAfterAcceptance,
    PriorAttemptUncertain,
    JournalUnavailable,
}

/// What answering an OpenCode question came to (`reply_question`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyOutcome {
    /// OpenCode took the answer.
    Taken,
    /// OpenCode no longer waits on it: answered or dismissed in the session.
    NoLongerPending,
    /// The reply went out and no full answer came back: it may have landed.
    Unknown,
    /// OpenCode refused it; it is still waiting in the session.
    Refused,
    /// Nothing was sent: the server could not be proven or reached.
    Unavailable,
    /// Nothing was sent: the delivery policy changed before the reply (an
    /// organization hold may have begun), so it is decided again.
    Held,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed { receipt_id: String },
    Waiting(Failure),
    InDoubt(Failure),
    Refused(Failure),
}

pub struct Request<'a> {
    pub binding: &'a Binding,
    pub relay_workspace_id: &'a str,
    pub delivery_id: &'a str,
    pub message_id: &'a str,
    pub text: &'a str,
    pub timeout: Duration,
    pub cancelled: &'a AtomicBool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait HttpTransport: Send + Sync {
    /// `None` means that no complete HTTP response was observed.
    fn request(
        &self,
        method: &str,
        url: &str,
        authorization: &str,
        directory: &Path,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Option<HttpResponse>;
}

pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Debug)]
pub(super) struct Credentials {
    pub(super) username: String,
    pub(super) password: Secret,
}

/// `http` as the binding's server needs it: unchanged for OpenCode 1, and
/// translated to OpenCode 2's routes for OpenCode 2 (`V2Http`).
pub fn transport<'a>(
    http: &'a dyn HttpTransport,
    binding: &Binding,
) -> Box<dyn HttpTransport + 'a> {
    match binding.api {
        Api::V1 => Box::new(Direct(http)),
        Api::V2 => Box::new(V2Http { inner: http }),
    }
}

struct Direct<'a>(&'a dyn HttpTransport);

impl HttpTransport for Direct<'_> {
    fn request(
        &self,
        method: &str,
        url: &str,
        authorization: &str,
        directory: &Path,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Option<HttpResponse> {
        self.0
            .request(method, url, authorization, directory, body, timeout)
    }
}

pub(super) fn printable(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

pub(super) fn normalized(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => result.push(Path::new("/")),
            Component::CurDir => {}
            Component::Normal(part) => result.push(part),
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(result)
}

/// A reference to the process-only marker that also authenticates every
/// caller-independent launch field. Provider project/workspace values are
/// authenticated separately by exact session readback.
pub(crate) fn credential_reference(binding: &Binding, marker: &str) -> String {
    let mut digest = Sha256::new();
    for part in [
        marker,
        &binding.relay_workspace_id,
        &binding.owner_id,
        &binding.session_id,
        &binding.endpoint,
        &binding.server_pid.to_string(),
        &binding.server_start.to_string(),
        &binding.server_uid.to_string(),
        binding.executable.to_string_lossy().as_ref(),
        binding.directory.to_string_lossy().as_ref(),
    ] {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    format!("probe:opencode:{:x}", digest.finalize())
}

pub(super) fn binding_valid(binding: &Binding, relay_workspace_id: &str) -> bool {
    binding.relay_workspace_id == relay_workspace_id
        && binding
            .model_options
            .valid_for(crate::relay::harness::opencode::ID)
        && printable(relay_workspace_id, 256)
        && printable(&binding.owner_id, 256)
        && printable(&binding.session_id, 256)
        && binding.session_id.starts_with("ses_")
        && printable(&binding.project_id, 256)
        && binding
            .opencode_workspace_id
            .as_deref()
            .is_none_or(|value| printable(value, 256))
        && binding.server_pid > 1
        && binding.server_start > 0
        && normalized(&binding.executable).as_deref() == Some(binding.executable.as_path())
        && normalized(&binding.directory).as_deref() == Some(binding.directory.as_path())
        && binding.credential_reference.starts_with("probe:opencode:")
        && binding.credential_reference.len() == "probe:opencode:".len() + 64
}

pub(super) fn authorization(credentials: &Credentials) -> String {
    let raw = format!("{}:{}", credentials.username, credentials.password.expose());
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

pub(super) fn session_matches(body: &[u8], binding: &Binding) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    value["id"].as_str() == Some(binding.session_id.as_str())
        && value["projectID"].as_str() == Some(binding.project_id.as_str())
        && value["directory"].as_str() == binding.directory.to_str()
        && value.get("workspaceID").and_then(Value::as_str)
            == binding.opencode_workspace_id.as_deref()
        && value["time"].get("archived").is_none()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UserMessageState {
    Pending,
    Matched,
    Mismatch,
}

pub(super) fn user_message_state(
    body: &[u8],
    request: &Request<'_>,
    expected_id: &str,
) -> UserMessageState {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return UserMessageState::Mismatch;
    };
    if value["info"]["id"].as_str() != Some(expected_id)
        || value["info"]["sessionID"].as_str() != Some(request.binding.session_id.as_str())
        || value["info"]["role"].as_str() != Some("user")
    {
        return UserMessageState::Mismatch;
    }
    let Some(parts) = value["parts"].as_array() else {
        return UserMessageState::Pending;
    };
    if parts.iter().any(|part| {
        part["type"].as_str() == Some("text") && part["text"].as_str() == Some(request.text)
    }) {
        UserMessageState::Matched
    } else if parts
        .iter()
        .any(|part| part["type"].as_str() == Some("text"))
    {
        UserMessageState::Mismatch
    } else {
        UserMessageState::Pending
    }
}

fn has_terminal_step(parts: &[Value], session_id: &str, receipt: &str, finish: &str) -> bool {
    parts.iter().any(|part| {
        part["type"].as_str() == Some("step-finish")
            && part["sessionID"].as_str() == Some(session_id)
            && part["messageID"].as_str() == Some(receipt)
            && part["reason"].as_str() == Some(finish)
    })
}

fn has_executable_tool_calls(parts: &[Value]) -> bool {
    parts.iter().any(|part| {
        let provider_executed = part["metadata"]["providerExecuted"].as_bool() == Some(true);
        let orphaned_interrupted = part["state"]["status"].as_str() == Some("error")
            && part["state"]["metadata"]["interrupted"].as_bool() == Some(true);
        part["type"].as_str() == Some("tool") && !provider_executed && !orphaned_interrupted
    })
}

fn assistant_completion(
    value: Value,
    session_id: &str,
    user_message_id: &str,
) -> Option<Result<String, Failure>> {
    let info = &value["info"];
    if info["role"].as_str() != Some("assistant")
        || info["sessionID"].as_str() != Some(session_id)
        || info["parentID"].as_str() != Some(user_message_id)
    {
        return None;
    }
    if !info["error"].is_null() {
        return Some(Err(Failure::ProviderRefused));
    }
    let receipt = info["id"].as_str()?;
    let finish = info["finish"].as_str()?;
    let completed = info["time"]["completed"].as_u64().is_some();
    let parts = value["parts"].as_array();
    let terminal_part =
        parts.is_some_and(|parts| has_terminal_step(parts, session_id, receipt, finish));
    // OpenCode's run loop deliberately continues when an assistant has
    // an executable tool part, even when a provider labels that step
    // `finish=stop`. Match its hasToolCalls rule so a completed tool step
    // cannot become a delivery receipt before the final assistant turn.
    let has_tool_calls = parts.is_some_and(|parts| has_executable_tool_calls(parts));
    if finish == "stop"
        && completed
        && terminal_part
        && !has_tool_calls
        && printable(receipt, 256)
        && printable(finish, 128)
    {
        Some(Ok(format!("opencode:{receipt}")))
    } else {
        None
    }
}

pub(super) fn completion(
    body: &[u8],
    session_id: &str,
    user_message_id: &str,
) -> Option<Result<String, Failure>> {
    let values = serde_json::from_slice::<Vec<Value>>(body).ok()?;
    values
        .into_iter()
        .find_map(|value| assistant_completion(value, session_id, user_message_id))
}
