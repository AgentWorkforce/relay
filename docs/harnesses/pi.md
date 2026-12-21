# Pi and Oh My Pi

Agent Relay reaches Pi and Oh My Pi (omp) sessions through its extension
(`pi/agent-relay.mjs`, the `pi_extension` setting), which both load. Besides
delivery, the extension hands their ask-the-user tools to question escalation
(`relay::question`), so a question reaches the question inbox instead of the
harness's dialog. Not on Windows, where the extension is not installed.

## Which tools

Pi has no ask tool of its own; question tools come from extensions. The
extension hands over, from either harness:

| Tool                | From                                                      | Arguments                                                                                                      |
| ------------------- | --------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| `ask`               | omp, built in                                             | `{questions: [{id, question, header?, options: [{label, description?}], multi?, recommended?}]}`               |
| `ask_user_question` | `@juicesharp/rpiv-ask-user-question` (the most installed) | Claude's `AskUserQuestion`: `{questions: [{question, header, options: [{label, description}], multiSelect?}]}` |
| `ask_user`          | `pi-ask-user`                                             | `{question?, questions?, options?: [{title, description?}], allowMultiple?, allowFreeform?, context?}`         |
| `question`          | Pi's own example extension                                | `{question, options: [{label, description?}]}`                                                                 |

A Pi session with none of them loaded gets the extension's own
`ask_user_question` (Claude's shape). When no core takes its question, it asks
in Pi's own dialogs (`ctx.ui.select`, `ctx.ui.input`), or, with no UI, tells
the model to go on with its best judgment.

## How

The extension's `tool_call` handler `POST /claude/question`s the tool's input
to the core that has the session, over the session socket named by the build
pointers beside its runtime (Agent Relay, Agent Relay Dev, then any profile
build), with the time it has left (`budget_ms`; omp blocks a handler past 30 s,
so the whole handover is bounded at 23 s). The core takes the question only
from the Pi or omp process holding the session's live binding, and only when
the registration is pinned to it. When the core sent it, the handler returns
`{block: true, reason}`: the tool is refused, the model reads the reason and
keeps working, and the answer arrives later as a message (`[Answer to question
q…] …`). Any failure lets the tool ask in the session as usual, and the
handler never throws (a throwing handler blocks the tool in Pi).

## Wire shapes

Captured from real Pi 1.2.0 and omp 18.12.6 (`crates/relay-node/src/relay/fixtures/questions/`):
`pi-1.2.0-tool-call-question.json`, `pi-1.2.0-tool-call-ask-user-question-rpiv.json`,
`pi-1.2.0-tool-call-ask-user.json` and `omp-18.12.6-tool-call-ask.json`. rpiv's
tool and omp's `ask` are declared only in the TUI, so those were captured there.

The live runs are in [the evidence note](../evidence/question-escalation-opencode-pi.md).
