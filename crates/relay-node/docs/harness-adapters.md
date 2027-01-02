# Runtime adapters in Relay

A harness ID still identifies the product for spawn settings and recovery. A session keeps its existing wire target (kind and native ID) when its owner changes. A runtime identifies the environment handling a particular operation. Never persist it as the session's identity.

## Built-in capabilities

[The built-in registry](../src/relay/harness.rs) registers each session catalog with an optional spawn factory. Only products with a factory appear in spawn settings and recovery. [Runtime](../src/relay/harness/runtime.rs) groups a messaging transport factory, a typed work mapper, an optional managed approval channel and optional live navigation. Each catalog batches discovery and evidence collection across runtimes sharing a store. The core owns target scoping, freshness, request precedence and authorization. Only a matching active spawn can grant control of managed requests. Native mobile tickets use their existing process-bound checks.

| Runtime | Messages | Work evidence | Managed approvals | Live navigation |
| --- | --- | --- | --- | --- |
| claude-terminal | Peer inbox | Local registry | No | Interactive process and TTY |
| claude-desktop-local | Peer inbox | Local registry | No | Claude Desktop only, with an exact metadata match |
| claude-spawned | Native channel or authorized peer inbox | Local registry and spawn observations | Claude control requests | Separate explicit handover |
| claude-cloud | Cloud transport | No local sample | No | Unavailable |
| codex-terminal | Codex router | Held thread and rollout | No | Interactive process and TTY |
| codex-desktop | Codex router | Held thread and rollout | No | Verified app owner and thread link |
| codex-spawned | Managed Codex router | Held thread and rollout or spawn observations | App-server requests | Requires an independently verified navigable owner |
| codex | Shared Codex router | Live thread evidence and rollout | No | Unavailable |

An open Codex turn means `in_progress` and can include an unseen wait. Pending request evidence can distinguish approval from input. A displayed wait never authorizes a reply. Cloud discovery, a fallback transport, a title and a recent database row are insufficient evidence for focus.

### Runtimes selected by session kind

[Local adapters](../src/relay/local/adapters.rs) reuse the existing discovery and transport implementations. For each row the wire kind selects exactly one runtime. Multiple kinds can share discovery. For example, one Pi catalog scans both extension configurations, but an OMP registration cannot deliver to Pi, even when the native IDs match.

| Runtime ID | Existing wake route | Queue next message | Product spawn ID |
| --- | --- | --- | --- |
| grok | Managed ACP | Yes | grok |
| grok-open | Pinned ACP binding | Yes | — |
| opencode | Managed server | Yes | opencode |
| opencode-open | Plugin socket | Yes | — |
| muse-open | Peer-framed courier | Yes | muse |
| devin | Inbox hooks or remote fallback | No | devin |
| droid | Persistent JSON-RPC session | Yes | droid |
| cursor-cli | Cursor CLI or editor hooks | No | — |
| copilot | Registered chat hooks | No | — |
| antigravity | Registered conversation hooks | No | agy |
| aside | `aside session queue`, behind the running turn | Yes | — |
| pi | Pi extension inbox | Yes | — |
| omp | Oh My Pi extension inbox | Yes | — |
| openclaw | Enabled loopback gateway, per sender | Yes | — |
| hermes | Enabled loopback gateway, per sender | Yes | — |

Spawn IDs identify the existing product launchers. They confer no control over independently opened sessions. The [hook and extension](../src/relay/local/messaging/sessions.rs) and [managed and gateway](../src/relay/local/messaging/managed.rs) handlers still enforce delivery prerequisites. A hook that can drain during a turn cannot promise next-turn queueing. None of these 15 routes offers a direct interrupt, pre-tool steering or native scheduled delivery. The daemon scheduler remains separate.

### Live evidence in kind-based catalogs

| Runtime | Source of work evidence | Existing-session navigation |
| --- | --- | --- |
| grok-open | Unique Grok TUI owner, opening time and dated turn events | Verified TUI and TTY only |
| grok | Verified managed binding, leader process and dated events in that leader's store | Unavailable for headless leaders |
| opencode | Authenticated server status, matched by session ID, with V2 active-map translation | Unavailable |
| opencode-open | One proven plugin process per session, with explicit V1 status or dated V2 events | Unavailable because one process can hold multiple chats |
| pi, omp | Private heartbeats matched to each extension's open file, instance, harness and session | Unique holder and TTY only |
| muse-open | Dated run events in the current TUI or Paseo store, matched by stream and run | Unique registry TUI and TTY only |
| cursor-cli | Verified CLI or editor hook with the conversation's current generation | Single CLI store and TTY only |
| devin | Local hooks under a Devin process holding exactly one verified session lock | Single CLI terminal, including an ACP child with a verified Devin parent on the same TTY |
| copilot | Hook-registered VS Code or Copilot app session with a unique native holder and a dated turn journal | Unavailable |
| antigravity | Verified desktop or CLI invocation and stop hooks for a classified conversation | Interactive CLI with one held conversation and a TTY only |
| aside | The chat's newest turn in the signed daemon's own state, read while that daemon runs | Unavailable |

