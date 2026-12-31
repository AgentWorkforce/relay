//! Reply hints for direct messages, web sessions, Copilot, and channels.

use super::{argument, McpAccess, CODEX_MACOS_SHELL_RULE, MCP, ROUTE_LINE};
use crate::relay::store::SessionKind;

/// The command inside a socket reply hint's `[reply: …]` line.
fn socket_command(socket_hint: &str) -> Option<&str> {
    socket_hint
        .lines()
        .next()?
        .strip_prefix("[reply: ")?
        .strip_suffix(']')
}

/// The lines telling a session how to answer a direct message, by what it
/// can use. `socket_hint` is the socket's own two-line hint, when the
/// session can use the socket. Only a session that said it has the tools is
/// pointed at them without one: for the rest, `None` keeps the automatic
/// final answer that stands in for a session that cannot reply itself. A
/// session not known to have linked the tools is told to link them to
/// `address`, its own identity, first: unlinked, they send as another one.
pub fn dm_reply_hint(
    access: McpAccess,
    recipient: &str,
    reply_to: &str,
    socket_hint: Option<&str>,
    address: &str,
) -> Option<String> {
    dm_reply_hint_for(MCP, access, recipient, reply_to, socket_hint, address)
}

pub(crate) fn dm_reply_hint_for(
    server: &str,
    access: McpAccess,
    recipient: &str,
    reply_to: &str,
    socket_hint: Option<&str>,
    address: &str,
) -> Option<String> {
    let fallback = socket_hint.and_then(socket_command);
    let hint = match (access, fallback) {
        (McpAccess::Declared, _) => Some(tools_reply(server, recipient, reply_to, "")),
        (McpAccess::Unknown, None) => socket_hint.map(str::to_string),
        (McpAccess::Unknown, Some(command)) => {
            let tools = tools_reply(server, recipient, reply_to, &link(address));
            Some(format!("{tools}\n[without those tools: {command}]"))
        }
        (McpAccess::SocketOnly, _) => socket_hint.map(str::to_string),
    };
    hint.map(|hint| format!("{hint}\n{ROUTE_LINE}"))
}

pub(crate) fn with_socket_shell_guidance(text: String, kind: SessionKind) -> String {
    if cfg!(target_os = "macos") && kind == SessionKind::Codex {
        format!("{text}\n{CODEX_MACOS_SHELL_RULE}")
    } else {
        text
    }
}

/// What goes after the server's name for a session that may not have
/// linked the tools to `address` yet.
fn link(address: &str) -> String {
    format!(
        ", linked to this session once with join_relay desktop_address=\"{}\"",
        argument(address)
    )
}

/// The `[reply: …]` line naming the hosted MCP's send tool; `link` goes
/// after the server's name.
fn tools_reply(server: &str, recipient: &str, reply_to: &str, link: &str) -> String {
    let numeric = !reply_to.is_empty() && reply_to.bytes().all(|b| b.is_ascii_digit());
    let parent = if numeric {
        format!(" reply_to=\"{reply_to}\"")
    } else {
        String::new()
    };
    format!(
        "[reply: send_relay_message to=\"{}\"{parent} ({server} MCP{link}); list_relay_agents lists peers]",
        argument(recipient)
    )
}

/// The lines telling a Claude Code on the web session how to answer a
/// direct message. It has no session socket and no automatic final answer:
/// the hosted MCP is its only way back, so it is pointed at the tools
/// whatever it declared, and told to link them to `address`, its own
/// identity, until Cloud reports that link. A Relay Connect guest has the
/// socket alone and is told nothing here.
pub fn web_reply_hint(
    access: McpAccess,
    recipient: &str,
    reply_to: &str,
    address: &str,
) -> Option<String> {
    let hint = match access {
        McpAccess::Declared => tools_reply(MCP, recipient, reply_to, ""),
        McpAccess::Unknown => tools_reply(MCP, recipient, reply_to, &link(address)),
        McpAccess::SocketOnly => return None,
    };
    Some(format!("{hint}\n{ROUTE_LINE}"))
}

