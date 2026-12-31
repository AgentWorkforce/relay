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
OpenCode 2.x (seen in 2.5.1 and 2.6.7) gives that hook no session ID and sets
`OPENCODE_SESSION_ID` on the shell tool only after it runs, so the Relay tag
is missing from a 2.x shell, including one in an agent Relay spawned. Relay
accepts the shell's native ID when the Relay tag is missing or inherited from
an outer session, and verifies it against the nearest OpenCode process's
plugin record or managed binding. A process holding several sessions needs a
session send token. A reply recovered from conflicting tags still requires
session-level authorization. On a server Relay spawned (1.x or 2.x), a native
ID alone identifies replies through the session socket, checked against that
server's managed binding. The person-action bridge refuses a managed shell
that supplies only a native ID.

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

How OpenCode 2 asks its owner:

- **The relay plugin.** OpenCode 2 reads plugins from `plugins` (1.x reads
  `plugin`), loads an inline entry only as a package directory (a bare `.js`
  file there is never loaded), and requires the default export to be an
  object. A 2.x spawn therefore gets a private package,
  `<runtime>/plugin/agent-relay-spawn/` (`index.js`, the plugin with its
  object export, and `package.json`), under `plugins` in
  `OPENCODE_CONFIG_CONTENT` (`spawned::load_plugin_for`); a current global
  copy in `plugins/` loads in 2.x as well and is not loaded twice. A 1.x
  spawn is configured exactly as before.
- **Owner tools.** The plugin's `ask_owner_question` and
  `get_owner_question` work under 2.x (`setup`'s `tool.transform`); with
  full access 2.x offers them as Code Mode tools inside `execute`.
- **Questions.** The question tool keeps 1.x's name and input, and asks
  through a form (`metadata.kind: "question"`, field `q<i>` per question:
  `title` the header, `description` the question, each option's `value` its
  label, `type` `string` or `multiselect`). For a spawned agent, `GET
/question` is `GET /api/form` in the folder with each question form in
  1.x's request shape, and `POST /question/{id}/reply` answers the form
  (`POST /api/session/{session}/form/{id}/reply`, a string per question, a
  list for a multiselect) in one request right after the caller's last
  check, the form's session and field kinds sent along from the request it
  just read, so `poll_opencode_questions` escalates and answers
  2.x questions as it does 1.x ones. A form that is not a question (an MCP
  login, say) is left alone. For a person's own 2.x session, the plugin's
  `setup` registers the `execute.before` tool hook and hands the question to
  the core as on 1.x (below); a throw there refuses the tool before the form
  opens.

What OpenCode 2 does not have yet here:

- **Confined agents.** A 2.x spawn without full access is refused
  (`OPENCODE2_CONFINED`) before anything starts; OpenCode 1 still spawns
  confined agents. Its owner tools and question forms would work, but no
  permission rules keep a confined agent's edits from running as code:
  2.x loads plugins from project configs in every folder above, from the
  person's global config, from `.opencode/plugins/` and from whatever those
  import, after substituting `{env:}` and `{file:}`, and reloads them in its
  server when they change. Review ran most of these against a deny-list
  approach on 2.5.1 (the `{env:}` and `{file:}` cases were read from its
  source, not run), so confinement waits for 2.x to offer a way to turn
  off plugin loading or reloading for a session.
- **Native continuation.** `native_capability` requires a 1.x server, so it is
  always off for a 2.x binding, and an owner turn takes the peer route.
- **Turn state after a stop.** `turn_unfinished` reads OpenCode 1's SQLite
  tables; on 2.x it reports no unfinished turn.

`cargo test -- --ignored opencode_2_live_smoke` (with `OPENCODE2_SMOKE_BIN`
and `OPENCODE2_SMOKE_DIR`) starts a real 2.x server in isolated XDG folders
through the spawn path, prompts it, reads its status and reply, and stops it.
`cargo test -- --ignored live_opencode_2_question_round_trip` (with
`OPENCODE2_LIVE_URL`, `OPENCODE2_LIVE_DIR` and `OPENCODE2_LIVE_AUTH`) lists a
real 2.x server's pending question form as a 1.x question and answers it.

## Questions in a terminal

The plugin (`opencode/agent-relay.js`; 1.x hook API, and 2.x `setup`) hands the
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
