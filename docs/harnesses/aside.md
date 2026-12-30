# Aside chats

Aside is a browser with agent chats of its own. Agent Relay puts one of a
person's Aside chats on the relay as an agent with a name, like a running Codex
or Claude Code session: direct messages, mentions and thread replies become
turns in that chat, and its answer goes back. The code is
`crates/relay-node/src/relay/aside.rs`.

## Platforms

|                                 | macOS | Windows                      | Linux                          |
| ------------------------------- | ----- | ---------------------------- | ------------------------------ |
| List chats                      | Yes   | Yes, not tried on a real one | No: Aside has no Linux browser |
| Deliver a message (wake a chat) | Yes   | Yes, not tried on a real one | Refused with that reason       |
| Send the chat's answer back     | Yes   | Yes, not tried on a real one | No chats to answer             |
| Live work status                | Yes   | Yes, not tried on a real one | No chats to read               |
| Send from a chat (the bridge)   | Yes   | Yes, not tried on a real one | Refused, `aside_not_supported` |

**Linux.** Aside is a macOS and Windows browser. What it ships for Linux is only
its CLI, which drives a browser on another computer, so there is no local chat to
list or wake.

**Windows.** Nothing here has run against a real Aside for Windows. CI runs a
delivery there through a fake `aside.exe`, with a fake process table and
database. What it rests on:

| Fact                                                                                                  | Source                                                                |
| ----------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------- |
| Data in `%USERPROFILE%\.aside`, or `ASIDE_HOME`                                                       | Aside's help pages and its daemon's code                              |
| CLI at `%ASIDE_CLI_INSTALL_DIR%\current\aside.exe`, else `%LOCALAPPDATA%\Aside\CLI\current\aside.exe` | Aside's daemon's code and its published `install.ps1`                 |
| The daemon answers on `127.0.0.1:21420`                                                               | Aside's CLI and daemon; seen on macOS                                 |
| The CLI is signed by the organization `AT YOUR SIDE INC`                                              | Aside's CLI and `install.ps1`                                         |
| The daemon keeps the same database layout                                                             | Inferred: one code base                                               |
| The daemon is signed by that same organization                                                        | Inferred. If not, Aside reads as closed and nothing is listed or sent |
| The daemon starts an MCP server as its direct child                                                   | Inferred from macOS. If not, the bridge is refused                    |

The daemon's program name and folder on Windows could not be established, so
neither is relied on.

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

Aside's daemon keeps each account's chats in `u/<n>/state.db` under its data
folder, `~/.aside`, or an absolute `ASIDE_HOME` in the core's environment. (The
desktop app starts the core without the person's shell environment, so an
`ASIDE_HOME` set only in a shell profile is not seen.) The core
reads `sessions` and `session_turns` there read-only and never writes there. While that state cannot be read, or lacks a column the core needs,
it is unknown, not empty: no chat is offered to add, a chat already on the relay
stays on it, a delivery waits, and no answer is sent.

Chats are live while this user's Aside daemon runs. The daemon is never
recognised by its process title, but by its owner and:

- on macOS, the kernel's executable path (under
  `~/Library/Application Support/Aside/AsideDaemon`) and the code signature of
  its file and live process;
- on Windows, being the process that listens on `127.0.0.1:21420`, with a
  running image Authenticode-signed by `AT YOUR SIDE INC`. As for the other
  tools checked this way, the signature is the file's: it does not defend
  against code already running as this person.

Listing and polling run nothing of Aside's.

## Work status

While the daemon runs, a chat on the relay reports whether a turn is open in
it: `in_progress` when its newest turn has neither finished nor been stopped
and the chat is running, otherwise `idle`. A closed Aside gives no status, since
what it left behind may be from a turn that ended badly. The core cannot see a
chat waiting for the person's permission, so that reads as `in_progress`. It is
a catalog in `relay/local/adapters.rs`, like the other harnesses
([runtime adapters](../../crates/relay-node/docs/harness-adapters.md)).

## Opening Aside for a message

Aside's CLI opens the browser when Aside is closed. By default a message never
does that: the CLI runs only after the core has seen the daemon answering, and a
message for a closed Aside waits until the person opens it. Should Aside close
in the instant between the check and the command, the CLI may open it again.

