# Grok

## Connect an existing terminal session

Grok's unified installer uses one executable for `grok`, `agent`, and
`cursor-agent`. Relay lists an open Grok Build conversation using Grok's live
session registry. The Cursor CLI integration still needs its own open
conversation store. If the unified installer replaced your Cursor CLI
aliases, rerun Cursor's installer to restore those commands.

For Grok 2.0.25 (unified), start the terminal with `grok --leader` or turn on
**Grok sessions** in Relay Desktop and restart the terminal. Relay writes
`[features] shared_daemon = true` for the unified build. A terminal that
falls back to its own daemon cannot receive messages through the shared
leader. Older Grok builds use `[cli] use_leader = true`.

## Questions

Grok runs Claude Code hooks from `~/.claude/settings.json` (and a trusted
project's `.claude/settings.json`). A `PreToolUse` matcher of
`AskUserQuestion` fires for Grok's own `ask_user_question` tool, so Agent
Relay's Claude Code question hook (`claude-question-hook`, installed with
`claude_session_hook`) also takes over Grok's questions. Grok needs no hook of
its own.

The hook hands Grok's payload to `POST /claude/question`. Grok sends
camelCase keys with Claude's snake_case aliases (`session_id`, `tool_name`,
`tool_input`), and `tool_name` is `ask_user_question`. The route accepts that
tool name only from a Grok session, managed (`grok`) or already open
(`grok-open`). The caller is identified by `GROK_SESSION_ID`, proven against
the Grok Agent Relay started or the verified leader of an open session
(`local/grok_caller.rs`). When escalation is on and the question is sent, the hook answers
`hookSpecificOutput.permissionDecision: "deny"` with the reason. Grok shows
`ask_user_question blocked by …: <reason>`, gives the model the reason as the
tool result, and the turn continues. The inbox's answer goes back as one line
through Agent Relay's usual message delivery to Grok, an ACP `session/prompt`,
so it arrives as a new user turn.

Grok 1.0.116, captured live in its terminal
(`fixtures/questions/grok-1.0.116-pre-tool-use-ask-user-question.json`) and over
ACP (`fixtures/questions/grok-1.0.116-acp-pre-tool-use-ask-user-question.json`):

- `toolInput.questions[]` holds `question` and `options: [{label, description}]`.
  Multi-select is spelt `multi_select`. No `header` arrived, though the model
  was asked for one.
- `toolInputTruncated` was present, as Grok's hooks guide says it always is.
  When Grok cut the input (`true`), the route asks nothing and Grok shows the
  question.
- A matcher of `ask_user_question` in `.grok/hooks/*.json` did not fire in
  the same run.

Every failure fails open. A session that is not on the relay, a cut input, an
unknown shape or a send that does not finish within 20 s means Grok shows its
own question as usual.

Coverage (`question/coverage.rs`) reads `partial`. The hook firing, Grok
honouring the refusal and the turn going on are proven live with Grok 1.0.116,
both in its terminal and over ACP (`grok agent stdio`, as Agent Relay runs
it). The ACP fixture is a transcript of that run, and a test reads it:

- The hook process carries `GROK_SESSION_ID`.
- Its deny is exactly what Agent Relay's question hook prints.
- Grok's own `hook_execution` notification shows the deny blocking the call.
  It also shows `global/settings:pre_tool_use[1]` running for the same call.
  The fixture carries that settings file's `PreToolUse` list as it stood, so
  the test can check that entry is Agent Relay's installed
  `claude-question-hook`.
- The client sees `ask_user_question`'s `tool_call_update` as `failed`, with
  the reason as its text.
- The turn ends with `stopReason: end_turn` after the model reads the reason.

`POST /claude/question` is tested with both captured payloads, from a managed
and an already-open Grok session. The answer's way back is not yet proven for
an answer in a live session.
