# Observing sessions

`agent-relay-node observe` streams this computer's coding-agent sessions and what
each is doing, for tools that show them: a status bar, a key pad, a dashboard.
It speaks JSON lines on stdin and stdout, so any language can use it. Node
programs can use `watchSessions` from `@agent-relay/core-bridge`, which wraps it.

```sh
agent-relay-node observe [--core auto|existing|private] [--socket PATH]
```

## Which core it reads from

One core per user owns messaging: the desktop app's, or the one `agent-relay init`
started. `observe` never starts, stops or changes that core.

| `--core`         | Reads from                                                                                                            |
| ---------------- | --------------------------------------------------------------------------------------------------------------------- |
| `auto` (default) | The running core, when it reports session states. Otherwise a read-only observer, started when needed and shared by every tool |
| `existing`       | Only a core that is already running                                                                                   |
| `private`        | An observer of its own, which stops with it                                                                           |

On an observer, `auto` keeps looking for a core that reports session states and
moves to it once it has a complete list, so the order in which the tool and the
desktop app start does not matter. When a core it was reading from stops, it
gives that core five seconds to restart before it uses an observer.

An observer (`serve --observer`) only finds sessions. It has no workspace,
account, hooks or settings, puts no message into a session, and keeps its
few files in its own data directory. It stops 30 seconds after its last client
leaves. It cannot see what only the messaging core records, so a session
whose state comes from Relay's own hooks (Cursor, Devin, Antigravity) can be
`unknown`. It does not list OpenClaw's agents: its Gateway answers only a paired
device, and pairing one is a change an observer does not make.

## Output

Each line is one JSON object. Ignore events and fields you do not know.

```json
{"event":"core","state":"connected","source":"observer","version":"18.27.0","pid":4242}
{"event":"sessions","sessions":[{"target":{"kind":"codex","id":"…"},"title":"…","live":true,"work_status":{"state":"working","stale":false}}]}
{"event":"core","state":"unavailable","reason":"lost"}
```

- `core` says where the sessions come from. `source` is `shared` (the core that
  owns messaging), `observer` or `private`. When `unavailable`, `reason` is
  `not_running`, `unsupported` (it cannot report session states), `untrusted`,
  `not_started` (an observer could not start) or `lost`; `observe` keeps trying.
- `sessions` is always the whole list, as `sessions.list` returns it, sent when
  it changes. It is never sent before every provider was looked at (or 15
  seconds passed; cores before `discovering` was added cannot say), and a lost core sends none: a session missing from it has
  ended or is no longer found, while one last seen before `unavailable` may
  still be running.

## Requests

Write one JSON object per line to stdin. `surfaces` asks where a session can be
reached; `id` is returned as given:

```json
{ "id": 1, "method": "surfaces", "target": { "kind": "codex", "id": "…" } }
```

The answer is `{"id":1,"result":{…}}`, the result of
[`sessions.surfaces`](harness-adapters.md#a-sessions-surfaces-in-its-harness), or
`{"id":1,"error":{"kind":"…","message":"…"}}`. Kind `unavailable` means no core
is connected. For a session open in a terminal:

```json
{"id":1,"result":{"running":true,"surfaces":[
  {"kind":"focus","label":"Go to session","available":true,
   "focus":{"runtime":"codex-terminal","pid":4242,"process_start":1767258000000000,"tty":"/dev/ttys004"}},
  {"kind":"app","label":"Resume in Codex","available":false,"reason":"in_use","detail":"…"},
  {"kind":"terminal","label":"Resume in the terminal","available":false,"reason":"in_use","detail":"…"}]}}
```

- An available surface has what it takes to open it: `app` and `web` a `url`;
  `terminal` a `command` (`argv`, `directory`, `env`); `focus` the process in
  `focus`, and a `url` when that brings its app to the front. Any other has a
  `reason` and a `detail` sentence. Ignore kinds you do not know.
- `observe` never opens, focuses or starts anything. Ask again when the person
  chooses, and check the process before focusing it.
- `target` is the session's, from the list. `observe` turns its `kind` into the
  `source` that `sessions.surfaces` takes.
- An observer gives the same answer, except for what only the messaging core
  knows, such as a session that runs on another computer of the workspace.
- A core too old for `sessions.surfaces` only knows the `focus` surface: that is
  all its answer has, with `running` `null` when nothing can be focused.

`{"method":"details","target":{…},"include":["tasks","uncommitted"]}` asks for more
about a session than its row has: the result of `sessions.details`, whose parts
are `edits`, `uncommitted`, `tasks`, `usage` and `permissions`. One that is not
known is left out, so a core too old to say answers `{}`.

`{"method":"navigation"}` with the same `target` is the older request for the
focus plan alone, the result of `sessions.navigation`. It still works; new tools
should use `surfaces`.

`observe` stops when its stdin closes, so it never outlives the tool that
started it. It also stops when more than 256 requests are queued that it
has not taken up yet, as when nobody reads its output. Requests already passed
to the core do not count. Every 30 seconds, `observe` drops a core that has
left one unanswered for over 20 seconds, and the request gets `unavailable`.
