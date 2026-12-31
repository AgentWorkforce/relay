//! In-memory state, identity types, listing cache, and error helpers for messaging.

use super::{acks, EXACT_MISS_TTL};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::cloud_session::CloudAccount;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::workspace::{Secret, Workspace};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// A conversation that proved an exact address: the agent it proved and
/// when.
#[derive(Clone, Debug)]
pub(super) struct Proven {
    pub(super) conversation: String,
    pub(super) agent_id: String,
    pub(super) at: Instant,
}

pub(super) const DETAILS_KEPT: usize = 2_000;
/// How long a conversation listing is used again without reading it:
/// longer than the apps' follow interval (9 s), so following reads only
/// the conversation's page, and half the [`EXACT_MISS_TTL`].
pub const LISTING_TTL: Duration = Duration::from_secs(30);
/// A listing longer than this is not kept.
pub(super) const LISTING_KEPT: usize = 1_000;

/// Your relay identity in one Cloud workspace.
#[derive(Clone, Debug)]
pub struct PersonIdentity {
    pub name: String,
    /// Relaycast's immutable agent id for this signed-in person's identity.
    pub agent_id: String,
    pub token: Secret,
    pub base_url: String,
}

/// The name your own messaging identity enrols under at relaygate on a
/// gate-only install: `person-` and the first 16 hex digits of the sha256
/// of your Cloud user id (the owner hash agents already publish,
/// [`crate::relay::people::identity_hash`]), e.g. `person-c6c289e49e9c05b2`
/// for `user-1`. It is the same on every enrolment, so registering again
/// (same name, same recovery proof) keeps the same agent, and it names no
/// account detail. It never starts with relaygate's reserved `ctl:`.
pub fn gate_person_name(user_id: &str) -> String {
    let hash = crate::relay::people::identity_hash(user_id);
    format!("person-{}", &hash[..16])
}

/// Whether `workspace` is the Relaycast workspace `identity` sends in. The
/// identity is minted for the signed-in account's Cloud workspace, whose
/// Relaycast key is `account_key`: the daemon's workspace is that one only
/// when it uses the same key on the identity's origin. A CLI workspace on
/// the same origin (two workspaces on `cast.agentrelay.com`) is another
/// workspace, so its roster proves nothing about your sends. A gate-only
/// workspace has no key: it is yours when your identity enrolled at its
/// gate.
pub(super) fn is_identity_workspace(
    identity: &PersonIdentity,
    workspace: &Workspace,
    account_key: Option<&Secret>,
) -> bool {
    if workspace.is_gate_only() {
        return workspace.base_url == identity.base_url;
    }
    workspace.base_url == identity.base_url && account_key == Some(&workspace.key)
}

/// The person identity is registered in the team Relaycast workspace, even
/// though it uses its own agent token. Fall back to that token only while no
/// matching team workspace is available (for example during startup, or
/// while the daemon uses a CLI workspace that is not the account's).
pub(super) fn person_workspace_scope(
    identity: &PersonIdentity,
    workspace: Option<&Workspace>,
    account_key: Option<&Secret>,
) -> WorkspaceScope {
    match workspace.filter(|workspace| is_identity_workspace(identity, workspace, account_key)) {
        Some(workspace) => {
            WorkspaceScope::credential(&workspace.base_url, &workspace.key, "this workspace")
        }
        None => WorkspaceScope::credential(
            &identity.base_url,
            &identity.token,
            "your messaging workspace",
        ),
    }
}

