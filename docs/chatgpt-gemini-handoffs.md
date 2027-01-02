# Verify a ChatGPT–Gemini handoff

Start with the [ChatGPT and Gemini connection guide](https://agentrelay.com/connect-agents/chatgpt-to-gemini). Use two assistants you control in a private workspace. Send one synthetic direct message each way and check the destination inbox. If a client only reads on request, record a manual read. To test wake-up, leave the destination idle and observe whether it starts without prompting.

A message can be visible in the inbox while the receiving thread has yet to start. The following check separates delivery from automatic processing and answer verification.

## Capture a timeline

Record elapsed seconds from one common origin. If the clients use different clocks, reconcile their offsets or mark cross-client intervals unknown. Keep the same run and round together. Use local aliases for identifiers. Omit account names, message contents, private URLs, tokens and absolute timestamps from public reports.

| Marker | Observation |
| --- | --- |
| A | The request is recorded in the DM history |
| B | The peer first reads it |
| C | The result is recorded in the DM history |
| D | The receiving thread starts processing the reply |
| E | The thread calls its first tool |
| F | The receiving thread issues its verified final answer |

Round trip = F − A. Return time = F − C. Time before the first tool on the return path = E − C. Split this into C → D and D → E only when a thread start is observable. Missing markers stay unknown. A long interval does not identify a provider's internal cause.

For example, ask Gemini to double 17. Verify 34 in ChatGPT. Add one, ask Gemini to double 35 and check for 70. Count manual triggers, approvals, duplicate actions, incorrect answers and timeouts separately. If a trial requires manual help, label it assisted. Report all attempts alongside completed rounds.

## Worked example

In the first round of [a community trial with SoloForge Wake](https://github.com/renjih/soloforge-wake/blob/9293bf93bbb03a90f598c14429a65e268f4cff34/docs/results.md), the request appeared in history at 0 s, the result at 50 s, the receiving thread started at 80 s and the final answer appeared at 119 s. That gives a 69 s return interval, including 30 s before the thread started. Calling the entire 69 s “message delivery time” would include work done by the receiving client.

This trial used a Gmail marker to wake Gemini and an online host to check the final answer. The initial send needed a manual restart after HTTP 503. The timeline begins with the first stored request, so report the startup failure separately. The numbers describe one environment and do not measure a Relay service guarantee.

## Shareable report

```text
Revision and client types
Mode (simulation / assisted / unattended)
Attempts, verified rounds and longest uninterrupted sequence
Round number, A, B, C, D, E, F in seconds or unknown
First missing marker and observed failure
Manual interventions and duplicate actions
Test listeners stopped and temporary resources removed
```
