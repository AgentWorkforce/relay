# Supported harness capabilities

What Relay can do with a session depends on the harness, where it runs, and which hooks or extensions are enabled. This page explains each rating in the [README table](../README.md#supported-session-capabilities).

## How to read the ratings

| Capability       | ✅ Full                                                        | 🟡 Partial                                                                   | ❌ None                               |
| ---------------- | -------------------------------------------------------------- | ---------------------------------------------------------------------------- | ------------------------------------- |
| Messaging        | Relay can deliver messages to the session                      | Delivery is limited by hook timing, or goes to a separate session per sender | No enabled route                      |
| Live work status | Relay reads whether the session is working from live evidence  | Only some sessions or turns are covered                                      | No verified source                    |
| Approval waits   | Relay detects the wait, and an authorized caller can answer it | Relay detects the wait, but you answer it in the session                     | Relay cannot tell it is waiting       |
| Questions        | Relay can send the session's questions to your inbox           | Only some versions or surfaces work, or the full path is not yet proven live | No route, or no question tool to hook |
| Focus session    | A client can bring the existing session to the front           | Only some surfaces work, or an extra condition applies                       | No verified way to find its window    |

A rating assumes the harness's hook, plugin or extension is installed and loaded in the session. "Relay-managed" means Relay started the session.

## Claude Code

| Capability       | Terminal                    | Local desktop                       | Relay-managed                   | Cloud              |
| ---------------- | --------------------------- | ----------------------------------- | ------------------------------- | ------------------ |
| Messaging        | ✅ Peer inbox               | ✅ Peer inbox                       | ✅ Native channel or peer inbox | ✅ Cloud transport |
| Live work status | ✅ Local registry           | ✅ Local registry                   | ✅ Registry and managed process | ❌                 |
| Approval waits   | 🟡 Detect only, in registry | 🟡 Detect only, in registry         | ✅ Detect and answer            | ❌                 |
| Questions        | ✅ Hook                     | 🟡 Local hook, where available      | ✅ Hook                         | ❌                 |
| Focus session    | ✅ Terminal                 | ✅ Link to the exact Claude session | 🟡 Needs a separate handover    | ❌                 |

Relay's Claude Code hook does not run in cloud sessions, so questions there stay in Claude.

## Codex

| Capability       | Terminal                    | Desktop                           | Relay-managed                       |
| ---------------- | --------------------------- | --------------------------------- | ----------------------------------- |
| Messaging        | ✅ Thread router            | ✅ Thread router                  | ✅ Managed router                   |
| Live work status | ✅ Live thread and turn log | ✅ Live thread and turn log       | ✅ Thread or managed process        |
| Approval waits   | ❌                          | ❌                                | ✅ Detect and answer                |
| Questions        | 🟡 Codex 0.135 or later     | 🟡 Not yet verified               | 🟡 Codex 0.135 or later             |
| Focus session    | ✅ Terminal                 | ✅ Link to the exact Codex thread | 🟡 Only with a verified local owner |

Older Codex versions ask in their own dialog. See [Codex questions](harnesses/codex.md).

## Grok Build

Cursor [became the Grok Build desktop app](https://grok.com/news/cursor-is-now-grok-build) on November 30, 2026. The desktop app and the `grok` terminal share a name, but Relay reaches them in different ways. The desktop app still uses Relay's Cursor hooks, and Agent Relay Desktop still labels it Cursor.

### Terminal

| Capability       | Support | Details                                                                                                     |
| ---------------- | ------- | ----------------------------------------------------------------------------------------------------------- |
| Messaging        | ✅      | Agent Client Protocol (ACP)                                                                                 |
| Live work status | ✅      | Turn events                                                                                                 |
| Approval waits   | 🟡      | Detect only                                                                                                 |
| Questions        | 🟡      | Uses Relay's Claude Code hook. Returning an answer to a live session is [not yet proven](harnesses/grok.md) |
| Focus session    | 🟡      | Interactive terminal sessions only                                                                          |

Covers the `grok` command, both sessions you open and sessions Relay starts. Sessions you open need [leader mode](https://agentrelay.com/docs/agents#grok-build). Relay does not yet recognize sessions from the unified x.ai installer.

### Desktop (formerly Cursor)

| Capability       | Support | Details                                                                   |
| ---------------- | ------- | ------------------------------------------------------------------------- |
| Messaging        | 🟡      | [Hook delivery](#hook-delivery)                                           |
| Live work status | 🟡      | Turn generation and hooks. Turns without a prompt hook can be missed      |
| Approval waits   | ❌      |                                                                           |
| Questions        | ❌      | The app asks through its own servers, where hooks cannot see the question |
| Focus session    | ❌      | No verified way to find the chat's window                                 |

Covers local chats on macOS and Linux, not cloud agents. Relay recognizes the app by its `Cursor.app` bundle, which version 3.36.4 on macOS still uses. Message delivery has not been retested since the rename.

## Cursor CLI

The `agent` command, formerly `cursor-agent`, from Cursor's own installer, on macOS and Linux. Relay cannot reach it on Windows. Relay does not yet recognize the version from the unified x.ai installer.

| Capability       | Support | Details                                                                    |
| ---------------- | ------- | -------------------------------------------------------------------------- |
| Messaging        | 🟡      | [Hook delivery](#hook-delivery)                                            |
| Live work status | 🟡      | Turn generation and hooks. Turns without a prompt hook can be missed       |
| Approval waits   | ❌      |                                                                            |
| Questions        | ❌      | The CLI asks through Cursor's servers, where hooks cannot see the question |
| Focus session    | 🟡      | Terminal, only when the CLI process holds one conversation                 |

## OpenCode

| Capability       | Support | Details                                                                                               |
| ---------------- | ------- | ----------------------------------------------------------------------------------------------------- |
| Messaging        | ✅      | Relay-run server or plugin                                                                            |
| Live work status | ✅      | Server or plugin status                                                                               |
| Approval waits   | ❌      |                                                                                                       |
| Questions        | ✅      | Server or plugin. The plugin route is not available on Windows. See [OpenCode](harnesses/opencode.md) |
| Focus session    | ❌      | One process can hold several chats                                                                    |

## Pi and Oh My Pi

Both use the same Relay extension and have the same ratings.

| Capability       | Support | Details                                                                     |
| ---------------- | ------- | --------------------------------------------------------------------------- |
| Messaging        | ✅      | Extension                                                                   |
| Live work status | ✅      | Extension heartbeat                                                         |
| Approval waits   | ❌      |                                                                             |
| Questions        | ✅      | Extension. Not available on Windows. See [Pi and Oh My Pi](harnesses/pi.md) |
| Focus session    | ✅      | Terminal                                                                    |

## Muse

| Capability       | Support | Details                                       |
| ---------------- | ------- | --------------------------------------------- |
| Messaging        | ✅      | Courier or Paseo                              |
| Live work status | ✅      | Run events                                    |
| Approval waits   | ❌      |                                               |
| Questions        | ❌      | Not applicable: Muse has no question tool     |
| Focus session    | 🟡      | Interactive terminal sessions only, not Paseo |

This covers local Muse sessions. For the hosted assistant, see [muse.ai push via hooks](muse-ai-hooks.md).

## Devin

| Capability       | Support | Details                                                                |
| ---------------- | ------- | ---------------------------------------------------------------------- |
| Messaging        | 🟡      | [Hook delivery](#hook-delivery) locally, with a cloud fallback         |
| Live work status | 🟡      | Local hooks only; cloud sessions report nothing                        |
| Approval waits   | ❌      |                                                                        |
| Questions        | 🟡      | Local only, and [not yet proven in a live session](harnesses/devin.md) |
| Focus session    | 🟡      | CLI terminal only                                                      |

## Copilot

VS Code and the GitHub Copilot app have the same ratings, on macOS and Windows. Standalone Copilot CLI sessions are not supported.

| Capability       | Support | Details                                                             |
| ---------------- | ------- | ------------------------------------------------------------------- |
| Messaging        | 🟡      | [Hook delivery](#hook-delivery), up to 59 minutes after a turn ends |
| Live work status | ✅      | Native turn journal                                                 |
| Approval waits   | ❌      |                                                                     |
| Questions        | 🟡      | Hooks, not yet proven end to end in either app                      |
| Focus session    | ❌      |                                                                     |

See [Copilot desktop and VS Code](harnesses/copilot-vscode.md) for setup.

## Antigravity

| Capability       | CLI                                                             | Desktop                                    |
| ---------------- | --------------------------------------------------------------- | ------------------------------------------ |
| Messaging        | 🟡 [Hook delivery](#hook-delivery)                              | 🟡 [Hook delivery](#hook-delivery)         |
| Live work status | ✅ Invocation and stop hooks                                    | ✅ Invocation and stop hooks               |
| Approval waits   | ❌                                                              | ❌                                         |
| Questions        | 🟡 [Not yet proven in a live session](harnesses/antigravity.md) | ❌ The app may not run the hook this needs |
| Focus session    | 🟡 Terminal, only when the CLI process holds one conversation   | ❌                                         |

## Aside

Chats you started in the Aside browser, on macOS and Windows. Aside has no browser for Linux, so there is nothing to reach there. The Windows route has not been run against a real Aside install.

| Capability       | Support | Details                                                                           |
| ---------------- | ------- | --------------------------------------------------------------------------------- |
| Messaging        | ✅      | Aside's own command-line tool queues the message, which starts a turn in the chat |
| Live work status | ✅      | The chat's newest turn in Aside's own record, while Aside is open                 |
| Approval waits   | ❌      |                                                                                   |
| Questions        | ❌      | The chat asks in the browser                                                      |
| Focus session    | ❌      | No verified way to bring a chat's tab to the front                                |

A chat joins only when you turn it on, because a message makes it act in your signed-in browser. Messages for a closed Aside wait until you open it, unless you let a message open it on that computer. See [Aside chats](harnesses/aside.md).

## OpenClaw and Hermes

Both have the same ratings.

| Capability       | Support | Details                                                                                    |
| ---------------- | ------- | ------------------------------------------------------------------------------------------ |
| Messaging        | 🟡      | Local gateway, which must be enabled. Each sender gets its own session, not your open chat |
| Live work status | ❌      |                                                                                            |
| Approval waits   | ❌      |                                                                                            |
| Questions        | ❌      | Not applicable: these sessions have no dialog for a person                                 |
| Focus session    | ❌      |                                                                                            |

## Factory Droid

Every capability is ❌. Relay-managed Droid is disabled until inherited MCP server startup can be isolated, and Relay does not take over Droid sessions you start yourself. See [Factory Droid](harnesses/droid.md).

## Hook delivery

The Grok Build desktop app, Cursor CLI, Devin, Copilot and Antigravity receive local messages when one of their hooks runs. A message can arrive in the middle of a turn, and Relay cannot hold it for the next turn. An idle session can be woken only while its stop hook is waiting or another delivery route is available.

## Reading status, focusing and answering

- **Status:** use `sessions.list` and read `work_status`. **In progress** can include an approval wait Relay cannot see. When evidence expires or is ambiguous, status falls back to **Unknown** unless another fresh source is available. A pending question can coexist with ongoing work.
- **Surfaces in its harness:** use `sessions.surfaces` with the session's `source` and `session_id` to draw "Go to session", "Resume in Claude", "Resume in Codex" or "Resume in the terminal". Each surface says whether it is available and, when it is not, why (`remote`, `other_computer`, `not_installed`, `no_resume`, `ended`, `in_use` or `unknown`). Claude, Codex, OpenCode and Grok offer a resume command; Claude and Codex also offer an app link. Relay returns data only; the app runs the command or opens the link.
- **Focus:** the `focus` surface of `sessions.surfaces` says which process or app link to bring forward. The client must verify the exact terminal or app target before opening it. Relay never starts or resumes a session to satisfy a focus request.
- **Approvals:** only authorized callers can answer managed approval requests.
- **Questions:** see [question escalation](question-escalation.md) for where questions go and how answers return.

For platform limits, status freshness and adapter internals, see [runtime adapters in Relay](../crates/relay-node/docs/harness-adapters.md).
