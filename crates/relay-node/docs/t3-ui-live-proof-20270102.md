# T3 UI live inbound proof — 2027-01-02

The ported Relay core ran against an isolated T3 Code **0.1.14** server on Linux. The server was started from the official `t3@0.1.14` package in a disposable data directory. A temporary client was authorized through T3 MCP OAuth with S256 PKCE and `orchestration:read orchestration:operate` scopes. No existing T3 profile was changed.

The test thread was created through T3's native client RPC, the same backend path used by the web UI. The server reported `createdBy: user`, `creationSource: web`, `runtimeMode: approval-required`. This was a real T3 thread, not the MCP fixture.

`live_t3_ui_inbound_delivery` used the real Relay core's discovery, manual registration, message handling and settlement with the real T3 MCP transport. The Relaycast service was the local test fixture, so this does not claim production cloud connectivity or authenticated outbound replies from T3.

Captured test output from the final rerun after the channel, human-sender and directory review fixes:

```text
LIVE discovered title="Relay live inbound proof" target=3962e6ab-d6cf-4665-9af4-6259ebebc086/thread:project:4e6e2256-27ee-4f37-bc83-00758ea00711:6a3e083e-49bd-41eb-be52-89d30b0d9e9e
LIVE registered @t3-live-recipient (local Relaycast fixture)
LIVE delivery del_4 acked; repeated Relay delivery settled without resend
LIVE T3 transcript contains exactly one T3_RELAY_LIVE_c5068188-57eb-49a2-9e94-773c627c6bd9; user/web origin and approval-required mode preserved
test relay::harness::t3::tests::live_t3_ui_inbound_delivery ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4925 filtered out; finished in 1.88s
```

The final assertion reads the real T3 transcript and counts the unique message marker. The duplicate Relay delivery leaves one transcript item. The assertion also checks that the thread's user/web origin and approval-required mode are unchanged. This proof covers inbound reception; it does not depend on model execution or a model-generated reply.

Reproduction and credential-handling instructions: [T3 UI integration](t3-ui.md#validation). Credentials and raw server logs are not part of this artifact.

Cleanup: all disposable T3 authorization sessions were revoked and the isolated server was stopped after the proof.
