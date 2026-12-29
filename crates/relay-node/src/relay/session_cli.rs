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
    /// `end`: `POST /end`, with an exact owner approval reference.
    End {
        name: String,
        approval_ref: String,
    },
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
    /// `relink`: repair the calling chat in its explicitly selected Cloud workspace.
    /// This command is deliberately outside the unattended sandbox allowlist.
    Relink {
        workspace: String,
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
    /// `ask-owner-question`: `POST /owner/questions`, as the calling
    /// session, with the question (`--body` or standard input) and its
    /// structured options in one JSON object.
    AskOwnerQuestion {
        severity: String,
        idempotency_key: String,
        connect: bool,
        options: OwnerOptions,
    },
    /// `get-owner-question <request-id>`: read one of the session's questions.
    GetOwnerQuestion {
        request_id: String,
        connect: bool,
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

/// One structured answer an owner question offers (`--choice id=label`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnerChoice {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
}

/// The structured answers an owner question offers: Yes and No
/// (`--yes-no`), or 2–10 choices, of which the owner may pick several
/// (`--multi-select`) or answer in words instead (`--allow-other`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnerOptions {
    pub yes_no: bool,
    pub choices: Vec<OwnerChoice>,
    pub multi_select: bool,
    pub allow_other: bool,
    /// How long the question waits for its answer (1–1440 minutes; 60
    /// when unset).
    pub expires_in_minutes: Option<u64>,
}

impl OwnerOptions {
    /// The options' fields of an `ask_owner_question` object.
    fn fields(&self, object: &mut serde_json::Value) {
        use serde_json::json;
        if self.yes_no {
            object["yes_no"] = json!(true);
        }
        if !self.choices.is_empty() {
            object["choices"] = self
                .choices
                .iter()
                .map(|choice| {
                    let mut value = json!({"id": choice.id, "label": choice.label});
                    if let Some(description) = &choice.description {
                        value["description"] = json!(description);
                    }
                    value
                })
                .collect();
        }
        if self.multi_select {
            object["multi_select"] = json!(true);
        }
        if self.allow_other {
            object["allow_other"] = json!(true);
        }
        if let Some(minutes) = self.expires_in_minutes {
            object["expires_in_minutes"] = json!(minutes);
        }
    }
}

/// The subcommands Codex's sandbox rules allow (`SandboxRules`), each only
/// on this core's own session socket.
pub const ALLOWED_SUBCOMMANDS: &[&str] = &[
    "send",
    "agents",
    "end",
    "whoami",
    "register",
    "read",
    "fetch-attachment",
    "connect-send",
    "ask-owner-question",
    "get-owner-question",
    "subscribe-channel",
];

/// The longest name, address, channel or id accepted.
const MAX_FIELD: usize = 200;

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

pub(super) fn owner_question_key(value: &str) -> bool {
    !value.is_empty()
        && value.encode_utf16().count() <= 128
        && value == value.trim()
        && !value.chars().any(char::is_control)
}

