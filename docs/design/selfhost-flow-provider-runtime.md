# Self-hosted Flows worker runtime

relayfile-control selects this worker path only for a bound `hostedRuntime`
assignment. Workers advertise `flowRuntimeV2: true`; legacy assignments retain
their current runner. Canonical membership/provider authority remains behind
relay-control's HTTP broker, never in the worker.

The worker stores each root journal under its private Agent Relay home at
`cloud-workers/hosted-v2/{stateRunId}`. The control plane pins a continuation to
the same worker, source/input identity, engine ID and human wait. An exclusive
execution lock prevents overlap. A settled receipt repairs a lost terminal
callback without rerunning the workflow. The control loop retries a failed terminal callback while heartbeating and preserves the exact parked or completed result. A running receipt reports `hosted_execution_outcome_unconfirmed`; an existing execution lock reports `hosted_execution_locked`. Both require operator investigation after a crash and are never silently rerun. Remove a stale lock only after proving that the old worker and runtime have stopped, and inspect the authoritative journal before deciding how to recover. A missing or corrupt receipt alongside an existing journal is a refusal. Keep this directory on a durable volume and retain parked journals.

Repository credentials come from a per-run capability, never a workspace key.
GitHub receives a limited one-repository installation token; GitLab receives an
opaque per-run Git/API proxy capability. Git fetches the pinned commit and
creates the requested relayflow branch. A continuation validates the checkout
instead of resetting its work. Remote URLs and command arguments contain no
tokens. Askpass reads a private token file, refreshed periodically, and git
helpers/hooks, file/ext protocols and inherited repository auth overrides are
disabled for setup.

For GitHub API operations use `gh`, which rereads the private rotating
`GH_CONFIG_DIR` credentials, or read `RELAYFLOW_V2_REPOSITORY_TOKEN_FILE` for each
request. The worker does not set an immutable `GH_TOKEN`/`GITHUB_TOKEN` in a
long-lived child environment. GitLab API callers use
`RELAYFLOW_V2_GITLAB_PROXY_URL` plus the project-scoped API path and the opaque
token. The proxy supports Git and same-project merge request operations only.
Normal completion, failure and cancellation remove token files and login homes. A crash can leave private files until recovery; settled or uncertain-receipt recovery attempts login write-back before cleanup. A still-held lock blocks recovery and cleanup so an overlapping worker cannot remove live credentials. Keep the state volume private and rotate or revoke provider credentials when investigating a crash. Failed login write-backs are reported by CLI name in the worker result and retained across callback retries; sign in again if that login no longer refreshes. Receipts and journals remain private and persistent.

The worker owns one `relayflowd serve` child for the active assignment, and invokes the SDK with `--no-spawn`. It stops that exact child and its descendants after a pause, completion, failure or cancellation. Parked journal files remain and the next authorized assignment starts a new daemon against the same data directory. No PID loaded from `connection.json` is ever used for termination. Install the host's `@relayflows/runtime-<platform>-<arch>` package alongside the CLI, put `relayflowd` on PATH, or configure `RELAYFLOWD_BIN` with an executable absolute path.

`f.human` questions are delivered by the control plane. Slack answers arrive as
bound continuation assignments. The worker invokes the published SDK's answer
and resume verbs against the existing journal; it never invents an approval or
publishes CLI diagnostics as the customer's approval instructions.

Live proof (a local fixture, no provider credentials) uses the pinned runtime:

```sh
npm install --prefix /tmp/relayflow-proof --no-save --package-lock=false @relayflows/runtime-darwin-arm64@2.0.66
RELAYFLOWD_BIN=/tmp/relayflow-proof/node_modules/@relayflows/runtime-darwin-arm64/bin/relayflowd npx vitest run packages/cli/src/cli/lib/cloud-worker-hosted.test.ts
```

Use the corresponding runtime package on Linux/other architectures. Without
`RELAYFLOWD_BIN`, unit refusal tests run and the live journal/Git fixtures
are explicitly skipped. The live tests record a yes answer and resume a real
journal, proving before/after effects occur once even after repeated callbacks;
the Git fixture exercises actual smart HTTP checkout and credential cleanup.
