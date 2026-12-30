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

mod request;

use crate::relay::outbound::shell_quote;
use anyhow::Result;
use request::refuse;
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
        request::command_request(self)
    }

    /// A body constructed solely from this command's typed fields. No
    /// caller-supplied JSON, session id, target or process id is accepted:
    /// the server identifies the session from the kernel peer PID and UID.
    pub fn typed_body(&self) -> Result<Option<Vec<u8>>> {
        request::typed_body_for(self)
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
        owner_question_arguments(severity, idempotency_key, *connect, options)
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
        request::owner_question_object(severity, idempotency_key, options, question)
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
            } => send_arguments(recipient, reply_to, thread, owner_approval, session_token),
            SessionCommand::Agents | SessionCommand::Whoami | SessionCommand::AskOwnerQuestion { .. } => {
                Vec::new()
            }
            SessionCommand::End { name, approval_ref } => {
                vec![name.as_str(), "--approval-ref", approval_ref.as_str()]
            }
            SessionCommand::Relink { workspace } => vec!["--workspace", workspace.as_str()],
            SessionCommand::Webhook { revoke } => flag_if(*revoke, "--revoke"),
            SessionCommand::Register {
                name,
                description,
                mcp,
            } => register_arguments(name, description, mcp),
            SessionCommand::Read { message_ref } => vec![message_ref.as_str()],
            SessionCommand::SentDeliveries { message_id } => vec![message_id.as_str()],
            SessionCommand::FetchAttachment { file_id } => vec![file_id.as_str()],
            SessionCommand::ConnectSend { to } => opt_pair("--to", to),
            SessionCommand::GetOwnerQuestion {
                request_id,
                connect,
            } => arg_with_flag(request_id.as_str(), *connect, "--connect"),
            SessionCommand::SubscribeChannel { channel, remove } => {
                arg_with_flag(channel.as_str(), *remove, "--remove")
            }
            SessionCommand::CreateChannel { channel, topic } => {
                create_channel_arguments(channel, topic)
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

fn owner_question_arguments(
    severity: &str,
    idempotency_key: &str,
    connect: bool,
    options: &OwnerOptions,
) -> Vec<String> {
    let mut args = vec![
        "--severity".to_string(),
        severity.to_string(),
        "--idempotency-key".into(),
        idempotency_key.to_string(),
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
    if connect {
        args.push("--connect".into());
    }
    args
}

fn push_opt<'a>(parts: &mut Vec<&'a str>, flag: &'a str, value: &'a Option<String>) {
    if let Some(value) = value {
        parts.extend([flag, value.as_str()]);
    }
}

fn send_arguments<'a>(
    recipient: &'a Recipient,
    reply_to: &'a Option<String>,
    thread: &'a Option<String>,
    owner_approval: &'a Option<String>,
    session_token: &'a Option<String>,
) -> Vec<&'a str> {
    let mut parts = match recipient {
        Recipient::To(name) => vec!["--to", name.as_str()],
        Recipient::Address(address) => vec!["--address", address.as_str()],
        Recipient::Channel(channel) => vec!["--channel", channel.as_str()],
    };
    push_opt(&mut parts, "--reply-to", reply_to);
    push_opt(&mut parts, "--thread", thread);
    push_opt(&mut parts, "--owner-approval", owner_approval);
    push_opt(&mut parts, "--session-token", session_token);
    parts
}

fn register_arguments<'a>(
    name: &'a Option<String>,
    description: &'a Option<String>,
    mcp: &'a Option<String>,
) -> Vec<&'a str> {
    let mut parts = Vec::new();
    push_opt(&mut parts, "--name", name);
    push_opt(&mut parts, "--description", description);
    push_opt(&mut parts, "--mcp", mcp);
    parts
}

fn flag_if(enabled: bool, flag: &'static str) -> Vec<&'static str> {
    if enabled {
        vec![flag]
    } else {
        Vec::new()
    }
}

fn opt_pair<'a>(flag: &'a str, value: &'a Option<String>) -> Vec<&'a str> {
    match value {
        Some(value) => vec![flag, value.as_str()],
        None => Vec::new(),
    }
}

fn arg_with_flag<'a>(arg: &'a str, enabled: bool, flag: &'a str) -> Vec<&'a str> {
    let mut parts = vec![arg];
    if enabled {
        parts.push(flag);
    }
    parts
}

fn create_channel_arguments<'a>(channel: &'a str, topic: &'a Option<String>) -> Vec<&'a str> {
    let mut parts = vec![channel, "--create"];
    push_opt(&mut parts, "--topic", topic);
    parts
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
