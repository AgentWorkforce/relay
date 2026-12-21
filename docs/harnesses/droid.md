# Factory Droid

## Questions

Question escalation does not reach Droid yet. Coverage
(`question/coverage.rs`) reads `not_covered`, for two reasons:

- **Managed Droid is off.** `harness::droid::unavailable_reason` refuses every
  launch until inherited MCP server startup can be isolated, so Agent Relay
  starts no Droid session whose `droid.ask_user` it could answer. Were the
  host enabled as it is, it would refuse `droid.ask_user` with JSON-RPC error
  `-32601`.
- **Terminal Droid is not adopted.** Agent Relay never takes over a Droid
  session it did not start, so a terminal Droid's question has no relay
  session to escalate for.

Droid 1.38.1 asks with its `AskUser` tool. A JSON-RPC client receives it as a
`droid.ask_user` request whose params follow Factory's
`AskUserRequestParamsSchema` (`@factory/droid-sdk` 0.12.0):

```json
{
  "toolCallId": "…",
  "blocking": true,
  "questions": [
    {
      "index": 1,
      "topic": "Features",
      "question": "Which features should I add?",
      "options": ["Auth", "Search"],
      "optionDescriptions": ["…", "…"],
      "multiSelect": true
    }
  ]
}
```

It is answered with an `AskUserResultSchema` result,
`{"answers": [{"index": 1, "question": "…", "answer": "Auth, Search"}]}`,
or dismissed with `{"cancelled": true, "answers": []}`. A `blocking: false`
set is queued, and the agent keeps working while it waits for the answers.
