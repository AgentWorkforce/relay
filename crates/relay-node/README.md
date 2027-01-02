# Agent Relay node (`agent-relay-node`)

`crates/relay-node` is the Agent Relay **core**: the native Rust daemon that
discovers the coding-agent sessions running on a computer (Claude Code, Codex,
Devin, OpenCode, Grok, Pi, Cursor CLI, OpenClaw, Hermes, Muse, Aside, …), puts them
on the relay, and injects Relay messages into them through each harness's own
native route (hooks, app servers, plugins and sockets, not a PTY). It provides
messaging and native agent spawning. It builds one binary, `agent-relay-node`,
which runs as one long-lived process per user:

```sh
agent-relay-node serve [--socket PATH] [--app-data-dir PATH] [--headless]
```

`relay init` installs and runs it headless. The desktop apps (macOS,
Linux/Windows GTK and iPad, in the relay-desktop repository) are clients of the
daemon over its JSON bridge, and build their own binary on this crate's library
with what they add through its plugins.

- [`docs/relay-core.md`](docs/relay-core.md): the daemon, its bridge
  contract, delivery and the relay-send socket.
- [`docs/observe.md`](docs/observe.md): `agent-relay-node observe`, for tools
  that show sessions and what each is doing.

For a headless server joining the same Cloud workspace as Desktop, use the
[account-aware Linux service setup](../../docs/headless-server.md). The
standalone core has no account sign-in plugin: `serve --headless` alone does
not turn a CLI Cloud enrollment into a live Desktop spawn target.

## Codex in Orca terminals

Leave Orca's per-tab server enabled. After the first prompt, Relay can
identify the running Codex terminal by its thread lock and session file.
If the core cannot find a CLI with `codex queue`, it can use that tab's
verified Codex executable. Both processes must use the same Codex home
and SQLite directory. Start with Orca's **System default** account if
the core uses `~/.codex`. Extra accounts have separate homes.

To check idle delivery, send another session a DM from the tab. Have
that session reply to the exact sender address and ask for a short
acknowledgement. Leave the tab idle while Codex polls its queue. This
check covers local terminals. For Orca's separate native Chat server, see
[Codex in Orca on macOS and Windows](../../docs/harnesses/orca.md).

## Layout

This crate is its **own Cargo workspace** with its own `Cargo.lock`. It is not
a member of the repository's root workspace (the broker): the two pin
different `relaycast`, `nix` and `portable-pty` versions.

| Path                                | Owns                                                                                                                                                                     |
| ----------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `src/cli/`                          | The `agent-relay-node` command line: the node's commands and `connect …`                                                                                                 |
| `src/relay/`                        | The daemon (`serve`): workspace, Relaycast, delivery and injection per harness, harness setup (hooks/plugins), spawning, the bridge and its contract (`relay::contract`) |
| `src/bin/relay-contract-codegen.rs` | Generates the Swift bridge contract the apps consume                                                                                                                     |
| `contract/CoreContract.swift`       | The checked-in generated contract; CI fails on drift                                                                                                                     |
| `scripts/`                          | `generate-contract.sh`, `check-open-source.sh`                                                                                                                           |
| `tests/`                            | Integration tests, with in-process fakes of Cloud and Relaycast (`tests/support`)                                                                                        |

## What a build adds

The core runs with `daemon::Plugins`, each of which defaults to doing
nothing. A build such as relay-desktop's `desktop-core` adds:

| Seam                                       | What it is                                                                                                                              |
| ------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------- |
| `Plugins.account` (`AccountPlugin`)        | Sign-in and Cloud maintenance                                                                                                           |
| `Plugins.session_policy` (`SessionPolicy`) | Which sessions join the relay by themselves, may be asked to join, and publish their activity                                           |
| `Plugins.settings` (`SettingsExtension`)   | Extra settings, such as `history_retention_days`                                                                                        |
| `Plugins.extensions` (`MethodExtension`)   | Extra bridge methods                                                                                                                    |
| `Plugins.history_version`                  | The session-history library release `status.get` reports                                                                                |
| `PluginBuilder.session_sources`            | `session_sources::SessionSources`: remote sessions (Devin Cloud, Claude Code on the web) it lists and delivers into, and Hermes's homes |

