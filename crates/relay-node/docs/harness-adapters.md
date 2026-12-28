# Adding a harness to Relay

A host can link an independently maintained Rust crate for discovery, communication and lifecycle control. A separate process can also supply status to a stock build that includes this feature. Choose the linked path when Relay must be able to act on a session.

## Linked adapter

See [Foo's crate](../examples/foo-adapter), [host](../examples/foo-adapter/src/main.rs) and [offline routing test](../examples/foo-adapter/tests/routing.rs). Foo uses an in-memory mailbox in place of a vendor SDK.

1. Depend on the same revision of `agent-relay-node` in the host and adapter. The example uses a relative path. In separate repositories use the same Git URL, revision and package in both manifests. Two copies of the core have separate registries. The host also depends on the adapter crate.
2. Export an `Extension::new(name, label, factory, &sessions)` constant. Pick a unique lowercase ASCII name of up to 32 bytes starting with a letter, followed by letters, digits or hyphens. Built-in IDs, route names and the report namespace are reserved. The host installs the complete list once at process startup, before building any registries, settings or stores.

```rust
use agent_relay_node::relay::{daemon, harness::extension};
extension::install(&[foo_adapter::FOO]).expect("install adapters");
daemon::serve(options).expect("serve Relay");
```

3. The factory receives the local `HarnessContext` and registered descriptor. Return a `HarnessAdapter` that returns that descriptor, detects installation and supplies a `SpawnFacet` if supported. Implement launch, observation, liveness and stop. Use the supplied descriptor ID's `target(native_id)` to build a target and `native_id(&target)` to check it. Use IDs of 1–128 ASCII letters, digits, dots, underscores or hyphens, excluding `.` and `..`. Persist a stable native ID across restarts. Reinstall the same extensions on every startup. The wire target is `{"kind":"external","id":"foo:abc"}`. Registration in the host makes `spawn:foo` resolvable by the local action parser. Workspace authorization and server support for that action remain separate.
4. Implement the companion `SessionFacet`. `discover` returns only your own current sessions. `None` means unavailable and an empty list means ended. Supply a `MessagingRegistry` of existing `MessagingHarness` implementations for supported delivery modes, ordered most specific first. Recheck identity and consent on delivery. Unsupported routes should refuse. Discovery and explicit lookup alone grant no caller, registration or native input authority.
5. Batch fresh `work` observations for the requested targets. Use `Harness` as the evidence source. Implement `activity` separately for optional shared task information. Never infer work from reachability or an unverified history row. `pending` is an in-memory lookup only. Keep it bounded and never acquire a lock that could re-enter Relay. The core recomputes approval before input before observed work. It retains freshness, revision and incarnation handling.
6. For optional permission replies implement `permission_open` and `decide_permission`. Scope each unpredictable, 16-hex-digit reference to one live session incarnation. Expire, atomically consume and revalidate it in the adapter. Relay handles only an exact approve/deny direct message from the verified machine owner to a matching, active Relay spawn. The adapter owns prompting, reference delivery and provider-side execution. Foo demonstrates pending state only. The example grants no permissions.

Rebuild the host to add or upgrade linked code. A stock binary does not load native libraries. Linked code is trusted and shares the host process, filesystem authority and memory. Namespace checks prevent accidental cross-routing and are not a security sandbox. The static session facet should use the supplied local context and scope its caches appropriately. Foo assumes a single core per host.

## Status reports for a stock build

Use this for read-only presentation when the user cannot rebuild a host. Set `AGENT_RELAY_STATUS_REPORTS=foo,bar` in the core's launch environment, then start that core. The allowlist is read at startup. The producer atomically replaces `<app_data_dir>/status-reports/foo.json` with a complete UTF-8 snapshot. The data directory is the one resolved by the serving core, including any `--app-data-dir` override. Keep the directory private to that user. No executable path, token or plugin loader is involved.

```json
{"version":1,"observed_at_ms":1790683200000,"sessions":[{"id":"abc","title":"Example project","state":"in_progress"}]}
```

Replace the timestamp with the current Unix time in milliseconds **only after verifying the reported sessions**. Refresh before the 30-second TTL, for example every ten seconds. Send an empty sessions array to clear the list on the next poll. Relay reads at most 32 configured names, 128 KiB per regular file and 128 rows per report. The default is disabled. A malformed file, duplicate ID, unknown field, future timestamp, older report or expired sample contributes no rows for that provider. Reading an unchanged file does not renew the producer timestamp. Names and IDs follow the linked constraints. Titles are nonempty, at most 512 UTF-8 bytes, with no control characters. States follow [the core contract](relay-core.md#state-and-events).

Reported IDs use `report:foo:abc`. Relay sets `live=false`, accepts no directory, and never uses a report as delivery, ownership, registration, approval or spawn evidence. The producer's liveness and work claims are self-reported. A pending approval here is informational. This channel is useful to a status display even when no adapter is linked. The older Swift bridge decodes unfamiliar kinds via its unknown-value case. Clients with exhaustive source-level matches on the Rust or generated Swift enums must account for the additive external variant when recompiling.

## Why the registration changed

The previous `Registry::new` composed objects for known IDs, while descriptor lookup, wire decoding and persisted settings used only the built-in list. `RemoteSessions` and the ordered messaging registry also needed an existing session kind. Merely implementing a public trait could not establish a new routable identity. The linked path now extends those same lookup and dispatch mechanisms. It follows the provider-owned registration pattern used by RelayHistory for intake, while keeping live process and delivery policy in Relay. Existing vendor transports, proof checks and credential handling remain in their specialized modules. See [the session facet](../src/relay/harness/sessions.rs), [Claude](../src/relay/harness/claude/sessions.rs) and [Codex](../src/relay/harness/codex/sessions.rs).
