# Owner and Grok native input

Assigned branch: `fix/owner-grok-native-stdio-20261206`, based on `32549596892bee005e413e4b7c0cd52a9b722e54`.

The Trail CLI is unavailable in this session (no executable, local dependency
or global npm package). This tracked record follows the repository's existing
fallback for preserving implementation decisions.

- Sender verification is independent of native route capability. The signed-in
  owner's immutable Relaycast ID, workspace and node claim establish human
  ownership. An EC2 hostname confers or removes no authority.
- Owner-operated bots require an authenticated account adapter's exact,
  short-lived platform verdict. Names, models, caller metadata and copied
  approval headers cannot select it. The default adapter grants nothing.
- Native-mode selection is durable and carries the original recipient,
  session, delivery, message and sender IDs. It grants no authority on retry.
  Expired or changed authority waits; unresolved selections are never evicted
  into peer fallback. Store merges preserve the selection across older writers.
- New hand-over rechecks account, identity generation, node ownership, recipient
  registration and proof expiry. Existing delivery/settlement journals continue
  to own duplicate and in-doubt attempts. Disappearing spawned routes cannot
  use the ordinary injector.
- Real launcher/stdin coverage uses a fake Claude stream-json child, synthetic
  platform verdicts and an isolated Relaycast fixture. It is not live owner,
  Grok-bot, release or beta-publication evidence.

Integration remains open: the platform/Desktop attestation adapter and external
layered headless receiving adapter are not part of this Core checkout. The
named maintainers and supervisor are absent from this session's mandated alpha
socket roster; the supervisor ACK was refused with `agent_not_found`. No other
Relay identity or connector was used to send. Searches found no named
`cloud-attested-owner-input` branch in Relay or Cloud.

GitHub CLI authentication is invalid and SSH cannot resolve this process's
UID, including after the permitted escalation retry. No credential changes,
push, PR, merge, deployment or release have been attempted.

Validation used the shared heavy queue with one Cargo build job and one test
thread. Final affected checks passed: native continuation 34, mobile handoff
11, native pin merge 1, strict route 1, requester framing 11, native sender 3,
owner turns 5. The wider spawn suite (230), store suite (101), Codex native
wire/receipt suite (27), Claude pipe suite (8) and text policy tests (4) also
passed. Nine owner-input-focused checks include the production Claude
launcher/stdin round trip, sender provenance, concurrent pin conflict and
account/session changes. Changed-file Rust formatting and Git whitespace
checks passed; whole-crate formatting exposed existing unrelated differences.

PR #2357 review repair remains part of this active task. Nine findings were
accepted: native Devin/OpenCode dispatch, unsupported owner head-of-line
blocking, retirement and merge capacity, Grok reply context, exact recipient
binding, pinning before a repeat lookup, and temporary lookup waiting.
The request to mark the trajectory complete was declined because platform
attestation, external headless admission and live proof are still open.
The GitHub reply call was rejected; the separate trajectory resolution call
completed. Its rationale is preserved here. Source publication and resolution
of the nine repaired findings are tracked separately; the hold and remaining
platform/headless integration gates stay in force.

Review validation passed: all no-default-feature examples and integration test
targets compile; owner-input/pin 15, source/dispatch 25, native continuation 37,
mobile handoff 13, Devin ACP 8 (2 fixture-only helpers ignored), managed OpenCode
1 and store 101. The real Claude stdin test now exercises the delivery loop's
durable replay marker rather than assuming the raw FIFO deduplicates input.
The default-feature all-targets check and changed-file formatting also pass.
Publication through the connected GitHub tree API was rejected with
`user rejected MCP tool call`; no alternate publication route was attempted.
The nine source fixes therefore remain local, with the hold retained.
Five later old-head comments were also evaluated: pin ordering and recipient
retirement duplicate existing repairs; mobile verification now carries typed
waiting/permanent-denial failures, native proof expiry before hand-over waits,
and the FIFO regression waits for a sentinel echo before counting duplicates.
The captured human owner ID remains the mobile queue's owner for attested bots.
Provider acceptance, in-doubt and refusal receipts are not reinterpreted.

