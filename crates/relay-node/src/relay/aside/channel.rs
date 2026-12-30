//! What a channel post tells an Aside chat about answering it.

use crate::relay::hosted_mcp::{argument, MCP, ROUTE_LINE};

/// The lines telling an Aside chat how to answer a channel post. It cannot
/// reach the session socket and runs no hosted MCP; the one thing it may
/// have is Agent Relay's bridge in Aside, whose server has this same name
/// (<https://github.com/AgentWorkforce/relay/blob/f4b05af58c3a48b747eae6bbb36fb2e2f7a75d41/docs/harnesses/aside.md>) and which can post but not leave a channel.
pub fn channel_lines(channel: &str, thread_id: &str) -> String {
    let (channel, thread) = (argument(channel), argument(thread_id));
    format!(
        "[reply: in #{channel} with post_relay_channel channel=\"{channel}\" thread_id=\"{thread}\" \
         ({MCP} MCP), if this chat has that tool; DM the author with send_relay_message only if it \
         is private. Without that tool this post cannot be answered from here.]\n{ROUTE_LINE}"
    )
}