The setting `aside_open_to_deliver` changes that, on this computer only. It is
off until the person turns it on (an agent may only turn it off), and is kept in
the core's store on that computer, not synced. With it on:

- A chat on the relay stays present there while Aside is closed, so its messages
  are read rather than left on the relay.
- A message waiting for that chat opens Aside. The core runs
  `aside account list`, which opens the browser and waits for it, and changes no
  chat. The message is handed over afterwards in the ordinary way, so a start
  that fails leaves it waiting, never in doubt, and writes no receipt.
- A message Aside already queued, and had not started when it was closed, opens
  Aside in the same way. It is not sent again: Aside still has it, and whether it
  then starts it by itself has not been tried.
- One start serves every waiting message. If Aside does not come up (signed out,
  an update prompt, a locked desktop), the next start is made 15 minutes later
  at the earliest, then after 1 hour, then every 4 hours. After Aside has run
  and been closed again, 15 minutes must have passed since the last start.
  Opening Aside by hand ends the wait at once. The pauses are kept in memory, so
  a core that restarts may try once more.
- Nothing opens Aside for a chat that is not on the relay, that is gone,
  archived, incognito or temporary, or for one of Agent Relay's automated
  notices.

## Delivery

`aside session queue --host local --account u<n>:<the chat's own profile>
--json -- <id> <text>`, with the usual attribution lines. On macOS `aside` is
looked for in `~/.local/bin`, `~/.aside/bin`, `/opt/homebrew/bin`,
`/usr/local/bin`, then `PATH`; on Windows in the folders above, then
`~/.local/bin`, `~/.aside/bin` and `PATH`. The command has 90 seconds (the CLI
itself waits up to 60 for a daemon that is starting), in a process group of its
own.

The command takes the text only as an argument, so other programs of the same
user can see it while the command runs. Messages over 120,000 bytes are refused,
on Windows those over about 30,000 characters, the limit of a command line
there. Channel posts read together are split into as many prompts as that takes.

There is no idempotency key, so the core writes a receipt
(`<app data>/existing-aside-sessions/journal`, no message text) before it runs
the command:

| What happened                                                      | Outcome                                                    |
| ------------------------------------------------------------------ | ---------------------------------------------------------- |
| Aside is closed, its CLI is missing, its state is unreadable       | Waits; nothing was handed over                             |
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
below, in reply to that message, replaces the automatic one.

A post from a channel gets no automatic answer, as for most sessions. Its text
names the bridge's `post_relay_channel` with the channel and thread, for a chat
that has that tool, and says that without it the post cannot be answered. It
names no way to leave the channel, which the bridge does not offer, and no
socket command, which the chat's sandbox would stop.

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
  Aside daemon, recognised as [above](#discovery);
- the kernel names no other session for it;
- the claimed chat is one the person started, and Aside's own record says it is
  `running` with an unfinished latest turn;
- the process and the daemon are still the same ones after those reads;
- the chat is registered with this core.

Two more limits hold for what a claimed chat sends:

- **It joins no channel.** A post to a channel the chat is not in is refused, not
  joined and sent as for other sessions, since later posts there would keep
  reaching the chat after the turn that made the claim. A chat renamed after it
  joined a channel counts as not in it under its new name.
- **It answers only what the chat has been shown.** `reply_to` and `thread_id`
  are refused while the message they name still waits in Aside's queue, until a
  turn carries it.

| Status and code                  | Meaning                                                                                                |
| -------------------------------- | ------------------------------------------------------------------------------------------------------ |
| 403 `aside_not_supported`        | Aside has no browser on this platform (Linux); the message says so                                     |
| 403 `aside_session_not_verified` | The claim could not be verified. It never falls back to another identity                               |
| 403 `not_a_relay_session`        | The claim is verified, but the person has not put this chat on the relay; or the request had no header |
| 403 `aside_route_not_allowed`    | Any other route, `POST /register` included: a chat cannot put itself on the relay                      |
| 403 `aside_channel_not_joined`   | The chat is not in that channel; nothing was sent and nothing joined                                   |
| 403 `reply_target_not_started`   | The message being answered still waits in Aside's queue                                                |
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
then send as that chat and read the agent list, and nothing more. On Windows a
program can choose the parent of a process it starts, so there this is any
program running as this person, not only one the daemon starts.
