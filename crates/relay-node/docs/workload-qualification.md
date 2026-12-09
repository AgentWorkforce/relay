# Managed WAG qualification

Run this in a disposable gate-only Linux workspace. Record the candidate commits for Relay, Control, the gateway and the Engine. Use two managed Claude Code spawns on the same enrolled node, a separate recipient, and an unrelated agent. Give the recipient and unrelated agent distinct credentials. Use the Control workspace owner or admin browser session for revocation.

The node must already be enrolled and its registration must point to the sandbox RelayCast HTTPS origin. Set `RELAY_WAG_RELAYCAST_RESOURCE` to that origin plus `/v1` in the sandbox daemon configuration. The same exact resource must have `relay:message:send` in the Control issuer policy, gateway and Engine. Keep the existing managed node and agent credentials in their ordinary credential stores. The run does not need the sender's assertion or access token.

## Check the sender and receiver

1. Launch both spawns through the ordinary managed Claude path. Record their distinct Control spawn IDs, invocation IDs and RelayCast worker IDs from the ready spawn records. Wait for both to be ready. The worker ID Control stores must match the RelayCast agent ID the daemon has for that spawn.
2. From a tool running inside the first Claude spawn, send a new DM over its session socket. Use a unique marker for this trial and save the resulting message and conversation IDs. Run the command within the Claude tool's process tree.

   ```sh
   jq -nc --arg to "$WAG_RECIPIENT" --arg text "$WAG_TRIAL" '{to:$to,text:$text}' |
     curl --silent --show-error --unix-socket "$WAG_SESSION_SOCKET" \
       --header 'Content-Type: application/json' --data-binary @- http://relay/send |
     jq -e 'select(.ok == true) | .data | select(.message_id and .conversation_id) |
       {message_id, conversation_id}'
   ```

3. Give the independent recipient only the message ID and trial marker. The recipient reads the delivery using its own credential on the RelayCast origin. `GET /v1/deliveries/by-message/{messageId}?include_workload_sender=true` must return the ready record's sender agent ID and `workload_sender` with exactly `issuer` and `subject`. The issuer must be the one registered for the sandbox. The private owner ID, Control workspace ID and spawn ID must be absent from the workload payload. The same read without the opt-in must omit `workload_sender`; the unrelated agent's opted-in read must return 404.
4. The recipient checks that the conversation ID appears for this sender in `GET /v1/dm/conversations`. After normal delivery acknowledgment, find the same message in `GET /v1/dm/{conversationId}/messages?include_workload_sender=true`. Verify its issuer and subject still match. Have the second spawn send a different marker to the same recipient and repeat the opted-in read. Its workload subject and sender agent ID must differ from the first spawn's.
5. From the same origin as the sandbox Control owner or admin browser session, issue `DELETE /cloud/api/v1/workspaces/{workspaceId}/workloads/by-spawn/{firstSpawnId}`. Require 204. Do not terminate either Claude process. From a new tool subprocess of the first spawn, repeat the send with a fresh marker. Require 403 `workload_grant_refused` at the session socket. Give the marker to the independent recipient so it can confirm the refused message is absent. The second spawn must still produce a new workload-attributed delivery. Reading the original first-spawn message in history must still yield its original provenance.
6. For WAG-15, exercise a replacement session listener in the disposable setup. Check that an unrelated same-user process cannot borrow the registered spawn through the replacement listener. If the original Claude process survives the replacement, repeat the revoked-parent subprocess check against the replacement listener. Record the real outcome if the restart terminates a process. A completed restart alone does not establish coverage.

## Record the result

Record the revision, Linux kernel, Claude Code version, case timestamps, HTTP statuses, message IDs, sender agent IDs and the two observed workload subjects. Record the expected non-delivery for the fresh revoked marker using the independent recipient. Keep authorization headers, cookies, node credentials and workload assertions out of the evidence.

The local Linux regression exercises grandchildren, a replacement socket, same-user outsiders, stale recorded process start times and exited callers. A fake process table also covers UID mismatch. The Linux pilot currently compares the kernel peer PID and recorded start time. WAG-15's live coverage includes the listener and revoked-parent subprocess checks above. A send that passed the Engine's authorization check before revocation can still commit. Run the denial check with a fresh request after the 204.
