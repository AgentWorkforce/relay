# Managed WAG qualification

Run this in a disposable gate-only Linux workspace that implements the [Gate admission contract](https://github.com/AgentWorkforce/relay-control/blob/4eb79236384ed4559ecccd1e47aedfa7bdf713a7/docs/proposals/workload-authorization-gate-intake.md). Record the candidate commits for Relay, Control, RelayGate, the gateway and the Engine. Use two managed Claude Code spawns on the same enrolled node, a separate recipient, and an unrelated agent. Give the recipient and unrelated agent distinct credentials. Use the Control workspace owner or admin browser session for revocation.

The node must already be enrolled and its registration must point to the sandbox RelayGate HTTPS origin. Set `RELAY_WAG_RELAYCAST_RESOURCE` to that origin plus `/v1` in the sandbox daemon configuration. Control must register that exact resource for `relay:message:send`, and RelayGate, the gateway and the Engine must verify it. Keep node and agent credentials in their ordinary credential stores. The managed qualification uses the session socket without extracting the sender's assertion or access token.

## Check the sandbox configuration

1. Confirm the sandbox deployment has separate mTLS client identities for RelayGate's Control launch-binding calls and its private RelayCast send hop. Check the configured trust roots and deployment mappings on the two receivers. Record the sandbox certificate issuer, validity and retirement procedure. Verify the new certificates can overlap during rotation and that retired certificates fail after the overlap, including on connections opened before retirement. Keep private keys and certificate provisioning outside this procedure.
2. In the sandbox contract harness, present a fixture workload token for the same resource through the authenticated Gate hop and directly at the public upstream route. Require the direct call and calls from the wrong mTLS identity or with spoofed gate-identity headers to fail. Verify that a Gate mode or classifier refusal produces no Engine write. Do not use a managed spawn's credential for these harness checks.
3. Record the launch-binding results from the contract harness. Require an introspection credential to be refused at the binding endpoint, an authenticated retry to preserve one binding, and a delayed callback to leave a superseded launch inactive.

## Check the sender and receiver

1. Launch both spawns through the ordinary managed Claude path and wait for them to be ready. Record their distinct Control spawn and invocation IDs. For each spawn, check that the ready record's worker ID matches the Gate registration ID and record the separate upstream RelayCast agent ID from Control's bound launch.
2. From a tool running inside the first Claude spawn, send a new DM over its session socket. Use a unique marker for this trial and save the resulting message and conversation IDs. Run the command within the Claude tool's process tree.

   ```sh
   jq -nc --arg to "$WAG_RECIPIENT" --arg text "$WAG_TRIAL" '{to:$to,text:$text}' |
     curl --silent --show-error --unix-socket "$WAG_SESSION_SOCKET" \
       --header 'Content-Type: application/json' --data-binary @- http://relay/send |
     jq -e 'select(.ok == true) | .data | select(.message_id and .conversation_id) |
       {message_id, conversation_id}'
   ```

3. Give the independent recipient only the message ID and trial marker. Before acknowledgment, the recipient uses its own Gate credential to read `GET /v1/deliveries?include_workload_sender=true`. Match `message.id` exactly, check `message.agent_id` against the bound upstream RelayCast agent ID, and require `message.workload_sender` to contain exactly the registered issuer and the workload subject. RelayGate filters visible delivery items and passes through their upstream `message.agent_id`. The same queue read without the opt-in shows the message without `workload_sender`. Verify that the unrelated agent's opted-in queue does not contain that message ID. [RelayGate queue implementation](https://github.com/AgentWorkforce/relaygate/blob/b784293731b3c546d46c74a0887449db86726af0/src/relaycast.ts#L511).
4. The recipient checks that the conversation ID appears in `GET /v1/dm/conversations`. After normal delivery acknowledgment, find the same message in `GET /v1/dm/{conversationId}/messages?include_workload_sender=true`. Its issuer and subject must match the delivery. Require the unrelated agent's opted-in history request to be refused. Have the second spawn send a different marker to the same recipient and repeat the opted-in read. Its workload subject and upstream sender ID must differ from the first spawn's.
5. From the same origin as the sandbox Control owner or admin browser session, issue `DELETE /cloud/api/v1/workspaces/{workspaceId}/workloads/by-spawn/{firstSpawnId}`. Require 204. Do not terminate either Claude process. From a new tool subprocess of the first spawn, repeat the send with a fresh marker. Require 403 `workload_grant_refused` at the session socket. Give the marker to the independent recipient so it can confirm the refused message is absent. The second spawn must still produce a new workload-attributed delivery. Reading the original first-spawn message in history must still yield its original provenance.
6. For WAG-15, exercise a replacement session listener in the disposable setup. Check that an unrelated same-user process cannot borrow the registered spawn through the replacement listener. If the original Claude process survives the replacement, repeat the revoked-parent subprocess check against the replacement listener. Record the real outcome if the restart terminates a process. A completed restart alone does not establish coverage.

## Record the result

Record the revision, Linux kernel, Claude Code version, case timestamps, HTTP statuses, message IDs, sender agent IDs and the two observed workload subjects. Record the expected non-delivery for the fresh revoked marker using the independent recipient. Keep authorization headers, cookies, node credentials and workload assertions out of the evidence.

The local Linux regression exercises grandchildren, a replacement socket, same-user outsiders, stale recorded process start times and exited callers. A fake process table also covers UID mismatch. The Linux pilot currently compares the kernel peer PID and recorded start time. WAG-15's live coverage includes the listener and revoked-parent subprocess checks above. A send that passed the Engine's authorization check before revocation can still commit. Run the denial check with a fresh request after the 204.
