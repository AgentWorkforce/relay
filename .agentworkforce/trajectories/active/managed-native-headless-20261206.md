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

Validation on original companion 63d7d48c5 and integrated 521041f70:
136 focused tests passed (54 native/admission, 16 transport, 28 dispatch,
38 Claude). No-default all-target compilation and default all-target checking
passed. Commands, with CARGO_BUILD_JOBS=1 and worktree-local CARGO_TARGET_DIR,
run under the shared aw-heavy queue:

- cargo test --offline --manifest-path crates/relay-node/Cargo.toml --no-default-features --lib relay::native_continuation::tests -- --test-threads=1
- Same command with relay::managed_native::tests, relay::delivery::session_text,
  and relay::harness::claude:: filters.
- cargo test --offline --manifest-path crates/relay-node/Cargo.toml --no-default-features --all-targets --no-run
- cargo check --offline --manifest-path crates/relay-node/Cargo.toml --all-targets

PR2366 review repair adds deterministic preparation-failure, descriptor-removal
across app directories, changed attachment rendering, runtime-instance receipt,
first-byte admission, retirement, full-journal and directory-sync regressions.
Review repair 867ac54c4 passed 146 focused tests (59 native/admission, 21
transport, 28 delivery, 38 Claude) and both all-target compile checks. A final
regression additionally checks a fresh peer classification in another Core
after descriptor/receipt removal; the stable shared attempt must prevent a
second injection. Final results are attached to PR2366. A reviewed release
pair and live human/bot acceptance remain integration work owned by Root.

Fresh review repair: discovery is read-only until a managed route is selected,
ordinary peers do not wait on the managed writer lock, unattempted channel
changes cannot override an authority wait, and filesystem canonicalization
runs on a blocking worker. Added Core regressions cover read-only/symlinked
unused XDG state, an unrelated peer during a held managed lock, and a stale
unattempted receiver while authority is unknown. The revoked-acceptance
regression explicitly asserts no extra provider frame.

Final active-writer review repair: a pending write-ahead record waits while its
writer holds the session lock. The observer opens the existing lock read-only
and never blocks or creates it. After writer completion it rereads both
markers and the exact receipt under a shared lock. The regression blocks the
real writer, observes Waiting, forces zero-byte denial, then retries once.
Both unused-state variants are now explicitly read-only.

Follow-up review repair moves cross-Core coordination to per-user Core state
outside the receiver registry. The mobile journal takes the same route lock,
observes existing managed attempts, and persists its own claim before enqueue.
Managed selection rereads mobile preference after taking the lock. Foreign
receipts keep attempted delivery uncertain, and discovery failures leave fresh
deliveries retryable. The directory barrier stops at the home or an unwritable
system boundary and syncs the same journal links on retry. Route writers
explicitly unlock so an inherited descriptor cannot extend the exclusive lock
after the writer returns.

On e737481d2, the full Linux no-default-feature library suite passed with
3,547 tests and 17 ignored. This includes the managed transport, mobile owner
roundtrip, route preference change, and read-only registry regressions.
The repository npm lint, typecheck, tests and build passed on 4bd91fab5.
