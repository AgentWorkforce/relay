//! The probe's self-limiting session-socket commands: `send`,
//! `agents`, `whoami`, `register`, `read`, `fetch-attachment`,
//! `connect-send` and `subscribe-channel`.
//!
//! Codex's execpolicy rules match a command by its leading words only, so
//! a rule for `socket-request --socket <sock>` let anything after the
//! socket through: a relayed (untrusted) message could steer Codex into
//! `--method PATCH --path /settings` with no prompt. Each command here fixes
//! its method and route itself and takes only the arguments that route
//! needs, every one of them validated and percent-encoded into the query,
//! so a rule that allows the command's leading words reaches that one route
//! and nothing else (`codex::stop_hook::SandboxRules`). The hints Agent
//! Relay hands a session name these commands (`outbound::reply_hint` and
//! the rest), and `socket-request` stays, without a rule, for people
//! and debugging.

use crate::relay::daemon::SafeError;
use crate::relay::outbound::{query_encode, shell_quote};
use anyhow::Result;
use std::path::Path;

/// Who a `send` goes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recipient {
    /// An agent by name (`--to`).
    To(String),
    /// An exact `agent@machine` address (`--address`).
    Address(String),
    /// A channel (`--channel`), optionally a thread in it.
    Channel(String),
}

/// One self-limiting session-socket command, as its arguments were given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionCommand {
    /// `send`: `POST /send` to one recipient, optionally replying
    /// beneath a message (`--reply-to`) or in a channel thread (`--thread`).
    Send {
        recipient: Recipient,
        reply_to: Option<String>,
        thread: Option<String>,
        /// A delegate's structured owner approval (`--owner-approval`), a
        /// JSON object passed through to Relaycast as given.
        owner_approval: Option<String>,
        /// The session's send token, as its reply command names it
        /// (`--session-token`, `relay::session_tokens`).
        session_token: Option<String>,
    },
    /// `agents`: `GET /agents`.
    Agents,
    /// `whoami`: `GET /whoami`.
    Whoami,
    /// `webhook [--revoke]`: `POST` (or, with `revoke`, `DELETE`)
    /// `/webhooks`, creating or deleting the calling session's own inbound
    /// webhook. Not in [`ALLOWED_SUBCOMMANDS`]: its secret lets anyone who
    /// holds it inject into the session, so a relayed message must not be
    /// able to have a sandboxed session mint one without a person approving.
    Webhook {
        revoke: bool,
    },
    /// `register`: `POST /register`, identifying only the calling process.
    Register {
        name: Option<String>,
        description: Option<String>,
        mcp: Option<String>,
    },
    /// `read <ref>`: `GET /messages?ref=<ref>`.
    Read {
        message_ref: String,
    },
    SentDeliveries {
        message_id: String,
    },
    /// `fetch-attachment <file-id>`: `POST /attachments/fetch`.
    FetchAttachment {
        file_id: String,
    },
    /// `connect-send [--to <name>]`: `POST /connect/send`.
    ConnectSend {
        to: Option<String>,
    },
    /// `subscribe-channel <channel> [--remove]`: `POST` (or, with
    /// `remove`, `DELETE`) `/channels/subscribe`, joining or leaving one
    /// channel as the calling session.
    SubscribeChannel {
        channel: String,
        remove: bool,
    },
    /// `subscribe-channel <channel> --create [--topic <text>]`: `POST
    /// /channels`, creating the channel and joining it (an existing one is
    /// joined) as the calling session.
    CreateChannel {
        channel: String,
        topic: Option<String>,
    },
}

/// The one request a [`SessionCommand`] makes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRequest {
    pub method: &'static str,
    /// The route and its query, every value percent-encoded.
    pub path: String,
}

impl SessionRequest {
    /// The route without its query.
    pub fn route(&self) -> &str {
        self.path.split('?').next().unwrap_or(&self.path)
    }
}

/// The subcommands Codex's sandbox rules allow (`SandboxRules`), each only
/// on this core's own session socket.
pub const ALLOWED_SUBCOMMANDS: [&str; 8] = [
    "send",
    "agents",
    "whoami",
    "register",
    "read",
    "fetch-attachment",
    "connect-send",
    "subscribe-channel",
];

/// The longest name, address, channel or id accepted.
const MAX_FIELD: usize = 200;

