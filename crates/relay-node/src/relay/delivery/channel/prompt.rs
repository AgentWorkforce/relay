//! What a channel injection says besides the posts: the channel's name, the
//! reply lines for what the session can use, and the host's note; and the
//! reply lines of a direct message.

use crate::relay::daemon::Core;
use crate::relay::delivery::channel_text::{coalesced_text, thread_target};
use crate::relay::delivery::policy::Delivery;
use crate::relay::hosted_mcp::{self, ChannelReply};
use crate::relay::outbound::channels::{
    channel_reply_command_with_token, channel_subscription_command,
};
use crate::relay::store::{Registration, SessionKind};
use crate::relay::workspace::Secret;

impl Core {
    /// This session's send token while `session_send_tokens` is on
    /// (`relay::session_tokens`): minted for its current registration, kept
    /// in memory only.
    #[doc(hidden)]
    pub fn session_send_token(&self, registration: &Registration) -> Option<String> {
        self.store
            .read(|store| store.session_send_tokens_on())
            .then(|| {
                self.session_tokens
                    .token_for(&registration.target, &registration.agent_id)
            })
            .flatten()
    }

    /// The channel's name, as the reply instructions need it, from this
    /// agent's channel list; `None` while it cannot be read.
    pub(super) async fn channel_name(
        &self,
        registration: &Registration,
        token: &Secret,
        id: &str,
    ) -> Option<String> {
        if let Some(name) = self.delivery_state().channel_names.get(id) {
            return Some(name.clone());
        }
        let agent = crate::relay::client::agent_client(&registration.base_url, token).ok()?;
        let listed = agent.list_channels(false).await.ok()?;
        let mut state = self.delivery_state();
        for channel in listed {
            state.channel_names.insert(channel.id, channel.name);
        }
        state.channel_names.get(id).cloned()
    }

    /// The posts with their attachments saved and fetch hints added.
    pub(super) async fn with_files(
        &self,
        posts: Vec<Delivery>,
        registration: &Registration,
        token: &Secret,
    ) -> Vec<Delivery> {
        let mut saved = Vec::with_capacity(posts.len());
        for post in posts {
            let mut post = self
                .with_saved_attachments(&post, &registration.base_url, token)
                .await
                .unwrap_or(post);
            self.add_fetch_hints(&registration.target, &mut post.attachments)
                .await;
            saved.push(post);
        }
        saved
    }

    /// The hosted MCP entry a session of `kind` has its tools from: a
    /// Desktop profile names its own for Codex chats ([`hosted_mcp::server_for`]),
    /// the one it installs; every other session has the stock entry.
    pub(crate) fn hosted_mcp_server(&self, kind: SessionKind) -> String {
        if kind == SessionKind::Codex {
            hosted_mcp::server_for(&self.config)
        } else {
            hosted_mcp::MCP.into()
        }
    }

    /// The prompt for `posts`, with as many of them, from the first, as the
    /// session can be handed in one ([`Injector::prompt_fits`]). A post too
    /// long on its own is still tried, and refused, by itself.
    ///
    /// [`Injector::prompt_fits`]: crate::relay::inject::Injector::prompt_fits
    pub(super) async fn fitted_prompt(
        &self,
        registration: &Registration,
        channel: &str,
        mut posts: Vec<Delivery>,
    ) -> (Vec<Delivery>, String) {
        loop {
            // They name the last post's thread.
            let lines = self
                .channel_prompt_lines(registration, channel, &posts)
                .await;
            let text = coalesced_text(&posts, &registration.name, channel, &lines);
            let injector = &self.plugins.injector;
            if posts.len() <= 1 || injector.prompt_fits(&registration.target, &text) {
                return (posts, text);
            }
            posts.pop();
        }
    }

