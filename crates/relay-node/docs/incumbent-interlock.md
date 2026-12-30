# Pausing two registrations on one Linux host

Use this only for two operator-managed Relay cores that address one native
session. Their names and targets must match. Each Relaycast origin and agent
ID pair must be distinct. Before enabling it, verify both binaries include
the guard and both service definitions retain the same configuration on
restart. Without the environment variable, core behavior is unchanged.

This interlock gates ordinary push and queue delivery, native retries,
automatic replies, question escalation, Codex stop-hook intake, approval
messages and local socket requests that use registration authorization.
It also guards setup, settings writes and registration changes requested by
the registered session through that socket. Paused messages stay upstream
subject to the upstream retention limit. The operator tool never replays them.

Claude may acknowledge an existing mobile lease during a pause. After
session, runtime and owner verification, the local journal records that
lease's one-time outcome. Queue reads, new leases, native read receipts and
outgoing answers still require admission. Reconcile outstanding leases,
running turns and pending answer retries separately before transfer. A
recorded lease outcome alone does not prove the owner received an answer.

The guard does not stop the session or revoke credentials. Separately
freeze Connect, independent cloud clients, existing provider jobs, external
registration changes and new processes. A native harness can still act on
work already handed to it. Drain staged offers, running turns and outstanding
approval requests, then verify native receipts and confirm no new activity
before transferring ownership. The interlock alone cannot prove exclusivity.

## Prepare the binding

In a separate operator-owned directory per session on a local filesystem,
create a read-only file named `binding.json` with at most 8192 bytes.
Use the exact values recorded by the two cores. For example,

```json
{
  "name": "review-bot",
  "target": {"kind": "claude-terminal", "id": "01a16f54-f5f0-7d10-b9d5-bef66e02d007"},
  "routes": [
    {"agent_id": "agent-one", "base_url": "https://one.invalid", "registered_at": "2026-10-26T00:00:00Z"},
    {"agent_id": "agent-two", "base_url": "https://two.invalid", "registered_at": "2026-10-27T00:00:00Z"}
  ]
}
```

Grant both services read access only. Never replace the binding inode,
mount a copy, use a network filesystem, or delegate directory writes to
the services. The file is also the shared lock. Set
`AGENT_RELAY_INCUMBENT_FENCE=<lowercase SHA-256 of file bytes>:<absolute path to binding.json>`
on both cores. An unreadable or invalid binding blocks guarded operations
for the entire configured core. With a valid binding, unrelated registrations
remain available. A missing, corrupt or paused adjacent `gate.json` closes
the covered routes.

## Transition under approved change control

Run the operator tool as the directory owner. Replace the three variables
with the reviewed path, digest and current generation.

```sh
python3 scripts/incumbent_gate.py "$binding" "$digest" "$generation" pause
```

Initialize once with generation 0 and pause. The tool serializes operators
on `operator.lock`, verifies the generation and digest, then persists
`draining: true` at the current generation. New admissions stop before
the tool waits for existing operations to release the binding lock. Only
then does it publish the next generation and return the receipt.

Retain that receipt. A draining state is an incomplete pause. If interrupted
during drain, repeat the pause with the same expected generation. A resume
cannot reopen an incomplete pause. Inspect the file before retrying any
uncertain outcome and never edit the gate by hand. Verify both cores use the
binding and test both registration paths with controlled messages before
trusting the hold.

Keep authenticated provider journaling active. Record both queue inventories
and event cursors independently, compare all pending IDs against retained
events and receipts, and reconcile gaps before the shortest retention limit.
Drain the native session and outstanding sends and fence other write paths
separately. A successful pause does not attest that either core is running
or that both have the interlock enabled.

For rollback, first freeze and drain the replacement, reconcile outstanding
effects and ensure that processing all remaining upstream messages is safe.
Use the same command with the current generation and `resume`. Verify each
route on the next queue read and confirm exactly one delivery receipt.