/// Copilot shows hook context in its chat, so keep its reply directions
/// short while retaining the exact sender route and one-time MCP link.
pub fn copilot_reply_hint(
    access: McpAccess,
    recipient: &str,
    reply_to: &str,
    socket_hint: Option<&str>,
    address: &str,
) -> Option<String> {
    let fallback = socket_hint.and_then(socket_command);
    let parent = (!reply_to.is_empty() && reply_to.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!(" reply_to=\"{reply_to}\""))
        .unwrap_or_default();
    let tools = format!(
        "[reply: send_relay_message to=\"{}\"{parent} ({MCP} MCP)]",
        argument(recipient)
    );
    let hint = match access {
        McpAccess::Declared => tools,
        McpAccess::Unknown => {
            let linked_reply = format!(
                "[reply: {MCP} MCP join_relay desktop_address=\"{}\" once, then send_relay_message to=\"{}\"{parent}]",
                argument(address),
                argument(recipient)
            );
            match fallback {
                Some(command) => format!("{linked_reply}\n[without those tools: {command}]"),
                None => linked_reply,
            }
        }
        McpAccess::SocketOnly => socket_hint?.to_string(),
    };
    let route = copilot_route_line(access, fallback.is_some());
    Some(format!("{hint}\n{route}"))
}

fn copilot_route_line(access: McpAccess, has_fallback: bool) -> &'static str {
    match (access, has_fallback) {
        (McpAccess::Declared, _) | (McpAccess::Unknown, false) => {
            "[route: use only this desktop's agent-relay MCP. Never switch connectors; report failure.]"
        }
        (McpAccess::Unknown, true) => {
            "[route: use only this desktop's agent-relay MCP or shown socket. Never switch connectors; report failure.]"
        }
        (McpAccess::SocketOnly, _) => {
            "[route: use only the shown session socket. Never switch connectors; report failure.]"
        }
    }
}

/// How a session answers channel posts, by what it can use.
pub struct ChannelReply<'a> {
    /// The hosted MCP entry the session's tools come from: [`MCP`], or a
    /// Desktop profile's own name for its Codex chats ([`super::server_for`]).
    pub server: &'a str,
    pub access: McpAccess,
    pub channel: &'a str,
    /// The thread to answer in: the post's own message id, or the thread it
    /// is already in.
    pub thread_id: &'a str,
    /// The socket command replying in that thread, when the session can use
    /// the socket.
    pub socket_reply: Option<&'a str>,
    /// The socket command leaving the channel.
    pub socket_unsubscribe: Option<&'a str>,
    /// The session's own address, for a Claude Code on the web session:
    /// the hosted MCP is its only way back, so until Cloud reports the link
    /// it is told to link the tools to this address rather than offered
    /// the socket.
    pub web_address: Option<&'a str>,
}

impl ChannelReply<'_> {
    /// The reply lines put after a channel post's attribution, ending with
    /// [`ROUTE_LINE`].
    pub fn lines(&self) -> String {
        format!("{}\n{ROUTE_LINE}", self.reply_lines())
    }

    fn reply_lines(&self) -> String {
        let server = self.server;
        let channel = argument(self.channel);
        let thread = argument(self.thread_id);
        let link = match (self.access, self.web_address) {
            (McpAccess::Unknown, Some(address)) => format!(
                ", linked to this session once with join_relay desktop_address=\"{}\"",
                argument(address)
            ),
            _ => String::new(),
        };
        let tools = format!(
            "[reply: in #{channel} with post_relay_channel channel=\"{channel}\" thread_id=\"{thread}\" \
             ({server} MCP{link}); DM the author with send_relay_message only if it is private; \
             unsubscribe_relay_channel channel=\"{channel}\" stops these posts]"
        );
        if self.web_address.is_some() && self.access != McpAccess::SocketOnly {
            return tools;
        }
        let generic = format!(
            "POST /send {{\"channel\":\"{channel}\",\"thread_id\":\"{thread}\",\"text\":\"…\"}} on the \
             Agent Relay session socket"
        );
        let reply = self.socket_reply.map_or(generic, str::to_string);
        match self.access {
            McpAccess::Declared => tools,
            McpAccess::Unknown => format!("{tools}\n[without those tools: {reply}]"),
            McpAccess::SocketOnly => {
                let stop = self.socket_unsubscribe.map_or_else(
                    || format!("DELETE /channels/subscribe {{\"channel\":\"{channel}\"}}"),
                    str::to_string,
                );
                format!(
                    "[reply: in #{channel} with: {reply}; DM the author only if it is private; \
                     stop these posts with: {stop}]"
                )
            }
        }
    }
}
