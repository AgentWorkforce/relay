//! A durable journal of protected sends: each frozen request is saved before
//! its first network call and resolved only by resending exactly it or by
//! asking for its outcome.
//!
//! One file per actor and Idempotency-Key, in the core's private directory,
//! written under the actor's lock (write, fsync, rename, directory sync). It
//! holds the exact body bytes, path, intent and proof headers, plus the
//! actor and enrollment binding they were signed under. It never holds a
//! bearer, service credential or private key.
//!
//! - Pending: no definite answer yet. A later call with the same key
//!   resends the identical request, or, if the actor's approved enrollment
//!   or incarnation has changed since, only asks for the original's outcome.
//! - Accepted: the receipt, saved before anything else; later calls return
//!   it without any network call.
//! - Refused: a definite refusal, returned again without resending.
//!
//! No new request key, epoch or ref is ever adopted, and a protected send
//! never falls back to an unsigned one.

use super::enrollment::{Refusal, SenderStates};
use super::http::{lock_actor, Client, ProtectedSend, Receipt, SendError};
use super::{local_id, settle_dir, sha256_hex, sync_dir, Intent, KeyStore, SyncDir};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

// Bound one encoded on-disk entry, including its frozen base64 body and
// receipt. Core socket bodies have a separate bound; public split APIs and
// restored history may be larger. This is an explicit encoded-record
// availability limit, not an assumption that historical entries were small.
// Oversized restored entries remain Storage errors, never missing history.
const MAX_ENTRY_BYTES: usize = 4 * 1024 * 1024;

fn encoded_entry(entry: &Entry) -> Result<Vec<u8>, SendError> {
    struct Bounded(Vec<u8>);
    impl std::io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_ENTRY_BYTES.saturating_sub(self.0.len()) {
                return Err(std::io::Error::other("protected journal entry too large"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Bounded(Vec::new());
    serde_json::to_writer(&mut bytes, entry).map_err(|_| SendError::Storage)?;
    Ok(bytes.0)
}

// Reserve the entire supported serialized Receipt, not a multiplier of raw
// JSON bytes. Measure final journal framing and worst-width dispatch metadata;
// all bounded terminal refusal names are smaller than this acceptance reserve.
fn has_terminal_receipt_room(entry: &Entry) -> bool {
    let empty = Receipt {
        message_id: String::new(),
        receipt: serde_json::Map::new(),
    };
    let empty_bytes = match serde_json::to_vec(&empty) {
        Ok(bytes) => bytes.len(),
        Err(_) => return false,
    };
    let mut terminal = entry.clone();
    terminal.dispatch_revision = Some(u64::MAX);
    terminal.may_have_sent = Some(true);
    terminal.status = Status::Accepted { receipt: empty };
    encoded_entry(&terminal)
        .ok()
        .and_then(|bytes| bytes.len().checked_sub(empty_bytes))
        .and_then(|framing| framing.checked_add(super::http::MAX_ENCODED_RECEIPT_BYTES))
        .is_some_and(|total| total <= MAX_ENTRY_BYTES)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Status {
    Pending,
    Accepted { receipt: Receipt },
    Refused { refusal: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    agent: String,
    /// The normalized HTTPS origin the request was frozen for. A retry over
    /// any other origin makes no HTTP call at all.
    origin: String,
    approved_enrollment_ref: String,
    incarnation_id: String,
    path: String,
    /// The exact body bytes, base64.
    body: String,
    intent: Intent,
    incarnation_header: String,
    proof_header: String,
    /// The automatic answer this operation claims before any actual send,
    /// chosen at its first attempt (`target` None: none was eligible). Every
    /// attempt claims exactly this one, never a newer answer. Absent on an
    /// entry made without one: nothing is claimed for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer: Option<AnswerPlan>,
    /// Durable pre-HTTP witness. Only explicit false proves this operation
    /// never dispatched. Missing on older entries means unknown, not false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    may_have_sent: Option<bool>,
    /// Changes durably before every POST, including retries. A callback may
    /// dispatch this same operation under the caller's actor guard; a bool
    /// alone cannot distinguish a nested retry of an already uncertain send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dispatch_revision: Option<u64>,
    #[serde(flatten)]
    status: Status,
}

/// An operation's automatic-answer claim, fixed at its first attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerPlan {
    pub target: Option<String>,
    /// Selected before the automatic row existed. Creating it also requires
    /// the same key's live pre-queue intent in the answer store.
    #[serde(default)]
    pub pre_queue: bool,
}

impl Entry {
    fn frozen(&self) -> Result<ProtectedSend, SendError> {
        Ok(ProtectedSend {
            path: self.path.clone(),
            body: STANDARD
                .decode(&self.body)
                .map_err(|_| SendError::Storage)?,
            intent: self.intent.clone(),
            incarnation_header: self.incarnation_header.clone(),
            proof_header: self.proof_header.clone(),
        })
    }

    /// The entry's own fields agree: the incarnation it names, its path and
    /// body digest, and the header naming the incarnation.
    fn consistent(&self) -> bool {
        let body = STANDARD.decode(&self.body).ok();
        self.intent.incarnation_id == self.incarnation_id
            && self.incarnation_header == self.incarnation_id
            && self.intent.path == self.path
            && !(self.may_have_sent == Some(false)
                && self.dispatch_revision.is_some_and(|revision| revision > 0))
            && body.is_some_and(|b| sha256_hex(&b) == self.intent.body_sha256)
    }

    fn matches_frozen(&self, expected: &Entry) -> bool {
        self.consistent()
            && self.agent == expected.agent
            && self.origin == expected.origin
            && self.intent == expected.intent
            && self.path == expected.path
            && self.body == expected.body
            && self.incarnation_header == expected.incarnation_header
            && self.proof_header == expected.proof_header
            && self.answer == expected.answer
            && self.approved_enrollment_ref == expected.approved_enrollment_ref
            && self.incarnation_id == expected.incarnation_id
    }

    fn terminal_result(&self) -> Option<Result<Receipt, SendError>> {
        match &self.status {
            Status::Accepted { receipt } => Some(Ok(receipt.clone())),
            Status::Refused { refusal } if refusal == ANSWERED => Some(Err(SendError::AnswerTaken)),
            Status::Refused { refusal } => Some(Err(match refusal_from(refusal) {
                Refusal::OriginalUnavailable => SendError::OriginalUnavailable,
                other => SendError::Refused(other),
            })),
            Status::Pending => None,
        }
    }
}

fn refusal_name(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Stale => "stale",
        Refusal::Invalid => "invalid",
        Refusal::EnrollmentConflict => "enrollment_conflict",
        Refusal::IdempotencyReused => "idempotency_reused",
        Refusal::OriginalUnavailable => "original_unavailable",
        Refusal::Unauthorized => "unauthorized",
        Refusal::Forbidden => "forbidden",
        Refusal::RateLimited => "rate_limited",
        Refusal::Other => "other",
    }
}

/// Recorded (not an Engine refusal) when another producer gave the answer
/// the operation fixed before any attempt of it was sent: it never sends.
const ANSWERED: &str = "answered";

fn refusal_from(name: &str) -> Refusal {
    match name {
        "stale" => Refusal::Stale,
        "invalid" => Refusal::Invalid,
        "enrollment_conflict" => Refusal::EnrollmentConflict,
        "idempotency_reused" => Refusal::IdempotencyReused,
        "original_unavailable" => Refusal::OriginalUnavailable,
        "unauthorized" => Refusal::Unauthorized,
        "forbidden" => Refusal::Forbidden,
        "rate_limited" => Refusal::RateLimited,
        _ => Refusal::Other,
    }
}

fn runtime_key_matches(entry: &Entry, state: &super::SenderState, keys: &KeyStore) -> bool {
    state.incarnation.is_some()
        && keys.settle().is_ok()
        && runtime_key_matches_settled(entry, state, keys)
}

// No user-supplied sync callback may run after the final witness reload.
fn runtime_key_matches_settled(entry: &Entry, state: &super::SenderState, keys: &KeyStore) -> bool {
    state.incarnation.as_ref().is_some_and(|incarnation| {
        keys.load(&entry.agent)
            .ok()
            .flatten()
            .is_some_and(|key| key.public_key() == incarnation.runtime_public_key)
    })
}

fn resend_authorized(entry: &Entry, state: &super::SenderState, keys: &KeyStore) -> bool {
    // Capacity is checked before admitting a new attempt. The last witness
    // slot (MAX-1 -> MAX) still authorizes its own already-admitted POST.
    entry.dispatch_revision != Some(u64::MAX)
        && resend_binding_matches(entry, state)
        && runtime_key_matches(entry, state, keys)
}

fn resend_authorized_settled(entry: &Entry, state: &super::SenderState, keys: &KeyStore) -> bool {
    resend_binding_matches(entry, state) && runtime_key_matches_settled(entry, state, keys)
}

fn resend_binding_matches(entry: &Entry, state: &super::SenderState) -> bool {
    state.pending.is_none()
        && state.approved_enrollment_ref.as_deref() == Some(entry.approved_enrollment_ref.as_str())
        && state.incarnation.as_ref().is_some_and(|i| {
            i.id == entry.incarnation_id
                && i.approved_enrollment_ref == entry.approved_enrollment_ref
                && i.workspace_id == entry.intent.workspace_id
                && i.agent_id == entry.intent.agent_id
        })
}

impl Prepared {
    /// A cached result remains scoped to its frozen identity until dispatch.
    pub(super) fn completed(&self) -> bool {
        match self {
            Prepared::Done(crate::relay::op_sender::journal::Completed(_)) => true,
            Prepared::Ready(crate::relay::op_sender::journal::ReadyState { entry, .. }) => {
                !matches!(entry.status, Status::Pending)
            }
        }
    }

    /// The answer claim of the operation this prepares, when it has one.
    pub(super) fn answer_plan(&self) -> Option<AnswerPlan> {
        match self {
            Prepared::Ready(crate::relay::op_sender::journal::ReadyState { entry, .. })
                if matches!(entry.status, Status::Pending) =>
            {
                entry.answer.clone()
            }
            Prepared::Ready(crate::relay::op_sender::journal::ReadyState { .. }) => None,
            Prepared::Done(crate::relay::op_sender::journal::Completed(_)) => None,
        }
    }

    /// An outcome-only operation whose only obstacle to a resend is the
    /// actor's own unfinished renewal of exactly the incarnation, approval
    /// and runtime key this was frozen with (a Gate bearer binding): the
    /// same family, so finishing that renewal changes no authority.
    pub(super) fn awaits_same_family_renewal(&self, state: &super::SenderState) -> bool {
        let Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
            entry,
            keys,
            still_bound: false,
            ..
        }) = self
        else {
            return false;
        };
        if !matches!(entry.status, Status::Pending) || entry.dispatch_revision == Some(u64::MAX) {
            return false;
        }
        let (Some(pending), Some(incarnation)) = (&state.pending, &state.incarnation) else {
            return false;
        };
        !pending.terminal
            && pending.operation == super::Operation::Renew
            && pending.expected_current_id.as_deref() == Some(entry.incarnation_id.as_str())
            && pending.approved_enrollment_ref == entry.approved_enrollment_ref
            && pending.runtime_public_key == incarnation.runtime_public_key
            && incarnation.approved_enrollment_ref == entry.approved_enrollment_ref
            && state.approved_enrollment_ref.as_deref()
                == Some(entry.approved_enrollment_ref.as_str())
            && incarnation.id == entry.incarnation_id
            && incarnation.workspace_id == entry.intent.workspace_id
            && incarnation.agent_id == entry.intent.agent_id
            && runtime_key_matches(entry, state, keys)
    }

    pub(super) fn own_renewal_allowed_now(&self) -> Result<bool, SendError> {
        let Prepared::Ready(crate::relay::op_sender::journal::ReadyState { states, entry, .. }) =
            self
        else {
            return Ok(false);
        };
        states.settle().map_err(|_| SendError::Storage)?;
        let state = states.load(&entry.agent).map_err(|_| SendError::Storage)?;
        Ok(self.awaits_same_family_renewal(&state))
    }
}

/// A protected operation prepared under the actor's lock: either already
/// answered from the journal, or durable as Pending and ready to send.
/// Split-API callers must retain the exclusive actor guard from preparation
/// through dispatch: this value does not own it. `Outbox::send` and
/// `ProtectedOp` retain that guard for their whole operation.
/// ```
/// use agent_relay_node::relay::op_sender::journal::{Outbox, Prepared};
/// use agent_relay_node::relay::op_sender::http::{Client, Receipt, SendError};
/// fn move_whole(p: Prepared) -> Prepared {
///     match p { Prepared::Ready(state) => Prepared::Ready(state), Prepared::Done(done) => Prepared::Done(done) }
/// }
/// let _: fn(&Outbox, Prepared, &Client) -> Result<Receipt, SendError> = Outbox::dispatch;
/// ```
/// ```compile_fail
/// use agent_relay_node::relay::op_sender::journal::Prepared;
/// fn splice(a: Prepared, b: Prepared) -> Prepared {
///     if let (Prepared::Ready(mut a), Prepared::Ready(b)) = (a, b) {
///         a.entry = b.entry;
///         Prepared::Ready(a)
///     } else { panic!("expected preparations") }
/// }
/// ```
pub enum Prepared {
    Done(Completed),
    Ready(ReadyState),
}

/// Opaque terminal result created by the protected preparation path.
pub struct Completed(pub(super) Result<Receipt, SendError>);

/// Opaque preparation state: external split callers move this as one value,
/// never combine the journal, permission or state handles from other requests.
pub struct ReadyState {
    pub(super) file: PathBuf,
    pub(super) outbox: Outbox,
    pub(super) entry: Entry,
    pub(super) still_bound: bool,
    pub(super) states: SenderStates,
    pub(super) keys: KeyStore,
    pub(super) physical_owner: super::enrollment::ActorLockProof,
    pub(super) physical_outbox: std::sync::Arc<super::lock_namespace::DirectoryIdentity>,
}

/// Journaled protected sends, beside the OP sender state.
#[derive(Clone)]
pub struct Outbox {
    dir: PathBuf,
    sync: SyncDir,
}

// A regular pre-open stat does not exclude a concurrent FIFO replacement.
// Open nonblocking before checking the ACTUAL opened file; never read from a
// nonregular descriptor while the caller retains an actor lock.
fn open_regular_journal(path: &Path) -> Result<std::fs::File, SendError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| SendError::Storage)?;
    if !file.metadata().map_err(|_| SendError::Storage)?.is_file() {
        return Err(SendError::Storage);
    }
    Ok(file)
}

impl Outbox {
    pub fn new(private_dir: &Path) -> Outbox {
        Outbox::with_sync(private_dir, sync_dir)
    }

    pub fn with_sync(private_dir: &Path, sync: SyncDir) -> Outbox {
        Outbox {
            dir: private_dir.join("op-sender-outbox"),
            sync,
        }
    }

    fn path(&self, agent: &str, request_key: &str) -> Result<PathBuf, SendError> {
        let agent = local_id(agent).map_err(SendError::Proof)?;
        // The key itself never names a file; its digest does.
        Ok(self.dir.join(format!(
            "{agent}-{}.json",
            &sha256_hex(request_key.as_bytes())[..32]
        )))
    }

    #[cfg(test)]
    pub(crate) fn pending_plan(
        &self,
        agent: &str,
        key: &str,
    ) -> Result<Option<(String, String, String, AnswerPlan, Option<bool>)>, SendError> {
        let Some(entry) = self.load(&self.path(agent, key)?)? else {
            return Ok(None);
        };
        if !entry.consistent() {
            return Err(SendError::Storage);
        }
        if !matches!(entry.status, Status::Pending) {
            return Ok(None);
        }
        Ok(entry.answer.map(|answer| {
            (
                entry.agent,
                entry.intent.request_key,
                entry.path,
                answer,
                entry.may_have_sent,
            )
        }))
    }

