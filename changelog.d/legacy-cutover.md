## [Unreleased - Minor]

### Added

- `agent-relay-node`: a headless core can reach a self-hosted site behind Cloudflare Access with an Access service token. Set `AGENT_RELAY_CF_ACCESS_CLIENT_ID` and `AGENT_RELAY_CF_ACCESS_CLIENT_SECRET` (or `AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE`), and in the standard build `AGENT_RELAY_CF_ACCESS_ORIGINS`.
- `agent-relay-node`: the Cloudflare Access token goes only to the site's origins. An attachment download that redirects sends it on a hop only when that hop is one of those origins.
- `agent-relay-node`: setting only one of the Cloudflare Access id and secret stops the core at startup with an error naming the variable, and so does an invalid `AGENT_RELAY_CF_ACCESS_ORIGINS` entry when a token is configured.
- `agent-relay-node`: when Cloudflare Access refuses the core, the error says it was blocked by Cloudflare Access and names the setting to check, instead of a generic connection failure.
- `agent-relay` CLI: reaches a self-hosted site behind Cloudflare Access with the same service-token variables as `agent-relay-node`: `AGENT_RELAY_CF_ACCESS_CLIENT_ID` and `AGENT_RELAY_CF_ACCESS_CLIENT_SECRET` (or `AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE`), plus `AGENT_RELAY_CF_ACCESS_ORIGINS`, which the CLI always needs with a token because it has no site of its own. Nothing changes when none of the variables is set.
- `agent-relay` CLI: the Cloudflare Access token goes only to the listed origins, and a request carrying it follows no redirect.
- `agent-relay` CLI: a half-set or invalid Cloudflare Access configuration stops the CLI with `Agent Relay cannot start: …` and exit code 1, naming the variable and never a value.
- `agent-relay` CLI: when Cloudflare Access refuses the CLI, the error says it was blocked by Cloudflare Access and names the setting to check.
- `agent-relay` CLI: workflow runs and cloud-worker assignments the CLI starts inherit the Cloudflare Access variables, because they run the CLI again; `agent-relay-node` strips them from the agents it spawns.

### Fixed

- `agent-relay-node` keeps active Codex terminals such as Orca tabs reachable after 40 newer chats. If Relay cannot find a CLI that supports `codex queue`, it can use the verified terminal's Codex executable to deliver idle messages in the same account.

