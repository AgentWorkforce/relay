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

2026-12-06 round-three repair resumes sole source custody at d73dc268. All
25 review findings have individual GitHub dispositions indexed below. Root retains publication/writeback custody.

The repair reads and merges the latest locked store even for an unchanged
native pin; restores omitted instance generations before displacement
retirement on every merge path; separates scope retirement from confirmed
message settlement; advances alias scopes on target changes; and returns the
persisted registration after enrollment. Terminal native outcomes survive
scope retirement and bounded ordinary-history eviction until acknowledgement
or confirmed queue absence.

Queue readers preserve raw delivery IDs as well as row counts. Unknown or
duplicate IDs cannot prove absence, and undecodable rows cannot prove complete
delivery ordering. A private immutable write-ahead selection is synced before
the first verification lookup; a failed main-store save followed by restart
cannot silently lose a positive selection. This record grants no authority.
An interrupted ordinary-peer classification may conservatively wait for
re-verification. A completed definitive negative removes its provisional
record; transient initial verification waits without submitting either route.

Guarded native delivery fails closed by default. Spawned Codex, Grok and
Devin carry admission through provider preparation to the final write; Claude
also checks after any Windows predecessor write. Unsupported capabilities
refuse separately from temporarily missing supported routes. Mobile admission
checks before housekeeping, and transient Codex admission observes concurrent
terminal receipts. Synthetic provider/pipe regressions remain separate from
the production attestation and external headless integration gates.

Round-three validation remains in progress at this entry; do not infer hosted
CI or live beta success from it. The merge hold remains required, and this
worker performs no GitHub mutations or source push.

Round-three affected test execution completed: 355 passed, with two existing
ignored fixture helpers. Final owner/pin merge (10), native continuation (47),
source/dispatch (28), raw queue metadata (2), Windows pipe primitive (3) and
registration routes (8) regressions pass. Codex router (30), app-server (39)
and guarded spawn (1), Grok (30), Codex harness (10), Devin (8, 2 ignored),
Claude channel (9), existing-session (16), mobile handoff (13) and store (101)
suites also pass. The real Claude stdin regression now includes a second stale
Core loaded before acknowledgement; the child receives each owner/bot text
once. Restart recovery verifies the private selection record independently of
the first Core's in-memory failed-save fence.

No-default targets/examples compile and default all-target checking passed.
The final queued default recheck and local commit remain to be recorded in
the external result artifact. Changed-file formatting and whitespace checks
pass. Early test enum/import/setup diagnostics and two zero-match filters
are preserved as diagnostics, not claimed as successful test evidence.

The final queued default all-target recheck passed after the last source edit.
All required local validation is complete. The successor remains for Root's
review and publication, with current-head hosted CI, independent signoff,
production attestation and external headless receiver integration still open.

2026-12-06 follow-up under the same sole source lease: Root requests the typed
Cloud account-adapter contract after reviewing/publishing 18e3996d2. Core now
uses OwnerInputVerdict with Verified, NotOwner, Refused, Unavailable and explicit
Unsupported. Only a genuine negative or the documented fresh legacy
Unsupported policy permits ordinary peer handling. A definitive platform
refusal keeps a durable selection and returns a terminal refusal; lookup and
validation failures wait. Any prior selection prevents later negative,
unsupported or unavailable results from downgrading it to peer input.

Rust names were sent directly to layered-relay-app on Relay (message
255492437622079488); Root received the explicit Unsupported policy (message
255492490975387648). Desktop owns the account adapter, Root owns Cloud and
Python receiver work, and no external managed receiver is enabled here.
Focused typed-verdict matrix, restart and changed-route tests are being
validated through the machine-wide queue. No new agent or worktree was made.

Typed Cloud validation passed: owner-input 26, remaining native continuation
25, source/dispatch 28, account session 5 and mobile handoff 13 tests (97
total). No-default targets/examples compile, default all-target checking,
changed-file formatting and whitespace checks pass. All heavy work used
aw-heavy and the existing T7 target. Existing provider/store passing evidence
from 18e3996d2 is reused for untouched code. Root retains successor publication
and hosted CI; account-adapter and managed-receiver integration remain open.


## Round-three review dispositions