    fn load(&self, path: &Path) -> Result<Option<Entry>, SendError> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(SendError::Storage),
        };
        if !metadata.is_file() {
            return Err(SendError::Storage);
        }
        let file = open_regular_journal(path)?;
        if file.metadata().map_err(|_| SendError::Storage)?.len() > MAX_ENTRY_BYTES as u64 {
            return Err(SendError::Storage);
        }
        // The opened file can still grow after metadata: the read itself is
        // bounded too, including one sentinel byte to distinguish overflow.
        let mut limited = std::io::Read::take(file, MAX_ENTRY_BYTES as u64 + 1);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut limited, &mut bytes).map_err(|_| SendError::Storage)?;
        if bytes.len() > MAX_ENTRY_BYTES {
            return Err(SendError::Storage);
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| SendError::Storage)
    }

    // Fixture-only direct edits still use a captured directory and conditional
    // publication; production supplies its preparation's retained descriptor.
    #[cfg(test)]
    fn save(&self, path: &Path, entry: &Entry) -> Result<(), SendError> {
        super::private_dir(&self.dir, self.sync).map_err(|_| SendError::Storage)?;
        let physical = super::lock_namespace::DirectoryIdentity::capture(&self.dir)
            .map_err(|_| SendError::Storage)?;
        let expected = self.load(path)?;
        self.save_anchored(path, entry, expected.as_ref(), &physical)
    }

    /// Publish only in the originally captured directory, and never over a
    /// journal changed by a reentrant pre-rename SyncDir callback.
    fn save_anchored(
        &self,
        path: &Path,
        entry: &Entry,
        expected: Option<&Entry>,
        physical: &super::lock_namespace::DirectoryIdentity,
    ) -> Result<(), SendError> {
        #[cfg(test)]
        if matches!(&entry.status, Status::Accepted { .. }) {
            test_save_failure::panic_if_armed(&self.dir, &entry.intent.request_key);
        }
        #[cfg(test)]
        if test_save_failure::armed(&self.dir, &entry.intent.request_key) {
            return Err(SendError::Storage);
        }
        if path.parent() != Some(self.dir.as_path()) || !physical.matches(&self.dir) {
            return Err(SendError::Storage);
        }
        let name = path.file_name().ok_or(SendError::Storage)?;
        let bytes = encoded_entry(entry)?;
        physical
            .replace(name, &bytes, &self.dir, self.sync, &mut || {
                if !physical.matches(&self.dir) {
                    return Err(std::io::Error::other("journal directory changed"));
                }
                let current = self
                    .load(path)
                    .map_err(|_| std::io::Error::other("journal unavailable"))?;
                if current.as_ref() != expected {
                    return Err(std::io::Error::other("journal advanced before publish"));
                }
                #[cfg(test)]
                test_before_replace::run(
                    &self.dir,
                    &entry.intent.request_key,
                    matches!(entry.status, Status::Accepted { .. }),
                );
                Ok(())
            })
            .map_err(|_| SendError::Storage)?;
        if !physical.matches(&self.dir) {
            return Err(SendError::Storage);
        }
        Ok(())
    }

    /// Makes the journal directory's visible entries durable.
    pub fn settle(&self) -> std::io::Result<()> {
        settle_dir(&self.dir, self.sync)
    }

    /// Whether a journal entry exists for `agent` and `request_key`: such an
    /// operation stays protected (resumed or answered from the journal) even
    /// after the actor is opted out.
    /// A lookup that cannot tell (other than not-found) is an error, never
    /// taken as absence.
    pub fn has_entry(&self, agent: &str, request_key: &str) -> Result<bool, SendError> {
        let path = self.path(agent, request_key)?;
        match std::fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(SendError::Storage),
        }
    }

    /// Called under this exact actor's exclusive guard when deciding if a
    /// prequeue reservation can be reclaimed. Unknown/corrupt storage is an
    /// error, never evidence that its operation no longer needs the right.
    pub(crate) fn reservation_needed(
        &self,
        actor: &str,
        key: &str,
        parent: &str,
        guard: &super::ActorLock,
    ) -> Result<bool, SendError> {
        let private = self.dir.parent().ok_or(SendError::Unconfigured)?;
        let states = SenderStates::new(private);
        if !guard.owns(&states, actor) {
            return Err(SendError::Unconfigured);
        }
        self.reservation_needed_entry(actor, key, parent, || guard.owns(&states, actor))
    }

    /// Read-only ordinary arbitration under its real held shared admission.
    /// This does not turn a shared guard into exclusive OP authority. The
    /// same actor's protected journal cannot mutate while this guard is live.
    pub(crate) fn reservation_needed_ordinary(
        &self,
        actor: &str,
        key: &str,
        parent: &str,
        admission: &super::hook::Admission,
    ) -> Result<bool, SendError> {
        let private = self.dir.parent().ok_or(SendError::Unconfigured)?;
        if !admission.owns_ordinary_namespace(private, actor) {
            return Err(SendError::Unconfigured);
        }
        self.reservation_needed_entry(actor, key, parent, || {
            admission.owns_ordinary_namespace(private, actor)
        })
    }

    fn reservation_needed_entry(
        &self,
        actor: &str,
        key: &str,
        parent: &str,
        owns_namespace: impl Fn() -> bool,
    ) -> Result<bool, SendError> {
        self.settle().map_err(|_| SendError::Storage)?;
        // SyncDir can rebind a path after the caller's initial check. Only
        // the actual acquired shared/exclusive namespace authorizes the read.
        if !owns_namespace() {
            return Err(SendError::Unconfigured);
        }
        let entry = self.load(&self.path(actor, key)?)?;
        if !owns_namespace() {
            return Err(SendError::Unconfigured);
        }
        match entry {
            None => Ok(false),
            Some(entry)
                if entry.agent == actor
                    && entry.intent.request_key == key
                    && entry.consistent() =>
            {
                Ok(matches!(entry.status, Status::Pending)
                    && entry.answer.as_ref().is_some_and(|plan| {
                        plan.pre_queue && plan.target.as_deref() == Some(parent)
                    }))
            }
            Some(_) => Err(SendError::Storage),
        }
    }

    /// Sends (or resolves) the protected request identified by `agent` and
    /// `request_key`, journaling it first.
    #[allow(clippy::too_many_arguments)]
    pub fn send(
        &self,
        states: &SenderStates,
        keys: &KeyStore,
        agent: &str,
        path: &str,
        body: &Value,
        request_key: &str,
        client: &Client,
    ) -> Result<Receipt, SendError> {
        let owner = lock_actor(states, agent)?;
        let prepared =
            self.prepare_locked(states, keys, agent, path, body, request_key, client, &owner)?;
        self.dispatch(prepared, client)
    }

    /// Everything before the network, under the actor's exclusive lock held by
    /// the caller: settle, validate, and either answer from the journal or
    /// make the frozen request durable as Pending. Nothing here touches the
    /// network, so a caller may do its own local side effects (such as an
    /// automatic-answer claim) only after this succeeds.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_locked(
        &self,
        states: &SenderStates,
        keys: &KeyStore,
        agent: &str,
        path: &str,
        body: &Value,
        request_key: &str,
        client: &Client,
        owner: &super::ActorLock,
    ) -> Result<Prepared, SendError> {
        self.prepare_locked_with(
            states,
            keys,
            agent,
            path,
            body,
            request_key,
            client,
            owner,
            None,
        )
    }

    /// [`Outbox::prepare_locked`], recording `answer` on a new entry (an
    /// existing entry keeps the one it was made with).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_locked_with(
        &self,
        states: &SenderStates,
        keys: &KeyStore,
        agent: &str,
        path: &str,
        body: &Value,
        request_key: &str,
        client: &Client,
        owner: &super::ActorLock,
        answer: Option<AnswerPlan>,
    ) -> Result<Prepared, SendError> {
        // The guard belongs to the supplied sender-state root and actor.
        // Public split APIs may select independent key and journal stores.
        if !owner.owns(states, agent) {
            return Err(SendError::Unconfigured);
        }
        let preparation_lease = owner
            .proof()
            .lease(states, agent)
            .ok_or(SendError::Unconfigured)?;
        let _preparation_dispatch = preparation_lease.try_dispatch().ok_or(SendError::InDoubt)?;
        // Recovery reads state and journal, both durable. Runtime keys are
        // needed for new signing/binding/resend, never to learn an original.
        // First preparation has no outbox yet. Use the same checked 0700,
        // no-symlink durable creation as journal writes BEFORE capturing it.
        super::private_dir(&self.dir, self.sync).map_err(|_| SendError::Storage)?;
        settle_dir(&self.dir, self.sync).map_err(|_| SendError::Storage)?;
        let physical_outbox = std::sync::Arc::new(
            super::lock_namespace::DirectoryIdentity::capture(&self.dir)
                .map_err(|_| SendError::Storage)?,
        );
        states.settle().map_err(|_| SendError::Storage)?;
        let file = self.path(agent, request_key)?;
        let body_bytes = serde_json::to_vec(body).expect("body always serializes");
        let entry = match self.load(&file)? {
            Some(entry) => {
                // A corrupted entry is a storage failure, never mistaken
                // for another request under the same key.
                if entry.intent.request_key != request_key || !entry.consistent() {
                    return Err(SendError::Storage);
                }
                // Same key, different request: never sent under that key.
                if entry.path != path || STANDARD.decode(&entry.body).ok() != Some(body_bytes) {
                    return Err(SendError::Refused(Refusal::IdempotencyReused));
                }
                if entry.origin != client.origin() || entry.agent != agent {
                    // Frozen for another origin or actor: never sent here,
                    // nor asked about here.
                    return Err(SendError::Unconfigured);
                }
                // The actor's current (settled) Engine workspace and actor
                // must be the ones this was frozen with. A known difference
                // means another actor: no cached receipt, no network.
                let current = states.load(agent).map_err(|_| SendError::Storage)?;
                if let Some(incarnation) = &current.incarnation {
                    if incarnation.workspace_id != entry.intent.workspace_id
                        || incarnation.agent_id != entry.intent.agent_id
                    {
                        return Err(SendError::Unconfigured);
                    }
                }
                // Keep terminal identity/state context until dispatch too:
                // a split caller may change lifecycle under this same guard.
                entry
            }
            None => {
                let state = states.load(agent).map_err(|_| SendError::Storage)?;
                let frozen = ProtectedSend::build_locked(
                    states,
                    keys,
                    agent,
                    path,
                    body,
                    request_key,
                    owner,
                )?;
                let entry = Entry {
                    agent: agent.to_string(),
                    origin: client.origin().to_string(),
                    approved_enrollment_ref: state.approved_enrollment_ref.unwrap_or_default(),
                    incarnation_id: frozen.intent.incarnation_id.clone(),
                    path: frozen.path.clone(),
                    body: STANDARD.encode(&frozen.body),
                    intent: frozen.intent.clone(),
                    incarnation_header: frozen.incarnation_header.clone(),
                    proof_header: frozen.proof_header.clone(),
                    answer,
                    may_have_sent: Some(false),
                    dispatch_revision: None,
                    status: Status::Pending,
                };
                // New public split operations must leave room for every
                // supported terminal BEFORE any claim/POST is possible.
                if !has_terminal_receipt_room(&entry) {
                    return Err(SendError::Storage);
                }
                // Durable before the first network call.
                if !physical_outbox.matches(&self.dir) {
                    return Err(SendError::Storage);
                }
                self.save_anchored(&file, &entry, None, &physical_outbox)?;
                entry
            }
        };
        // The actor's approved enrollment or incarnation changed since this
        // was signed: never resend it; only learn what became of it.
        let state = states.load(agent).map_err(|_| SendError::Storage)?;
        // Short-circuit terminal results before any key I/O. They still
        // recheck current known workspace/actor at dispatch, even after retire.
        let still_bound =
            matches!(entry.status, Status::Pending) && resend_authorized(&entry, &state, keys);
        if !physical_outbox.matches(&self.dir) {
            return Err(SendError::Storage);
        }
        Ok(Prepared::Ready(
            crate::relay::op_sender::journal::ReadyState {
                file,
                outbox: self.clone(),
                entry,
                still_bound,
                states: states.clone(),
                keys: keys.clone(),
                physical_owner: owner.proof(),
                physical_outbox,
            },
        ))
    }

    /// The network part of a prepared operation, then its durable outcome.
    /// Once the request may have reached the Engine, a failure to record an
    /// acceptance is reported as in doubt, never as "nothing was sent".
    pub fn dispatch(&self, prepared: Prepared, client: &Client) -> Result<Receipt, SendError> {
        self.dispatch_inner(prepared, client, None, None, false)
    }

    /// [`Outbox::dispatch`], running `before_send` (the operation's answer
    /// claim) immediately before an actual send, never before a cached
    /// answer or an outcome-only lookup. An error prevents this outer
    /// dispatch's POST; a callback may itself dispatch the same key, whose
    /// durable accepted/deleted result can still be returned by the outer call.
    pub fn dispatch_with(
        &self,
        prepared: Prepared,
        client: &Client,
        before_send: &mut dyn FnMut() -> Result<(), SendError>,
    ) -> Result<Receipt, SendError> {
        self.dispatch_inner(prepared, client, Some(before_send), None, false)
    }

    pub(crate) fn dispatch_observed(
        &self,
        prepared: Prepared,
        client: &Client,
        before_send: Option<&mut dyn FnMut() -> Result<(), SendError>>,
        on_outcome_only: Option<&mut dyn FnMut()>,
    ) -> Result<Receipt, SendError> {
        self.dispatch_inner(prepared, client, before_send, on_outcome_only, false)
    }

    /// Internal rebind probe: only a verified canonical missing original is
    /// NotAccepted. Local origin/identity denials retain Unconfigured and
    /// can never authorize lifecycle binding. Public dispatch keeps its
    /// historical Unconfigured result for a missing outcome-only original.
    pub(crate) fn dispatch_for_rebind(
        &self,
        mut prepared: Prepared,
        client: &Client,
    ) -> Result<Receipt, SendError> {
        // This path can only observe the original. Do not rely on Hook's
        // callers having already lowered their captured resend permission.
        if let Prepared::Ready(ready) = &mut prepared {
            ready.still_bound = false;
        }
        self.dispatch_inner(prepared, client, None, None, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_and_reload(
        &self,
        observer: &mut Option<&mut dyn FnMut()>,
        file: &Path,
        entry: &mut Entry,
        states: &SenderStates,
        client: &Client,
        revision_advanced: &mut bool,
        physical_owner: &super::enrollment::ActorLockProof,
        physical_outbox: &super::lock_namespace::DirectoryIdentity,
    ) -> Result<Option<Result<Receipt, SendError>>, SendError> {
        let Some(observe) = observer.as_mut() else {
            return Ok(None);
        };
        if !physical_outbox.matches(&self.dir) {
            return Err(SendError::InDoubt);
        }
        if !physical_owner.owns(states, &entry.agent) {
            return Err(SendError::InDoubt);
        }
        observe();
        if !physical_outbox.matches(&self.dir) {
            return Err(SendError::InDoubt);
        }
        if !physical_owner.owns(states, &entry.agent) {
            return Err(SendError::InDoubt);
        }
        // Finish every observer-path callback before reading its final journal
        // snapshot. State settlement itself may dispatch a nested acceptance.
        states.settle().map_err(|_| SendError::InDoubt)?;
        self.settle().map_err(|_| SendError::InDoubt)?;
        let current = self
            .load(file)
            .map_err(|_| SendError::InDoubt)?
            .ok_or(SendError::InDoubt)?;
        if !current.matches_frozen(entry) {
            return Err(SendError::InDoubt);
        }
        *revision_advanced |= current.dispatch_revision != entry.dispatch_revision;
        if current.origin != client.origin() {
            return Err(SendError::Unconfigured);
        }
        let state = states
            .load(&current.agent)
            .map_err(|_| SendError::InDoubt)?;
        if state.incarnation.as_ref().is_some_and(|i| {
            i.workspace_id != current.intent.workspace_id || i.agent_id != current.intent.agent_id
        }) {
            return Err(
                if *revision_advanced && matches!(current.status, Status::Pending) {
                    SendError::InDoubt
                } else {
                    SendError::Unconfigured
                },
            );
        }
        if !physical_outbox.matches(&self.dir) {
            return Err(SendError::InDoubt);
        }
        if !physical_owner.owns(states, &current.agent) {
            return Err(SendError::InDoubt);
        }
        *entry = current;
        Ok(entry.terminal_result())
    }

    fn dispatch_inner(
        &self,
        prepared: Prepared,
        client: &Client,
        before_send: Option<&mut dyn FnMut() -> Result<(), SendError>>,
        on_outcome_only: Option<&mut dyn FnMut()>,
        classify_missing: bool,
    ) -> Result<Receipt, SendError> {
        match prepared {
            Prepared::Done(done) => done.0,
            Prepared::Ready(ready) => {
                // Split callers may invoke dispatch on another Outbox. The
                // originating directory AND sync policy own every reload/save.
                let owner = ready.outbox.clone();
                owner.dispatch_owned(
                    Prepared::Ready(ready),
                    client,
                    before_send,
                    on_outcome_only,
                    classify_missing,
                )
            }
        }
    }

    fn dispatch_owned(
        &self,
        prepared: Prepared,
        client: &Client,
        mut before_send: Option<&mut dyn FnMut() -> Result<(), SendError>>,
        mut on_outcome_only: Option<&mut dyn FnMut()>,
        classify_missing: bool,
    ) -> Result<Receipt, SendError> {
        let (file, mut entry, still_bound, states, keys, physical_owner, physical_outbox) =
            match prepared {
                Prepared::Done(crate::relay::op_sender::journal::Completed(result)) => {
                    return result
                }
                Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                    file,
                    entry,
                    still_bound,
                    states,
                    keys,
                    physical_owner,
                    physical_outbox,
                    ..
                }) => (
                    file,
                    entry,
                    still_bound,
                    states,
                    keys,
                    physical_owner,
                    physical_outbox,
                ),
            };
        // A stale proof cannot dispatch after the original owner released it.
        // This lease retains the actual flock through callbacks, HTTP and save.
        let _actor_lease = physical_owner
            .lease(&states, &entry.agent)
            .ok_or(SendError::Unconfigured)?;
        let _dispatch = _actor_lease.try_dispatch().ok_or(SendError::InDoubt)?;
        // The original guard can still lock a displaced file. Same logical
        // enrollment data in a restored path is not the captured namespace.
        if !physical_outbox.matches(&self.dir) {
            return Err(SendError::InDoubt);
        }
        if !physical_owner.owns(&states, &entry.agent) {
            return Err(SendError::Unconfigured);
        }
        // More than one Ready snapshot can exist under the same valid
        // caller-held guard. Use the latest durable witness/status, never
        // overwrite a dispatch recorded after this snapshot was prepared.
        let prepared_revision = entry.dispatch_revision;
        // A separately admitted retry may already have a newer durable
        // witness than this Ready. Only advancement DURING this invocation's
        // callback-capable settlement forbids an outer resend.
        let before_settlement = self
            .load(&file)
            .map_err(|_| SendError::InDoubt)?
            .filter(|current| current.matches_frozen(&entry))
            .ok_or(SendError::InDoubt)?;
        let settlement_revision = before_settlement.dispatch_revision;
        let settlement_error = || match self.load(&file) {
            Ok(Some(current))
                if current.matches_frozen(&before_settlement)
                    && before_settlement.may_have_sent == Some(false)
                    && current.may_have_sent == Some(false)
                    && current.dispatch_revision == settlement_revision
                    && matches!(current.status, Status::Pending) =>
            {
                SendError::Storage
            }
            _ => SendError::InDoubt,
        };
        self.settle().map_err(|_| settlement_error())?;
        // The frozen origin cannot change on a matching journal reload.
        if entry.origin != client.origin() {
            return Err(SendError::Unconfigured);
        }
        states.settle().map_err(|_| settlement_error())?;
        let mut revision_advanced = false;
        let mut key_settled = None;
        // At most two passes: key settlement may reenter once before final
        // reads; the second pass performs no user SyncDir callback. Cached
        // terminals still return without needing runtime-key settlement.
        let current_state = loop {
            let current = self
                .load(&file)
                .map_err(|_| settlement_error())?
                .ok_or_else(settlement_error)?;
            if !current.matches_frozen(&entry) {
                return Err(SendError::InDoubt);
            }
            entry = current;
            revision_advanced |= entry.dispatch_revision != prepared_revision;
            let current_state = states.load(&entry.agent).map_err(|_| settlement_error())?;
            if current_state.incarnation.as_ref().is_some_and(|i| {
                i.workspace_id != entry.intent.workspace_id || i.agent_id != entry.intent.agent_id
            }) {
                return Err(
                    if revision_advanced && matches!(entry.status, Status::Pending) {
                        SendError::InDoubt
                    } else {
                        SendError::Unconfigured
                    },
                );
            }
            if !physical_outbox.matches(&self.dir) {
                return Err(SendError::InDoubt);
            }
            if !physical_owner.owns(&states, &entry.agent) {
                return Err(SendError::Unconfigured);
            }
            // Every callback-capable settlement above may have published a
            // nested terminal. Never claim from the earlier Pending snapshot.
            if let Some(result) = entry.terminal_result() {
                return result;
            }
            if key_settled.is_none()
                && still_bound
                && resend_binding_matches(&entry, &current_state)
            {
                key_settled = Some(keys.settle().is_ok());
                continue;
            }
            break current_state;
        };
        let frozen = entry.frozen()?;
        // Fresh evidence may narrow the captured resend permission, never
        // upgrade it. The key read here cannot invoke another SyncDir callback.
        let mut still_bound = still_bound
            // Restored near-cap Pending evidence stays readable/tracked but
            // cannot issue a POST without terminal headroom. Outcome-only
            // recovery may still persist an actual smaller supported receipt.
            && has_terminal_receipt_room(&entry)
            && entry.dispatch_revision == settlement_revision
            && key_settled.unwrap_or(false)
            && resend_authorized_settled(&entry, &current_state, &keys);
        if !still_bound {
            if let Some(result) = self.observe_and_reload(
                &mut on_outcome_only,
                &file,
                &mut entry,
                &states,
                client,
                &mut revision_advanced,
                &physical_owner,
                &physical_outbox,
            )? {
                return result;
            }
        }
        if still_bound
            && entry
                .answer
                .as_ref()
                .is_some_and(|answer| answer.target.is_some())
            && before_send.is_none()
        {
            return Err(SendError::AnswerUnknown);
        }
        if !physical_outbox.matches(&self.dir) {
            return Err(SendError::InDoubt);
        }
        if !physical_owner.owns(&states, &entry.agent) {
            return Err(SendError::Unconfigured);
        }
        let result = if entry.dispatch_revision == Some(u64::MAX) {
            match frozen.outcome(client) {
                Err(SendError::NotAccepted) => Err(SendError::InDoubt),
                other => other,
            }
        } else if still_bound {
            let before_callback_revision = entry.dispatch_revision;
            let callback_ran = before_send.is_some();
            let claimed = match before_send.as_mut() {
                Some(claim) => (*claim)(),
                None => Ok(()),
            };
            if !physical_outbox.matches(&self.dir) {
                return Err(SendError::InDoubt);
            }
            if !physical_owner.owns(&states, &entry.agent) {
                return Err(SendError::InDoubt);
            }
            // Public split callers may dispatch another snapshot or perform
            // lifecycle work inside this callback under the same actor guard.
            // A terminal result and a possible-dispatch witness always win
            // over the pre-callback snapshot, for every callback outcome.
            let revalidation_error = || {
                if callback_ran {
                    SendError::InDoubt
                } else {
                    SendError::Storage
                }
            };
            // Claim, state, key and outbox syncs are all public reentry
            // boundaries. Complete them before the journal/status/witness and
            // authority reads; no callback may follow that final snapshot.
            states.settle().map_err(|_| revalidation_error())?;
            let keys_settled_after_claim = keys.settle().is_ok();
            self.settle().map_err(|_| revalidation_error())?;
            let current = self
                .load(&file)
                .map_err(|_| revalidation_error())?
                .ok_or_else(revalidation_error)?;
            if !current.matches_frozen(&entry) {
                return Err(revalidation_error());
            }
            revision_advanced |= current.dispatch_revision != before_callback_revision;
            entry = current;
            let current_state = states
                .load(&entry.agent)
                .map_err(|_| revalidation_error())?;
            if current_state.incarnation.as_ref().is_some_and(|i| {
                i.workspace_id != entry.intent.workspace_id || i.agent_id != entry.intent.agent_id
            }) {
                return Err(
                    if revision_advanced && matches!(entry.status, Status::Pending) {
                        SendError::InDoubt
                    } else {
                        SendError::Unconfigured
                    },
                );
            }
            if !physical_outbox.matches(&self.dir) {
                return Err(SendError::InDoubt);
            }
            if !physical_owner.owns(&states, &entry.agent) {
                return Err(SendError::InDoubt);
            }
            if let Some(result) = entry.terminal_result() {
                return result;
            }
            still_bound = still_bound
                && keys_settled_after_claim
                && resend_authorized_settled(&entry, &current_state, &keys);
            if !still_bound {
                if let Some(result) = self.observe_and_reload(
                    &mut on_outcome_only,
                    &file,
                    &mut entry,
                    &states,
                    client,
                    &mut revision_advanced,
                    &physical_owner,
                    &physical_outbox,
                )? {
                    return result;
                }
                match frozen.outcome(client) {
                    Ok(receipt) => Ok(receipt),
                    Err(SendError::NotAccepted) => Err(if revision_advanced {
                        SendError::InDoubt
                    } else if classify_missing {
                        SendError::NotAccepted
                    } else {
                        SendError::Unconfigured
                    }),
                    Err(other) => Err(other),
                }
            } else if entry.dispatch_revision != before_callback_revision {
                if let Some(result) = self.observe_and_reload(
                    &mut on_outcome_only,
                    &file,
                    &mut entry,
                    &states,
                    client,
                    &mut revision_advanced,
                    &physical_owner,
                    &physical_outbox,
                )? {
                    return result;
                }
                // A nested dispatch advanced this operation during the claim
                // callback. Reconcile it before any outer POST, even if the
                // callback returned Ok or the old witness was already true.
                // This call stays uncertain when no outcome is known; a later
                // separately admitted exact retry retains its resend authority.
                match frozen.outcome(client) {
                    Err(SendError::NotAccepted) => Err(SendError::InDoubt),
                    other => other,
                }
            } else {
                match claimed {
                    Ok(()) => {
                        // Persist possible dispatch BEFORE HTTP. A crash or lost
                        // answer must never turn this operation into "unsent".
                        #[cfg(test)]
                        test_before_witness::run(&self.dir, &entry.intent.request_key);
                        let earlier_dispatch_possible = entry.may_have_sent != Some(false);
                        let expected_witness = entry.clone();
                        entry.dispatch_revision = Some(
                            entry
                                .dispatch_revision
                                .unwrap_or(0)
                                .checked_add(1)
                                .ok_or(SendError::InDoubt)?,
                        );
                        entry.may_have_sent = Some(true);
                        self.save_anchored(
                            &file,
                            &entry,
                            Some(&expected_witness),
                            &physical_outbox,
                        )
                        .map_err(|_| SendError::InDoubt)?;
                        if !physical_outbox.matches(&self.dir) {
                            return Err(SendError::InDoubt);
                        }
                        if !physical_owner.owns(&states, &entry.agent) {
                            return Err(SendError::InDoubt);
                        }
                        // SyncDir is a public callback and may reenter dispatch
                        // under this same thread/actor owner. Complete every sync
                        // callback before the last raw state/key/journal reload.
                        states.settle().map_err(|_| SendError::InDoubt)?;
                        keys.settle().map_err(|_| SendError::InDoubt)?;
                        self.settle().map_err(|_| SendError::InDoubt)?;
                        let state_after_sync =
                            states.load(&entry.agent).map_err(|_| SendError::InDoubt)?;
                        let bound_after_sync = still_bound
                            && resend_authorized_settled(&entry, &state_after_sync, &keys);
                        let current = self
                            .load(&file)
                            .map_err(|_| SendError::InDoubt)?
                            .ok_or(SendError::InDoubt)?;
                        if !current.matches_frozen(&entry) {
                            return Err(SendError::InDoubt);
                        }
                        if !physical_outbox.matches(&self.dir)
                            || !physical_owner.owns(&states, &entry.agent)
                        {
                            return Err(SendError::InDoubt);
                        }
                        if state_after_sync.incarnation.as_ref().is_some_and(|i| {
                            i.workspace_id != entry.intent.workspace_id
                                || i.agent_id != entry.intent.agent_id
                        }) {
                            return Err(SendError::InDoubt);
                        }
                        let witness_changed = current != entry;
                        revision_advanced |= current.dispatch_revision != entry.dispatch_revision;
                        entry = current;
                        if let Some(result) = entry.terminal_result() {
                            return result;
                        }
                        if witness_changed || !bound_after_sync {
                            if let Some(result) = self.observe_and_reload(
                                &mut on_outcome_only,
                                &file,
                                &mut entry,
                                &states,
                                client,
                                &mut revision_advanced,
                                &physical_owner,
                                &physical_outbox,
                            )? {
                                return result;
                            }
                            // This invocation can learn the exact nested outcome,
                            // never issue an outer POST after sync advanced it.
                            match frozen.outcome(client) {
                                Err(SendError::NotAccepted) => Err(SendError::InDoubt),
                                other => other,
                            }
                        } else {
                            match frozen.send(client) {
                                Err(SendError::Refused(
                                    refusal @ (Refusal::Forbidden
                                    | Refusal::RateLimited
                                    | Refusal::Unauthorized
                                    | Refusal::Invalid
                                    | Refusal::Stale),
                                )) if earlier_dispatch_possible => {
                                    // A present-bearer/proof refusal says nothing
                                    // about the earlier exact operation's acceptance.
                                    // Confirm its original receipt/deletion first.
                                    match frozen.outcome(client) {
                                        accepted @ Ok(_) => accepted,
                                        deleted @ Err(SendError::OriginalUnavailable) => deleted,
                                        // Keep a failed current bearer available to
                                        // Gate's one renewal path when lookup cannot
                                        // settle the original. Never terminalize it.
                                        Err(_) if refusal == Refusal::Unauthorized => {
                                            Err(SendError::Refused(Refusal::Unauthorized))
                                        }
                                        Err(SendError::NotAccepted) => Err(SendError::InDoubt),
                                        other => other,
                                    }
                                }
                                other => other,
                            }
                        }
                    }
                    // A current foreign owner proves nothing about a prior send
                    // after retention erased this operation's old ownership.
                    // Only our durable never-dispatched witness permits a
                    // terminal unsent verdict. Legacy entries are uncertain.
                    Err(SendError::AnswerTaken) if entry.may_have_sent == Some(false) => {
                        Err(SendError::AnswerTaken)
                    }
                    Err(SendError::AnswerReserved) if entry.may_have_sent == Some(false) => {
                        Err(SendError::AnswerReserved)
                    }
                    Err(
                        SendError::AnswerTaken
                        | SendError::AnswerUnknown
                        | SendError::AnswerReserved,
                    ) => {
                        if let Some(result) = self.observe_and_reload(
                            &mut on_outcome_only,
                            &file,
                            &mut entry,
                            &states,
                            client,
                            &mut revision_advanced,
                            &physical_owner,
                            &physical_outbox,
                        )? {
                            return result;
                        }
                        match frozen.outcome(client) {
                            Ok(receipt) => Ok(receipt),
                            Err(SendError::NotAccepted) => Err(SendError::InDoubt),
                            Err(other) => Err(other),
                        }
                    }
                    Err(SendError::ClaimNotSaved) if entry.may_have_sent != Some(false) => {
                        if let Some(result) = self.observe_and_reload(
                            &mut on_outcome_only,
                            &file,
                            &mut entry,
                            &states,
                            client,
                            &mut revision_advanced,
                            &physical_owner,
                            &physical_outbox,
                        )? {
                            return result;
                        }
                        match frozen.outcome(client) {
                            Err(SendError::NotAccepted) => Err(SendError::InDoubt),
                            other => other,
                        }
                    }
                    Err(other) => return Err(other),
                }
            }
        } else {
            match frozen.outcome(client) {
                Ok(receipt) => Ok(receipt),
                Err(SendError::NotAccepted) => Err(if revision_advanced {
                    SendError::InDoubt
                } else if classify_missing {
                    SendError::NotAccepted
                } else {
                    SendError::Unconfigured
                }),
                Err(other) => Err(other),
            }
        };
        // A remote/observer callback can also rebind storage while HTTP is
        // outstanding. Never persist its result into a replacement namespace.
        if !physical_outbox.matches(&self.dir) {
            return Err(SendError::InDoubt);
        }
        if !physical_owner.owns(&states, &entry.agent) {
            return Err(SendError::InDoubt);
        }
        let expected_terminal = entry.clone();
        match result {
            Ok(receipt) => {
                entry.status = Status::Accepted {
                    receipt: receipt.clone(),
                };
                // Accepted upstream: if this cannot be recorded, the caller
                // must not be told nothing was sent. The Pending entry stays
                // and the same key recovers the original receipt.
                self.save_anchored(&file, &entry, Some(&expected_terminal), &physical_outbox)
                    .map_err(|_| SendError::InDoubt)?;
                Ok(receipt)
            }
            // Rate limited, or the bearer refused or forbidden: this attempt
            // was not accepted, but that says nothing of an earlier one, so
            // stay pending for an exact retry (a 401 bearer may be renewed).
            Err(SendError::Refused(
                refusal @ (Refusal::RateLimited | Refusal::Unauthorized | Refusal::Forbidden),
            )) => Err(SendError::Refused(refusal)),
            Err(SendError::Refused(refusal)) => {
                entry.status = Status::Refused {
                    refusal: refusal_name(refusal).into(),
                };
                // Definitely not accepted. Only a recorded refusal is answered
                // as one: unrecorded, the entry stays Pending and the same key
                // would send again, so the caller must recover with it.
                self.save_anchored(&file, &entry, Some(&expected_terminal), &physical_outbox)
                    .map_err(|_| SendError::InDoubt)?;
                Err(SendError::Refused(refusal))
            }
            Err(SendError::OriginalUnavailable) => {
                entry.status = Status::Refused {
                    refusal: refusal_name(Refusal::OriginalUnavailable).into(),
                };
                self.save_anchored(&file, &entry, Some(&expected_terminal), &physical_outbox)
                    .map_err(|_| SendError::InDoubt)?;
                Err(SendError::OriginalUnavailable)
            }
            Err(SendError::AnswerTaken) => {
                entry.status = Status::Refused {
                    refusal: ANSWERED.into(),
                };
                // Unrecorded, the operation could send later: this attempt
                // sent nothing, but the caller is not told it is settled.
                self.save_anchored(&file, &entry, Some(&expected_terminal), &physical_outbox)
                    .map_err(|_| SendError::ClaimNotSaved)?;
                Err(SendError::AnswerTaken)
            }
            // No definite answer: the entry stays pending for an exact retry.
            Err(other) => Err(other),
        }
    }
}

#[cfg(test)]
mod test_before_replace {
    use super::*;
    type Action = (PathBuf, String, bool, Box<dyn FnOnce()>);
    thread_local! { static ACTION: std::cell::RefCell<Option<Action>> = const { std::cell::RefCell::new(None) }; }
    pub struct Guard;
    pub fn arm(dir: PathBuf, key: String, accepted: bool, action: Box<dyn FnOnce()>) -> Guard {
        ACTION.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some((dir, key, accepted, action));
        });
        Guard
    }
    pub fn run(dir: &Path, key: &str, accepted: bool) {
        let action = ACTION.with(|slot| {
            let matches = slot
                .borrow()
                .as_ref()
                .is_some_and(|(d, k, a, _)| d == dir && k == key && *a == accepted);
            if matches {
                slot.borrow_mut().take().map(|(_, _, _, action)| action)
            } else {
                None
            }
        });
        if let Some(action) = action {
            action();
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            ACTION.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
}

#[cfg(test)]
mod test_before_witness {
    use super::*;
    type Action = (PathBuf, String, Box<dyn FnOnce()>);
    thread_local! {
        static ACTION: std::cell::RefCell<Option<Action>> = const { std::cell::RefCell::new(None) };
    }
    pub struct Guard;
    pub fn arm(dir: PathBuf, key: String, action: Box<dyn FnOnce()>) -> Guard {
        ACTION.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some((dir, key, action));
        });
        Guard
    }
    pub fn run(dir: &Path, key: &str) {
        let action = ACTION.with(|slot| {
            let matches = slot
                .borrow()
                .as_ref()
                .is_some_and(|(d, k, _)| d == dir && k == key);
            if matches {
                slot.borrow_mut().take().map(|(_, _, action)| action)
            } else {
                None
            }
        });
        if let Some(action) = action {
            action();
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            ACTION.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
}

#[cfg(test)]
pub(crate) mod test_save_failure {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };
    static PANICS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    static PANIC_HITS: Mutex<Vec<(PathBuf, String, usize)>> = Mutex::new(Vec::new());
    /// Owns only this test's exact dir/key panic injection, never a live switch.
    pub struct PanicGuard(PathBuf, String, usize);
    fn panic_hits(dir: &Path, key: &str) -> usize {
        PANIC_HITS
            .lock()
            .unwrap()
            .iter()
            .find(|(d, k, _)| d == dir && k == key)
            .map_or(0, |(_, _, n)| *n)
    }
    impl PanicGuard {
        pub fn hits(&self) -> usize {
            panic_hits(&self.0, &self.1) - self.2
        }
    }
    pub fn arm_panic(private: &Path, key: &str) -> PanicGuard {
        let dir = private.join("op-sender-outbox");
        let before = panic_hits(&dir, key);
        PANICS.lock().unwrap().push((dir.clone(), key.into()));
        PanicGuard(dir, key.into(), before)
    }
    impl Drop for PanicGuard {
        fn drop(&mut self) {
            let mut values = PANICS.lock().unwrap();
            if let Some(i) = values
                .iter()
                .position(|(d, k)| d == &self.0 && k == &self.1)
            {
                values.remove(i);
            }
        }
    }
    pub(super) fn panic_if_armed(dir: &Path, key: &str) {
        let armed = PANICS
            .lock()
            .unwrap()
            .iter()
            .any(|(d, k)| d == dir && k == key);
        if armed {
            {
                let mut hits = PANIC_HITS.lock().unwrap();
                if let Some((_, _, n)) = hits.iter_mut().find(|(d, k, _)| d == dir && k == key) {
                    *n += 1;
                } else {
                    hits.push((dir.into(), key.into(), 1));
                }
            }
            // Actual accepted-status save boundary, after any upstream effect.
            // Neither injection mutex remains locked during unwinding.
            panic!("test-only post-accept journal writer panic");
        }
    }
    static FAILURES: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    static HITS: Mutex<Vec<(PathBuf, String, usize)>> = Mutex::new(Vec::new());
    pub struct Guard(PathBuf, String, usize);
    fn hit_count(dir: &Path, key: &str) -> usize {
        HITS.lock()
            .unwrap()
            .iter()
            .find(|(d, k, _)| d == dir && k == key)
            .map_or(0, |(_, _, n)| *n)
    }
    impl Guard {
        pub fn hits(&self) -> usize {
            hit_count(&self.0, &self.1) - self.2
        }
    }
    pub fn arm(private: &Path, key: &str) -> Guard {
        let dir = private.join("op-sender-outbox");
        FAILURES.lock().unwrap().push((dir.clone(), key.into()));
        let before = hit_count(&dir, key);
        Guard(dir, key.into(), before)
    }
    pub(super) fn armed(dir: &Path, key: &str) -> bool {
        let armed = FAILURES
            .lock()
            .unwrap()
            .iter()
            .any(|(d, k)| d == dir && k == key);
        if armed {
            let mut hits = HITS.lock().unwrap();
            if let Some((_, _, count)) = hits.iter_mut().find(|(d, k, _)| d == dir && k == key) {
                *count += 1;
            } else {
                hits.push((dir.to_path_buf(), key.into(), 1));
            }
        }
        armed
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let mut failures = FAILURES.lock().unwrap();
            if let Some(i) = failures
                .iter()
                .position(|(d, k)| d == &self.0 && k == &self.1)
            {
                failures.remove(i);
            }
        }
    }
}