/// A caller-chosen operation key, unchanged on the fixed HTTP header.
/// Shared with the tool and socket sender: never trim, normalize or mint one.
pub(crate) fn parse_idempotency_key(value: &str) -> std::result::Result<String, String> {
    crate::relay::op_sender::bounded(value, "idempotency key")
        .map(|()| value.to_string())
        .map_err(|_| "--idempotency-key takes 1 to 255 visible ASCII bytes.".to_string())
}

/// The longest `--owner-approval` accepted once percent-encoded, well
/// inside the session socket's 64 KiB header limit.
const MAX_ENCODED_OWNER_APPROVAL: usize = 48 * 1024;

/// The longest channel topic accepted, in characters.
const MAX_TOPIC: usize = 500;

fn refuse(message: &str) -> anyhow::Error {
    SafeError(message.to_string()).into()
}

/// A name or the machine part of an address: one word with nothing that
/// means something in a URL path or query. Every value is percent-encoded
/// anyway; this refuses early what no relay name holds.
fn plain_word(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= MAX_FIELD
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "/?#&=%\\@\"'`".contains(c))
}

/// An agent name as `--to` takes it: `alice` or `@alice`.
fn valid_name(value: &str) -> bool {
    plain_word(value.strip_prefix('@').unwrap_or(value))
}

/// `agent@machine`, as `links::Endpoint::parse` reads one: an `@` neither
/// first nor last. Relaycast addresses may hold more than one
/// (`x@ops@new-desk`); every part between them is a plain word.
fn valid_address(value: &str) -> bool {
    // Each part is bounded by `plain_word`; the whole is not, as Relaycast
    // publishes long names' addresses.
    value.contains('@') && value.split('@').all(plain_word)
}

/// A channel as a session writes it: `swarm` or `#swarm`.
fn valid_channel(value: &str) -> bool {
    plain_word(value.strip_prefix('#').unwrap_or(value))
}

