# Devin questions

Agent Relay's Devin hook hands Devin's `ask_user_question` to question
escalation before Devin shows it, and blocks the tool with
`{"decision": "block", "reason": "<reason>"}` once the question is sent.

The question hook is one `PreToolUse` group in `~/.config/devin/config.json`
(`$XDG_CONFIG_HOME/devin`), matched to `^ask_user_question$` with a 30 s
timeout. Its command is `<helper> devin-hook --question || exit 1`. A build
from before this change does not recognise that form, so after a rollback it
neither reads delivery as on nor takes questions over. The older helper
rejects `--question` with exit code 2, which Devin treats as "block the tool";
the `|| exit 1` turns that into 1, which Devin only logs, so Devin asks as
usual. This build's question hook always exits 0. A profile build (`Agent
Relay Alpha Helper` and so on) recognises its own hook, and startup brings
any copies back to one. It is separate from the delivery hooks that
`devin_direct_delivery` turns on:

- It goes in wherever Devin has run: at startup, and when the delivery hooks
  are turned on or off. Turning `devin_direct_delivery` off removes only the
  delivery hooks. The setting reads on only while a delivery hook is in place,
  never for the question hook alone.
- Another Agent Relay on the same computer may already have its own question
  hook in place, current or an earlier build's plain `devin-hook` group. If
  so, that one counts and startup adds none, so two builds never take turns
  rewriting the file. Only turning the delivery hooks on or off replaces every
  Agent Relay hook with this build's, as it always has.
- It takes a question over only from a Devin session on the relay whose answer
  can reach it. That is a Devin that Agent Relay started, answered through its
  ACP host, or any session while the delivery hooks are on, which carry the
  answer in. Any other session, and any failure, prints nothing, and Devin asks
  as usual.
- A `PreToolUse` value that is one group (an object) or `null` is merged into
  a list that keeps the person's group first. Any other value that is not a
  list is left as it is, and Devin asks its own questions.

The arguments, `{questions: [{question, header, options, multi_select}]}`, are
read from the Devin CLI (`fixtures/questions/devin-3000.12.57-*.json`). This
has not been proven in a live, signed-in Devin session yet, so the coverage
row stays partial.

To remove the question hook, delete the `PreToolUse` group whose matcher is
`^ask_user_question$` and whose command runs `devin-hook --question` from
`~/.config/devin/config.json`. Agent Relay adds it back at its next start
while it runs on this computer; with Agent Relay uninstalled it stays out.
