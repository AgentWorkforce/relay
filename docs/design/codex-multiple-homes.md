# Codex: several Codex homes on one computer

**Status:** phases 1–4 landed (#2485–#2488); phase 5's spawn into a chosen
home is section 6; its CLI MCP setup is still open.

## Goal

A person with several Codex (ChatGPT) subscriptions signs in to each under
its own `CODEX_HOME` (`~/.codex`, `~/.codex-2`, `~/.codex-work`). Agent Relay
treats the sessions in every such home as it treats the default home's: they
are listed, messages reach them and their final answers are read. Nothing is
needed beyond signing in to each home.

Claude already works this way (`relay/claude_dirs.rs`): the core watches every
Claude config folder (the default, `.claude-<name>` siblings,
`AGENT_RELAY_CLAUDE_CONFIG_DIRS`, folders added in Settings and running
sessions' `CLAUDE_CONFIG_DIR`), each shared unless the person turns it off.
This design gives Codex the same model.

Today Codex has one `CodexConfig { home, sqlite_home, executable, ipc_socket }`
(`codex.rs`), held in `LocalConfig.codex` and used by discovery, delivery,
final answers and the stop hook.

## 1. Which homes are watched (`codex_dirs`)

The provider-neutral parts of `claude_dirs.rs` (the recorded file, its lock,
private writes, change detection, shared choices, siblings) move into a
generic `config_dirs.rs` driven by a small spec (env variable, file name,
sibling prefix, process variable). `ClaudeDirs` keeps its API as a thin
wrapper, so its tests guard the extraction.

Codex homes come from:

| Origin      | Source                                                                                                                              |
| ----------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| default     | `CODEX_HOME`, else `~/.codex` (`CodexConfig::from_env`)                                                                             |
| sibling     | `.codex-<name>` beside the default                                                                                                  |
| environment | `AGENT_RELAY_CODEX_HOMES`                                                                                                           |
| added       | Settings (`codex_homes`)                                                                                                            |
| running     | `CODEX_HOME` of a same-user, trusted `codex` process, kept after it exits; fleet workers (`relay-agents/` SQLite homes) are skipped |

A sibling or running folder counts only when it holds `state_5.sqlite` or
`auth.json`, so `~/.codex-backup` is not a home. A home whose process sets a
separate `CODEX_SQLITE_HOME` is skipped in v1. Each home's choice is kept in
`codex-homes.json` in the relay home; settings keys `codex_homes` and
`codex_home` (`{path, shared}`) are person-only, as Claude's are.

## 2. Discovery

`codex_sessions()` lists every shared home's threads; an unshared home,
the default included, is never listed. The default home keeps
`codex::try_discover` unchanged. Every other home reads its recent threads
with `codex::try_discover_other_home`: its threads are reached only through
the queue, so one is live only while a trusted Codex of this user that runs
queued messages holds its writer lock under `<home>/thread-writer-locks/`.
The app's window router, the shared app-server probe and the command watcher
stay the default home's. Runtime proofs stay per home (`lock_in_home`), and
automatic admission rechecks a runtime chat in the home it is proven in.

Another home's thread is listed only when every counted catalog was read and
only that home holds it unarchived; a thread id found in two homes is listed
in neither, and the default home's copy is dropped when another readable
home holds it. While another home's catalog cannot be read, the other homes'
last rows are kept, none live. Which home a thread is in lives in a shared
`CodexHomeIndex` (thread id → home), not in `Target` or `DiscoveredSession`.
Discovery fills it on every pass (never overriding an earlier proof of a
different home, which delivery refuses), and bindings to homes other than
the default are kept in `codex-thread-homes.json` in the relay home, so a
restart keeps observing, withdrawing from and refusing a thread in its own
home. The file is a hint like the index: delivery proves membership again.

Each discovery pass also records running homes (`remember_running`, at most
every 30 s). A home known only from a running process is listed in Settings
but stays unshared until the person turns it on.

## 3. Delivery

`LocalInjector` keeps a lazily built router per home. One resolver,
`codex_route(target)`, returns default, home, fleet, unavailable or refused;
fleet binding is resolved first, as today, and every call site that now uses
`self.config.codex` or falls back to the default router uses the resolver.

A thread's home is proven by catalog membership in exactly one shared home
(`threads::contains_unarchived`); two homes refuse, none falls back to the
default. Liveness is proven by the kernel (the writer lock under
`<home>/thread-writer-locks/`). A process's environment only nominates a home
to watch; it never authorizes delivery. The fleet binding's rules stay: same
uid, trusted `codex`, a single candidate, pid and start time rechecked,
absolute paths, unavailable kept apart from refused, and no fallback to the
default queue once a non-default home is proven. A pinned input store for a
home no longer watched and shared is refused.

## 4. Hook, trust and MCP

The stop hook (`hooks.json`, the trust entry in `config.toml`, `rules`) is per
home. One `CodexStopHookSettings` per shared home is installed, and removed
from homes turned off. The `CONFIG_CREATED` marker and `StopHookInbox`
readiness become per home; until a home's hook is ready its threads take the
queue route. The core installs no Codex MCP entry: the hook's preamble gives
sessions the socket route. The CLI's `config.toml` MCP setup covering every
home is a separate change.

## 5. Phases

Each phase ships alone, and no phase lists a session that cannot receive
messages.

1. **Groundwork** (no behavior change): `config_dirs.rs` extracted;
   `codex_dirs.rs` and its settings; nothing reads the homes yet.
2. **Delivery and reading**: the home index, resolver, per-home routers and
   readiness, every call site moved. Only self-registered sessions reach it.
3. **Discovery**: list every shared home's threads.
4. **Hook, trust and rules in every home.**
5. **Optional**: CLI MCP setup for every home; spawning into a chosen home
   (see [Spawning into a chosen home](#6-spawning-into-a-chosen-home)).

## 6. Spawning into a chosen home

A spawn names the login it runs under with `account`: the home's bare name
under the user's home (`.codex-2`), as listed, read against the node's own
home, or an absolute path from a local caller (Claude's config folders take
the same field). The node accepts only a home it
watches and the person shares, matched by real path, and refuses anything else
`spawn_account_refused` before a place is taken. The person, not the spawn
caller, decides which homes are usable; a home known only from a running
process stays unshared until they turn it on, so it cannot be chosen either.

- **Listing:** each `spawn:codex` capability lists the shared homes in
  `metadata.configured.accounts` (`{path, label, default}`), beside the
  `relay:spawn-account:v1` marker; `spawn.targets` carries them as `accounts`.
  `path` and `label` are both the bare name (`.codex`, `.codex-2`): no path
  with the user's home in it is published, and a home outside it is not
  listed.
- **Launch:** the daemon is started, and the proxy run, with that home's
  `CODEX_HOME` and `CODEX_SQLITE_HOME`, without `OPENAI_API_KEY`,
  `CODEX_API_KEY` or `CODEX_ACCESS_TOKEN`. A home without a managed package
  runs the default home's package; its own control socket keeps its daemon
  apart from the default home's. A daemon already up in that home keeps its
  own environment, so a spawn is refused when one carries any of those
  variables (or cannot be read). The proxy runs the binary of the daemon in
  that home, for the default home too, never another home's app-server.
- **After:** the new thread is bound to its home in the shared index (and
  `codex-thread-homes.json`) as soon as Codex creates it. The spawn adapter
  reads, delivers to, archives and recovers it in that home; restart recovery
  also searches every shared home for a spawn whose thread was never reported.
  Once the home is no longer shared, delivery is refused, the thread is not
  read (it keeps its place, as an unknown thread does) and a release fails
  rather than archive it in the wrong home.
- **Forks:** `account` with `fork_from` is refused; a fork resumes a thread
  in its own home.

## Risks

- On Linux `is_trusted_codex` trusts only the core's own `CODEX_HOME`; it must
  take the watched homes, or running discovery and proofs fail silently.
- The Codex desktop app's IPC socket likely lives only in the default home;
  probing every home costs one check each.
- Each home adds a SQLite read and app-server probes per pass; stagger or
  bound them.

## Decisions

- Shared by default (owner, 2026-12-18): a new Codex home's sessions go on
  the relay without a prompt, as Claude's siblings do; the per-home switch
  turns one off. A home known only from a running process's `CODEX_HOME` is
  the exception: that variable only nominates a home, so it stays unshared
  until the person turns it on (phase 3).
- Linux trust: a `codex` under the `packages/` or `bin/` of any watched home
  is trusted (owner, 2026-12-18), except a home known only from a running
  process's `CODEX_HOME`, which is that process's own claim.
