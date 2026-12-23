# Universal owner escalation

- The startup instructions teach immediate escalation with a severity (blocking, urgent or normal) and structured options for fixed answers (yes_no expands to yes/no choices), never a question in chat output. Hosted MCP and the session socket target the same private owner inbox.
- The socket identifies the calling registration or Connect seat. Cloud must verify that credential, choose the owner, and scope status reads to the requesting identity.
- The Trail CLI was unavailable on this machine. The socket tests use a fake Cloud inbox and a fake Connect service. Live delivery depends on the companion server routes.
- 2026-12-21 revival: rebased on main (squashed), added the choices schema shared with #2516's owner_inbox choice ids, refused self-hosted Control rooms (their seat bearer must not reach Cloud).
