# Trajectory: Fix full-access Codex spawn approvals

> **Status:** ✅ Completed
> **Confidence:** 80%
> **Started:** December 6, 2026 at 11:28 PM
> **Completed:** December 6, 2026 at 11:36 PM

---

## Summary

Set thread-scoped Codex approval defaults for full-access starts and forks. Route permission prompts to verified requesters and send user-input notices through the owner route.

**Approach:** Compare Codex source and installed app-server behavior, then cover start, fork, requester lookup failures, and owner-only choices in Relay tests.

---

## Key Decisions

### Use thread-scoped dotted Codex overrides
- **Chose:** Use thread-scoped dotted Codex overrides
- **Reasoning:** A nested MCP override replaced the configured transport in Codex 0.154. Dotted keys preserve the transport and set just the tool approval defaults.

### Retry an undeliverable requester approval
- **Chose:** Retry an undeliverable requester approval
- **Reasoning:** A failed lookup, a reused name, or a disabled requester approval setting must not turn an agent permission prompt into an owner DM. The pending request can expire to the harness denial.

---

## Chapters

### 1. Work
*Agent: default*

- Use thread-scoped dotted Codex overrides: Use thread-scoped dotted Codex overrides
- Retry an undeliverable requester approval: Retry an undeliverable requester approval