    /// The lines after a channel injection's attribution: how to reply in
    /// the latest post's thread, then the host's note when the app the
    /// session runs in does not show relayed messages (as for a DM).
    pub(super) async fn channel_prompt_lines(
        &self,
        registration: &Registration,
        channel: &str,
        posts: &[Delivery],
    ) -> String {
        let thread = posts.last().map(thread_target).unwrap_or_default();
        let injector = self.plugins.injector.clone();
        let target = registration.target.clone();
        let (socket, note) = tokio::task::spawn_blocking(move || {
            (injector.relay_socket(&target), injector.host_note(&target))
        })
        .await
        .unwrap_or_default();
        let kind = registration.target.kind;
        let session_token = self.session_send_token(registration);
        let command = |subscribe: Option<bool>| {
            let (path, probe) = socket.as_ref()?;
            match subscribe {
                None => channel_reply_command_with_token(
                    path,
                    channel,
                    thread,
                    kind,
                    *probe,
                    session_token.as_deref(),
                ),
                Some(join) => channel_subscription_command(path, channel, join, kind, *probe),
            }
        };
        let (reply, unsubscribe) = (command(None), command(Some(false)));
        // Only join_relay reads it.
        let web_address = (matches!(kind, SessionKind::ClaudeCloud | SessionKind::Copilot)
            && socket.is_none())
        .then(|| {
            self.store
                .read(|store| store.link_address_for(registration, &self.machine_prefix))
        });
        let access = self.relay_mcp_access(&registration.target);
        if kind == SessionKind::Aside && access != hosted_mcp::McpAccess::Declared {
            return crate::relay::aside::channel_lines(channel, thread);
        }
        let server = self.hosted_mcp_server(kind);
        let lines = ChannelReply {
            server: &server,
            access,
            channel,
            thread_id: thread,
            socket_reply: reply.as_deref(),
            socket_unsubscribe: unsubscribe.as_deref(),
            web_address: web_address.as_deref(),
        }
        .lines();
        let lines = if reply.is_some() && access != hosted_mcp::McpAccess::Declared {
            hosted_mcp::with_socket_shell_guidance(lines, kind)
        } else {
            lines
        };
        match note {
            Some(note) => format!("{lines}\n{note}"),
            None => lines,
        }
    }

    /// The reply lines for a direct message, mention or thread reply, by
    /// what the session can use ([`hosted_mcp::dm_reply_hint`]).
    pub(in crate::relay::delivery) async fn dm_reply_lines(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<String> {
        let injector = self.plugins.injector.clone();
        let target = registration.target.clone();
        // An exact address in a thread others read is refused
        // (`ReplyBinding::SharedThread`): answered there by name.
        let address = delivery
            .sender_address
            .clone()
            .filter(|_| !delivery.in_shared_thread());
        let to = address.is_none().then(|| delivery.sender.clone()).flatten();
        let parent = delivery.message_id.clone();
        let recipient = address.clone().or_else(|| to.clone())?;
        let session_token = self.session_send_token(registration);
        let socket = tokio::task::spawn_blocking(move || match session_token {
            // Only this session's own turn is handed its token.
            Some(token) => injector.reply_hint_with_token(
                &target,
                to.as_deref(),
                address.as_deref(),
                &parent,
                Some(&token),
            ),
            None => injector.reply_hint(&target, to.as_deref(), address.as_deref(), &parent),
        })
        .await
        .ok()
        .flatten();
        // A generated socket reply runs as this Codex chat. A declared or
        // linked MCP describes tool access and does not choose the actor
        // for this delivery's reply.
        if let Some(command) = socket
            .as_deref()
            .filter(|_| registration.target.kind == SessionKind::Codex)
        {
            return Some(hosted_mcp::with_socket_shell_guidance(
                format!("{command}\n{}", hosted_mcp::CODEX_SOCKET_ROUTE_LINE),
                SessionKind::Codex,
            ));
        }
        // A headless spawned session answers through the socket only: that
        // sends as the session and claims its automatic answer, where a
        // hosted MCP reply would go unseen here and be answered twice.
        let spawned = registration
            .spawn
            .as_ref()
            .is_some_and(|spawn| spawn.taken_over_at.is_none());
        let access = if spawned {
            hosted_mcp::McpAccess::SocketOnly
        } else {
            self.relay_mcp_access(&registration.target)
        };
        // The hints use it only for join_relay.
        let link_address = self
            .store
            .read(|store| store.link_address_for(registration, &self.machine_prefix));
        if registration.target.kind == SessionKind::Copilot {
            return hosted_mcp::copilot_reply_hint(
                access,
                &recipient,
                &delivery.message_id,
                socket.as_deref(),
                &link_address,
            );
        }
        if registration.target.kind == SessionKind::ClaudeCloud && socket.is_none() {
            return hosted_mcp::web_reply_hint(
                access,
                &recipient,
                &delivery.message_id,
                &link_address,
            );
        }
        let server = self.hosted_mcp_server(registration.target.kind);
        hosted_mcp::dm_reply_hint_for(
            &server,
            access,
            &recipient,
            &delivery.message_id,
            socket.as_deref(),
            &link_address,
        )
        .map(|hint| {
            if socket.is_some() && access != hosted_mcp::McpAccess::Declared {
                hosted_mcp::with_socket_shell_guidance(hint, registration.target.kind)
            } else {
                hint
            }
        })
    }
}
