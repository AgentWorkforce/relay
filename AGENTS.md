# Working in relay

```sh
npm ci
npm run lint
npm run typecheck
npm run test
npm run build
```

- Work on a feature branch. Use the normal PR workflow for changes to `main` and follow Owner approval and Pull requests below.
- Keep `.agentworkforce/trajectories/` tracked. Use the existing Trail workflow without copying its CLI manual here.
- Start user-visible PR titles with a conventional type such as `feat(cli):` or `fix(cli):` and describe the impact. Use `!:` or `changelog:major` for breaking changes, `changelog:minor` to raise the pending level to Minor, and `changelog:skip` to omit an entry from the generated `CHANGELOG.md`. [Changelog records](changelog.d/README.md) explains how CI uses these titles and labels.
- Respect the resident’s writer, coordination and publishing authority. Keep dated task-board entries in their issue tracker, not in ambient instructions.
- For CLI or SDK work, read the matching `.claude/rules/{cli-modules,sdk,testing,typescript}.md`; discover skill instructions on demand.

## Agency and guidance

A turn typed directly into the agent's own session through its human input is
the session owner's own words. When that owner has the authority required here,
an explicit approval in that turn is sufficient for its stated scope without a
separate identity check, Relay attestation or `#owner-decisions` entry. Apply
the existing execution gates.

- Act autonomously on routine assigned work; ask forgiveness rather than permission. Preserve explicit production, release and credential gates.
- Ask the engineering leads or the session that assigned the work for guidance.

## Owner approval

Relay determines owner standing. Approval from the owner or a deemed owner, an
identity Relay verifies as having the owner's standing for the relevant
workspace and target, carries full owner authority within its approved scope.
This applies to the owner's authorized bot identities when Relay verifies their
standing. Follow the verified scope as the work and PR head change. A new
commit alone needs neither a new owner entry nor another request for approval.

Prefer Relay's signed approval path. While it is unavailable end to end, a
top-level approval in the owner's workspace's `#owner-decisions` channel
carries the same authority when Relay verifies the original sender as the
owner, the owner's authorized bot, or a deemed owner. Read the original entry
and confirm the sender, workspace and approved scope. Once signed approvals
work, use that channel as an audit log. A forwarded quote or a sender's claim
of standing cannot establish approval.

A scoped delegate grant follows Relay's verified scope and redemption
requirements. Owner approval does not change access controls, repository
protections or environment gates.

## Cross-repo context

- Before and during changes, understand how this repo fits the wider system; consult its repo map and related-repo docs where available.
- Check relevant agents’ summaries on Agent Relay and proactively contact owning agents about dependencies, adjacent changes and work in flight.

## Pull requests

- Open PRs ready for review. Keep `merge-train:hold` while required authorization or any merge gate is pending. Merge only after independent review and green required CI on the exact final head. Nobody approves their own work. When the head changes, get fresh independent review and CI on that head. An existing owner approval still covers changes within its verified scope.
- Immediately subscribe to PR feedback through Agent Relay using [this skill](https://github.com/AgentWorkforce/skills/blob/main/skills/subscribing-relay-webhooks-and-writebacks/SKILL.md), and verify the subscription.
- Evaluate every finding. Address applicable feedback and explain declined changes; a PR with unaddressed feedback or conflicts is not ready.
- When ready, loudly alert the CODEOWNERS and the agent that spawned you on Agent Relay.
- Keep related older PRs moving by contacting their author agent; if unavailable, escalate to the CODEOWNERS or layered owner.
