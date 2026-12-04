# UC2 synthetic intake demo

A Slack intake request sends a fictional contact through research, CRM deduplication, and independent review. Four intake agents exchange case data over real Agent Relay DMs and acknowledge it through the durable inbox. Two scripted viewers use the shared review channel. All six run as separate local processes with their own Relay identities. All research and CRM records are fictional fixtures.

| Relay agent                | Responsibility                                                                                                              |
| -------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `uc2-slack-router`         | Accept the exact synthetic trigger and request research. Publish the reviewed draft to the local review channel.            |
| `uc2-researcher`           | Read the fictional source fixtures and send proposed fields with citations.                                                 |
| `uc2-crm-drafter`          | Normalize the email address and prepare an update draft for the existing mock record.                                       |
| `uc2-independent-reviewer` | Read the source and CRM fixtures separately, verify the proposed fields and dedupe decision, and return the reviewed draft. |

`uc2-presenter` and `uc2-teammate` each read the published draft using a separate Relay identity. Their replies land on the same thread. This is the **local stand-in for multiplayer in a cloud workspace**. The run uses an in-memory Relaycast engine bound to loopback and the workspace exists for the duration of the command.

## Rehearse with the Slack event fixture

From the repository root with Node.js 22.14 or newer:

```sh
npm --prefix demos/nabis-intake ci
npm --prefix demos/nabis-intake test
mkdir -p .tmp/nabis-intake
env -i PATH="$PATH" node demos/nabis-intake/run.mjs > .tmp/nabis-intake/replay.json
```

The demo pins `@hono/node-server` 2.1.11 to clear the audit finding in the engine's 1.x dependency. The clean-install replay validates that version against the in-memory Relaycast engine over loopback.

The JSON on stdout marks the event as `fixture_replay`. Relaycast diagnostics go to stderr. In this run the processes poll the durable inbox. A provider push deferred message in stderr is expected, and the `read` state in stdout records each recipient's acknowledgment.

```sh
jq -r '.handoffs[] | [.from, .to, .messageId, .state] | @tsv' .tmp/nabis-intake/replay.json
jq '{event, sharedReview, status: .review.status, dedupe: .review.dedupe, phone: .review.findings.phone, crmWrites: .review.crmWrites}' .tmp/nabis-intake/replay.json
```

The expected draft targets `mock-crm-042` after comparing case-insensitive, trimmed email addresses. The independent reviewer rejects the candidate phone because its only source is an unattributed note. The result records the field as `unverifiable`, leaves it out of the draft, and records zero CRM writes.

To rehearse the Relayfile adapter locally, construct a synthetic Slack record and use the canonical timestamp format in its path. The adapter reads synchronized message metadata and the `is_bot` and `raw_event` fields that Relayfile includes for live Slack webhook messages.

```sh
jq '.event | {channel:"CEXAMPLE01",ts,text,user_is_bot:false,edited_ts:null,thread_ts:null,has_files:false}' \
  demos/nabis-intake/fixtures/slack-event.json |
  env -i PATH="$PATH" node demos/nabis-intake/run.mjs --slack-record CEXAMPLE01 \
    /slack/channels/CEXAMPLE01__approved-test/messages/1796191200_000100/meta.json \
    > .tmp/nabis-intake/slack-adapter-replay.json
```

## Run with an approved Slack test channel

Use a dedicated local Agent Relay Desktop session as the Slack entry point. Set `UC2_APPROVED_CHANNEL` and `UC2_APPROVED_CHANNEL_NAME` to the explicitly approved test channel. Set `RELAY_PROBE` to the installed `agent-relay-probe` executable and `AGENT_RELAY_SOCKET` to that session's Desktop socket. Set `UC2_RELAYFILE_WORKSPACE` to the existing connected Relayfile workspace for the test channel.

```sh
test -n "${UC2_APPROVED_CHANNEL:?Set the approved Slack channel ID}"
test -n "${UC2_APPROVED_CHANNEL_NAME:?Set the approved Slack channel name}"
for uc2_path in \
  "/slack/channels/${UC2_APPROVED_CHANNEL}/messages/**" \
  "/slack/channels/${UC2_APPROVED_CHANNEL}__${UC2_APPROVED_CHANNEL_NAME}/messages/**"
do
  jq -nc --arg path "$uc2_path" '{provider:"slack",resource:$path}' |
    "${RELAY_PROBE:?Set the Relay probe path}" socket-request \
      --socket "${AGENT_RELAY_SOCKET:?Set the Desktop socket path}" \
      --method POST --path /integrations/subscribe
done
```

Have the authorized test operator post exactly `[UC2 SYNTHETIC] intake juniper-001` as a new top-level message. When Relay delivers the `__relay_webhook__` notice to the local session, take its `Relayfile path:` for that message and set `UC2_MESSAGE_PATH` to it. Have the session run this command from the repository root:

```sh
relayfile read "${UC2_RELAYFILE_WORKSPACE:?Set the connected Relayfile workspace}" \
  "${UC2_MESSAGE_PATH:?Set the message path from the matching Relay notice}" |
  env -i PATH="$PATH" node demos/nabis-intake/run.mjs \
    --slack-record "$UC2_APPROVED_CHANNEL" "$UC2_MESSAGE_PATH" > .tmp/nabis-intake/test-slack.json
```

If `relayfile workspace current` already reports the intended connected workspace, run `relayfile read "$UC2_MESSAGE_PATH"` on the left side of the same pipeline.

The adapter checks the channel, timestamp, new human-authored message, and exact trigger before starting the local run. The report retains the channel ID and message timestamp for correlation. Other Slack fields are discarded before the agent handoff. Capture the provider receipt separately from the local JSON to establish Slack delivery. Unsubscribe from the two resources after the rehearsal using the same loop with `--method DELETE`.

## Verification from linuyc

The Node 22.14 replay on 2026-12-02 UTC produced the following local Relay records:

| Handoff                  | Message ID           | Recipient delivery ID    | State |
| ------------------------ | -------------------- | ------------------------ | ----- |
| Router → researcher      | `253780924020191232` | `del_253780924020191233` | read  |
| Researcher → CRM drafter | `253780924435427328` | `del_253780924435427329` | read  |
| CRM drafter → reviewer   | `253780924779360256` | `del_253780924779360257` | read  |
| Reviewer → router        | `253780924989075456` | `del_253780924989075457` | read  |

Both viewers read post `253780925291065344`. Relay returned thread replies `253780925433671680` from `uc2-presenter` and `253780925471420416` from `uc2-teammate`. The review confirmed `update_existing_draft` for `mock-crm-042`, flagged the phone as `unverifiable`, and recorded zero writes.

The synthetic Relayfile adapter run used the canonical Slack record path and got four acknowledged handoffs and shared post `253780924941824000`.

On 2026-12-04 UTC, an authorized test-channel post delivered one synthetic Slack message to the local Relay session. The resulting run recorded four acknowledged handoffs, two viewer replies to the same draft, and zero CRM writes. A second local run used the same stored webhook record to verify direct ingestion of the live record format.
