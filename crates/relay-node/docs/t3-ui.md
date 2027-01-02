# T3 Code UI threads

A host enables this integration by implementing `harness::t3::T3CodeAccess` and calling `harness::t3::install(access)` before constructing its local plugins. Return the paired loopback MCP URL, bearer and an opaque sign-in ID; return `None` while disabled, disconnected or expired. The host owns authorization and credential storage. Change the sign-in ID on every new authorization. The core does not persist the bearer.

This adapter discovers existing user-created web/mobile threads in T3 Code 0.1.14 or later. It does not start threads, select models, change runtime modes, answer T3 approvals, or provide an authenticated outbound Relay identity to T3 tools. It publishes no spawn descriptor. Desktop settings and OAuth/keychain UI are separate host work.

The MCP server must expose `t3_environment_read`, `t3_project_list`, `t3_thread_list`, `t3_thread_read` and `t3_thread_send`. Connections use plain HTTP on loopback only, with redirects disabled. Each operation checks the server environment and delivery rechecks the exact thread, user/UI origin and archive state. Delivery queues with the Relay delivery ID as `clientRequestId`. A lost send receipt is in doubt and follows Relay's terminal settlement path, rather than being resent after reconnecting.

The ordinary session-sharing policy controls registration. Actual thread worktrees are resolved before directory exclusions. Correlated Claude and MCP routes preserve the existing address and share registration locks. An unavailable catalog or pairing defers a new potentially duplicate Claude registration. Confirmed archives release manual and automatic registrations; disconnection alone does not claim an archive. Native Windows T3 routes remain available independently of MCP pairing.

Roster hints are bound to the delivery's immutable Relay sender ID using either workspace or scoped relaygate credentials. T3 environment/thread locations are agent-supplied metadata and are explicitly labeled unverified in the prompt; they confer no T3 provenance or authority. Self-delivery is refused by immutable Relay identity. Agent peers are limited to 20 distinct messages per sender identity/receiving thread per ten minutes, so omitting or changing their claimed location cannot reset that budget. Owner DMs use the peer inbox without native owner authority. Admission is checked again after MCP preflight, so newly active organization holds or expired delegate verdicts prevent submission.

The peer cap is a terminal loop breaker, not a throughput queue: excess agent-peer messages receive failed receipts, including a large backlog drained at once. Roster-verified human senders bypass it. T3 channel posts use the same per-message sender and final-admission checks instead of coalesced batches; each post may wake the thread once. On a roster outage, the authenticated queue still supplies the immutable Relay sender ID: location hints are omitted and the agent-peer cap applies conservatively, without blocking later messages to fetch optional metadata.

The receipt guarantee covers normal redelivery and observed lost responses. It does not provide exactly-once delivery across a core crash between T3 accepting a send and Relay persisting the receipt; reauthorizing T3 in that window can admit a duplicate because T3 deduplicates per sign-in. A durable cross-sign-in outbox and receipt recovery are follow-up work.

## Validation

The normal unit tests use a real loopback HTTP MCP fixture and a local Relaycast fixture. They cover discovery, registration, existing-address preservation, sharing policy, positive archive reconciliation, replay deduplication, sender limits, loopback/version/tool gates, SSE replies and authentication backoff.

An ignored acceptance test can additionally use a real, disposable T3 server. Create a test thread through T3's UI or its native client API, keeping `approval-required` mode, and authorize a local MCP client through T3's OAuth flow. Store this JSON in a private temporary file, substituting the actual values locally:

```json
{"mcp_url":"http://127.0.0.1:3773/mcp","token":"REDACTED","sign_in":"unique-authorization-id","target":"environment-id/thread-id"}
```

Set `RELAY_T3_LIVE_CREDENTIAL_FILE` to that file's path and run from this crate:

```sh
cargo test --lib live_t3_ui_inbound_delivery -- --ignored --nocapture
```

On Linux, use the test runner documented in `scripts/ci-test.sh` to remove Cargo-injected certificate overrides at the executable boundary. The live test uses the real Relay core and real T3 server with a local Relaycast fixture. It discovers and manually registers the thread, delivers a marked DM twice, and verifies that T3's transcript contains exactly one marked message with UI origin and runtime mode preserved. It does not prove production Relaycast connectivity or a model-generated reply. Revoke the disposable credentials and stop the isolated server after the proof; never upload the credential file.
