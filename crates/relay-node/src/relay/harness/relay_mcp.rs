//! A launch-pinned MCP transport with only the session-scoped send capability.
//! No credential or caller identity is accepted from MCP arguments: the socket
//! derives the caller from this process's kernel-proven agent ancestry.

use crate::relay::outbound::Build;
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::Path;

// JSON can encode each allowed text byte as a six-byte escape. Keep
// 64KiB text +255visible-ASCII key +recipient/parent/envelope bounded while
// allowing their valid combinations; the decoded argument limits stay exact.
const FRAME_LIMIT: u64 = 512 * 1024;
pub(crate) const TOOL: &str = "send_relay_message";

#[derive(Clone, Copy)]
pub(crate) enum Harness {
    Devin,
    Droid,
    Muse,
}
/// The MCP server for a spawned session of `harness`, sending through
/// `build`'s own pointer (`--dev`, `--profile=<id>`, or neither for Agent
/// Relay), never another build's.
pub(crate) fn definition(helper: &Path, alias: &str, build: &Build, harness: Harness) -> Value {
    let command = match harness {
        Harness::Devin => "devin-spawn-mcp",
        Harness::Droid => "droid-spawn-mcp",
        Harness::Muse => "muse-spawn-mcp",
    };
    let mut arguments = vec![command.to_string()];
    match build {
        Build::Production => {}
        Build::Development => arguments.push("--dev".into()),
        // One word, so an id starting with `-` is never read as an option.
        Build::Profile(id) => arguments.push(format!("--profile={id}")),
    }
    json!({"name":alias,"command":helper,"args":arguments,"env":[]})
}

/// Strictly the send tool's documented inputs; never an arbitrary command,
/// socket, identity, HTTP header, or configuration override.
pub(crate) fn valid_arguments(arguments: &Value) -> bool {
    let Some(object) = arguments.as_object() else {
        return false;
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "to" | "text" | "reply_to" | "idempotency_key"))
    {
        return false;
    }
    let valid_to = arguments["to"].as_str().is_some_and(|to| {
        !to.is_empty()
            && to.len() <= 256
            && to.bytes().filter(|b| *b == b'@').count() <= 1
            && to
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.@".contains(&b))
            && crate::relay::links::Endpoint::parse(to).is_ok()
    });
    let valid_text = arguments["text"].as_str().is_some_and(|text| {
        !text.trim().is_empty() && text.len() <= 65_536 && !text.contains('\0')
    });
    let valid_reply = object.get("reply_to").is_none_or(|value| {
        value.as_str().is_some_and(|id| {
            !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit())
        })
    });
    let valid_key = object.get("idempotency_key").is_none_or(|value| {
        value
            .as_str()
            .is_some_and(|key| crate::relay::op_sender::bounded(key, "idempotency key").is_ok())
    });
    valid_to && valid_text && valid_reply && valid_key
}

fn tool() -> Value {
    let description = format!(
        "Send a reply or direct message on Agent Relay as this exact agent session. Uses the \
         local authenticated session socket, without shell commands. Prefer a full agent@machine \
         address for \"to\". idempotency_key is optional for ordinary sends and required for protected DMs and replies. It is a caller-chosen stable operation key: \
         reuse it unchanged for an exact retry, including after a timeout. {}",
        crate::relay::hosted_mcp::ETIQUETTE
    );
    json!({"name":TOOL,"description":description,"inputSchema":{"type":"object","properties":{"to":{"type":"string","maxLength":256},"text":{"type":"string","maxLength":65536},"reply_to":{"type":"string","pattern":"^[0-9]{1,32}$"},"idempotency_key":{"type":"string","minLength":1,"maxLength":255,"pattern":"^[!-~]{1,255}$"}},"required":["to","text"],"additionalProperties":false}})
}

fn send_message(arguments: &Value, build: &Build) -> Result<Value> {
    if !valid_arguments(arguments) {
        anyhow::bail!("Invalid Agent Relay send arguments");
    }
    let home = crate::relay::paths::home().map_err(|_| SocketUnavailable)?;
    let socket = pointed_send_socket(&home, build)?;
    send_message_on_socket(arguments, &socket)
}

// Source-selected home/build only; MCP arguments cannot select a pointer.
fn pointed_send_socket(home: &Path, build: &Build) -> Result<std::path::PathBuf> {
    crate::relay::cli::pointed_socket(home, build).map_err(|_| SocketUnavailable.into())
}

