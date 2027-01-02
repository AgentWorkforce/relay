# T3 UI landing on main

Port the finished inbound T3 UI discovery and delivery from #2363 and #2582 onto main, in one held PR. Source heads: 68fad0b230fdde0d089f8013a05b63edb051fbb1 and e50de87f1c17d74e0a9fe5eb7f6aed6925e5ebf3. Starting main: eb9d1800b.

The current session-facet registry replaces the old central dispatch. Keep the MCP transport and host access plugin, paginated UI discovery, registration alias locks, directory policy, positive archive reconciliation, sender checks and bounded peer traffic. Remove the spike spawn facet, Full access consent, owned-thread file and spawn-only capability gates. Preserve main's native T3 process routes.

Trail is not installed in this session; this tracked note records the scope. The owner explicitly requires a ready PR with merge-train:hold and prohibits merges, releases, deploys and closing the source PRs.

Validation: 52 T3-focused tests passed after review fixes; the real-T3 acceptance test was rerun successfully. Full unit rerun before the final focused regressions: 4896 passed, 24 ignored, one failure in the unchanged Linux PTY test (`terminal_path_requires_the_actual_stdin_device`), which passes in isolation. The final question-filter run passed 192 tests and the channel module passed 15; all test targets compile; contract regeneration/snapshot, changed-file formatting, diff and open-source checks pass. Real T3 0.1.14 live inbound proof passed through an isolated OAuth-authorized native UI thread; evidence is in crates/relay-node/docs/t3-ui-live-proof-20270102.md. The Relaycast side is a local fixture. Disposable authorization sessions were revoked and the isolated server stopped.

Review follow-up: split MCP transport and worktree resolution into cohesive modules to meet the current Rust-Oleum 0.5.0 gate. Addressed owner inbox routing, final pre-send admission, switched-environment aliases, stale directory admission, scoped roster reads, explicit unverified location hints, immutable peer budgets, conservatively bounded roster-outage fallback and pairing/backoff state. The list/read archive predicate difference is intentional and follows the T3 0.1.14 schemas.

Final review fixes: defer multi-Claude aliases and recheck under registration locks; preserve presentation worktrees and refuse stale pairing catalogs; exempt roster type=human; route T3 channel posts individually through sender limits and the final admission check. Documented the terminal peer cap and the crash/re-sign-in receipt window. Real-T3 acceptance was rerun on the final code.
