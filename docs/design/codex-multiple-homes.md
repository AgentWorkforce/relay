# Codex: several Codex homes on one computer

**Status:** proposed. PR 1 (groundwork) in progress.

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

`codex_sessions()` runs `codex::try_discover` once per shared home, each with
its own discovery cache and loaded-thread set (an unreadable home keeps its
last list). Runtime proofs stay per home (`lock_in_home`). A thread id found
in two homes is listed in neither. Which home a thread is in lives in a shared
`CodexHomeIndex` (thread id → home), not in `Target` or `DiscoveredSession`.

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
5. **Optional**: CLI MCP setup for every home; spawning into a chosen home.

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
  turns one off.
- Linux trust: a `codex` under the `packages/` or `bin/` of any watched home
  is trusted (owner, 2026-12-18), except a home known only from a running
  process's `CODEX_HOME`, which is that process's own claim.
