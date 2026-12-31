//! Control-socket request handling and turn state machine for the detached
//! Devin ACP host.

use anyhow::Result;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

const MAX_MESSAGES: usize = 4096;

/// A control connection whose request line has not all arrived.
pub(super) struct Control {
    stream: UnixStream,
    line: Vec<u8>,
    deadline: Instant,
}

/// The longest request line a control client may send.
const CONTROL_LINE_LIMIT: usize = 131_072;
/// How long a control client has to send its request line.
const CONTROL_READ_BUDGET: Duration = Duration::from_secs(1);
/// How many control clients may wait on their request line at once; the
/// relay sends one request at a time, so more are dropped.
const CONTROL_PENDING_LIMIT: usize = 64;

/// Accepts control connections and answers every request whose line has
/// arrived, without waiting on any client: a client that has not written
/// yet stays in `pending` until its line arrives or its budget runs out, so
/// one silent client never holds up ACP frames or another request.
pub(super) fn accept_control(
    listener: &UnixListener,
    pending: &mut Vec<Control>,
    engine: &mut Engine,
) -> Result<bool> {
    while let Ok((stream, _)) = listener.accept() {
        if !crate::relay::peer::peer_credentials(&stream)
            .is_ok_and(|p| p.uid == crate::relay::peer::current_uid())
        {
            continue;
        }
        // macOS hands an accepted socket the listener's non-blocking mode and
        // Linux does not; set it either way, since reads below must not wait.
        stream.set_nonblocking(true)?;
        if pending.len() >= CONTROL_PENDING_LIMIT {
            continue;
        }
        pending.push(Control {
            stream,
            line: Vec::new(),
            deadline: Instant::now() + CONTROL_READ_BUDGET,
        });
    }
    let now = Instant::now();
    let mut index = 0;
    while index < pending.len() {
        let expired = now >= pending[index].deadline;
        match read_control(&mut pending[index]) {
            ControlRead::Waiting if !expired => index += 1,
            ControlRead::Waiting | ControlRead::Dropped => {
                pending.swap_remove(index);
            }
            // A line is answered even when this pass came after the budget:
            // the client wrote in time if the host itself was slow to read.
            ControlRead::Line(line) => {
                let mut control = pending.swap_remove(index);
                if answer_control_line(&mut control.stream, &line, engine) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn answer_control_line(stream: &mut UnixStream, line: &[u8], engine: &mut Engine) -> bool {
    let Ok(request) = serde_json::from_slice::<Value>(line) else {
        return false;
    };
    let response = engine.request(&request);
    // The answer is one short line; give a slow reader a moment.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(CONTROL_READ_BUDGET));
    let _ = writeln!(stream, "{response}");
    // Nothing after the stop is answered: a prompt accepted now would never
    // be sent. Its client reads a closed connection instead.
    request["op"] == "stop"
}

enum ControlRead {
    Waiting,
    Line(Vec<u8>),
    Dropped,
}

fn read_control(control: &mut Control) -> ControlRead {
    let mut chunk = [0u8; 8192];
    loop {
        match control.stream.read(&mut chunk) {
            Ok(0) => return ControlRead::Dropped,
            Ok(read) => {
                control.line.extend_from_slice(&chunk[..read]);
                if let Some(end) = control.line.iter().position(|b| *b == b'\n') {
                    if end > CONTROL_LINE_LIMIT {
                        return ControlRead::Dropped;
                    }
                    control.line.truncate(end);
                    return ControlRead::Line(std::mem::take(&mut control.line));
                }
                if control.line.len() > CONTROL_LINE_LIMIT {
                    return ControlRead::Dropped;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return ControlRead::Waiting
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return ControlRead::Dropped,
        }
    }
}

pub(super) struct Turn {
    hash: String,
    text: String,
    status: &'static str,
}

#[derive(Default)]
pub(super) struct Engine {
    pub(super) turns: BTreeMap<String, Turn>,
    pub(super) queue: VecDeque<String>,
    pub(super) active: Option<String>,
    pub(super) relay_server: Option<String>,
}

impl Engine {
    pub(super) fn request(&mut self, request: &Value) -> Value {
        match request["op"].as_str() {
            Some("status") => json!({"state":if self.active.is_some(){"working"}else{"idle"}}),
            Some("stop") => json!({"status":"stopped"}),
            Some("receipt") => json!({"receipt": request["id"].as_str()
                .and_then(|id| self.turns.get(id)).map(|turn| turn.status)}),
            Some("prompt") => self.prompt(request),
            _ => json!({"status":"refused"}),
        }
    }

    fn prompt(&mut self, request: &Value) -> Value {
        let Some(id) = request["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
        else {
            return json!({"status":"refused"});
        };
        let Some(text) = request["text"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 65_536)
        else {
            return json!({"status":"refused"});
        };
        let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
        if let Some(turn) = self.turns.get(id) {
            return json!({"status":if turn.hash==hash {turn.status}else{"refused"}});
        }
        if self.turns.len() >= MAX_MESSAGES {
            return json!({"status":"refused"});
        }
        self.turns.insert(
            id.into(),
            Turn {
                hash,
                text: text.into(),
                status: "accepted",
            },
        );
        self.queue.push_back(id.into());
        json!({"status":"accepted"})
    }

    pub(super) fn next(&mut self, session: &str) -> Option<Value> {
        if self.active.is_some() {
            return None;
        }
        let id = self.queue.pop_front()?;
        let text = self.turns.get(&id)?.text.clone();
        let text = self.relay_server.as_ref().map_or_else(|| text.clone(), |server| format!("Agent Relay transport: use the private MCP server {server} tool send_relay_message for relay replies (to, text, optional numeric reply_to). This replaces any agent-relay-sessions MCP or shell reply instructions below. Only this pinned send tool can be approved without full access. Preserve the requested recipient and reply_to.\n\n{text}"));
        self.active = Some(id.clone());
        Some(
            json!({"jsonrpc":"2.0","id":format!("prompt:{id}"),"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":text}]}}),
        )
    }

    pub(super) fn observe(&mut self, frame: &Value) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if frame["id"].as_str() == Some(&format!("prompt:{active}"))
            && frame.get("method").is_none()
        {
            if let Some(turn) = self.turns.get_mut(active) {
                turn.status = if frame.get("error").is_none() {
                    "delivered"
                } else {
                    "in_doubt"
                };
                turn.text.clear();
            }
            self.active = None;
        } else if frame["method"] == "session/update"
            && frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            if let Some(turn) = self.turns.get_mut(active) {
                turn.status = "delivered";
            }
        }
    }

    pub(super) fn uncertain(&mut self) {
        if let Some(id) = self.active.take() {
            if let Some(turn) = self.turns.get_mut(&id) {
                turn.status = "in_doubt";
            }
        }
    }
}
