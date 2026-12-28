# Trajectory: Skip contended terminal retry locks without delaying other workspaces

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 90%
> **Started:** December 5, 2026 at 01:30 AM
> **Completed:** December 5, 2026 at 01:47 AM

---

## Summary

Terminal retry lock-contention source repair committed and locally verified. Busy acceptance/refusal rows remain durable while unrelated workspace refusals progress; all 307 relevant regressions pass. Overall T386 remains pending for fresh CI, formal review and actual native/Engine/reconnect/iPad proof.

**Approach:** Use nonblocking agent/workspace retry admission with unchanged serialized write/backoff handling. Isolate retry-only absent recipients with distinct fake IDs, reproduce starvation on published source, cover four intervening lock scenarios and eventual completion after release. Locked no-default-features library check also passes.

---

## Key Decisions

### Skip contended retry locks while preserving durable outcomes and workspace serialization
- **Chose:** Skip contended retry locks while preserving durable outcomes and workspace serialization
- **Reasoning:** Review 4810266897 exposed indirect starvation through an intervening native acceptance. The initial test could be masked by an ordinary queue drainer; isolating absent synthetic recipients reproduced a pre-fix failure. Native acceptance and refusal retry scans now skip busy agent/workspace locks, with the same centralized write-admission/backoff handling and no pending evidence removal on contention. Four intervening acceptance/refusal lock cases verify later-workspace progress and eventual retry after release.

### Publish busy-lock retry repair after isolated reproduction and complete regression pass
- **Chose:** Publish busy-lock retry repair after isolated reproduction and complete regression pass
- **Reasoning:** The definitive scheduling regression uses absent recipients and distinct IDs across fake servers, eliminating queue-drainer and credential-lookup masking. Published source failed the intervening AcceptanceWorkspace case; repaired source passes all four acceptance/refusal agent/workspace contention cases and eventual retry after release. All 307 delivery/backoff/native/store/alias tests pass; locked no-default-features library check passes with two pre-existing Grok imports. Fresh CI, formal review and native/Engine/reconnect/iPad proof remain pending.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Skip contended retry locks while preserving durable outcomes and workspace serialization: Skip contended retry locks while preserving durable outcomes and workspace serialization
- Publish busy-lock retry repair after isolated reproduction and complete regression pass: Publish busy-lock retry repair after isolated reproduction and complete regression pass

---

## Artifacts

**Commits:** 8fc2df5f9
**Files changed:** 6
