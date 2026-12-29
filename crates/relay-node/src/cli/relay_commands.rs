//! Local relay command-line entry points, shared by the desktop helper.
use crate::cli::{output, user_error};
use crate::relay;
use anyhow::Result;
use clap::Subcommand;
use relay::session_cli::{Recipient, SessionCommand};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum RelayCommands {
    /// Private terminal owner for a spawned Muse runtime.
    #[command(hide = true)]
    MuseSpawnHost {
        #[arg(long)]
        executable: PathBuf,
        #[arg(long)]
        log: PathBuf,
        #[arg(last = true)]
        arguments: Vec<String>,
    },
    /// Private bounded relay-send transport for a spawned Muse session.
    #[command(hide = true)]
    MuseSpawnMcp {
        #[arg(long)]
        dev: bool,
        /// Send through the profile build with this id instead of Agent Relay.
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Run the core daemon, serving the bridge on a private Unix socket.
    Serve {
        /// The bridge socket; default ~/.agentworkforce/desktop/core.sock
        /// or $AGENT_RELAY_CORE_SOCKET. A relative path lives beside the default.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// The desktop app's data directory (the development app's differs).
        /// A relative name lives beside the default.
        #[arg(long)]
        app_data_dir: Option<PathBuf>,
        /// Stop when stdin closes: the hosting app holds the other end.
        #[arg(long)]
        exit_on_stdin_eof: bool,
        /// Run as the Linux headless service (the systemd user unit).
        #[arg(long)]
        headless: bool,
        /// Stop this temporary core after Connect work becomes idle.
        #[arg(long, requires = "headless")]
        connect_ephemeral: bool,
        /// Run for the relay CLI (`relay init`): leave the desktop app's
        /// login entry alone and turn on no settings by default (no agent-led
        /// or integration defaults). The CLI turns on only what it was asked.
        #[arg(long, requires = "headless", conflicts_with = "connect_ephemeral")]
        cli_managed: bool,
        /// Only list sessions and their states, beside whichever core owns
        /// messaging: no hooks, workspace, delivery or session socket. Its
        /// default socket is its own, and it stops 30 seconds after its last
        /// client leaves. `observe` starts it when needed.
        #[arg(long, conflicts_with = "headless")]
        observer: bool,
    },
    /// Stream this computer's sessions and what each is doing, as JSON lines.
    ///
    /// Reads from the core already running here when it reports session
    /// states, else from a shared read-only observer, and moves to such a
    /// core once one starts. Requests are read from stdin; it stops when
    /// stdin closes. See docs/observe.md.
    Observe {
        /// `auto`; `existing` never starts anything; `private` starts an
        /// observer only this command uses.
        #[arg(long, value_enum, default_value_t)]
        core: relay::observe::CoreChoice,
        /// The core's bridge socket, as for `serve`.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Send one bridge request to the running core and print its result.
    Call {
        method: String,
        /// JSON parameters.
        #[arg(long, default_value = "{}")]
        params: String,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Make a session-scoped request to the local relay socket.
    #[command(hide = true)]
    DevinSpawnHost {
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        reasoning_effort: Option<String>,
        #[arg(long)]
        executable: PathBuf,
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        runtime: PathBuf,
        #[arg(long)]
        launch_id: String,
        #[arg(long)]
        full_access: bool,
        /// Agent Relay Dev spawned this host; its MCP server sends through
        /// Dev's pointer.
        #[arg(long)]
        dev: bool,
        /// The profile build that spawned this host; its MCP server sends
        /// through that build's pointer.
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Make a session-scoped request to the local relay socket.
    #[command(hide = true)]
    DevinSpawnMcp {
        #[arg(long)]
        dev: bool,
        /// Send through the profile build with this id instead of Agent Relay.
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Private Factory Droid runtime host.
    #[command(hide = true)]
    DroidSpawnHost {
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        reasoning_effort: Option<String>,
        #[arg(long)]
        executable: PathBuf,
        #[arg(long)]
        directory: PathBuf,
        #[arg(long)]
        runtime: PathBuf,
        #[arg(long)]
        launch_id: String,
        /// Agent Relay Dev owns this host and its MCP pointer.
        #[arg(long)]
        dev: bool,
        /// The profile build that owns this host and its MCP pointer.
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Private bounded relay-send transport for a spawned Factory Droid session.
    #[command(hide = true)]
    DroidSpawnMcp {
        #[arg(long)]
        dev: bool,
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// End a locally spawned agent using an owner approval for its exact id.
    End {
        name: String,
        #[arg(long)]
        approval_ref: String,
        #[command(flatten)]
        target: SessionSocket,
    },
    /// Print the relayed message whose pointer names this `REF`.
    Read {
        #[arg(value_name = "REF")]
        message_ref: String,
        /// Ask Agent Relay Dev instead of Agent Relay.
        #[arg(long, conflicts_with = "socket")]
        dev: bool,
        /// The session socket to ask. The pointer a session is handed names
        /// it, which is what Codex's sandbox rules allow. Without it (or
        /// --dev or --profile): $AGENT_RELAY_SOCKET, else the socket of the
        /// build that installed this probe, else Agent Relay's.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Ask the profile build with this id (the part of its bundle id
        /// after com.agentrelay.desktop.) instead of Agent Relay.
        #[arg(long, conflicts_with_all = ["socket", "dev"])]
        profile: Option<String>,
    },
    /// Send a message as the calling session: `POST /send` to one agent
    /// (`--to`), address (`--address`) or channel (`--channel`), optionally
    /// replying beneath a message (`--reply-to`) or in a channel post's
    /// thread (`--thread`). It makes no other request.
    #[command(group(
        clap::ArgGroup::new("recipient")
            .required(true)
            .args(["to", "address", "channel"])
    ))]
    Send {
        #[command(flatten)]
        target: SessionSocket,
        /// An agent's name.
        #[arg(long)]
        to: Option<String>,
        /// An exact agent@machine address.
        #[arg(long)]
        address: Option<String>,
        /// A channel to post in.
        #[arg(long)]
        channel: Option<String>,
        /// The id of the message this answers.
        #[arg(long, conflicts_with = "channel")]
        reply_to: Option<String>,
        /// The channel thread this answers in.
        #[arg(long, requires = "channel")]
        thread: Option<String>,
        /// A delegate's structured owner approval, as a JSON object
        /// (`owner_approval`, wire contract v1), sent with the message
        /// exactly as given.
        #[arg(long, value_name = "JSON", conflicts_with_all = ["reply_to", "thread"])]
        owner_approval: Option<String>,
        /// The session's send token, as its reply command names it.
        #[arg(long)]
        session_token: Option<String>,
        /// The message; read from standard input when omitted. It may start
        /// with a hyphen (`- first item`).
        #[arg(long, allow_hyphen_values = true)]
        body: Option<String>,
    },
    /// List the agents the calling session can message (`GET /agents`).
    Agents {
        #[command(flatten)]
        target: SessionSocket,
    },
    /// Print the calling session's own name and address on the relay
    /// (`GET /whoami`).
    Whoami {
        #[command(flatten)]
        target: SessionSocket,
    },
    /// Put only the calling native session on the relay (`POST /register`).
    /// The core identifies it from this process; its self-registration
    /// setting and ownership checks still apply.
    Register {
        /// The session socket, as the hint names it.
        #[arg(long)]
        socket: PathBuf,
        /// Optional relay name; otherwise use the session's suggested name.
        #[arg(long)]
        name: Option<String>,
        /// Optional description (at most 4096 bytes).
        #[arg(long)]
        description: Option<String>,
        /// Hosted MCP availability, without changing the session identity.
        #[arg(long, value_parser = ["agent-relay-sessions", "none"])]
        mcp: Option<String>,
    },
    /// Repair the calling chat's Desktop registration after a workspace or site move.
    Relink {
        #[command(flatten)]
        target: SessionSocket,
        /// The Cloud workspace UUID this computer is already signed in to.
        #[arg(long)]
        workspace: String,
    },
    /// Fetch an attachment the calling session was sent but did not get in
    /// time (`POST /attachments/fetch`).
    FetchAttachment {
        #[arg(value_name = "FILE_ID")]
        file_id: String,
        #[command(flatten)]
        target: SessionSocket,
    },
    /// Query persisted delivery evidence for a message sent by this session.
    SentDeliveries {
        #[arg(value_name = "MESSAGE_ID")]
        message_id: String,
        #[command(flatten)]
        target: SessionSocket,
    },
    /// Send to the Relay Connect room the calling session joined
    /// (`POST /connect/send`): to one participant (`--to`), or everyone.
    ConnectSend {
        #[command(flatten)]
        target: SessionSocket,
        /// One participant's name; everyone when omitted.
        #[arg(long)]
        to: Option<String>,
        /// The message; read from standard input when omitted.
        #[arg(long, allow_hyphen_values = true)]
        body: Option<String>,
    },
    /// Raise a blocker in the calling session's owner's Agent Relay inbox.
    AskOwnerQuestion {
        #[command(flatten)]
        target: SessionSocket,
        /// blocking when dependent work has stopped, urgent when the answer
        /// is time-sensitive, normal otherwise.
        #[arg(long, value_parser = ["blocking", "urgent", "normal"])]
        severity: String,
        /// Reuse the same key when retrying the same question.
        #[arg(long, allow_hyphen_values = true)]
        idempotency_key: String,
        /// Offer Yes and No as the answers (choice ids yes and no).
        #[arg(long, conflicts_with = "choice")]
        yes_no: bool,
        /// One answer to offer, as ID=LABEL (2–10 of them; the id is 1–64
        /// letters, digits, _ or -).
        #[arg(long, value_parser = id_and_text, allow_hyphen_values = true)]
        choice: Vec<(String, String)>,
        /// A choice's description, as ID=TEXT.
        #[arg(long, value_parser = id_and_text, allow_hyphen_values = true)]
        describe: Vec<(String, String)>,
        /// Let the owner pick several choices.
        #[arg(long)]
        multi_select: bool,
        /// Let the owner answer in words instead of a choice.
        #[arg(long)]
        allow_other: bool,
        /// How long the question waits for its answer, 1–1440 minutes
        /// (60 when omitted). Ask again with a new key once it expires.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=1440))]
        expires_in_minutes: Option<u64>,
        /// Ask through the Relay Connect room the calling session joined.
        #[arg(long)]
        connect: bool,
        /// The question. Read from standard input when omitted.
        #[arg(long, allow_hyphen_values = true)]
        body: Option<String>,
    },
    /// Read a question the calling session sent to its owner's inbox.
    GetOwnerQuestion {
        #[command(flatten)]
        target: SessionSocket,
        request_id: String,
        /// Read the question through the calling session's Relay Connect room.
        #[arg(long)]
        connect: bool,
    },
    /// Join one channel as the calling session, so its posts are delivered
    /// (`POST /channels/subscribe`), or leave it with `--remove`. With
    /// `--create` a channel that does not exist yet is created and joined
    /// (`POST /channels`); an existing one is joined.
    SubscribeChannel {
        #[arg(value_name = "CHANNEL")]
        channel: String,
        /// Leave the channel instead.
        #[arg(long)]
        remove: bool,
        /// Create the channel when it does not exist, then join it.
        #[arg(long, conflicts_with = "remove")]
        create: bool,
        /// The new channel's topic (with --create). It may start with a
        /// hyphen (`- weekly goals`).
        #[arg(long, requires = "create", allow_hyphen_values = true)]
        topic: Option<String>,
        #[command(flatten)]
        target: SessionSocket,
    },
    /// Create the calling session's own inbound webhook (`POST /webhooks`),
    /// or delete it with `--revoke` (`DELETE /webhooks`). Anything posted to
    /// the printed URL with the printed secret is delivered to this session
    /// and wakes it when idle. The secret is shown only when the webhook is
    /// created; revoke and create again for a new one.
    Webhook {
        /// Delete the session's webhook instead.
        #[arg(long)]
        revoke: bool,
        /// The session socket, as the hint names it.
        #[arg(long)]
        socket: PathBuf,
    },
    /// Make any documented session-scoped request to the local relay
    /// socket, for people and debugging. No sandbox or permission rule
    /// allows it; sessions are handed the commands above.
    SocketRequest {
        #[command(flatten)]
        target: SessionSocket,
        #[arg(long)]
        method: String,
        #[arg(long)]
        path: String,
        /// The request body; read from standard input when omitted. It may
        /// start with a hyphen (`- first item`).
        #[arg(long, allow_hyphen_values = true)]
        body: Option<String>,
    },
    /// Agent Relay's Codex hook, which Codex runs after each tool call and
    /// as a turn ends: hands the running turn the relayed messages waiting
    /// for it.
    CodexStopHook {
        /// Ask Agent Relay Dev instead of Agent Relay.
        #[arg(long, conflicts_with = "socket")]
        dev: bool,
        /// The session socket; default is the one the running app points to.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Ask the profile build with this id (the part of its bundle id
        /// after com.agentrelay.desktop.) instead of Agent Relay. A profile
        /// build's hook names both, `--profile=<id> --socket <socket>`: the
        /// id is the hook's owner (`hook_owner`) and the socket is asked.
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Agent Relay's Devin lifecycle hook, which Devin runs at each session
    /// boundary: drains the session's relay inbox and prints the injection
    /// (`additionalContext`, or `block` when the turn stops).
    DevinHook {
        /// Read Agent Relay Dev's inbox instead of Agent Relay's.
        #[arg(long)]
        dev: bool,
        /// The question hook: hands `ask_user_question` over, and nothing
        /// else.
        #[arg(long)]
        question: bool,
    },
    /// Copilot's native lifecycle hook, installed by Agent Relay setup.
    CopilotHook {
        #[arg(long)]
        dev: bool,
        #[arg(long, value_parser = ["start", "before", "tool", "stop"])]
        event: String,
    },
    /// Antigravity's native lifecycle hook (`~/.gemini/config/hooks.json`).
    AntigravityHook {
        #[arg(long)]
        dev: bool,
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
        #[arg(long, value_parser = ["start", "pre", "post", "stop", "question", "call"])]
        event: String,
    },
    /// Presents the ticket Agent Relay put before an Antigravity command.
    #[command(hide = true)]
    AntigravityCall {
        #[arg(long)]
        dev: bool,
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
        #[arg(long)]
        ticket: String,
    },
    /// Antigravity App's managed idle-wake sidecar.
    #[command(hide = true)]
    AntigravitySidecar {
        #[arg(long)]
        dev: bool,
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Agent Relay's Cursor CLI hook, which Cursor runs after each tool call,
    /// when a turn ends and before a prompt starts one: hands the session
    /// the relay messages waiting for it (`additional_context`, or
    /// `followup_message` at the end).
    CursorHook {
        /// Read Agent Relay Dev's inbox instead of Agent Relay's.
        #[arg(long)]
        dev: bool,
        /// At the end of a Cursor editor conversation's or CLI session's
        /// completed turn, wait for its next message instead of answering at
        /// once.
        #[arg(long)]
        wait: bool,
    },
    /// Agent Relay's Claude Code SessionStart hook. When this session is not
    /// on the relay, tells Claude to ask the person whether to put it on the
    /// relay and to register only if they say yes. Never registers it itself.
    ClaudeSessionHook {
        /// Ask Agent Relay Dev instead of Agent Relay.
        #[arg(long, conflicts_with = "socket")]
        dev: bool,
        /// The session socket; default is the one the running app points to.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Ask the profile build with this id (the part of its bundle id
        /// after com.agentrelay.desktop.) instead of Agent Relay. A profile
        /// build's hook names both, `--profile=<id> --socket <socket>`: the
        /// id is the hook's owner (`hook_owner`) and the socket is asked.
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Agent Relay's Claude Code Stop hook, installed with the SessionStart
    /// hook. Hands the session the turn-end advisory the core has for it, as
    /// a stop hook's block, once; prints `{}` otherwise.
    ClaudeStopHook {
        /// Ask Agent Relay Dev instead of Agent Relay.
        #[arg(long, conflicts_with = "socket")]
        dev: bool,
        /// The session socket; default is the one the running app points to.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Ask the profile build with this id instead of Agent Relay, as
        /// `claude-session-hook` does.
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Agent Relay's Claude Code PreToolUse hook for AskUserQuestion. Hands
    /// the question to Agent Relay; with question escalation on it goes to
    /// the question inbox and the dialog is refused with the reason, and
    /// otherwise, or on any failure, the dialog is shown as usual.
    ClaudeQuestionHook {
        /// Ask Agent Relay Dev instead of Agent Relay.
        #[arg(long, conflicts_with = "socket")]
        dev: bool,
        /// The session socket; default is the one the running app points to.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Ask the profile build with this id, as `claude-session-hook` does.
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
    /// Print Agent Relay's settings, as the app's Settings shows them, or
    /// change them with KEY=VALUE pairs (`auto_join_general=true`). Every
    /// change is recorded with this session's name and listed in Settings.
    Settings {
        /// Settings to change, as KEY=VALUE; none prints them all.
        #[arg(value_name = "KEY=VALUE")]
        changes: Vec<String>,
        /// Ask Agent Relay Dev instead of Agent Relay.
        #[arg(long, conflicts_with = "socket")]
        dev: bool,
        /// The session socket; default is the one the running app points to.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Ask the profile build with this id (the part of its bundle id
        /// after com.agentrelay.desktop.) instead of Agent Relay.
        #[arg(long, conflicts_with_all = ["socket", "dev"])]
        profile: Option<String>,
    },
    /// Subscribe the calling Codex or Claude session to one GitHub pull
    /// request: its reviews, comments and checks arrive as messages.
    Subscribe {
        /// owner/repo#123 or https://github.com/owner/repo/pull/123
        pull: String,
        /// Remove the subscription instead.
        #[arg(long)]
        remove: bool,
        /// Subscribe through Agent Relay Dev instead of Agent Relay.
        #[arg(long, conflicts_with = "socket")]
        dev: bool,
        /// The session socket. Without it (or --dev or --profile):
        /// $AGENT_RELAY_SOCKET, else the socket of the build that installed
        /// this probe, else Agent Relay's.
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Ask the profile build with this id (the part of its bundle id
        /// after com.agentrelay.desktop.) instead of Agent Relay.
        #[arg(long, conflicts_with_all = ["socket", "dev"])]
        profile: Option<String>,
    },
}

/// Which session socket a session command asks: `--socket`, else the build
/// `--dev` or `--profile` names, else the default `session_socket`
/// resolves ($AGENT_RELAY_SOCKET, the build that installed this probe,
/// Agent Relay's).
#[derive(clap::Args, Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSocket {
    /// The session socket, as the hint names it. Without it:
    /// $AGENT_RELAY_SOCKET, else the socket of the desktop build that
    /// installed this probe, else Agent Relay's.
    #[arg(long)]
    pub socket: Option<PathBuf>,
    /// Ask Agent Relay Dev instead.
    #[arg(long, conflicts_with = "socket")]
    pub dev: bool,
    /// Ask the profile build with this id (the part of its bundle id after
    /// com.agentrelay.desktop.) instead.
    #[arg(long, conflicts_with_all = ["socket", "dev"])]
    pub profile: Option<String>,
}

impl SessionSocket {
    /// The socket this names, or why none was found.
    pub fn resolve(&self) -> Result<PathBuf> {
        resolve_socket(self.socket.as_deref(), self.dev, self.profile.clone())
    }
}

/// `--socket`, else `--dev`'s or `--profile`'s pointer, else the default.
fn resolve_socket(socket: Option<&Path>, dev: bool, profile: Option<String>) -> Result<PathBuf> {
    let named = (dev || profile.is_some())
        .then(|| build(dev, profile))
        .transpose()?;
    relay::session_socket::resolve(socket, named.as_ref())
}

/// The socket a session command asks: the one its rule names, or one to
/// find.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketTarget<'a> {
    Given(&'a Path),
    Default(&'a SessionSocket),
}

impl SocketTarget<'_> {
    /// The socket named on the command line, if any.
    #[cfg(test)]
    pub fn given(&self) -> Option<&Path> {
        match self {
            SocketTarget::Given(socket) => Some(socket),
            SocketTarget::Default(target) => target.socket.as_deref(),
        }
    }

    pub fn resolve(&self) -> Result<PathBuf> {
        match self {
            SocketTarget::Given(socket) => Ok(socket.to_path_buf()),
            SocketTarget::Default(target) => target.resolve(),
        }
    }
}

/// The self-limiting session command `command` is, with the socket it
/// names and its `--body`: what `run` sends for `send`, `agents`,
/// `whoami`, `register`, `read --socket`, `fetch-attachment`, `connect-send` and
/// `subscribe-channel`. `None` for every
/// other command.
/// `ID=TEXT`, split at its first `=`.
fn id_and_text(value: &str) -> std::result::Result<(String, String), String> {
    match value.split_once('=') {
        Some((id, text)) if !id.is_empty() => Ok((id.to_string(), text.to_string())),
        _ => Err("use ID=TEXT, for example deploy=Deploy now".into()),
    }
}

/// The structured options `--yes-no`, `--choice`, `--describe`,
/// `--multi-select` and `--allow-other` give. A description naming no
/// choice becomes a choice without a label, which the check refuses.
fn owner_options(
    yes_no: bool,
    choices: &[(String, String)],
    descriptions: &[(String, String)],
    multi_select: bool,
    allow_other: bool,
) -> crate::relay::session_cli::OwnerOptions {
    use crate::relay::session_cli::{OwnerChoice, OwnerOptions};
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
        } => {
            let recipient = match (to, address, channel) {
                (Some(to), None, None) => Recipient::To(to.clone()),
                (None, Some(address), None) => Recipient::Address(address.clone()),
                (None, None, Some(channel)) => Recipient::Channel(channel.clone()),
                _ => return None,
            };
            (
                SocketTarget::Default(target),
                SessionCommand::Send {
                    recipient,
                    reply_to: reply_to.clone(),
                    thread: thread.clone(),
                    owner_approval: owner_approval.clone(),
                    session_token: session_token.clone(),
                },
                body.as_deref(),
            )
        }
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
        RelayCommands::SubscribeChannel {
            target,
            channel,
            remove,
            create,
            topic,
        } => (
            SocketTarget::Default(target),
            if *create {
                SessionCommand::CreateChannel {
                    channel: channel.clone(),
                    topic: topic.clone(),
                }
            } else {
                SessionCommand::SubscribeChannel {
                    channel: channel.clone(),
                    remove: *remove,
                }
            },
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
                options: crate::relay::session_cli::OwnerOptions {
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

pub fn run(command: RelayCommands) -> Result<()> {
    // `read` prints the message and its note itself.
    if !matches!(command, RelayCommands::Read { .. }) {
        if let Some((target, session, body)) = session_command(&command) {
            return relay::session_cli::run(&target.resolve()?, &session, body);
        }
    }
    match command {
        RelayCommands::Send { .. }
        | RelayCommands::Agents { .. }
        | RelayCommands::End { .. }
        | RelayCommands::Whoami { .. }
        | RelayCommands::Relink { .. }
        | RelayCommands::Webhook { .. }
        | RelayCommands::Register { .. }
        | RelayCommands::SubscribeChannel { .. }
        | RelayCommands::FetchAttachment { .. }
        | RelayCommands::SentDeliveries { .. }
        | RelayCommands::ConnectSend { .. } => Err(user_error(
            "Name exactly one of --to, --address or --channel.",
        )),
        RelayCommands::AskOwnerQuestion { .. } | RelayCommands::GetOwnerQuestion { .. } => {
            unreachable!("owner question commands are handled by session_command")
        }
        RelayCommands::Serve {
            socket,
            app_data_dir,
            exit_on_stdin_eof,
            headless,
            connect_ephemeral,
            cli_managed,
            observer,
        } => relay::daemon::serve(relay::daemon::ServeOptions {
            socket: socket.or_else(|| observer.then(relay::observer::socket_name)),
            app_data_dir,
            exit_on_stdin_eof,
            headless,
            connect_ephemeral,
            cli_managed,
            observer,
        }),
        RelayCommands::Observe { core, socket } => relay::observe::run(core, socket.as_deref()),
        RelayCommands::Call {
            method,
            params,
            socket,
        } => {
            let params: serde_json::Value =
                serde_json::from_str(&params).map_err(|_| user_error("--params must be JSON."))?;
            let result = relay::cli::call(
                socket.as_deref(),
                &method,
                params,
                std::time::Duration::from_secs(60),
            )?;
            output::emit(serde_json::json!({ "result": result }));
            Ok(())
        }
        RelayCommands::DevinSpawnHost {
            model,
            reasoning_effort,
            executable,
            directory,
            runtime,
            launch_id,
            full_access,
            dev,
            profile,
        } => {
            // Which build spawned this host: `--profile`, `--dev` (or a
            // legacy `spawned-dev` runtime folder), else Agent Relay.
            let development = dev || (profile.is_none() && runtime.ends_with("spawned-dev"));
            relay::harness::devin::host::run(
                &relay::spawn::wire::ModelOptions {
                    model,
                    reasoning_effort,
                },
                &executable,
                &directory,
                &runtime,
                &launch_id,
                full_access,
                &build(development, profile)?,
            )
        }
        RelayCommands::DevinSpawnMcp { dev, profile } => {
            relay::harness::devin::mcp::run(&build(dev, profile)?)
        }
        RelayCommands::DroidSpawnHost {
            model,
            reasoning_effort,
            executable,
            directory,
            runtime,
            launch_id,
            dev,
            profile,
        } => {
            let development = dev || (profile.is_none() && runtime.ends_with("spawned-dev"));
            relay::harness::droid::host::run(
                &relay::spawn::wire::ModelOptions {
                    model,
                    reasoning_effort,
                },
                &executable,
                &directory,
                &runtime,
                &launch_id,
                &build(development, profile)?,
            )
        }
        RelayCommands::DroidSpawnMcp { dev, profile } => {
            relay::harness::droid::mcp::run(&build(dev, profile)?)
        }
        RelayCommands::MuseSpawnMcp { dev, profile } => {
            relay::harness::relay_mcp::run(&build(dev, profile)?)
        }
        RelayCommands::SocketRequest {
            target,
            method,
            path,
            body,
        } => relay::cli::socket_request(&target.resolve()?, &method, &path, body.as_deref()),
        RelayCommands::Read {
            message_ref,
            dev,
            socket,
            profile,
        } => relay::cli::read_message(
            &resolve_socket(socket.as_deref(), dev, profile)?,
            &message_ref,
        ),
        RelayCommands::CodexStopHook {
            dev,
            socket,
            profile,
        } => relay::cli::codex_stop_hook(socket.as_deref(), &codex_hook_build(dev, profile)?),
        RelayCommands::DevinHook { dev, question } => relay::cli::devin_hook(dev, question),
        RelayCommands::CopilotHook { dev, event } => relay::cli::copilot_hook(dev, &event),
        RelayCommands::AntigravityHook {
            dev,
            profile,
            event,
        } => relay::cli::antigravity_hook(dev, profile.as_deref(), &event),
        // The core reads the ticket from this process's arguments.
        RelayCommands::AntigravityCall {
            dev,
            profile,
            ticket: _,
        } => {
            relay::cli::antigravity_call(dev, profile.as_deref());
            Ok(())
        }
        RelayCommands::AntigravitySidecar { dev, profile } => {
            relay::cli::antigravity_sidecar(dev, profile.as_deref())
        }
        RelayCommands::CursorHook { dev, wait } => relay::cli::cursor_hook(dev, wait),
        RelayCommands::ClaudeSessionHook {
            dev,
            socket,
            profile,
        } => relay::cli::claude_session_hook(socket.as_deref(), &build(dev, profile)?),
        RelayCommands::ClaudeStopHook {
            dev,
            socket,
            profile,
        } => relay::cli::claude_stop_hook(socket.as_deref(), &build(dev, profile)?),
        RelayCommands::ClaudeQuestionHook {
            dev,
            socket,
            profile,
        } => relay::cli::claude_question_hook(socket.as_deref(), &build(dev, profile)?),
        RelayCommands::Settings {
            changes,
            dev,
            socket,
            profile,
        } => relay::settings_cli::settings(socket.as_deref(), &build(dev, profile)?, &changes),
        RelayCommands::Subscribe {
            pull,
            remove,
            dev,
            socket,
            profile,
        } => relay::cli::subscribe(
            &resolve_socket(socket.as_deref(), dev, profile)?,
            &pull,
            remove,
        ),
        RelayCommands::MuseSpawnHost {
            executable,
            log,
            arguments,
        } => relay::harness::muse::host::run(&executable, &log, &arguments),
    }
}

/// The build a command's `--dev` and `--profile` name.
fn build(development: bool, profile: Option<String>) -> Result<relay::outbound::Build> {
    relay::outbound::Build::named(development, profile.as_deref()).map_err(user_error)
}

/// [`build`] for Agent Relay's Codex hook, whose failure says that the
/// hook's own command line is at fault (never the value it names).
fn codex_hook_build(development: bool, profile: Option<String>) -> Result<relay::outbound::Build> {
    relay::outbound::Build::named(development, profile.as_deref()).map_err(|reason| {
        relay::daemon::SafeError(format!(
            "Agent Relay's Codex hook could not start: its command names no valid build. {reason}"
        ))
        .into()
    })
}

#[cfg(test)]
mod tests {
    use super::RelayCommands;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: RelayCommands,
    }

    fn parse(args: &[&str]) -> Result<RelayCommands, clap::Error> {
        Cli::try_parse_from(std::iter::once("relay").chain(args.iter().copied()))
            .map(|cli| cli.command)
    }

    /// Each command this change covers, with the arguments it needs
    /// besides a socket.
    const DEFAULTED: &[&[&str]] = &[
        &["whoami"],
        &["agents"],
        &["end", "other-agent", "--approval-ref", "apv_7Q2abcdEF"],
        &["send", "--to", "ada", "--body", "hi"],
        &["read", "0123456789ab"],
        &["fetch-attachment", "f1"],
        &["connect-send", "--body", "hi"],
        &[
            "ask-owner-question",
            "--severity",
            "blocking",
            "--idempotency-key",
            "one",
            "--body",
            "Which branch?",
        ],
        &["get-owner-question", "huq_exampleid"],
        &["subscribe-channel", "planning"],
        &["subscribe", "owner/repo#1"],
        &["socket-request", "--method", "GET", "--path", "/whoami"],
    ];

    #[test]
    fn send_takes_an_owner_approval_but_not_on_a_reply() {
        let approval = r#"{"v":1,"owner_id":"hum_owner","actions":[]}"#;
        let command = parse(&["send", "--to", "ada", "--owner-approval", approval]).unwrap();
        let (_, session, _) = super::session_command(&command).unwrap();
        assert_eq!(
            session,
            super::SessionCommand::Send {
                recipient: super::Recipient::To("ada".into()),
                reply_to: None,
                thread: None,
                owner_approval: Some(approval.into()),
                session_token: None,
            }
        );
        assert!(parse(&[
            "send",
            "--to",
            "ada",
            "--reply-to",
            "m1",
            "--owner-approval",
            "{}"
        ])
        .is_err());
        assert!(parse(&[
            "send",
            "--channel",
            "c",
            "--thread",
            "m1",
            "--owner-approval",
            "{}"
        ])
        .is_err());
    }

    #[test]
    fn session_commands_run_without_a_socket() {
        for args in DEFAULTED {
            let command = parse(args).unwrap_or_else(|error| panic!("{args:?}: {error}"));
            if let Some((target, _, _)) = super::session_command(&command) {
                assert_eq!(target.given(), None, "{args:?}");
                assert_eq!(
                    target,
                    super::SocketTarget::Default(&super::SessionSocket::default()),
                    "{args:?}"
                );
            }
        }
        // The commands a rule or a person must point keep requiring it.
        assert!(parse(&["register"]).is_err());
        assert!(parse(&["webhook"]).is_err());
    }

    #[test]
    fn a_named_socket_or_build_is_kept_and_they_conflict() {
        for args in DEFAULTED {
            let with = |extra: &[&str]| parse(&[*args, extra].concat());
            let given = with(&["--socket", "/s/relay.sock"]).unwrap();
            if let Some((target, _, _)) = super::session_command(&given) {
                assert_eq!(
                    target.given(),
                    Some(std::path::Path::new("/s/relay.sock")),
                    "{args:?}"
                );
            }
            assert!(with(&["--dev"]).is_ok(), "{args:?}");
            assert!(with(&["--profile=-acme"]).is_ok(), "{args:?}");
            assert!(
                with(&["--socket", "/s/relay.sock", "--dev"]).is_err(),
                "{args:?}"
            );
            assert!(
                with(&["--socket", "/s/relay.sock", "--profile=acme"]).is_err(),
                "{args:?}"
            );
            assert!(with(&["--dev", "--profile=acme"]).is_err(), "{args:?}");
        }
    }

    #[test]
    fn a_named_build_resolves_through_its_own_pointer_only() {
        let target = super::SessionSocket {
            socket: Some("/s/relay.sock".into()),
            ..Default::default()
        };
        assert_eq!(
            target.resolve().unwrap(),
            std::path::Path::new("/s/relay.sock")
        );
        let refused = super::SessionSocket {
            profile: Some("Not An Id".into()),
            ..Default::default()
        };
        assert_eq!(
            refused.resolve().unwrap_err().to_string(),
            "--profile takes a profile build's id, the part of its bundle id after com.agentrelay.desktop."
        );
    }

    #[test]
    fn a_topic_starting_with_a_hyphen_is_a_value_not_a_flag() {
        let cli = Cli::try_parse_from([
            "relay",
            "subscribe-channel",
            "planning",
            "--create",
            "--topic",
            "- weekly goals",
            "--socket",
            "/tmp/session.sock",
        ])
        .expect("a topic may start with a hyphen");
        match cli.command {
            RelayCommands::SubscribeChannel { topic, create, .. } => {
                assert!(create);
                assert_eq!(topic.as_deref(), Some("- weekly goals"));
            }
            _ => panic!("subscribe-channel"),
        }
    }

    #[test]
    fn antigravity_profile_commands_accept_leading_hyphens_and_refuse_dev() {
        for command in ["antigravity-hook", "antigravity-sidecar"] {
            let args = if command == "antigravity-hook" {
                vec![command, "--event", "stop", "--profile=-acme"]
            } else {
                vec![command, "--profile=-acme"]
            };
            assert!(parse(&args).is_ok());
            let mut conflicting = args;
            conflicting.push("--dev");
            assert!(parse(&conflicting).is_err());
        }
    }

    #[test]
    fn an_antigravity_ticket_is_presented_with_its_build() {
        let ticket = "--ticket=0123456789abcdef0123456789abcdef";
        assert!(parse(&["antigravity-call", ticket]).is_ok());
        assert!(parse(&["antigravity-call", ticket, "--profile=-acme"]).is_ok());
        assert!(parse(&["antigravity-call", ticket, "--dev", "--profile=a"]).is_err());
        assert!(parse(&["antigravity-call"]).is_err());
    }

    /// cs#30: a Codex hook command with an invalid build says that the
    /// hook's command is at fault, never the value it names.
    #[test]
    fn an_invalid_codex_hook_build_names_the_hook_command() {
        let text = |result: anyhow::Result<crate::relay::outbound::Build>| {
            result
                .unwrap_err()
                .downcast::<crate::relay::daemon::SafeError>()
                .unwrap()
                .0
        };
        let both = text(super::codex_hook_build(true, Some("acme".into())));
        assert_eq!(
            both,
            "Agent Relay's Codex hook could not start: its command names no valid build. \
             Pass --dev or --profile, not both."
        );
        let bad = text(super::codex_hook_build(false, Some("not a/profile".into())));
        assert!(bad.starts_with(
            "Agent Relay's Codex hook could not start: its command names no valid build. --profile"
        ));
        assert!(!bad.contains("not a/profile"));
        assert!(super::codex_hook_build(false, None).is_ok());
    }
}
