//! Request validation, route construction, and typed bodies for session-socket
//! commands (`super::SessionCommand`).

use super::{OwnerOptions, Recipient, SessionCommand, SessionRequest};
use crate::relay::daemon::SafeError;
use crate::relay::outbound::query_encode;
use anyhow::Result;

/// The longest name, address, channel or id accepted.
const MAX_FIELD: usize = 200;

/// The longest `--owner-approval` accepted once percent-encoded, well
/// inside the session socket's 64 KiB header limit.
const MAX_ENCODED_OWNER_APPROVAL: usize = 48 * 1024;

/// The longest channel topic accepted, in characters.
const MAX_TOPIC: usize = 500;

pub(super) fn refuse(message: &str) -> anyhow::Error {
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

fn owner_questions_route(connect: bool) -> &'static str {
    if connect {
        "/connect/owner/questions"
    } else {
        "/owner/questions"
    }
}

pub(super) fn command_request(command: &SessionCommand) -> Result<SessionRequest> {
    match command {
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
        SessionCommand::End { .. } => {
            command.typed_body()?;
            Ok(SessionRequest {
                method: "POST",
                path: "/end".into(),
            })
        }
        SessionCommand::Register { .. } => {
            command.typed_body()?;
            Ok(SessionRequest {
                method: "POST",
                path: "/register".into(),
            })
        }
        SessionCommand::Webhook { revoke } => Ok(SessionRequest {
            method: if *revoke { "DELETE" } else { "POST" },
            path: "/webhooks".into(),
        }),
        SessionCommand::Relink { workspace } => relink_request(workspace),
        other => resource_request(other, command),
    }
}

fn resource_request(command: &SessionCommand, full: &SessionCommand) -> Result<SessionRequest> {
    match command {
        SessionCommand::Read { message_ref } => read_request(message_ref),
        SessionCommand::SentDeliveries { message_id } => sent_deliveries_request(message_id),
        SessionCommand::FetchAttachment { file_id } => fetch_attachment_request(file_id),
        SessionCommand::ConnectSend { to } => connect_send_request(to.as_deref()),
        SessionCommand::AskOwnerQuestion { connect, .. } => {
            // Checked as the core will check it, with a stand-in question.
            full.owner_question_body("?")?;
            Ok(SessionRequest {
                method: "POST",
                path: owner_questions_route(*connect).into(),
            })
        }
        SessionCommand::GetOwnerQuestion {
            request_id,
            connect,
        } => get_owner_question_request(request_id, *connect),
        SessionCommand::SubscribeChannel { channel, remove } => {
            subscribe_channel_request(channel, *remove)
        }
        SessionCommand::CreateChannel { channel, topic } => {
            create_channel_request(channel, topic.as_deref())
        }
        _ => Err(refuse("Unsupported session command.")),
    }
}

fn relink_request(workspace: &str) -> Result<SessionRequest> {
    let workspace = crate::relay::cloud_login::valid_workspace_id(workspace)
        .ok_or_else(|| refuse("Use the intended Cloud workspace UUID for --workspace."))?;
    Ok(SessionRequest {
        method: "POST",
        path: format!("/relink?workspace={}", query_encode(&workspace)),
    })
}

