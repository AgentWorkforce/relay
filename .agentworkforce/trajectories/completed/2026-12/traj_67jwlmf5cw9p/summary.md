# Trajectory: Fix full-access Codex spawn approvals

> **Status:** ✅ Completed
> **Confidence:** 80%
> **Started:** December 6, 2026 at 11:28 PM
> **Completed:** December 6, 2026 at 11:56 PM

---

## Summary

Implement full-access Codex starts, forks and cold resumes, and deliver spawned permission prompts to their verified requester.

**Approach:** Verify Codex config semantics against the installed app server and cover the access policy, requester routing, and launch recovery in Relay tests.

---

## Key Decisions

### Use thread-scoped dotted Codex overrides
- **Chose:** Use thread-scoped dotted Codex overrides
- **Reasoning:** A nested MCP override replaced the configured transport in Codex 0.154. Dotted keys preserve the transport and set just the tool approval defaults.

### Retry an undeliverable requester approval
- **Chose:** Retry an undeliverable requester approval
- **Reasoning:** A failed lookup, a reused name, or a disabled requester approval setting must not turn an agent permission prompt into an owner DM. The pending request can expire to the harness denial.

### Reapply the recorded launch policy on cold resume
- **Chose:** Reapply the recorded launch policy on cold resume
- **Reasoning:** Codex restores its approval policy from thread history but reloads runtime tool defaults. Save the effective launch access with the spawn and read tool configuration again when the thread is unloaded.

---

## Chapters

### 1. Work
*Agent: default*

- Use thread-scoped dotted Codex overrides: Use thread-scoped dotted Codex overrides
- Retry an undeliverable requester approval: Retry an undeliverable requester approval
- Reapply the recorded launch policy on cold resume: Reapply the recorded launch policy on cold resume

---

## Artifacts

**Commits:** b9b64020e, 8df948194, 03338f484, bd4b7b4aa
**Files changed:** 28
