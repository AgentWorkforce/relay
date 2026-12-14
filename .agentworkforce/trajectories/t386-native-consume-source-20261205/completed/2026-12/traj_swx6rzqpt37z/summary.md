# Trajectory: Keep concurrent registration selection and retirement consistent

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 90%
> **Started:** December 5, 2026 at 01:47 AM
> **Completed:** December 5, 2026 at 01:55 AM

---

## Summary

Concurrent selection/retirement source repairs implemented and verified. Replacement wins over same-scope refresh; scopes displaced by final name or target selection retire monotonically. All 309 relevant tests and locked no-default-features library check pass. Overall T386 remains pending for CI, formal review and native/Engine/reconnect/iPad proof.

**Approach:** Keep replacement registration and token together; subtract final retained scopes from all source registrations after selection, including fast branches and current process-local gate routes. Two regressions failed before repair, then pass in both merge orders alongside token/metadata refresh and retained gate cases.

---

## Key Decisions

### Select scope replacements before refreshes and retire all final displacements
- **Chose:** Select scope replacements before refreshes and retire all final displacements
- **Reasoning:** Both reported merge regressions failed before repair. Scope replacement now keeps its registration/token pair over a same-scope refresh. Final scope subtraction considers base/ours/theirs after name and target selection, including clone branches, and preserves current process-local gate routes. Both merge orders, token/metadata refresh, same-name competing origins and retained gate evidence pass within 309 delivery/backoff/native/store/alias tests. Locked no-default-features library check passed; formal review, fresh CI and actual native/Engine/reconnect/iPad proof remain pending.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Select scope replacements before refreshes and retire all final displacements: Select scope replacements before refreshes and retire all final displacements

---

## Artifacts

**Commits:** b66267984
**Files changed:** 3