/// What messaging remembers in memory.
#[derive(Default)]
pub struct MessagingState {
    /// `(account key, identity)`: the identity belongs to one signed-in
    /// person in one Cloud workspace on one site.
    pub(super) identity: Option<(String, PersonIdentity)>,
    /// When the identity enrolled at relaygate (gate-only), its recovery
    /// proof and when its `rg_` token is due for renewal.
    pub(super) gate: Option<crate::relay::store::GateEnrolment>,
    /// The identity's `rg_` token relaygate rejected (401): never handed
    /// out again, while the identity and its renewal timing are kept,
    /// until an enrolment issues another.
    pub(super) refused: Option<Secret>,
    /// Conversation ids by `(identity name, endpoint key)`: search hints only.
    pub(super) conversations: HashMap<(String, String), String>,
    /// The last conversation listing, for [`LISTING_TTL`].
    pub(super) listing: Option<KeptListing>,
    /// How many times the kept listing was dropped on purpose (not by
    /// expiry): a listing read while it changed is not kept.
    pub(super) listing_drops: u64,
    /// The conversation that last proved each exact address, by the same
    /// key as `misses`: trusted for [`PROOF_TTL`] while its peer is the
    /// agent proved.
    pub(super) proven: HashMap<(String, String, String), Proven>,
    /// Exact-address lookups that found no proof, by `(workspace, identity, endpoint key)`.
    pub(super) misses: HashMap<(String, String, String), Instant>,
    /// The conversations an exact-address lookup read without finding
    /// proof, by the same key as `misses` and then conversation id.
    pub(super) checked: HashMap<(String, String, String), HashMap<String, Checked>>,
    /// `GET /v1/messages/{id}` answers, scoped to the credential that read them.
    pub(super) details: HashMap<(String, Secret, String), Value>,
    /// Ids of your queued deliveries already seen by a history read: a new
    /// one is a reply that may be the proof a lookup lacked.
    pub(super) seen_deliveries: HashSet<String>,
    /// Conversation reads waiting their turn, by `(base url, identity
    /// name)`: an entry is there while that identity's reads are settled.
    /// The task settling them is marked by the number beside its queue.
    pub(super) settling: HashMap<(String, String), (u64, Vec<acks::ConversationRead>)>,
}

impl MessagingState {
    /// A reply or a send may be the proof a lookup lacked: lookups run
    /// again, and a conversation whose listing cannot show that it changed
    /// is read again. `key` limits this to one lookup. Either may also
    /// start a conversation: the kept listing is dropped.
    pub(super) fn forget_misses(&mut self, key: Option<&(String, String, String)>) {
        self.drop_listing();
        match key {
            Some(key) => {
                self.misses.remove(key);
                if let Some(checked) = self.checked.get_mut(key) {
                    checked.retain(|_, c| c.marked);
                }
            }
            None => {
                self.misses.clear();
                for checked in self.checked.values_mut() {
                    checked.retain(|_, c| c.marked);
                }
            }
        }
    }

    /// Forgets everything, as on sign-out or another account. A listing
    /// still being read is not kept afterwards.
    pub(super) fn reset(&mut self) {
        let drops = self.listing_drops;
        *self = MessagingState::default();
        self.listing_drops = drops + 1;
    }

    /// Drops the kept listing on purpose: a listing whose read started
    /// before this is not kept when it arrives.
    pub(super) fn drop_listing(&mut self) {
        self.listing = None;
        self.listing_drops += 1;
    }

    /// The listing `key` read less than [`LISTING_TTL`] ago.
    pub(super) fn kept_listing(&mut self, key: &ListingKey) -> Option<Vec<Listed>> {
        let kept = self.listing.as_ref()?;
        if kept.key == *key && kept.at.elapsed() < LISTING_TTL {
            return Some(kept.conversations.clone());
        }
        self.listing = None;
        None
    }

    /// Keeps a listing whose read started when [`Self::listing_drops`] was
    /// `drops`; if the listing was dropped since, the answer is older than
    /// the drop and is not kept.
    pub(super) fn keep_listing(&mut self, key: ListingKey, conversations: &[Listed], drops: u64) {
        if drops != self.listing_drops {
            return;
        }
        self.listing = (conversations.len() <= LISTING_KEPT).then(|| KeptListing {
            key,
            at: Instant::now(),
            conversations: conversations.to_vec(),
        });
    }
}

/// What `/v1/dm/conversations` said of a conversation that was read without
/// finding proof. Relaycast lists each conversation with its last message
/// (`last_message`: id, text, sender, time), so while the listing says the
/// same nothing new can be in it. A server that lists no last message
/// cannot show a change: such a conversation is read again after
/// [`EXACT_MISS_TTL`], or when a reply arrives.
pub(super) struct Checked {
    listing: String,
    pub(super) marked: bool,
    at: Instant,
}

impl Checked {
    pub(super) fn of(listed: &Listed) -> Checked {
        Checked {
            listing: listed.listing.clone(),
            marked: listed.marked,
            at: Instant::now(),
        }
    }

    /// Whether reading the conversation listed as `now` again would only
    /// read what this check already read.
    pub(super) fn covers(&self, now: &Checked) -> bool {
        self.listing == now.listing && (self.marked || self.at.elapsed() < EXACT_MISS_TTL)
    }
}

/// Whose conversation listing it is: the account (site, Cloud workspace,
/// user), the identity name, and the Relaycast origin and token it was read
/// with. A refused and replaced token reads its own.
pub(super) type ListingKey = (String, String, String, Secret);