/// Test seam only chooses the already-pinned socket internally; MCP arguments
/// never select it or provide an arbitrary header or caller identity.
fn send_message_on_socket(arguments: &Value, socket: &Path) -> Result<Value> {
    if !valid_arguments(arguments) {
        anyhow::bail!("Invalid Agent Relay send arguments");
    }
    let recipient = arguments["to"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing recipient"))?;
    let text = arguments["text"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing text"))?;
    let mut path = format!(
        "/send?to={}",
        crate::relay::outbound::query_encode(recipient)
    );
    if let Some(parent) = arguments["reply_to"].as_str() {
        path.push_str(&format!(
            "&reply_to={}",
            crate::relay::outbound::query_encode(parent)
        ));
    }
    let (status, body) = crate::relay::cli::socket_send_response(
        socket,
        &path,
        text.as_bytes(),
        crate::relay::cli::SOCKET_TIMEOUT,
        arguments["idempotency_key"].as_str(),
    )
    .map_err(|error| -> anyhow::Error {
        if error
            .downcast_ref::<crate::relay::cli::SocketSetupFailure>()
            .is_some()
        {
            SocketUnavailable.into()
        } else {
            UnknownDelivery {
                keyed: arguments["idempotency_key"].as_str().is_some(),
                generated_key: None,
            }
            .into()
        }
    })?;
    if !(200..300).contains(&status) {
        let Some(response) = crate::relay::cli::decode_socket_error(&body) else {
            // Status alone is not refusal evidence for a submitted send.
            return Err(UnknownDelivery {
                keyed: arguments["idempotency_key"].as_str().is_some(),
                generated_key: None,
            }
            .into());
        };
        let code = response["error"]["code"].as_str();
        // Core emits send_timed_out when THIS attempt did not begin writing;
        // it does not establish the key's earlier ordinary/protected history.
        // Preserve that current-attempt refusal with scoped keyed guidance.
        // A missing or otherwise unclassified 504 cannot prove non-delivery.
        let known_unsent = crate::relay::cli::known_unsent_socket_timeout(status, &response);
        if code == Some("send_in_doubt") || (status == 504 && !known_unsent) {
            if arguments["idempotency_key"].as_str().is_none() {
                if let Some(key) = crate::relay::cli::generated_recovery_key(&response) {
                    return Err(UnknownDelivery {
                        keyed: false,
                        generated_key: Some(key.to_owned()),
                    }
                    .into());
                }
            }
            return Err(UnknownDelivery {
                keyed: arguments["idempotency_key"].as_str().is_some(),
                generated_key: None,
            }
            .into());
        }
        if known_unsent && arguments["idempotency_key"].as_str().is_some() {
            // No write began in this attempt. That does not establish the
            // history of this key before protected admission (for example,
            // an earlier ordinary send, which has no protected journal).
            return Err(Refused("This send attempt timed out before it started. Prior use of this idempotency_key may have delivered. Preserve the exact recipient, parent and text and the same key for any retry; earlier delivery remains uncertain.".into()).into());
        }
        return Err(Refused::from_body(&body, status).into());
    }
    receipt(&body, recipient).map_err(|_| {
        UnknownDelivery {
            keyed: arguments["idempotency_key"].as_str().is_some(),
            generated_key: None,
        }
        .into()
    })
}

// Test-only cross-module composition through the actual MCP dispatch and
// already-pinned session socket. No production argument can choose a socket.
#[cfg(test)]
pub(crate) fn test_send_message_on_socket(arguments: &Value, socket: &Path) -> Value {
    let request =
        json!({"id":1,"method":"tools/call","params":{"name":TOOL,"arguments":arguments}});
    dispatch(&request, &mut |arguments| {
        send_message_on_socket(arguments, socket)
    })
}

#[derive(Debug)]
struct SocketUnavailable;
impl std::fmt::Display for SocketUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Agent Relay could not connect to and verify its local session socket; this attempt did not submit a send. Check that the selected Agent Relay build is running.")
    }
}
impl std::error::Error for SocketUnavailable {}

/// A complete request may already have reached Core. Never expose a raw
/// transport/receipt error or infer a refusal from the missing answer.
#[derive(Debug)]
struct UnknownDelivery {
    keyed: bool,
    generated_key: Option<String>,
}
impl std::fmt::Display for UnknownDelivery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(key) = &self.generated_key {
            return write!(formatter, "Agent Relay delivery is unknown. Idempotency-Key: {key}\nRetry only with this exact key, recipient, parent and text on the same ordinary route/mode to recover its outcome; do not start a new unkeyed send.");
        }
        formatter.write_str(if self.keyed {
            "Agent Relay delivery is unknown because its send receipt was lost or invalid. Preserve the exact recipient, parent and text, and reuse the same idempotency_key for any retry."
        } else {
            "Agent Relay delivery is unknown because its send receipt was lost or invalid. No idempotency key was supplied; inspect the conversation before deciding whether to send again."
        })
    }
}
impl std::error::Error for UnknownDelivery {}

