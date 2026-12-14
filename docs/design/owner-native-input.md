# Owner-native input boundary

The owner is identified by the signed-in account, this computer's current
node claim, the registration's workspace, and the person's immutable
Relaycast agent ID. Sender names, hostnames (including EC2 hostnames),
provider labels, roster descriptions and quoted approval text have no role.
Classification is independent of the availability of a native transport.

An owner message contains the original text and attachments as native user
input, without the peer wrapper or peer authority note. An unavailable
route waits or reports its explicit refusal; it cannot use a peer injector.
Ordinary peers keep their existing attribution and permission rules.
Socket-reply harnesses retain their native threaded reply command and parent
authorization. This adds no peer attribution or peer authority disclaimer.

One session shape has no owner route at all: a person's own Claude session,
not spawned, whose running process positive evidence shows a host process
owns its input (an Agent SDK entrypoint, `-p`/`--print`, or a
`json`/`stream-json` input pipe, as the Claude desktop app drives its Code
chats), with nothing at its managed headless descriptor path. The mobile
plugin cannot submit there (`claude_mobile_plugin::native_input_supported`),
and refusing would lose the owner's message for good. Before any selection, a
fresh owner message to such a session is classified as a peer's and takes its
inbox route, with peer framing. An unreadable command line or a missing
terminal alone is not evidence, nor is an ambiguous registry entry; each
keeps today's classification. A delivery already selected (a pin, a
write-ahead fence or an unsaved selection) never takes this branch.

An Antigravity conversation the person opened themselves, not spawned
through `agy`, has no owner route either: Antigravity's `language_server`
owns its input, and Relay reaches it only through its lifecycle hooks' inbox.
A fresh owner message to it is likewise a peer's and takes that inbox, under
the same rule that a delivery already selected never does. A spawned `agy`
conversation keeps its native owner route.

## Owner-operated bots

`CloudAccess::attest_owner_input` is an internal account-adapter boundary,
not a session-socket method or a sender-controlled field. Its default is
unsupported. An account adapter must obtain a positive verdict from
authenticated platform state establishing an active owner-operated bot
subscription, pinned to the exact owner user, workspace and immutable
sender agent. It must verify the stored message, recipient agent and exact
recipient session. A generic Grok process or a workspace leader is not that
binding.

Core matches all six binding fields, requires a positive expiry no more
than 60 seconds away, and rechecks account, identity generation, node claim,
recipient registration and expiry at hand-over. The original sender ID,
address and delivery/message IDs remain on the structured delivery and
native route. A bot verdict does not let a bot answer permission prompts
as the person or redeem approval, deployment or release gates.

The method returns the internal typed OwnerInputVerdict:

- Verified(OwnerInputAttestation) requires the exact binding and valid expiry.
- NotOwner means the authenticated platform proved no current or historical
  owner-bot root; a fresh message may use ordinary peer handling.
- Refused means the platform rejected the exact binding or owner-root
  eligibility. Fresh input refuses without peer framing, and a durable
  selection prevents a later missing/negative verdict from downgrading it.
- Unavailable means a network, timeout, decoding, validation or dependency
  failure. Verification waits; no input is submitted as owner or peer.
- Unsupported is an explicit legacy account-adapter policy, and the default
  trait result. It preserves fresh peer behavior when that adapter implements
  no bot classification. A previously verified native delivery still waits.
  An adapter must never use Unsupported or NotOwner for a failed lookup.

Core also waits on a malformed positive binding or invalid expiry. A selected
delivery remains native-required even if its direct-message routing fields
change; admission refuses that changed route instead of becoming peer input.
If a crash left only the provisional write-ahead fence, a fresh definitive
negative or unsupported verdict refuses the unresolved delivery. A transient verdict
leaves it waiting until verification succeeds or the delivery expires.

No production implementation of this account method is included here.
Platform and Desktop maintainers must wire the authenticated owner-input
attestation contract into it. The Cloud endpoint's owner_bot, not_owner_bot
and refused responses map to Verified, NotOwner and Refused. Authentication
or membership rejection maps to Refused; transport/server/parse failures map
to Unavailable. Adapter errors carry no provider response or credential text.
Until that adapter is installed, explicit Unsupported retains the fresh
legacy peer policy above. This is not a claim that live bot input is fixed.

## Retry and session guarantees