fn read_request(message_ref: &str) -> Result<SessionRequest> {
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

fn sent_deliveries_request(message_id: &str) -> Result<SessionRequest> {
    if !crate::relay::delivery::policy::is_plain_id(message_id) {
        return Err(refuse("Use a sent message ID."));
    }
    Ok(SessionRequest {
        method: "GET",
        path: format!("/messages?sent_message_id={message_id}"),
    })
}

fn fetch_attachment_request(file_id: &str) -> Result<SessionRequest> {
    if !crate::relay::delivery::policy::is_plain_id(file_id) {
        return Err(refuse("Name the file by the id its message gave."));
    }
    Ok(SessionRequest {
        method: "POST",
        path: format!("/attachments/fetch?file_id={}", query_encode(file_id)),
    })
}

fn connect_send_request(to: Option<&str>) -> Result<SessionRequest> {
    match to {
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
    }
}

fn get_owner_question_request(request_id: &str, connect: bool) -> Result<SessionRequest> {
    if !super::owner_question_id(request_id) {
        return Err(refuse("Use the request ID returned by ask-owner-question."));
    }
    Ok(SessionRequest {
        method: "GET",
        path: format!(
            "{}?request_id={request_id}",
            owner_questions_route(connect)
        ),
    })
}

fn subscribe_channel_request(channel: &str, remove: bool) -> Result<SessionRequest> {
    if !valid_channel(channel) {
        return Err(refuse("Name one channel, with no spaces."));
    }
    Ok(SessionRequest {
        method: if remove { "DELETE" } else { "POST" },
        path: format!("/channels/subscribe?channel={}", query_encode(channel)),
    })
}

fn create_channel_request(channel: &str, topic: Option<&str>) -> Result<SessionRequest> {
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

pub(super) fn typed_body_for(command: &SessionCommand) -> Result<Option<Vec<u8>>> {
    match command {
        SessionCommand::End { name, approval_ref } => end_body(name, approval_ref).map(Some),
        SessionCommand::Register {
            name,
            description,
            mcp,
        } => register_body(name.as_deref(), description.as_deref(), mcp.as_deref()).map(Some),
        _ => Ok(None),
    }
}

fn end_body(name: &str, approval_ref: &str) -> Result<Vec<u8>> {
    if crate::relay::spawn::wire::valid_name(Some(name)).as_deref() != Some(name)
        || !crate::relay::delegation::is_approval_id(approval_ref)
    {
        return Err(refuse("Name one agent and a valid --approval-ref."));
    }
    Ok(serde_json::to_vec(&serde_json::json!({
        "name": name,
        "owner_approval": {"approval_ref": approval_ref}
    }))?)
}

fn register_body(name: Option<&str>, description: Option<&str>, mcp: Option<&str>) -> Result<Vec<u8>> {
    let mut fields = serde_json::Map::new();
    if let Some(name) = name {
        if crate::relay::agents::normalize_name(name).is_none() {
            return Err(refuse(
                "Use 2–48 lowercase letters, digits and single dashes for --name.",
            ));
        }
        fields.insert("name".into(), name.into());
    }
    if let Some(description) = description {
        if description.len() > 4096 || description.contains('\0') {
            return Err(refuse(
                "--description takes at most 4096 bytes, without NUL characters.",
            ));
        }
        fields.insert("description".into(), description.into());
    }
    if let Some(mcp) = mcp {
        if !crate::relay::hosted_mcp::valid_declaration(mcp) {
            return Err(refuse("--mcp takes agent-relay-sessions or none."));
        }
        fields.insert("mcp".into(), mcp.into());
    }
    Ok(serde_json::to_vec(&fields)?)
}

pub(super) fn owner_question_object(
    severity: &str,
    idempotency_key: &str,
    options: &OwnerOptions,
    question: &str,
) -> Result<serde_json::Value> {
    let mut object = serde_json::json!({
        "question": question,
        "severity": severity,
        "idempotency_key": idempotency_key,
    });
    options.fields(&mut object);
    crate::relay::outbound::owner_question::ask_object(&object)
        .map_err(|error| refuse(&error.message))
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
    let mut query = recipient_query(recipient)?;
    let channel = matches!(recipient, Recipient::Channel(_));
    append_reply_or_thread(&mut query, channel, reply_to, thread)?;
    if let Some(approval) = owner_approval {
        append_owner_approval(&mut query, approval, reply_to.is_some() || thread.is_some())?;
    }
    if let Some(token) = session_token {
        append_session_token(&mut query, token)?;
    }
    Ok(SessionRequest {
        method: "POST",
        path: format!("/send?{query}"),
    })
}

fn recipient_query(recipient: &Recipient) -> Result<String> {
    match recipient {
        Recipient::To(name) if valid_name(name) => Ok(format!("to={}", query_encode(name))),
        Recipient::To(_) => Err(refuse(
            "--to takes one agent name, with no spaces or URL characters.",
        )),
        Recipient::Address(address) if valid_address(address) => {
            Ok(format!("address={}", query_encode(address)))
        }
        Recipient::Address(_) => Err(refuse("--address takes one agent@machine address.")),
        Recipient::Channel(channel) if valid_channel(channel) => {
            Ok(format!("channel={}", query_encode(channel)))
        }
        Recipient::Channel(_) => Err(refuse("--channel takes one channel name, with no spaces.")),
    }
}

fn append_reply_or_thread(
    query: &mut String,
    channel: bool,
    reply_to: Option<&str>,
    thread: Option<&str>,
) -> Result<()> {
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
    Ok(())
}

fn append_owner_approval(query: &mut String, approval: &str, is_reply: bool) -> Result<()> {
    if is_reply {
        return Err(refuse(
            "--owner-approval goes on a direct message or channel post, not a reply.",
        ));
    }
    crate::relay::delegation::owner_approval_json(approval).map_err(|reason| refuse(&reason))?;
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
    Ok(())
}

fn append_session_token(query: &mut String, token: &str) -> Result<()> {
    if !crate::relay::session_tokens::well_formed(token) {
        return Err(refuse(
            "--session-token takes the token your reply command names.",
        ));
    }
    query.push_str(&format!("&{}={token}", crate::relay::session_tokens::QUERY));
    Ok(())
}
