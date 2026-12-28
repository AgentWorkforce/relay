# Question escalation live: OpenCode, Pi and Oh My Pi (2026-12-21)

Each run used the real harness, the core built from this change, and hosted
Relaycast. Everything was isolated:

- a throwaway Relaycast workspace, created anonymously, which expires on its own;
- the core run with `RELAY_WORKSPACE_KEY`, its own `HOME` and `XDG_RUNTIME_DIR`;
- `question_escalation_inbox=triage`, an agent in that workspace that read and
  answered over Relaycast's REST API.

The harnesses ran as TUIs in tmux:

- OpenCode 1.18.31 on its free `opencode/big-pickle` model;
- Pi 1.2.0 and Oh My Pi 18.12.6 on a deterministic loopback model, the only
  stand-in.

Spawned OpenCode agents were started with the core's own `spawn.invoke`.

One test-only change: the core used for these runs looked the named inbox up
with the workspace key. On hosted Relaycast, `GET /v1/agents/{name}` refuses
an agent token ("Workspace key required"). The question transport does that
lookup with the asking agent's token, so the transport fails on `main`. The
transport is being replaced separately, and this change does not touch it.

In each run, after a first turn the session was registered with
`agents.register`, and the model was then asked to use its question tool.

## OpenCode in a terminal (plugin)

```
12:25:23 registered live-opencode-84722
12:25:36 INBOX RECEIVED question q4f935ddf
         [Question q4f935ddf from @live-opencode-84722 on linuyc] | Framework: Which test framework
         should this repo use? | 1. Vitest — Fast, ESM native | 2. Jest — Mature | ...
         session: "Asked 1 question" (no dialog) → "Question sent (q4f935ddf). CONTINUING and
         waiting for the answer message."
12:25:38 INBOX ANSWERED answer q4f935ddf 1
12:25:54 session: "[Answer to question q4f935ddf] 1. Vitest" → model: "Vitest."
12:25:55 INBOX TOLD Answer to question q4f935ddf delivered to @live-opencode-84722.
```

A run in which the session was not registered also passed. The core answered
404, and OpenCode showed its own dialog as usual (fail open).

## Spawned OpenCode (server)

```
12:36 spawned-oc-85230: question q54d77812 (Database: Postgres / SQLite) reaches @triage;
      OpenCode's question tool is held: status running
12:37:54 INBOX ANSWERED answer q54d77812 2
12:38:05 INBOX TOLD Answer to question q54d77812 delivered to @spawned-oc-85230.
      tool: completed "User has answered your questions: "Which database should the service
      use?"="SQLite"." → agent: "ANSWERED SQLite"
```

Escalation off, `spawned-noans-86075`:

```
core: question que_29a5cae90001zo0Lly7MgdZwDm from spawned @spawned-noans-86075 answered
      with no answer (question escalation is off): Taken
tool: completed "...="No answer: no one could be asked. Go on with your best judgment and say
      what you assumed."" → agent went on and replied
```

An earlier run tried `POST /question/{id}/reject` instead. The tool failed
("The user dismissed this question") and OpenCode ended the agent's turn. That
is why this change answers with no answer.

## Pi 1.2.0

The extension's own `ask_user_question`, with no question extension loaded:

```
12:31:23 INBOX RECEIVED question q9243b696
         session: tool refused "Sent to @triage over Agent Relay as question q9243b696; keep
         working ..." → model went on
12:31:25 INBOX ANSWERED answer q9243b696 1
12:31:41 session: "[Answer to question q9243b696] 1. Vitest"
12:31:42 INBOX TOLD Answer to question q9243b696 is queued for @live-pi-85075 ...
```

`@juicesharp/rpiv-ask-user-question` 2.16.0's `ask_user_question`
(`pi install npm:...`):

```
12:32:11 INBOX RECEIVED question q2b469a27
         session: "Ask Framework ✗ Sent to @triage ..." (rpiv's own renderer) → model went on
12:32:29 session: "[Answer to question q2b469a27] 1. Vitest"; 12:32:30 INBOX TOLD (queued)
```

`pi-ask-user` 0.17.2's `ask_user` (options `{title}`):

```
12:48:59 INBOX RECEIVED question qc33ddb4e (1. Vitest — Fast, ESM native | 2. Jest — Mature)
         session: "ask_user ... ✗ Sent to @triage ..." → model went on
12:49:17 session: "[Answer to question qc33ddb4e] 1. Vitest"; INBOX TOLD (queued)
```

## Oh My Pi 18.12.6 (`ask`)

```
12:32:58 INBOX RECEIVED question qb4260edb
         session: "Sent to @triage over Agent Relay as question qb4260edb ..." → model went on
12:33:00 INBOX ANSWERED answer qb4260edb 1
12:33:16 session: "[Answer to question qb4260edb] 1. Vitest"
12:33:17 INBOX TOLD Answer to question qb4260edb is queued for @live-omp-85170 ...
```
