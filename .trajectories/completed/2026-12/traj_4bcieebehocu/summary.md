# Trajectory: Preserve published Connect rejection compatibility and reduce person lookup log noise

> **Status:** ✅ Completed
> **Task:** 262155428271570944
> **Confidence:** 90%
> **Started:** December 25, 2026 at 10:58 AM
> **Completed:** December 25, 2026 at 11:07 AM

---

## Summary

Restored legacy HTTP 403 not_a_relay_session for every Codex witness refusal while retaining distinct diagnostic reasons. Added published Connect and Rust CLI compatibility coverage, quiet person lookups, and tracked not_registered call sites. Validation passed: 706 Rust tests, 69 Connect tests, and library clippy.

**Approach:** Standard approach
