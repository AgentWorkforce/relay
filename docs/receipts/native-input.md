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

## Failed-store recovery

Before native dispatch, Core atomically reserves the exact delivery and original
input in a private journal. Confirmed injection promotes that intent to its
original acceptance; a separate in-memory fence retains the confirmation if
publication fails. The main agent-store commit follows. Queue retries recover
that confirmation before injection or legacy ACK. After a restart, an uncertain
intent is observed against the original provider's delivery confirmation or exact
input evidence. A still-untaken hook offer may safely finish its original route:
the hook claim is atomically checked before another route takes it. Taken,
missing or unreadable claims never authorize another submission. Delivery-only
confirmation, including a terminal pointer, does not create Read.
Recovery requires the original account and recipient/session/gate; refreshed
spawn metadata does not change that fence. The entry is removed only after the
main store holds acceptance. Read-capacity exhaustion may leave Read unknown. Pending original worker-store
bindings are resolved from the actual fleet router before dispatch and saved in
the durable intent. The handover rechecks that the prepared store still matches;
a replacement worker cannot overwrite it. Bindings are retained without
eviction until durable admission completes, then released for later inputs. At
their tracking limit, later fleet inputs remain unknown rather than adopting a
replacement worker’s store.

Unfinished records are not evicted. At 1,000 pending entries, or when a fresh key
is confirmed absent but the journal is unavailable, new messages use ordinary
delivery with unknown Read. Existing or unreadable originals remain fenced.
Capability discovery checks workspace pauses without claiming a write probe and
keeps its failure backoff and notices isolated from ordinary delivery.

QA checkpoint writers publish complete JSON by atomic rename. An unconfirmed
native reservation remains eligible for retry until the test deadline; ordinary
ACK fallback still fails the native journey.

## Qualification

The owned native journey passed on 2026-12-16 at clean Core source
`5e1a675190359efe2f7580e0044b36f755e5d3e1`: actual Codex input, canonical
acceptance without Read, later explicit consumption, recipient Core instance
reopen, original-sender native-node disconnect/reconnect recovery and foreign
sender HTTP 404. Delivery preparation changed only `machinePrefix`; comparing
the immutable authority scope allowed that metadata refresh.

[Recorded proof](qa/native-reconnect-proof.json) pins the source, compiled Engine
receipt module and dirty #732 source delta. The
[render fixture](qa/native-read-render-fixture.json) substitutes synthetic
identifiers in the actual positive canonical row and must never be submitted
as API evidence. Four preceding ACK-only trials are retained outside Git as
negative evidence.

The journey uses a synthetic account adapter and a disposable Codex 0.172.0
operator. It qualifies a Core instance reopen within one process, not an OS
restart, Desktop sign-in, shipped application or device SLA. Verified Claude
submit and iPad Accepted/Read render evidence remain open with their owners.

## Opt-in native journey

The ignored `owned_native_consume_sender_reconnect_qa` test uses a separate
owned Codex profile, real `LocalInjector` and provider rollout, actual Engine
HTTP endpoints, and a synthetic account adapter. Its fixture directory must
contain these operator inputs:

- `actors.private.json`: `origin`, workspace `key`, `workspace.workspace_id`, and
  `actors` entries named `original-sender`, `recipient` and `foreign-sender`,
  each with `id`, `name` and `token`.
- `operator.private.json`: `ready:true`, the isolated Codex `profile` path and
  its pinned `thread_id`.
- `engine.public.json`: `loopback_only:true`, `synthetic_actors:3` and source pins.

The observer creates `journey.private.json` with the original delivery. Keep
private inputs and that retained journey outside Git. The native operator must already be
running in its read-only disposable workspace.

Run `qa/sender-observer.mjs` with `RECEIPTS_OWNED_NATIVE_QA=yes`,
`RECEIPTS_NATIVE_QA_DIR` and `RELAYCAST_ENGINE_PACKAGE_JSON` pointing to that
owned fixture and installed Engine package. The observer registers and binds
an owned sender node, checks native node registration, and prepares one
idempotent synthetic delivery. A retained journey file resumes that same
message; it does not send another. Use a distinct `RECEIPTS_QA_SEND_KEY` only
for a deliberately new scenario after recording the prior outcome.

Then run the ignored test through the machine's heavy-work queue:

```sh
~/.local/bin/aw-heavy -- env -u CODEX_THREAD_ID -u CODEX_TOOL_CALL_ID \
  -u CODEX_TURN_ID RECEIPTS_OWNED_NATIVE_QA=yes \
  RECEIPTS_NATIVE_QA_DIR="$qa_dir" \
  cargo test --manifest-path crates/relay-node/Cargo.toml --lib \
  --no-default-features --locked owned_native_consume_sender_reconnect_qa \
  -- --ignored --nocapture --test-threads=1
```

The sender observer verifies acceptance without explicit consumption, closes
its registered node connection, reconnects after genuine consumption, checks
all canonical evidence bindings and unchanged acceptance, and requires a
foreign sender's snapshot request to return 404. The Core test reopens the
recipient journal in a new Core instance and checks stable retry identity.
This covers a Core instance reopen within one test process, rather than an OS
process restart. The synthetic account adapter does not qualify Desktop sign-in
or a shipped application, and this journey supplies no Claude or iPad proof.

Each observer run allocates a fresh checkpoint epoch. The Core test claims it
exactly once, rejects existing checkpoints, and emits a fresh challenge. Both
sender checkpoints must echo that epoch and challenge. An interrupted run is
retained as evidence; start a new observer epoch after the prior Core run ends.

The observation retains the original Codex home and SQLite home from the
router that took that exact message. Verified fleet routers supply their own
homes. Those paths survive worker exit and Core restart; observation does not
look up a replacement worker. Missing or unverified store identity stays
unknown. Legacy observations without a stored identity use only the Core's
configured local store.

## Offline registration failure regression

The sender observer also has an offline test using an owned loopback WebSocket
and a mocked Engine binding endpoint. It closes the socket after receiving the
registration request, before sending any registration response. The observer
must exit with an explicit failure record and must not send a message. No
Engine process or provider login is used.

```sh
RECEIPTS_OFFLINE_QA_DIR="$owned_external_scratch" \
  node --test docs/receipts/qa/sender-observer.test.mjs
```

The scratch directory must already exist. On this Mac, use the T7 task scratch
directory. [Recorded offline evidence](qa/offline-close-proof.json) pins the
observer source and records the rejected early close. The test removes its
private fixture after closing its owned server and retains only the public
result in the supplied scratch directory.
