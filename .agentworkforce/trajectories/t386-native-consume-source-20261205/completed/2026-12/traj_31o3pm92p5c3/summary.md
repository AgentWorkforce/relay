# Trajectory: Close receipt retry fairness and permanent retirement follow-ups

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 90%
> **Started:** December 5, 2026 at 12:58 AM
> **Completed:** December 5, 2026 at 01:15 AM

---

## Summary

Source follow-ups implemented and locally verified: independent consume retry lane; permanent recipient retirement that survives stale and concurrent merges; corrected generated task link. Overall T386 remains open for fresh CI, formal review and real native/Engine/reconnect/iPad qualification.

**Approach:** Keep per-workspace write serialization and confirmed acceptance gating; merge permanent immutable-recipient retirement keys before read rows. Preserve temporary credential gaps and live-recipient pending evidence. Verified 161 targeted regressions and locked no-default-features library check; regenerate the corrected task summary from its JSON source.

---

## Key Decisions

### Use independent consumption retry lane and permanent recipient retirement tombstones
- **Chose:** Use independent consumption retry lane and permanent recipient retirement tombstones
- **Reasoning:** Keep confirmed acceptance as a consume prerequisite. Retire only on explicit removal, replacement or final alias release, keyed by immutable recipient, origin and session; merge the compact keys monotonically before rows so even concurrent stale additions cannot consume capacity. Missing credentials and offline status remain retryable. Native qualification remains pending.

### Preserve per-workspace write serialization in the scheduling regression
- **Chose:** Preserve per-workspace write serialization in the scheduling regression
- **Reasoning:** A held request legitimately blocks sibling writes on that workspace settlement lock. The corrected regression queues a refusal on an unrelated fake workspace while the original consumption is held, requires terminal failure before release, then requires the consumption to confirm. Both workspaces and all native witnesses are synthetic; no real Engine or provider qualification is implied.

### Publish the tested source follow-ups for independent review
- **Chose:** Publish the tested source follow-ups for independent review
- **Reasoning:** 161 targeted native/store/alias regressions passed with no failures; locked no-default-features library check passed with two pre-existing unused Grok imports. Prior b467 CI is terminal green, but the successor needs fresh normal CI and formal review. Genuine native consume, sender reconnect, foreign-sender and iPad qualification remain pending.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Use independent consumption retry lane and permanent recipient retirement tombstones: Use independent consumption retry lane and permanent recipient retirement tombstones
- Preserve per-workspace write serialization in the scheduling regression: Preserve per-workspace write serialization in the scheduling regression
- Publish the tested source follow-ups for independent review: Publish the tested source follow-ups for independent review

---

## Artifacts

**Commits:** 6075807d2
**Files changed:** 11
