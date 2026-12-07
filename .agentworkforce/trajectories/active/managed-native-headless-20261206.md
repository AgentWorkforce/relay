# Managed native headless Core companion — 2026-12-06

Root assigned owner-grok-stdio-fix the disjoint branch
fix/managed-native-headless-20261206 at base
85bc3fad758a4b76e9776b7e3f3c89f7e81dabe7. The primary PR2357 source lease
belongs to pr2357-review-fixer. Root owns the Python receiver, publication,
review writebacks and integration. No primary-tree edits, deploy or merge.

The settled protocol reuses the private Claude FIFO and provider receipts;
there is no new claim RPC. Implemented registry/path/process validation,
exact user frames, per-session file lock and write-ahead nonreplay journal,
provider-acceptance receipt polling and final authority/registration checks.
The sender audit identity remains structured and peer dispatch is unchanged.
The same-session receiver's durable UUID receipt additionally fences Core
restarts and independent Core applications.

Tests use a real FIFO and echo-only child. They cover owner and attested bot
input without peer framing, forged/refused bots, expiry/account/registration
change while waiting for the real writer lock, inode and process rotation,
malformed/private paths, interrupted line recovery and uncertain-send dedup.
No live account or model is used. Validation runs through aw-heavy using a
worktree-local T7 Cargo target and one build job. Root completed npm ci in
this worktree. Trail is unavailable in this checkout; this tracked trajectory
records the implementation and evidence without changing tooling.

Validation and final local commit are recorded in
/Volumes/T7/agent-handoffs/managed-native-core-result.md. A reviewed release
pair and live human/bot acceptance remain integration gates owned by Root.
