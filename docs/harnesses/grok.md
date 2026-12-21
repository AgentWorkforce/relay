# Grok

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
(`grok-open`). The caller is identified by `GROK_SESSION_ID` under a verified
Grok leader. When escalation is on and the question is sent, the hook answers
`hookSpecificOutput.permissionDecision: "deny"` with the reason. Grok shows
`ask_user_question blocked by …: <reason>`, gives the model the reason as the
tool result, and the turn continues. The inbox's answer is typed into the
session as one line, as for Claude Code.

Grok 1.0.116 (captured live, `fixtures/questions/grok-1.0.116-pre-tool-use-ask-user-question.json`):

- `toolInput.questions[]` holds `question` and `options: [{label, description}]`.
  Multi-select is spelt `multi_select`. No `header` arrived, though the model
  was asked for one.
- `toolInputTruncated` is always present. When Grok cut the input
  (`true`), the route asks nothing and Grok shows the question.
- A matcher of `ask_user_question` in `.grok/hooks/*.json` did not fire in
  the same run.

Every failure fails open. A session that is not on the relay, a cut input, an
unknown shape or a send that does not finish within 20 s means Grok shows its
own question as usual.

Coverage (`question/coverage.rs`) reads `partial`. The hook firing, Grok
honouring the refusal and the turn going on are proven live with Grok 1.0.116,
both in its terminal and over ACP (`grok agent stdio`, as Agent Relay runs
it). Over ACP, the client sees `ask_user_question`'s `tool_call_update` as
`failed` with the reason as its text, and the hook process carries
`GROK_SESSION_ID`. Taking over a relay session's question and typing the
answer back are tested against the captured payload, not yet in a live
session.
