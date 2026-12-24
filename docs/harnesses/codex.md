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

The Codex desktop app runs on macOS and Windows only, so it has not been
verified yet.
