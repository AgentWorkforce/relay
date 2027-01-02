# Antigravity

## Questions

With `antigravity_direct_delivery` on, Agent Relay's managed `"agent-relay"`
entry in `~/.gemini/config/hooks.json` holds, beside its lifecycle hooks, one
`PreToolUse` group for Antigravity's ask-the-user tool:

```json
"PreToolUse": [{"matcher": "^ask_question$",
  "hooks": [{"type": "command", "command": "exec <helper> antigravity-hook --event question", "timeout": 30}]}]
```

The hook is proven the same way as the lifecycle hooks: the managed helper,
started by the `language_server` (or `agy`) that holds the conversation, with
exactly this event's command line. It forwards `toolCall` (`{id, name,
args}`) to the core, which takes the question over when question escalation is
on and the conversation is on the relay. The hook then answers
`{"decision": "deny", "reason": "<reason>"}` and exits 0, so the conversation
keeps working, and the answer arrives as a message. Anything else answers
`{}`, which agy reads as allow, and Antigravity shows its own dialog. The hook
client sends the moment it stops waiting (28 s, inside Antigravity's 30 s hook
timeout). The core sends the question within whatever is left of that, after
the proof, at most 20 s and keeping 2 s to answer. With under 5 s left it does
not send it, and the question is asked as usual. One case can reach both: a
send whose outcome is unknown (a timeout, or a lost response). The question is
then asked in Antigravity, and if it did reach the inbox, a reply to it is
refused. This is the same rule every hooked harness follows
(`relay::question`).

The proof refuses the hook if another conversation held by the same runtime
has a hook running. It cannot tell the managed hook from a tool call of the
same conversation that runs the helper exactly as the hook would. Such a call
can only send a question as that conversation, which the conversation can
already do through Agent Relay, and its answer goes back to that conversation.

`ask_question`'s arguments are `{questions: [{question, options: [string],
is_multi_select?}]}`. Antigravity adds a write-in choice itself, so every
question also takes free text.

### Evidence and limits

The contract (event names, the grouped `PreToolUse` shape, the stdin fields,
`{"decision": "deny"}` and the tool's schema) is read from the hooks reference
and tool definitions embedded in agy 1.6.1 and from
<https://antigravity.google/docs/hooks>. The fixture
`crates/relay-node/src/relay/fixtures/questions/agy-1.6.1-pre-tool-use-ask-question.json`
is assembled from them. It has not run in a live, signed-in agy session yet,
so the coverage row stays partial. Since agy 1.6.0, subagents have no
`ask_question` tool. A public forum report says the desktop app and the IDE do
not run tool hooks, so treat them as not covered until a live run says
otherwise.

## Tickets

On macOS and Linux the same setting adds a second `PreToolUse` group, `^run_command$`, whose
command is `antigravity-hook --event call`. It is what tells apart chats that
run the same command at the same moment (`relay::antigravity::call`):

1. Before a `run_command` that runs an Agent Relay program or names its socket,
   Antigravity runs the hook and gives it the conversation's ID. The core
   proves the hook as it proves the others and answers with
   `overwrite.CommandLine`: the same command after
   `<probe> antigravity-call --ticket=<id>; `. Any other command is left alone,
   and the hook answers without asking the core.
2. The shell runs that first, so the core sees the shell before the command
   can replace it. It binds the ticket to that shell: a child of the runtime
   the ticket was issued in, with a terminal, started after the ticket was
   issued, showing exactly the command the core wrote. The chat's transcript,
   which keeps the original command, must hold it too.
3. That shell's pid and start time name the chat from then on, also after the
   shell has replaced itself with its last command, and however long another
   chat's command runs beside it.

A shell that shows its ticket is bound the same way when it first asks for
something, if the helper did not reach the core or the transcript was late.
Two shells that show one ticket are both refused from then on. A shell whose
ticket this core issued, but which fails a check, is refused, unless the
runtime holds only the chat the ticket was issued to: that chat is named by
the rules below. A command without
a ticket (the setting is off, the hook failed, or a script calls Agent Relay
without the command saying so) is named by the rules below. So is one with a
ticket this core does not know, from another build, from before a restart or
typed by the chat itself: a chat that recorded the whole command and one that
recorded only what follows the ticket both count as its possible chats.

What a person sees: Antigravity's permission prompt shows the longer command,
and it adds a note to the result that a hook changed `CommandLine`. Antigravity
checks permission rules against each program in the changed command. So the
ticket is presented by the name the command uses, when that is the managed
helper by absolute path, `~/` path or, where the command starts with it, a name
in `~/.local/bin`, and a rule that allows that program covers both. A name later
in the command may depend on a `PATH` the command sets first. Otherwise, or with a rule for one exact
command, Antigravity may ask again. Rules that deny still apply.

### Evidence and limits

- Live on macOS with agy 1.6.5 on 2026-12-29: one, two and three chats of one
  `agy acp` process ran one command together, each held in it for over 20
  seconds. Every one was named as its own chat. Without tickets the overlapping
  ones were all refused
  (`chats_of_one_agy_running_one_command_together_are_told_apart_by_tickets`).
- The same run passed on 2026-12-30 in the desktop app 2.43.0 on macOS, and on
  Linux x64 with agy 1.6.6. The desktop app on Linux has not had it.
- Windows gets no tickets. Antigravity runs a command there in `cmd` or in
  PowerShell and does not tell the hook which, and a line for one breaks the
  person's command in the other. Chats that overlap there stay refused.
- Any process of the same user can read a ticket. Another chat that learns one
  and replaces its own shell with one that shows the same command is taken for
  the first chat while the real shell does not show it: before that starts, for
  example while a person is asked to allow the command, or for as long as the
  copy runs when they refuse it. The same goes if the core did not see the real
  shell before that replaced itself, because its helper was stopped or the core
  took more than five seconds. Once the core has seen both, both are refused.
- A command without a ticket this core issued can still be named as another
  chat's on macOS and Linux. That takes another chat that is running the same
  command while the first has not recorded its own yet, or has its database
  closed for a moment. Tickets prevent it only for the commands that get one.
  `agy` 1.6.5 on macOS had recorded each of six commands before its hook ran.
  The desktop app was not measured.
- That also lets one chat have another's command refused, by copying its
  ticket.
- Antigravity's record of a sibling's running command that starts with `exec`
  or `eval` can keep the hook from being proven. That command then gets no
  ticket.

## Which chat a command belongs to

A shell with a ticket this core issued is named by it. The rest of this
section is about any other.

One `language_server` runs the commands of every open chat, so a call to the
session socket is attributed by what the runtime recorded, never by what the
command says about itself (`relay::antigravity::caller`). On macOS and Linux:

- While the tool shell runs, its `-c` script must equal a `CommandLine` that
  exactly one chat recorded, in a model response that could have started it.
- A shell may replace itself with its last command, as `zsh -c 'agent-relay-node
whoami'` does. The arguments left are not proof, since any chat's shell can
  `exec` the same ones. The process keeps its kernel start time, though, and a
  response's commands start before the next response begins. The caller is
  named only when one chat alone had anything to start at that moment and its
  command ends in the program now running. A `run_command` that has not
  exited or that keeps its terminal (`RunPersistent`), a workflow and any tool
  step that has not ended count. The process must also have a terminal, which
  hooks and MCP servers normally do not.
