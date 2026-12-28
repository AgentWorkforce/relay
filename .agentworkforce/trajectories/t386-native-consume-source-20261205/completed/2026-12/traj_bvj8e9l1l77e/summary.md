# Trajectory: Replace threshold-sensitive PowerShell stdin fixture

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 85%
> **Started:** December 5, 2026 at 04:33 AM
> **Completed:** December 5, 2026 at 04:39 AM

---

## Summary

Deterministic T3 stdin fixture source repair committed; 12 runner/T3 tests pass locally. Repeated Windows timeout and owner diagnosis recorded. Actual Windows CI, formal review and genuine native/iPad qualification remain pending.

**Approach:** Use the already-built native test executable as an exact echo child. Read stdin to EOF, frame the complete payload apart from libtest output, and require unchanged 15-second deadline, successful exit, empty stderr and exact input bytes. Production runner behavior remains unchanged.

---

## Key Decisions

### Replace PowerShell echo dependency with a deterministic native test child
- **Chose:** Replace PowerShell echo dependency with a deterministic native test child
- **Reasoning:** Two Windows jobs failed the unchanged inherited stdin test at its 15-second deadline. Windows T3 owner independently reproduced the second timeout and recommends a deterministic child. The portable self-test executable child reads stdin until EOF and emits framed exact 13,000 bytes; assertions require code0, empty stderr and exact input. No shell, timeout widening or production runner change. All 12 runner/T3 tests pass locally; actual Windows CI remains required.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Replace PowerShell echo dependency with a deterministic native test child: Replace PowerShell echo dependency with a deterministic native test child

---

## Artifacts

**Commits:** 4a3ed41e7
**Files changed:** 2