/// A conversation listing as read, for [`LISTING_TTL`].
pub(super) struct KeptListing {
    pub(super) key: ListingKey,
    pub(super) at: Instant,
    pub(super) conversations: Vec<Listed>,
}

/// One 1:1 conversation of the listing, without its last message: its id,
/// type and participants, and a digest of how it was listed ([`Checked`]).
#[derive(Clone)]
pub(super) struct Listed {
    pub(super) conversation: Value,
    listing: String,
    pub(super) marked: bool,
}

impl Listed {
    pub(super) fn of(conversation: &Value) -> Listed {
        let participants = match conversation["participants"].as_array() {
            Some(list) => list
                .iter()
                .map(|p| json!({"agent_id": p["agent_id"], "agent_name": p["agent_name"]}))
                .collect(),
            None => Value::Null,
        };
        Listed {
            conversation: json!({
                "id": conversation["id"],
                "type": conversation["type"],
                "participants": participants,
                "participant_names": conversation["participant_names"],
            }),
            listing: format!("{:x}", Sha256::digest(conversation.to_string())),
            marked: conversation
                .get("last_message")
                .is_some_and(|last| !last.is_null()),
        }
    }
}

/// One message as a conversation shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, schemars::JsonSchema, Deserialize)]
pub struct DirectMessage {
    pub id: String,
    pub sender: String,
    pub sender_id: Option<String>,
    pub sender_address: Option<String>,
    pub text: String,
    pub created_at: Option<String>,
    pub thread_id: Option<String>,
    pub mine: bool,
}

/// The code of a read refused here, without reaching Relaycast, because
/// the workspace's pause started during the pass.
pub(super) const PAUSED: &str = "relaycast_paused";

/// A read as you refused while the workspace's Relaycast pause lasts, with
/// the time left as the error's `Retry-After`.
pub(super) fn paused(wait: Duration) -> RpcError {
    let mut error = RpcError::new(
        ErrorKind::RateLimited,
        "Your messages are paused while Agent Relay recovers.",
    );
    error.retry_after_secs = Some(wait.as_secs() + u64::from(wait.subsec_nanos() > 0));
    error
}

pub(super) fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

pub(super) fn sign_in_required() -> RpcError {
    RpcError::new(
        ErrorKind::NotSignedIn,
        "Sign in to Agent Relay to message as yourself.",
    )
}

/// Another workspace was saved while a request for the one before was out.
pub(super) fn workspace_changed() -> RpcError {
    RpcError::new(
        ErrorKind::CloudFailed,
        "Your Agent Relay workspace changed while you were being enrolled. Try again.",
    )
}

/// An enrolment at the gate that failed, as messaging reports it: signed
/// out says what to do about it for your own messages.
pub(super) fn gate_identity_error(error: RpcError) -> RpcError {
    match error.data.kind {
        ErrorKind::NotSignedIn => RpcError::new(
            ErrorKind::NotSignedIn,
            "Messaging as yourself is unavailable: this computer is signed out of Agent Relay, so it cannot enrol you through relaygate. Sign in again.",
        ),
        _ => error,
    }
}

/// Your gate identity cannot be enrolled before `wait` is over (the gate's
/// `Retry-After` after a failure, `why`), and no unexpired token is held.
pub(super) fn person_gate_waiting(wait: Duration, why: Option<String>) -> RpcError {
    let secs = wait.as_secs().max(1);
    let why = why.map(|why| format!(" {why}")).unwrap_or_default();
    let mut error = RpcError::new(
        ErrorKind::RelaycastUnreachable,
        format!("Messaging as yourself is waiting for relaygate.{why} Try again in {secs}s."),
    );
    error.retry_after_secs = Some(secs);
    error
}

/// The stored workspace's key, address and Agent Relay workspace: what
/// tells one saved workspace from another.
pub(super) fn stored_workspace_of(
    store: &crate::relay::store::Store,
) -> Option<(Secret, String, Option<String>)> {
    store.cloud.as_ref().map(|cloud| {
        (
            cloud.key.clone(),
            cloud.base_url.clone(),
            cloud.account_workspace_id.clone(),
        )
    })
}

/// Who an identity and everything read with it belong to.
pub(super) fn account_key(account: &CloudAccount) -> String {
    format!(
        "{}\u{0}{}\u{0}{}",
        account.site_url,
        account.workspace_id,
        account.user_id.as_deref().unwrap_or_default()
    )
}

/// The key of the person's push channel: `@name`. Agent names never hold
/// `@`, so a local agent with the same name (in another workspace) keeps a
/// channel of its own.
pub(super) fn person_channel(name: &str) -> String {
    format!("@{name}")
}
