# Antigravity questions

With `antigravity_direct_delivery` on, Agent Relay's managed `"agent-relay"`
entry in `~/.gemini/config/hooks.json` holds, beside its lifecycle hooks, one
`PreToolUse` group for Antigravity's ask-the-user tool:

```json
"PreToolUse": [{"matcher": "^ask_question$",
  "hooks": [{"type": "command", "command": "exec <helper> antigravity-hook --event question", "timeout": 30}]}]
```

The hook is proven the same way as the lifecycle hooks: the managed helper,
started by the `language_server` (or `agy`) that holds the conversation, with
exactly this event's command line. It forwards `toolCall` (`{id, name,
args}`) to the core, which takes the question over when question escalation is
on and the conversation is on the relay. The hook then answers
`{"decision": "deny", "reason": "<reason>"}` and exits 0, so the conversation
keeps working, and the answer arrives as a message. Anything else answers
`{}`, which agy reads as allow, and Antigravity shows its own dialog. The hook
client sends the moment it stops waiting (28 s, inside Antigravity's 30 s hook
timeout). The core sends the question within whatever is left of that, after
the proof, at most 20 s and keeping 2 s to answer. With under 5 s left it does
not send it, and the question is asked as usual, never in both places.

`ask_question`'s arguments are `{questions: [{question, options: [string],
is_multi_select?}]}`. Antigravity adds a write-in choice itself, so every
question also takes free text.

## Evidence and limits

The contract (event names, the grouped `PreToolUse` shape, the stdin fields,
`{"decision": "deny"}` and the tool's schema) is read from the hooks reference
and tool definitions embedded in agy 1.6.1 and from
<https://antigravity.google/docs/hooks>. The fixture
`crates/relay-node/src/relay/fixtures/questions/agy-1.6.1-pre-tool-use-ask-question.json`
is assembled from them. It has not run in a live, signed-in agy session yet,
so the coverage row stays partial. Since agy 1.6.0, subagents have no
`ask_question` tool. A public forum report says the desktop app and the IDE do
not run tool hooks, so treat them as not covered until a live run says
otherwise.