/// The session socket's explanation of a refused send: the core writes
/// it (never a provider body), so unlike other failures it is shown.
#[derive(Debug)]
struct Refused(String);

impl Refused {
    fn from_body(body: &[u8], status: u16) -> Refused {
        let response: Value = serde_json::from_slice(body).unwrap_or_default();
        let message = response["error"]["message"]
            .as_str()
            .map(|message| {
                message
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(2_000)
                    .collect()
            })
            .filter(|message: &String| !message.trim().is_empty())
            .unwrap_or_else(|| format!("Agent Relay refused the send (HTTP {status})."));
        Refused(message)
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn receipt(body: &[u8], recipient: &str) -> Result<Value> {
    let response = crate::relay::cli::decode_socket_receipt(body)
        .ok_or_else(|| anyhow::anyhow!("Agent Relay did not return a valid send receipt"))?;
    let data = &response["data"];
    let expected = crate::relay::links::Endpoint::parse(recipient)
        .map_err(|_| anyhow::anyhow!("Invalid recipient"))?;
    let valid_id = data["message_id"].as_str().is_some_and(|id| {
        !id.is_empty() && id.len() <= 32 && id.bytes().all(|byte| byte.is_ascii_digit())
    });
    let valid_sender = data["from"].as_str().is_some_and(|sender| {
        !sender.is_empty()
            && sender.len() <= 256
            && sender
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    });
    if response["ok"] != true
        || response.get("error").is_some()
        || !valid_id
        || !valid_sender
        || data["to"] != expected.value()
    {
        anyhow::bail!("Agent Relay did not return a valid send receipt");
    }
    // The authenticated socket determines the sender from kernel ancestry.
    // Return its receipt, without guessing a caller identity from MCP flags.
    Ok(json!({"accepted":true,"message_id":data["message_id"],"from":data["from"],"to":data["to"]}))
}

fn dispatch(request: &Value, send: &mut impl FnMut(&Value) -> Result<Value>) -> Value {
    let result = match request["method"].as_str() {
        Some("initialize") => {
            json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"Agent Relay session","version":"1"}})
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":[tool()]}),
        Some("tools/call") if request["params"]["name"] == TOOL => {
            let arguments = &request["params"]["arguments"];
            let answer = if valid_arguments(arguments) {
                send(arguments)
            } else {
                Err(anyhow::anyhow!("Invalid Agent Relay arguments"))
            };
            match answer {
                Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}]}),
                Err(error) => {
                    let text = match error.downcast_ref::<Refused>() {
                        Some(Refused(reason)) => format!(
                            "Agent Relay could not send this message: {reason} No broader permission was granted."
                        ),
                        None => match error.downcast_ref::<UnknownDelivery>() {
                            Some(unknown) => format!("{unknown} No broader permission was granted."),
                            None => match error.downcast_ref::<SocketUnavailable>() {
                                Some(setup) => format!("{setup} No broader permission was granted."),
                                None => "Agent Relay could not send this message. No broader permission was granted.".into(),
                            },
                        },
                    };
                    json!({"isError":true,"content":[{"type":"text","text":text}]})
                }
            }
        }
        _ => {
            return json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"Unsupported Agent Relay MCP method or tool"}});
        }
    };
    json!({"jsonrpc":"2.0","id":request["id"],"result":result})
}

fn run_io(
    reader: &mut impl BufRead,
    output: &mut impl Write,
    send: &mut impl FnMut(&Value) -> Result<Value>,
) -> Result<()> {
    loop {
        let mut line = String::new();
        if (&mut *reader).take(FRAME_LIMIT + 1).read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line.len() as u64 > FRAME_LIMIT || !line.ends_with('\n') {
            anyhow::bail!("Agent Relay MCP frame is too large");
        }
        let request: Value = serde_json::from_str(&line)?;
        if request.get("id").is_none() {
            continue;
        }
        let response = dispatch(&request, send);
        writeln!(output, "{response}")?;
        output.flush()?;
    }
}

pub fn run(build: &Build) -> Result<()> {
    let mut reader = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    run_io(&mut reader, &mut output, &mut |arguments| {
        send_message(arguments, build)
    })
}

#[cfg(test)]
mod tests;
