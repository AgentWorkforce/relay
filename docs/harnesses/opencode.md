# OpenCode

Agent Relay reaches OpenCode two ways: a server it runs itself (`opencode`
sessions: agents it spawns, and managed sessions) and an OpenCode a person runs
in a terminal, through Agent Relay's OpenCode plugin (`opencode-open`
sessions, the `opencode_plugin` setting). Both hand the questions OpenCode's
`question` tool asks to question escalation (`relay::question`), so they reach
the question inbox instead of waiting in OpenCode's dialog. A question that
cannot be handed over is asked as OpenCode would ask it, except in an agent
Agent Relay spawned, where nobody watches the dialog: there it is answered with
no answer and the turn goes on (below).

## Session replies

OpenCode 1.x passes the session ID to Relay's `shell.env` plugin hook.
OpenCode 2.6.7 sets `OPENCODE_SESSION_ID` on the shell tool after its
`create.before` hook. Relay accepts the shell's native ID when the Relay tag
is missing or inherited from an outer session, and verifies it against the
nearest OpenCode process's plugin record or managed binding. A process
holding several sessions needs a session send token. A reply recovered from
conflicting tags still requires session-level authorization.
On a managed server, a native ID alone identifies replies through the
session socket. The person-action bridge refuses a managed shell that
supplies only a native ID.

## Questions on a server Agent Relay runs

Every 2 s the core reads `GET /question` from each of its servers, through the
route delivery already proves (the exact server process, its credentials and
the bound session), and offers each new question to the inbox once. The inbox's
answer is one `POST /question/{id}/reply`, one list of labels (or the sender's
own words) per question, which OpenCode returns to the model as the tool's
result.

- **Agents Agent Relay spawns** allow the question tool (their permission rules
  otherwise never ask). Nobody watches their dialog, so a question that cannot
  be sent, that arrives while escalation is off, or that expires is answered
  with `text::NO_ANSWER` ("No answer: no one could be asked. Go on with your best
  judgment and say what you assumed.") through the same reply. OpenCode takes a
  free-text reply even for a question with `custom: false`, and the turn goes
  on. A `POST /question/{id}/reject` would end the agent's turn instead, so it
  is never used.
- **A person's managed session** keeps the question in OpenCode's dialog too;
  the first answer wins. When it was answered there, the owner's inbox items
  are cancelled; a named inbox agent is not told at once, but is told the
  question is closed if it replies later.

## Questions in a terminal

The plugin (`opencode/agent-relay.js`, OpenCode 1.x hook API) hands the
`question` tool to the core from `tool.execute.before`, for sessions its own
process holds. It finds the core's session socket from the build pointers
beside its runtime (`~/.agentworkforce/desktop/relay-socket`, `.dev`, then any
profile build), and `POST /claude/question`s `{session_id, tool_name:
"question", tool_input, cwd, budget_ms}`. When the core sent the question, the
hook throws the core's reason: OpenCode refuses the tool before its dialog
exists, the model reads the reason and keeps working, and the answer later
arrives as a message (`[Answer to question q…] …`) typed into the session
through the plugin's socket.

The core takes the session the plugin names only when the caller is that
OpenCode process itself and its plugin record holds that session
(`SessionDirectory::opencode_plugin_caller`): a shell or tool under OpenCode
cannot speak as it, and a server Agent Relay runs is reached by its own route.
Only a core without the session (403, 404), or a socket that never opened,
passes the ask on to the next; at most one core is sent the question, within
23 s.

## Wire shapes

Captured from a real OpenCode 1.18.31 (`crates/relay-node/src/relay/fixtures/questions/`):

- `opencode-1.18.31-question-list.json`: `GET /question`, the `question.asked`
  event, and what `reply`, a second `reply` (404 `QuestionNotFoundError`),
  `reject` (ends the turn) and the no-answer reply did.
- `opencode-1.18.31-tool-execute-before-question.json`: the plugin hook's
  `input` (`{tool, sessionID, callID}`) and `output.args` (`{questions:
[{question, header, options: [{label, description}], multiple?,
custom?}]}`).

The live runs are in [the evidence note](../evidence/question-escalation-opencode-pi.md).