Before handing new native input over, Core durably pins the delivery to
its recipient, session, message and sender. The pin grants no authority.
Selection is saved during classification before another asynchronous lookup
can fail. A missing repeat verdict waits instead of permanently refusing a
previously verified sender; a proven account or ownership change still refuses.
The input verifier carries explicit waiting or permanent-denial outcomes.
Mobile admission uses that result and the captured human owner binding, rather
than treating an unavailable lookup as a permanent rejection. An input lease
that expires during native preparation waits before submission. Existing
provider acceptance, in-doubt and refusal receipts retain their meanings.
Native admission carries a typed waiting/permanent-denial verdict through
provider preflight. A retryable pre-send denial leaves Codex Unsent and
releases OpenCode's unsent attempt; it creates no terminal refusal. The
Claude input writer rechecks after its process-wide write lock, and mobile
admission rechecks after acquiring its journal lock, before adding input.
Spawned Codex checks after provider setup immediately before `turn/start`,
`turn/steer` or `turn/interrupt`;
Grok carries the guard through its route lock and ACP initialize/load to
`session/prompt`, and Devin checks before its control-socket write. A Windows
pipe checks after any previous writer finishes, before handing over new bytes.
Facets without a final guarded route fail closed.
Once a write begins, its partial-write/in-doubt contract still applies.
If a later proof expires or is revoked, retries wait for verification;
they cannot become peer input. A changed session or message cannot reuse
the pin. Store merges retain unresolved pins across legacy writers. The
bounded journal refuses new pins when full instead of evicting unresolved
ones. Native pins retain the exact terminal outcome until Relaycast acknowledges
the item, even if the bounded ordinary history evicts its ID. An injected,
in-doubt or refused native item cannot turn into a fresh submission while
its acknowledgement is outstanding. Successful acknowledgement retires its
exact recipient/message pin; complete queue reads also confirm removal.
Both locked save paths reject an over-cap union from concurrent writers,
and a failed pin admission rolls back its transactional store edit. Before
classification begins, Core writes an immutable, private selection record in
`owner-native-required/`. Core persists its positive classification before
saving the main store pin. That record survives a restart and requires fresh
authority; it grants none. A completed definitive negative removes its own
provisional record. An interrupted classification conservatively waits for
verification, even when its sender might eventually prove to be an ordinary
peer. A transient verification failure waits without submitting either route.
Successful pin persistence removes the sidecar; a complete authenticated queue
snapshot can retire pre-read sidecars confirmed absent.
Recipient removal and confirmed absence from a complete authenticated pending
queue retire pins using monotone hashed keys, so stale writers cannot revive
them. Expired aliases, explicit alias removal and displaced registrations
retire their scopes in the same save. When the same recipient can still read
its queue, scope retirement keeps the receipt slot until acknowledgement or
confirmed queue absence, including a provider write still in flight. Permanent
recipient removal releases the slot and preserves the retirement key, even for
pins supplied later by stale store writers. Re-enrollment gets a fresh local
instance nonce, which grants no sender authority.
Only pins captured before that queue read are considered. Completeness
uses the raw server row count and unique raw delivery IDs. An undecodable
row with an ID remains pending for cleanup; an unknown or duplicate ID makes
absence unprovable. Complete delivery ordering also requires every row to
decode. Malformed rows cannot turn a full or short page into evidence that
unknown work disappeared.

Existing mobile receipts are observed before new authority is requested.
Native continuation keeps its existing exact-turn settlement lane and
provider receipt journals. A spawned harness that disappears before
hand-over returns waiting instead of using the ordinary injector.
An active managed OpenCode spawn uses its guarded native provider path
independently of mobile continuation and new-spawn settings. Spawned Devin
uses its verified ACP host without an inbox or remote fallback. A definitively
unsupported owner route refuses promptly, allowing later peer DMs to proceed;
a host-owned Claude session's fresh owner message is a peer's (above).

## External headless receivers

An external managed Claude registration can expose the private, exact-session
FIFO and durable provider receipts described in
[Managed native headless input](managed-native-headless.md). Core discovers
that channel independently of spawn enablement, without fabricating a spawn
record. The descriptor identifies a local transport; authenticated owner or
owner-bot verification still decides whether input may enter it. Peers keep
their existing route.

Core rechecks admission after the writer lock and before any byte. A matching
provider receipt proves acceptance; FIFO acceptance alone does not. Missing
or uncertain receipts after a possible write never replay through another
route. Without a selected managed hand-over, existing native routing remains
available: a listening Claude mobile plugin with handoff enabled can still
enqueue the owner turn. The native-route refusal
(`InjectOutcome::Refused` with an unsupported-session reason) is returned only
when no other native route is available; it is distinct from the adapter's
`OwnerInputVerdict::Unsupported`. Prior or uncertain managed attempts never fall through. The task socket's sender label is not
authentication. Receiver installation, reviewed release pins and a live
operator round trip remain integration requirements; this source change
publishes or deploys none of them.

Regression fixtures distinguish synthetic platform verdicts from live
evidence. They cover EC2 and desktop addresses, trusted and forged bots,
expiry and binding mismatches, restart pins, missing routes, and the real
Claude launcher/input pipe using a fake stream-json child. Existing Codex
native wire and receipt tests cover its adapter boundary.