- Antigravity's own database narrows when a `run_command` can have started its
  process (`caller::recorded`): not before its step first ran, and not after it
  moved to the background. So a build or server that another chat started
  earlier stops counting once it is in the background, which is
  when the `WaitMsBeforeAsync` its chat chose has passed (usually 5 to 10
  seconds), and 2 seconds more for clocks that differ. On macOS that is
  a tenth of a second, as both times are exact, so of two chats that start a
  command further apart than that, the first is named at once. The format is not
  published: a record that is missing or reads differently narrows nothing.

In the desktop app on macOS and Linux, while several chats may have started a
process that replaced its shell, Agent Relay looks again for up to 12 seconds
before it refuses: the other command may end. Moving it to the background
after this caller started does not rule it out for that earlier start. Every
look proves the caller anew: it must still be the same process, and a chat that
may have started it still counts if it was closed meanwhile. Agent Relay does
not look again on Windows or under the `agy` CLI, where a chat that is the
only one held is named without this proof, and the caller's own chat may have
been closed in the meantime.

On Windows the PowerShell that ran the command stays its parent, but the
command can rewrite what that shell shows. So the desktop app's caller is
named by the shell's start time, as for a replaced shell: one chat alone had
something to start then, and the shell is Windows' own PowerShell and shows
exactly the command that chat recorded. A step counts as running from before
Antigravity allows it, about 10 seconds in the runs measured and longer if a
person has to approve it, and another chat's command blocks an answer from then
until it exits or moves to the background. A `cmd` or PowerShell 7 (`pwsh`)
shell or the `agy` CLI is named only while the runtime holds a single chat.

Anything less certain is refused with `not_a_relay_session`: for a replaced shell,
two chats with something to start at the same moment, such as another chat's
command that has not finished or moved to the background yet, a transcript that
cannot be read or has no times, or a last command with shell expansions (`"$HOME"`, `~`,
globs). Following the call with another command (`...; rc=$?; echo $rc`) keeps
the shell, and with it the exact script. MCP calls do not depend on any of
this.

### Limits

These need a claim signed by Antigravity's runtime to close:

- A shell can show a script its chat never recorded, through a `PreToolUse`
  hook that rewrites `CommandLine` or by `exec zsh -c '<script>'`. It passes as
  another chat's if that chat recorded exactly that script in a response that
  had begun, and whose next response had not, when the shell started. Refusing
  every such overlap would refuse chats that work side by side.
- A hook, MCP server or sidecar is in no transcript. One written to deceive can open a
  terminal for itself and `exec` with the arguments of a command another chat
  is starting at that moment.
- On Windows no terminal tells a hook, MCP server or sidecar apart, and any
  program of the same user can start another as a child of Antigravity's
  runtime. A PowerShell started either way that shows a command another chat is
  starting is taken for that chat, and can use Agent Relay as it. This is
  possible from when that command is recorded as running until it exits or moves
  to the background.
- A chat's transcript and database are files its own commands can write. One
  that removes or redates its commands there hides them from these rules.
- On Linux a process can start another as its parent's child (`clone` with
  `CLONE_PARENT`). A chat's command can so start a process at the moment another
  chat's command starts, and `exec` with that command's arguments.
