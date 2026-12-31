# Trajectory: Port OpenIDEA Codex queue delivery to current main

> **Status:** ✅ Completed
> **Task:** 2163
> **Confidence:** 90%
> **Started:** December 31, 2026 at 05:47 PM
> **Completed:** December 31, 2026 at 05:53 PM

---

## Summary

Ported yumengjh's PR #2163 to the current host and queue paths with process, stdio, home and post-probe writer checks. All 40 focused tests passed on macOS. The synthetic 1,280-process lookup used one walk instead of two and two trusted open-file reads instead of four.

**Approach:** Reuse the filtered Codex session scan across host choices, keep caller evidence distinct from lock evidence, and test profile isolation, ownership changes and unrelated process reads.

---

## Key Decisions

### Port yumengjh's #2163 to the current Codex host scanner and share the queue lookup
- **Chose:** Port yumengjh's #2163 to the current Codex host scanner and share the queue lookup
- **Reasoning:** A dedicated process_sessions pass on each queue send would read unrelated process environments. Reuse one trusted-Codex scan across Conductor, the Codex app and OpenIDEA. Verify stdio, the task writer and its home before using a host executable.

---

## Chapters

### 1. Initial work
*Agent: codex-relay-desktop-https-github*

- Port yumengjh's #2163 to the current Codex host scanner and share the queue lookup: Port yumengjh's #2163 to the current Codex host scanner and share the queue lookup
