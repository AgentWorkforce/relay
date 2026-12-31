//! ACP stdio client and transport for communicating with a Grok leader.

use super::events::{decode_event, loaded_session_id, text_at, Event, PromptEvidence};
use super::rpc::{recv_event, request_id, response, write_request};
use super::{AcpTransport, Authority, Binding, Failure, Outcome};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// The real ACP stdio client. It inherits no credential environment and never
/// surfaces provider frames or stderr. In particular,
/// `_x.ai/mcp/servers_updated` is discarded before diagnostics can observe it.
pub struct SystemAcpTransport {
    authority: Arc<dyn Authority>,
}

impl SystemAcpTransport {
    pub(crate) fn new(authority: Arc<dyn Authority>) -> Self {
        Self { authority }
    }
}

/// Read the provider-minted model/version and prove that the requested
/// resident session can be loaded through the exact probe-owned leader. No
/// prompt is sent, so this is safe for picker registration and restart checks.
pub(crate) fn inspect_session(
    binding: &Binding,
    authority: Arc<dyn Authority>,
    timeout: Duration,
) -> Result<(String, String), Failure> {
    if !authority.verify(binding) {
        return Err(Failure::IdentityMismatch);
    }
    let mut client = LeaderClient::start(&binding.executable, &binding.socket_path, &binding.cwd)
        .ok_or(Failure::EndpointUnavailable)?;
    let deadline = Instant::now() + timeout;
    let initialized = match client.initialize(deadline) {
        Some(Ok(initialized)) => initialized,
        Some(Err(())) => return Err(Failure::EndpointUnavailable),
        None => return Err(Failure::TimedOut),
    };
    let (model, version) = leader_identity(&initialized).ok_or(Failure::IdentityMismatch)?;
    ensure_budget(deadline).map_err(|_| Failure::TimedOut)?;
    let loaded = client.load(&binding.session_id, &binding.cwd, deadline);
    validate_loaded_response(loaded, &binding.session_id).map_err(|outcome| match outcome {
        Outcome::Refused(failure)
        | Outcome::Retry(failure)
        | Outcome::Waiting(failure)
        | Outcome::InDoubt(failure) => failure,
        Outcome::Delivered { .. } => Failure::ProviderRefused,
    })?;
    if !authority.verify(binding) {
        return Err(Failure::IdentityMismatch);
    }
    Ok((model, version))
}

/// The model and version an `initialize` answer of protocol version 1
/// reports; `None` for any other answer.
pub(crate) fn leader_identity(initialized: &Value) -> Option<(String, String)> {
    if initialized.get("protocolVersion").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let model = text_at(
        initialized,
        &[
            &["_meta", "modelState", "currentModelId"],
            &["modelState", "currentModelId"],
        ],
    )
    .filter(|value| crate::relay::existing_session::printable(value, 256))?;
    let version = text_at(initialized, &[&["_meta", "agentVersion"]])
        .filter(|value| crate::relay::existing_session::printable(value, 256))?;
    Some((model, version))
}

pub(super) fn validate_loaded_response(
    response: Option<Result<Value, ()>>,
    expected_session_id: &str,
) -> Result<(), Outcome> {
    match response {
        None => Err(Outcome::Retry(Failure::TimedOut)),
        Some(Err(())) => Err(Outcome::Retry(Failure::EndpointUnavailable)),
        Some(Ok(loaded)) if loaded_session_id(&loaded).as_deref() == Some(expected_session_id) => {
            Ok(())
        }
        Some(Ok(_)) => Err(Outcome::Refused(Failure::IdentityMismatch)),
    }
}

