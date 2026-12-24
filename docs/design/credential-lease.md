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
   `--approval-ref <approval id>` once the owner approves. For `denied` or
   `unavailable` the CLI prints the reason code and exits 1.

`--refresh` asks the core to keep a lease fresh while it runs. It works only
for leases issued without an owner approval (`approval_id: null`, under a
pre-approved rule or grant), or that the broker marks `refreshable`. A background sweep, every 15 seconds while any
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

## Wire contract v1

The reference is Cloud's `packages/web/lib/credential-leases/contract.ts`
(cloud#7286, for cloud#7285). relay-control#680 (for relay-control#676) is
converging on it. Where Control still differs, the node reads both answer
shapes (see "Differences still open" below).

Base: `<site>/cloud/api/v1`, the same API base the node already uses for
delegation redeem.

### Target grammar

`provider:env:scope` has exactly three segments. Each segment is
`[a-z0-9][a-z0-9_-]{0,62}`. `provider` is one of `gcp`, `cloudflare`,
`azure`, `posthog`; adding a provider is a contract change. A requested
target never contains `*`. Rules and grants may use `*` for a whole segment.

The machine and the lifetime are not part of the target. The broker binds
both on its side: the machine is the one the caller's proven address is on,
and the lifetime is the request's, recorded with any owner approval request
and enforced when it is redeemed. TTLs are 60–3600 seconds (the v1 cap),
default 900. The broker may clamp the TTL further to its rule's limit.

### Caller authentication

Today the request carries `Authorization: Bearer <desktop sign-in session>`,
plus `agent_id` and `agent_token` (the agent's Relaycast token) in the body.
This is the same pattern delegation redeem uses. The node sends that body
only through `CloudAccess::request_for_account`, pinned to one sign-in
snapshot. When workload access tokens (`relay_wat_*`, relay-control#443)
land, that token becomes the bearer and the broker refuses the body fields.
The node keeps this behind one seam (`credential_lease::Caller`).

### Mint or redeem: `POST /workspaces/{ws}/credential-leases`

```json
{
  "v": 1,
  "agent_id": "…",
  "agent_token": "…",
  "target": "gcp:prod:readonly",
  "ttl_seconds": 900,
  "machine_id": "<node name>",
  "approval_ref": "apv_…"
}
```

The schema is strict: no other fields. `machine_id` is advisory; the broker
uses the proven address host and refuses a mismatch (`wrong_machine`). The
node derives it the same way from the session's own address: the host,
lowercased, with a trailing `-<15–20 digits>` registration id dropped.
`approval_ref` is sent only on the retry after an owner approval.

Answers:

- `201` issued. The credential appears only here, never in a list or log.

  ```json
  {
    "v": 1,
    "status": "issued",
    "lease": {
      "lease_id": "cls_…",
      "target": "gcp:prod:readonly",
      "provider": "gcp",
      "env": "prod",
      "scope": "readonly",
      "agent_id": "…",
      "machine_id": "…",
      "approval_id": null,
      "issued_at": "…",
      "expires_at": "…",
      "revoked_at": null,
      "state": "active"
    },
    "credential": {
      "kind": "access_token",
      "token": "…",
      "expires_at": "…",
      "env": { "CLOUDSDK_AUTH_ACCESS_TOKEN": "…" }
    }
  }
  ```

  The node uses only `credential.env`, whatever the `kind`. A lease with
  `approval_id: null` was issued without an owner approval, so the node may
  mint it again near expiry when the session asked for `--refresh`.

- `202` `{"v": 1, "status": "approval_required", "approval_request_id": "apq_…", "approve_url": "https://…", "expires_at": "…"}`.
  The CLI shows the link and exits 3. The socket answer carries
  `approval_request_id`, plus `approval_ref` only when the broker returned
  an approval's own id (`apv_…`). An `apq_…` request id is not presented as
  redeemable: once the owner approves, retry with `--approval-ref` and the
  approval's `apv_` id. Control also resolves `--approval-ref apq_…` itself.
  A `pending` answer names its ids the same way.
- `403` (or `400` for `invalid_target`) `{"v": 1, "status": "denied", "reason": …}`.
  Reasons: `not_enabled`, `not_delegate`, `out_of_scope`, `wrong_machine`,
  `ttl_exceeded`, `tier_o_required`, `no_approval`, `expired`, `revoked`,
  `consumed`, `wrong_environment`, `invalid_target`, `not_pending`.
- `501`/`502`/`429`/`503` `{"v": 1, "status": "unavailable", "reason": …, "approval_consumed"?: true}`.
  Reasons: `provider_not_configured`, `provider_error`,
  `too_many_requests`, `unavailable`. With `approval_consumed`, the
  approval was spent before the provider failed, so a retry needs a new one.

The node passes reason codes through as they are, only if they are plain
codes. It rejects an `issued` answer for a different target, one that has
already expired, one that expires more than an hour out (plus one minute of
skew), and one whose `env` fails the variable rules above. An `approve_url`
is passed on only if it parses as `https`, or as `http` whose host is
loopback, with no user information in the URL.

### List: `POST /workspaces/{ws}/credential-leases/list`

Body: `{"v": 1, "agent_id", "agent_token"}`. Answer: `{"v": 1, "leases": [<lease>, …]}`,
metadata only. It is a POST because the node's broker seam carries the agent
token only in a body, never in a URL or a header.

### Revoke: `POST /workspaces/{ws}/credential-leases/{lease_id}/revoke`

Body: `{"v": 1, "agent_id", "agent_token"}`. Answer: `{"v": 1, "lease": {…}, "upstream_revoked": bool}`,
`404 not_found`, or `409 revoked`. The node treats 409 as revoked.

### Differences still open

The node reads both shapes for these. The brokers are converging:

|                         | Cloud (#7286)                        | Control (#680)                              |
| ----------------------- | ------------------------------------ | ------------------------------------------- |
| Mint path               | `…/credential-leases`                | `…/messaging/credential-leases`             |
| Answer wrapper          | bare v1 body                         | `{"data": {…}}`                             |
| Issued status           | 201                                  | 200                                         |
| 202 request id field    | `approval_request_id`                | `request_id`                                |
| `approval_ref` on retry | `apv_` only                          | `apq_` or `apv_`                            |
| List                    | `GET` with `x-relay-agent-*` headers | `POST …/list`                               |
| Revoke                  | `POST …/{lease_id}/revoke`           | `POST …/revoke` with `lease_id` in the body |
| Retry key               | `request_key`                        | `idempotency_key`                           |
| `v` field               | required                             | not yet                                     |
| TTL cap                 | 3600 s                               | 12 h                                        |

The node sends Cloud's request shape and paths. It reads either answer
wrapper, either request id field, 200 or 201, and either refusal shape.

### Delegation

The action class is `credential_lease`, and the target is the
`provider:env:scope` string. It is not in `LEGACY_RULE_CLASSES`, so existing
grants never inherit it. Cloud binds the machine and TTL by recording the
lease request intent when it opens the owner approval, and fails closed at
redeem. Control records them in `credential_lease_requests`. Neither uses
delegation condition types for them.