Without them the core is the whole messaging runtime: `agent-relay-node serve`
(discovery, native delivery and injection into running sessions, harness
setup and hooks, Relaycast and the workspace, spawning, the bridge and its
contract), `call`, the harness hooks and `connect`. The account methods
answer `method_not_found`, and the core uses the workspace the `agent-relay`
CLI selects (`src/relay/workspace/cli.rs`), with no sign-in needed.

## Register the calling session

After the person authorizes joining, a native chat can use the exact probe and
session socket provided by its core:

```sh
agent-relay-node register --socket /path/to/relay.sock --name review-bot --description 'Reviews releases'
```

The core identifies the native chat from the connecting process, not a supplied
session ID. Its self-registration setting and ownership checks still apply.
`--mcp agent-relay-sessions` or `--mcp none` optionally declares whether that
chat has the hosted session tools. Registration takes no raw JSON or stdin.
Codex's generated allow rule permits this typed command only on the core's own
socket; generic `socket-request` remains outside those rules.

## Claude mobile continuation

On macOS and Linux, Claude Code terminal sessions can receive the verified owner's
mobile messages as native user turns through Relay's plugin. Agent SDK,
`claude --print` and pipe-driven sessions, including app-hosted chats, keep their
ordinary peer inbox instead: their host owns the input and interrupt lifecycle. Turning mobile continuation on does not
replace that inbox. A native submission refused after Stop or by a host limit
is reported without automatic replay; unknown outcomes are never resubmitted.
Native mobile continuation is unavailable on Windows.

## Explicit native consumption