- [Read latest retirement during unchanged pin admission](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819733223)
- [Preserve omitted enrollment generations](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819733360)
- [Reject incomplete queue counts](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819733488)
- [Require guarded provider writes](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819733631)
- [Recover durable pre-verification selection](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819733803)
- [Assign a fresh generation on re-enrollment](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819733932)
- [Return the stored enrollment generation](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819734046)
- [Preserve same-instance generations on both merge paths](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819734191)
- [Lock latest-store admission on exact pins](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819734401)
- [Pass raw-page completeness to the delivery loop](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819734523)
- [Check authority before mobile journal housekeeping](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819734725)
- [Preserve typed admission outcomes in source tests](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819734874)
- [Describe selection recovery and retirement in the design](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819735022)
- [Preserve concurrent terminal Codex receipts](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819735140)
- [Use raw delivery IDs to prove queue absence](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819735261)
- [Distinguish unsupported routes from temporarily unavailable routes](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819735392)
- [Carry Grok admission through ACP preparation](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819735515)
- [Recheck admission after a previous Windows pipe write](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819735633)
- [Preserve terminal outcomes on scope retirement](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819735800)
- [Retire primary and alias scopes when retargeting](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819735968)
- [Keep restart recovery conservative after a failed store save](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819736169)
- [Reject retired and handled messages on locked admission](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819736354)
- [Keep transient account verdicts away from peer delivery](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819736455)
- [Retire displaced scopes in the store mutation](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819736565)
- [Restore same-enrollment generations for legacy writers](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819736720)


## PR takeover review, 2026-12-06

The three Rust CI jobs failed in the same kept-message delegation test. Reading
a kept message now rebuilds display framing without entering delivery
classification or writing a pin. Cloud still reattests a pending approval before
delegate framing is shown.

| Review findings | Disposition |
| --- | --- |
| [Removed recipient pins](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819749109), [merge cleanup](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819765485), [orphan terminal receipts](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826782) | Permanent removal frees the receipt slots and retains monotone retirement keys. Legacy orphan pins are swept by store reconciliation. |
| [Devin receipt](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819765461) | A read-only lookup on the verified ACP host observes an existing attempt. A new turn still needs current admission. |
| [Registration reconciliation](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819765469) | Adopt the latest store and return the installed registration under one lock. Rejected enrollment takes the existing cleanup path and preserves a locally retained immutable identity. |
| [Grok retry](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819765472), [shared validation](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819765497) | Keep retryable failures in retry accounting and share the binding predicate across both entry points. |
| [Prior dispositions](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819765481) | Index the 25 published replies in the tracked trajectory. |
| [Release-note impact](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819765489), [adapter availability](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819827165) | Describe restart routing and refusal separately. The pending notes make no production owner-bot integration claim. |
| [In-flight writes](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826790), [stale pins after retirement](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826808) | A retired scope keeps its receipt slot while that recipient can still settle it. A selection retirement key prevents repinning the delivery to its replacement. |
| [Journal directory creation](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826791), [journal unlink retries](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826793) | Sync the journal ancestors before first verification. Sync a surviving ancestor even if a previous unlink already removed the file. |
| [Missing sender](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826795), [final refusal downgraded](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826801) | The typed-verdict follow-up had already moved selection ahead of sender classification and preserved final refusal. Subsequent ownership changes during lookups also refuse. |
| [Interrupted provisional fence](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826797) | A definitive negative or unsupported verdict settles a recovered fence-only delivery as refused. A crash before the pin was saved leaves its prior verdict unknown. |
| [Codex stalled recovery](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826803) | Check authorization before claiming the hook and again before each steer or interrupt write. Release recovery state when the check fails. |
| [Stale metadata after re-enrollment](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819826811) | Keep the live enrollment and its token together when the competing generation is retired. |
| [Mobile and native receipts](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819827154), [accepted native reservation](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819912674) | The settlement lane retains control of an accepted native attempt. Observe existing mobile receipts without waking a provider under revoked or unverified authority. |
| [Stale negative verdict](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819912678) | Compare the account and sync generation again after attestation before using the verdict. |
| [Native-pinned channel post](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4819912686) | Route the row through individual delivery and prevent a frozen channel batch from replaying a member whose route now requires native input. |
| [Channel batching lock order](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4820153337) | Read native selections outside the batch journal lock. Check the latest store again before submitting a frozen batch. |
| [Channel registration reload](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4820203493) | Resolve the provider route from the refreshed registration and require the same recipient, session and credential before submission. |
| [Retired aliases in store merges](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4820203502) | Use the retirement of active and forwarding aliases when choosing their state. Discard any aliases retired by concurrent writers before they can receive deliveries again. |
| [Refused Codex stall entry](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4820203508) | Remove the message from stall tracking when guarded recovery refuses it. |
| [Concurrent registration for the same target](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4820203523) | Preserve the installed registration under the store lock. Route only the unused enrollment through cleanup. |
| [Channel batch replay after a failed route check](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4820240788) | Keep the saved batch and its delivery key while route verification waits, including across credential rotation. |
| [Legacy alias retirement](https://github.com/AgentWorkforce/relay/pull/2357#discussion_r4820248921) | Apply a legacy retirement key to the matching baseline alias generation. Preserve a fresh enrollment from a writer that already saw the retirement. |
