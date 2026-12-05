# Trajectory: Implement the T386 explicit helper-read producer source

> **Status:** ✅ Completed
> **Task:** [2344](https://github.com/AgentWorkforce/relay/issues/2344)
> **Confidence:** 85%
> **Started:** December 5, 2026 at 12:23 AM
> **Completed:** December 5, 2026 at 12:27 AM

---

## Summary

Completed the source implementation and local fixture phase for issue 2344 on commit 963c032ca: explicit trusted helper read, provider-confirmed consuming turn, sealed original ingress and text, strict durable consumption admission, stable original-scope retry and failure recovery. Mac regression run: 201 passed; focused run: 35 passed. No-default-features cargo check passed with two unused-import warnings in untouched harness/grok.rs. Linux image-proof test added but awaits Linux CI. Review, normal CI, an isolated actual Engine plus owned disposable native session, sender reconnect/foreign-sender proof, and iPad Accepted/Read cases remain pending. This source-phase completion does not complete T386, claim runtime task acceptance, or authorize a release/deploy.

**Approach:** Used Engine c1bcf455 contract and route source; tested real Core and HTTP loopback with commit-then-lost-response fault and recipient store/Core reopen. Current provider/kernel proof is required for new reads; already-admitted evidence can retry after restart. GET, native acceptance, replies and generic output cannot create a read assertion. Kept unsupported states unknown, no shared-service or credential changes.

---

## Key Decisions

### Use a separate trusted helper read acknowledgment with provider-confirmed consuming turn and a durable outbox
- **Chose:** Use a separate trusted helper read acknowledgment with provider-confirmed consuming turn and a durable outbox
- **Reasoning:** The original producer owner confirmed that no source or accepted runtime task exists. Root took source custody on main 19f7558. This trajectory starts retrospectively after implementation and initial fixture checks, before the first commit. Engine c1bcf455 requires a separate explicit action; native acceptance, GET, generic output and replies cannot supply it. Same-process seals bind original ingress plus text; the helper acknowledges only after complete output and flush. Exact evidence retries preserve identity and original scope after restart. Actual Engine/native qualification and iPad cases remain pending; no runtime intake success or live clearance is claimed.

---

## Chapters

### 1. Initial work
*Agent: layered-owner-two*

- Use a separate trusted helper read acknowledgment with provider-confirmed consuming turn and a durable outbox: Use a separate trusted helper read acknowledgment with provider-confirmed consuming turn and a durable outbox

---

## Artifacts

**Commits:** 963c032ca
**Files changed:** 27
