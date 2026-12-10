# Self-hosted Flows worker runtime

relayfile-control dispatches this path only for a bound `hostedRuntime`
assignment. Compatible workers advertise `flowRuntimeV2` on registration and
heartbeat. Legacy assignments retain their existing runner. Canonical
membership and provider authority stay behind relay-control's HTTP broker.

Each root journal lives in the worker's private Agent Relay home under
`cloud-workers/hosted-v2/{stateRunId}`. Continuations pin the same worker,
source/input identity, engine and human wait. A settled receipt repairs a lost
terminal callback without rerunning effects. Receipt phases must be exact
strings; missing, corrupt or mismatched receipts refuse execution.

A private execution lock prevents overlap. A `running` receipt is uncertain;
it never starts another execution automatically. Cancellation proven to occur
before the workflow child was spawned restores the prior receipt instead.
Keep journals on durable storage. There is no automatic cross-host migration.

Repository setup fetches a pinned commit using a limited one-repository GitHub
token or an opaque GitLab run proxy. A GitLab continuation journals its current
and pending remote before changing origin, so either side of an interrupted
handoff remains recognizable without resetting the checkout. Tokens never
enter remote URLs or argv. Repository authentication/proxy overrides are
removed case-insensitively from the child environment.

For long-running GitHub API work use `gh`, which rereads private rotating
`GH_CONFIG_DIR` credentials, or reread `RELAYFLOW_V2_REPOSITORY_TOKEN_FILE` for
each request. An immutable child `GH_TOKEN` cannot rotate. GitLab callers use
`RELAYFLOW_V2_GITLAB_PROXY_URL` and the opaque capability for supported
same-project operations only.

The worker owns the actual `relayflowd serve` child and invokes the SDK with
`--no-spawn`. It retains observed child identities and process groups after
reparenting. Shutdown sends TERM, then KILL as needed, and requires observed
child exit and no runnable members in known groups. Process probes, force-stop
confirmation and exit-to-EOF waits are bounded. No PID loaded from
`connection.json` is used for termination.

This portable process-group policy is not a sandbox for adversarial source or
arbitrary double-fork/setsid escapes. A descendant that reparents before it can
be observed may escape that registry. A detected orphan holding inherited
stdio, a failed observation or an unconfirmed stop refuses to claim shutdown.
Use an OS/container sandbox when strict containment of untrusted source is
required.

When shutdown cannot be confirmed, the worker retains the execution lock and
private credential state, refuses replay and halts the assignment loop. A
committed journal outcome, including a human wait, is still reported with a
fixed operator-review warning; cleanup failure does not turn that outcome into
a different result. No credentials, journal paths or private CLI instructions
appear in the warning.

Credential write-back and removal run only after confirmed shutdown. The
settled receipt records `runtimeStopped: true` and a pending-cleanup marker
before cleanup begins. Failed login names are persisted before their files
are removed, so a crash or lost callback cannot hide a rotated-login failure.
Independent removal attempts still run when another removal fails. Periodic
refresh cleanup failures are observed immediately and cannot bypass teardown.

A crash can leave private files and a lock. An operator must stop the old worker
and its processes, inspect the authoritative journal and revoke or rotate
credentials as needed. Never reclaim a lock by age, alter the journal to force
a retry, or mark `runtimeStopped` true without proving quiescence. A settled
projection receipt may be cleared for redelivery only after that proof; a
`running` journal still requires reconciliation before continuation. Keep the
state volume private while it is quarantined.

Terminal callbacks have one send in flight per run. Only a failed first send
enters the heartbeat retry queue. Shutdown aborts active requests and starts no
new retries. A one-shot worker makes bounded retries of the exact saved report;
if those fail, it exits nonzero with `worker_terminal_report_unconfirmed`, not
with a fabricated failed workflow result. The journal receipt remains available
for operator recovery.

`f.human` questions are delivered by the control plane. Authorized Slack answers
arrive as bound continuation assignments. The worker uses the published SDK's
answer/resume protocol against the original journal and never invents approval.

For a live local proof without provider credentials:

```sh
npm install --prefix /tmp/relayflow-proof --no-save --package-lock=false @relayflows/runtime-darwin-arm64@2.0.66
RELAYFLOWD_BIN=/tmp/relayflow-proof/node_modules/@relayflows/runtime-darwin-arm64/bin/relayflowd npx vitest run packages/cli/src/cli/lib/cloud-worker-hosted.test.ts packages/cli/src/cli/lib/cloud-worker-hosted-recovery.test.ts
```

Use the matching runtime package on other supported hosts. Install it alongside
the CLI, put `relayflowd` on PATH, or set `RELAYFLOWD_BIN` to an executable
absolute path. Without the runtime, the live journal fixtures explicitly skip;
unit refusal and process-lifecycle cases still run.