pub(super) fn ensure_budget(deadline: Instant) -> Result<(), Outcome> {
    (Instant::now() < deadline)
        .then_some(())
        .ok_or(Outcome::Retry(Failure::TimedOut))
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An ACP stdio client of one Grok leader: `grok agent --always-approve
/// --leader --leader-socket <socket> stdio`. It inherits no credential
/// environment, never surfaces stderr, and is killed when dropped.
pub(crate) struct LeaderClient {
    stdin: ChildStdin,
    receiver: mpsc::Receiver<Event>,
    _child: ChildGuard,
}

impl LeaderClient {
    pub(crate) fn start(executable: &Path, socket: &Path, cwd: &Path) -> Option<LeaderClient> {
        let mut command = Command::new(executable);
        command
            .args(["agent", "--always-approve", "--leader", "--leader-socket"])
            .arg(socket)
            .arg("stdio")
            .current_dir(cwd)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for key in ["HOME", "PATH"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let mut child = ChildGuard(command.spawn().ok()?);
        let (Some(stdin), Some(stdout)) = (child.0.stdin.take(), child.0.stdout.take()) else {
            return None;
        };
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(decode_event(&line)).is_err() {
                    break;
                }
            }
        });
        Some(LeaderClient {
            stdin,
            receiver,
            _child: child,
        })
    }

    /// One request's answer: `Some(Err)` when it was an error or could not
    /// be sent, `None` when none came by `deadline`.
    pub(crate) fn request(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Option<Result<Value, ()>> {
        self.call(method, params, deadline)
            .map(|answer| answer.map_err(|_| ()))
    }

    /// `request`, keeping the JSON-RPC error code of a refusal, where the
    /// leader gave one: a fork tells an unknown method from a missing
    /// session by it.
    pub(crate) fn call(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Option<Result<Value, Option<i64>>> {
        if Instant::now() >= deadline {
            return None;
        }
        let Some(id) = request_id() else {
            return Some(Err(None));
        };
        if !write_request(&mut self.stdin, &id, method, params) {
            return Some(Err(None));
        }
        response(&self.receiver, deadline, &id)
    }

    pub(crate) fn initialize(&mut self, deadline: Instant) -> Option<Result<Value, ()>> {
        let client = json!({"name":"agent-relay-desktop","version":env!("CARGO_PKG_VERSION")});
        let params = json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": client});
        self.request("initialize", params, deadline)
    }

    fn load(&mut self, session: &str, cwd: &Path, deadline: Instant) -> Option<Result<Value, ()>> {
        let params = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
        self.request("session/load", params, deadline)
    }

    /// Sends `text` to `session` as one `session/prompt` and waits, until
    /// `deadline`, for the leader's receipt for it. Never sent twice.
    pub(crate) fn prompt(
        &mut self,
        session: &str,
        model: &str,
        text: &str,
        deadline: Instant,
    ) -> Outcome {
        self.prompt_checked(session, model, text, deadline, &|| true)
    }

    pub(crate) fn prompt_checked(
        &mut self,
        session: &str,
        model: &str,
        text: &str,
        deadline: Instant,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Outcome {
        // Prompts the leader already holds for this session cannot be ours.
        let mut known_before_send = HashSet::new();
        while let Ok(event) = self.receiver.try_recv() {
            if let Event::Queued { prompts, .. } = &event {
                known_before_send.extend(prompts.iter().map(|(id, _)| id.clone()));
            }
        }
        if let Err(outcome) = ensure_budget(deadline) {
            return outcome;
        }
        let Some(prompt_rpc_id) = request_id() else {
            return Outcome::Retry(Failure::EndpointUnavailable);
        };
        let params = json!({"sessionId": session, "prompt": [{"type":"text","text":text}]});
        if let Err(outcome) = admit.check() {
            return match outcome {
                crate::relay::inject::InjectOutcome::Waiting(_)
                | crate::relay::inject::InjectOutcome::WaitingForTurn(_) => {
                    Outcome::Waiting(Failure::AuthenticationUnavailable)
                }
                crate::relay::inject::InjectOutcome::Retry(_) => {
                    Outcome::Retry(Failure::AuthenticationUnavailable)
                }
                _ => Outcome::Refused(Failure::IdentityMismatch),
            };
        }
        if !write_request(&mut self.stdin, &prompt_rpc_id, "session/prompt", params) {
            return Outcome::InDoubt(Failure::PriorAttemptUncertain);
        }
        let mut evidence = PromptEvidence {
            known_before_send,
            ..PromptEvidence::default()
        };
        while Instant::now() < deadline {
            let Some(event) = recv_event(&self.receiver, deadline) else {
                break;
            };
            evidence.note_accepted(&event, text, session);
            // The session has our prompt under the leader's own id: that is
            // the receipt. A session can answer on the relay-send socket
            // within seconds, and the reply is allowed only once this
            // delivery is settled, so the turn is not waited for.
            if let Some(prompt_id) = evidence.recorded() {
                return Outcome::Delivered {
                    receipt_id: format!("grok-acp:{prompt_id}"),
                };
            }
            let receipt = match evidence.record(event, &prompt_rpc_id, model) {
                Ok(receipt) => receipt,
                Err(failure) => return Outcome::InDoubt(failure),
            };
            if let Some(server_prompt_id) = receipt {
                return Outcome::Delivered {
                    receipt_id: format!("grok-acp:{server_prompt_id}"),
                };
            }
        }
        // The turn outlived the window, as a working Grok turn does. The
        // leader's queue named our exact text under a prompt id, so the
        // message is in the session and the turn runs on without us: that
        // is delivery, not doubt. Only a prompt the queue never showed stays
        // in doubt.
        match evidence.accepted {
            Some(prompt_id) => Outcome::Delivered {
                receipt_id: format!("grok-acp:{prompt_id}"),
            },
            None => Outcome::InDoubt(Failure::TimedOut),
        }
    }
}

impl AcpTransport for SystemAcpTransport {
    fn prompt(&self, binding: &Binding, text: &str, timeout: Duration) -> Outcome {
        self.prompt_checked(binding, text, timeout, &|| true)
    }

    fn prompt_checked(
        &self,
        binding: &Binding,
        text: &str,
        timeout: Duration,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Outcome {
        if !self.authority.verify(binding) {
            return Outcome::Refused(Failure::IdentityMismatch);
        }
        let Some(mut client) =
            LeaderClient::start(&binding.executable, &binding.socket_path, &binding.cwd)
        else {
            return Outcome::Retry(Failure::EndpointUnavailable);
        };
        let deadline = Instant::now() + timeout;
        let Some(Ok(initialized)) = client.initialize(deadline) else {
            return Outcome::Retry(Failure::EndpointUnavailable);
        };
        let pinned = (binding.model_id.clone(), binding.agent_version.clone());
        if leader_identity(&initialized) != Some(pinned) {
            return Outcome::Refused(Failure::IdentityMismatch);
        }
        let loaded = client.load(&binding.session_id, &binding.cwd, deadline);
        if let Err(outcome) = validate_loaded_response(loaded, &binding.session_id) {
            return outcome;
        }
        if !self.authority.verify(binding) {
            return Outcome::Refused(Failure::IdentityMismatch);
        }
        client.prompt_checked(
            &binding.session_id,
            &binding.model_id,
            text,
            deadline,
            admit,
        )
    }
}
