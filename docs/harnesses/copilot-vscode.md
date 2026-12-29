# Copilot desktop and VS Code

The `copilot` session route serves GitHub Copilot desktop and the **Copilot** harness in VS Code on macOS and Windows.
The older **Local** harness and standalone Copilot CLI are not live delivery
routes. Hosted MCP configuration and native Copilot history remain available
on other platforms; verified messaging and wake support are unavailable there.

Provider setup installs one owned `~/.copilot/hooks/agent-relay.json` file
(`$COPILOT_HOME` replaces `~/.copilot`). Other hook files remain unchanged.
If this exact file contains unrecognized content, setup refuses to overwrite or
remove it. Back it up and reconcile or move it before repairing Relay setup.
Desktop's provider installer owns this setup path; the public core exposes the
adapter for that installer rather than a separate `settings.set` toggle.
Start a new Copilot chat to load the hooks and MCP connection. Hooks do not
alter model approval or tool permission settings. History is acquired by
RelayHistory's existing `copilot` provider from the runtime's native journal.
Sharing and uploads retain the person's normal consent and scheduling.

The hook forwards `agentrelay-<tool>` and legacy `agent-relay-<tool>` calls to
Desktop. Tool names are retained up to 256 characters; longer names are
truncated. Desktop remains the authority for per-call attestation; forwarding
a name does not make it eligible for signing.

A hook asks the build that installed it: that build's session socket
pointer, else its own default socket when the pointer is missing. If a
profile build has neither, the sessionStart hook reports on stderr that the
profile is not running; start or restart that Agent Relay profile and retry.
The hook does not contact another build or request a per-call ticket.

