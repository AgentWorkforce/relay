# Trajectory: Gate native echo fixture behind child-only marker

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 95%
> **Started:** December 5, 2026 at 04:46 AM
> **Completed:** December 5, 2026 at 04:49 AM

---

## Summary

Fixed Cubic review 4811015864 by requiring a dedicated parent-only marker before echo fixture stdin consumption. All 12 runner/T3 tests pass. Direct unmarked exact/nocapture helper exited successfully while its stdin pipe remained open, without echo framing. Prior native fixture Windows job 145676593423 passed 62/0; successor Windows CI and formal review remain pending.

**Approach:** Use a dedicated nonmatching libtest skip filter as child-only marker. Retain run_t3_thread, exact 13,000-byte EOF echo and unchanged 15-second deadline; no production runner or global environment changes.

---

## Key Decisions

### Require a dedicated parent-only echo child marker
- **Chose:** Require a dedicated parent-only echo child marker
- **Reasoning:** Cubic review 4811015864 correctly notes that standard exact/nocapture arguments alone can make a manual helper invocation consume interactive stdin. A dedicated nonmatching libtest skip filter marks the parent invocation without production runner changes or process-global environment mutation. Verify unmarked child exits while stdin remains open, then retain full EOF and exact-byte runner coverage.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Require a dedicated parent-only echo child marker: Require a dedicated parent-only echo child marker

---

## Artifacts

**Commits:** 0c363f86f
**Files changed:** 2
