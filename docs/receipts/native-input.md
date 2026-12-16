# Native input receipt source

Existing Codex sessions can attest a read from a complete, newline-terminated
`event_msg/item_completed` input item in the pinned rollout. The rollout must
identify that exact session in `session_meta`. The input must contain the full
injected text and its original message reference, with one nonempty turn ID.
A Stop hook's `HookPrompt` must exactly match the text plus the same authority
framing used by the hook. Multiple matching turns disable this proof.

This path publishes `native_accepted`, then `explicit_consume`, through the
existing recipient-authenticated delivery endpoints. The durable store records
both evidence identities and the no-reinjection marker together. Retry waits
for canonical acceptance and positive capability discovery. Only canonical
Engine snapshots may display Read.

Hidden history matches, PostToolUse developer history without a completed input
event, queue acceptance/drain, socket writes, output and ACKs do not qualify.
Pointer-only input does not match the full text. Missing, oversized (over 32 MiB),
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
