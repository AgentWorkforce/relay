# Native input receipt source

Existing Codex sessions can attest a read from a complete, newline-terminated
`event_msg/item_completed` input item in the pinned rollout. The rollout must
identify that exact session in `session_meta`. The input must contain the full
injected text and its original message reference, with one nonempty turn ID.
A Stop hook's `HookPrompt` must exactly match the text plus the same authority
framing used by the hook. Multiple matching turns disable this proof.

Positive capability discovery selects the recipient-authenticated settlement
path before any reservation is written. Unsupported or unavailable discovery
keeps ordinary delivery handling. Confirmed injection records `native_accepted`
with no inferred turn, the original full input observation and a no-reinjection
marker atomically. The observation survives delivery settlement and restart.
Read-only polling of that pinned session can later record `explicit_consume`,
retaining the acceptance payload and supplying the verified `consume_turn_id`.
Consumption retry waits for canonical acceptance and positive capability
discovery. Only canonical Engine snapshots may display Read.

Hidden history matches, PostToolUse developer history without a completed input
event, queue acceptance/drain, socket writes, output and ACKs do not qualify.
Pointer-only input does not match the full text; the separate trusted helper
read may still attest consumption. A T3 input may carry only the known leading
tool-origin notice, which is removed before exact full-text comparison. Missing, oversized (over 32 MiB),
ambiguous or unsupported rollouts retain unknown read state. Claude and other
adapters retain their existing behavior until an exact verified input signal is
implemented; the separate trusted Codex helper-read producer remains available.

## Qualification still required

- Existing owned disposable native session against an isolated actual Engine.
- Genuine consume followed by original-sender disconnect/reconnect recovery.
- Foreign sender cannot recover the private positive receipt.
- iPad Accepted/Read rendering with the app and iOS owners.

Fixture/store tests cover the source and outbox invariants only. They do not
qualify a live native journey, a shipped build or an SLA.