impl SessionCommand {
    /// The subcommand's name.
    pub fn name(&self) -> &'static str {
        match self {
            SessionCommand::Send { .. } => "send",
            SessionCommand::Agents => "agents",
            SessionCommand::Whoami => "whoami",
            SessionCommand::Webhook { .. } => "webhook",
            SessionCommand::Register { .. } => "register",
            SessionCommand::Read { .. } => "read",
            SessionCommand::SentDeliveries { .. } => "sent-deliveries",
            SessionCommand::FetchAttachment { .. } => "fetch-attachment",
            SessionCommand::ConnectSend { .. } => "connect-send",
            SessionCommand::SubscribeChannel { .. } | SessionCommand::CreateChannel { .. } => {
                "subscribe-channel"
            }
        }
    }

    /// Whether the command sends a body (`--body`, else standard input).
    pub fn sends_body(&self) -> bool {
        matches!(
            self,
            SessionCommand::Send { .. } | SessionCommand::ConnectSend { .. }
        )
    }

    /// The request this command makes, once its arguments are checked. The
    /// method and route are fixed by the command; only checked values reach
    /// the query.
    pub fn request(&self) -> Result<SessionRequest> {
        match self {
            SessionCommand::Send {
                recipient,
                reply_to,
                thread,
                owner_approval,
                session_token,
            } => send_request(
                recipient,
                reply_to.as_deref(),
                thread.as_deref(),
                owner_approval.as_deref(),
                session_token.as_deref(),
            ),
            SessionCommand::Agents => Ok(SessionRequest {
                method: "GET",
                path: "/agents".into(),
            }),
            SessionCommand::Whoami => Ok(SessionRequest {
                method: "GET",
                path: "/whoami".into(),
            }),
            SessionCommand::Webhook { revoke } => Ok(SessionRequest {
                method: if *revoke { "DELETE" } else { "POST" },
                path: "/webhooks".into(),
            }),
            SessionCommand::Register { .. } => {
                self.typed_body()?;
                Ok(SessionRequest {
                    method: "POST",
                    path: "/register".into(),
                })
            }
            SessionCommand::Read { message_ref } => {
                if message_ref.len() != 12 || !message_ref.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(refuse(
                        "Name the message by the 12-character ref on its first line.",
                    ));
                }
                Ok(SessionRequest {
                    method: "GET",
                    path: format!("/messages?ref={message_ref}"),
                })
            }
            SessionCommand::SentDeliveries { message_id } => {
                if !crate::relay::delivery::policy::is_plain_id(message_id) {
                    return Err(refuse("Use a sent message ID."));
                }
                Ok(SessionRequest {
                    method: "GET",
                    path: format!("/messages?sent_message_id={message_id}"),
                })
            }
            SessionCommand::FetchAttachment { file_id } => {
                if !crate::relay::delivery::policy::is_plain_id(file_id) {
                    return Err(refuse("Name the file by the id its message gave."));
                }
                Ok(SessionRequest {
                    method: "POST",
                    path: format!("/attachments/fetch?file_id={}", query_encode(file_id)),
                })
            }
            SessionCommand::ConnectSend { to } => match to {
                None => Ok(SessionRequest {
                    method: "POST",
                    path: "/connect/send".into(),
                }),
                Some(name) if valid_name(name) => Ok(SessionRequest {
                    method: "POST",
                    path: format!("/connect/send?to={}", query_encode(name)),
                }),
                Some(_) => Err(refuse(
                    "--to takes one participant name, with no spaces or URL characters.",
                )),
            },
            SessionCommand::SubscribeChannel { channel, remove } => {
                if !valid_channel(channel) {
                    return Err(refuse("Name one channel, with no spaces."));
                }
                Ok(SessionRequest {
                    method: if *remove { "DELETE" } else { "POST" },
                    path: format!("/channels/subscribe?channel={}", query_encode(channel)),
                })
            }
            SessionCommand::CreateChannel { channel, topic } => {
                if !valid_channel(channel) {
                    return Err(refuse("Name one channel, with no spaces."));
                }
                let mut path = format!("/channels?channel={}", query_encode(channel));
                if let Some(topic) = topic {
                    let plain = !topic.trim().is_empty()
                        && topic.chars().count() <= MAX_TOPIC
                        && !topic.chars().any(char::is_control);
                    if !plain {
                        return Err(refuse(
                            "--topic takes 1–500 characters, without control characters.",
                        ));
                    }
                    path.push_str(&format!("&topic={}", query_encode(topic)));
                }
                Ok(SessionRequest {
                    method: "POST",
                    path,
                })
            }
        }
    }

    /// A body constructed solely from this command's typed fields. No
    /// caller-supplied JSON, session id, target or process id is accepted:
    /// the server identifies the session from the kernel peer PID and UID.
    pub fn typed_body(&self) -> Result<Option<Vec<u8>>> {
        let SessionCommand::Register {
            name,
            description,
            mcp,
        } = self
        else {
            return Ok(None);
        };
        let mut fields = serde_json::Map::new();
        if let Some(name) = name {
            if crate::relay::agents::normalize_name(name).is_none() {
                return Err(refuse(
                    "Use 2–48 lowercase letters, digits and single dashes for --name.",
                ));
            }
            fields.insert("name".into(), name.clone().into());
        }
        if let Some(description) = description {
            if description.len() > 4096 || description.contains('\0') {
                return Err(refuse(
                    "--description takes at most 4096 bytes, without NUL characters.",
                ));
            }
            fields.insert("description".into(), description.clone().into());
        }
        if let Some(mcp) = mcp {
            if !crate::relay::hosted_mcp::valid_declaration(mcp) {
                return Err(refuse("--mcp takes agent-relay-sessions or none."));
            }
            fields.insert("mcp".into(), mcp.clone().into());
        }
        Ok(Some(serde_json::to_vec(&fields)?))
    }

    /// The arguments after `--socket <socket>`, as this command is typed.
    fn arguments(&self) -> Vec<&str> {
        match self {
            SessionCommand::Send {
                recipient,
                reply_to,
                thread,
                owner_approval,
                session_token,
            } => {
                let mut parts = match recipient {
                    Recipient::To(name) => vec!["--to", name.as_str()],
                    Recipient::Address(address) => vec!["--address", address.as_str()],
                    Recipient::Channel(channel) => vec!["--channel", channel.as_str()],
                };
                if let Some(parent) = reply_to {
                    parts.extend(["--reply-to", parent.as_str()]);
                }
                if let Some(thread) = thread {
                    parts.extend(["--thread", thread.as_str()]);
                }
                if let Some(approval) = owner_approval {
                    parts.extend(["--owner-approval", approval.as_str()]);
                }
                if let Some(token) = session_token {
                    parts.extend(["--session-token", token.as_str()]);
                }
                parts
            }
            SessionCommand::Agents | SessionCommand::Whoami => Vec::new(),
            SessionCommand::Webhook { revoke } => {
                if *revoke {
                    vec!["--revoke"]
                } else {
                    Vec::new()
                }
            }
            SessionCommand::Register {
                name,
                description,
                mcp,
            } => {
                let mut parts = Vec::new();
                if let Some(name) = name {
                    parts.extend(["--name", name.as_str()]);
                }
                if let Some(description) = description {
                    parts.extend(["--description", description.as_str()]);
                }
                if let Some(mcp) = mcp {
                    parts.extend(["--mcp", mcp.as_str()]);
                }
                parts
            }
            SessionCommand::Read { message_ref } => vec![message_ref.as_str()],
            SessionCommand::SentDeliveries { message_id } => vec![message_id.as_str()],
            SessionCommand::FetchAttachment { file_id } => vec![file_id.as_str()],
            SessionCommand::ConnectSend { to } => match to {
                Some(name) => vec!["--to", name.as_str()],
                None => Vec::new(),
            },
            SessionCommand::SubscribeChannel { channel, remove } => {
                let mut parts = vec![channel.as_str()];
                if *remove {
                    parts.push("--remove");
                }
                parts
            }
            SessionCommand::CreateChannel { channel, topic } => {
                let mut parts = vec![channel.as_str(), "--create"];
                if let Some(topic) = topic {
                    parts.extend(["--topic", topic.as_str()]);
                }
                parts
            }
        }
    }

    /// The shell command a hint hands a session: `executable relay <name>
    /// --socket <socket> …`, every word shell-quoted, with `--body` last
    /// when there is one. `None` when an argument would be refused (a name
    /// from a peer with a newline in it never reaches the hint).
    pub fn command_line(
        &self,
        executable: &Path,
        socket: &Path,
        body: Option<&str>,
    ) -> Option<String> {
        self.request().ok()?;
        let mut parts = vec![
            executable.to_str()?,
            self.name(),
            "--socket",
            socket.to_str()?,
        ];
        parts.extend(self.arguments());
        if let Some(body) = body.filter(|_| self.sends_body()) {
            parts.extend(["--body", body]);
        }
        Some(
            parts
                .iter()
                .map(|part| shell_quote(part))
                .collect::<Vec<_>>()
                .join(" "),
        )
    }
}

