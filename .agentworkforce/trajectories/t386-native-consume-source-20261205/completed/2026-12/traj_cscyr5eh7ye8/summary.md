# Trajectory: Retire replaced native receipt origins without losing retained scopes

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 90%
> **Started:** December 5, 2026 at 01:20 AM
> **Completed:** December 5, 2026 at 01:26 AM

---

## Summary

Full-scope retirement source repair verified and committed. Same-ID/new-origin replacement retires only the removed scope; unchanged token/gate scope retains pending evidence. Overall T386 remains pending for formal review, fresh CI and genuine native/Engine/reconnect/iPad proof.

**Approach:** Share origin/recipient/session scope subtraction across direct replacement and concurrent registration cleanup. Resolve launch origins through the exact registration. Reproduced the missed retirement before the fix; verified 163 targeted tests and locked no-default-features library check.

---

## Key Decisions

### Retire replacement scopes by origin, recipient and session rather than recipient ID alone
- **Chose:** Retire replacement scopes by origin, recipient and session rather than recipient ID alone
- **Reasoning:** Independent review exposed a valid same-ID/new-origin replacement; the focused regression reproduced one failure before repair. Shared full-scope subtraction now covers direct Store.add and concurrent-registration loser cleanup. Scope resolution uses the exact registration launch route instead of a global ID lookup; retained gate scope and same-scope token refresh must preserve pending evidence. Actual native/Engine/reconnect/iPad qualification remains pending.

### Publish the full-scope retirement repair after regression verification
- **Chose:** Publish the full-scope retirement repair after regression verification
- **Reasoning:** The same-ID/new-origin test failed before repair. All 163 targeted native/store/alias tests now pass, including both replacement paths, stale merges, same-scope token refresh and retained effective gate scope. Locked no-default-features library check passed with two pre-existing Grok imports. Formal review, fresh CI and real native/Engine/reconnect/iPad proof remain pending.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Retire replacement scopes by origin, recipient and session rather than recipient ID alone: Retire replacement scopes by origin, recipient and session rather than recipient ID alone
- Publish the full-scope retirement repair after regression verification: Publish the full-scope retirement repair after regression verification

---

## Artifacts

**Commits:** b6fe851ca
**Files changed:** 5
