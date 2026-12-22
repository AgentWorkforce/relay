# Question escalation

When a session running on Agent Relay asks its person a question with its
harness's ask-the-user tool, Agent Relay's hook for that harness takes the
question over before the dialog is shown. The session keeps working on what
does not depend on the answer, and the answer arrives in the session as one
line of input: `[Answer to question q…] 2. SQLite`.

The setting `question_escalation` is on unless turned off. Which harnesses
it reaches, and how, is the table in
`crates/relay-node/src/relay/question/coverage.rs`, served by `settings.get`
as `question_escalation_coverage`.

## Where the question goes

1. **The owner's inbox ("Needs your input")**, when nobody is named in
   `question_escalation_inbox` and the Desktop is signed in to an Agent Relay
   site that serves owner questions. Each question the harness asked becomes
   one inbox item:
   - severity `blocking`, so the owner is alerted at once;
   - its options as structured `choices` (2 to 10), with `multi_select` and
     `allow_other` (free text) when the harness allows them. Two options that
     read as yes/no (approve/deny, allow/deny) get the ids `yes` and `no`, and
     the apps show them as a swipe. Other options get `o1`…`o10`;
   - `source`: the harness, session, tool, and repository (branch), shown
     beside the question;
   - it expires after 29 minutes, a minute before the question's own
     30-minute expiry, so that an answer the inbox took is read before the
     question closes. Reads that keep failing back off (up to 48 seconds
     apart), but not in the question's last two minutes, when the item is
     read every 3 seconds; a read can still take up to 30 seconds, so an
     answer given in its last seconds while the inbox is slow can miss the
     question.

   Options too few (one) or too many (more than 10) to go as choices are
   listed in the question's text, numbered, and answered by number. Every
   label and the answer instructions stay readable: the question's own words
   are cut first, and descriptions share what room is left. A question whose
   labels cannot all fit in one item goes as a direct message.

   The answer is read by polling the item every 3 seconds. Every call for a
   question's items goes out as the account it was filed under: when
   another account signs in, nothing more is sent for them and the question
   closes as at its expiry. The items of open questions are kept on disk
   (`owner-inbox-open-items.json`, owner-only, in the app's data directory),
   and a core that restarts cancels those it no longer has a question for,
   since nothing would read their answer. While the core runs, it looks at
   that file every minute: items whose cancel did not go through, and items
   left under an account since signed out, are cancelled once they can be
   (that account signed in again), until they expire. A cancel counts as
   done when the inbox cancels the item or answers that it is gone or
   already closed. One case is not covered: an agent that a relaygate
   launch gate registered with a one-time launch credential keeps that
   credential only in memory, so after a restart nothing can prove it, and
   its items are left to expire in the inbox (within 30 minutes). When every item
   is answered, the chosen labels (or the owner's words, where the question
   takes them) are typed into the session, or returned as the spawned Codex
   request's result. An item that expires or is cancelled in the inbox closes
   the question, and the session is told to continue without it. A question
   that expires first has its open items cancelled.

2. **A direct message**, otherwise: to the agent named in
   `question_escalation_inbox`, or to the owner's person identity whenever
   the inbox does not take the question: nobody is signed in, the site
   refuses it (an older Cloud or Control, an expired
   sign-in, any 4xx), or filing takes longer than 8 seconds. Items filed by
   a failed or late attempt are cancelled as soon as their filing answers,
   and an item whose filing answer was lost is filed again under its same
   key to learn its id, then cancelled too. The answer is a reply
   `answer <ref> <n|text>`.

A question that cannot be taken over either way is asked in the session as
it would be with escalation off.

## The inbox route

relay-node calls one route with the signed-in Desktop's bearer, proving the
asking agent with its own Relaycast id and token (`agent_id`, `agent_token`);
the site derives the owner from them:

```
POST /cloud/api/v1/workspaces/{workspace}/messaging/owner-questions
  file:   {agent_id, agent_token, question, severity, idempotency_key,
           inbox_version: 1, expires_in_minutes, choices?, multi_select?,
           allow_other?, source?}
  read:   {agent_id, agent_token, request_id}
  cancel: {agent_id, agent_token, request_id, cancel: true}
→ {request_id, status: pending|answered|expired|cancelled, answer,
   choice_ids, choice_id, …}
```

Each item is filed under its own idempotency key, so a retried request
replays the same item. A question the inbox did not take is not retried
there: it goes as a direct message, and the same question asked again within
20 seconds follows it.