/// `send`: `POST /send` to one recipient, its query built only from
/// validated words.
fn send_request(
    recipient: &Recipient,
    reply_to: Option<&str>,
    thread: Option<&str>,
    owner_approval: Option<&str>,
    session_token: Option<&str>,
) -> Result<SessionRequest> {
    let mut query = match recipient {
        Recipient::To(name) if valid_name(name) => format!("to={}", query_encode(name)),
        Recipient::To(_) => {
            return Err(refuse(
                "--to takes one agent name, with no spaces or URL characters.",
            ))
        }
        Recipient::Address(address) if valid_address(address) => {
            format!("address={}", query_encode(address))
        }
        Recipient::Address(_) => return Err(refuse("--address takes one agent@machine address.")),
        Recipient::Channel(channel) if valid_channel(channel) => {
            format!("channel={}", query_encode(channel))
        }
        Recipient::Channel(_) => {
            return Err(refuse("--channel takes one channel name, with no spaces."))
        }
    };
    let channel = matches!(recipient, Recipient::Channel(_));
    if let Some(parent) = reply_to {
        if channel {
            return Err(refuse("A channel post takes --thread, not --reply-to."));
        }
        if !crate::relay::delivery::policy::is_plain_id(parent) {
            return Err(refuse("--reply-to takes the id of the message to answer."));
        }
        query.push_str(&format!("&reply_to={}", query_encode(parent)));
    }
    if let Some(thread) = thread {
        if !channel {
            return Err(refuse("--thread needs --channel."));
        }
        if !crate::relay::delivery::policy::is_plain_id(thread) {
            return Err(refuse("--thread takes the id of the thread to answer in."));
        }
        query.push_str(&format!("&thread_id={}", query_encode(thread)));
    }
    if let Some(approval) = owner_approval {
        if reply_to.is_some() || thread.is_some() {
            return Err(refuse(
                "--owner-approval goes on a direct message or channel post, not a reply.",
            ));
        }
        crate::relay::delegation::owner_approval_json(approval)
            .map_err(|reason| refuse(&reason))?;
        // Sent exactly as given: the core and Relaycast never alter it. It
        // rides in the request line, so its encoded form must fit the
        // socket's header limit with room to spare.
        let encoded = query_encode(approval);
        if encoded.len() > MAX_ENCODED_OWNER_APPROVAL {
            return Err(refuse(
                "--owner-approval is too large once encoded; send it compact (no extra whitespace).",
            ));
        }
        query.push_str(&format!("&owner_approval={encoded}"));
    }
    if let Some(token) = session_token {
        if !crate::relay::session_tokens::well_formed(token) {
            return Err(refuse(
                "--session-token takes the token your reply command names.",
            ));
        }
        query.push_str(&format!("&{}={token}", crate::relay::session_tokens::QUERY));
    }
    Ok(SessionRequest {
        method: "POST",
        path: format!("/send?{query}"),
    })
}

