# Trajectory: Close stale native read admission after independent review

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 90%
> **Started:** December 5, 2026 at 12:33 AM
> **Completed:** December 5, 2026 at 12:46 AM

---

## Summary

Completed the initial 18-finding source repair pass for PR2352 in c81a54c07. Both two-handle stale-admission tests failed before the fix and passed after update_latest. Current/forwarding aliases retain the bound recipient credential; removed aliases cannot submit. Added typed retryable save failures, provider executable fences, separate helper trust, bounded hashing, complete replay comparison, CLI failure cases and sandbox reach. Regression: 304 passed, zero failed, one existing live-Cursor test ignored because no running session. No-default-features cargo check passed with two warnings in untouched Grok imports. Review replies, fresh normal CI and independent re-review follow this source checkpoint. Native Engine/reconnect/isolation and iPad qualification remain pending under issue2344; no task acceptance, SLA, release or deployment clearance.

**Approach:** Reproduced the independent review finding before editing its production path, then repaired all applicable initial feedback with focused protocol and multi-handle regressions. Preserved the original recipient, session, acceptance turn and stable consumption identity. All heavy checks ran through the shared queue; no actual provider, credential or shared-service changes.

---

## Key Decisions

### Apply latest-store admission and address all 18 initial review threads in one tested source revision
- **Chose:** Apply latest-store admission and address all 18 initial review threads in one tested source revision
- **Reasoning:** Two independent store handles reproduced false successful admission after recipient replacement and conflicting binding: both regressions failed at 74e86ea5. Admission now uses update_latest and distinguishes retryable save errors. Current and forwarding aliases retain their own immutable recipient credential, server executable trust is fenced after the wait, helper proof defaults closed, read hashing is bounded per request, sandbox reach includes consume, and CLI/protocol error tests cover missing tickets and incomplete replay bodies. No native or iPad qualification is inferred.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Apply latest-store admission and address all 18 initial review threads in one tested source revision: Apply latest-store admission and address all 18 initial review threads in one tested source revision

---

## Artifacts

**Commits:** c81a54c07
**Files changed:** 14
