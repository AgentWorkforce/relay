# Pausing two registrations on one Linux host

Use this only for two operator-managed Relay cores that address one native
session. Their names and targets must match. Each Relaycast origin and agent
ID pair must be distinct. Before enabling it, verify both binaries include
the guard and both service definitions retain the same configuration on
restart. Without the environment variable, core behavior is unchanged.

This interlock gates ordinary push and queue delivery, native retries,
automatic answers and local socket requests that use registration
authorization. Paused messages stay upstream, subject to the upstream
retention limit. No messages are replayed by the operator tool. The guard
does not stop the session, revoke credentials, or fence Connect, independent
cloud clients, existing provider jobs, registration changes or new processes.
It cannot prove exclusive ownership on its own.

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

Initialize once with generation 0 and pause. The tool waits for admitted
work to release the lock, compares the generation and digest, and atomically
persists the next state. Retain its returned receipt. On timeout or uncertain
outcome inspect the file and verify state before retrying. Never edit the gate
by hand. Confirm both running cores use the binding and test both registration
paths against a controlled message before trusting the hold.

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
