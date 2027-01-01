# Codex questions

Agent Relay's Codex hook (`codex_stop_hook`) runs at `PreToolUse` for
`request_user_input`, which Codex 0.135 or later offers in Plan mode. With
question escalation on, it sends the question to the inbox and answers:

```json
{
  "hookSpecificOutput": {
    "hookEventName": "PreToolUse",
    "permissionDecision": "deny",
    "permissionDecisionReason": "<reason>"
  }
}
```

Codex then shows `Tool call blocked by PreToolUse hook: <reason>`, and the turn
carries on. A spawned Codex's `item/tool/requestUserInput` that the hook could
not send is not tried again, and is forwarded as usual.

The hook's stdin was captured live from Codex 0.170.0 and 0.179.0 on Linux in a
trusted `CODEX_HOME`. Both have the same shape as 0.154 (`session_id`,
`turn_id`, `transcript_path`, `cwd`, `hook_event_name`, `model`,
`permission_mode`, `tool_name`, `tool_input.questions[{id, header, question,
options[{label, description}]}]`, `tool_use_id`). See
`crates/relay-node/src/relay/fixtures/questions/codex-0.1{54,70,79}-*.json`.
`permission_mode` is `default` even in Plan mode.

Codex 0.180 offers `request_user_input_async` in place of `request_user_input`,
in a thread Agent Relay starts over `codex app-server` too. Left to run, it posts
the question as an `agentMessage` item (`delivery: "async"`,
`questions[{title, options}]`), returns `{"accepted":true}` to the model at
once and raises no `item/tool/requestUserInput`, so nothing but the hook can
take the question; the answer is meant to arrive as the person's next message.
The hook's matcher is `^(request_user_input(_async)?|mcp__agent[-_]relay__join_relay)$`.
Its stdin (`tool_input.questions[{title, options[label]}]`) and Codex's honouring
of the deny were captured live from an app-server thread; see
`codex-0.180-pre-tool-use-request-user-input-async.json`. An install with the
older matcher is rewritten on the next refresh and trusted again, since the
change gives the group a new hash.

The Codex desktop app runs on macOS and Windows only, so it has not been
verified yet.
