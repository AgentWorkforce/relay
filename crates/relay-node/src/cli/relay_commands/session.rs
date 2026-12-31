//! Maps self-limiting CLI subcommands to session socket requests.
use super::{RelayCommands, SocketTarget};
use crate::relay::session_cli::{OwnerChoice, OwnerOptions, Recipient, SessionCommand};

/// The structured options `--yes-no`, `--choice`, `--describe`,
/// `--multi-select` and `--allow-other` give. A description naming no
/// choice becomes a choice without a label, which the check refuses.
fn owner_options(
    yes_no: bool,
    choices: &[(String, String)],
    descriptions: &[(String, String)],
    multi_select: bool,
    allow_other: bool,
) -> OwnerOptions {
    let mut choices: Vec<OwnerChoice> = choices
        .iter()
        .map(|(id, label)| OwnerChoice {
            id: id.clone(),
            label: label.clone(),
            description: None,
        })
        .collect();
    for (id, text) in descriptions {
        match choices.iter_mut().find(|choice| choice.id == *id) {
            Some(choice) => choice.description = Some(text.clone()),
            None => choices.push(OwnerChoice {
                id: id.clone(),
                label: String::new(),
                description: Some(text.clone()),
            }),
        }
    }
    OwnerOptions {
        yes_no,
        choices,
        multi_select,
        allow_other,
        expires_in_minutes: None,
    }
}

fn recipient_from(
    to: Option<&String>,
    address: Option<&String>,
    channel: Option<&String>,
) -> Option<Recipient> {
    match (to, address, channel) {
        (Some(to), None, None) => Some(Recipient::To(to.clone())),
        (None, Some(address), None) => Some(Recipient::Address(address.clone())),
        (None, None, Some(channel)) => Some(Recipient::Channel(channel.clone())),
        _ => None,
    }
}

fn subscribe_command(
    channel: &str,
    remove: bool,
    create: bool,
    topic: Option<&String>,
) -> SessionCommand {
    if create {
        SessionCommand::CreateChannel {
            channel: channel.to_string(),
            topic: topic.cloned(),
        }
    } else {
        SessionCommand::SubscribeChannel {
            channel: channel.to_string(),
            remove,
        }
    }
}

/// The self-limiting session command `command` is, with the socket it
/// names and its `--body`: what `run` sends for `send`, `agents`,
/// `whoami`, `register`, `read --socket`, `fetch-attachment`, `connect-send` and
/// `subscribe-channel`. `None` for every
/// other command.
pub fn session_command(
    command: &RelayCommands,
) -> Option<(SocketTarget<'_>, SessionCommand, Option<&str>)> {
    Some(match command {
        RelayCommands::Send {
            target,
            to,
            address,
            channel,
            reply_to,
            thread,
            owner_approval,
            session_token,
            body,
        } => (
            SocketTarget::Default(target),
            SessionCommand::Send {
                recipient: recipient_from(to.as_ref(), address.as_ref(), channel.as_ref())?,
                reply_to: reply_to.clone(),
                thread: thread.clone(),
                owner_approval: owner_approval.clone(),
                session_token: session_token.clone(),
            },
            body.as_deref(),
        ),
        RelayCommands::Agents { target } => {
            (SocketTarget::Default(target), SessionCommand::Agents, None)
        }
        RelayCommands::End {
            target,
            name,
            approval_ref,
        } => (
            SocketTarget::Default(target),
            SessionCommand::End {
                name: name.clone(),
                approval_ref: approval_ref.clone(),
            },
            None,
        ),
        RelayCommands::Whoami { target } => {
            (SocketTarget::Default(target), SessionCommand::Whoami, None)
        }
        RelayCommands::Relink { target, workspace } => (
            SocketTarget::Default(target),
            SessionCommand::Relink {
                workspace: workspace.clone(),
            },
            None,
        ),
        RelayCommands::Webhook { socket, revoke } => (
            SocketTarget::Given(socket),
            SessionCommand::Webhook { revoke: *revoke },
            None,
        ),
        RelayCommands::Register {
            socket,
            name,
            description,
            mcp,
        } => (
            SocketTarget::Given(socket),
            SessionCommand::Register {
                name: name.clone(),
                description: description.clone(),
                mcp: mcp.clone(),
            },
            None,
        ),
        other => return secondary_session_command(other),
    })
}

fn secondary_session_command(
    command: &RelayCommands,
) -> Option<(SocketTarget<'_>, SessionCommand, Option<&str>)> {
    Some(match command {
        RelayCommands::SubscribeChannel {
            target,
            channel,
            remove,
            create,
            topic,
        } => (
            SocketTarget::Default(target),
            subscribe_command(channel, *remove, *create, topic.as_ref()),
            None,
        ),
        RelayCommands::FetchAttachment { target, file_id } => (
            SocketTarget::Default(target),
            SessionCommand::FetchAttachment {
                file_id: file_id.clone(),
            },
            None,
        ),
        RelayCommands::SentDeliveries { target, message_id } => (
            SocketTarget::Default(target),
            SessionCommand::SentDeliveries {
                message_id: message_id.clone(),
            },
            None,
        ),
        RelayCommands::ConnectSend { target, to, body } => (
            SocketTarget::Default(target),
            SessionCommand::ConnectSend { to: to.clone() },
            body.as_deref(),
        ),
        RelayCommands::AskOwnerQuestion {
            target,
            severity,
            idempotency_key,
            yes_no,
            choice,
            describe,
            multi_select,
            allow_other,
            expires_in_minutes,
            connect,
            body,
        } => (
            SocketTarget::Default(target),
            SessionCommand::AskOwnerQuestion {
                severity: severity.clone(),
                idempotency_key: idempotency_key.clone(),
                connect: *connect,
                options: OwnerOptions {
                    expires_in_minutes: *expires_in_minutes,
                    ..owner_options(*yes_no, choice, describe, *multi_select, *allow_other)
                },
            },
            body.as_deref(),
        ),
        RelayCommands::GetOwnerQuestion {
            target,
            request_id,
            connect,
        } => (
            SocketTarget::Default(target),
            SessionCommand::GetOwnerQuestion {
                request_id: request_id.clone(),
                connect: *connect,
            },
            None,
        ),
        RelayCommands::Read {
            socket: Some(socket),
            message_ref,
            ..
        } => (
            SocketTarget::Given(socket),
            SessionCommand::Read {
                message_ref: message_ref.clone(),
            },
            None,
        ),
        _ => return None,
    })
}
