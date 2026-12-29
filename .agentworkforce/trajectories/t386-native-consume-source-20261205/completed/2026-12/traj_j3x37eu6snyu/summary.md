# Trajectory: Synchronize retry regressions at explicit lock checkpoints

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 95%
> **Started:** December 5, 2026 at 04:03 AM
> **Completed:** December 5, 2026 at 04:10 AM

---

## Summary

Retry regression synchronization nitpick addressed using explicit one-shot lock checkpoints. Blocking control fails, fixed source passes 309 relevant tests and locked no-default-features library check. Published predecessor 833 CI is green; formal review and genuine native/iPad qualification remain pending.

**Approach:** Replace elapsed-time ordering with bounded Notify checkpoints for matching acceptance/refusal agent/workspace lock attempts. Keep all hook state and code under cfg(test), preserve early notifications and verify the regression rejects reintroduced blocking locks. Production behavior is unchanged.

---

## Key Decisions

### Synchronize each retry case with a one-shot lock-attempt notification
- **Chose:** Synchronize each retry case with a one-shot lock-attempt notification
- **Reasoning:** The review-summary nitpick correctly identified an elapsed-time ordering assumption. A test-only per-Core checkpoint now signals the exact matching acceptance/refusal agent/workspace lock attempt, then unrelated work is enqueued. Notify retains early permits. Reintroducing the old blocking native locks made the checkpoint regression fail in AcceptanceWorkspace; fixed locks are restored for final regression verification. Published 83308f430 CI is terminal green, but Will has submitted no formal review and #2344 has no genuine native/iPad proof.

### Publish deterministic retry-ordering coverage after verification
- **Chose:** Publish deterministic retry-ordering coverage after verification
- **Reasoning:** The checkpoint test fails with old blocking native locks and passes with the existing nonblocking implementation. All 309 delivery/backoff/native/store/alias tests pass; locked no-default-features library check passes with two existing Grok imports. New observer state and hooks compile only under cfg(test); production behavior remains the independently source-closed 833 revision. CI at 833 is terminal green; Will formal review and #2344 native/iPad evidence remain absent. Successor needs normal CI.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Synchronize each retry case with a one-shot lock-attempt notification: Synchronize each retry case with a one-shot lock-attempt notification
- Publish deterministic retry-ordering coverage after verification: Publish deterministic retry-ordering coverage after verification

---

## Artifacts

**Commits:** 2317b8aaf
**Files changed:** 5
