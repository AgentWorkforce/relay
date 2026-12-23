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
`~/.aside`. Columns it does not find make the state unknown: the list keeps its
last rows, a delivery waits, and no answer is sent.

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
answer cannot be told apart.
