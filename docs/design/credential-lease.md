# Credential leases (`credential_lease`)

Worker agents on a computer running Agent Relay can ask for a short-lived,
scoped provider credential (GCP, Cloudflare, Azure, PostHog) instead of
keeping a static key on disk. This document covers the node side
(relay#2536) and the wire contract it shares with the brokers in
relay-control#676 and cloud#7285.

## Who does what

| Piece                         | Where                                                      | Job                                                                                                                                               |
| ----------------------------- | ---------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `agent-relay-node auth lease` | `crates/relay-node/src/cli/auth.rs`                        | The session's command. It prints the credential to standard output only.                                                                          |
| Session socket routes         | `crates/relay-node/src/relay/outbound/credential_lease.rs` | `POST /credentials/lease`, `/credentials/list`, `/credentials/revoke`, each run as the calling session's own agent.                               |
| Lease client and cache        | `crates/relay-node/src/relay/credential_lease.rs`          | Calls the broker, checks its answer and holds leases in memory.                                                                                   |
| Broker                        | Cloud, or a self-hosted Control                            | Applies the `credential_lease` policy, asks the owner (Tier O) when the policy says so, mints through a provider adapter, keeps the audit ledger. |

The sandbox credential proxy (Phase 3) is out of scope.

## Session flow

```sh
eval "$(agent-relay-node auth lease --provider gcp --scope prod:readonly)"
```

1. The CLI sends `POST /credentials/lease {"target":"gcp:prod:readonly","ttl_seconds":900}`
   to the session socket. The core finds the calling session from the
   kernel's peer PID and UID. A session can never name another agent or
   machine.
2. If this agent already holds a lease for that target with more than a
   fifth of its life left (and at least 30 seconds), the core returns it
   without calling the broker.
3. Otherwise the core calls the broker as the agent (see the request below).
4. If the broker says `issued`, the CLI prints `export NAME='value'` lines
   and exits 0. If it says `approval_required` or `pending`, standard output
   stays empty, the approval link and the retry command go to standard
   error, and the exit status is 3. Run the command again with
   `--approval-ref <ref>` once the owner approves. For `denied` or
   `unavailable` the CLI prints the reason code and exits 1.

`--refresh` asks the core to keep a lease fresh while it runs. It works only
for leases the broker marks `refreshable` (issued under a pre-approved rule,
with no owner approval). A background sweep, every 15 seconds while any
lease is held, mints such a lease again near expiry and drops expired ones.

`--list` shows what the session holds and what the broker lists, with no
credentials. `--revoke <lease_id>` drops the lease from memory first, then
revokes it at the broker.

## Secret handling

- Credentials live only in the core's process memory, keyed by
  `(agent id, target)`. They are never written to the store, files, logs or
  diagnostics. Diagnostics name the lease id, target, agent id and expiry,
  nothing more.
- Each held value is in `zeroize::Zeroizing` and zeroed when its lease is
  dropped: on expiry, revoke, replacement, a sign-in change, or core stop
  (`Core::stop` clears the cache, and so does the sweep when it sees
  shutdown).
- A held lease is bound to the account and sign-in generation that issued
  it. After a sign-out, an account change or a new sign-in, it is dropped
  instead of being handed out.
- The CLI zeroes the raw socket answer, its read buffer and every string of
  the decoded answer once it has printed.
- Zeroing is best effort on the response path. The broker's HTTP body and
  the JSON the core writes to the session socket are ordinary buffers.
  They are freed when the request ends but not zeroed. The guarantee is
  that no copy is kept, written to disk or logged, and that the held copy
  is zeroed when it lapses.
- A credential may set only these exact variables, each a token or an
  account identifier. Adding one is a contract change.
  - gcp: `GOOGLE_OAUTH_ACCESS_TOKEN`, `CLOUDSDK_AUTH_ACCESS_TOKEN`,
    `GOOGLE_CLOUD_PROJECT`, `CLOUDSDK_CORE_PROJECT`
  - cloudflare: `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID`
  - azure: `AZURE_ACCESS_TOKEN`, `AZURE_TENANT_ID`,
    `AZURE_SUBSCRIPTION_ID`, `AZURE_CLIENT_ID`
  - posthog: `POSTHOG_PERSONAL_API_KEY`, `POSTHOG_PROJECT_ID`

  Values may not contain control characters, and a credential carries at
  most 16 variables. This means a broker answer can never set `PATH`,
  `LD_PRELOAD`, `CLOUDSDK_PYTHON`, a host, or any other variable that changes
  what runs or where a credential goes, through `eval`.

- None of the lease commands are in the Codex sandbox allowlist
  (`session_cli::ALLOWED_SUBCOMMANDS`). A relayed message cannot get a
  sandboxed session to lease a credential without a person allowing the
  command.

## Wire contract v1 (shared with relay-control#676 and cloud#7285)

Base: `<site>/cloud/api/v1`, the same API base the node already uses for
delegation redeem. Cloud and self-hosted Control serve the same paths.

### Target grammar

`provider:env:scope` has exactly three segments. Each segment is
`[a-z0-9][a-z0-9_-]{0,62}`. `provider` is one of `gcp`, `cloudflare`,
`azure`, `posthog`; adding a provider is a contract change. A requested
target never contains `*`. Rules and grants may use `*` for a whole segment.

Constraints live on rules and on delegation approval actions, not in the
target: `{"type":"machine","machine":"<node name>"}` and
`{"type":"max_ttl","seconds":N}`. Requested TTLs are 60–43200 seconds, with a
default of 900. The broker clamps the TTL to its rule's `max_ttl_seconds`.

### Caller authentication

Today the request carries `Authorization: Bearer <desktop sign-in session>`,
plus `agent_id` and `agent_token` (the agent's Relaycast token) in the body.
This is the same pattern delegation redeem uses. The node sends that body
only through `CloudAccess::request_for_account`, so it fails if the sign-in
changes mid-request. When workload access tokens (`relay_wat_*`,
relay-control#443) land, that token becomes the bearer and
`agent_id`/`agent_token` become optional. The node keeps this behind one
seam (`credential_lease::Caller`).

### Mint or redeem: `POST /workspaces/{ws}/credential-leases`

```json
{
  "agent_id": "…",
  "agent_token": "…",
  "machine": "<node name>",
  "target": "gcp:prod:readonly",
  "ttl_seconds": 900,
  "approval_ref": "apv_…"
}
```

`approval_ref` is sent only when redeeming after an owner approval. The
broker redeems it server-side against the action
`{class: "credential_lease", target, conditions: [machine, max_ttl]}`.

Answers:

```json
{"ok": true, "status": "issued",
 "lease": {"lease_id": "cl_…", "target": "gcp:prod:readonly", "machine": "…",
           "agent_id": "…", "issued_at": "<RFC 3339>", "expires_at": "<RFC 3339>",
           "ttl_seconds": 900, "refreshable": true, "approval_id": null},
 "credential": {"kind": "env", "env": {"GOOGLE_OAUTH_ACCESS_TOKEN": "…"}}}
{"ok": false, "status": "approval_required", "approval_ref": "apv_…",
 "approve_url": "https://…", "expires_at": "<RFC 3339>"}
{"ok": false, "status": "pending", "approval_ref": "apv_…"}
{"ok": false, "status": "denied", "reason": "no_matching_rule"}
```

Denial reason codes: `no_matching_rule`, `ttl_exceeds_max`,
`machine_mismatch`, `approval_denied`, `approval_expired`,
`approval_mismatch`, `provider_unavailable`, `unknown_provider`,
`invalid_target`. HTTP 4xx/5xx with `{"code": …}` is used only for malformed
requests, failed authentication (401) and outages (5xx).

The node rejects an `issued` answer for a different target, one that has
already expired, one that expires more than 12 hours out (plus one minute of
skew), and one whose credential fails the variable rules above. An
`approve_url` is passed on only if it parses as `https`, or as `http` whose
host is loopback, with no user information in the URL.

### List: `POST /workspaces/{ws}/credential-leases/list`

Body: the caller fields. Answer: `{"leases": [<lease object>, …]}`, metadata
only. It is a POST so the agent token never appears in a URL.

### Revoke: `POST /workspaces/{ws}/credential-leases/{lease_id}/revoke`

Body: the caller fields. Answer: `{"ok": true, "revoked_at": "<RFC 3339>"}`,
or `{"ok": false, "reason": "not_found" | "already_revoked"}`.

### Delegation

The action class is `credential_lease`, and the target is the
`provider:env:scope` string. It is not in `LEGACY_RULE_CLASSES`, so existing
grants never inherit it.