// Protected-mode tests need real directory sync, which protected mode
// requires and which is Unsupported off Unix (where protected mode is
// refused instead: see `op_sender::tests` and the injected `test_sync`
// cases). They are compiled and run on Unix only.
#[cfg(all(test, unix))]
mod tests {
    use super::super::enrollment::SenderStates;
    use super::super::http::tests::{
        dm, enrolled, enrollment_answer, fail, fake_engine, OwnedEngineSeen, Seen,
    };
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// A fake Engine whose DM replays by Idempotency-Key, like the real one:
    /// the same key yields the same message, so duplicates are visible as a
    /// second distinct id. `drop` loses answers while set.
    fn engine(
        drop: Arc<Mutex<bool>>,
        missing: bool,
    ) -> (String, OwnedEngineSeen, Arc<Mutex<HashMap<String, String>>>) {
        let created: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let made = created.clone();
        let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/dm" => {
                let key = r.header("Idempotency-Key").unwrap().to_string();
                let mut made = made.lock().unwrap();
                let next = format!("70000000000000000{}", made.len() + 1);
                let id = made.entry(key).or_insert(next).clone();
                if *drop.lock().unwrap() {
                    return None;
                }
                Some((
                    201,
                    serde_json::json!({"ok": true, "data": {"id": id, "message": {"id": id}}})
                        .to_string(),
                ))
            }
            "/v1/agent/sender-incarnation/outcome" if missing => {
                Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into()))
            }
            "/v1/agent/sender-incarnation/outcome" => None,
            "/v1/messages/9/replies" => fail(409, "sender_incarnation_stale"),
            _ => enrollment_answer(r),
        }));
        (url, seen, created)
    }

    #[test]
    fn n19_ordinary_reservation_reads_require_the_real_shared_actor_namespace_and_closed_unknowns()
    {
        use super::super::hook::{admit, Mode};
        for phase in ["pending", "refused", "missing", "corrupt"] {
            let (url, seen) = fake_engine(Box::new(|r| enrollment_answer(r)));
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            let owner = states.lock("local-1").unwrap();
            let prepared = outbox
                .prepare_locked_with(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "reserved-key",
                    &client,
                    &owner,
                    Some(AnswerPlan {
                        target: Some("parent".into()),
                        pre_queue: true,
                    }),
                )
                .unwrap();
            drop(prepared);
            let file = outbox.path("local-1", "reserved-key").unwrap();
            match phase {
                "refused" => {
                    let mut entry = outbox.load(&file).unwrap().unwrap();
                    entry.status = Status::Refused {
                        refusal: "sender_incarnation_stale".into(),
                    };
                    outbox.save(&file, &entry).unwrap();
                }
                "missing" => {
                    std::fs::remove_file(&file).unwrap();
                    outbox.settle().unwrap();
                }
                "corrupt" => {
                    std::fs::write(&file, b"not a journal entry").unwrap();
                    outbox.settle().unwrap();
                }
                _ => {}
            }
            drop(owner);
            states.set_approved_ref("local-1", None).unwrap();
            let before_http = seen.lock().unwrap().len();
            if phase != "missing" {
                let same_key = admit(folder.path(), "local-1", Some("reserved-key")).unwrap();
                assert_eq!(
                    same_key.mode,
                    Mode::Protected,
                    "a journaled key cannot masquerade as ordinary"
                );
                assert_eq!(
                    outbox.reservation_needed_ordinary(
                        "local-1",
                        "reserved-key",
                        "parent",
                        &same_key
                    ),
                    Err(SendError::Unconfigured)
                );
                drop(same_key);
            }
            let mut ordinary = admit(folder.path(), "local-1", Some("different-key")).unwrap();
            assert_eq!(ordinary.mode, Mode::Ordinary);
            assert!(
                matches!(states.lock("local-1"), Err(super::super::EnrollError::Busy)),
                "real shared ownership stays live during the read"
            );
            assert_eq!(
                outbox.reservation_needed_ordinary("local-1", "reserved-key", "parent", &ordinary),
                if phase == "corrupt" {
                    Err(SendError::Storage)
                } else {
                    Ok(phase == "pending")
                }
            );
            assert_eq!(
                outbox.reservation_needed_ordinary(
                    "foreign-actor",
                    "reserved-key",
                    "parent",
                    &ordinary
                ),
                Err(SendError::Unconfigured),
                "guard does not own another actor"
            );
            let other = tempfile::tempdir().unwrap();
            assert_eq!(
                Outbox::new(other.path()).reservation_needed_ordinary(
                    "local-1",
                    "reserved-key",
                    "parent",
                    &ordinary
                ),
                Err(SendError::Unconfigured),
                "same actor text is not another canonical namespace"
            );
            ordinary.mode = Mode::Protected;
            assert_eq!(
                outbox.reservation_needed_ordinary("local-1", "reserved-key", "parent", &ordinary),
                Err(SendError::Unconfigured),
                "changing public mode cannot grant another kind of authority"
            );
            ordinary.mode = Mode::Ordinary;
            assert!(matches!(
                states.lock("local-1"),
                Err(super::super::EnrollError::Busy)
            ));
            assert_eq!(
                seen.lock().unwrap().len(),
                before_http,
                "read-only arbitration never calls challenge, enroll, outcome or POST"
            );
            drop(ordinary);
            assert!(states.lock("local-1").is_ok());
        }
    }

    fn dm_requests(seen: &Arc<Mutex<Vec<Seen>>>) -> Vec<Seen> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/v1/dm")
            .cloned()
            .collect()
    }

    #[test]
    fn n19_journal_fifo_refusal_on_open_boundary_preserves_regular_restore() {
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        let Some(home) = super::super::fifo_test_child::home(concat!(
            module_path!(),
            "::",
            "n19_journal_fifo_refusal_on_open_boundary_preserves_regular_restore"
        )) else {
            return;
        };
        let (url, _seen) = fake_engine(Box::new(|r| enrollment_answer(r)));
        let states = SenderStates::new(&home);
        let keys = super::super::KeyStore::new(&home);
        states
            .set_approved_ref("local-1", Some("enrollment-test"))
            .unwrap();
        let client = Client::loopback_for_tests(&url, "at_test");
        super::super::run(
            &states,
            &keys,
            "local-1",
            super::super::Operation::Enroll,
            &client,
        )
        .unwrap();
        let outbox = Outbox::new(&home);
        let owner = states.lock("local-1").unwrap();
        let prepared = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &dm(),
                "fifo-journal",
                &client,
                &owner,
            )
            .unwrap();
        drop(prepared);
        let file = outbox.path("local-1", "fifo-journal").unwrap();
        let original = outbox.load(&file).unwrap().unwrap();
        assert!(original.consistent());
        let bytes = std::fs::read(&file).unwrap();
        // This calls exactly the production post-stat open boundary on the
        // replaced path, without timing a stat/open race or adding a writer.
        std::fs::remove_file(&file).unwrap();
        let name = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        super::super::fifo_test_child::loading(&home);
        let result = open_regular_journal(&file);
        assert!(matches!(result, Err(SendError::Storage)));
        assert!(std::fs::symlink_metadata(&file)
            .unwrap()
            .file_type()
            .is_fifo());
        assert!(
            matches!(states.lock("local-1"), Err(super::super::EnrollError::Busy)),
            "the real caller still owns its actor lock during refusal"
        );
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, &bytes).unwrap();
        let restored = outbox.load(&file).unwrap().unwrap();
        assert!(restored.consistent());
        assert_eq!(restored.intent, original.intent);
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        drop(owner);
        super::super::fifo_test_child::complete(&home);
    }

    #[test]
    fn a_present_symlink_or_nonregular_journal_never_releases_a_reservation() {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::new(folder.path());
        let guard = states.lock("actor").unwrap();
        let outbox = Outbox::new(folder.path());
        std::fs::create_dir(&outbox.dir).unwrap();
        outbox.settle().unwrap();
        let path = outbox.path("actor", "key").unwrap();
        assert_eq!(
            outbox.reservation_needed("actor", "key", "42", &guard),
            Ok(false)
        );
        for target in [folder.path().join("missing"), folder.path().join("present")] {
            std::fs::write(folder.path().join("present"), b"{}").unwrap();
            std::os::unix::fs::symlink(target, &path).unwrap();
            assert!(outbox.has_entry("actor", "key").unwrap());
            assert!(matches!(
                outbox.reservation_needed("actor", "key", "42", &guard),
                Err(SendError::Storage)
            ));
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            outbox.reservation_needed("actor", "key", "42", &guard),
            Err(SendError::Storage)
        ));
    }

    #[test]
    fn a_fixed_answer_requires_a_claim_callback_and_unknown_ownership_only_queries_outcome() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let outcome = Arc::new(AtomicUsize::new(0));
        let mode = outcome.clone();
        let (url, seen) = fake_engine(Box::new(move |r| {
            match r.path.as_str() {
            "/v1/dm" => panic!("unknown ownership must never POST"),
            "/v1/agent/sender-incarnation/outcome" => match mode.load(SeqCst) {
                0 => Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into())),
                1 => None,
                2 => Some((200, r#"{"ok":true,"data":{"status":"accepted","message_id":"77","outcome":{"id":"77"}}}"#.into())),
                _ => fail(410, "sender_original_unavailable"),
            },
            _ => enrollment_answer(r),
        }
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let owner = states.lock("local-1").unwrap();
        let prepare = |key: &str| {
            outbox
                .prepare_locked_with(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    key,
                    &client,
                    &owner,
                    Some(AnswerPlan {
                        target: Some("parent".into()),
                        pre_queue: false,
                    }),
                )
                .unwrap()
        };
        let before = seen.lock().unwrap().len();
        assert_eq!(
            outbox.dispatch(prepare("fixed"), &client),
            Err(SendError::AnswerUnknown)
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "no callback means no HTTP"
        );
        for mode in [0, 1] {
            outcome.store(mode, SeqCst);
            assert_eq!(
                outbox.dispatch_with(prepare("fixed"), &client, &mut || Err(
                    SendError::AnswerUnknown
                )),
                Err(SendError::InDoubt)
            );
            assert!(
                !prepare("fixed").completed(),
                "uncertainty stays pending, not terminal Ready"
            );
            assert!(matches!(
                outbox
                    .load(&outbox.path("local-1", "fixed").unwrap())
                    .unwrap()
                    .unwrap()
                    .status,
                Status::Pending
            ));
        }
        outcome.store(2, SeqCst);
        assert_eq!(
            outbox
                .dispatch_with(prepare("fixed"), &client, &mut || Err(
                    SendError::AnswerUnknown
                ))
                .unwrap()
                .message_id,
            "77"
        );
        assert!(prepare("fixed").completed());
        outcome.store(3, SeqCst);
        assert_eq!(
            outbox.dispatch_with(prepare("deleted"), &client, &mut || Err(
                SendError::AnswerUnknown
            )),
            Err(SendError::OriginalUnavailable)
        );
        assert!(prepare("deleted").completed());
        assert_eq!(
            outbox.dispatch(prepare("deleted"), &client),
            Err(SendError::OriginalUnavailable)
        );
        let legacy = prepare("legacy-foreign");
        if let Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
            file,
            mut entry,
            ..
        }) = legacy
        {
            entry.may_have_sent = None;
            outbox.save(&file, &entry).unwrap();
        } else {
            panic!("fresh pending operation");
        }
        for mode in [0, 1] {
            outcome.store(mode, SeqCst);
            assert_eq!(
                outbox.dispatch_with(prepare("legacy-foreign"), &client, &mut || Err(
                    SendError::AnswerTaken
                )),
                Err(SendError::InDoubt)
            );
            assert!(
                !prepare("legacy-foreign").completed(),
                "legacy uncertainty stays pending"
            );
            assert!(matches!(
                outbox
                    .load(&outbox.path("local-1", "legacy-foreign").unwrap())
                    .unwrap()
                    .unwrap()
                    .status,
                Status::Pending
            ));
        }
        outcome.store(2, SeqCst);
        assert_eq!(
            outbox
                .dispatch_with(prepare("legacy-foreign"), &client, &mut || Err(
                    SendError::AnswerTaken
                ))
                .unwrap()
                .message_id,
            "77"
        );
        assert_eq!(
            outbox.dispatch_with(prepare("never-dispatched"), &client, &mut || Err(
                SendError::AnswerTaken
            )),
            Err(SendError::AnswerTaken)
        );
        assert!(prepare("never-dispatched").completed());
        assert_eq!(
            outbox.dispatch(prepare("never-dispatched"), &client),
            Err(SendError::AnswerTaken)
        );
    }

    #[test]
    fn a_failed_pre_http_dispatch_witness_save_sends_nothing() {
        let (url, seen, _) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let owner = states.lock("local-1").unwrap();
        let prepared = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &dm(),
                "dispatch-save",
                &client,
                &owner,
            )
            .unwrap();
        // Dispatch now first settles/reloads the latest entry. Inject the
        // fault only after that succeeds, at the pre-HTTP witness write.
        let mut fault = None;
        assert_eq!(
            outbox.dispatch_with(prepared, &client, &mut || {
                fault = Some(super::test_save_failure::arm(
                    folder.path(),
                    "dispatch-save",
                ));
                Ok(())
            }),
            Err(SendError::InDoubt)
        );
        drop(fault);
        assert_eq!(
            outbox
                .load(&outbox.path("local-1", "dispatch-save").unwrap())
                .unwrap()
                .unwrap()
                .may_have_sent,
            Some(false)
        );
        assert!(
            dm_requests(&seen).is_empty(),
            "no HTTP before durable dispatch witness"
        );
    }

    #[test]
    fn a_lost_answer_stays_pending_and_resolves_to_exactly_one_message_after_a_restart() {
        let drop = Arc::new(Mutex::new(true));
        let (url, seen, created) = engine(drop.clone(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-1", &client),
            Err(SendError::NotAccepted)
        );
        // A restart: fresh handles on the same directory.
        *drop.lock().unwrap() = false;
        let (states2, keys2, outbox2) = (
            SenderStates::new(folder.path()),
            KeyStore::new(folder.path()),
            Outbox::new(folder.path()),
        );
        let receipt = outbox2
            .send(
                &states2,
                &keys2,
                "local-1",
                "/v1/dm",
                &dm(),
                "op-1",
                &client,
            )
            .unwrap();
        let sent = dm_requests(&seen);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body, sent[1].body, "identical bytes");
        assert_eq!(
            sent[0].header(super::super::PROOF_HEADER),
            sent[1].header(super::super::PROOF_HEADER)
        );
        assert_eq!(created.lock().unwrap().len(), 1, "exactly one message");
        // Accepted: answered from the journal, no network.
        assert_eq!(
            outbox2
                .send(
                    &states2,
                    &keys2,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "op-1",
                    &client
                )
                .unwrap(),
            receipt
        );
        assert_eq!(dm_requests(&seen).len(), 2);
    }

    #[test]
    fn nothing_is_sent_unless_the_journal_entry_is_durable() {
        fn failing(dir: &Path) -> std::io::Result<()> {
            if dir.file_name().is_some_and(|n| n == "op-sender-outbox") {
                return Err(std::io::Error::other("injected"));
            }
            sync_dir(dir)
        }
        let (url, seen, _created) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::with_sync(folder.path(), failing);
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-2", &client),
            Err(SendError::Storage)
        );
        assert!(dm_requests(&seen).is_empty());
    }

    #[test]
    fn a_changed_enrollment_is_never_resent_only_asked_about() {
        let drop = Arc::new(Mutex::new(true));
        let (url, seen, _created) = engine(drop.clone(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert!(outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-3", &client)
            .is_err());
        *drop.lock().unwrap() = false;
        states
            .set_approved_ref("local-1", Some("another-approval"))
            .unwrap();
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-3", &client),
            Err(SendError::Unconfigured)
        );
        assert_eq!(
            dm_requests(&seen).len(),
            1,
            "not resent under a changed approval"
        );
        let last = seen.lock().unwrap().last().unwrap().path.clone();
        assert_eq!(last, "/v1/agent/sender-incarnation/outcome");
    }

    #[test]
    fn a_reused_key_with_another_body_and_a_definite_refusal_are_not_resent() {
        let (url, seen, _created) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-4", &client)
            .unwrap();
        let other = serde_json::json!({"to": "worker", "text": "different", "mode": "wait"});
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &other, "op-4", &client),
            Err(SendError::Refused(Refusal::IdempotencyReused))
        );
        assert_eq!(dm_requests(&seen).len(), 1);
        let reply = serde_json::json!({"text": "x"});
        let stale = outbox.send(
            &states,
            &keys,
            "local-1",
            "/v1/messages/9/replies",
            &reply,
            "op-5",
            &client,
        );
        assert_eq!(stale, Err(SendError::Refused(Refusal::Stale)));
        let replies = |s: &Arc<Mutex<Vec<Seen>>>| {
            s.lock()
                .unwrap()
                .iter()
                .filter(|r| r.path == "/v1/messages/9/replies")
                .count()
        };
        assert_eq!(replies(&seen), 1);
        assert_eq!(
            outbox.send(
                &states,
                &keys,
                "local-1",
                "/v1/messages/9/replies",
                &reply,
                "op-5",
                &client
            ),
            stale
        );
        assert_eq!(replies(&seen), 1, "a recorded refusal is not resent");
    }

    #[test]
    fn the_journal_holds_no_bearer_or_private_key() {
        let (url, _seen, _created) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-6", &client)
            .unwrap();
        let key_file = std::fs::read(folder.path().join("op-sender-keys/local-1.pkcs8")).unwrap();
        let key_b64 = STANDARD.encode(&key_file);
        for file in std::fs::read_dir(folder.path().join("op-sender-outbox")).unwrap() {
            let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
            assert!(!text.contains("at_test"), "bearer in journal");
            assert!(!text.contains(&key_b64), "private key in journal");
        }
    }

    #[test]
    fn an_entry_is_never_sent_or_asked_about_over_another_origin() {
        let drop = Arc::new(Mutex::new(true));
        let (url, _seen, _created) = engine(drop.clone(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert!(outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-7", &client)
            .is_err());
        // A second server on another origin: it must see nothing at all.
        let (other_url, other_seen, _c) = engine(Arc::default(), true);
        let other = Client::loopback_for_tests(&other_url, "at_test");
        assert_ne!(other.origin(), client.origin());
        let owner = states.lock("local-1").unwrap();
        let prepared = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &dm(),
                "op-7",
                &client,
                &owner,
            )
            .unwrap();
        assert_eq!(
            outbox.dispatch_with(prepared, &other, &mut || panic!(
                "origin checked before claim"
            )),
            Err(SendError::Unconfigured)
        );
        std::mem::drop(owner);
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-7", &other),
            Err(SendError::Unconfigured)
        );
        assert!(
            other_seen.lock().unwrap().is_empty(),
            "no HTTP to another origin"
        );
    }

    #[test]
    fn a_rate_limited_send_stays_pending_and_is_accepted_once_after_a_restart() {
        let limited = Arc::new(Mutex::new(true));
        let created: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let (l, made) = (limited.clone(), created.clone());
        let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/dm" if *l.lock().unwrap() => fail(429, "rate_limited"),
            "/v1/dm" => {
                let key = r.header("Idempotency-Key").unwrap().to_string();
                let mut made = made.lock().unwrap();
                let next = format!("80000000000000000{}", made.len() + 1);
                let id = made.entry(key).or_insert(next).clone();
                Some((
                    201,
                    serde_json::json!({"ok": true, "data": {"id": id}}).to_string(),
                ))
            }
            _ => enrollment_answer(r),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-8", &client),
            Err(SendError::Refused(Refusal::RateLimited))
        );
        *limited.lock().unwrap() = false;
        let (states2, keys2, outbox2) = (
            SenderStates::new(folder.path()),
            KeyStore::new(folder.path()),
            Outbox::new(folder.path()),
        );
        let receipt = outbox2
            .send(
                &states2,
                &keys2,
                "local-1",
                "/v1/dm",
                &dm(),
                "op-8",
                &client,
            )
            .unwrap();
        let sent = dm_requests(&seen);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body, sent[1].body, "the same frozen request");
        assert_eq!(created.lock().unwrap().len(), 1, "accepted once");
        assert_eq!(
            outbox2
                .send(
                    &states2,
                    &keys2,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "op-8",
                    &client
                )
                .unwrap(),
            receipt
        );
        assert_eq!(dm_requests(&seen).len(), 2);
    }

    thread_local! {
        static FAIL_STATE_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// State-directory syncs still allowed once failing is switched on.
        static STATE_SYNCS_ALLOWED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn state_sync(dir: &Path) -> std::io::Result<()> {
        if FAIL_STATE_SYNC.with(std::cell::Cell::get)
            && dir.file_name().is_some_and(|n| n == "op-sender-state")
        {
            let allowed = STATE_SYNCS_ALLOWED.with(std::cell::Cell::get);
            if allowed == 0 {
                return Err(std::io::Error::other("injected"));
            }
            STATE_SYNCS_ALLOWED.with(|n| n.set(allowed - 1));
        }
        sync_dir(dir)
    }

    #[test]
    fn a_visible_but_unsynced_re_enabled_ref_never_leads_to_a_resend() {
        let drop = Arc::new(Mutex::new(true));
        let (url, seen, _created) = engine(drop.clone(), true);
        let (folder, _states, keys, client) = enrolled(&url);
        let states = SenderStates::with_sync(folder.path(), state_sync);
        let outbox = Outbox::new(folder.path());
        assert!(outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-9", &client)
            .is_err());
        *drop.lock().unwrap() = false;
        // The operator disables the ref durably, then re-enables it, but the
        // state directory sync after that rename fails: visible, not durable.
        states.set_approved_ref("local-1", None).unwrap();
        // Its save syncs the temp file's directory (allowed), renames, then
        // the sync after the rename fails.
        STATE_SYNCS_ALLOWED.with(|n| n.set(1));
        FAIL_STATE_SYNC.with(|f| f.set(true));
        assert!(states
            .set_approved_ref("local-1", Some("enrollment-test"))
            .is_err());
        assert_eq!(
            states
                .load("local-1")
                .unwrap()
                .approved_enrollment_ref
                .as_deref(),
            Some("enrollment-test"),
            "visible after the failed sync"
        );
        let before = seen.lock().unwrap().len();
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-9", &client),
            Err(SendError::Storage)
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "no HTTP while it cannot be settled"
        );
        FAIL_STATE_SYNC.with(|f| f.set(false));
    }

    #[test]
    fn a_cached_original_unavailable_is_the_same_error_as_when_first_learned() {
        let (url, seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            "/v1/messages/8/replies" => fail(410, "sender_original_unavailable"),
            _ => enrollment_answer(r),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let reply = serde_json::json!({"text": "x"});
        let first = outbox.send(
            &states,
            &keys,
            "local-1",
            "/v1/messages/8/replies",
            &reply,
            "op-10",
            &client,
        );
        assert_eq!(first, Err(SendError::OriginalUnavailable));
        let sends = seen.lock().unwrap().len();
        assert_eq!(
            outbox.send(
                &states,
                &keys,
                "local-1",
                "/v1/messages/8/replies",
                &reply,
                "op-10",
                &client
            ),
            first
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            sends,
            "answered from the journal"
        );
    }

    /// Rewrites the actor's stored incarnation (the immutable Engine ids)
    /// to simulate a different actor or workspace now behind the same id.
    fn change_engine_ids(folder: &Path, workspace: Option<&str>, actor: Option<&str>) {
        let file = folder.join("op-sender-state/local-1.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        if let Some(w) = workspace {
            state["incarnation"]["workspace_id"] = w.into();
        }
        if let Some(a) = actor {
            state["incarnation"]["agent_id"] = a.into();
        }
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
    }

    #[test]
    fn a_changed_engine_workspace_or_actor_gets_no_cached_receipt_and_no_network() {
        for (workspace, actor) in [(Some("9999"), None), (None, Some("300000000000000099"))] {
            // Accepted entry.
            let (url, seen, _c) = engine(Arc::default(), true);
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            outbox
                .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-11", &client)
                .unwrap();
            change_engine_ids(folder.path(), workspace, actor);
            let before = seen.lock().unwrap().len();
            assert_eq!(
                outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-11", &client),
                Err(SendError::Unconfigured),
                "accepted {workspace:?} {actor:?}"
            );
            assert_eq!(seen.lock().unwrap().len(), before);
            // Pending entry: not resent and not asked about either.
            let drop = Arc::new(Mutex::new(true));
            let (url, seen, _c) = engine(drop.clone(), true);
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            assert!(outbox
                .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-12", &client)
                .is_err());
            *drop.lock().unwrap() = false;
            change_engine_ids(folder.path(), workspace, actor);
            let before = seen.lock().unwrap().len();
            assert_eq!(
                outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-12", &client),
                Err(SendError::Unconfigured),
                "pending {workspace:?} {actor:?}"
            );
            assert_eq!(
                seen.lock().unwrap().len(),
                before,
                "no outcome lookup either"
            );
        }
    }

    fn copied_journal_entry_rejects_a_different_lookup_key(case: &str) {
        let dropping = Arc::new(Mutex::new(case == "pending"));
        let lose = dropping.clone();
        let refusing = case == "refused";
        let (url, seen) = fake_engine(Box::new(move |request| {
            match request.path.as_str() {
            "/v1/dm" if refusing => fail(409, "sender_incarnation_stale"),
            "/v1/dm" if *lose.lock().unwrap() => None,
            "/v1/dm" => Some((
                201,
                r#"{"ok":true,"data":{"id":"700000000000000001","message":{"id":"700000000000000001"}}}"#.into(),
            )),
            "/v1/agent/sender-incarnation/outcome" => {
                Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into()))
            }
            _ => enrollment_answer(request),
        }
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let body = dm();
        let original = outbox.send(
            &states, &keys, "local-1", "/v1/dm", &body, "copied-a", &client,
        );
        match case {
            "accepted" => assert!(original.is_ok()),
            "refused" => assert_eq!(original, Err(SendError::Refused(Refusal::Stale))),
            "pending" => assert_eq!(original, Err(SendError::NotAccepted)),
            _ => unreachable!(),
        }
        let a = outbox.path("local-1", "copied-a").unwrap();
        let b = outbox.path("local-1", "copied-b").unwrap();
        let entry = outbox.load(&a).unwrap().unwrap();
        assert!(entry.consistent(), "the copied record itself is valid");
        assert_eq!(entry.intent.request_key, "copied-a");
        assert_eq!(entry.agent, "local-1");
        assert_eq!(entry.origin, client.origin());
        assert_eq!(entry.path, "/v1/dm");
        assert_eq!(
            STANDARD.decode(&entry.body).unwrap(),
            serde_json::to_vec(&body).unwrap()
        );
        assert!(matches!(
            (case, &entry.status),
            ("accepted", Status::Accepted { .. })
                | ("refused", Status::Refused { .. })
                | ("pending", Status::Pending)
        ));
        assert_ne!(a, b);
        let bytes = std::fs::read(&a).unwrap();
        // A valid A entry restored into B's digest-named file differs only
        // from the caller's requested key: actor, path, body and origin match.
        std::fs::copy(&a, &b).unwrap();
        outbox.settle().unwrap();
        let before = seen.lock().unwrap().len();
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &body, "copied-b", &client),
            Err(SendError::Storage),
            "{case}: never replay or dispatch another key's entry"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "{case}: no POST or outcome lookup"
        );
        assert_eq!(std::fs::read(&a).unwrap(), bytes);
        assert_eq!(
            std::fs::read(&b).unwrap(),
            bytes,
            "mismatch never rewrites the restored record"
        );

        // The matching A lookup retains the original cache/retry behavior.
        *dropping.lock().unwrap() = false;
        let replay = outbox.send(
            &states, &keys, "local-1", "/v1/dm", &body, "copied-a", &client,
        );
        if case == "pending" {
            assert_eq!(replay.unwrap().message_id, "700000000000000001");
            assert_eq!(seen.lock().unwrap().len(), before + 1);
            let sent = dm_requests(&seen);
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].header("Idempotency-Key"), Some("copied-a"));
            assert_eq!(sent[1].header("Idempotency-Key"), Some("copied-a"));
            assert_eq!(sent[0].body, sent[1].body);
            assert_eq!(
                sent[0].header(super::super::PROOF_HEADER),
                sent[1].header(super::super::PROOF_HEADER)
            );
            // B still holds the copied Pending entry. Even when it would
            // otherwise become outcome-only, its foreign key is Storage.
            states
                .set_approved_ref("local-1", Some("another-approval"))
                .unwrap();
            let before = seen.lock().unwrap().len();
            assert_eq!(
                outbox.send(&states, &keys, "local-1", "/v1/dm", &body, "copied-b", &client),
                Err(SendError::Storage)
            );
            assert_eq!(
                seen.lock().unwrap().len(),
                before,
                "no outcome-only lookup for B"
            );
        } else {
            assert_eq!(replay, original);
            assert_eq!(
                seen.lock().unwrap().len(),
                before,
                "matching terminal A is cached"
            );
        }
    }

    #[test]
    fn an_accepted_journal_copied_to_another_key_is_storage_not_a_cached_receipt() {
        copied_journal_entry_rejects_a_different_lookup_key("accepted");
    }

    #[test]
    fn a_refused_journal_copied_to_another_key_is_storage_not_a_cached_refusal() {
        copied_journal_entry_rejects_a_different_lookup_key("refused");
    }

    #[test]
    fn a_pending_journal_copied_to_another_key_is_storage_without_send_or_outcome() {
        copied_journal_entry_rejects_a_different_lookup_key("pending");
    }

    #[test]
    fn an_inconsistent_entry_is_a_storage_error_with_no_network() {
        let (url, seen, _c) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-13", &client)
            .unwrap();
        let file = std::fs::read_dir(folder.path().join("op-sender-outbox"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .unwrap();
        let entry: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let original = entry.clone();
        let before = seen.lock().unwrap().len();
        let corruptions: [&dyn Fn(&mut Value); 3] = [
            &|e| e["incarnation_header"] = "si_other".into(),
            // Stored bytes that no longer match their digest: a storage
            // failure, not "another request under this key".
            &|e| e["body"] = STANDARD.encode(b"{\"to\":\"worker\"}").into(),
            // A stored intent that fails Intent's own checks never loads.
            &|e| e["intent"]["path"] = "/v1/channels/x/messages".into(),
        ];
        for corrupt in corruptions {
            let mut entry = original.clone();
            corrupt(&mut entry);
            std::fs::write(&file, serde_json::to_vec(&entry).unwrap()).unwrap();
            assert_eq!(
                outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-13", &client),
                Err(SendError::Storage)
            );
        }
        assert_eq!(seen.lock().unwrap().len(), before);
    }

    #[test]
    fn an_unauthorized_answer_stays_pending_for_an_exact_retry_with_a_renewed_bearer() {
        let refuse = Arc::new(Mutex::new(true));
        let r = refuse.clone();
        let (url, seen) = fake_engine(Box::new(move |req| match req.path.as_str() {
            "/v1/dm" if *r.lock().unwrap() => fail(401, "unauthorized"),
            "/v1/dm" => Some((
                201,
                serde_json::json!({"ok": true, "data": {"id": "91"}}).to_string(),
            )),
            _ => enrollment_answer(req),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-14", &client),
            Err(SendError::Refused(Refusal::Unauthorized))
        );
        *refuse.lock().unwrap() = false;
        // The renewed bearer: same origin, new token.
        let renewed = Client::loopback_for_tests(&url, "at_renewed");
        assert_eq!(
            outbox
                .send(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "op-14",
                    &renewed
                )
                .unwrap()
                .message_id,
            "91"
        );
        let sent = dm_requests(&seen);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body, sent[1].body, "the identical frozen request");
        assert_eq!(sent[1].header("Authorization"), Some("Bearer at_renewed"));
    }

    #[test]
    fn an_enrollment_records_its_bearer_digest_never_the_bearer() {
        let (url, _seen) = fake_engine(Box::new(enrollment_answer));
        let (folder, states, _keys, _client) = enrolled(&url);
        let state = states.load("local-1").unwrap();
        assert_eq!(
            state.bound_bearer_sha256,
            Some(super::super::sha256_hex(b"at_test"))
        );
        let saved =
            std::fs::read_to_string(folder.path().join("op-sender-state/local-1.json")).unwrap();
        assert!(!saved.contains("at_test"));
    }

    #[test]
    fn a_plain_403_is_forbidden_not_unauthorized_and_stays_pending() {
        let forbid = Arc::new(Mutex::new(true));
        let f = forbid.clone();
        let (url, _seen) = fake_engine(Box::new(move |req| match req.path.as_str() {
            "/v1/dm" if *f.lock().unwrap() => fail(403, "forbidden"),
            "/v1/dm" => Some((
                201,
                serde_json::json!({"ok": true, "data": {"id": "92"}}).to_string(),
            )),
            _ => enrollment_answer(req),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-15", &client),
            Err(SendError::Refused(Refusal::Forbidden))
        );
        *forbid.lock().unwrap() = false;
        assert_eq!(
            outbox
                .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-15", &client)
                .unwrap()
                .message_id,
            "92"
        );
    }

    #[test]
    fn a_refused_outcome_lookup_after_a_lost_answer_stays_pending_and_in_doubt() {
        // Accepted, the answer lost; the outcome lookup is refused (401).
        let accepted = Arc::new(Mutex::new(false));
        let (a, b) = (accepted.clone(), accepted.clone());
        let (url, _seen) = fake_engine(Box::new(move |req| match req.path.as_str() {
            "/v1/dm" if !*a.lock().unwrap() => {
                *a.lock().unwrap() = true;
                None
            }
            "/v1/dm" => Some((
                201,
                serde_json::json!({"ok": true, "data": {"id": "93"}}).to_string(),
            )),
            "/v1/agent/sender-incarnation/outcome" if *b.lock().unwrap() => {
                fail(401, "unauthorized")
            }
            _ => enrollment_answer(req),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert_eq!(
            outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-16", &client),
            Err(SendError::OutcomeRefused(Refusal::Unauthorized))
        );
        // Not terminal: the same key goes again (the Engine answers the
        // original by its idempotency key).
        assert_eq!(
            outbox
                .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-16", &client)
                .unwrap()
                .message_id,
            "93"
        );
    }

    #[test]
    fn a_same_family_renewal_needs_the_incarnation_issued_under_the_frozen_ref() {
        // A pending operation: its answer lost, its outcome missing.
        let (url, _seen, _c) = engine(Arc::new(Mutex::new(true)), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert!(outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-17", &client)
            .is_err());
        // The actor's own binding renewal of exactly that incarnation, key
        // and approval is pending.
        let file = folder.path().join("op-sender-state/local-1.json");
        let write = |state: &super::super::SenderState| {
            std::fs::write(&file, serde_json::to_vec(state).unwrap()).unwrap();
        };
        let mut state = states.load("local-1").unwrap();
        let incarnation = state.incarnation.clone().unwrap();
        state.pending = Some(super::super::Pending {
            operation: super::super::Operation::Renew,
            enrollment_request_id: "renew-1".into(),
            approved_enrollment_ref: incarnation.approved_enrollment_ref.clone(),
            runtime_public_key: incarnation.runtime_public_key.clone(),
            expected_current_id: Some(incarnation.id.clone()),
            challenge: None,
            signature: None,
            retired: false,
            terminal: false,
        });
        write(&state);
        let prepared = |states: &SenderStates| {
            let lock = states.lock("local-1").unwrap();
            outbox
                .prepare_locked(
                    states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "op-17",
                    &client,
                    &lock,
                )
                .unwrap()
        };
        let current = states.load("local-1").unwrap();
        assert!(prepared(&states).awaits_same_family_renewal(&current));
        let mut terminal = current.clone();
        terminal.pending.as_mut().unwrap().terminal = true;
        write(&terminal);
        assert!(
            !prepared(&states).awaits_same_family_renewal(&terminal),
            "a definitive renewal failure is never resumable"
        );
        // The stored incarnation issued under another approval: another
        // authority, so outcome-only, never resumed.
        let mut changed = state.clone();
        changed
            .incarnation
            .as_mut()
            .unwrap()
            .approved_enrollment_ref = "approved-other".into();
        write(&changed);
        let current = states.load("local-1").unwrap();
        assert!(!prepared(&states).awaits_same_family_renewal(&current));
    }

    #[test]
    fn a_refusal_that_cannot_be_recorded_stays_pending_and_in_doubt() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        // Armed by the actual DM response, after the pre-HTTP witness save:
        // only the terminal outbox save can hit this directory-sync failure.
        static FAIL_OUTBOX_SYNC: AtomicBool = AtomicBool::new(false);
        static FAILED_SYNCS: AtomicUsize = AtomicUsize::new(0);
        fn outbox_sync(dir: &Path) -> std::io::Result<()> {
            if FAIL_OUTBOX_SYNC.load(Ordering::SeqCst)
                && dir.file_name().is_some_and(|n| n == "op-sender-outbox")
            {
                FAILED_SYNCS.fetch_add(1, Ordering::SeqCst);
                return Err(std::io::Error::other("injected outbox sync failure"));
            }
            super::super::sync_dir(dir)
        }
        struct ResetSync;
        impl Drop for ResetSync {
            fn drop(&mut self) {
                FAIL_OUTBOX_SYNC.store(false, Ordering::SeqCst);
            }
        }
        let _reset = ResetSync;
        for phase in ["terminal-refusal", "stale-missing", "stale-unavailable"] {
            FAIL_OUTBOX_SYNC.store(false, Ordering::SeqCst);
            FAILED_SYNCS.store(0, Ordering::SeqCst);
            let accepted = Arc::new(AtomicBool::new(false));
            let recover_original = accepted.clone();
            let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
                "/v1/dm" => {
                    FAIL_OUTBOX_SYNC.store(true, Ordering::SeqCst);
                    // Unlike a current stale proof, this documented identity
                    // conflict is a terminal refusal of the frozen operation.
                    fail(
                        409,
                        if phase == "terminal-refusal" {
                            "idempotency_key_reused"
                        } else {
                            "sender_incarnation_stale"
                        },
                    )
                }
                "/v1/agent/sender-incarnation/outcome" => {
                    if recover_original.load(Ordering::SeqCst) {
                        Some((200, r#"{"ok":true,"data":{"status":"accepted","message_id":"91","outcome":{"id":"91"}}}"#.into()))
                    } else if phase == "stale-missing" {
                        Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into()))
                    } else {
                        fail(503, "unavailable")
                    }
                }
                _ => enrollment_answer(r),
            }));
            let (folder, states, keys, client) = enrolled(&url);
            let send = |outbox: &Outbox| {
                outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-18", &client)
            };
            let first = send(&Outbox::with_sync(folder.path(), outbox_sync));
            FAIL_OUTBOX_SYNC.store(false, Ordering::SeqCst);
            let failed_syncs = FAILED_SYNCS.load(Ordering::SeqCst);
            let outbox = Outbox::new(folder.path());
            let file = outbox.path("local-1", "op-18").unwrap();
            let pending: Entry = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let first_calls = seen.lock().unwrap().clone();
            // The reopened retry uses normal durable sync. A stale refusal
            // with earlier possible dispatch must learn the original outcome;
            // missing/unavailable is uncertainty, never a cached stale result.
            let again = send(&outbox);
            FAIL_OUTBOX_SYNC.store(false, Ordering::SeqCst);
            let retried: Entry = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let second_calls = seen.lock().unwrap().clone();
            let (recovered, settled) = if phase != "terminal-refusal" {
                accepted.store(true, Ordering::SeqCst);
                let result = send(&outbox);
                FAIL_OUTBOX_SYNC.store(false, Ordering::SeqCst);
                let saved: Entry = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                (Some(result), Some(saved))
            } else {
                (None, None)
            };
            let before_cached = seen.lock().unwrap().len();
            let cached = send(&outbox);
            FAIL_OUTBOX_SYNC.store(false, Ordering::SeqCst);
            let all_calls = seen.lock().unwrap().clone();
            drop(seen); // actual owned fake listener settled before hard assertions

            assert_eq!(
                first,
                Err(SendError::InDoubt),
                "{phase}: unrecorded terminal answer stays uncertain"
            );
            assert!(
                failed_syncs > 0,
                "{phase}: actual post-response terminal sync failed"
            );
            assert_eq!(pending.status, Status::Pending);
            assert_eq!(
                (pending.may_have_sent, pending.dispatch_revision),
                (Some(true), Some(1))
            );
            assert_eq!(first_calls.iter().filter(|r| r.path == "/v1/dm").count(), 1);
            assert!(
                !first_calls
                    .iter()
                    .any(|r| r.path == "/v1/agent/sender-incarnation/outcome"),
                "fresh first refusal has no nonexistent earlier dispatch to query"
            );
            assert!(
                retried.matches_frozen(&pending),
                "same immutable request/actor/enrollment/proof"
            );
            assert_eq!(
                (retried.may_have_sent, retried.dispatch_revision),
                (Some(true), Some(2))
            );
            assert_eq!(
                second_calls.iter().filter(|r| r.path == "/v1/dm").count(),
                2
            );
            let posts: Vec<_> = all_calls.iter().filter(|r| r.path == "/v1/dm").collect();
            for post in &posts {
                assert_eq!(post.body, posts[0].body, "exact frozen retry bytes");
                for header in [
                    super::super::INCARNATION_HEADER,
                    super::super::PROOF_HEADER,
                    "Idempotency-Key",
                ] {
                    assert!(post.header(header).is_some());
                    assert_eq!(
                        post.header(header),
                        posts[0].header(header),
                        "same signed retry tuple"
                    );
                }
            }
            assert_eq!(
                all_calls.len(),
                before_cached,
                "settled result is cached: no POST or outcome lookup"
            );
            let lookups: Vec<_> = all_calls
                .iter()
                .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                .collect();
            if phase == "terminal-refusal" {
                assert_eq!(again, Err(SendError::Refused(Refusal::IdempotencyReused)));
                assert_eq!(
                    retried.status,
                    Status::Refused {
                        refusal: "idempotency_reused".into()
                    }
                );
                assert_eq!(cached, Err(SendError::Refused(Refusal::IdempotencyReused)));
                assert_eq!(posts.len(), 2);
                assert!(
                    lookups.is_empty(),
                    "documented terminal identity conflict needs no outcome fallback"
                );
            } else {
                assert_eq!(again, Err(SendError::InDoubt));
                assert_eq!(
                    retried.status,
                    Status::Pending,
                    "unresolved original cannot become terminal stale"
                );
                assert_eq!(posts.len(), 3);
                assert_eq!(
                    lookups.len(),
                    2,
                    "unknown then accepted original, not a new operation"
                );
                for lookup in lookups {
                    let actual: Value = serde_json::from_slice(&lookup.body).unwrap();
                    assert_eq!(
                        actual,
                        serde_json::json!({"request_key":"op-18",
                        "incarnation_id":pending.incarnation_id,"original_proof_sha256":pending.intent.digest()})
                    );
                }
                let accepted = recovered.unwrap().unwrap();
                assert_eq!(accepted.message_id, "91");
                let settled = settled.unwrap();
                assert!(settled.matches_frozen(&pending));
                assert_eq!(settled.dispatch_revision, Some(3));
                assert!(matches!(settled.status, Status::Accepted { .. }));
                assert_eq!(cached.unwrap(), accepted, "cached exact original receipt");
            }
        }
    }

    #[test]
    fn an_incarnation_reissued_under_another_approval_is_outcome_only() {
        // Pending under approval A and incarnation si_1.
        let (url, _seen, _c) = engine(Arc::new(Mutex::new(true)), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert!(outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), "op-19", &client)
            .is_err());
        let prepared = |states: &SenderStates| {
            let lock = states.lock("local-1").unwrap();
            match outbox
                .prepare_locked(
                    states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "op-19",
                    &client,
                    &lock,
                )
                .unwrap()
            {
                Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                    still_bound,
                    ..
                }) => still_bound,
                Prepared::Done(crate::relay::op_sender::journal::Completed(_)) => {
                    panic!("still pending")
                }
            }
        };
        assert!(prepared(&states), "the same authority may resend");
        // The same incarnation, now issued under approval B, while the
        // configured approval reads A again: never a resend.
        let file = folder.path().join("op-sender-state/local-1.json");
        let mut state = states.load("local-1").unwrap();
        state.incarnation.as_mut().unwrap().approved_enrollment_ref = "approval-b".into();
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(!prepared(&states), "outcome only");
    }
    #[test]
    fn two_ready_snapshots_never_restore_a_stale_unsent_witness() {
        let drop_answer = std::sync::Arc::new(std::sync::Mutex::new(true));
        let (url, _seen, _created) = engine(drop_answer.clone(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let guard = states.lock("local-1").unwrap();
        let prepare = |key: &str| {
            outbox
                .prepare_locked(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    key,
                    &client,
                    &guard,
                )
                .unwrap()
        };
        let first = prepare("two-ready");
        let stale = prepare("two-ready");
        assert!(outbox
            .dispatch_with(first, &client, &mut || Ok(()))
            .is_err());
        assert!(matches!(
            outbox.dispatch_with(stale, &client, &mut || Err(SendError::AnswerTaken)),
            Err(SendError::InDoubt)
        ));
        let saved = outbox
            .load(&outbox.path("local-1", "two-ready").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(saved.may_have_sent, Some(true));
        assert!(matches!(saved.status, Status::Pending));
        *drop_answer.lock().unwrap() = false;
        let first = prepare("two-ready-accepted");
        let stale = prepare("two-ready-accepted");
        let receipt = outbox
            .dispatch_with(first, &client, &mut || Ok(()))
            .unwrap();
        let cached = outbox
            .dispatch_with(stale, &client, &mut || {
                panic!("a settled original makes no new claim")
            })
            .unwrap();
        assert_eq!(cached, receipt);
    }

    #[test]
    fn post_callback_sync_failures_preserve_nested_dispatch_uncertainty() {
        thread_local! {
            static FAIL: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
            static HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        fn sync(dir: &Path) -> std::io::Result<()> {
            if FAIL.with(|f| {
                f.get()
                    .is_some_and(|name| dir.file_name().is_some_and(|n| n == name))
            }) {
                HITS.with(|h| h.set(h.get() + 1));
                return Err(std::io::Error::other("injected post-callback sync"));
            }
            sync_dir(dir)
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAIL.with(|f| f.set(None));
            }
        }
        for fault in ["op-sender-outbox", "op-sender-state"] {
            for pending in [false, true] {
                let _reset = Reset;
                let dropped = Arc::new(Mutex::new(pending));
                let (url, seen, _) = engine(dropped.clone(), true);
                let (folder, _, keys, client) = enrolled(&url);
                let states = SenderStates::with_sync(folder.path(), sync);
                let outbox = Outbox::with_sync(folder.path(), sync);
                let guard = states.lock("local-1").unwrap();
                let prepare = || {
                    outbox
                        .prepare_locked(
                            &states,
                            &keys,
                            "local-1",
                            "/v1/dm",
                            &dm(),
                            "post-callback",
                            &client,
                            &guard,
                        )
                        .unwrap()
                };
                let outer = prepare();
                let hits_before = HITS.with(|h| h.get());
                let mut nested = Some(prepare());
                let result = outbox.dispatch_with(outer, &client, &mut || {
                    let inner = outbox.dispatch(nested.take().unwrap(), &client);
                    if pending {
                        // A dropped first response followed by an explicit
                        // missing outcome is NotAccepted, but keeps the durable
                        // possible-dispatch witness for an exact later retry.
                        assert_eq!(inner, Err(SendError::NotAccepted));
                        let persisted = outbox
                            .load(&outbox.path("local-1", "post-callback").unwrap())
                            .unwrap()
                            .unwrap();
                        assert!(matches!(persisted.status, Status::Pending));
                        assert_eq!(persisted.may_have_sent, Some(true));
                        assert_eq!(persisted.dispatch_revision, Some(1));
                        assert_eq!(persisted.intent.request_key, "post-callback");
                    } else {
                        assert!(inner.is_ok());
                    }
                    assert_eq!(
                        HITS.with(|h| h.get()),
                        hits_before,
                        "fault is not armed during nested dispatch"
                    );
                    FAIL.with(|f| f.set(Some(fault)));
                    Ok(())
                });
                assert_eq!(result, Err(SendError::InDoubt), "{fault}/{pending}");
                assert_eq!(
                    HITS.with(|h| h.get()),
                    hits_before + 1,
                    "the post-callback sync fault actually fired"
                );
                assert_eq!(dm_requests(&seen).len(), 1, "outer never adds a POST");
                let kept = outbox
                    .load(&outbox.path("local-1", "post-callback").unwrap())
                    .unwrap()
                    .unwrap();
                assert_eq!(kept.may_have_sent, Some(true));
                assert_eq!(kept.dispatch_revision, Some(1));
                if pending {
                    assert!(
                        matches!(kept.status, Status::Pending),
                        "outer revalidation failure must not replace the pending witness"
                    );
                } else {
                    assert!(matches!(kept.status, Status::Accepted { .. }));
                }
                FAIL.with(|f| f.set(None));
                *dropped.lock().unwrap() = false;
                let receipt = outbox.dispatch(prepare(), &client).unwrap();
                assert_eq!(receipt.message_id, "700000000000000001");
                assert_eq!(dm_requests(&seen).len(), if pending { 2 } else { 1 });
            }
        }
    }

    #[test]
    fn a_stale_ready_accepted_answer_can_recover_without_a_claim_callback() {
        let (url, seen, _) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let guard = states.lock("local-1").unwrap();
        let prepare = |key: &str| {
            outbox
                .prepare_locked_with(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    key,
                    &client,
                    &guard,
                    Some(AnswerPlan {
                        target: Some("42".into()),
                        pre_queue: false,
                    }),
                )
                .unwrap()
        };
        let pending = prepare("callback-missing");
        assert_eq!(
            outbox.dispatch(pending, &client),
            Err(SendError::AnswerUnknown)
        );
        assert!(dm_requests(&seen).is_empty());
        let first = prepare("two-fixed-ready");
        let stale = prepare("two-fixed-ready");
        let receipt = outbox
            .dispatch_with(first, &client, &mut || Ok(()))
            .unwrap();
        assert_eq!(outbox.dispatch(stale, &client).unwrap(), receipt);
        assert_eq!(dm_requests(&seen).len(), 1);
    }

    #[test]
    fn a_stale_ready_terminal_result_still_requires_its_original_client_origin() {
        let (url, seen, _) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let (other_url, other_seen) =
            fake_engine(Box::new(|_| panic!("foreign origin must receive nothing")));
        let other = Client::loopback_for_tests(&other_url, "at_other");
        let outbox = Outbox::new(folder.path());
        let guard = states.lock("local-1").unwrap();
        for (key, path, body) in [
            ("terminal-accepted", "/v1/dm", dm()),
            (
                "terminal-refused",
                "/v1/messages/9/replies",
                serde_json::json!({"text":"no"}),
            ),
        ] {
            let prepare = || {
                outbox
                    .prepare_locked(&states, &keys, "local-1", path, &body, key, &client, &guard)
                    .unwrap()
            };
            let first = prepare();
            let stale = prepare();
            let result = outbox.dispatch(first, &client);
            assert!(result.is_ok() || matches!(result, Err(SendError::Refused(_))));
            let before = seen.lock().unwrap().len();
            assert_eq!(
                outbox.dispatch_with(stale, &other, &mut || panic!("origin checked before claim")),
                Err(SendError::Unconfigured)
            );
            assert_eq!(seen.lock().unwrap().len(), before);
            assert!(other_seen.lock().unwrap().is_empty());
            assert_eq!(outbox.dispatch(prepare(), &client), result);
        }
    }
    #[test]
    fn an_outcome_observer_reloads_terminal_and_pending_dispatches() {
        use super::super::socket_tests::op_sender_tls as tls;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        thread_local! { static FAIL_OBSERVER_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; static SYNC_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
        fn sync(dir: &Path) -> std::io::Result<()> {
            if FAIL_OBSERVER_SYNC.with(|v| v.get())
                && dir.file_name().is_some_and(|n| n == "op-sender-outbox")
            {
                SYNC_HITS.with(|v| v.set(v.get() + 1));
                return Err(std::io::Error::other("observer settlement injection"));
            }
            sync_dir(dir)
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAIL_OBSERVER_SYNC.with(|v| v.set(false));
            }
        }
        for case in ["accepted", "pending", "storage"] {
            let fault = case == "storage";
            let pending = case == "pending";
            let _reset = Reset;
            let challenge_down = Arc::new(AtomicBool::new(false));
            let down = challenge_down.clone();
            let after_nested = Arc::new(AtomicBool::new(false));
            let outer_stage = after_nested.clone();
            let outcomes = Arc::new(AtomicUsize::new(0));
            let lookups = outcomes.clone();
            let fake = tls::start(Box::new(move |r| match r.path.as_str() {
                "/v1/agent/sender-incarnation/challenge" if down.load(Ordering::SeqCst) => {
                    fail(503, "sender_incarnation_unavailable")
                }
                "/v1/dm" if pending => None,
                "/v1/dm" => Some((
                    201,
                    serde_json::json!({"ok":true,"data":{"id":"900000000000000001"}}).to_string(),
                )),
                "/v1/agent/sender-incarnation/outcome" => {
                    lookups.fetch_add(1, Ordering::SeqCst);
                    if pending && !outer_stage.load(Ordering::SeqCst) {
                        fail(503, "sender_incarnation_unavailable")
                    } else {
                        fail(410, "sender_original_unavailable")
                    }
                }
                _ => tls::enrollment(r),
            }));
            let (url, seen) = (fake.url.clone(), fake.seen.clone());
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::with_sync(folder.path(), sync);
            let guard = states.lock("local-1").unwrap();
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        "observer-terminal",
                        &client,
                        &guard,
                    )
                    .unwrap()
            };
            let mut nested = Some(prepare());
            // Supported same-guard lifecycle calls create a genuinely denied
            // preparation; a completed same-family renewal restores the inner
            // snapshot's current authority but cannot upgrade the outer one.
            challenge_down.store(true, Ordering::SeqCst);
            assert!(super::super::run_locked(
                &states,
                &keys,
                "local-1",
                super::super::Operation::Renew,
                &client,
                &guard
            )
            .is_err());
            let outer = prepare();
            assert!(matches!(
                &outer,
                Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                    still_bound: false,
                    ..
                })
            ));
            challenge_down.store(false, Ordering::SeqCst);
            super::super::run_locked(
                &states,
                &keys,
                "local-1",
                super::super::Operation::Renew,
                &client,
                &guard,
            )
            .unwrap();
            let hits_before = SYNC_HITS.with(|v| v.get());
            let mut observed = 0;
            let answer = outbox.dispatch_observed(
                outer,
                &client,
                None,
                Some(&mut || {
                    observed += 1;
                    let inner = outbox.dispatch(nested.take().unwrap(), &client);
                    if pending {
                        assert_eq!(inner, Err(SendError::InDoubt));
                    } else {
                        assert_eq!(inner.unwrap().message_id, "900000000000000001");
                    }
                    after_nested.store(true, Ordering::SeqCst);
                    if fault {
                        FAIL_OBSERVER_SYNC.with(|v| v.set(true));
                    }
                }),
            );
            assert_eq!(observed, 1);
            if fault {
                assert_eq!(answer, Err(SendError::InDoubt));
                assert_eq!(SYNC_HITS.with(|v| v.get()), hits_before + 1);
            } else if pending {
                assert_eq!(answer, Err(SendError::OriginalUnavailable));
            } else {
                assert_eq!(answer.unwrap().message_id, "900000000000000001");
            }
            assert_eq!(
                outcomes.load(Ordering::SeqCst),
                if pending { 2 } else { 0 },
                "nested Accepted wins; Pending reconciles its exact original"
            );
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                    .count(),
                1
            );
            FAIL_OBSERVER_SYNC.with(|v| v.set(false));
            if pending {
                assert_eq!(
                    outbox.dispatch(prepare(), &client),
                    Err(SendError::OriginalUnavailable)
                );
            } else {
                assert_eq!(
                    outbox.dispatch(prepare(), &client).unwrap().message_id,
                    "900000000000000001"
                );
            }
            let kept = outbox
                .load(&outbox.path("local-1", "observer-terminal").unwrap())
                .unwrap()
                .unwrap();
            if pending {
                assert!(matches!(kept.status, Status::Refused { .. }));
            } else {
                assert!(matches!(kept.status, Status::Accepted { .. }));
            }
            assert_eq!(
                kept.dispatch_revision,
                Some(1),
                "latest nested witness is not overwritten by the stale outer snapshot"
            );
        }
    }

    #[test]
    fn an_exhausted_revision_recovers_without_claiming_or_posting() {
        use super::super::socket_tests::op_sender_tls as tls;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for outcome in [1, 2, 3, 4] {
            let mode = Arc::new(AtomicUsize::new(0));
            let reply = mode.clone();
            let fake = tls::start(Box::new(move |r| {
                match r.path.as_str() {
                "/v1/dm" => None,
                "/v1/agent/sender-incarnation/outcome" => match reply.load(Ordering::SeqCst) {
                    1 => Some((200, serde_json::json!({"ok":true,"data":{"status":"accepted","message_id":"900000000000000002","outcome":{"id":"900000000000000002"}}}).to_string())),
                    2 => fail(410, "sender_original_unavailable"),
                    3 => Some((200, serde_json::json!({"ok":true,"data":{"status":"missing"}}).to_string())),
                    _ => fail(503, "sender_incarnation_unavailable"),
                },
                _ => tls::enrollment(r),
            }
            }));
            let (url, seen) = (fake.url.clone(), fake.seen.clone());
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            let guard = states.lock("local-1").unwrap();
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        "max-revision",
                        &client,
                        &guard,
                    )
                    .unwrap()
            };
            assert_eq!(outbox.dispatch(prepare(), &client), Err(SendError::InDoubt));
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                    .count(),
                1,
                "a prior actual dispatch exists"
            );
            let file = outbox.path("local-1", "max-revision").unwrap();
            let mut restored = outbox.load(&file).unwrap().unwrap();
            restored.dispatch_revision = Some(u64::MAX); // explicit restored-history fixture
            outbox.save(&file, &restored).unwrap();
            mode.store(outcome, Ordering::SeqCst);
            let lookups_before = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                .count();
            let mut observer = 0;
            let answer = outbox.dispatch_observed(
                prepare(),
                &client,
                Some(&mut || panic!("exhausted revision never claims a resend")),
                Some(&mut || {
                    observer += 1;
                }),
            );
            assert_eq!(observer, 1);
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                    .count(),
                1,
                "never wraps or dispatches another POST"
            );
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                    .count(),
                lookups_before + 1
            );
            match outcome {
                1 => assert_eq!(answer.unwrap().message_id, "900000000000000002"),
                2 => assert_eq!(answer, Err(SendError::OriginalUnavailable)),
                _ => assert_eq!(answer, Err(SendError::InDoubt)),
            }
            let kept = outbox.load(&file).unwrap().unwrap();
            assert_eq!(kept.dispatch_revision, Some(u64::MAX));
            if outcome >= 3 {
                assert!(matches!(kept.status, Status::Pending));
            }
        }
    }

    #[test]
    fn split_dispatch_settles_the_preparations_owner_directory_and_sync_policy() {
        thread_local! {
            static FAIL_ORIGIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
            static ORIGIN_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        fn origin_sync(path: &Path) -> std::io::Result<()> {
            if FAIL_ORIGIN.with(|v| v.get()) {
                ORIGIN_HITS.with(|v| v.set(v.get() + 1));
                return Err(std::io::Error::other(
                    "original outbox settlement injection",
                ));
            }
            sync_dir(path)
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAIL_ORIGIN.with(|v| v.set(false));
            }
        }
        for terminal in [false, true] {
            let _reset = Reset;
            let (url, seen, _) = engine(Arc::new(Mutex::new(false)), false);
            let (folder, states, keys, client) = enrolled(&url);
            let other_folder = tempfile::tempdir().unwrap();
            let original = Outbox::with_sync(folder.path(), origin_sync);
            let other = Outbox::new(other_folder.path());
            let guard = states.lock("local-1").unwrap();
            let prepare = || {
                original
                    .prepare_locked(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        "owner-dir",
                        &client,
                        &guard,
                    )
                    .unwrap()
            };
            let receipt = if terminal {
                Some(original.dispatch(prepare(), &client).unwrap())
            } else {
                None
            };
            let prepared = prepare();
            let file = original.path("local-1", "owner-dir").unwrap();
            let before = std::fs::read(&file).unwrap();
            let recorded = original.load(&file).unwrap().unwrap();
            assert!(
                matches!(
                    (&recorded.status, terminal),
                    (Status::Pending, false) | (Status::Accepted { .. }, true)
                ),
                "terminal={terminal}: actual durable phase before the sync fault"
            );
            assert_eq!(recorded.may_have_sent, Some(terminal));
            let http_before = seen.lock().unwrap().len();
            let hits_before = ORIGIN_HITS.with(|v| v.get());
            FAIL_ORIGIN.with(|v| v.set(true));
            let mut claims = 0;
            assert_eq!(
                other.dispatch_with(prepared, &client, &mut || {
                    claims += 1;
                    Ok(())
                }),
                Err(if terminal {
                    // The earlier POST/Accepted entry cannot become a definite
                    // unsent storage refusal when owner settlement fails.
                    SendError::InDoubt
                } else {
                    SendError::Storage
                }),
                "terminal={terminal}: failed owner sync preserves the recorded dispatch history"
            );
            assert!(
                ORIGIN_HITS.with(|v| v.get()) > hits_before,
                "actual owner sync policy must be consulted even through another Outbox"
            );
            assert_eq!(claims, 0);
            assert_eq!(seen.lock().unwrap().len(), http_before);
            assert_eq!(std::fs::read(&file).unwrap(), before);
            assert!(
                !other.dir.exists(),
                "dispatch must not settle/create the unrelated directory"
            );
            FAIL_ORIGIN.with(|v| v.set(false));
            let recovered = other
                .dispatch_with(prepare(), &client, &mut || {
                    claims += 1;
                    Ok(())
                })
                .unwrap();
            if let Some(receipt) = receipt {
                assert_eq!(recovered, receipt);
            }
            assert_eq!(claims, usize::from(!terminal));
            assert!(original
                .load(&file)
                .unwrap()
                .unwrap()
                .terminal_result()
                .unwrap()
                .is_ok());
            assert!(
                !other.dir.exists(),
                "healthy delegation still writes only the original directory"
            );
        }
    }

    #[test]
    fn callback_revision_advance_preserves_uncertainty_across_authority_retirement() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        for observer in [false, true] {
            for advance in [false, true] {
                for outcome in [0, 1, 2] {
                    // missing, exact accepted, exact deleted
                    let mode = Arc::new(AtomicUsize::new(0));
                    let answer = mode.clone();
                    let expected: Arc<Mutex<Option<Value>>> = Arc::default();
                    let lookup = expected.clone();
                    let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
                        "/v1/dm" => None,
                        "/v1/agent/sender-incarnation/outcome" => {
                            let body: Value = serde_json::from_slice(&r.body).unwrap();
                            assert_eq!(
                                Some(body),
                                *lookup.lock().unwrap(),
                                "lookup is for the exact original immutable operation"
                            );
                            match answer.load(SeqCst) {
                                0 => Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into())),
                                1 => Some((200, r#"{"ok":true,"data":{"status":"accepted","message_id":"900000000000000081","outcome":{"id":"900000000000000081"}}}"#.into())),
                                _ => fail(410, "sender_original_unavailable"),
                            }
                        }
                        _ => enrollment_answer(r),
                    }));
                    let (folder, states, keys, client) = enrolled(&url);
                    let outbox = Outbox::new(folder.path());
                    let guard = states.lock("local-1").unwrap();
                    let prepare = || {
                        outbox
                            .prepare_locked(
                                &states,
                                &keys,
                                "local-1",
                                "/v1/dm",
                                &dm(),
                                "retired-observer",
                                &client,
                                &guard,
                            )
                            .unwrap()
                    };
                    let first = prepare();
                    let file = outbox.path("local-1", "retired-observer").unwrap();
                    let frozen = outbox.load(&file).unwrap().unwrap();
                    *expected.lock().unwrap() = Some(serde_json::json!({
                        "request_key": frozen.intent.request_key,
                        "incarnation_id": frozen.intent.incarnation_id,
                        "original_proof_sha256": frozen.intent.digest(),
                    }));
                    assert_eq!(outbox.dispatch(first, &client), Err(SendError::NotAccepted));
                    let mut outer = prepare();
                    let mut inner = Some(prepare());
                    if observer {
                        let Prepared::Ready(ready) = &mut outer else {
                            panic!("pending Ready");
                        };
                        ready.still_bound = false; // supported internal outcome-only preparation seam
                    }
                    let mut callbacks = 0;
                    let mut act = || {
                        callbacks += 1;
                        if advance {
                            assert_eq!(
                                outbox.dispatch(inner.take().unwrap(), &client),
                                Err(SendError::NotAccepted)
                            );
                        }
                        super::super::run_locked(
                            &states,
                            &keys,
                            "local-1",
                            super::super::Operation::Retire,
                            &client,
                            &guard,
                        )
                        .unwrap();
                        assert!(states.load("local-1").unwrap().incarnation.is_none());
                        mode.store(outcome, SeqCst);
                    };
                    let result = if observer {
                        outbox.dispatch_observed(
                            outer,
                            &client,
                            Some(&mut || panic!("outcome-only never claims")),
                            Some(&mut act),
                        )
                    } else {
                        outbox.dispatch_with(outer, &client, &mut || {
                            act();
                            Ok(())
                        })
                    };
                    drop(act);
                    assert_eq!(callbacks, 1);
                    match outcome {
                        1 => assert_eq!(result.unwrap().message_id, "900000000000000081"),
                        2 => assert_eq!(result, Err(SendError::OriginalUnavailable)),
                        _ => assert_eq!(
                            result,
                            Err(if advance {
                                SendError::InDoubt
                            } else {
                                SendError::Unconfigured
                            })
                        ),
                    }
                    assert_eq!(
                        dm_requests(&seen).len(),
                        if advance { 2 } else { 1 },
                        "outer invocation never sends after either callback retires authority"
                    );
                    let kept = outbox.load(&file).unwrap().unwrap();
                    assert_eq!(kept.dispatch_revision, Some(if advance { 2 } else { 1 }));
                    assert_eq!(kept.may_have_sent, Some(true));
                    if outcome == 0 {
                        assert!(matches!(kept.status, Status::Pending));
                    }
                }
            }
        }
    }

    #[test]
    fn nested_dispatch_then_known_identity_replacement_is_uncertain_without_cross_identity_http() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        for observer in [false, true] {
            for advance in [false, true] {
                let replacement = Arc::new(AtomicBool::new(false));
                let replaced = replacement.clone();
                let (url, seen) = fake_engine(Box::new(move |r| {
                    match r.path.as_str() {
                    "/v1/dm" => None,
                    "/v1/agent/sender-incarnation/outcome" if replaced.load(SeqCst) => {
                        Some((200, r#"{"ok":true,"data":{"status":"accepted","message_id":"900000000000000082","outcome":{"id":"900000000000000082"}}}"#.into()))
                    }
                    "/v1/agent/sender-incarnation/outcome" => Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into())),
                    _ => enrollment_answer(r).map(|(status, body)| {
                        if !replaced.load(SeqCst) { return (status, body); }
                        let mut body: Value = serde_json::from_str(&body).unwrap();
                        let record = if r.path.ends_with("/challenge") {
                            &mut body["data"]
                        } else {
                            &mut body["data"]["sender_incarnation"]
                        };
                        record["workspace_id"] = serde_json::json!("4243");
                        record["agent_id"] = serde_json::json!("300000000000000002");
                        (status, body.to_string())
                    }),
                }
                }));
                let (folder, states, keys, client) = enrolled(&url);
                let outbox = Outbox::new(folder.path());
                let guard = states.lock("local-1").unwrap();
                let prepare = || {
                    outbox
                        .prepare_locked(
                            &states,
                            &keys,
                            "local-1",
                            "/v1/dm",
                            &dm(),
                            "callback-new-identity",
                            &client,
                            &guard,
                        )
                        .unwrap()
                };
                assert_eq!(
                    outbox.dispatch(prepare(), &client),
                    Err(SendError::NotAccepted)
                );
                let mut outer = prepare();
                let mut inner = Some(prepare());
                if observer {
                    let Prepared::Ready(ready) = &mut outer else {
                        panic!("pending Ready");
                    };
                    ready.still_bound = false;
                }
                let mut lookups_at_replacement = None;
                let mut callbacks = 0;
                let mut act = || {
                    callbacks += 1;
                    if advance {
                        assert_eq!(
                            outbox.dispatch(inner.take().unwrap(), &client),
                            Err(SendError::NotAccepted)
                        );
                    }
                    super::super::run_locked(
                        &states,
                        &keys,
                        "local-1",
                        super::super::Operation::Retire,
                        &client,
                        &guard,
                    )
                    .unwrap();
                    replacement.store(true, SeqCst);
                    super::super::run_locked(
                        &states,
                        &keys,
                        "local-1",
                        super::super::Operation::Enroll,
                        &client,
                        &guard,
                    )
                    .unwrap();
                    let current = states.load("local-1").unwrap().incarnation.unwrap();
                    assert_eq!(current.workspace_id, "4243");
                    assert_eq!(current.agent_id, "300000000000000002");
                    lookups_at_replacement = Some(
                        seen.lock()
                            .unwrap()
                            .iter()
                            .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                            .count(),
                    );
                };
                let result = if observer {
                    outbox.dispatch_observed(
                        outer,
                        &client,
                        Some(&mut || panic!("outcome-only never claims")),
                        Some(&mut act),
                    )
                } else {
                    outbox.dispatch_with(outer, &client, &mut || {
                        act();
                        Ok(())
                    })
                };
                drop(act);
                assert_eq!(callbacks, 1);
                assert_eq!(
                    result,
                    Err(if advance {
                        SendError::InDoubt
                    } else {
                        SendError::Unconfigured
                    })
                );
                assert_eq!(seen.lock().unwrap().iter().filter(|r| r.path == "/v1/agent/sender-incarnation/outcome").count(), lookups_at_replacement.unwrap(),
                    "known replacement identity cannot query or return the original actor's receipt");
                assert_eq!(dm_requests(&seen).len(), if advance { 2 } else { 1 });
                let kept = outbox
                    .load(&outbox.path("local-1", "callback-new-identity").unwrap())
                    .unwrap()
                    .unwrap();
                assert!(matches!(kept.status, Status::Pending));
                assert_eq!(kept.dispatch_revision, Some(if advance { 2 } else { 1 }));
            }
        }
    }

    #[test]
    fn a_prior_split_dispatch_keeps_original_uncertainty_after_retirement() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        for outcome in ["missing", "unavailable", "accepted", "deleted"] {
            let reveal = Arc::new(AtomicBool::new(false));
            let visible = reveal.clone();
            let (url, seen) = fake_engine(Box::new(move |r| {
                match r.path.as_str() {
                "/v1/dm" => None, // actual POST reached fake, response lost
                "/v1/agent/sender-incarnation/outcome" if !visible.load(SeqCst) => None,
                "/v1/agent/sender-incarnation/outcome" => match outcome {
                    "missing" => Some((200, serde_json::json!({"ok":true,"data":{"status":"missing"}}).to_string())),
                    "accepted" => Some((200, serde_json::json!({"ok":true,"data":{"status":"accepted","message_id":"700000000000000081","outcome":{"id":"700000000000000081"}}}).to_string())),
                    "deleted" => fail(410, "sender_original_unavailable"),
                    _ => None,
                },
                _ => enrollment_answer(r),
            }
            }));
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            let owner = states.lock("local-1").unwrap();
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        "prior-split",
                        &client,
                        &owner,
                    )
                    .unwrap()
            };
            let outer = prepare();
            let inner = prepare();
            assert!(outbox.dispatch(inner, &client).is_err());
            // Inspect the actual prepared file instead of reconstructing its
            // filename: the outer snapshot owns the original frozen identity.
            let path = match &outer {
                Prepared::Ready(ready) => ready.file.clone(),
                _ => panic!("pending Ready"),
            };
            let pending = outbox.load(&path).unwrap().unwrap();
            assert!(matches!(pending.status, Status::Pending));
            assert_eq!(
                (pending.may_have_sent, pending.dispatch_revision),
                (Some(true), Some(1))
            );
            let original_lookup = serde_json::json!({
                "request_key": pending.intent.request_key,
                "incarnation_id": pending.intent.incarnation_id,
                "original_proof_sha256": pending.intent.digest(),
            });
            assert!(super::super::run_locked(
                &states,
                &keys,
                "local-1",
                super::super::Operation::Retire,
                &client,
                &owner
            )
            .unwrap()
            .is_none());
            reveal.store(true, SeqCst);
            let posts = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.path == "/v1/dm")
                .count();
            let before = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                .count();
            let result = outbox.dispatch_with(outer, &client, &mut || {
                panic!("retired original cannot claim or resend")
            });
            match outcome {
                "missing" | "unavailable" => assert_eq!(result, Err(SendError::InDoubt)),
                "accepted" => assert_eq!(result.unwrap().message_id, "700000000000000081"),
                "deleted" => assert_eq!(result, Err(SendError::OriginalUnavailable)),
                _ => unreachable!(),
            }
            let calls = seen.lock().unwrap();
            assert_eq!(calls.iter().filter(|r| r.path == "/v1/dm").count(), posts);
            assert_eq!(posts, 1);
            assert_eq!(
                calls
                    .iter()
                    .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                    .count(),
                before + 1
            );
            let lookup = calls
                .iter()
                .rev()
                .find(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                .unwrap();
            assert!(
                serde_json::from_slice::<Value>(&lookup.body).unwrap() == original_lookup,
                "retired recovery queries exactly the original frozen request"
            );
            drop(calls);
            if matches!(outcome, "missing" | "unavailable") {
                let retained = outbox.load(&path).unwrap().unwrap();
                assert!(matches!(retained.status, Status::Pending));
                assert_eq!(
                    (retained.may_have_sent, retained.dispatch_revision),
                    (Some(true), Some(1))
                );
                assert!(retained.matches_frozen(&pending));
            }
        }
    }

    #[test]
    fn nested_terminal_replacement_stays_identity_refused_at_callback_and_observer_boundaries() {
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};
        for observer in [false, true] {
            for terminal in ["accepted", "deleted"] {
                let replacement = Arc::new(AtomicBool::new(false));
                let replaced = replacement.clone();
                let completion = Arc::new(AtomicU8::new(0));
                let finished = completion.clone();
                let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
                    "/v1/dm" if finished.load(SeqCst) == 1 => Some((
                        201,
                        serde_json::json!({"ok":true,"data":{"id":"900000000000000083"}})
                            .to_string(),
                    )),
                    "/v1/dm" => None,
                    "/v1/agent/sender-incarnation/outcome" if finished.load(SeqCst) == 2 => {
                        fail(410, "sender_original_unavailable")
                    }
                    "/v1/agent/sender-incarnation/outcome" => Some((
                        200,
                        serde_json::json!({"ok":true,"data":{"status":"missing"}}).to_string(),
                    )),
                    _ => enrollment_answer(r).map(|(status, body)| {
                        if !replaced.load(SeqCst) {
                            return (status, body);
                        }
                        let mut body: Value = serde_json::from_str(&body).unwrap();
                        let record = if r.path.ends_with("/challenge") {
                            &mut body["data"]
                        } else {
                            &mut body["data"]["sender_incarnation"]
                        };
                        record["workspace_id"] = serde_json::json!("4243");
                        record["agent_id"] = serde_json::json!("300000000000000002");
                        (status, body.to_string())
                    }),
                }));
                let (folder, states, keys, client) = enrolled(&url);
                let outbox = Outbox::new(folder.path());
                let guard = states.lock("local-1").unwrap();
                let prepare = || {
                    outbox
                        .prepare_locked(
                            &states,
                            &keys,
                            "local-1",
                            "/v1/dm",
                            &dm(),
                            "terminal-replacement",
                            &client,
                            &guard,
                        )
                        .unwrap()
                };
                assert_eq!(
                    outbox.dispatch(prepare(), &client),
                    Err(SendError::NotAccepted)
                );
                let mut outer = prepare();
                let mut inner = Some(prepare());
                if observer {
                    let Prepared::Ready(ready) = &mut outer else {
                        panic!("pending Ready");
                    };
                    ready.still_bound = false;
                }
                let mut callbacks = 0;
                let mut requests_at_replacement = None;
                let mut act = || {
                    callbacks += 1;
                    completion.store(if terminal == "accepted" { 1 } else { 2 }, SeqCst);
                    let nested =
                        outbox.dispatch(inner.take().expect("one nested dispatch"), &client);
                    if terminal == "accepted" {
                        assert_eq!(nested.unwrap().message_id, "900000000000000083");
                    } else {
                        assert_eq!(nested, Err(SendError::OriginalUnavailable));
                    }
                    let durable = outbox
                        .load(&outbox.path("local-1", "terminal-replacement").unwrap())
                        .unwrap()
                        .unwrap();
                    assert!(
                        durable.terminal_result().is_some(),
                        "real nested HTTP result is durably terminal before replacing identity"
                    );
                    assert_eq!(durable.dispatch_revision, Some(2));
                    super::super::run_locked(
                        &states,
                        &keys,
                        "local-1",
                        super::super::Operation::Retire,
                        &client,
                        &guard,
                    )
                    .unwrap();
                    replacement.store(true, SeqCst);
                    super::super::run_locked(
                        &states,
                        &keys,
                        "local-1",
                        super::super::Operation::Enroll,
                        &client,
                        &guard,
                    )
                    .unwrap();
                    let current = states.load("local-1").unwrap().incarnation.unwrap();
                    assert_eq!(current.workspace_id, "4243");
                    assert_eq!(current.agent_id, "300000000000000002");
                    requests_at_replacement = Some(seen.lock().unwrap().len());
                };
                let result = if observer {
                    outbox.dispatch_observed(
                        outer,
                        &client,
                        Some(&mut || panic!("outcome-only snapshot cannot claim")),
                        Some(&mut act),
                    )
                } else {
                    outbox.dispatch_with(outer, &client, &mut || {
                        act();
                        Ok(())
                    })
                };
                drop(act);
                assert_eq!(callbacks, 1);
                assert_eq!(result, Err(SendError::Unconfigured),
                    "known replacement scope denies a durable terminal result instead of claiming unknown delivery");
                assert_eq!(
                    seen.lock().unwrap().len(),
                    requests_at_replacement.unwrap(),
                    "no cross-identity outcome lookup, outer POST, renewal or other HTTP"
                );
                assert_eq!(
                    dm_requests(&seen).len(),
                    2,
                    "only initial and nested exact-key POSTs occurred"
                );
                let durable = outbox
                    .load(&outbox.path("local-1", "terminal-replacement").unwrap())
                    .unwrap()
                    .unwrap();
                assert_eq!(durable.dispatch_revision, Some(2));
                assert!(
                    durable.terminal_result().is_some(),
                    "identity denial cannot overwrite the original terminal result"
                );
            }
        }
    }

    #[test]
    fn preparation_requires_the_same_actor_and_sender_state_root_guard() {
        let (url, seen) = fake_engine(Box::new(enrollment_answer));
        let (folder, states, keys, client) = enrolled(&url);
        let unrelated = tempfile::tempdir().unwrap();
        let foreign = SenderStates::new(unrelated.path());
        let wrong_root = foreign.lock("local-1").unwrap();
        let wrong_actor = states.lock("other-local").unwrap();
        let journal_folder = tempfile::tempdir().unwrap();
        let outbox = Outbox::new(journal_folder.path());
        let body = serde_json::json!({"to":"alice","text":"guarded"});
        let before = seen.lock().unwrap().len();
        for owner in [&wrong_root, &wrong_actor] {
            assert!(matches!(
                outbox.prepare_locked_with(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &body,
                    "guard-check",
                    &client,
                    owner,
                    None
                ),
                Err(SendError::Unconfigured)
            ));
            assert!(!outbox.has_entry("local-1", "guard-check").unwrap());
        }
        assert_eq!(seen.lock().unwrap().len(), before);
        let clone = SenderStates::new(folder.path());
        let owner = clone.lock("local-1").unwrap();
        assert!(outbox
            .prepare_locked_with(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &body,
                "guard-check",
                &client,
                &owner,
                None
            )
            .is_ok());
        assert!(outbox.has_entry("local-1", "guard-check").unwrap());
        assert_eq!(
            outbox.reservation_needed("local-1", "guard-check", "42", &owner),
            Err(SendError::Unconfigured),
            "internal reservation arbitration cannot read an unrelated store namespace; independent public preparation remains supported above"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "positive preparation has no transport either"
        );
    }
    #[test]
    fn rebind_probe_requires_a_canonical_missing_original_not_a_local_denial() {
        let (url, seen, _) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let owner = states.lock("local-1").unwrap();
        let prepare = || {
            let mut p = outbox
                .prepare_locked(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "rebind-probe",
                    &client,
                    &owner,
                )
                .unwrap();
            if let Prepared::Ready(r) = &mut p {
                r.still_bound = false;
            } else {
                panic!("real pending preparation");
            }
            p
        };
        let initial = prepare();
        let (other_url, other_seen, _) = engine(Arc::default(), true);
        let other = Client::loopback_for_tests(&other_url, "at_test");
        assert_eq!(
            outbox.dispatch_for_rebind(initial, &other),
            Err(SendError::Unconfigured)
        );
        assert!(
            other_seen.lock().unwrap().is_empty(),
            "origin denial performs no HTTP"
        );
        let before = seen.lock().unwrap().len();
        assert_eq!(
            outbox.dispatch_for_rebind(prepare(), &client),
            Err(SendError::NotAccepted)
        );
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), before + 1);
        assert_eq!(
            requests.last().unwrap().path,
            "/v1/agent/sender-incarnation/outcome"
        );
        drop(requests);
        assert!(dm_requests(&seen).is_empty());
        let direct = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &dm(),
                "probe-bound",
                &client,
                &owner,
            )
            .unwrap();
        assert!(matches!(&direct,Prepared::Ready(r) if r.still_bound));
        assert_eq!(
            outbox.dispatch_for_rebind(direct, &client),
            Err(SendError::NotAccepted)
        );
        assert!(
            dm_requests(&seen).is_empty(),
            "even a bound preparation cannot POST through the probe"
        );
        assert_eq!(
            outbox.dispatch(prepare(), &client),
            Err(SendError::Unconfigured),
            "public compatibility"
        );
        // A split API caller can change known identity under its own guard.
        // This is a local denial, never canonical missing or rebind permission.
        let prepared = prepare();
        let state_path = folder.path().join("op-sender-state/local-1.json");
        let mut current = states.load("local-1").unwrap();
        current.incarnation.as_mut().unwrap().workspace_id = "replacement-workspace".into();
        std::fs::write(&state_path, serde_json::to_vec(&current).unwrap()).unwrap();
        sync_dir(state_path.parent().unwrap()).unwrap();
        let before = seen.lock().unwrap().len();
        assert_eq!(
            outbox.dispatch_for_rebind(prepared, &client),
            Err(SendError::Unconfigured)
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "known identity denial performs no outcome or send"
        );
    }
    #[test]
    fn n10_prior_401_or_invalid_post_resolves_only_the_exact_original() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for refusal in [Refusal::Unauthorized, Refusal::Invalid, Refusal::Stale] {
            for outcome in ["accepted", "deleted", "missing", "unavailable"] {
                let phase = Arc::new(AtomicUsize::new(0));
                let serving = phase.clone();
                let (status, code) = match refusal {
                    Refusal::Unauthorized => (401, "unauthorized"),
                    Refusal::Stale => (409, "sender_incarnation_stale"),
                    _ => (403, "sender_incarnation_invalid"),
                };
                let (url, seen) = fake_engine(Box::new(move |request| {
                    match request.path.as_str() {
                    "/v1/dm" if serving.load(Ordering::SeqCst) == 0 => None, // accepted answer lost
                    "/v1/dm" => fail(status, code),
                    "/v1/agent/sender-incarnation/outcome" if serving.load(Ordering::SeqCst) == 0 => fail(503, "unavailable"),
                    "/v1/agent/sender-incarnation/outcome" => match outcome {
                        "accepted" => Some((200, r#"{"ok":true,"data":{"status":"accepted","message_id":"91","outcome":{"id":"91"}}}"#.into())),
                        "deleted" => fail(410, "sender_original_unavailable"),
                        "missing" => Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into())),
                        _ => fail(503, "unavailable"),
                    },
                    _ => enrollment_answer(request),
                }
                }));
                let (folder, states, keys, client) = enrolled(&url);
                let outbox = Outbox::new(folder.path());
                let key = "n10-prior-refusal";
                assert_eq!(
                    outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), key, &client),
                    Err(SendError::InDoubt)
                );
                let file = outbox.path("local-1", key).unwrap();
                let original: Entry =
                    serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                assert!(matches!(original.status, Status::Pending));
                assert_eq!(original.may_have_sent, Some(true));
                assert_eq!(original.dispatch_revision, Some(1));
                let before = seen.lock().unwrap().len();
                phase.store(1, Ordering::SeqCst);
                let result = outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), key, &client);
                let calls = seen.lock().unwrap()[before..].to_vec();
                assert_eq!(
                    calls.len(),
                    2,
                    "one retry POST then its exact original outcome: {refusal:?}/{outcome}"
                );
                assert_eq!(calls[0].path, "/v1/dm");
                assert_eq!(calls[1].path, "/v1/agent/sender-incarnation/outcome");
                let lookup: Value = serde_json::from_slice(&calls[1].body).unwrap();
                assert_eq!(
                    lookup,
                    serde_json::json!({"request_key":key,
                    "incarnation_id":original.incarnation_id,"original_proof_sha256":original.intent.digest()})
                );
                let posts = dm_requests(&seen);
                assert_eq!(posts.len(), 2);
                assert_eq!(posts[0].body, posts[1].body);
                for header in [
                    super::super::INCARNATION_HEADER,
                    super::super::PROOF_HEADER,
                    "Idempotency-Key",
                ] {
                    assert_eq!(posts[0].header(header), posts[1].header(header));
                }
                let stored: Entry = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                assert_eq!(stored.dispatch_revision, Some(2));
                match outcome {
                    "accepted" => {
                        assert_eq!(result.unwrap().message_id, "91");
                        assert!(matches!(stored.status, Status::Accepted { .. }));
                    }
                    "deleted" => {
                        assert_eq!(result, Err(SendError::OriginalUnavailable));
                        assert!(matches!(stored.status, Status::Refused { .. }));
                    }
                    _ => {
                        assert_eq!(
                            result,
                            Err(if refusal == Refusal::Unauthorized {
                                SendError::Refused(Refusal::Unauthorized)
                            } else {
                                SendError::InDoubt
                            })
                        );
                        assert!(
                            matches!(stored.status, Status::Pending),
                            "unresolved earlier original never terminalizes current refusal"
                        );
                    }
                }
                if matches!(outcome, "accepted" | "deleted") {
                    let count = seen.lock().unwrap().len();
                    let _ = outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), key, &client);
                    assert_eq!(
                        seen.lock().unwrap().len(),
                        count,
                        "settled original is cached"
                    );
                }
            }
        }
    }

    #[test]
    fn n10_fresh_401_or_invalid_post_does_not_lookup_a_nonexistent_earlier_attempt() {
        for (status, code, refusal) in [
            (401, "unauthorized", Refusal::Unauthorized),
            (403, "sender_incarnation_invalid", Refusal::Invalid),
            (409, "sender_incarnation_stale", Refusal::Stale),
        ] {
            let (url, seen) = fake_engine(Box::new(move |request| {
                if request.path == "/v1/dm" {
                    fail(status, code)
                } else {
                    enrollment_answer(request)
                }
            }));
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            assert_eq!(
                outbox.send(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "n10-fresh-refusal",
                    &client
                ),
                Err(SendError::Refused(refusal))
            );
            assert_eq!(dm_requests(&seen).len(), 1);
            assert!(!seen
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.path == "/v1/agent/sender-incarnation/outcome"));
            let stored: Entry = serde_json::from_slice(
                &std::fs::read(outbox.path("local-1", "n10-fresh-refusal").unwrap()).unwrap(),
            )
            .unwrap();
            assert_eq!(stored.dispatch_revision, Some(1));
            assert_eq!(stored.may_have_sent, Some(true));
            if refusal == Refusal::Unauthorized {
                assert!(matches!(stored.status, Status::Pending));
            } else {
                assert!(matches!(stored.status, Status::Refused { .. }));
            }
        }
    }

    #[test]
    fn n10_contradictory_false_dispatch_witness_is_storage_but_absent_legacy_witness_recovers() {
        let (url, seen, _) = engine(Arc::new(Mutex::new(false)), false);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let key = "n10-damaged-witness";
        let receipt = outbox
            .send(&states, &keys, "local-1", "/v1/dm", &dm(), key, &client)
            .unwrap();
        let file = outbox.path("local-1", key).unwrap();
        let original: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let count = seen.lock().unwrap().len();
        for revision in [1, u64::MAX] {
            let mut damaged = original.clone();
            damaged["dispatch_revision"] = serde_json::json!(revision);
            damaged["may_have_sent"] = serde_json::json!(false);
            let bytes = serde_json::to_vec(&damaged).unwrap();
            std::fs::write(&file, &bytes).unwrap();
            assert_eq!(
                outbox.send(&states, &keys, "local-1", "/v1/dm", &dm(), key, &client),
                Err(SendError::Storage)
            );
            assert_eq!(
                std::fs::read(&file).unwrap(),
                bytes,
                "no terminal verdict or revision rewrite"
            );
            assert_eq!(
                seen.lock().unwrap().len(),
                count,
                "no POST or lookup from contradictory recovery source"
            );
        }
        let mut legacy = original;
        legacy.as_object_mut().unwrap().remove("may_have_sent");
        legacy.as_object_mut().unwrap().remove("dispatch_revision");
        std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(
            outbox
                .send(&states, &keys, "local-1", "/v1/dm", &dm(), key, &client)
                .unwrap(),
            receipt
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            count,
            "legacy absence keeps cached recovery"
        );
    }

    #[test]
    fn n34_dispatch_retains_physical_owner_before_claim_and_after_each_callback() {
        struct Rebind {
            state: PathBuf,
            old: PathBuf,
            lock_only: bool,
            replacement: Option<super::super::ActorLock>,
        }
        impl Rebind {
            fn replace(&mut self, states: &SenderStates) {
                assert!(self.replacement.is_none() && !self.old.exists());
                if self.lock_only {
                    std::fs::rename(self.state.join("local-1.lock"), &self.old).unwrap();
                } else {
                    std::fs::rename(&self.state, &self.old).unwrap();
                    std::fs::create_dir(&self.state).unwrap();
                    std::fs::copy(
                        self.old.join("local-1.json"),
                        self.state.join("local-1.json"),
                    )
                    .unwrap();
                }
                let replacement = states.lock("local-1").unwrap();
                assert!(replacement.owns(states, "local-1"));
                self.replacement = Some(replacement);
            }
            fn restore(&mut self) {
                let replacement = self.replacement.take();
                let changed = replacement.is_some();
                drop(replacement);
                if changed {
                    if self.lock_only {
                        std::fs::remove_file(self.state.join("local-1.lock")).unwrap();
                        std::fs::rename(&self.old, self.state.join("local-1.lock")).unwrap();
                    } else {
                        std::fs::remove_dir_all(&self.state).unwrap();
                        std::fs::rename(&self.old, &self.state).unwrap();
                    }
                }
            }
        }
        impl Drop for Rebind {
            fn drop(&mut self) {
                self.restore();
            }
        }
        for lock_only in [false, true] {
            for phase in ["before", "claim-ok", "claim-refused", "observer"] {
                let (url, seen, _) = engine(Arc::new(Mutex::new(false)), true);
                let (folder, states, keys, client) = enrolled(&url);
                let outbox = Outbox::new(folder.path());
                let owner = states.lock("local-1").unwrap();
                let key = "physical-dispatch";
                let prepare = || {
                    outbox
                        .prepare_locked(
                            &states,
                            &keys,
                            "local-1",
                            "/v1/dm",
                            &dm(),
                            key,
                            &client,
                            &owner,
                        )
                        .unwrap()
                };
                let mut prepared = prepare();
                let recovery = prepare();
                let file = outbox.path("local-1", key).unwrap();
                let journal = std::fs::read(&file).unwrap();
                let original = states.load("local-1").unwrap();
                let before = seen.lock().unwrap().len();
                let mut rebound = Rebind {
                    state: folder.path().join("op-sender-state"),
                    old: folder.path().join(if lock_only {
                        "old-actor.lock"
                    } else {
                        "old-state"
                    }),
                    lock_only,
                    replacement: None,
                };
                let claims = std::cell::Cell::new(0);
                let observes = std::cell::Cell::new(0);
                let result = if phase == "observer" {
                    // Narrow only the captured resend permission, exactly as
                    // dispatch_for_rebind does; this grants no new authority.
                    if let Prepared::Ready(ready) = &mut prepared {
                        ready.still_bound = false;
                    }
                    outbox.dispatch_observed(
                        prepared,
                        &client,
                        None,
                        Some(&mut || {
                            observes.set(observes.get() + 1);
                            rebound.replace(&states);
                        }),
                    )
                } else {
                    if phase == "before" {
                        rebound.replace(&states);
                    }
                    outbox.dispatch_with(prepared, &client, &mut || {
                        claims.set(claims.get() + 1);
                        if phase != "before" {
                            rebound.replace(&states);
                        }
                        if phase == "claim-refused" {
                            Err(SendError::AnswerTaken)
                        } else {
                            Ok(())
                        }
                    })
                };
                let current_is_identical = states.load("local-1").unwrap() == original;
                let replacement_owns = rebound
                    .replacement
                    .as_ref()
                    .unwrap()
                    .owns(&states, "local-1");
                let old_refuses = !owner.owns(&states, "local-1");
                let after_http = seen.lock().unwrap().len();
                let after_journal = std::fs::read(&file).unwrap();
                // Settle both actual lock owners and restore the owned fixture
                // before any assertion/TempDir teardown, even on a failed oracle.
                rebound.restore();
                assert!(
                    current_is_identical && replacement_owns && old_refuses,
                    "{lock_only}/{phase}: physical replacement only; logical approval is unchanged"
                );
                assert_eq!(
                    result,
                    Err(if phase == "before" {
                        SendError::Unconfigured
                    } else {
                        SendError::InDoubt
                    })
                );
                assert_eq!(
                    claims.get(),
                    usize::from(matches!(phase, "claim-ok" | "claim-refused"))
                );
                assert_eq!(observes.get(), usize::from(phase == "observer"));
                assert_eq!(
                    after_http, before,
                    "no POST or outcome lookup under displaced ownership"
                );
                assert_eq!(
                    after_journal, journal,
                    "no witness/terminal rewrite into the unlocked namespace"
                );
                assert!(owner.owns(&states, "local-1"));
                let receipt = outbox.dispatch(recovery, &client).unwrap();
                let posts = dm_requests(&seen);
                assert_eq!(posts.len(), 1);
                assert_eq!(posts[0].header("Idempotency-Key"), Some(key));
                assert_eq!(posts[0].body, serde_json::to_vec(&dm()).unwrap());
                keys.remove("local-1").unwrap();
                let before_cached = seen.lock().unwrap().len();
                let cached = outbox
                    .dispatch_with(prepare(), &client, &mut || {
                        panic!("same-namespace cached receipt needs neither key nor claim")
                    })
                    .unwrap();
                assert_eq!(cached, receipt);
                assert_eq!(seen.lock().unwrap().len(), before_cached);
            }
        }
    }

    #[test]
    fn n35_split_dispatch_requires_live_owner_and_keeps_actual_lock_through_callbacks() {
        for phase in ["before", "claim", "observer", "cached"] {
            let (url, seen, _) = engine(Arc::new(Mutex::new(false)), true);
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            let key = "n35-live-owner";
            let mut owner = Some(states.lock("local-1").unwrap());
            let prepare = |held: &super::super::ActorLock| {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        key,
                        &client,
                        held,
                    )
                    .unwrap()
            };
            if phase == "cached" {
                outbox
                    .dispatch(prepare(owner.as_ref().unwrap()), &client)
                    .unwrap();
            }
            let mut prepared = prepare(owner.as_ref().unwrap());
            if phase == "observer" {
                if let Prepared::Ready(ready) = &mut prepared {
                    ready.still_bound = false;
                }
            }
            let path = outbox.path("local-1", key).unwrap();
            let before_journal = std::fs::read(&path).unwrap();
            let before_http = seen.lock().unwrap().len();
            let lease_held = std::cell::Cell::new(false);
            let callbacks = std::cell::Cell::new(0);
            if matches!(phase, "before" | "cached") {
                drop(owner.take());
                // Proof and Prepared alone must not extend actual ownership.
                drop(
                    states
                        .lock("local-1")
                        .expect("original owner really released"),
                );
            }
            let mut release = || {
                callbacks.set(callbacks.get() + 1);
                drop(owner.take());
                let attempted = states.lock("local-1");
                lease_held.set(matches!(&attempted, Err(super::super::EnrollError::Busy)));
                drop(attempted);
            };
            let result = if phase == "observer" {
                outbox.dispatch_observed(prepared, &client, None, Some(&mut release))
            } else {
                outbox.dispatch_with(prepared, &client, &mut || {
                    release();
                    Ok(())
                })
            };
            let after_journal = std::fs::read(&path).unwrap();
            let after_http = seen.lock().unwrap().len();
            let fresh = states.lock("local-1").expect("dispatch lease settled");
            assert_eq!(
                result,
                Err(if matches!(phase, "before" | "cached") {
                    SendError::Unconfigured
                } else {
                    SendError::InDoubt
                }),
                "{phase}"
            );
            assert_eq!(
                callbacks.get(),
                usize::from(matches!(phase, "claim" | "observer"))
            );
            assert_eq!(lease_held.get(), matches!(phase, "claim" | "observer"));
            assert_eq!(
                after_http, before_http,
                "{phase}: no POST/outcome under revoked owner"
            );
            assert_eq!(
                after_journal, before_journal,
                "{phase}: no stale journal rewrite"
            );
            let receipt = outbox.dispatch(prepare(&fresh), &client).unwrap();
            assert!(!receipt.message_id.is_empty());
            assert_eq!(
                dm_requests(&seen).len(),
                1,
                "fresh exact owner progresses/cached stays cached"
            );
        }
    }

    #[test]
    fn n35_outbox_replacement_never_receives_old_callback_or_http_terminal_writes() {
        struct Swap {
            path: PathBuf,
            old: PathBuf,
            name: std::ffi::OsString,
            replacement: Option<Vec<u8>>,
        }
        impl Swap {
            fn replace(&mut self) {
                assert!(self.replacement.is_none());
                std::fs::rename(&self.path, &self.old).unwrap();
                std::fs::create_dir(&self.path).unwrap();
                let mut bytes = std::fs::read(self.old.join(&self.name)).unwrap();
                bytes.push(b'\n'); // valid complete JSON, independently owned bytes
                std::fs::write(self.path.join(&self.name), &bytes).unwrap();
                self.replacement = Some(bytes);
            }
            fn restore(&mut self) {
                if self.old.exists() {
                    std::fs::remove_dir_all(&self.path).unwrap();
                    std::fs::rename(&self.old, &self.path).unwrap();
                }
            }
        }
        impl Drop for Swap {
            fn drop(&mut self) {
                self.restore();
            }
        }
        for phase in ["before", "claim", "observer", "http"] {
            type Action = Box<dyn FnOnce() + Send>;
            let action: Arc<Mutex<Option<Action>>> = Arc::default();
            let at_http = action.clone();
            let effects: Arc<Mutex<HashMap<String, String>>> = Arc::default();
            let backend = effects.clone();
            let (url, seen) = fake_engine(Box::new(move |r| {
                if r.path == "/v1/dm" {
                    if let Some(action) = at_http.lock().unwrap().take() {
                        action();
                    }
                    let mut made = backend.lock().unwrap();
                    let id = made
                        .entry(r.header("Idempotency-Key").unwrap().into())
                        .or_insert("73".into())
                        .clone();
                    Some((
                        201,
                        serde_json::json!({"ok":true,"data":{"id":id,"message":{"id":id}}})
                            .to_string(),
                    ))
                } else {
                    enrollment_answer(r)
                }
            }));
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            let owner = states.lock("local-1").unwrap();
            let key = "n35-outbox-directory";
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        key,
                        &client,
                        &owner,
                    )
                    .unwrap()
            };
            let mut prepared = prepare();
            if phase == "observer" {
                if let Prepared::Ready(ready) = &mut prepared {
                    ready.still_bound = false;
                }
            }
            let file = outbox.path("local-1", key).unwrap();
            let original = std::fs::read(&file).unwrap();
            let swap = Arc::new(Mutex::new(Swap {
                path: outbox.dir.clone(),
                old: folder.path().join("old-outbox"),
                name: file.file_name().unwrap().into(),
                replacement: None,
            }));
            if phase == "http" {
                let held = swap.clone();
                *action.lock().unwrap() = Some(Box::new(move || held.lock().unwrap().replace()));
            }
            let before = seen.lock().unwrap().len();
            let calls = std::cell::Cell::new(0);
            let result = if phase == "observer" {
                outbox.dispatch_observed(
                    prepared,
                    &client,
                    None,
                    Some(&mut || {
                        calls.set(calls.get() + 1);
                        swap.lock().unwrap().replace();
                    }),
                )
            } else {
                if phase == "before" {
                    swap.lock().unwrap().replace();
                }
                outbox.dispatch_with(prepared, &client, &mut || {
                    calls.set(calls.get() + 1);
                    if phase == "claim" {
                        swap.lock().unwrap().replace();
                    }
                    Ok(())
                })
            };
            let after = seen.lock().unwrap()[before..].to_vec();
            let replacement = std::fs::read(&file).unwrap();
            let wanted = swap
                .lock()
                .unwrap()
                .replacement
                .clone()
                .expect("actual directory replacement happened");
            let saved_old =
                std::fs::read(swap.lock().unwrap().old.join(file.file_name().unwrap())).unwrap();
            swap.lock().unwrap().restore();
            action.lock().unwrap().take();
            assert_eq!(result, Err(SendError::InDoubt), "{phase}");
            assert_eq!(
                replacement, wanted,
                "{phase}: no witness/terminal save in replacement outbox"
            );
            assert_eq!(
                after.len(),
                usize::from(phase == "http"),
                "{phase}: no HTTP after predispatch/claim/observer substitution"
            );
            assert_eq!(calls.get(), usize::from(phase != "before"));
            if phase == "http" {
                assert_eq!(after[0].path, "/v1/dm");
                assert_eq!(after[0].header("Idempotency-Key"), Some(key));
                let kept: Entry = serde_json::from_slice(&saved_old).unwrap();
                assert!(matches!(kept.status, Status::Pending));
                assert_eq!(kept.dispatch_revision, Some(1));
            } else {
                assert_eq!(saved_old, original);
            }
            // A different receiver still dispatches using the originating
            // captured directory when its physical identity is restored.
            let elsewhere = tempfile::tempdir().unwrap();
            let receiver = Outbox::new(elsewhere.path());
            let receipt = receiver.dispatch(prepare(), &client).unwrap();
            assert_eq!(receipt.message_id, "73");
            assert!(!elsewhere.path().join("op-sender-outbox").exists());
            assert_eq!(effects.lock().unwrap().len(), 1);
            let count = seen.lock().unwrap().len();
            keys.remove("local-1").unwrap();
            assert_eq!(receiver.dispatch(prepare(), &client).unwrap(), receipt);
            assert_eq!(
                seen.lock().unwrap().len(),
                count,
                "cached recovery does not need runtime key/HTTP"
            );
        }
    }

    #[test]
    fn n35_fresh_outbox_is_created_privately_before_capture_and_malformed_roots_refuse() {
        let Some(child_home) = super::super::fifo_test_child::home_with_budget(
            concat!(
                module_path!(),
                "::",
                "n35_fresh_outbox_is_created_privately_before_capture_and_malformed_roots_refuse"
            ),
            std::time::Duration::from_secs(30),
        ) else {
            return;
        };
        super::super::fifo_test_child::loading(&child_home);
        use std::os::unix::{
            ffi::OsStrExt,
            fs::{symlink, PermissionsExt},
        };
        for phase in ["fresh", "file", "symlink", "fifo", "sync-failed"] {
            let (url, seen, _) = engine(Arc::new(Mutex::new(false)), true);
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = if phase == "sync-failed" {
                Outbox::with_sync(folder.path(), |_| {
                    Err(std::io::Error::other("owned creation sync failure"))
                })
            } else {
                Outbox::new(folder.path())
            };
            assert!(
                !outbox.dir.exists(),
                "enrollment alone did not create an outbox"
            );
            let marker = b"unmodified replacement bytes";
            let target = folder.path().join("outbox-target");
            match phase {
                "file" => std::fs::write(&outbox.dir, marker).unwrap(),
                "symlink" => {
                    std::fs::create_dir(&target).unwrap();
                    std::fs::write(target.join("marker"), marker).unwrap();
                    symlink(&target, &outbox.dir).unwrap();
                }
                "fifo" => {
                    let path = std::ffi::CString::new(outbox.dir.as_os_str().as_bytes()).unwrap();
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                }
                _ => {}
            }
            let owner = states.lock("local-1").unwrap();
            let before = seen.lock().unwrap().len();
            let prepared = outbox.prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &dm(),
                "n35-new-outbox",
                &client,
                &owner,
            );
            let no_http = seen.lock().unwrap().len() == before;
            if phase == "fresh" {
                let prepared =
                    prepared.expect("first protected preparation creates its journal directory");
                assert_eq!(
                    std::fs::metadata(&outbox.dir).unwrap().permissions().mode() & 0o777,
                    0o700
                );
                assert!(no_http, "durable preparation remains pre-network");
                let stored: Entry = serde_json::from_slice(
                    &std::fs::read(outbox.path("local-1", "n35-new-outbox").unwrap()).unwrap(),
                )
                .unwrap();
                assert!(matches!(stored.status, Status::Pending));
                assert_eq!(stored.may_have_sent, Some(false));
                outbox.dispatch(prepared, &client).unwrap();
                assert_eq!(dm_requests(&seen).len(), 1);
            } else {
                assert!(
                    matches!(prepared, Err(SendError::Storage)),
                    "{phase}: no permissive physical capture"
                );
                assert!(no_http);
                match phase {
                    "file" => assert_eq!(std::fs::read(&outbox.dir).unwrap(), marker),
                    "symlink" => {
                        assert!(std::fs::symlink_metadata(&outbox.dir)
                            .unwrap()
                            .file_type()
                            .is_symlink());
                        assert_eq!(std::fs::read(target.join("marker")).unwrap(), marker);
                    }
                    "fifo" => {
                        use std::os::unix::fs::FileTypeExt;
                        assert!(std::fs::symlink_metadata(&outbox.dir)
                            .unwrap()
                            .file_type()
                            .is_fifo());
                    }
                    "sync-failed" => {
                        assert!(std::fs::read_dir(&outbox.dir).unwrap().next().is_none())
                    }
                    _ => unreachable!(),
                }
            }
        }
        super::super::fifo_test_child::complete(&child_home);
    }
    #[test]
    fn n39_preclaim_settlement_returns_nested_terminals_before_claiming_and_unchanged_pending_still_claims(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        type Action = (PathBuf, Box<dyn FnOnce()>);
        thread_local! { static ACTION: std::cell::RefCell<Option<Action>> = const { std::cell::RefCell::new(None) }; }
        fn reentrant_sync(path: &Path) -> std::io::Result<()> {
            sync_dir(path)?;
            let action = ACTION.with(|slot| {
                let mut held = slot.borrow_mut();
                if held.as_ref().is_some_and(|(expected, _)| expected == path) {
                    held.take().map(|(_, action)| action)
                } else {
                    None
                }
            });
            if let Some(action) = action {
                action();
            }
            Ok(())
        }
        struct ClearAction;
        impl Drop for ClearAction {
            fn drop(&mut self) {
                ACTION.with(|slot| {
                    slot.borrow_mut().take();
                });
            }
        }
        for phase in ["state-sync", "key-sync", "unchanged"] {
            let (url, seen) = fake_engine(Box::new(|r| match r.path.as_str() {
                "/v1/dm" => Some((
                    201,
                    r#"{"ok":true,"data":{"id":"93","message":{"id":"93"}}}"#.into(),
                )),
                _ => enrollment_answer(r),
            }));
            let (folder, _, _, client) = enrolled(&url);
            let states = SenderStates::with_sync(folder.path(), reentrant_sync);
            let keys = KeyStore::with_sync(folder.path(), reentrant_sync);
            let outbox = Outbox::new(folder.path());
            let owner = states.lock("local-1").unwrap();
            let key = format!("preclaim-terminal-{phase}");
            let prepare = || {
                outbox
                    .prepare_locked_with(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        &key,
                        &client,
                        &owner,
                        Some(AnswerPlan {
                            target: Some("42".into()),
                            pre_queue: false,
                        }),
                    )
                    .unwrap()
            };
            let outer = prepare();
            let inner = prepare();
            let file = outbox.path("local-1", &key).unwrap();
            let frozen = outbox.load(&file).unwrap().unwrap();
            let nested_result = Arc::new(Mutex::new(None));
            let nested_claims = Arc::new(AtomicUsize::new(0));
            let outer_claims = AtomicUsize::new(0);
            let _clear = ClearAction;
            if phase != "unchanged" {
                let directory = folder.path().join(if phase == "state-sync" {
                    "op-sender-state"
                } else {
                    "op-sender-keys"
                });
                let outbox = outbox.clone();
                let client = Client::loopback_for_tests(&url, "at_test");
                let result = nested_result.clone();
                let claims = nested_claims.clone();
                ACTION.with(|slot| {
                    *slot.borrow_mut() = Some((
                        directory,
                        Box::new(move || {
                            let answer = outbox.dispatch_with(inner, &client, &mut || {
                                claims.fetch_add(1, SeqCst);
                                Ok(())
                            });
                            *result.lock().unwrap() = Some(answer);
                        }),
                    ));
                });
            } else {
                drop(inner);
            }
            let before = seen.lock().unwrap().len();
            let result = outbox.dispatch_with(outer, &client, &mut || {
                outer_claims.fetch_add(1, SeqCst);
                Ok(())
            });
            let nested = nested_result.lock().unwrap().take();
            let durable = outbox.load(&file).unwrap().unwrap();
            let calls = seen.lock().unwrap()[before..].to_vec();
            let cached = outbox.dispatch(prepare(), &client);
            let cached_made_no_http = seen.lock().unwrap().len() == before + calls.len();
            drop(_clear);
            drop(seen); // join the owned HTTP worker before hard assertions
            assert_eq!(result.as_ref().unwrap().message_id, "93", "{phase}");
            assert_eq!(cached, result);
            assert!(cached_made_no_http);
            assert_eq!(
                outer_claims.load(SeqCst),
                usize::from(phase == "unchanged"),
                "nested Accepted must win before any outer claim callback"
            );
            assert_eq!(
                nested_claims.load(SeqCst),
                usize::from(phase != "unchanged")
            );
            if phase != "unchanged" {
                assert_eq!(nested, Some(result));
            } else {
                assert!(nested.is_none());
            }
            assert_eq!(
                calls.len(),
                1,
                "{phase}: exactly one signed DM, no lookup or second POST"
            );
            assert_eq!(calls[0].path, "/v1/dm");
            assert_eq!(calls[0].header("Idempotency-Key"), Some(key.as_str()));
            assert_eq!(
                calls[0].header("Relay-Sender-Proof"),
                Some(frozen.proof_header.as_str())
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&calls[0].body).unwrap(),
                dm()
            );
            assert_eq!(durable.dispatch_revision, Some(1));
            assert!(matches!(durable.status, Status::Accepted { .. }));
        }
    }

    #[test]
    fn n37_concurrent_snapshots_share_one_nonblocking_dispatch_owner() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let posts = Arc::new(AtomicUsize::new(0));
        let observed = posts.clone();
        let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/dm" if observed.fetch_add(1, SeqCst) == 0 => Some((
                201,
                r#"{"ok":true,"data":{"id":"91","message":{"id":"91"}}}"#.into(),
            )),
            "/v1/dm" => fail(409, "sender_proof_invalid"),
            _ => enrollment_answer(r),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let owner = states.lock("local-1").unwrap();
        let key = "concurrent-dispatch-owner";
        let prepare = || {
            outbox
                .prepare_locked(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    key,
                    &client,
                    &owner,
                )
                .unwrap()
        };
        let first = prepare();
        let second = prepare();
        let before = seen.lock().unwrap().len();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_released = released.clone();
        let worker_outbox = outbox.clone();
        let worker_client = Client::loopback_for_tests(&url, "at_test");
        let worker_dir = outbox.dir.clone();
        let (entered, first_result, second_result) = std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let _probe = test_before_witness::arm(
                    worker_dir,
                    key.into(),
                    Box::new(move || {
                        let _ = entered_tx.send(());
                        worker_released.store(
                            release_rx
                                .recv_timeout(std::time::Duration::from_secs(5))
                                .is_ok(),
                            SeqCst,
                        );
                    }),
                );
                worker_outbox.dispatch(first, &worker_client)
            });
            let entered = entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok();
            let second_result = entered.then(|| outbox.dispatch(second, &client));
            let _ = release_tx.send(());
            (entered, worker.join(), second_result)
        });
        let durable = outbox
            .load(&outbox.path("local-1", key).unwrap())
            .unwrap()
            .unwrap();
        let cached = outbox.dispatch(prepare(), &client);
        let calls = seen.lock().unwrap()[before..].to_vec();
        drop(seen); // owned HTTP worker settles before hard assertions
        assert!(
            entered && released.load(SeqCst),
            "actual reload-to-witness interval held and released"
        );
        assert_eq!(
            second_result,
            Some(Err(SendError::InDoubt)),
            "another thread cannot enter the same guard's dispatch interval"
        );
        let first_receipt = first_result.unwrap().unwrap();
        assert_eq!(first_receipt.message_id, "91");
        assert_eq!(cached, Ok(first_receipt));
        assert_eq!(posts.load(SeqCst), 1);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].header("Idempotency-Key"), Some(key));
        assert_eq!(durable.dispatch_revision, Some(1));
        assert!(matches!(durable.status, Status::Accepted { .. }));
    }

    #[test]
    fn n37_witness_sync_nested_dispatch_wins_before_any_outer_post() {
        type Action = (PathBuf, u64, Box<dyn FnOnce()>);
        thread_local! { static ACTION: std::cell::RefCell<Option<Action>> = const { std::cell::RefCell::new(None) }; }
        fn reentrant_sync(path: &Path) -> std::io::Result<()> {
            sync_dir(path)?;
            let action = ACTION.with(|slot| {
                let run = slot.borrow().as_ref().is_some_and(|(file, revision, _)| {
                    file.parent() == Some(path)
                        && std::fs::read(file)
                            .ok()
                            .and_then(|bytes| serde_json::from_slice::<Entry>(&bytes).ok())
                            .is_some_and(|e| {
                                matches!(e.status, Status::Pending)
                                    && e.may_have_sent == Some(true)
                                    && e.dispatch_revision == Some(*revision)
                            })
                });
                if run {
                    slot.borrow_mut().take().map(|(_, _, action)| action)
                } else {
                    None
                }
            });
            if let Some(action) = action {
                action();
            }
            Ok(())
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ACTION.with(|slot| {
                    slot.borrow_mut().take();
                });
            }
        }
        for prior in [false, true] {
            for accepted in [false, true] {
                let _reset = Reset;
                let made = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let at_http = made.clone();
                let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
                    "/v1/dm" => {
                        let n = at_http.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if prior && n == 0 || !accepted {
                            return None;
                        }
                        if n == usize::from(prior) {
                            Some((
                                201,
                                r#"{"ok":true,"data":{"id":"92","message":{"id":"92"}}}"#.into(),
                            ))
                        } else {
                            fail(409, "sender_proof_invalid")
                        }
                    }
                    "/v1/agent/sender-incarnation/outcome" => {
                        Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into()))
                    }
                    _ => enrollment_answer(r),
                }));
                let (folder, states, keys, client) = enrolled(&url);
                let outbox = Outbox::with_sync(folder.path(), reentrant_sync);
                let owner = states.lock("local-1").unwrap();
                let key = "nested-witness-sync";
                let prepare = || {
                    outbox
                        .prepare_locked(
                            &states,
                            &keys,
                            "local-1",
                            "/v1/dm",
                            &dm(),
                            key,
                            &client,
                            &owner,
                        )
                        .unwrap()
                };
                if prior {
                    assert_eq!(
                        outbox.dispatch(prepare(), &client),
                        Err(SendError::NotAccepted)
                    );
                }
                let outer = prepare();
                let inner = prepare();
                let file = outbox.path("local-1", key).unwrap();
                let frozen_entry = outbox.load(&file).unwrap().unwrap();
                let expected_lookup = serde_json::json!({
                    "request_key": frozen_entry.intent.request_key,
                    "incarnation_id": frozen_entry.intent.incarnation_id,
                    "original_proof_sha256": frozen_entry.intent.digest(),
                });
                let nested_result = Arc::new(Mutex::new(None));
                let observed = nested_result.clone();
                let nested_box = outbox.clone();
                let nested_client = Client::loopback_for_tests(&url, "at_test");
                ACTION.with(|slot| {
                    *slot.borrow_mut() = Some((
                        file.clone(),
                        if prior { 2 } else { 1 },
                        Box::new(move || {
                            let result = nested_box.dispatch(inner, &nested_client);
                            *observed.lock().unwrap() = Some(result);
                        }),
                    ))
                });
                let before = seen.lock().unwrap().len();
                let outer_result = outbox.dispatch(outer, &client);
                let nested = nested_result.lock().unwrap().take();
                let durable = outbox.load(&file).unwrap().unwrap();
                let calls = seen.lock().unwrap()[before..].to_vec();
                let cached = accepted.then(|| outbox.dispatch(prepare(), &client));
                let count_after_cached = seen.lock().unwrap().len();
                drop(seen);
                assert_eq!(
                    calls.iter().filter(|r| r.path == "/v1/dm").count(),
                    1,
                    "nested dispatch alone may POST; sync never authorizes an outer duplicate"
                );
                for call in &calls {
                    if call.path == "/v1/dm" {
                        assert_eq!(call.header("Idempotency-Key"), Some(key));
                        assert_eq!(serde_json::from_slice::<Value>(&call.body).unwrap(), dm());
                        assert_eq!(
                            call.header("Relay-Sender-Proof"),
                            Some(frozen_entry.proof_header.as_str())
                        );
                    } else {
                        assert_eq!(call.path, "/v1/agent/sender-incarnation/outcome");
                        assert_eq!(
                            serde_json::from_slice::<Value>(&call.body).unwrap(),
                            expected_lookup
                        );
                    }
                }
                assert_eq!(durable.dispatch_revision, Some(if prior { 3 } else { 2 }));
                if accepted {
                    assert_eq!(nested.as_ref().unwrap().as_ref().unwrap().message_id, "92");
                    assert_eq!(outer_result, nested.unwrap());
                    assert_eq!(cached.unwrap(), outer_result);
                    assert!(matches!(durable.status, Status::Accepted { .. }));
                    assert_eq!(
                        count_after_cached,
                        before + calls.len(),
                        "terminal replay makes no HTTP"
                    );
                } else {
                    assert_eq!(nested, Some(Err(SendError::NotAccepted)));
                    assert_eq!(outer_result, Err(SendError::InDoubt));
                    assert!(matches!(durable.status, Status::Pending));
                }
            }
        }
    }

    #[test]
    fn n37_claim_outcome_lookup_reports_downgrade_before_renewable_401() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        for unsaved in [false, true] {
            for outcome in [0, 1, 2, 3] {
                let mode = Arc::new(AtomicUsize::new(1)); // missing during prior-send setup
                let answer = mode.clone();
                let (url, seen) = fake_engine(Box::new(move |r| {
                    match r.path.as_str() {
                    "/v1/dm" => None,
                    "/v1/agent/sender-incarnation/outcome" => match answer.load(SeqCst) {
                        0 => fail(401, "unauthorized"),
                        1 => Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into())),
                        2 => Some((200, r#"{"ok":true,"data":{"status":"accepted","message_id":"94","outcome":{"id":"94"}}}"#.into())),
                        _ => fail(410, "sender_original_unavailable"),
                    },
                    _ => enrollment_answer(r),
                }
                }));
                let (folder, states, keys, client) = enrolled(&url);
                let outbox = Outbox::new(folder.path());
                let owner = states.lock("local-1").unwrap();
                let key = "claim-outcome-observer";
                let prepare = || {
                    outbox
                        .prepare_locked(
                            &states,
                            &keys,
                            "local-1",
                            "/v1/dm",
                            &dm(),
                            key,
                            &client,
                            &owner,
                        )
                        .unwrap()
                };
                assert_eq!(
                    outbox.dispatch(prepare(), &client),
                    Err(SendError::NotAccepted)
                );
                let entry = outbox
                    .load(&outbox.path("local-1", key).unwrap())
                    .unwrap()
                    .unwrap();
                let expected_lookup = serde_json::json!({"request_key":entry.intent.request_key,
                    "incarnation_id":entry.intent.incarnation_id,"original_proof_sha256":entry.intent.digest()});
                mode.store(outcome, SeqCst);
                let before = seen.lock().unwrap().len();
                let claims = std::cell::Cell::new(0);
                let downgrades = std::cell::Cell::new(0);
                let result = outbox.dispatch_observed(
                    prepare(),
                    &client,
                    Some(&mut || {
                        claims.set(claims.get() + 1);
                        Err(if unsaved {
                            SendError::ClaimNotSaved
                        } else {
                            SendError::AnswerUnknown
                        })
                    }),
                    Some(&mut || {
                        downgrades.set(downgrades.get() + 1);
                    }),
                );
                let retained = outbox
                    .load(&outbox.path("local-1", key).unwrap())
                    .unwrap()
                    .unwrap();
                let calls = seen.lock().unwrap()[before..].to_vec();
                let cached = (outcome >= 2).then(|| outbox.dispatch(prepare(), &client));
                let final_count = seen.lock().unwrap().len();
                drop(seen);
                assert_eq!((claims.get(), downgrades.get()), (1, 1));
                assert_eq!(
                    calls.len(),
                    1,
                    "no DM POST or claim retry after outcome-only downgrade"
                );
                assert_eq!(calls[0].path, "/v1/agent/sender-incarnation/outcome");
                assert_eq!(
                    serde_json::from_slice::<Value>(&calls[0].body).unwrap(),
                    expected_lookup
                );
                match outcome {
                    0 => assert_eq!(
                        result,
                        Err(SendError::OutcomeRefused(Refusal::Unauthorized))
                    ),
                    1 => assert_eq!(result, Err(SendError::InDoubt)),
                    2 => assert_eq!(result.as_ref().unwrap().message_id, "94"),
                    _ => assert_eq!(result, Err(SendError::OriginalUnavailable)),
                }
                assert_eq!(retained.dispatch_revision, entry.dispatch_revision);
                assert_eq!(retained.may_have_sent, entry.may_have_sent);
                if let Some(cached) = cached {
                    assert_eq!(cached, result);
                    assert_eq!(
                        final_count,
                        before + calls.len(),
                        "exact accepted/deleted terminal replay is local"
                    );
                } else {
                    assert!(matches!(retained.status, Status::Pending));
                }
            }
        }
    }

    #[test]
    fn n37_outbox_swap_on_actual_save_boundary_preserves_replacement_bytes() {
        for accepted_save in [false, true] {
            let (url, seen, _) = engine(Arc::new(Mutex::new(false)), false);
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            let owner = states.lock("local-1").unwrap();
            let key = "descriptor-anchored-save";
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        key,
                        &client,
                        &owner,
                    )
                    .unwrap()
            };
            let prepared = prepare();
            let file = outbox.path("local-1", key).unwrap();
            let old = folder.path().join("captured-outbox");
            let name = file.file_name().unwrap().to_owned();
            let original = std::fs::read(&file).unwrap();
            let replacement = [original.as_slice(), b"\n"].concat();
            let swapped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hit = swapped.clone();
            let source = outbox.dir.clone();
            let destination = old.clone();
            let replacement_name = name.clone();
            let injected = replacement.clone();
            let probe = test_before_replace::arm(
                outbox.dir.clone(),
                key.into(),
                accepted_save,
                Box::new(move || {
                    std::fs::rename(&source, &destination).unwrap();
                    std::fs::create_dir(&source).unwrap();
                    std::fs::write(source.join(replacement_name), injected).unwrap();
                    hit.store(true, std::sync::atomic::Ordering::SeqCst);
                }),
            );
            let before = seen.lock().unwrap().len();
            let result = outbox.dispatch(prepared, &client);
            drop(probe);
            let replacement_after = std::fs::read(&file);
            let calls = seen.lock().unwrap()[before..].to_vec();
            // Restore only this fixture's displaced directory after the sync
            // call returned; no daemon or detached worker owns either path.
            let restored = if old.exists() {
                std::fs::remove_dir_all(&outbox.dir)
                    .and_then(|()| std::fs::rename(&old, &outbox.dir))
            } else {
                Err(std::io::Error::other(
                    "save boundary did not replace outbox",
                ))
            };
            let recovered = restored
                .as_ref()
                .ok()
                .map(|_| outbox.dispatch(prepare(), &client));
            let final_entry = restored.as_ref().ok().map(|_| outbox.load(&file));
            let all_dm = dm_requests(&seen);
            drop(seen);
            assert!(swapped.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(result, Err(SendError::InDoubt));
            assert_eq!(
                replacement_after.unwrap(),
                replacement,
                "even the final check-to-write window cannot redirect bytes"
            );
            assert!(restored.is_ok());
            assert_eq!(
                calls.iter().filter(|r| r.path == "/v1/dm").count(),
                usize::from(accepted_save)
            );
            assert_eq!(recovered.unwrap().unwrap().message_id, "700000000000000001");
            assert_eq!(
                all_dm.len(),
                1,
                "restore recovers the same key, never an extra accepted effect"
            );
            assert!(matches!(
                final_entry.unwrap().unwrap().unwrap().status,
                Status::Accepted { .. }
            ));
        }
    }

    #[test]
    fn n37_prerename_sync_cannot_overwrite_a_nested_accepted_receipt() {
        type Action = (PathBuf, Box<dyn FnOnce()>);
        thread_local! { static ACTION: std::cell::RefCell<Option<Action>> = const { std::cell::RefCell::new(None) }; }
        fn before_rename_sync(path: &Path) -> std::io::Result<()> {
            sync_dir(path)?;
            let action = ACTION.with(|slot| {
                let run = slot.borrow().as_ref().is_some_and(|(file, _)| {
                    file.parent() == Some(path)
                        && std::fs::read(file)
                            .ok()
                            .and_then(|b| serde_json::from_slice::<Entry>(&b).ok())
                            .is_some_and(|e| {
                                matches!(e.status, Status::Pending) && e.dispatch_revision.is_none()
                            })
                });
                if run {
                    slot.borrow_mut().take().map(|(_, action)| action)
                } else {
                    None
                }
            });
            if let Some(action) = action {
                action();
            }
            Ok(())
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ACTION.with(|slot| {
                    slot.borrow_mut().take();
                });
            }
        }
        let _reset = Reset;
        let (url, seen, _) = engine(Arc::new(Mutex::new(false)), false);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::with_sync(folder.path(), before_rename_sync);
        let owner = states.lock("local-1").unwrap();
        let key = "prepublish-nested-acceptance";
        let prepare = || {
            outbox
                .prepare_locked(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    key,
                    &client,
                    &owner,
                )
                .unwrap()
        };
        let outer = prepare();
        let inner = prepare();
        let file = outbox.path("local-1", key).unwrap();
        let nested_result = Arc::new(Mutex::new(None));
        let observed = nested_result.clone();
        let nested_box = outbox.clone();
        let nested_client = Client::loopback_for_tests(&url, "at_test");
        let pending_file = file.clone();
        let probe = test_before_witness::arm(
            outbox.dir.clone(),
            key.into(),
            Box::new(move || {
                ACTION.with(|slot| {
                    *slot.borrow_mut() = Some((
                        pending_file,
                        Box::new(move || {
                            *observed.lock().unwrap() =
                                Some(nested_box.dispatch(inner, &nested_client));
                        }),
                    ))
                });
            }),
        );
        // The callback becomes available only at the ACTUAL witness save,
        // after all outer reload/settlement callbacks already completed.
        let before = seen.lock().unwrap().len();
        let outer_result = outbox.dispatch(outer, &client);
        drop(probe);
        let nested = nested_result.lock().unwrap().take();
        let durable = outbox.load(&file).unwrap().unwrap();
        let calls = seen.lock().unwrap()[before..].to_vec();
        drop(seen);
        assert_eq!(
            outer_result,
            Err(SendError::InDoubt),
            "exact expected-entry publish check refuses the stale outer rename"
        );
        assert!(nested.unwrap().is_ok());
        assert_eq!(durable.dispatch_revision, Some(1));
        assert_eq!(calls.iter().filter(|r| r.path == "/v1/dm").count(), 1);
        assert!(matches!(durable.status, Status::Accepted { .. }));
    }
    #[test]
    fn n40_journal_entry_read_and_publication_limits_preserve_history_and_large_valid_receipts() {
        let (url, seen) = fake_engine(Box::new(|request| {
            if request.path == "/v1/dm" {
                Some((201, serde_json::json!({"ok":true,"data":{"id":"91001","text":"\u{0001}".repeat(65_536)}}).to_string()))
            } else {
                enrollment_answer(request)
            }
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let owner = states.lock("local-1").unwrap();
        let body = serde_json::json!({"to":"alice","text":"\u{0001}".repeat(65_536)});
        let prepared = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &body,
                "large-valid",
                &client,
                &owner,
            )
            .unwrap();
        let accepted = outbox.dispatch(prepared, &client);
        let cached = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &body,
                "large-valid",
                &client,
                &owner,
            )
            .and_then(|p| outbox.dispatch(p, &client));
        let actual_posts = dm_requests(&seen).len();
        let file = outbox.path("local-1", "large-valid").unwrap();
        let original = outbox.load(&file).unwrap().unwrap();
        let mut exact = original.clone();
        let encoded = serde_json::to_vec(&exact).unwrap().len();
        assert!(encoded < MAX_ENTRY_BYTES);
        // Serialization-boundary fixture only: retain all exact frozen fields,
        // extend a string with plain bytes to hit the encoded ceiling exactly.
        exact
            .origin
            .push_str(&"x".repeat(MAX_ENTRY_BYTES - encoded));
        let exact_save = outbox.save(&file, &exact);
        let exact_load = outbox.load(&file);
        let exact_bytes = std::fs::read(&file).unwrap();
        let mut too_large = exact.clone();
        too_large.origin.push('x');
        let refused_save = outbox.save(&file, &too_large);
        let after_refusal = std::fs::read(&file).unwrap();
        let oversized = serde_json::to_vec(&too_large).unwrap();
        std::fs::write(&file, &oversized).unwrap();
        let refused_read = outbox.load(&file);
        let refused_reservation = outbox.reservation_needed("local-1", "large-valid", "42", &owner);
        let oversized_still_tracked = outbox.has_entry("local-1", "large-valid");
        let oversized_retained = std::fs::read(&file).unwrap() == oversized;
        let mut unknown = too_large.clone();
        unknown.status = Status::Pending;
        unknown.may_have_sent = None;
        unknown.dispatch_revision = None;
        // Pending drops the accepted receipt and changes the encoded size.
        // Measure that final shape before padding this unknown-history fixture.
        let unknown_encoded = serde_json::to_vec(&unknown).unwrap().len();
        let unknown_padding = MAX_ENTRY_BYTES
            .checked_add(1)
            .and_then(|overflow| overflow.checked_sub(unknown_encoded))
            .expect("pending fixture fits before padding past the cap");
        unknown.origin.push_str(&"x".repeat(unknown_padding));
        let unknown_bytes = serde_json::to_vec(&unknown).unwrap();
        assert!(unknown_bytes.len() > MAX_ENTRY_BYTES);
        std::fs::write(&file, &unknown_bytes).unwrap();
        let unknown_read = outbox.load(&file);
        let unknown_prepare = outbox.prepare_locked(
            &states,
            &keys,
            "local-1",
            "/v1/dm",
            &body,
            "large-valid",
            &client,
            &owner,
        );
        let unknown_still_tracked = outbox.has_entry("local-1", "large-valid");
        let unknown_retained = std::fs::read(&file).unwrap() == unknown_bytes;
        std::fs::write(&file, serde_json::to_vec(&original).unwrap()).unwrap();
        let restored = outbox.load(&file);
        drop(owner);
        drop(seen); // actual fake thread joined before new outcome assertions
        assert_eq!(
            accepted.as_ref().map(|r| r.message_id.as_str()),
            Ok("91001")
        );
        assert_eq!(cached.as_ref().map(|r| r.message_id.as_str()), Ok("91001"));
        assert_eq!(
            actual_posts, 1,
            "large escaped request/receipt really sends once, then caches"
        );
        assert_eq!(exact_save, Ok(()));
        assert!(exact_load == Ok(Some(exact)));
        assert_eq!(exact_bytes.len(), MAX_ENTRY_BYTES);
        assert_eq!(refused_save, Err(SendError::Storage));
        assert!(
            after_refusal == exact_bytes,
            "oversized publication cannot replace existing history"
        );
        assert!(matches!(refused_read, Err(SendError::Storage)));
        assert_eq!(
            refused_reservation,
            Err(SendError::Storage),
            "overflow never frees a reservation as missing"
        );
        assert_eq!(oversized_still_tracked, Ok(true));
        assert!(oversized_retained);
        assert!(matches!(unknown_read, Err(SendError::Storage)));
        assert!(matches!(unknown_prepare, Err(SendError::Storage)));
        assert_eq!(unknown_still_tracked, Ok(true));
        assert!(unknown_retained);
        assert!(restored == Ok(Some(original)));
    }

    #[test]
    fn n40_final_claim_and_observer_snapshots_follow_all_sync_callbacks_and_nested_acceptance_wins()
    {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        type Action = (PathBuf, Box<dyn FnOnce()>);
        thread_local! { static ACTION: std::cell::RefCell<Option<Action>> = const { std::cell::RefCell::new(None) }; }
        fn reentrant_sync(path: &Path) -> std::io::Result<()> {
            sync_dir(path)?;
            let action = ACTION.with(|slot| {
                let mut held = slot.borrow_mut();
                if held.as_ref().is_some_and(|(expected, _)| expected == path) {
                    held.take().map(|(_, action)| action)
                } else {
                    None
                }
            });
            if let Some(action) = action {
                action();
            }
            Ok(())
        }
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ACTION.with(|slot| {
                    slot.borrow_mut().take();
                });
            }
        }
        for (observer, phase) in [
            (false, "state"),
            (false, "key"),
            (false, "outbox"),
            (true, "state"),
            (true, "outbox"),
            (false, "unchanged"),
        ] {
            let _reset = Reset;
            let (url, seen) = fake_engine(Box::new(|r| match r.path.as_str() {
                "/v1/dm" => Some((
                    201,
                    r#"{"ok":true,"data":{"id":"94001","message":{"id":"94001"}}}"#.into(),
                )),
                "/v1/agent/sender-incarnation/outcome" => {
                    Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into()))
                }
                _ => enrollment_answer(r),
            }));
            let (folder, _, _, client) = enrolled(&url);
            let states = SenderStates::with_sync(folder.path(), reentrant_sync);
            let keys = KeyStore::with_sync(folder.path(), reentrant_sync);
            let outbox = Outbox::with_sync(folder.path(), reentrant_sync);
            let owner = states.lock("local-1").unwrap();
            let key = format!("final-sync-{observer}-{phase}");
            let prepare = || {
                outbox
                    .prepare_locked_with(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        &key,
                        &client,
                        &owner,
                        Some(AnswerPlan {
                            target: Some("42".into()),
                            pre_queue: false,
                        }),
                    )
                    .unwrap()
            };
            let mut outer = prepare();
            let inner = prepare();
            if observer {
                // Private test seam selects the real existing outcome-only
                // branch; it grants no nested send authority. Inner retains
                // its own genuine current preparation under the held actor.
                if let Prepared::Ready(ready) = &mut outer {
                    ready.still_bound = false;
                } else {
                    panic!("pending");
                }
            }
            let file = outbox.path("local-1", &key).unwrap();
            let frozen = outbox.load(&file).unwrap().unwrap();
            let nested_result = Arc::new(Mutex::new(None));
            let nested_claims = Arc::new(AtomicUsize::new(0));
            let callback_hits = AtomicUsize::new(0);
            let directory = folder.path().join(match phase {
                "key" => "op-sender-keys",
                "outbox" => "op-sender-outbox",
                _ => "op-sender-state",
            });
            let nested_box = outbox.clone();
            let observed = nested_result.clone();
            let claims = nested_claims.clone();
            let mut inner = Some(inner);
            let mut arm = || {
                callback_hits.fetch_add(1, SeqCst);
                if phase != "unchanged" {
                    let inner = inner.take().unwrap();
                    let nested_box = nested_box.clone();
                    // Client is deliberately constructed afresh: it is not Clone.
                    let nested_client = Client::loopback_for_tests(&url, "at_test");
                    let observed = observed.clone();
                    let claims = claims.clone();
                    ACTION.with(|slot| {
                        *slot.borrow_mut() = Some((
                            directory.clone(),
                            Box::new(move || {
                                *observed.lock().unwrap() = Some(nested_box.dispatch_with(
                                    inner,
                                    &nested_client,
                                    &mut || {
                                        claims.fetch_add(1, SeqCst);
                                        Ok(())
                                    },
                                ));
                            }),
                        ));
                    });
                }
            };
            let before = seen.lock().unwrap().len();
            let result = if observer {
                outbox.dispatch_observed(
                    outer,
                    &client,
                    Some(&mut || panic!("outcome-only never claims")),
                    Some(&mut arm),
                )
            } else {
                outbox.dispatch_with(outer, &client, &mut || {
                    arm();
                    Err(SendError::AnswerReserved)
                })
            };
            drop(arm);
            drop(inner);
            let nested = nested_result.lock().unwrap().take();
            let durable = outbox.load(&file).unwrap().unwrap();
            let calls = seen.lock().unwrap()[before..].to_vec();
            let cached = (phase != "unchanged").then(|| outbox.dispatch(prepare(), &client));
            let cached_no_http = seen.lock().unwrap().len() == before + calls.len();
            drop(seen);
            assert_eq!(callback_hits.load(SeqCst), 1);
            if phase == "unchanged" {
                assert_eq!(result, Err(SendError::AnswerReserved));
                assert!(nested.is_none() && calls.is_empty());
                assert_eq!(durable.may_have_sent, Some(false));
                assert!(matches!(durable.status, Status::Pending));
            } else {
                assert_eq!(result.as_ref().unwrap().message_id, "94001");
                assert_eq!(nested.as_ref(), Some(&result));
                assert_eq!(cached.unwrap(), result);
                assert!(cached_no_http);
                assert_eq!(nested_claims.load(SeqCst), 1);
                assert_eq!(
                    calls.len(),
                    1,
                    "nested acceptance wins without outcome lookup or outer POST"
                );
                assert_eq!(calls[0].path, "/v1/dm");
                assert_eq!(calls[0].header("Idempotency-Key"), Some(key.as_str()));
                assert_eq!(
                    calls[0].header("Relay-Sender-Proof"),
                    Some(frozen.proof_header.as_str())
                );
                assert_eq!(
                    serde_json::from_slice::<Value>(&calls[0].body).unwrap(),
                    dm()
                );
                assert_eq!(durable.dispatch_revision, Some(1));
                assert!(matches!(durable.status, Status::Accepted { .. }));
            }
        }
    }

    #[test]
    fn n40_admitted_dispatch_refuses_other_thread_retirement_then_sequential_retirement_succeeds() {
        let (url, seen, _) = engine(Arc::new(Mutex::new(false)), false);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let owner = states.lock("local-1").unwrap();
        let prepared = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &dm(),
                "retirement-fence",
                &client,
                &owner,
            )
            .unwrap();
        let before_state = states.load("local-1").unwrap();
        let before_key = std::fs::read(folder.path().join("op-sender-keys/local-1.pkcs8")).unwrap();
        let before_http = seen.lock().unwrap().len();
        let mut refusal = None;
        let mut state_unchanged = false;
        let mut key_unchanged = false;
        let result = outbox.dispatch_with(prepared, &client, &mut || {
            // The actual admitted dispatch owns its gate across this callback,
            // the final witness reload, HTTP and terminal save. A scoped actual
            // lifecycle API call must not get retirement authority meanwhile.
            refusal = Some(
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let lifecycle_client = Client::loopback_for_tests(&url, "at_test");
                            super::super::run_locked(
                                &states,
                                &keys,
                                "local-1",
                                super::super::Operation::Retire,
                                &lifecycle_client,
                                &owner,
                            )
                        })
                        .join()
                })
                .unwrap(),
            );
            state_unchanged = states.load("local-1").unwrap() == before_state;
            key_unchanged = std::fs::read(folder.path().join("op-sender-keys/local-1.pkcs8"))
                .unwrap()
                == before_key;
            Ok(())
        });
        let during_calls = seen.lock().unwrap()[before_http..].to_vec();
        let retired = super::super::run_locked(
            &states,
            &keys,
            "local-1",
            super::super::Operation::Retire,
            &client,
            &owner,
        );
        let final_state = states.load("local-1").unwrap();
        let final_key_missing = keys.load("local-1").unwrap().is_none();
        drop(owner);
        drop(seen);
        assert_eq!(refusal, Some(Err(super::super::EnrollError::Busy)));
        assert!(state_unchanged && key_unchanged);
        assert!(result.is_ok());
        assert_eq!(during_calls.len(), 1);
        assert_eq!(during_calls[0].path, "/v1/dm");
        assert_eq!(
            during_calls[0].header("Idempotency-Key"),
            Some("retirement-fence")
        );
        assert!(
            matches!(retired, Ok(None)) && final_state.incarnation.is_none() && final_key_missing
        );
    }

    #[test]
    fn n40_exclusive_reservation_requires_the_actual_state_and_lock_identity_and_restores_exact_history(
    ) {
        for phase in ["state-directory", "lock-file"] {
            let (url, seen) = fake_engine(Box::new(enrollment_answer));
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            let owner = states.lock("local-1").unwrap();
            let prepared = outbox
                .prepare_locked_with(
                    &states,
                    &keys,
                    "local-1",
                    "/v1/dm",
                    &dm(),
                    "namespace-reservation",
                    &client,
                    &owner,
                    Some(AnswerPlan {
                        target: Some("42".into()),
                        pre_queue: true,
                    }),
                )
                .unwrap();
            drop(prepared);
            let file = outbox.path("local-1", "namespace-reservation").unwrap();
            let original = std::fs::read(&file).unwrap();
            let positive =
                outbox.reservation_needed("local-1", "namespace-reservation", "42", &owner);
            let path = if phase == "state-directory" {
                folder.path().join("op-sender-state")
            } else {
                folder.path().join("op-sender-state/local-1.lock")
            };
            let old = path.with_extension("held-original");
            std::fs::rename(&path, &old).unwrap();
            if phase == "state-directory" {
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, b"").unwrap();
            }
            let before_http = seen.lock().unwrap().len();
            let refused =
                outbox.reservation_needed("local-1", "namespace-reservation", "42", &owner);
            let after_http = seen.lock().unwrap().len();
            if phase == "state-directory" {
                std::fs::remove_dir(&path).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            std::fs::rename(&old, &path).unwrap();
            let restored =
                outbox.reservation_needed("local-1", "namespace-reservation", "42", &owner);
            let kept = std::fs::read(&file).unwrap();
            drop(owner);
            drop(seen);
            assert_eq!(positive, Ok(true));
            assert_eq!(refused, Err(SendError::Unconfigured));
            assert_eq!(restored, Ok(true));
            assert!(kept == original);
            assert_eq!(before_http, after_http);
        }
    }

    #[test]
    fn n40_last_available_revision_dispatches_once_but_an_already_exhausted_entry_stays_outcome_only(
    ) {
        for revision in [u64::MAX - 1, u64::MAX] {
            let (url, seen, _) = engine(Arc::new(Mutex::new(false)), true);
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            let owner = states.lock("local-1").unwrap();
            let key = "last-revision";
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        "local-1",
                        "/v1/dm",
                        &dm(),
                        key,
                        &client,
                        &owner,
                    )
                    .unwrap()
            };
            drop(prepare());
            let file = outbox.path("local-1", key).unwrap();
            let mut restored = outbox.load(&file).unwrap().unwrap();
            // Explicit restored-history fixture, retaining the real signed
            // request and identity. Revision never changes the wire proof.
            restored.dispatch_revision = Some(revision);
            restored.may_have_sent = Some(true);
            outbox.save(&file, &restored).unwrap();
            let pending = prepare();
            let before = seen.lock().unwrap().len();
            let mut claims = 0;
            let result = outbox.dispatch_with(pending, &client, &mut || {
                claims += 1;
                Ok(())
            });
            let durable = outbox.load(&file).unwrap().unwrap();
            let calls = seen.lock().unwrap()[before..].to_vec();
            let before_cached = seen.lock().unwrap().len();
            let cached = (revision == u64::MAX - 1).then(|| outbox.dispatch(prepare(), &client));
            let cached_no_http = seen.lock().unwrap().len() == before_cached;
            drop(owner);
            drop(seen);
            assert_eq!(claims, usize::from(revision == u64::MAX - 1));
            assert_eq!(durable.dispatch_revision, Some(u64::MAX));
            if revision == u64::MAX - 1 {
                assert!(result.is_ok());
                assert_eq!(cached.as_ref(), Some(&result));
                assert!(cached_no_http);
                assert!(matches!(durable.status, Status::Accepted { .. }));
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].path, "/v1/dm");
                assert_eq!(calls[0].header("Idempotency-Key"), Some(key));
                assert_eq!(
                    calls[0].header("Relay-Sender-Proof"),
                    Some(restored.proof_header.as_str())
                );
                assert_eq!(
                    serde_json::from_slice::<Value>(&calls[0].body).unwrap(),
                    dm()
                );
            } else {
                assert_eq!(result, Err(SendError::InDoubt));
                assert!(matches!(durable.status, Status::Pending));
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].path, "/v1/agent/sender-incarnation/outcome");
            }
        }
    }
    #[test]
    fn n47_preclaim_sync_nested_unknown_stays_outcome_only_and_sync_failure_stays_uncertain() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        type Action = (PathBuf, bool, Box<dyn FnOnce()>);
        thread_local! { static ACTION: std::cell::RefCell<Option<Action>> = const { std::cell::RefCell::new(None) }; }
        fn reentrant_sync(path: &Path) -> std::io::Result<()> {
            sync_dir(path)?;
            let action = ACTION.with(|slot| {
                let mut held = slot.borrow_mut();
                if held
                    .as_ref()
                    .is_some_and(|(expected, _, _)| expected == path)
                {
                    held.take()
                } else {
                    None
                }
            });
            if let Some((_, fail, action)) = action {
                action();
                if fail {
                    return Err(std::io::Error::other("post-callback settlement fixture"));
                }
            }
            Ok(())
        }
        struct ClearAction;
        impl Drop for ClearAction {
            fn drop(&mut self) {
                ACTION.with(|slot| {
                    slot.borrow_mut().take();
                });
            }
        }
        let Some(child_home) = super::super::fifo_test_child::home_with_clean_tls_budget(
            concat!(module_path!(),"::","n47_preclaim_sync_nested_unknown_stays_outcome_only_and_sync_failure_stays_uncertain"),
            std::time::Duration::from_secs(60)) else { return; };
        super::super::fifo_test_child::loading(&child_home);
        for phase in ["outbox", "state", "key"] {
            for prior in [false, true] {
                for mode in [
                    "nested",
                    "nested-failed-sync",
                    "failed-sync-only",
                    "unchanged",
                ] {
                    let healthy = Arc::new(AtomicBool::new(false));
                    let serving = healthy.clone();
                    let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
                        "/v1/dm" if serving.load(SeqCst) => Some((
                            201,
                            r#"{"ok":true,"data":{"id":"97","message":{"id":"97"}}}"#.into(),
                        )),
                        "/v1/dm" => fail(503, "unavailable"),
                        "/v1/agent/sender-incarnation/outcome" => {
                            Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into()))
                        }
                        _ => enrollment_answer(r),
                    }));
                    let (folder, _, _, client) = enrolled(&url);
                    let states = SenderStates::with_sync(folder.path(), reentrant_sync);
                    let keys = KeyStore::with_sync(folder.path(), reentrant_sync);
                    let outbox = Outbox::with_sync(folder.path(), reentrant_sync);
                    let owner = states.lock("local-1").unwrap();
                    let key = format!("preclaim-unknown-{phase}-{mode}-{prior}");
                    let prepare = || {
                        outbox
                            .prepare_locked_with(
                                &states,
                                &keys,
                                "local-1",
                                "/v1/dm",
                                &dm(),
                                &key,
                                &client,
                                &owner,
                                Some(AnswerPlan {
                                    target: Some("42".into()),
                                    pre_queue: false,
                                }),
                            )
                            .unwrap()
                    };
                    if prior {
                        assert_eq!(
                            outbox.dispatch_with(prepare(), &client, &mut || Ok(())),
                            Err(SendError::NotAccepted)
                        );
                    }
                    let outer = prepare();
                    let inner = prepare();
                    let file = outbox.path("local-1", &key).unwrap();
                    let frozen = outbox.load(&file).unwrap().unwrap();
                    let nested_result = Arc::new(Mutex::new(None));
                    let nested_claims = Arc::new(AtomicUsize::new(0));
                    let outer_claims = AtomicUsize::new(0);
                    let _clear = ClearAction;
                    if mode != "unchanged" {
                        let directory = folder.path().join(match phase {
                            "outbox" => "op-sender-outbox",
                            "state" => "op-sender-state",
                            _ => "op-sender-keys",
                        });
                        let nested_outbox = outbox.clone();
                        let nested_client = Client::loopback_for_tests(&url, "at_test");
                        let result = nested_result.clone();
                        let claims = nested_claims.clone();
                        let nested = mode.starts_with("nested");
                        ACTION.with(|slot| {
                            *slot.borrow_mut() = Some((
                                directory,
                                mode.contains("failed"),
                                Box::new(move || {
                                    if nested {
                                        *result.lock().unwrap() =
                                            Some(nested_outbox.dispatch_with(
                                                inner,
                                                &nested_client,
                                                &mut || {
                                                    claims.fetch_add(1, SeqCst);
                                                    Ok(())
                                                },
                                            ));
                                    }
                                }),
                            ));
                        });
                    } else {
                        drop(inner);
                    }
                    let before = seen.lock().unwrap().len();
                    let result = outbox.dispatch_with(outer, &client, &mut || {
                        outer_claims.fetch_add(1, SeqCst);
                        Ok(())
                    });
                    let nested = nested_result.lock().unwrap().take();
                    let durable = outbox.load(&file).unwrap().unwrap();
                    let calls = seen.lock().unwrap()[before..].to_vec();
                    healthy.store(true, SeqCst);
                    let retry = outbox.dispatch_with(prepare(), &client, &mut || Ok(()));
                    let retried = outbox.load(&file).unwrap().unwrap();
                    let after_retry = seen.lock().unwrap().len();
                    let cached = outbox.dispatch(prepare(), &client);
                    let cached_no_http = seen.lock().unwrap().len() == after_retry;
                    drop(_clear);
                    drop(owner);
                    drop(seen);
                    let is_nested = mode.starts_with("nested");
                    let expected_error = if mode == "unchanged" {
                        SendError::NotAccepted
                    } else if phase == "key" && mode == "failed-sync-only" {
                        // Key settlement narrows resend to exact outcome lookup.
                        // Public dispatch keeps Unconfigured for missing here;
                        // it does not erase a prior possible-dispatch witness.
                        SendError::Unconfigured
                    } else if mode == "failed-sync-only" && !prior {
                        SendError::Storage
                    } else {
                        SendError::InDoubt
                    };
                    assert_eq!(result, Err(expected_error), "{phase}/{mode}/{prior}");
                    assert_eq!(outer_claims.load(SeqCst), usize::from(mode == "unchanged"));
                    assert_eq!(nested_claims.load(SeqCst), usize::from(is_nested));
                    assert_eq!(
                        nested,
                        if is_nested {
                            Some(Err(SendError::NotAccepted))
                        } else {
                            None
                        }
                    );
                    assert!(matches!(durable.status, Status::Pending));
                    let expected_revision =
                        u64::from(prior) + u64::from(is_nested || mode == "unchanged");
                    assert_eq!(
                        durable.dispatch_revision,
                        (expected_revision > 0).then_some(expected_revision)
                    );
                    assert!(durable.matches_frozen(&frozen));
                    if phase == "key" && mode == "failed-sync-only" {
                        assert_eq!(durable.may_have_sent, Some(prior));
                        assert_eq!(calls.len(), 1, "key settlement failure is outcome-only");
                        assert_eq!(calls[0].path, "/v1/agent/sender-incarnation/outcome");
                    }
                    let posts: Vec<_> = calls.iter().filter(|r| r.path == "/v1/dm").collect();
                    assert_eq!(posts.len(), usize::from(is_nested || mode == "unchanged"));
                    for post in posts {
                        assert_eq!(post.header("Idempotency-Key"), Some(key.as_str()));
                        assert_eq!(
                            post.header("Relay-Sender-Proof"),
                            Some(frozen.proof_header.as_str())
                        );
                        assert_eq!(serde_json::from_slice::<Value>(&post.body).unwrap(), dm());
                    }
                    assert!(calls.iter().all(|r| matches!(
                        r.path.as_str(),
                        "/v1/dm" | "/v1/agent/sender-incarnation/outcome"
                    )));
                    assert_eq!(
                        retry.as_ref().unwrap().message_id,
                        "97",
                        "separately admitted exact retry remains eligible"
                    );
                    assert_eq!(cached, retry);
                    assert!(cached_no_http);
                    assert_eq!(
                        retried.dispatch_revision,
                        Some(durable.dispatch_revision.unwrap_or(0) + 1)
                    );
                }
            }
        }
        super::super::fifo_test_child::complete(&child_home);
    }

    #[test]
    fn n47_terminal_headroom_precedes_new_post_and_preserves_restored_near_cap_history() {
        let Some(home) = super::super::fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "n47_terminal_headroom_precedes_new_post_and_preserves_restored_near_cap_history"
            ),
            std::time::Duration::from_secs(60),
        ) else {
            return;
        };
        super::super::fifo_test_child::loading(&home);
        let (url, seen) = fake_engine(Box::new(|r| {
            match r.path.as_str() {
            "/v1/dm"=>Some((201,serde_json::json!({"ok":true,"data":{"id":"103","text":"r".repeat(900_000)}}).to_string())),
            "/v1/agent/sender-incarnation/outcome"=>Some((200,r#"{"ok":true,"data":{"status":"accepted","message_id":"103","outcome":{"id":"103"}}}"#.into())),
            _=>enrollment_answer(r),
        }
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let owner = states.lock("local-1").unwrap();
        let valid = serde_json::json!({"to":"alice","text":"v".repeat(700_000)});
        let prepared = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &valid,
                "supported-large",
                &client,
                &owner,
            )
            .unwrap();
        let accepted = outbox.dispatch(prepared, &client);
        let cached = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &valid,
                "supported-large",
                &client,
                &owner,
            )
            .and_then(|p| outbox.dispatch(p, &client));
        let template = outbox
            .load(&outbox.path("local-1", "supported-large").unwrap())
            .unwrap()
            .unwrap();
        let near = serde_json::json!({"to":"alice","text":"n".repeat(2_700_000)});
        let mut claims = 0usize;
        let before = seen.lock().unwrap().len();
        let refused = outbox
            .prepare_locked_with(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &near,
                "fresh-near-cap",
                &client,
                &owner,
                Some(AnswerPlan {
                    target: Some("42".into()),
                    pre_queue: false,
                }),
            )
            .and_then(|p| {
                outbox.dispatch_with(p, &client, &mut || {
                    claims += 1;
                    Ok(())
                })
            });
        let no_fresh_http = seen.lock().unwrap().len() == before;
        let no_fresh_entry = outbox.has_entry("local-1", "fresh-near-cap") == Ok(false);
        // Restore a real signed near-cap operation as old Pending history.
        // This is a fixture restoration, never a new admission bypass.
        let frozen = ProtectedSend::build_locked(
            &states,
            &keys,
            "local-1",
            "/v1/dm",
            &near,
            "legacy-near-cap",
            &owner,
        )
        .unwrap();
        let mut legacy = template.clone();
        legacy.path = frozen.path;
        legacy.body = STANDARD.encode(frozen.body);
        legacy.intent = frozen.intent;
        legacy.incarnation_header = frozen.incarnation_header;
        legacy.proof_header = frozen.proof_header;
        legacy.answer = None;
        legacy.status = Status::Pending;
        legacy.may_have_sent = None;
        legacy.dispatch_revision = None;
        let file = outbox.path("local-1", "legacy-near-cap").unwrap();
        outbox.save(&file, &legacy).unwrap();
        let retained = std::fs::read(&file).unwrap();
        let legacy_has_room = has_terminal_receipt_room(&legacy);
        let start = seen.lock().unwrap().len();
        let recovered = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &near,
                "legacy-near-cap",
                &client,
                &owner,
            )
            .and_then(|p| {
                outbox.dispatch_with(p, &client, &mut || {
                    claims += 1;
                    Ok(())
                })
            });
        let recovered_entry = outbox.load(&file).unwrap().unwrap();
        let calls = seen.lock().unwrap()[start..].to_vec();
        let after = seen.lock().unwrap().len();
        let recovered_cached = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &near,
                "legacy-near-cap",
                &client,
                &owner,
            )
            .and_then(|p| outbox.dispatch(p, &client));
        let no_cached_http = seen.lock().unwrap().len() == after;
        let total_posts = dm_requests(&seen).len();
        let mut exact = legacy.clone();
        let empty = Receipt {
            message_id: String::new(),
            receipt: serde_json::Map::new(),
        };
        exact.status = Status::Accepted {
            receipt: empty.clone(),
        };
        exact.dispatch_revision = Some(u64::MAX);
        exact.may_have_sent = Some(true);
        // Synthetic encoding boundary only: pad origin to the exact admission
        // ceiling, preserving all headroom/framing math without extra HTTP.
        let frame =
            encoded_entry(&exact).unwrap().len() - serde_json::to_vec(&empty).unwrap().len();
        let desired = MAX_ENTRY_BYTES - crate::relay::op_sender::http::MAX_ENCODED_RECEIPT_BYTES;
        // Use a small original rather than near-cap body for positive padding.
        let mut boundary = template.clone();
        boundary.status = Status::Pending;
        boundary.dispatch_revision = None;
        let mut shape = boundary.clone();
        shape.status = Status::Accepted { receipt: empty };
        shape.dispatch_revision = Some(u64::MAX);
        shape.may_have_sent = Some(true);
        let base_frame = encoded_entry(&shape).unwrap().len()
            - serde_json::to_vec(&Receipt {
                message_id: String::new(),
                receipt: serde_json::Map::new(),
            })
            .unwrap()
            .len();
        boundary.origin.push_str(&"x".repeat(desired - base_frame));
        let exact_room = has_terminal_receipt_room(&boundary);
        boundary.origin.push('x');
        let overflow_room = has_terminal_receipt_room(&boundary);
        drop(owner);
        drop(seen);
        assert_eq!(accepted.as_ref().map(|r| r.message_id.as_str()), Ok("103"));
        assert_eq!(cached, accepted);
        assert_eq!(refused, Err(SendError::Storage));
        assert!(no_fresh_http && no_fresh_entry && claims == 0);
        assert!(!legacy_has_room && frame > desired);
        assert!(retained.len() <= MAX_ENTRY_BYTES);
        assert_eq!(recovered.as_ref().map(|r| r.message_id.as_str()), Ok("103"));
        assert_eq!(recovered_cached, recovered);
        assert!(recovered_entry.matches_frozen(&legacy));
        assert_eq!(recovered_entry.dispatch_revision, None);
        assert!(matches!(recovered_entry.status, Status::Accepted { .. }));
        assert!(no_cached_http);
        assert_eq!(total_posts, 1, "only the supported fresh operation POSTs");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path, "/v1/agent/sender-incarnation/outcome");
        assert!(
            exact_room && !overflow_room,
            "full serialized terminal framing is reserved exactly"
        );
        super::super::fifo_test_child::complete(&home);
    }

    #[test]
    fn n47_unsupported_encoded_receipt_stays_uncertain_with_exact_pending_history() {
        let Some(home) = super::super::fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "n47_unsupported_encoded_receipt_stays_uncertain_with_exact_pending_history"
            ),
            std::time::Duration::from_secs(60),
        ) else {
            return;
        };
        super::super::fifo_test_child::loading(&home);
        // Select by actual decoded+serialized size, never assume that a raw
        // HTTP byte multiplier bounds serde's normalized number spelling.
        let mut unsupported = None;
        for number in ["1e15", "1e14", "1e13"] {
            let values = std::iter::repeat_n(number, 180_000)
                .collect::<Vec<_>>()
                .join(",");
            let data = format!(r#"{{"id":"104","values":[{values}]}}"#);
            let parsed: Value = serde_json::from_str(&data).unwrap();
            let receipt = Receipt {
                message_id: "104".into(),
                receipt: parsed.as_object().unwrap().clone(),
            };
            if data.len() + 128 < 1_000_000
                && serde_json::to_vec(&receipt).unwrap().len()
                    > crate::relay::op_sender::http::MAX_ENCODED_RECEIPT_BYTES
            {
                unsupported = Some(data);
                break;
            }
        }
        let data = unsupported.expect(
            "normalizing-number fixture must exceed encoded receipt bound within actual HTTP cap",
        );
        let response_data = data.clone();
        let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/dm" => Some((201, format!(r#"{{"ok":true,"data":{response_data}}}"#))),
            "/v1/agent/sender-incarnation/outcome" => Some((
                200,
                format!(
                    r#"{{"ok":true,"data":{{"status":"accepted","message_id":"104","outcome":{response_data}}}}}"#
                ),
            )),
            _ => enrollment_answer(r),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let owner = states.lock("local-1").unwrap();
        let key = "unsupported-receipt-key";
        let prepared = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &dm(),
                key,
                &client,
                &owner,
            )
            .unwrap();
        let first = outbox.dispatch(prepared, &client);
        let file = outbox.path("local-1", key).unwrap();
        let retained = std::fs::read(&file).unwrap();
        let pending = outbox.load(&file).unwrap().unwrap();
        let first_posts = dm_requests(&seen).len();
        drop(owner);
        // Explicit operator opt-out selects exact outcome-only recovery; it
        // grants no repeat POST and cannot erase the admitted original witness.
        states.set_approved_ref("local-1", None).unwrap();
        let owner = states.lock("local-1").unwrap();
        let before = seen.lock().unwrap().len();
        let recovery = outbox
            .prepare_locked(
                &states,
                &keys,
                "local-1",
                "/v1/dm",
                &dm(),
                key,
                &client,
                &owner,
            )
            .and_then(|p| outbox.dispatch(p, &client));
        let calls = seen.lock().unwrap()[before..].to_vec();
        let final_bytes = std::fs::read(&file).unwrap();
        let still_tracked = outbox.has_entry("local-1", key);
        drop(owner);
        drop(seen);
        assert_eq!(first, Err(SendError::InDoubt));
        assert_eq!(recovery, Err(SendError::InDoubt));
        assert!(matches!(pending.status, Status::Pending));
        assert_eq!(pending.may_have_sent, Some(true));
        assert_eq!(pending.dispatch_revision, Some(1));
        assert!(still_tracked == Ok(true) && retained == final_bytes);
        assert_eq!(first_posts, 1);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path, "/v1/agent/sender-incarnation/outcome");
        super::super::fifo_test_child::complete(&home);
    }
}