Native input acceptance remains separate from verified consumption. For
owner-native Codex inputs accepted through the
[`delivery.settle_without_read.v1` protocol](https://github.com/AgentWorkforce/relaycast/blob/c1bcf455/docs/delivery-settlement-v1.md), on an
app-server proxy route with provider-confirmed command and turn metadata, the
trusted built-in helper's `read <ref> --socket <socket>` is an explicit client
action: it fetches the complete message, writes and flushes it, then acknowledges
that action separately. An ordinary GET, socket request, linked reply, generic
output, queue ACK, heartbeat or native turn acceptance cannot attest consumption.

Core captures the original native ingress's delivery, message, immutable recipient,
session/turn, account scope and text digest. The helper read must prove the same
session, exact command, trusted executable and process PID plus kernel start time. A later
provider-confirmed turn goes in `consume_turn_id`; the original accepted turn is
unchanged. A private authentication key held only in the running Core protects
the kept text and original ingress binding from changes; it is discarded when Core stops.
Older cached messages after a Core restart, stdio adapters, untrusted helpers and
missing provider turn metadata keep consumption unknown. Previously admitted durable
consumption events can still retry after restart.

Only after the helper acknowledges complete output does Core durably create one
stable consume evidence ID and observation time. The settlement loop sends it under
the original recipient credential after positive capability discovery and confirmation
of the original native settlement. It retries only that same evidence, never a native
injection or legacy ACK. A local `consume_queued` response is admission to that outbox;
the sender's Read state comes from the Engine's canonical snapshot after commit.
Consumption retries run alongside refusal and acceptance retries, so one slow
consumption backlog cannot suspend their next global pass. Each workspace's
writes remain serialized, and each consumption still waits for its own original
acceptance to be confirmed.
Terminal retry scans skip busy agent/workspace locks and retain pending outcomes
for a later pass, so lock contention cannot suspend unrelated workspace work.

Read bindings expire with the kept-message window. Admission is bounded to 1,000
records, with confirmed records eligible for eviction and unfinished/conflicting
evidence preserved. Saturation leaves new consumption unknown without blocking delivery.
Permanent local recipient removal, replacement or final alias release retires its
Read records without claiming consumption. Compact recipient/session retirement
keys merge monotonically, so stale writers cannot resurrect those records. A new
recipient ID or origin can admit new evidence; missing credentials or an offline session
alone never retire evidence. Unconfirmed evidence for live recipients still counts
toward the cap.
This source path needs separate qualification against an isolated actual Engine and
an owned disposable native session before an end-to-end or SLA claim.

## Build and test

```sh
cargo build --manifest-path crates/relay-node/Cargo.toml --locked
cargo build --manifest-path crates/relay-node/Cargo.toml --locked --release --bin agent-relay-node
# Tests read and write under HOME: use an empty one, keeping the toolchain
# (rustup and cargo) where it was installed under the real HOME.
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
HOME="$(mktemp -d)" cargo test --manifest-path crates/relay-node/Cargo.toml --locked
```

`.github/workflows/relay-node-ci.yml` builds and tests on Linux x64 and macOS
arm64, builds on Windows x64, checks the generated contract for drift and runs
`scripts/check-open-source.sh`.

### Releasing the CLI and node

`.github/workflows/publish.yml` versions the CLI and node together. It builds
`agent-relay-node` for Linux x64/ARM64, macOS x64/ARM64 and Windows x64, stamps
the CLI version into each binary, and verifies the native builds report it.
The `v<version>` GitHub release contains
`agent-relay-node-<version>-<os>-<arch>[.exe]` and a `.sha256` sidecar for each
binary. All five binaries and their checksums must be available, and broker
smoke tests must pass, before any npm package is published. The release stays
off GitHub's latest release until npm publication and post-publish verification
succeed; only then can the workflow advance the release branch and promote a
stable release. Dry runs build and check the artifacts without creating a
release or publishing packages.

Retries reuse a release only when its tag records the same source commit and
package mode. Use a new version when switching from `sdk` or `cli-prerelease`
mode to `all` or `main`. The `sdk` and `cli-prerelease` modes do not replace
GitHub's latest release or advance the release branches.

`relay init` downloads the node from its own CLI version's release. There is
no independently selected node version or separate node release workflow.

### Version stamping

The library is compiled without a version. An executable stamps one at
start-up, before anything reads it (`agent_relay_node::build_info::stamp`),
and `agent_relay_node::version()` is what the daemon then reports in its
bridge handshake, telemetry and Relaycast `origin_version`. The version and
the Git revision change with every release and commit, so they live in the
small `agent-relay-build-info` crate (`build-info/`). The default
`production-binaries` feature makes that crate a dependency of the whole
package, so a stamp change can rebuild the library too.

An embedder such as relay-desktop can reuse library build output across
version changes by disabling default features, leaving `production-binaries`
off and stamping its own version at start-up. A process that never stamps
reports `<crate version>-dev+unstamped`.

`build-info/build.rs` stamps `agent_relay_build_info::VERSION`:

| Build                                                              | `VERSION`                                                                                                                                                                          |
| ------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `AGENT_RELAY_PROBE_VERSION=X` set                                  | `X` exactly: a relay release passes the relay version                                                                                                                              |
| unset, `AGENT_RELAY_PROBE_BASE_VERSION=B` set                      | `B-dev+<git revision>`: development cores still order below the builder's next release                                                                                             |
| unset, no `B`, `AGENT_RELAY_PROBE_CHANGELOG=P` (absolute path) set | `<newest non-empty "## v" heading of P>-dev+<git revision>`: for a builder whose own releases order its builds; an unreadable `P`, or one with no release heading, fails the build |
| none of these                                                      | `<crate version>-dev+<git revision>`                                                                                                                                               |

The revision comes from the builder's checkout when `AGENT_RELAY_PROBE_GIT_DIR`
names one, else from this crate's.
The internal Cargo package version is never reported as a release on its
own. On Windows, `AGENT_RELAY_WINDOWS_ICON` additionally embeds an icon and
version resource in this package's own executables.

### The bridge contract

The bridge's methods, events and types are declared once in Rust
(`src/relay/contract`). `relay-contract-codegen` turns the registry into
Swift:

```sh
crates/relay-node/scripts/generate-contract.sh                        # crates/relay-node/contract/CoreContract.swift
crates/relay-node/scripts/generate-contract.sh --app-root ../relay-desktop  # relay-desktop's macos/Sources/RelayDesktopCore/CoreContract.swift
crates/relay-node/scripts/generate-contract.sh --out /tmp/CoreContract.swift
```

## How relay-desktop consumes the core

- **Rust:** relay-desktop's `desktop-core` and GTK app depend on
  `agent-relay-node` as a library (a git dependency pinned to a relay commit,
  `default-features = false`). `desktop-core` adds the account, session
  history and its own binary through the seams above.
  When adopting a Relay release, pin both desktop Cargo manifests to the
  commit resolved by its `v<version>` tag, refresh both lockfiles, and regenerate
  the Swift contract. This uses the same core source as the CLI's node;
  the desktop still stamps its own application version.
- **Swift (macOS/iPad):** `CoreContract.swift` comes from
  `contract/CoreContract.swift` (or `generate-contract.sh --app-root`).

One core runs per machine: whichever installed it (the relay CLI or a desktop
app), the apps attach to the running daemon's socket.

## Factory Droid workers

Factory managed messaging currently reports unavailable on macOS and Linux
and refuses before launching either the helper or Droid. The installed CLI
inherits user, project and organization MCP configuration; adding a private
`initialize.mcpServers` entry does not establish that other servers will not
start. Tool permission checks happen too late to prevent startup registration
or credential rotation by an inherited server. There is no opt-out or bypass. Existing detached workers are also withheld from
discovery, caller attribution, reply availability and prompt delivery while
the hold is active; their records remain usable for ownership checks and cleanup.

The persistent JSON-RPC protocol, delivery journal and identity checks remain
covered by unit tests for a future verified startup-isolation contract. The
production proof currently verifies that a disposable sentinel provider is
never started; it does not claim live messaging works. Windows managed
messaging is also unavailable. Existing terminal sessions are not adopted.

Factory history acquisition and parsing still belong to RelayHistory's
`droid` source and are independent of this startup hold. No HOME, global MCP
configuration, credentials, model preferences or transcript directories are
changed. A future isolated profile must expose its exact transcript root to
RelayHistory before it can be enabled; redirecting HOME alone is not a
supported setup flow.

The native wire contract and an owned read-only inference turn were verified
with the official, checksum- and signature-verified Droid 1.6.0 runtime.
Droid 0.148.1 accepted initialization but rejected inference with the same
valid API key, so that older CLI error does not establish a bad credential.
This is provider compatibility evidence, not a live Relay MCP roundtrip.
Relay does not upgrade Droid or change its global settings.

## Verified Desktop owner recovery

For installations with independent synced identity history, set
`RELAY_DESKTOP_OWNER_RECOVERY=service` on the daemon after deploying the
matching Control or Cloud verifier and Relaycast owner binding revision 1.
The daemon retains its local historical owner, account, registration, machine
and session checks. It sends the installation ID, immutable agent ID, address,
name, original native session, Relaycast workspace ID and current credential
digest to the account-bound Desktop identity endpoint. The backend derives
the principal from the authenticated account.

An unknown source, missing history or conflicting registration blocks
recovery. A service outage leaves the attempt pending. The daemon never falls
back to workspace-key repair during a service attempt. Leave the setting unset
for older installations. To roll back, restart with the setting unset or
`legacy`. A completed binding and its audit receipt remain intact.
