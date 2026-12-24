# macOS Codex socket refusal investigation

Related: [relay#2286](https://github.com/AgentWorkforce/relay/issues/2286),
[Codex#65256](https://github.com/openai/codex/issues/65256).

Two conditions can produce the same `not_a_relay_session` response. They need
different handling; this change does not close #2286 or repair Codex's orphan
writer-lock lifecycle.

## Command evidence lost by zsh

Relay matches a shared Codex host's pending tool call to the native command it
started. A copied `CODEX_THREAD_ID` alone is insufficient. On macOS, zsh can
replace itself with the last external command. For a redirected command or
heredoc, the resulting argv no longer contains the complete requested script.
The existing transcript and managed-host witnesses correctly refuse it.

Codex supports selecting the shell in the tool input:

```json
{ "cmd": "<the supplied Agent Relay probe command>", "shell": "/bin/bash", "login": false }
```

For the generated plain probe commands, Bash either retains the full script
when redirection or stdin handling requires it, or executes the bare command
whose argv already contains the complete request. Do not put `bash -c` inside
`cmd`: that changes the command checked against the probe's exact allow rule.
Do not add a trailing `true` or wrap the command in a group. Codex 0.174 requires
every parsed segment to be explicitly allowed to bypass its socket-blocking
sandbox, and its plain-command parser rejects groups and redirects.

Mac-specific Codex instructions at session start, DM/channel replies, Connect
replies and spawned-agent report commands now select Bash through this tool
field. Login shells, installed Codex binaries and permission rules are not
modified. Arbitrary scripts still need their ordinary Codex approval.
The non-login invocation avoids running an unrelated Bash login profile for
these absolute-path commands. Both plain and redirected read-only socket
commands were also verified with this tool input against a live Relay core.

The native macOS regression runs `/bin/bash` and `/bin/zsh`, each with `-c`
and `-lc`, redirected output and heredoc stdin, and exit statuses 0 and 7.
It checks kernel-observed parent argv against both Relay witnesses, as well as
stdin and a message containing an apostrophe, quotes, a newline and literal
shell metacharacters. Bash retains verifiable evidence in these cases; zsh
reproduces its loss.

## A held chat has no inspectable history

This condition applies to shared stdio Codex hosts on every platform. It is
host-wide: this response does not assert that the tagged calling chat has
already been verified. A stale or copied thread tag remains refused even
after the host recovers.

A shared ChatGPT/Codex app-server can retain a writer lock for a chat with no
open rollout, durable database row or rollout file. The valid calling chat's
rollout may still be present. Relay cannot discard the missing chat: store
absence does not prove its commands stopped after a failed or timed-out thread
shutdown (the #2318 invariant).

Only that observed `AbsentWithoutShutdownProof` refusal now returns HTTP 409
`codex_history_unavailable`, with a recovery instruction to fully quit and
reopen the app hosting Codex chats. Restarting Relay cannot release another
process's writer locks. Recovery can release an orphan lock; it does not
restore history that was deleted. Other ambiguous, unreadable or conflicting
evidence retains its existing refusal.
The same response applies when missing history appears at the final native
open-file recheck. Connect recognizes this as a live probe and preserves its
recovery text for join, status, send, leave and explicit install verification,
instead of attempting another installation.
Native Connect also retains its identity/store fallback for an existing
membership. If that fallback cannot establish a usable membership, the history
refusal reaches the caller before a new private core or join can be started.

The caller remains an agent for the person-authority guard. No lock is deleted,
no host is stopped, and no token option is enabled. The existing explicitly
enabled, host-scoped session-token fallback remains available under its prior
checks. Tests cover refusal before send, normal attribution after evidence is
available, person-authority denial, and the token fallback's scope.

## Release validation

Native shell and socket integration tests are necessary but do not establish
all restricted-runtime behavior. Before release, verify an actual Codex 0.174
`exec_command` with `shell=/bin/bash`, `login=false` in a workspace-write, network-off chat,
using the generated plain probe command and installed typed prefix rules.
Do not substitute a shell-wrapped `execpolicy check`: that CLI checks argv
directly and does not reproduce the tool runtime's shell parser.

The upstream retained-zsh launcher change remains a separate fix. Relay's
support for that wrapper alone does not mean the vendor launcher has shipped.
The unavailable-history condition also still needs a provider lifecycle fix
before it can be described as eliminated.
