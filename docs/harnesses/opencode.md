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

## Questions on a server Agent Relay runs

Every 2 s the core reads `GET /question` from each of its servers, through the
route delivery already proves (the exact server process, its credentials and
the bound session), and offers each new question to the inbox once. The inbox's
answer is one `POST /question/{id}/reply`, one list of labels (or the sender's
own words) per question, which OpenCode returns to the model as the tool's
result.

- **Agents Agent Relay spawns** on OpenCode 1 allow the question tool (their permission rules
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

## OpenCode 2

A spawn detects the installed OpenCode's version (`harness::opencode::detect`)
and drives OpenCode 1.x or 2.x; 0.x and 3.x and later are refused, with the
version in the reason. OpenCode 2 replaced every route above with `/api/*`, so
a spawned 2.x server's binding carries `api: "v2"` and the managed route sends
each of its requests through `opencode_existing::V2Http`, which translates them
and their answers. The route's checks, journal, deterministic message ids and
answer correlation are the same code for both. A 1.x binding is stored and
handled byte for byte as before.

| OpenCode 1 (what the route asks)      | OpenCode 2                                                                                                                               |
| ------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| Basic auth `OPENCODE_SERVER_USERNAME` | always user `opencode` (2.x refuses any other)                                                                                           |
| `GET /session/status`                 | `GET /api/session/active` (`running` is `busy`)                                                                                          |
| `POST /session {title, permission}`   | `POST /api/session {title, location, permissions, model?}` (rules renamed; a server that drops one is refused)                           |
| `GET /session/{id}`                   | `GET /api/session/{id}` (`location.directory`; no workspace)                                                                             |
| `POST /session/{id}/prompt_async`     | `POST /api/session/{id}/prompt {id, text, delivery: "queue"}`, idempotent per id; no model (set on the session)                          |
| `GET /session/{id}/message[/{m}]`     | `GET /api/session/{id}/message`, paged by `cursor.next` up to 10,000 messages (`parentID`, `step-finish` and `providerExecuted` derived) |
| first model reply (SQLite)            | the transcript over HTTP                                                                                                                 |

Readiness is the authenticated JSON `GET /api/session/active`, never a bare
200: a 2.x server answers unauthenticated non-API paths with its web UI.

A 2.x prompt takes no model, so a spawn's model and reasoning effort
(`provider/model`) are set once on the session it creates. A reasoning effort
without a model cannot be set that way, and such a spawn is refused before
anything starts.

What OpenCode 2 does not have yet here:

- **Confined agents.** Without full access, an agent asks its owner through
  the `ask_owner_question` tools Agent Relay's OpenCode plugin adds, and 2.x
  does not load that plugin (below). A 2.x spawn without full access is
  therefore refused (`OPENCODE2_CONFINED`) before anything starts; OpenCode 1
  still spawns confined agents.
- **Questions.** OpenCode 2 asks through forms (`/api/session/{id}/form`),
  which question escalation does not read. A spawned 2.x agent's question tool
  is denied (`permission_rules_for`), so it never waits on a form nobody sees.
  `GET /question` lists nothing for a 2.x binding, and a reply finds nothing.
- **The relay plugin.** OpenCode 2 starts with the plugin entry in
  `OPENCODE_CONFIG_CONTENT` but does not load it, so a 2.x agent replies over
  MCP only, the fallback for a server that cannot load the plugin.
- **Native continuation.** `native_capability` requires a 1.x server, so it is
  always off for a 2.x binding, and an owner turn takes the peer route.
- **Turn state after a stop.** `turn_unfinished` reads OpenCode 1's SQLite
  tables; on 2.x it reports no unfinished turn.

`cargo test -- --ignored opencode_2_live_smoke` (with `OPENCODE2_SMOKE_BIN`
and `OPENCODE2_SMOKE_DIR`) starts a real 2.x server in isolated XDG folders
through the spawn path, prompts it, reads its status and reply, and stops it.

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