/// Runs `command` against `socket`: its one request, with `body` (or, for
/// a command that sends one, standard input) as the request body, printing
/// the socket's answer.
pub fn run(socket: &Path, command: &SessionCommand, body: Option<&str>) -> Result<()> {
    run_with_idempotency_key(socket, command, body, None)
}

/// The explicit caller key belongs only to `Send`. Generated commands remain
/// keyless for ordinary sends; their conditional protected-mode guidance tells
/// the caller to choose one stable key and reuse it. No key is minted here.
pub(crate) fn run_with_idempotency_key(
    socket: &Path,
    command: &SessionCommand,
    body: Option<&str>,
    idempotency_key: Option<&str>,
) -> Result<()> {
    // Constructing the standard-input handle does not read or lock it. The
    // shared implementation validates the command/key before invoking Read.
    run_with_idempotency_key_and_reader(
        socket,
        command,
        body,
        idempotency_key,
        &mut std::io::stdin(),
    )
}

fn run_with_idempotency_key_and_reader(
    socket: &Path,
    command: &SessionCommand,
    body: Option<&str>,
    idempotency_key: Option<&str>,
    reader: &mut dyn std::io::Read,
) -> Result<()> {
    if let Some(key) = idempotency_key {
        if !matches!(command, SessionCommand::Send { .. }) {
            return Err(refuse("--idempotency-key belongs only to send."));
        }
        parse_idempotency_key(key).map_err(|message| refuse(&message))?;
    }
    let request = command.request()?;
    let body = match body {
        Some(_) if !command.sends_body() => {
            return Err(refuse("This command takes no --body."));
        }
        Some(body) => body.as_bytes().to_vec(),
        None if command.sends_body() => {
            let mut body = Vec::new();
            reader.read_to_end(&mut body)?;
            body
        }
        None => command.typed_body()?.unwrap_or_default(),
    };
    let timeout = match command {
        SessionCommand::FetchAttachment { .. } => {
            crate::relay::files::FETCH_TIMEOUT.saturating_add(std::time::Duration::from_secs(10))
        }
        _ => crate::relay::cli::SOCKET_TIMEOUT,
    };
    if matches!(command, SessionCommand::Send { .. }) {
        crate::relay::cli::socket_send_exchange(
            socket,
            &request.path,
            &body,
            timeout,
            idempotency_key,
        )
    } else {
        crate::relay::cli::socket_exchange(socket, request.method, &request.path, &body, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_carries_a_well_formed_session_token_only() {
        let token = "ab".repeat(32);
        let with = |value: &str| SessionCommand::Send {
            recipient: Recipient::To("alice".into()),
            reply_to: Some("m1".into()),
            thread: None,
            owner_approval: None,
            session_token: Some(value.to_string()),
        };
        assert_eq!(
            with(&token).request().unwrap().path,
            format!("/send?to=alice&reply_to=m1&session_token={token}")
        );
        let line = with(&token)
            .command_line(Path::new("/probe"), Path::new("/run/relay.sock"), None)
            .unwrap();
        assert!(line.contains(&format!("--session-token {token}")), "{line}");
        for bad in ["", "short", "AB", "x&to=bob"] {
            assert!(with(bad).request().is_err(), "{bad:?}");
        }
    }

    fn send(recipient: Recipient) -> SessionCommand {
        SessionCommand::Send {
            recipient,
            reply_to: None,
            thread: None,
            owner_approval: None,
            session_token: None,
        }
    }

    #[test]
    fn registration_builds_only_typed_json_and_escapes_description() {
        let description = "Review \"release\"\nwith --path /settings and {\"target\":\"other\"}";
        let command = SessionCommand::Register {
            name: Some("Review-Bot".into()),
            description: Some(description.into()),
            mcp: Some("none".into()),
        };
        assert_eq!(
            command.request().unwrap(),
            SessionRequest {
                method: "POST",
                path: "/register".into()
            }
        );
        assert!(
            !command.sends_body(),
            "registration never reads arbitrary JSON from stdin"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&command.typed_body().unwrap().unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"name":"Review-Bot", "description":description, "mcp":"none"})
        );
        let empty = SessionCommand::Register {
            name: None,
            description: None,
            mcp: None,
        };
        assert_eq!(empty.typed_body().unwrap().unwrap(), b"{}");
        assert!(run(
            Path::new("/does-not-exist"),
            &command,
            Some("{\"target\":\"other\"}")
        )
        .unwrap_err()
        .to_string()
        .contains("no --body"));
    }

    #[test]
    fn registration_refuses_invalid_fields_before_socket_access() {
        for name in ["", "a", "bad name", "a--b", "../register", "x&target=other"] {
            let command = SessionCommand::Register {
                name: Some(name.into()),
                description: None,
                mcp: None,
            };
            assert!(command.request().is_err(), "{name:?}");
        }
        for description in ["x".repeat(4097), "a\0b".into()] {
            let command = SessionCommand::Register {
                name: None,
                description: Some(description),
                mcp: None,
            };
            assert!(command.request().is_err());
        }
        let command = SessionCommand::Register {
            name: None,
            description: None,
            mcp: Some("other-server".into()),
        };
        assert!(command.request().is_err());
    }

    #[test]
    fn each_command_makes_only_its_own_route() {
        let cases = [
            (
                send(Recipient::To("alice".into())),
                "POST",
                "/send?to=alice",
            ),
            (
                send(Recipient::To("@alice".into())),
                "POST",
                "/send?to=@alice",
            ),
            (
                send(Recipient::Address("alice@mac-1".into())),
                "POST",
                "/send?address=alice@mac-1",
            ),
            // Review on #2031: Relaycast addresses may hold more than one `@`.
            (
                send(Recipient::Address("x@ops@new-desk".into())),
                "POST",
                "/send?address=x@ops@new-desk",
            ),
            (
                SessionCommand::Send {
                    recipient: Recipient::To("alice".into()),
                    reply_to: Some("m1".into()),
                    thread: None,
                    owner_approval: None,
                    session_token: None,
                },
                "POST",
                "/send?to=alice&reply_to=m1",
            ),
            (
                SessionCommand::Send {
                    recipient: Recipient::Channel("#swarm".into()),
                    reply_to: None,
                    thread: Some("123".into()),
                    owner_approval: None,
                    session_token: None,
                },
                "POST",
                "/send?channel=%23swarm&thread_id=123",
            ),
            (SessionCommand::Agents, "GET", "/agents"),
            (SessionCommand::Whoami, "GET", "/whoami"),
            (
                SessionCommand::Webhook { revoke: false },
                "POST",
                "/webhooks",
            ),
            (
                SessionCommand::Webhook { revoke: true },
                "DELETE",
                "/webhooks",
            ),
            (
                SessionCommand::Register {
                    name: None,
                    description: None,
                    mcp: None,
                },
                "POST",
                "/register",
            ),
            (
                SessionCommand::Read {
                    message_ref: "0123456789ab".into(),
                },
                "GET",
                "/messages?ref=0123456789ab",
            ),
            (
                SessionCommand::FetchAttachment {
                    file_id: "file_1".into(),
                },
                "POST",
                "/attachments/fetch?file_id=file_1",
            ),
            (
                SessionCommand::ConnectSend { to: None },
                "POST",
                "/connect/send",
            ),
            (
                SessionCommand::SubscribeChannel {
                    channel: "#swarm".into(),
                    remove: false,
                },
                "POST",
                "/channels/subscribe?channel=%23swarm",
            ),
            (
                SessionCommand::SubscribeChannel {
                    channel: "swarm".into(),
                    remove: true,
                },
                "DELETE",
                "/channels/subscribe?channel=swarm",
            ),
            (
                SessionCommand::CreateChannel {
                    channel: "#swarm".into(),
                    topic: None,
                },
                "POST",
                "/channels?channel=%23swarm",
            ),
            (
                SessionCommand::CreateChannel {
                    channel: "swarm".into(),
                    topic: Some("Release work & more".into()),
                },
                "POST",
                "/channels?channel=swarm&topic=Release%20work%20%26%20more",
            ),
            (
                SessionCommand::ConnectSend {
                    to: Some("host".into()),
                },
                "POST",
                "/connect/send?to=host",
            ),
        ];
        for (command, method, path) in cases {
            let request = command.request().unwrap();
            assert_eq!((request.method, request.path.as_str()), (method, path));
        }
    }

    // No value can add a query parameter, change the route or reach
    // another one.
    #[test]
    fn values_cannot_inject_a_path_or_query() {
        for bad in [
            "",
            "a b",
            "a\nb",
            "a?x=1",
            "a&reply_to=m",
            "a#b",
            "a=b",
            "../register",
            "/settings",
            "a%26b",
            "a\\b",
            "a@b",
            "a\"b",
        ] {
            assert!(
                send(Recipient::To(bad.into())).request().is_err(),
                "to {bad:?}"
            );
            assert!(
                SessionCommand::ConnectSend {
                    to: Some(bad.into())
                }
                .request()
                .is_err(),
                "connect {bad:?}"
            );
        }
        for bad in [
            "alice", "@m", "a@", "a@@b", "a@b?x=1", "a@b&to=c", "a b@m", "a@m/x",
        ] {
            assert!(
                send(Recipient::Address(bad.into())).request().is_err(),
                "address {bad:?}"
            );
        }
        for bad in ["", "a b", "a?b", "a&b", "a/b"] {
            assert!(
                send(Recipient::Channel(bad.into())).request().is_err(),
                "channel {bad:?}"
            );
        }
        for bad in ["", "m 1", "m&x=1", "../m", "m/1", "m?1"] {
            let reply = SessionCommand::Send {
                recipient: Recipient::To("alice".into()),
                reply_to: Some(bad.into()),
                thread: None,
                owner_approval: None,
                session_token: None,
            };
            assert!(reply.request().is_err(), "reply_to {bad:?}");
            let thread = SessionCommand::Send {
                recipient: Recipient::Channel("swarm".into()),
                reply_to: None,
                thread: Some(bad.into()),
                owner_approval: None,
                session_token: None,
            };
            assert!(thread.request().is_err(), "thread {bad:?}");
            let fetch = SessionCommand::FetchAttachment {
                file_id: bad.into(),
            };
            assert!(fetch.request().is_err(), "file_id {bad:?}");
        }
        // A reply beneath a channel post goes in its thread; a thread needs
        // a channel.
        let channel_reply = SessionCommand::Send {
            recipient: Recipient::Channel("swarm".into()),
            reply_to: Some("m1".into()),
            thread: None,
            owner_approval: None,
            session_token: None,
        };
        assert!(channel_reply.request().is_err());
        let dm_thread = SessionCommand::Send {
            recipient: Recipient::To("alice".into()),
            reply_to: None,
            thread: Some("1".into()),
            owner_approval: None,
            session_token: None,
        };
        assert!(dm_thread.request().is_err());
        for bad in [
            "../etc/passwd",
            "0123456789a",
            "0123456789abc",
            "0123456789az",
        ] {
            assert!(SessionCommand::Read {
                message_ref: bad.into()
            }
            .request()
            .is_err());
        }
    }

    #[test]
    fn a_command_line_names_its_subcommand_on_the_socket_then_its_body() {
        let line = SessionCommand::Send {
            recipient: Recipient::To("alice".into()),
            reply_to: Some("m1".into()),
            thread: None,
            owner_approval: None,
            session_token: None,
        }
        .command_line(
            Path::new("/opt/relay/probe"),
            Path::new("/Users/me/Library/Application Support/x/relay.sock"),
            Some("your reply"),
        )
        .unwrap();
        assert_eq!(
            line,
            "/opt/relay/probe send --socket '/Users/me/Library/Application Support/x/relay.sock' \
             --to alice --reply-to m1 --body 'your reply'"
        );
        let agents = SessionCommand::Agents
            .command_line(Path::new("/p"), Path::new("/s.sock"), Some("ignored"))
            .unwrap();
        assert_eq!(agents, "/p agents --socket /s.sock");
    }

    #[test]
    fn a_command_that_takes_no_body_refuses_one() {
        let error = run(Path::new("/unused"), &SessionCommand::Agents, Some("x")).unwrap_err();
        assert!(error.to_string().contains("takes no --body"));
        let error = run(
            Path::new("/unused"),
            &send(Recipient::To("a b".into())),
            Some("x"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("--to takes"));
    }
}

#[cfg(test)]
mod owner_approval_tests {
    use super::*;

    fn send(recipient: Recipient, approval: &str) -> SessionCommand {
        SessionCommand::Send {
            recipient,
            reply_to: None,
            thread: None,
            owner_approval: Some(approval.into()),
            session_token: None,
        }
    }

    #[test]
    fn send_passes_an_owner_approval_through_as_given() {
        let approval = r#"{"v":1,"owner_id":"hum_owner","actions":[{"class":"merge","target":"acme/api#12"}]}"#;
        let request = send(Recipient::To("alice".into()), approval)
            .request()
            .unwrap();
        assert_eq!(request.route(), "/send");
        let query = request.path.split_once('?').unwrap().1;
        let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("to".into(), "alice".into()),
                ("owner_approval".into(), approval.into())
            ]
        );
        let channel = send(Recipient::Channel("screens".into()), approval)
            .request()
            .unwrap();
        assert!(channel
            .path
            .starts_with("/send?channel=screens&owner_approval="));
        assert_eq!(
            send(Recipient::To("alice".into()), approval).arguments(),
            vec!["--to", "alice", "--owner-approval", approval]
        );
    }

    #[test]
    fn send_refuses_an_owner_approval_that_is_not_an_object_or_on_a_reply() {
        for bad in ["not json", "[1]", "\"text\"", ""] {
            assert!(
                send(Recipient::To("alice".into()), bad).request().is_err(),
                "{bad}"
            );
        }
        let large = format!(r#"{{"quote":"{}"}}"#, "q".repeat(50 * 1024));
        assert!(send(Recipient::To("alice".into()), &large)
            .request()
            .is_err());
        // Under 32 KiB, but whitespace that encodes past the header limit.
        let padded = format!("{{{}\"v\":1}}", " ".repeat(20 * 1024));
        assert!(padded.len() < 32 * 1024);
        assert!(send(Recipient::To("alice".into()), &padded)
            .request()
            .is_err());
        let reply = SessionCommand::Send {
            recipient: Recipient::To("alice".into()),
            reply_to: Some("m_1".into()),
            thread: None,
            owner_approval: Some("{}".into()),
            session_token: None,
        };
        assert!(reply.request().is_err());
        let thread = SessionCommand::Send {
            recipient: Recipient::Channel("screens".into()),
            reply_to: None,
            thread: Some("m_1".into()),
            owner_approval: Some("{}".into()),
            session_token: None,
        };
        assert!(thread.request().is_err());
    }

    #[test]
    fn an_explicit_send_key_is_bounded_before_stdin_or_socket_access() {
        struct ObservedInput(usize);
        impl std::io::Read for ObservedInput {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                self.0 += 1;
                Err(std::io::Error::other("observed input read"))
            }
        }
        let mut input = ObservedInput(0);
        let command = SessionCommand::Send {
            recipient: Recipient::To("alice".into()),
            reply_to: None,
            thread: None,
            owner_approval: None,
            session_token: None,
        };
        for key in [
            "",
            "bad\r\nX-Actor:other",
            "bad\n",
            "bad key",
            "\t",
            "\u{7f}",
            "é",
            &"x".repeat(256),
        ] {
            let error = run_with_idempotency_key_and_reader(
                Path::new("/does-not-exist"),
                &command,
                None,
                Some(key),
                &mut input,
            )
            .unwrap_err();
            assert!(error.to_string().contains("--idempotency-key"), "{key:?}");
            assert_eq!(
                input.0, 0,
                "invalid key must refuse before any actual Read call"
            );
        }
        for command in [
            SessionCommand::Agents,
            SessionCommand::ConnectSend { to: None },
        ] {
            assert!(run_with_idempotency_key_and_reader(
                Path::new("/does-not-exist"),
                &command,
                None,
                Some("retry-1"),
                &mut input,
            )
            .unwrap_err()
            .to_string()
            .contains("only to send"));
            assert_eq!(input.0, 0, "non-Send key refuses before input");
        }
        let valid = run_with_idempotency_key_and_reader(
            Path::new("/does-not-exist"),
            &command,
            None,
            Some("retry-1"),
            &mut input,
        )
        .unwrap_err();
        assert_eq!(
            input.0, 1,
            "the valid Send path must actually invoke the injected reader"
        );
        assert!(valid.to_string().contains("observed input read"));
        assert_eq!(parse_idempotency_key("!"), Ok("!".into()));
        assert_eq!(parse_idempotency_key(&"~".repeat(255)), Ok("~".repeat(255)));
    }
}
