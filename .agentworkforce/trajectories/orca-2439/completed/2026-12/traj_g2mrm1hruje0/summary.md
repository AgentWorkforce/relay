# Trajectory: Verify and fix Orca Codex terminal discovery and idle messaging

> **Status:** ✅ Completed
> **Task:** [2439](https://github.com/AgentWorkforce/relay/pull/2439)
> **Confidence:** 92%
> **Started:** December 14, 2026 at 01:34 PM
> **Completed:** December 14, 2026 at 01:51 PM

---

## Summary

Keep live Codex terminals visible beyond the recent chat list and use their verified queue executable if Relay lacks one.

**Approach:** Reproduced discovery and queue failures with Orca-style launches. Kept existing host and configured CLI preferences, required a trusted live terminal with a matching thread, Codex home and SQLite home for the fallback, and checked idle delivery and local history sync in temporary homes.

---

## Chapters

### 1. Initial work
*Agent: codex-relay-desktop-do-support*