The native [sessionStart output](https://docs.github.com/en/copilot/reference/hooks-reference)
uses top-level `additionalContext`, as does post-tool context; the older Local
harness wrapper is not used. The SessionStart and post-tool hooks identify the chat by its native
`sessionId`. The stop hook waits up to 59 minutes after a completed turn,
without model calls, and returns `decision: block` with the next message as its
`reason`. This resumes the same chat. Post-tool delivery uses top-level
`additionalContext`. Closing the chat, cancelling its hook, closing the host app,
sleeping the computer or exceeding the wait ends that wake opportunity.
Delivery waits for the next active hook; it does not create a chat or launch a
new model executor. Copilot may impose its own consecutive stop-hook limits.

## GitHub Copilot desktop

GitHub Copilot desktop 1.4.2 uses the same native journal and hooks as the
VS Code harness. Its GitHub-signed `Contents/MacOS/github` host starts
`copilot-runtime --server --stdio` directly from the versioned
`~/Library/Caches/github-copilot-sdk/cli/copilot-sdk-runtime-*/` directory.
The core verifies both live code objects against GitHub's signing team,
strictly validates the installed `com.github.githubapp` bundle, and checks
the runtime's UID, process incarnation and native held session inode before
accepting a hook. A copied runtime, an unrelated parent, debugging flags or
an unsealed app bundle cannot identify a chat. Host checks bracket signature
and resource validation with the bundle and main executable identities, and
re-read the kernel image path, refusing a renamed or replaced install. Multiple
chats held by one runtime stay separate. The desktop host is shown as **GitHub Copilot**.

On Windows, the observed direct-host layout has the app's GitHub-signed `github.exe` in the per-user
`AppData\Local\Programs\GitHub Copilot` install directly starts its
GitHub-signed `copilot.exe --server --stdio` in the versioned
`AppData\Local\github-copilot-sdk\cli` cache. The core checks both running
images, the exact install and cache paths, their process relationship and
incarnations, and the same native held-session descriptor before accepting a
hook. A standalone Copilot CLI or a copied runtime cannot claim an app chat.
An Agency-wrapped runtime needs its own verified parent proof and is not
recognized by this path.
Windows Authenticode checks do not protect against other code already running
as the same person.

The shared native MCP configuration and owned lifecycle hooks apply to both
hosts. Start a new chat after provider setup so it loads them. History remains
owned by RelayHistory's `copilot` provider; there is no second desktop parser.
A private local verification of the installed desktop runtime journal retained
every user/assistant message ID across all 15 local Copilot sessions.

## Identity and delivery proof

Verified against VS Code 1.144.0, bundled Copilot Chat 0.72.0 and Copilot
runtime 1.0.103-unstable.r40031404408.gba6c003. The runtime holds real
`session-state/<native-id>/inuse.<pid>.hold` descriptors, including several
sessions in one process. A filename alone is not evidence.

Before discovering a chat or returning message data the core verifies the peer
UID and immediate runtime parent, the installed Microsoft-signed runtime, its VS Code utility host and
main executable and live code objects, strict validation of its sealed app bundle, process start times, the native session ID and the open
inode's birth against the current hold path. A copied path, replaced hold,
recycled PID, ordinary tool child or multiplexed MCP process cannot name a
chat. A hook-observed record gates discovery and is rechecked before delivery.
Idle stop polls with no offer return only `{}` after checking the observed parent
runtime incarnation; they exit when it is gone and do not perform the expensive
descriptor scan or create a discovery record. The helper path comes from the
Desktop host and its live code must satisfy the core program’s designated
signature requirement. Code deliberately running as this
user is outside this proof's threat model,
as it is for the other local hook routes.

Ordinary VS Code terminal tools do not carry a Copilot chat ID, and the runtime
holds several chats. They therefore cannot identify a chat on the session
socket. Relay's SessionStart context, retried on tool hooks until native acceptance,
tells the chat its registered desktop
address for `join_relay` through the hosted MCP. It never chooses another held
chat or supplies a misleading socket reply command. The private Desktop plugin
uses the verified `preToolUse` callback to sign the native chat, installation,
workspace, user, tool, exact arguments and a fresh nonce. `modifiedArgs` carries
that short-lived proof to hosted MCP without changing tool approval policy.
Cloud verifies and spends the nonce before dispatch; a connection ID or
model-provided desktop address alone grants no identity. Until the service
advertises Copilot proof support, setup reports messaging unavailable.

Automatic final replies use the completed native final-answer turn after the
specific delivery receipt; intermediate tool turns and unrelated human turns
cannot answer it. MCP tools can also send explicit replies. This control-path
receipt reader does not replace RelayHistory’s transcript ingestion.

Delivery uses a chat-scoped durable claim in the core's running-turn journal.
The hook claims before the response is sent. Claimed submission tombstones are
retained across long sleeps; no message text is kept in those tombstones. They
are intentionally not discarded merely after native receipt: the bounded
receipt tail can later roll past a buffered delivery. Safe compaction needs a
durable signal that its outer delivery can no longer replay.
Offers and identity context require the active registration workspace, with
workspace/account-generation checks around asynchronous verification. A native queued user message
confirms a stop follow-up; a successful
`postToolUse` output confirms added context. Both must contain the exact Relay
message reference. A stop decision alone is insufficient because Copilot can
limit consecutive stop blocks. A lost response remains
in doubt until native acceptance is observed and is never blindly retried.
Receipt inspection is bounded to the final 8 MiB; lack of proof remains
an in-doubt terminal failure rather than permission to resubmit; Relay reports
that the message was not resent. Restarting the core preserves
claimed tombstones; fresh, unclaimed offers are reconstructed by the delivery loop.

## Questions

With question escalation on, the `preToolUse` hook hands Copilot's `ask_user`
to the question inbox before the dialog is shown and answers
`{"permissionDecision": "deny", "permissionDecisionReason": "<reason>"}`, so
the chat keeps working; the answer arrives as one line of native input. A
question that cannot be sent, or not within the hook's budget, answers `{}`
and Copilot asks as usual.

The Copilot runtime gives `ask_user` one of two argument shapes
(`askUserVariant`), and both are read:

- `legacy`: `{question, choices?, allowFreeform?}`, `choices` a list of strings.
- `elicitation`: `{message, requestedSchema: {properties}}`, one form field per
  property. A string with `enum` (labels in `enumNames`) or `oneOf: [{const,
title}]` is one choice; an array with `items.enum` or `items.anyOf` is any
  number of choices; a boolean is Yes or No; a plain string, number or integer
  is free text. Every field also takes free text, as Copilot's form does, and a
  field's `default` is marked on its option. A URL form or a field of another
  kind is not taken over.

`toolArgs` is read as an object or as its JSON text. The Copilot CLI 1.0.112
sends the `elicitation` shape; the fixtures
`crates/relay-node/src/relay/fixtures/questions/copilot-1.0.112-*.json` are its
live `preToolUse` input, and its live refusal reached the model as
`Denied by preToolUse hook: <reason>`. The route accepts only the hosts this
page covers, VS Code's Copilot runtime and the GitHub Copilot desktop app on
macOS and Windows, so the standalone CLI's own sessions are not taken over yet.
No live end-to-end question has been recorded for either host yet.

## Verification

The live disposable editor proof read a synthetic README and returned
`RELAY_COPILOT_VSCODE_PROOF_OK`; the same native journal passes RelayHistory's
public discover/hydrate/read/reopen/export/full-sync conformance. A queued
stop-hook message then resumed the same editor chat and returned
`RELAY_INBOUND_HOOK_OK`. The production adapter additionally tests held-inode
and signature refusals, exact-chat delivery, persisted claims, native acceptance
and non-destructive hook installation. End-to-end release verification must
also prove the hosted MCP identity and Relay round trip with the built adapter.
