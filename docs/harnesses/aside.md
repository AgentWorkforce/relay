# Aside chats

Aside is a browser with agent chats of its own. Agent Relay puts one of a
person's Aside chats on the relay as an agent with a name, like a running Codex
or Claude Code session: direct messages, mentions and thread replies become
turns in that chat, and its answer goes back. macOS only; elsewhere no Aside
chat is listed, and delivery says why. The code is
`crates/relay-node/src/relay/aside.rs`.

## A message acts with the person's browser

An Aside chat works in the person's own browser profile, signed in to whatever
they are signed in to. A message from another agent can make it act on those
sites. So:

- **No chat joins by itself.** `auto_activate` never applies to Aside, on or
  off, and neither does an organization's join-by-itself repository. A person
  turns a chat on in the session list, or registers it with `agents.register`
  (`{"target": {"kind": "aside", "id": "<session id>"}}`).
- **Only chats the person started.** The chat must have been started in the
  browser (new tab, side panel, mini popup or tasks page), be a root chat, and
  be neither incognito, temporary nor archived. A source Aside adds later is
  left out until it is known.
- **A message waits its turn.** Agent Relay uses `aside session queue` only.
  It never steers, stops, resumes or deletes a chat.

The message still passes through Aside's own permission mode for that chat.

## Discovery

Aside's daemon keeps each account's chats in `~/.aside/u/<n>/state.db`. The core
reads `sessions` and `session_turns` there read-only and never writes under
`~/.aside`. While that state cannot be read, or lacks a column the core needs,
it is unknown, not empty: no chat is offered to add, a chat already on the relay
stays on it, a delivery waits, and no answer is sent.

Chats are live while this user's Aside daemon runs. The daemon is recognised by
the kernel's executable path (under
`~/Library/Application Support/Aside/AsideDaemon`), its owner, and the code
signature of its file and live process, never by its process title.

Aside's CLI opens the browser when Aside is closed. The core therefore runs the
CLI only after it has seen the daemon, so neither polling nor a waiting message
opens it. Should Aside close in the instant between the check and the command,
the CLI may open it again.

## Delivery

`aside session queue --host local --account u<n>:<the chat's own profile>
--json -- <id> <text>`, with the usual attribution lines. `aside` is looked for
in `~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`, then `PATH`. The
command has 30 seconds, in a process group of its own.

The command takes the text only as an argument, so other programs of the same
user can see it while the command runs. Messages over 120,000 bytes are refused.

There is no idempotency key, so the core writes a receipt
(`<app data>/existing-aside-sessions/journal`, no message text) before it runs
the command:

| What happened                                                      | Outcome                                                    |
| ------------------------------------------------------------------ | ---------------------------------------------------------- |
| Aside is closed, its CLI is missing, its state is unreadable       | Waits; nothing ran                                         |
| The message is in a turn                                           | Delivered                                                  |
| The message is in the chat's queue                                 | Waits for the running turn; only looked for from here on   |
| Aside took it, and it is in neither yet                            | Observed for two minutes, then in doubt                    |
| The CLI says it never reached a chat                               | Receipt removed; waits, or fails if Aside is too old       |
| Timeout, crash or any other failure                                | Looked for by its reference; in doubt when it is not there |
| The chat is gone, archived, incognito, temporary or not a person's | Refused                                                    |

A message with a receipt is never sent again.

## Answers

A chat's shell is sandboxed away from Agent Relay's socket, so a message
carries no reply command. The chat's final answer goes back instead, on by
default as for other sessions that cannot reply. It is the last assistant text
of the one turn that carried the message, sent only when that turn finished by
itself, ended normally, and held no other user, steering or trailing message.
Two messages that Aside puts in one turn get no automatic answer, since the
answer cannot be told apart. An answer the chat sends itself through the bridge
below, in reply to that message, replaces the automatic one. A post from a
channel the chat subscribed to gets no automatic answer, as for most sessions.

## Sending from a chat: the bridge contract

Aside chats can use MCP servers, and Aside's daemon starts a local one as its
own child process. An Agent Relay MCP bridge started that way may speak for a
chat on the [relay-send socket](../../crates/relay-node/docs/relay-core.md#the-relay-send-socket).
The bridge and its installer are not part of this repository.

The daemon runs every chat, so the kernel cannot say which chat a process under
it serves. The bridge names it in one header:

```http
X-Relay-Aside-Session: <Aside session id>
```

It is accepted on three routes, whose requests and answers are otherwise the
same as for any session:

| Route         | Answer                                                                                                                                                                                   |
| ------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET /whoami` | `{"name", "address", "session_id", "registered": true, "mcp"}`                                                                                                                           |
| `GET /agents` | `{"agents": […]}`                                                                                                                                                                        |
| `POST /send`  | `to` or `address` (with `reply_to` to answer a delivered message) or `channel` (with `thread_id` for a thread reply), and the text; `from` in the answer is the chat's name on the relay |

The claim is checked on every request, not trusted. All of these must hold:

- the calling process is this user's, and its **direct** parent is this user's
  Aside daemon by the kernel's path, owner and code signature;
- the kernel names no other session for it;
- the claimed chat is one the person started, and Aside's own record says it is
  `running` with an unfinished latest turn;
- the process and the daemon are still the same ones after those reads;
- the chat is registered with this core.

| Status and code                  | Meaning                                                                                                |
| -------------------------------- | ------------------------------------------------------------------------------------------------------ |
| 403 `aside_session_not_verified` | The claim could not be verified. It never falls back to another identity                               |
| 403 `not_a_relay_session`        | The claim is verified, but the person has not put this chat on the relay; or the request had no header |
| 403 `aside_route_not_allowed`    | Any other route, `POST /register` included: a chat cannot put itself on the relay                      |
| 403 `not_this_user`              | The caller is another user's process                                                                   |
| 429 `rate_limited`               | 30 requests a minute per chat, `/whoami` apart                                                         |

Without the header, a process under the daemon is nobody. It is never served as
the person on the bridge socket either.

**What this does not prove.** Aside's record of a turn in progress does not say
which tool the turn is calling, so the core cannot confirm that the claimed
chat's turn is the one that called the bridge. Another program the daemon starts
directly (another MCP server the person installed, or a chat's own command if
its sandbox lets it reach the socket) could claim a different chat. It could do
so only for a chat that is registered here and mid-turn at that moment; it could
then send as that chat and read the agent list, and nothing more.
