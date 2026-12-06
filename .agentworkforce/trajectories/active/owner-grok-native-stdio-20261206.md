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
