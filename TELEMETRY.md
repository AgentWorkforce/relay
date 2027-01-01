# Agent Relay CLI Telemetry

Agent Relay gathers usage data about the [agent-relay](https://www.npmjs.com/package/agent-relay) CLI, the command-line tool for coordinating AI coding agents.

You can [opt out of sharing telemetry data](#how-can-i-configure-telemetry) at any time.

## Why are we collecting telemetry data?

Telemetry allows us to better identify bugs and gain visibility on usage patterns across all users. It helps us make data-informed decisions about adding, improving, or removing features. We monitor and analyze this data to ensure Agent Relay's consistent growth, stability, and developer experience. For instance, if certain errors occur more frequently, those bug fixes will be prioritized in future releases.

## What telemetry data is Agent Relay collecting?

- **Agent spawn/release events**: Which CLI is being used (e.g., `claude`, `codex`, `gemini`), runtime type (e.g., `pty`), release reason, and agent lifetime in seconds
- **Agent crash events**: CLI type, exit code, and lifetime (no error messages or stack traces)
- **Message metadata**: Whether a message is a broadcast, whether it has a thread (no message content is collected)
- **CLI command usage**: Which commands are being run (e.g., `init`, `spawn`, `run`)
- **Version information**: The version of Agent Relay being used
- **System information**: Operating system and CPU architecture
- **Machine identifier**: An anonymous, hashed machine ID (`machine_id`) on every
  event, so all processes from one installation (CLI, MCP server, spawned
  agents) correlate to the same machine. It is derived by hashing a
  locally generated id, so it contains no hostname. This is sent whether or not
  you are signed in — it is what lets us tell "one machine used ten times" apart
  from "ten machines used once."

### How account changes affect telemetry

The CLI checks the local Cloud identity before each event, including in a
long-running MCP process. When you sign in, events use your Cloud user ID and
include the current organization and workspace IDs when available. The CLI
caches this information in `~/.agentworkforce/relay/cloud-identity.json`.
Running `agent-relay cloud logout` clears the cache.

Signed-out events use a random ID that changes after logout. The CLI keeps
the machine hash as a separate event property. It allows activity on one
installation to be correlated across accounts and signed-out sessions.
The CLI does not use it to merge those accounts into one profile. A delegated
`CLOUD_API_ACCESS_TOKEN` keeps CLI events anonymous and cannot replace the
local user's cached identity through `cloud whoami`.

The CLI can pass the current ID, organization and machine hash to child
processes and as correlation headers on requests to Cloud and Relaycast.
These values grant no access. The CLI keeps your email and name out of
telemetry events and child identity variables. Cloud manages those profile
fields using the authenticated account.

With telemetry enabled, the CLI can request a profile refresh through
`whoami` when a local identity is missing or more than a day old. The
startup request only runs when the stored login matches the configured HTTPS
endpoint and has a two-second timeout. After a failed request the CLI
waits five minutes before trying again. Opting out stops these requests and
CLI event delivery, including queued events that have yet to be sent. Cloud
handles its own sign-in records separately.

Run `agent-relay telemetry status` to see which account the CLI uses.

**Note**: This list is regularly audited to ensure its accuracy.

## What is NOT collected?

Agent Relay takes your privacy seriously and does **not** collect:

- Message content or agent task descriptions
- File names, paths, or file contents
- Error messages or stack traces
- Environment variables or secrets
- Agent names or workspace names
- API keys or authentication tokens
- IP addresses (beyond what is inherent in network requests)
- Source code or project information

Your email address is never attached to individual telemetry events — only to
your account record, and only when you are signed in (see above).

Data is never shared with third parties.

## How can I view what is being collected?

The CLI telemetry source code can be viewed at https://github.com/AgentWorkforce/relay/tree/main/packages/cli/src/cli/telemetry. Releases from before the broker was retired also sent its lifecycle events.

If a profile refresh fails, the CLI continues running the command.

## How can I configure telemetry?

### Disable telemetry

You can disable telemetry using any of these methods:

**Option 1: CLI command**

```sh
agent-relay telemetry disable
```

**Option 2: Environment variable**

```sh
export AGENT_RELAY_TELEMETRY_DISABLED=1
```

Agent Relay also honors the [`DO_NOT_TRACK`](https://consoledonottrack.com) convention for opting out of telemetry across all compatible tools:

```sh
export DO_NOT_TRACK=1
```

**Option 3: Configuration file**

Create or edit `~/.agentworkforce/relay/telemetry.json`:

```json
{
  "enabled": false
}
```

### Enable telemetry

To re-enable telemetry:

```sh
agent-relay telemetry enable
```

### Check telemetry status

To check whether telemetry is enabled, and which account (if any) your usage is
attributed to:

```sh
agent-relay telemetry status
```