[Grok](../src/relay/local/adapters/grok_status.rs) maps explicit permission requests and the permission-prompt phase to `waiting_for_approval`. Resolution and other recognized turn activity map to `in_progress`, and a turn end maps to `idle`. An event must belong to the current session incarnation. The file modification time is used only for an undated final event. Permission visibility grants no ability to answer.

[OpenCode](../src/relay/local/adapters/opencode_status.rs) requires an explicit matching entry. The bundled plugin (version 9) adds a read-only `GET /session/observed-status` on its existing private socket. The delivery route's default idle value and pending outbound prompts are excluded. A missing row or unsupported plugin gives no observation. The [Pi and OMP extension](../src/relay/pi/agent-relay.mjs) (version 5) checks `isIdle()` in the existing pump and publishes a private `work.json` on changes and every five seconds. Older running extensions continue to deliver messages without publishing work. Updated extension code must be loaded in a session before it can report.

[Muse](../src/relay/local/adapters/muse_status.rs) uses the last 128 KiB of the current session log. A run must have a visible start in the owner's lifetime. The parent stream and matching run ID control completion. Child streams, bookkeeping and old terminals cannot end a newer run. [Copilot](../src/relay/local/adapters/copilot_status.rs) reuses the stop journal's bounded 64 KiB read and the delivery receipt's final-answer test. A tool turn ending by itself gives no idle signal. A matching final answer and turn end yield idle. Abort and session errors can report interruption or failure. Copilot CLI has no route here. Missing turn boundaries or unsupported journal versions can leave status unknown.

[Hook-backed adapters](../src/relay/local/adapters/lifecycle.rs) date events at the hook process start. A poll of the same helper cannot renew a sample. The existing Cursor turn and Antigravity conversation records have an optional local activity field. Devin's production hook saves one private record per local ID under `<Devin data>/relay/activity/<id>.json`. Only the session ID, process identity, helper start, observation time and phase are stored. Legacy records without activity remain usable for delivery. Existing hooks must run the updated helper before these signals become available.

* Cursor uses a proven prompt hook or post-tool event and a completed stop for the same generation. Generations without a prompt hook can have incomplete coverage.
* Devin reports prompt submission, post-tool activity and stop. Cloud-only sessions, shared lock holders and legacy development hooks provide no such evidence.
* Antigravity uses pre/post invocation and a normal `NO_TOOL_CALL` stop. Presence alone and a shared language server supply no turn state. A stop handing off a continuation cannot prove idle.

These five integrations have no native approval channel or reliable approval-wait signal here. An observed open turn is `in_progress` and may include an unseen wait. Missing hooks, long quiet turns and expired observations revert to unknown in the absence of another fresh source. The same 30-second lifetime applies to event and hook evidence. Terminal plans require a unique current owner and a verified device. There is no desktop chat selector, Paseo focus or generic app activation fallback.

[Shared question escalation](../src/relay/question.rs) exposes only `work_status.has_pending_question: true` for open, unexpired questions belonging to the exact registration. A hook can continue after escalation. Only a confirmed native wait overrides work. Managed OpenCode confirmations use its existing question poll and expire independently of the inbox deadline. No new question or permission route is enabled. [Question coverage](../src/relay/question/coverage.rs) remains platform-specific.

[Aside](../src/relay/local/adapters/aside_status.rs) reads whether the chat's newest turn is still open, and dates the sample when it reads. A chat with no turn is idle. A closed Aside, unreadable state and a chat a person cannot put on the relay give no observation, because the status a closed Aside leaves behind is not evidence. Aside has no approval or question signal here.

Droid, OpenClaw and Hermes retain their existing discovery and delivery paths. [Spawn reconciliation](../src/relay/spawn/reconcile.rs) can supply fallback work from fresh process and work observations for a running registration before takeover. Generic working maps to `in_progress` and an unspecified wait maps to `unknown`. This does not change which sessions appear in discovery.

### Adding a built-in

Register one catalog per discovery domain in `BUILTINS`. Preserve the independent spawn, discovery, display and messaging orders. For kinds with a single transport use `KindSessions` and `Runtime::transport`. Supply `KindEvidence` for batched observations and optional owner verification, then enable only the supported operations with `observing` and `terminal`. For evidence-dependent selection or additional capabilities, implement a typed catalog like [Claude](../src/relay/harness/claude/runtimes.rs) or [Codex](../src/relay/harness/codex/runtimes.rs). Keep shared stores and transports shared. Preserve unavailable discovery (`None`) separately from a successful empty scan. Test conflicting owners, stale evidence, same-ID targets and unsupported capabilities. This internal interface has no external loading contract.

