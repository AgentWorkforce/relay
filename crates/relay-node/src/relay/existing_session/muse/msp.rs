//! Supervised `muse serve` MSP host process and turn-proof state machine.

use super::frames::{msp_frame_channel, read_msp_frames, text, MspFrameReader};
use super::platform::CommandExt;
use super::{
    Binding, Failure, MspEngine, Outcome, MAX_BUFFERED_MSP_FRAMES, MAX_RECEIPT_ID,
    MUSE_RECEIPT_PREFIX,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

pub(super) struct ChildGuard {
    child: Child,
    #[cfg_attr(windows, allow(dead_code))]
    process_group: i32,
}

impl ChildGuard {
    pub(super) fn new(child: Child) -> Self {
        Self {
            process_group: child.id() as i32,
            child,
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // `muse serve` may own helper processes. It is launched as a fresh
        // process group so host teardown cannot strand descendants that retain
        // stdio or continue using the managed session.
        #[cfg(unix)]
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(-self.process_group),
            nix::sys::signal::Signal::SIGKILL,
        );
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One supervised `muse serve` process. Construction performs the MSP
/// handshake and resumes the exact owned session before the socket is exposed.
pub struct SystemMspHost {
    pub(super) binding: Binding,
    pub(super) child: ChildGuard,
    pub(super) stdin: ChildStdin,
    pub(super) events: MspFrameReader,
    pub(super) next_rpc_id: u64,
}

impl SystemMspHost {
    pub fn launch(
        binding: Binding,
        environment: &[(OsString, OsString)],
        timeout: Duration,
    ) -> Result<Self, Failure> {
        let mut command = Command::new(&binding.executable);
        command
            .arg("serve")
            .current_dir(&binding.cwd)
            .env_clear()
            .envs(environment.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let child = command.spawn().map_err(|_| Failure::EndpointUnavailable)?;
        let mut child = ChildGuard::new(child);
        let stdin = child
            .child
            .stdin
            .take()
            .ok_or(Failure::EndpointUnavailable)?;
        let stdout = child
            .child
            .stdout
            .take()
            .ok_or(Failure::EndpointUnavailable)?;
        let (sender, events) = msp_frame_channel(MAX_BUFFERED_MSP_FRAMES);
        std::thread::spawn(move || read_msp_frames(BufReader::new(stdout), sender));
        let mut host = Self {
            binding,
            child,
            stdin,
            events,
            next_rpc_id: 1,
        };
        host.initialize(timeout)?;
        Ok(host)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<u64, Failure> {
        let id = self.next_rpc_id;
        self.next_rpc_id = self.next_rpc_id.saturating_add(1);
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        serde_json::to_writer(&mut self.stdin, &frame).map_err(|_| Failure::EndpointUnavailable)?;
        self.stdin
            .write_all(b"\n")
            .and_then(|_| self.stdin.flush())
            .map_err(|_| Failure::EndpointUnavailable)?;
        Ok(id)
    }

    fn notify(&mut self, method: &str) -> Result<(), Failure> {
        serde_json::to_writer(&mut self.stdin, &json!({"jsonrpc":"2.0","method":method}))
            .map_err(|_| Failure::EndpointUnavailable)?;
        self.stdin
            .write_all(b"\n")
            .and_then(|_| self.stdin.flush())
            .map_err(|_| Failure::EndpointUnavailable)
    }

    fn response(&self, id: u64, deadline: Instant) -> Result<Value, Failure> {
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(Failure::TimedOut)?;
            let frame = self
                .events
                .recv_timeout(remaining)
                .map_err(|_| Failure::EndpointUnavailable)?;
            if frame.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if frame.get("error").is_some() {
                return Err(classify_msp_error(&frame));
            }
            return frame.get("result").cloned().ok_or(Failure::ProviderRefused);
        }
    }

    fn initialize(&mut self, timeout: Duration) -> Result<(), Failure> {
        let deadline = Instant::now() + timeout;
        let initialize = self.request(
            "initialize",
            json!({"clientInfo":{"name":"agent-relay-desktop","version":env!("CARGO_PKG_VERSION")}}),
        )?;
        let initialized = self.response(initialize, deadline)?;
        if text(&initialized, &["schema", "fingerprint"]) != Some(self.binding.protocol_id.as_str())
            || text(&initialized, &["serverInfo", "version"])
                != Some(self.binding.agent_version.as_str())
        {
            return Err(Failure::IdentityMismatch);
        }
        self.notify("initialized")?;
        let resume = self.request(
            "session/resume",
            json!({
                "commandId": super::super::uuid_v7().ok_or(Failure::EndpointUnavailable)?,
                "sessionId": self.binding.session_id,
                "history": "inline"
            }),
        )?;
        let resumed = self.response(resume, deadline)?;
        if text(&resumed, &["session", "sessionId"]) != Some(self.binding.session_id.as_str())
            || text(&resumed, &["session", "workspaceRoot"]) != self.binding.cwd.to_str()
            || text(&resumed, &["session", "modelId"]) != Some(self.binding.model_id.as_str())
        {
            return Err(Failure::IdentityMismatch);
        }
        Ok(())
    }

    fn await_page_result(
        &self,
        page: u64,
        proof: &mut TurnProof,
        deadline: Instant,
    ) -> Result<Option<Value>, Failure> {
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(Failure::TimedOut)?;
            let frame = match self.events.recv_timeout(remaining) {
                Ok(frame) => frame,
                Err(_) if proof.settled() => return Ok(None),
                Err(_) => return Err(Failure::EndpointUnavailable),
            };
            if frame.get("id").and_then(Value::as_u64) != Some(page) {
                // A live event may race with the durable page response. It
                // is evidence too and must not be discarded.
                proof.record(&frame, &self.binding.session_id);
                if proof.settled() {
                    return Ok(None);
                }
                continue;
            }
            if frame.get("error").is_some() {
                if proof.settled() {
                    return Ok(None);
                }
                return Err(classify_msp_error(&frame));
            }
            return frame
                .get("result")
                .cloned()
                .ok_or(Failure::ProviderRefused)
                .map(Some);
        }
    }

    fn page_evidence(&mut self, proof: &mut TurnProof, deadline: Instant) -> Result<(), Failure> {
        let mut cursor: Option<String> = None;
        loop {
            let mut params = json!({
                "sessionId": self.binding.session_id,
                "direction": "backward",
                "limit": 1000
            });
            if let Some(cursor) = &cursor {
                params["cursor"] = Value::String(cursor.clone());
            }
            let page = self.request("view/page", params)?;
            let Some(result) = self.await_page_result(page, proof, deadline)? else {
                return Ok(());
            };
            cursor = record_page_events(&result, &self.binding.session_id, proof)?;
            if proof.settled() || cursor.is_none() {
                return Ok(());
            }
        }
    }

    fn handle_start_ack(
        &mut self,
        frame: &Value,
        proof: &mut TurnProof,
        replay: bool,
        paged: &mut bool,
        deadline: Instant,
    ) -> Result<(), Outcome> {
        if frame.get("error").is_some() {
            let failure = classify_msp_error(frame);
            return Err(match failure {
                Failure::RequestConflict | Failure::IdentityMismatch => Outcome::Refused(failure),
                _ => Outcome::InDoubt(failure),
            });
        }
        let Some(result) = frame.get("result") else {
            return Err(Outcome::InDoubt(Failure::ProviderRefused));
        };
        if !proof.ack(result) {
            return Err(Outcome::InDoubt(Failure::ProviderRefused));
        }
        if replay && !*paged {
            *paged = true;
            if self.page_evidence(proof, deadline).is_err() {
                return Err(proof
                    .outcome()
                    .unwrap_or(Outcome::InDoubt(Failure::PriorAttemptUncertain)));
            }
        }
        Ok(())
    }
}

fn record_page_events(
    result: &Value,
    session_id: &str,
    proof: &mut TurnProof,
) -> Result<Option<String>, Failure> {
    let Some(events) = result.get("events").and_then(Value::as_array) else {
        return Err(Failure::ProviderRefused);
    };
    for event in events {
        proof.record(event, session_id);
    }
    Ok(result
        .get("nextCursor")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

impl MspEngine for SystemMspHost {
    fn submit(
        &mut self,
        session_id: &str,
        command_id: &str,
        _request_hash: &str,
        text_value: &str,
        replay: bool,
        timeout: Duration,
    ) -> Outcome {
        if session_id != self.binding.session_id {
            return Outcome::Refused(Failure::IdentityMismatch);
        }
        let deadline = Instant::now() + timeout;
        let rpc_id = match self.request(
            "turn/start",
            json!({
                "sessionId": session_id,
                "commandId": command_id,
                "input": [{"type":"text","text":text_value}],
                "ifBusy": "queue"
            }),
        ) {
            Ok(id) => id,
            // `request` writes directly to MSP stdio. A write error cannot
            // prove that Muse did not durably accept the command.
            Err(_) => return Outcome::InDoubt(Failure::PriorAttemptUncertain),
        };
        let mut proof = TurnProof::new(command_id, text_value);
        let mut paged = false;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Ok(frame) = self.events.recv_timeout(remaining) else {
                return Outcome::InDoubt(Failure::TimedOut);
            };
            if frame.get("id").and_then(Value::as_u64) == Some(rpc_id) {
                if let Err(outcome) =
                    self.handle_start_ack(&frame, &mut proof, replay, &mut paged, deadline)
                {
                    return outcome;
                }
            } else {
                proof.record(&frame, session_id);
            }
            if let Some(outcome) = proof.outcome() {
                return outcome;
            }
        }
        Outcome::InDoubt(Failure::TimedOut)
    }
}

impl Drop for SystemMspHost {
    fn drop(&mut self) {
        let _ = self.stdin.flush();
        let _ = &self.child;
    }
}

pub(super) fn classify_msp_error(frame: &Value) -> Failure {
    let kind = text(frame, &["error", "data", "kind"]);
    let reason = text(frame, &["error", "data", "reason"]);
    match (kind, reason) {
        (Some("commandRejected"), Some("command_id_conflict" | "commandIdConflict"))
        | (Some("command_id_conflict" | "commandIdConflict"), _) => Failure::RequestConflict,
        (
            Some(
                "sessionInUse"
                | "sessionNotFound"
                | "sessionAmbiguous"
                | "sessionNotLoaded"
                | "sessionStreamMismatch"
                | "wrong_session",
            ),
            _,
        ) => Failure::IdentityMismatch,
        _ => Failure::ProviderRefused,
    }
}

#[derive(Default)]
struct Evidence {
    user: bool,
    terminal: Option<String>,
}

pub(super) struct TurnProof {
    command_id: String,
    prompt: String,
    turn_id: Option<String>,
    turns: HashMap<String, Evidence>,
    rejected_turns: HashSet<String>,
}

impl TurnProof {
    pub(super) fn new(command_id: &str, prompt: &str) -> Self {
        Self {
            command_id: command_id.to_owned(),
            prompt: prompt.to_owned(),
            turn_id: None,
            turns: HashMap::new(),
            rejected_turns: HashSet::new(),
        }
    }

    pub(super) fn ack(&mut self, result: &Value) -> bool {
        let valid = text(result, &["commandId"]) == Some(self.command_id.as_str())
            && text(result, &["status"]) == Some("accepted");
        let max_turn_id =
            MAX_RECEIPT_ID.saturating_sub(MUSE_RECEIPT_PREFIX.len() + self.command_id.len() + 1);
        let Some(turn_id) =
            text(result, &["turnId"]).filter(|value| super::super::printable(value, max_turn_id))
        else {
            return false;
        };
        if !valid || self.turn_id.as_deref().is_some_and(|old| old != turn_id) {
            return false;
        }
        self.turn_id = Some(turn_id.to_owned());
        true
    }

    pub(super) fn record(&mut self, frame: &Value, session_id: &str) {
        let method = text(frame, &["method"]);
        let params = frame.get("params").unwrap_or(&Value::Null);
        if text(params, &["sessionId"]) != Some(session_id) {
            return;
        }
        match method {
            Some("item/completed") => {
                let Some(turn_id) = text(params, &["item", "turnId"]) else {
                    return;
                };
                let evidence = self.turns.entry(turn_id.into()).or_default();
                match text(params, &["item", "kind"]) {
                    Some("userMessage")
                        if text(params, &["item", "commandId"])
                            == Some(self.command_id.as_str())
                            && text(params, &["item", "status"]) == Some("completed")
                            && text(params, &["item", "text"]) == Some(self.prompt.as_str()) =>
                    {
                        evidence.user = true;
                    }
                    _ => {}
                }
            }
            Some("turn/completed") => {
                if let (Some(turn_id), Some(terminal)) =
                    (text(params, &["turnId"]), text(params, &["terminal"]))
                {
                    self.turns.entry(turn_id.into()).or_default().terminal = Some(terminal.into());
                }
            }
            Some("turn/unqueued")
                if text(params, &["commandId"]) == Some(self.command_id.as_str()) =>
            {
                if let Some(turn_id) = text(params, &["turnId"]) {
                    self.rejected_turns.insert(turn_id.into());
                }
            }
            _ => {}
        }
    }

    pub(super) fn receipt(&self) -> Option<String> {
        let turn_id = self.turn_id.as_deref()?;
        let evidence = self.turns.get(turn_id)?;
        evidence
            .user
            .then(|| format!("{MUSE_RECEIPT_PREFIX}{}:{turn_id}", self.command_id))
    }

    fn terminal_failure(&self) -> bool {
        let Some(turn_id) = self.turn_id.as_deref() else {
            return false;
        };
        self.rejected_turns.contains(turn_id)
            || self
                .turns
                .get(turn_id)
                .and_then(|evidence| evidence.terminal.as_deref())
                .is_some_and(|terminal| terminal != "completed")
    }

    fn settled(&self) -> bool {
        self.receipt().is_some() || self.terminal_failure()
    }

    fn was_unqueued(&self) -> bool {
        self.turn_id
            .as_deref()
            .is_some_and(|turn_id| self.rejected_turns.contains(turn_id))
    }

    pub(super) fn outcome(&self) -> Option<Outcome> {
        // Muse may fail or cancel model generation after it has durably
        // accepted and recorded the exact user message. That is still a
        // successful Relay delivery. An authoritative unqueue is different:
        // it retracts the accepted handoff and must win over stale evidence.
        if self.was_unqueued() {
            return Some(Outcome::InDoubt(Failure::ProviderRefused));
        }
        if let Some(receipt_id) = self.receipt() {
            return Some(Outcome::Delivered { receipt_id });
        }
        self.terminal_failure()
            .then_some(Outcome::InDoubt(Failure::ProviderRefused))
    }
}