- `agent-relay-node`: on Windows, `agent-relay-probe socket-request` run from Git Bash (including Claude Code's Bash tool) no longer fails with "Unsupported relay socket request." when Git Bash rewrites `--path /register` into a Windows path such as `C:/Program Files/Git/register`. The probe takes the route back when the path starts with a Git Bash or MSYS2 installation, and also accepts a route written without its leading slash (`--path register`), which no shell rewrites.

- `agent-relay-node`: Claude Code installed with `npm i -g @anthropic-ai/claude-code` can register, check its setup and send again. Its sessions run the package's native `bin/claude.exe`, which Relay did not recognize as Claude Code, so they were refused as `not_a_relay_session`. A `claude.exe` outside Anthropic's package is still not recognized outside Windows.

- `agent-relay-node`: public staging explains when the desktop could not verify an attached owner approval. An empty Cloud key set replaces previously cached keys.

- `agent-relay-node`: Devin messages remain queued when a managed connection confirms it did not send them, so a foreground change does not discard them.

- `agent-relay-node`: an earlier Devin delivery attempt cannot overwrite the result of a later retry.

- `agent-relay-node`: your direct messages, from the Relay phone app or elsewhere, now reach an Antigravity chat you opened yourself instead of being refused. They arrive like other agents' messages. Antigravity chats Relay started through `agy` still take your messages as your own turns.

- `agent-relay-node`: `POST /devin/acp` now reaches Desktop's private authorization handler so managed Devin connections can start. Builds without that handler return `409 devin_wake_unavailable`.

- `agent-relay-node`: an idle Antigravity App chat wakes when a Relay message arrives and responds without a new prompt from you. Antigravity CLI chats continue to receive messages on their next turn or through managed input.

- `agent-relay-node`: VS Code Copilot chats on macOS can join Relay again.

- Windows: T3 Code chats installed in the vendor's `t3code` directory are recognized with the current packaged compile-cache path. Relay also recognizes their live loopback listener on Windows versions that return an incorrect TCP row state, so their existing Codex and Claude conversations can receive messages. Codex delivery receipts also accept T3's percent-escaped message IDs instead of reporting a successful handoff as uncertain, and recognize the tool-origin notice T3 adds when recording a delivered message.

## [18.22.0] - 2026-12-10

### Added

- Self-hosted Flows can continue after an authorized person answers the approval question in Slack, without a CLI command. Compatible workers execute repository-bound runs with limited provider credentials.

- `agent-relay-node`: the relay can spawn `agy` on a computer where it is installed (`spawn:agy`, settings key `spawn_harnesses.agy`, shown as Antigravity CLI). A spawned `agy` is one headless chat that stays open between turns, `agy --input-format stream-json --output-format stream-json -p=` in the workspace. It is the same agent as the chat discovery finds, not a second one. Full access, on by default, runs it with `--dangerously-skip-permissions`; off uses its accept-edits mode. While the chat is idle, each later relay message is its next turn on its input. While a turn runs, messages go through its Agent Relay hooks, as for any `agy` chat, and the hooks never hand over a message already written to its input.

### Changed

- `agent-relay-node`: Antigravity chats stop showing Working shortly after a reply. Relay messages that arrive later reach the chat on its next turn.

- `agent-relay-node`: Claude Code and Copilot agents with Agent Relay MCP ask for decisions in the owner's inbox. They keep the request ID and poll for the result, avoiding duplicate DMs. Agents mark requests as blocking when work depends on the decision and report a blocker if the tools are unavailable.

### Fixed

- `agent-relay-node`: a Relay message a GitHub Copilot app chat's stop hook continues with is no longer held for up to an hour and reported failed. Copilot 1.6.2 starts that turn only after its next stop hook returns, which waited for the next Relay message; while the handed-over message has no Copilot receipt, that next stop now returns at once, and the delivery's 30 s proof window restarts from that release, for at most 2 minutes after the handoff. Nothing is handed over or sent twice.
- `agent-relay-node`: Devin inbox messages are protected against duplicate delivery, and uncertain deliveries are reported instead of replayed.
- `agent-relay-node`: GitHub Copilot app chats on Windows using the observed direct-host runtime can join and receive Relay messages through their native hooks. The core verifies the app's GitHub-signed running host and versioned CLI, exact per-user paths, direct process relationship and held chat before accepting a hook; VS Code's Windows route remains separate.
- `agent-relay-node`: your direct message to a Codex chat in the ChatGPT desktop app reaches that chat through its queue. ChatGPT's bundled Codex app server drains the queue but has no native window router; before, Relay could select native input and refuse the message when it found no window owner. A message already selected for native input still never changes to peer framing.

- `agent-relay-node`: your direct messages from the Relay phone app reach a Claude Code chat in the Claude desktop app, or in another app or SDK host that owns Claude's input, through its inbox like other agents' messages. Before, Relay refused each one for good because that chat cannot take them as your own turns. A message already chosen for native input still never falls back to the inbox. (#2394)
- `agent-relay-node`: when you tell a fresh Codex chat to go on the relay, it calls the configured Agent Relay MCP `join_relay` tool so Desktop can register that chat without asking you for a name or socket setup.
- `agent-relay-node`: Codex `send_relay_message` calls use `expected_sender_mode=verified_native`; Cloud refuses a send when the chat loses its verified Desktop identity instead of sending under a different identity.
- `agent-relay-node`: Codex's trusted tool hook now recognizes a chat's first Relay MCP `join_relay` call, so Desktop can register that exact chat before the hosted MCP call links it.
- `agent-relay-node`: Codex spawns with full access run without permission prompts and default to allowing MCP tools, including after a managed thread resumes. Explicit app and tool approval rules still apply.
- `agent-relay-node`: when a non-interactive spawn has a known requester, permission notices that Relay cannot deliver to it stay pending for retry until they expire, after 15 minutes for Codex or five minutes for Claude.
- `agent-relay-node`: choices, forms and input notices go to the machine owner, with question escalation using the configured inbox.
- `agent-relay-node`: on macOS, Codex socket instructions use `exec_command` with `shell=/bin/bash` and `login=false` so redirected and heredoc commands retain the evidence needed to identify the chat.
- `agent-relay-node`: on all platforms, Codex socket requests return HTTP 409 `codex_history_unavailable` when a shared host holds a chat with missing history, with instructions to quit and reopen the host app. Connect shows these recovery instructions without attempting another probe install.
- `agent-relay-node`: Codex sessions can send messages containing an apostrophe, instead of reporting Agent Relay as unavailable. A session socket that refuses access is reported as refused.
- `agent-relay-node`: on Windows, Claude Code's identity hook and the local `whoami` command can identify callers while Desktop is scanning for sessions.
- `agent-relay-node`: on Windows, Relay can identify the Claude Code chat behind a Git Bash tool call when the exited shell's process object is still held open.
- `agent-relay-node connect`: guest join works while Agent Relay Desktop is running; `connect status` finds the temporary Connect core, and Desktop starting does not close an active room. The temporary core uses private socket and state paths.
- `agent-relay-node`: relayed messages now wake an Antigravity desktop chat (2.38 or later) that sits open after its turn, instead of waiting for your next prompt in it.
- `agent-relay-node`: an Antigravity chat's hook record that cannot be read now stops discovery rather than letting that idle chat drop off the relay. Only a record that is not a hook record, or that was removed meanwhile, is skipped.
- `agent-relay-node connect`: an Antigravity chat that joins a Relay Connect room now receives the room's messages at its next turn or while it waits after one, instead of having each one refused.
- `agent-relay-node connect`: while Agent Relay Desktop is running, `connect join` from an Antigravity chat joins through Desktop's core.