## A session's surfaces in its harness

`sessions.surfaces` with `{"source","session_id"}` returns the surfaces where a session can be reached in its own harness (its running window, the desktop app, the terminal, the web), so an app can draw "Go to session", "Resume in Claude", "Resume in Codex" or "Resume in the terminal" for every session, and say why a surface is unavailable instead of hiding it. It is read-only, and the native app acts.

Each harness answers through its surface facet (`harness::surface::SurfaceFacet`). The facet lives in the harness's own module under [`harness/surface/`](../src/relay/harness/surface.rs) (`surface::codex`, `surface::claude`), is built on the computer's `HarnessContext` like the adapter, and is named on the harness's `BUILTINS` line with `Registration::surface`. Given what discovery knows of the session (`SurfaceSession`: target, folder, whether it runs, holder, host), the facet returns a `SurfacePlan` of plain data. It reads the harness's own files and databases, but never focuses a window, opens a link or starts a command:

* `app`: a deep link into the harness's desktop app;
* `terminal`: the resume command, as `argv` (the executable's absolute path first), working folder and only the variables that pick the harness's home and store (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `CODEX_SQLITE_HOME`, `GROK_HOME`, OpenCode's `XDG_DATA_HOME`);
* `web`: the page of a cloud session.

Each is `None` when the harness has no such surface, or a `Route` that is available or refused with a reason. The core adds the rest without naming a harness. A `focus` surface comes from the focus plan of a running session. It refuses `terminal` with `not_installed` when the adapter's `detect()`, as spawning reports it, reads `Installed::No`; `Installed::Unusable` describes limits on headless spawning, which a person's own terminal does not have. A session its harness places elsewhere (`remote`) reports `running: null`. Labels come from the `Descriptor` (`Resume in Codex`). A catalog that keeps nothing to resume names a static facet instead, such as `surface::NoResume` for Hermes and OpenClaw. Linked extensions have no surface facet yet.

| Harness | App link | Terminal | Refuses |
|---|---|---|---|
| Claude (verified on Claude.app 5.1231.2, CLI 2.1.321) | `claude://code/continue?session=<local id>` for an unarchived Claude.app record, else `claude://resume?session=<uuid>` | `claude --resume <uuid>` in the session's folder (discovery's, else its transcript's `cwd`), with `CLAUDE_CONFIG_DIR` naming the login that holds the transcript unless it is `~/.claude` | `in_use` while a process holds it, `ended` without a transcript, `remote` with the claude.ai page for a web session, `no_resume` for a Claude app chat |
| Codex (verified on desktop 26.1103.60933, CLI 0.167.0) | `codex://threads/<uuid>`, for a thread in the default home only (the app reads no other) | `codex resume <uuid>` with `CODEX_HOME` set to the shared home holding it and `CODEX_SQLITE_HOME` to its catalog's folder | `in_use` while it runs or a Codex process in its home holds it (a writer lock or `resume <uuid>`), `ended` when archived or deleted, `unknown` when no catalog can be read or the thread is unarchived in more than one home; the app link is `no_resume` for a thread in another home |
| OpenCode (verified on 2.2.6) | none | `opencode -s <id>` in its folder, only once its database confirms a top-level, unarchived session (`-s` creates a missing one), with the `XDG_DATA_HOME` of the database Relay checked | `in_use`, also while a TUI started before the plugin holds it, `ended`, `no_resume` for a subagent session, `unknown` without the database |
| Grok (no version verified) | none | `grok --resume <uuid>` in its folder (discovery's, else the one its saved summary names), only when Grok's store holds its `summary.json`, with `GROK_HOME` unless it is `~/.grok` | `in_use`, `no_resume` for a subagent session, `ended`, `unknown` without a folder |
| Devin | none | none | `remote` for Devin Cloud, `no_resume` locally |
| Hermes, OpenClaw | none | none | `no_resume` |

Capy, Cursor Cloud and Replicas sessions read `remote`. A session this computer does not hold, which the workspace roster places on another desktop, reads `other_computer`, with that computer named in `detail` when the roster has its name. A session nothing resolves falls back to `unknown`; one its harness still knows, such as an archived Codex thread, reads what the harness says (`ended`). Recheck at click time: a link or command is a point-in-time hint, and a session may have started running since.

### Focusing its window

The `focus` surface of a running session has the process in `focus`, looked up again for each request. It is a plan only.

* Without a `url`, `pid` and `process_start` (the kernel start time) identify the process in a terminal. The optional `tty` is the observed terminal device. A native client must revalidate the binding and require a unique tab or pane before focusing.
* With a `url`, the link brings the session forward in its app. Dispatch alone cannot confirm the app selected the session.
* A `focus` surface that is not available means no verified route to the session's window exists. Whether it runs is the answer's own `running`, which is `null` when that is unknown.

Ask again at click time. Refuse changes in the target, runtime, process or location. Never use a focus failure to trigger a resume, spawn or takeover. This operation is independent of Relay App's existing `sessions.open_plan` extension. The native UI still owns execution.

`sessions.navigation` with `{"target":<target from sessions.list>}` returns the same plan alone, as `action` (`focus_terminal`, `open_link` or `unavailable`). `sessions.surfaces` supersedes it; it stays for released clients.

## Existing external mechanisms

The earlier linked example and optional reports are retained for compatibility. Extending or distributing third-party plugins is deferred. Neither mechanism grants access to built-in navigation.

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
   Implement `facts` and `details` when the provider records them: the links, model, start time and parent session of a `sessions.list` row, and the to-do list and permissions `sessions.details` asks for. Leave out what the records do not say; git is read for every harness by the core.
6. For optional permission replies implement `permission_open` and `decide_permission`. Scope each unpredictable, 16-hex-digit reference to one live session incarnation. Expire, atomically consume and revalidate it in the adapter. Relay handles only an exact approve/deny direct message from the verified machine owner to a matching, active Relay spawn. The adapter owns prompting, reference delivery and provider-side execution. Foo demonstrates pending state only. The example grants no permissions.

Hosts with linked adapters use a separate registration and settings file, `injectable-agents.linked.json`, in the app data directory. Stock Relay keeps `injectable-agents.json`, including when status reports are enabled. Older binaries cannot decode external registrations. Switching hosts leaves each store intact and does not transfer credentials, settings or agents. Use a dedicated data directory and socket for the linked host to isolate its other state as well.

Rebuild the host to add or upgrade linked code. A stock binary does not load native libraries. Linked code is trusted and shares the host process, filesystem authority and memory. Namespace checks prevent accidental cross-routing and are not a security sandbox. The static session facet should use the supplied local context and scope its caches appropriately. Foo assumes a single core per host.

## Status reports for a stock build

Use this for read-only presentation when the user cannot rebuild a host. Set `AGENT_RELAY_STATUS_REPORTS=foo,bar` in the core's launch environment, then start that core. The allowlist is read at startup. The producer atomically replaces `<app_data_dir>/status-reports/foo.json` with a complete UTF-8 snapshot. The data directory is the one resolved by the serving core, including any `--app-data-dir` override. Keep the directory private to that user. No executable path, token or plugin loader is involved.

```json
{"version":1,"observed_at_ms":1790683200000,"sessions":[{"id":"abc","title":"Example project","state":"in_progress"}]}
```

Replace the timestamp with the current Unix time in milliseconds **only after verifying the reported sessions**. Refresh before the 30-second TTL, for example every ten seconds. Send an empty sessions array to clear the list on the next poll. Relay reads at most 32 configured names, 128 KiB per regular file and 128 rows per report. The default is disabled. A malformed file, duplicate ID, unknown field, future timestamp, older report or expired sample contributes no rows for that provider. Reading an unchanged file does not renew the producer timestamp. Names and IDs follow the linked constraints. Titles are nonempty, at most 512 UTF-8 bytes, with no control characters. States follow [the core contract](relay-core.md#state-and-events).

Reported IDs use `report:foo:abc`. Relay sets `running=false` and `live=false`, accepts no directory, and never uses a report as delivery, ownership, registration, approval or spawn evidence. The producer's liveness and work claims are self-reported. A pending approval here is informational. This channel is useful to a status display even when no adapter is linked. The older Swift bridge decodes unfamiliar kinds via its unknown-value case. Clients with exhaustive source-level matches on the Rust or generated Swift enums must account for the additive external variant when recompiling.

## Why the registration changed

The previous `Registry::new` composed objects for known IDs, while descriptor lookup, wire decoding and persisted settings used only the built-in list. `RemoteSessions` and the ordered messaging registry also needed an existing session kind. Merely implementing a public trait could not establish a new routable identity. The linked path now extends those same lookup and dispatch mechanisms. It follows the provider-owned registration pattern used by RelayHistory for intake, while keeping live process and delivery policy in Relay. Existing vendor transports, proof checks and credential handling remain in their specialized modules. See [the session facet](../src/relay/harness/sessions.rs), [Claude](../src/relay/harness/claude/sessions.rs) and [Codex](../src/relay/harness/codex/sessions.rs).