pub(super) fn owner_question_id(value: &str) -> bool {
    value.strip_prefix("huq_").is_some_and(|id| {
        (8..=64).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn owner_questions_route(connect: bool) -> &'static str {
    if connect {
        "/connect/owner/questions"
    } else {
        "/owner/questions"
    }
}

impl SessionCommand {
    /// The subcommand's name.
    pub fn name(&self) -> &'static str {
        match self {
            SessionCommand::Send { .. } => "send",
            SessionCommand::Agents => "agents",
            SessionCommand::End { .. } => "end",
            SessionCommand::Whoami => "whoami",
            SessionCommand::Relink { .. } => "relink",
            SessionCommand::Webhook { .. } => "webhook",
            SessionCommand::Register { .. } => "register",
            SessionCommand::Read { .. } => "read",
            SessionCommand::SentDeliveries { .. } => "sent-deliveries",
            SessionCommand::FetchAttachment { .. } => "fetch-attachment",
            SessionCommand::ConnectSend { .. } => "connect-send",
            SessionCommand::AskOwnerQuestion { .. } => "ask-owner-question",
            SessionCommand::GetOwnerQuestion { .. } => "get-owner-question",
            SessionCommand::SubscribeChannel { .. } | SessionCommand::CreateChannel { .. } => {
                "subscribe-channel"
            }
        }
    }

    /// Whether the command sends a body (`--body`, else standard input).
    pub fn sends_body(&self) -> bool {
        matches!(
            self,
            SessionCommand::Send { .. }
                | SessionCommand::ConnectSend { .. }
                | SessionCommand::AskOwnerQuestion { .. }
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
            SessionCommand::End { .. } => {
                self.typed_body()?;
                Ok(SessionRequest {
                    method: "POST",
                    path: "/end".into(),
                })
            }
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
            SessionCommand::Relink { workspace } => {
                let workspace = crate::relay::cloud_login::valid_workspace_id(workspace)
                    .ok_or_else(|| {
                        refuse("Use the intended Cloud workspace UUID for --workspace.")
                    })?;
                Ok(SessionRequest {
                    method: "POST",
                    path: format!("/relink?workspace={}", query_encode(&workspace)),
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
            SessionCommand::AskOwnerQuestion { connect, .. } => {
                // Checked as the core will check it, with a stand-in question.
                self.owner_question_body("?")?;
                Ok(SessionRequest {
                    method: "POST",
                    path: owner_questions_route(*connect).into(),
                })
            }
            SessionCommand::GetOwnerQuestion {
                request_id,
                connect,
            } => {
                if !owner_question_id(request_id) {
                    return Err(refuse("Use the request ID returned by ask-owner-question."));
                }
                Ok(SessionRequest {
                    method: "GET",
                    path: format!(
                        "{}?request_id={request_id}",
                        owner_questions_route(*connect)
                    ),
                })
            }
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
        if let SessionCommand::End { name, approval_ref } = self {
            if crate::relay::spawn::wire::valid_name(Some(name)).as_deref() != Some(name.as_str())
                || !crate::relay::delegation::is_approval_id(approval_ref)
            {
                return Err(refuse("Name one agent and a valid --approval-ref."));
            }
            return Ok(Some(serde_json::to_vec(&serde_json::json!({
                "name": name,
                "owner_approval": {"approval_ref": approval_ref}
            }))?));
        }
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

    /// [`Self::arguments`], with an owner question's flags.
    fn typed_arguments(&self) -> Vec<String> {
        let SessionCommand::AskOwnerQuestion {
            severity,
            idempotency_key,
            connect,
            options,
        } = self
        else {
            return self.arguments().into_iter().map(str::to_string).collect();
        };
        let mut args = vec![
            "--severity".to_string(),
            severity.clone(),
            "--idempotency-key".into(),
            idempotency_key.clone(),
        ];
        if options.yes_no {
            args.push("--yes-no".into());
        }
        for choice in &options.choices {
            args.extend(["--choice".into(), format!("{}={}", choice.id, choice.label)]);
        }
        for choice in &options.choices {
            if let Some(description) = &choice.description {
                args.extend(["--describe".into(), format!("{}={description}", choice.id)]);
            }
        }
        if options.multi_select {
            args.push("--multi-select".into());
        }
        if options.allow_other {
            args.push("--allow-other".into());
        }
        if let Some(minutes) = options.expires_in_minutes {
            args.extend(["--expires-in-minutes".into(), minutes.to_string()]);
        }
        if *connect {
            args.push("--connect".into());
        }
        args
    }

    /// The `ask_owner_question` object for `question`, checked as the core
    /// checks it (`outbound::owner_question::ask_object`).
    pub fn owner_question_body(&self, question: &str) -> Result<serde_json::Value> {
        let SessionCommand::AskOwnerQuestion {
            severity,
            idempotency_key,
            options,
            ..
        } = self
        else {
            return Err(refuse("Not an owner question."));
        };
        let mut object = serde_json::json!({
            "question": question,
            "severity": severity,
            "idempotency_key": idempotency_key,
        });
        options.fields(&mut object);
        crate::relay::outbound::owner_question::ask_object(&object)
            .map_err(|error| refuse(&error.message))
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
            SessionCommand::End { name, approval_ref } => {
                vec![name.as_str(), "--approval-ref", approval_ref.as_str()]
            }
            SessionCommand::Relink { workspace } => vec!["--workspace", workspace.as_str()],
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
            SessionCommand::AskOwnerQuestion { .. } => Vec::new(),
            SessionCommand::GetOwnerQuestion {
                request_id,
                connect,
            } => {
                let mut args = vec![request_id.as_str()];
                if *connect {
                    args.push("--connect");
                }
                args
            }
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
        let arguments = self.typed_arguments();
        parts.extend(arguments.iter().map(String::as_str));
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
    let request = command.request()?;
    let body = match body {
        Some(_) if !command.sends_body() => {
            return Err(refuse("This command takes no --body."));
        }
        Some(body) => body.as_bytes().to_vec(),
        None if command.sends_body() => {
            use std::io::Read;
            let mut body = Vec::new();
            std::io::stdin().read_to_end(&mut body)?;
            body
        }
        None => command.typed_body()?.unwrap_or_default(),
    };
    // An owner question goes as one JSON object: its text and its options.
    let body = if matches!(command, SessionCommand::AskOwnerQuestion { .. }) {
        let question =
            String::from_utf8(body).map_err(|_| refuse("Send the question as UTF-8 text."))?;
        serde_json::to_vec(&command.owner_question_body(&question)?)?
    } else {
        body
    };
    let timeout = match command {
        SessionCommand::FetchAttachment { .. } => {
            crate::relay::files::FETCH_TIMEOUT.saturating_add(std::time::Duration::from_secs(10))
        }
        _ => crate::relay::cli::SOCKET_TIMEOUT,
    };
    crate::relay::cli::socket_exchange(socket, request.method, &request.path, &body, timeout)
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
    fn relink_targets_one_workspace_and_requires_normal_command_permissions() {
        let workspace = "c6f63f49-89fa-4364-8345-5abb6811f006";
        let relink = SessionCommand::Relink {
            workspace: workspace.into(),
        };
        assert_eq!(
            relink.request().unwrap(),
            SessionRequest {
                method: "POST",
                path: format!("/relink?workspace={workspace}"),
            }
        );
        assert!(!ALLOWED_SUBCOMMANDS.contains(&relink.name()));
        assert!(SessionCommand::Relink {
            workspace: "/register".into()
        }
        .request()
        .is_err());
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
            (
                SessionCommand::End {
                    name: "other-agent".into(),
                    approval_ref: "apv_7Q2abcdEF".into(),
                },
                "POST",
                "/end",
            ),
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

    #[test]
    fn end_only_sends_a_name_and_approval_reference() {
        let command = SessionCommand::End {
            name: "other-agent".into(),
            approval_ref: "apv_7Q2abcdEF".into(),
        };
        assert_eq!(
            command.typed_body().unwrap().unwrap(),
            br#"{"name":"other-agent","owner_approval":{"approval_ref":"apv_7Q2abcdEF"}}"#
        );
        let spawned_name = SessionCommand::End {
            name: "review_worker".into(),
            approval_ref: "apv_7Q2abcdEF".into(),
        };
        assert_eq!(spawned_name.request().unwrap().path, "/end");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &spawned_name.typed_body().unwrap().unwrap()
            )
            .unwrap()["name"],
            "review_worker"
        );
        for name in ["", "@other-agent", "other agent", "../other"] {
            assert!(SessionCommand::End {
                name: name.into(),
                approval_ref: "apv_7Q2abcdEF".into()
            }
            .request()
            .is_err());
        }
        assert!(SessionCommand::End {
            name: "other-agent".into(),
            approval_ref: "apv_bad".into()
        }
        .request()
        .is_err());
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

    /// The probe's body is what the socket takes: it passes the socket's
    /// own check unchanged (#2444 review: a field added by the first check
    /// made the second refuse every probe question).
    #[test]
    fn an_owner_questions_probe_body_passes_the_sockets_check() {
        let command = SessionCommand::AskOwnerQuestion {
            severity: "normal".into(),
            idempotency_key: "-key".into(),
            connect: true,
            options: OwnerOptions {
                choices: vec![
                    OwnerChoice {
                        id: "a".into(),
                        label: "A = first".into(),
                        description: Some("--first".into()),
                    },
                    OwnerChoice {
                        id: "b".into(),
                        label: "B".into(),
                        description: None,
                    },
                ],
                multi_select: true,
                allow_other: true,
                expires_in_minutes: Some(120),
                ..Default::default()
            },
        };
        assert_eq!(command.request().unwrap().path, "/connect/owner/questions");
        let body = command.owner_question_body("Which one?").unwrap();
        assert_eq!(
            crate::relay::outbound::owner_question::ask_object(&body).unwrap(),
            body
        );
        let yes_no = SessionCommand::AskOwnerQuestion {
            severity: "blocking".into(),
            idempotency_key: "k".into(),
            connect: false,
            options: OwnerOptions {
                yes_no: true,
                ..Default::default()
            },
        };
        let body = yes_no.owner_question_body("Ship?").unwrap();
        assert_eq!(body["choices"][0]["id"], "yes");
        assert_eq!(
            crate::relay::outbound::owner_question::ask_object(&body).unwrap(),
            body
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
}
