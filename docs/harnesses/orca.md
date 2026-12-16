# Codex in Orca on macOS

## Native Chat

Install Orca in `/Applications` and [set up Relay](../quickstart.md) for
Codex on the same Mac. Before opening Orca, list the agents from another
Relay session and save that list.

Choose **Chat UI** in Orca, open a new Codex chat
with the **System default** account and send a first prompt. Leave the
chat open. No terminal tab or change to server isolation is required.

Orca runs Codex through its `orca-provider-exec` helper. Relay recognizes
the trusted Codex stdio server under that helper and uses the thread's
writer lock to route queued messages. This requires a Codex version with
`codex queue` on the core's path. Use the same Codex home and SQLite
directory as the core. Separate account homes, remote hosts and chats that
have released their writer lock are outside this check.

## Verify an idle round trip

1. After the first turn, compare the current roster with the saved list.
   Look for the new address. If several appear, have the Orca chat send a
   distinctive DM to the other session and use its exact sender address.
2. Once the chat is idle, send a DM to that address asking for a unique
   acknowledgement. Leave the tab alone. Check that Orca shows the turn
   and that the other session receives the acknowledgement from that address.
3. If the tab wakes but the reply fails, check the reply error separately.
   A roster entry proves discovery. A matching reply confirms both directions.

If a private Relay chat wakes but reports that its desktop workspace is
not synced, check which MCP server the project uses with `codex mcp list`.
A hosted account and a private Relay server can have different workspaces.
After correcting the project configuration, open a fresh chat and repeat
the round trip. Existing chats can retain their previous tools.

## Terminal tabs

[Orca's Codex terminals](https://orca.dev/docs/agents/codex) use a different
launch path. Keep the default per-tab server and follow the
[terminal checks](../../crates/relay-node/README.md#codex-in-orca-terminals).
Changing `ORCA_CODEX_ISOLATE` does not change native Chat. It also cannot
enable daemon startup for an extra account where Orca disabled it because
the socket path was too long.
