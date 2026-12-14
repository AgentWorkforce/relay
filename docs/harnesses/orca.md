# Codex in an Orca terminal

Use this check when a Codex session appears on Relay in a regular terminal
but is missing in Orca, or when a message arrives only after you type again.
It covers local Bash and Zsh terminals. Orca's native Chat UI runs its own
app-server, so the terminal setting below does not change Chat UI sessions.

## Compare two launches

1. Set up [Relay](../quickstart.md) on the machine running Codex. In Orca,
   use the same worktree and Codex account as in the working terminal.
   If you installed hooks in `~/.codex`, start with **System default**.
   [Extra Orca accounts](https://orca.dev/docs/agents/codex) use separate
   Codex homes and may load different hooks.
2. In a fresh Orca terminal, run `codex`. Ask the session to list the
   agents on Relay and report its own name. From a second Relay session,
   check that the name appears, send it a DM while it is idle, and verify
   that the reply comes from that tab. If this works, keep Orca's defaults.
3. If it fails, close the test session and repeat the same check in a new
   Orca terminal with this command:

   ```sh
   ORCA_CODEX_ISOLATE=0 codex
   ```

On Codex 0.157 and later, [Orca normally runs a server per terminal](https://orca.dev/docs/agents/codex).
The command lets this launch use Codex's shared server by skipping Orca's
automatic `--no-daemon` flag. Sharing can affect tab status and how closing
one tab affects other sessions. The override ends when the command exits.

If only the shared launch works, save the command under **Settings → Quick
Commands** as a terminal command. Open it from the worktree tab bar to
repeat the launch without changing other terminals or shell startup files.

If both launches fail, run `npx -y agent-relay agent list` from the same
worktree outside Codex. Check that it shows the expected workspace's peers.
A working CLI list alone does not confirm that the Orca session joined or
that it receives messages while idle.