Base reconciliation for #2357 includes exact main commit
`9478fdc7b7a7370940f47f4edcc6e8822fc15287` (#2358). SSH fetch remained
unavailable; its signed commit, blobs and trees were imported read-only with
Git object hashes verified. The sole conflict was the unreleased changelog;
both sets of Fixed entries remain under one heading, and the incoming
settings source is unchanged.

Validation passed again on the reconciled source through aw-heavy: all
no-default-feature examples/integration targets compile; owner-input 15,
source/dispatch 25, native continuation 37, mobile handoff 13, Devin 8
(2 fixture-only helpers ignored), managed OpenCode 1, store 101 and the
incoming gate-only settings regression 1. Default-feature cargo check
--all-targets, changed-file rustfmt and whitespace checks pass. Logs and the
successor bundle are indexed in
`/Volumes/T7/agent-handoffs/pr2357-successor.md`.

Remote publication remains rejected, so #2357 still points at e8e54cbf with
fourteen unresolved threads and old failing checks; all fifteen dispositions
are recorded in the handoff. The merge hold remains present. Production bot
attestation, external headless admission, live proof, successor review and
remote CI remain maintainer gates. No PR merge, deploy or release occurred.

Main advanced during validation to
`df5a649a87ed92d48355c2be5a5e3fee44a28a39` (#2361), adding Antigravity
session liveness. Its exact signed commit and Git objects were again imported
read-only and hash-verified. The only conflict was the changelog; incoming
Antigravity source is unchanged. All checks were rerun against this newer
base: no-default-feature compilation, the same focused owner/native/mobile/
store/settings regressions, Antigravity 27, default-feature all-targets check,
changed-file formatting and whitespace checks passed. Final logs are
`/Volumes/T7/agent-handoffs/owner-grok-successor-check-{0..10}.log`.
The successor bundle/handoff supersede the first reconciled head d9bb3ced7.

Root's updated handoff requests rebased lineage and confirms that Root already
owns the authorized source-branch push and review writebacks. This worker
makes no further GitHub write calls and requests no new publication approval.
The feature branch is rebased onto main df5a649a; the two review repair batches
are consolidated into one repair commit. The Rust source is byte-for-byte
identical to the previously validated 5a51a8dda tree. The changelog and prior
validation record are retained. Final rebased checks and the full fifteen
GraphQL thread-ID disposition are recorded in the shared result artifact.
The merge hold, production integration and live-proof gates remain in force.

Current-head review on e8e559a59 found alias retirement missed native-input
pins (thread PRRT_kwDOQqeBuc7AYdVT, comment 4818777102). Expired aliases
and explicitly removed aliases now retire their native-input recipient in
the same store save that removes their credentials. The regression starts
at the 1,000-pin limit, preserves canonical/current/forwarding and other-
origin pins, and checks both stale merge orders, an actual stale writer,
restart and restored admission capacity. Agent tests 28, owner-input 15,
store 101 and the default-feature all-targets check passed through aw-heavy.
All eight GitHub Actions workflows on e8e559a59 completed successfully;
third-party review status is reported separately in the shared handoff.
Root still owns the local successor's push and review writebacks.


## Replacement writer review repair, 2026-12-06

The replacement preserved the incumbent's uncommitted twelve-thread repair and
its alias successor. The shared handoff records the completed affected test
run and the final Codex receipt-state change requiring narrow revalidation.
A review of the pin rollback found that a failed durable save must retain
conservative native selection outside the transactional store. A per-Core
retry fence now prevents a later unavailable bot verdict from selecting peer
framing; a successful pin clears it, and complete authenticated queue snapshots
retire absent pre-read fences. A failed-save/outage/recovery regression proves
that no provider submission occurs without renewed authority. A Codex regression
also proves that an already observed Started receipt wins a concurrent
retryable admission denial. Both preserve the existing no-replay contract.
Native Git operations fail because the environment cannot resolve UID 501;
GitHub CLI cannot resolve api.github.com after escalation. Review reads use
the connected GitHub API. Publication remains restricted to the assigned
feature branch, with merge-train:hold retained.

Replacement validation passed through aw-heavy with one Cargo build job and
one test thread: owner-input 23, Codex native receipts 29, native continuation
42, store 101, agents 28, source/dispatch 25, Claude pipe 9. Default-feature
all-targets cargo check, changed-file rustfmt and whitespace checks passed.
These overlap by test filter. The incumbent's complete affected run also
covered raw-page decoding, OpenCode, mobile handoff, Devin and messaging.
Logs: /Volumes/T7/agent-handoffs/pr2357-takeover-check-{0..7}.log.
The broader production attestation, external headless adapter and live-proof
work remain separate; completing this review batch does not close those gates.
