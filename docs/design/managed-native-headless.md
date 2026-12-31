# Managed native headless input

On Unix, Core can send authenticated owner input to an externally supervised
Claude session through a private stream-json FIFO. This is a same-OS-user
transport, not a source of sender authority. Normal peer delivery is unchanged.
The matching receiver lives in layered-agents/kit/headless.py; this adapter
alone does not install it or change a running session.

## Discovery and admission

The receiver publishes a private descriptor after confirming its native
session. The registry is
`${XDG_STATE_HOME:-$HOME/.local/state}/agent-relay/native-headless/`.
The filename is lowercase SHA256 of UTF-8 `claude\0<session-id>`, plus `.json`.

```json
{
  "version": 1,
  "kind": "claude",
  "session_id": "canonical-native-session-uuid",
  "instance_id": "canonical-runtime-instance-uuid",
  "runtime_pid": 123,
  "child_pid": 124,
  "directory": "/private/absolute/runtime-instance",
  "receipts": "/private/absolute/session-receipts"
}
```

Directories must be owned by the current UID and private; descriptor, FIFO,
lifecycle log and receipt files must be private and not symlinks. Ancestors
must be owned by root or this UID and not writable by others, except root-owned
sticky system temporary directories. Core rejects malformed fields, noncanonical
session IDs and wrong kinds. The runtime and its direct child must be live,
non-zombie processes under the current UID. Core captures and rechecks process
start identity, descriptor instance and current registration before writing.

This route applies only to an external ClaudeTerminal registration without a
spawn record. Discovery does not enable spawning or invent spawn metadata.
Core's existing authenticated owner verification and durable native selection
remain mandatory. Sender names, hostnames, provider labels and quoted headers
cannot grant admission. A final guard reloads current registration state and
rechecks account, node claim and proof expiry after waiting for the writer lock.
A denied pre-send guard writes no bytes; transient denial can wait for a fresh
proof. Once bytes may have entered the pipe, uncertainty cannot be retried.

## Framing and receipts

The input is `directory/<session-id>.input`, a private FIFO. Core prefixes each
standard channel::user_turn frame with a newline and terminates it with a
newline. The prefix separates truncated JSON left by a previous writer. A
complete JSON object missing only its newline can be parsed when this prefix
terminates it; the receiver's durable UUID deduplication, not the newline,
prevents a second provider submission. `InDoubt` is not cancellation: bytes
already buffered in the pipe can produce their first provider submission
later. Core initially reports uncertainty, never Delivered; a later observation
requires the exact acceptance receipt. Core never resends that uncertain UUID
and cannot retract bytes already written. The frame contains only type, stable UUID and
message with role user and original content. Sender/audit identity remains in
Core's structured delivery rather than being embedded in provider text.

The receiver persists `receipts/<uuid>.json` before writing any provider byte:

```json
{
  "version": 1,
  "session_id": "canonical-native-session-uuid",
  "uuid": "stable-message-uuid",
  "instance_id": "canonical-runtime-instance-uuid",
  "digest": "lowercase-sha256",
  "state": "in_doubt"
}
```

The UUID is MessageRef::native_uuid for the immutable message ID. The digest is
SHA256 of UTF-8 `<session-id>\0<uuid>\0<original text>`, without JSON framing.
An exact provider user ACK changes the state to accepted. A UUID-correlated
result changes it to completed or failed; either proves input acceptance, not
successful task execution. Core reports Delivered only for accepted, completed
or failed with the exact session, UUID, captured runtime instance and digest. It polls for up to five
seconds after writing; absent, unreadable, unknown or in_doubt receipts remain
InDoubt. A conflicting receipt refuses a fresh write and leaves an attempted
write unconfirmed. Errors omit messages, provider output and credentials.

## Serialization and recovery

Receipt observation reads existing records without creating directories or
waiting for the write lock. An unreadable journal without an established
attempt leaves the delivery Waiting. For an attempted record without an
exact accepted receipt, including one with a foreign receipt, Core checks the
existing lock without blocking. An active writer leaves the delivery Waiting.
Once that writer releases the lock an unconfirmed attempt returns InDoubt,
and Core never resends it.
Mobile delivery keeps its priority for fresh turns, including when the receiver
registry is unavailable. When an existing record has `attempted: false`,
an `OwnerWaiting` caller keeps Waiting regardless of descriptor, log or FIFO
changes.

Core uses an advisory per-session lock and shared write-ahead journal under
`$HOME/.agentworkforce/managed-claude-input/<sha256-session-id>/`. Separate
Core app-data directories share this state independently of the receiver
registry. Before enqueueing a fresh mobile owner turn, Core checks for a
managed record and commits a mobile claim under the same lock, after preparing
the queue update and rechecking retirement, the setting and sender authority.
Core holds the registration store lock across the final recipient, retirement,
mobile setting and proof-expiry checks and the mobile queue commit. The claim
identifies the selected mobile journal and prevents a later managed write,
even after the enqueue releases the lock. An uncertain queue save retains the
claim because the mobile update may already be visible. The local managed app-data copy is
additional recovery evidence. Core syncs journal directory links up to the
configured home or a system-owned boundary it cannot write. This includes
links left by an earlier failed sync. Each record binds recipient generation,
workspace URL, session, message, delivery, sender, a fingerprint of stored
message text and attachment metadata, the submitted
rendering digest and descriptor; it stores no message body. Recovery validates
the immutable message first and reads receipts against the original submitted
digest even if local attachment download results changed. An attempted marker
is saved before the first possible byte. The opened FIFO must still match the
captured device/inode and private ownership. Only proven zero-byte failures can
reset the attempted marker. A partial write or failed marker reset is InDoubt. Failed pre-write journal
preparation clears both markers under the shared lock before reporting Waiting;
if the correction cannot persist, it reports InDoubt.

The receiver independently deduplicates UUIDs across its restarts. Repeated
attempted input only observes its original receipt, even after descriptor
removal or instance rotation. It never resends. A prior accepted receipt can
settle without new authority or a live process because no new input is written.
An enabled mobile route retains priority before managed hand-over selection,
even when a stale managed descriptor remains. Prior managed attempts stay on
their original receipt path. Missing routes before any attempt may wait. Core does not convert selected
managed input into peer or task-socket delivery.

The lifecycle log contains controlled metadata only; Core does not parse or
persist provider answers, tool inputs or message text through this adapter.
The Unix fixture uses a real private FIFO and an echo-only child, not a model.
Local tests establish protocol behavior and admission checks. A reviewed
Core/receiver release pair and benign live human/bot round trip are still
required before claiming production integration.
