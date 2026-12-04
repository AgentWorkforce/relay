//! OP sender v3 enrollment, Core side: the per-actor state and the frozen
//! enroll / renew / retire operation (pins: op106-core-v3-enrollment-input-pins,
//! sha256 acfda73e…).
//!
//! - `approved_enrollment_ref` is a non-secret selector an operator supplies
//!   per actor from Control's approved enrollment. Core never mints or infers
//!   it. Without it, OP sending is unconfigured.
//! - Core mints `enrollment_request_id` and persists the whole operation tuple
//!   before the first network call. Every retry, after a restart or a lost
//!   response, reuses that tuple and, once signed, that exact request. It never
//!   mints a new id, changes key, ref or expected id, or adopts a newer epoch.
//! - The issued incarnation is stored only when the Engine's answer matches
//!   the challenge's workspace and actor and this request's key and ref.
//!
//! The transport is a trait so isolated tests use a fake Engine. Nothing
//! here is configured or called by the running core yet.

use super::{bounded, local_id, sync_dir, KeyStore, ProofError, SyncDir};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Enroll,
    Renew,
    Retire,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Operation::Enroll => "enroll",
            Operation::Renew => "renew",
            Operation::Retire => "retire",
        }
    }
}

/// The incarnation the Engine issued, as it returned it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incarnation {
    pub id: String,
    pub issued_at: String,
    /// The Engine's opaque workspace id and actor id, which every send signs.
    pub workspace_id: String,
    pub agent_id: String,
    pub approved_enrollment_ref: String,
    pub runtime_public_key: String,
    /// The Engine confirmed this incarnation retired (a `retire` answer).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retired: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    pub challenge_id: String,
    pub challenge: String,
    pub workspace_id: String,
    pub agent_id: String,
}

/// One explicit operation, frozen from before its first network call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub operation: Operation,
    pub enrollment_request_id: String,
    pub approved_enrollment_ref: String,
    pub runtime_public_key: String,
    pub expected_current_id: Option<String>,
    pub challenge: Option<Challenge>,
    pub signature: Option<String>,
    /// For `retire`: the Engine confirmed the retirement. The operation stays
    /// pending, signed request and all, until the runtime key's removal is
    /// durable; a retry then only finishes that cleanup.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retired: bool,
    /// The operation failed definitively (refused, mismatched, or its
    /// challenge expired): it can never complete, so an operator may
    /// abandon it. Never set after a lost or unavailable answer, whose
    /// request may already have succeeded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
}

/// An actor's OP sender state, saved beside its runtime key.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderState {
    /// Operator-supplied, per actor. Explicit null means unconfigured;
    /// omitting this persisted authority field is not an opt-out.
    #[serde(deserialize_with = "required_approval_ref")]
    pub approved_enrollment_ref: Option<String>,
    pub incarnation: Option<Incarnation>,
    pub pending: Option<Pending>,
    /// SHA-256 (hex) of the bearer the current incarnation was last enrolled
    /// or renewed with. relaygate binds an incarnation to that exact token,
    /// so a reissued Gate token must be renewed (same key, same incarnation)
    /// before it carries a protected send. Never the token itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_bearer_sha256: Option<String>,
}

// Unlike a bare Option field, deserialize_with requires field presence while
// preserving explicit null and the derived duplicate-field refusal.
fn required_approval_ref<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChallengeRequest {
    pub operation: Operation,
    pub enrollment_request_id: String,
    pub approved_enrollment_ref: String,
    pub runtime_public_key: String,
    pub expected_current_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EnrollRequest {
    #[serde(flatten)]
    pub request: ChallengeRequest,
    pub challenge_id: String,
    pub signature: String,
}

/// Why the Engine (or the way to it) did not answer with success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// Nothing is known to have reached the Engine, or no answer came:
    /// the same request may be retried as it is.
    Unavailable,
    /// The challenge expired before enrollment. Surfaced, never papered over.
    ChallengeExpired,
    /// The Engine refused. Only a fixed local category is kept; upstream
    /// error text never reaches Core's errors or logs.
    Refused(Refusal),
}

/// The documented refusals, mapped from the Engine's error codes. Anything
/// unknown or malformed is `Other`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Stale,
    Invalid,
    EnrollmentConflict,
    IdempotencyReused,
    OriginalUnavailable,
    /// 401: the bearer was not accepted (it may be renewed).
    Unauthorized,
    /// 403 without a documented code: forbidden, not a renewable bearer.
    Forbidden,
    /// Rate limited: nothing was accepted; the same request may be retried later.
    RateLimited,
    Other,
}

/// `POST /v1/agent/sender-incarnation/challenge` and `/enroll`, through
/// whichever authenticated path (direct or Gate) the actor uses.
pub trait EnrollmentTransport {
    fn challenge(&self, request: &ChallengeRequest) -> Result<Challenge, TransportError>;
    fn enroll(&self, request: &EnrollRequest) -> Result<Incarnation, TransportError>;
    /// SHA-256 (hex) of the bearer this transport authenticates with, when
    /// it has one: recorded as the incarnation's bound bearer.
    fn bearer_sha256(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum EnrollError {
    /// No operator-supplied approved enrollment ref for this actor.
    Unconfigured,
    /// Renew or retire with nothing enrolled, or enroll over a live one.
    NotApplicable,
    /// Pending work prevents this attempt. A different operation must finish
    /// first. A terminal enroll/renew (even of the same kind) requires explicit
    /// operator abandonment before a fresh request; it is never silently reset.
    /// Signed uncertain work and every retirement remain non-abandonable.
    OtherOperationPending(Operation),
    Transport(TransportError),
    /// The Engine's answer did not match this request: nothing was stored.
    Mismatch(&'static str),
    Proof(ProofError),
    State(&'static str),
    /// Explicit recovery replaced the state but could not settle its directory.
    /// The visible pending record may already be gone; inspect status first.
    RecoveryUncertain,
    /// Another call (in this or another process) is working on this actor.
    /// Nothing was read, minted or sent; try again later.
    Busy,
}

impl From<ProofError> for EnrollError {
    fn from(error: ProofError) -> EnrollError {
        EnrollError::Proof(error)
    }
}

/// Per-actor state files, beside the runtime keys.
#[derive(Clone)]
pub struct SenderStates {
    dir: PathBuf,
    sync: SyncDir,
}

// A successful flock must be explicitly released at this owner's boundary.
// Closing alone is insufficient when a concurrent fork/dup still references
// the same open file description (see diagnostics::LogLock). Construct this
// owner before any fallible post-lock initialization, including canonicalize.
struct OwnedActorFile(std::fs::File);

impl Drop for OwnedActorFile {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Exclusive ownership of one actor's OP sender state, held from the first
/// read through every network call to the final save. An OS file lock
/// (`flock`): released when its owner exits, so a dead owner never needs a
/// stale-lock takeover, and a live one is never stolen.
pub struct ActorLock {
    _file: std::sync::Arc<OwnedActorFile>,
    live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    actor: String,
    state_dir: PathBuf,
    namespace: std::sync::Arc<super::lock_namespace::Namespace>,
    dispatch: std::sync::Arc<DispatchGate>,
    lifecycle: std::sync::atomic::AtomicBool,
}

// Lifecycle transport/sync callbacks may reenter under the same physical
// guard. Unlike protected dispatch callbacks, lifecycle publication cannot
// overlap another lifecycle mutation, even on the same thread.
struct LifecycleLease<'a> {
    flag: &'a std::sync::atomic::AtomicBool,
    _dispatch: ActorDispatchLease,
}
impl Drop for LifecycleLease<'_> {
    fn drop(&mut self) {
        self.flag.store(false, std::sync::atomic::Ordering::Release);
    }
}
impl ActorLock {
    fn try_lifecycle(&self) -> Option<LifecycleLease<'_>> {
        // Share dispatch's nonwaiting thread ownership for the full lifecycle.
        // Another thread cannot retire authority while admitted HTTP can send;
        // same-thread callbacks may still change it and are revalidated later.
        let dispatch = self.dispatch.try_enter()?;
        self.lifecycle
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::Acquire,
                std::sync::atomic::Ordering::Relaxed,
            )
            .ok()
            .map(|_| LifecycleLease {
                flag: &self.lifecycle,
                _dispatch: dispatch,
            })
    }
}

// A proof does not retain the flock. Dispatch must acquire a live lease;
// dropping the original owner revokes future admission, while an admitted
// dispatch retains the actual file until its callbacks, HTTP and save finish.
#[derive(Clone)]
pub(super) struct ActorLockProof {
    file: std::sync::Weak<OwnedActorFile>,
    live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    actor: String,
    state_dir: PathBuf,
    namespace: std::sync::Arc<super::lock_namespace::Namespace>,
    dispatch: std::sync::Arc<DispatchGate>,
}
// The real OS lock stays owned across an admitted dispatch, even if a split
// caller drops its original guard in a callback or another thread.
pub(super) struct ActorLockLease {
    _file: std::sync::Arc<OwnedActorFile>,
    dispatch: std::sync::Arc<DispatchGate>,
}

// One physical actor owner can prepare several snapshots. Serialize their
// dispatches without blocking a thread or deadlocking a supported same-thread
// callback reentry. The journal reloads after callbacks before an outer POST.
#[derive(Default)]
struct DispatchGate(std::sync::Mutex<Option<(std::thread::ThreadId, usize)>>);

pub(super) struct ActorDispatchLease {
    gate: std::sync::Arc<DispatchGate>,
    thread: std::thread::ThreadId,
}
impl ActorLockLease {
    pub(super) fn try_dispatch(&self) -> Option<ActorDispatchLease> {
        self.dispatch.try_enter()
    }
}
impl DispatchGate {
    fn try_enter(self: &std::sync::Arc<Self>) -> Option<ActorDispatchLease> {
        let thread = std::thread::current().id();
        let mut held = match self.0.try_lock() {
            Ok(held) => held,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        match held.as_mut() {
            Some((owner, depth)) if *owner == thread => {
                *depth = depth.checked_add(1)?;
            }
            Some(_) => return None,
            None => *held = Some((thread, 1)),
        }
        Some(ActorDispatchLease {
            gate: self.clone(),
            thread,
        })
    }
}
impl Drop for ActorDispatchLease {
    fn drop(&mut self) {
        let mut held = self
            .gate
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((owner, depth)) = held.as_mut() {
            if *owner == self.thread {
                *depth -= 1;
                if *depth == 0 {
                    *held = None;
                }
            }
        }
    }
}

fn owns_actor_namespace(
    actor: &str,
    state_dir: &Path,
    namespace: &super::lock_namespace::Namespace,
    states: &SenderStates,
    agent: &str,
) -> bool {
    actor == agent
        && states.dir.canonicalize().is_ok_and(|dir| dir == state_dir)
        && states
            .dir
            .parent()
            .is_some_and(|private| namespace.matches(private))
}

impl ActorLockProof {
    pub(super) fn owns(&self, states: &SenderStates, agent: &str) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        self.live.load(Acquire)
            && self.file.strong_count() > 0
            && owns_actor_namespace(&self.actor, &self.state_dir, &self.namespace, states, agent)
            && self.live.load(Acquire)
    }

    pub(super) fn lease(&self, states: &SenderStates, agent: &str) -> Option<ActorLockLease> {
        if !self.owns(states, agent) {
            return None;
        }
        let file = self.file.upgrade()?;
        if !self.live.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        Some(ActorLockLease {
            _file: file,
            dispatch: self.dispatch.clone(),
        })
    }
}

impl Drop for ActorLock {
    fn drop(&mut self) {
        self.live.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl ActorLock {
    pub(super) fn proof(&self) -> ActorLockProof {
        ActorLockProof {
            file: std::sync::Arc::downgrade(&self._file),
            live: self.live.clone(),
            actor: self.actor.clone(),
            state_dir: self.state_dir.clone(),
            namespace: self.namespace.clone(),
            dispatch: self.dispatch.clone(),
        }
    }

    pub(crate) fn actor(&self) -> &str {
        &self.actor
    }

    pub(crate) fn owns(&self, states: &SenderStates, agent: &str) -> bool {
        self.live.load(std::sync::atomic::Ordering::Acquire)
            && owns_actor_namespace(&self.actor, &self.state_dir, &self.namespace, states, agent)
    }
}

/// Shared admission for ordinary sends. It cannot authorize enrollment,
/// key changes or protected dispatch, which require `ActorLock`.
pub struct SharedActorLock {
    _file: OwnedActorFile,
    actor: String,
    namespace: super::lock_namespace::Namespace,
}

impl SharedActorLock {
    // Read-only proof of the namespace actually protected at acquisition.
    // The captured file handles, not current path equality alone, bind it.
    pub(crate) fn owns_namespace(&self, private: &Path, agent: &str) -> bool {
        self.actor == agent && self.namespace.matches(private)
    }
}

// Supported sender state contains a bounded enrollment/incarnation tuple.
// This encoded availability bound also applies to restored/custom transport
// state; oversized state is unreadable, never implicit ordinary/opt-out mode.
const MAX_SENDER_STATE_BYTES: usize = 1024 * 1024;

fn encoded_sender_state(state: &SenderState) -> Result<Vec<u8>, EnrollError> {
    struct Bounded(Vec<u8>);
    impl std::io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_SENDER_STATE_BYTES.saturating_sub(self.0.len()) {
                return Err(std::io::Error::other(
                    "OP sender state exceeds encoded bound",
                ));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Bounded(Vec::new());
    serde_json::to_writer(&mut bytes, state)
        .map_err(|_| EnrollError::State("OP sender state could not be saved"))?;
    Ok(bytes.0)
}

// A pre-open stat cannot exclude replacement with a writerless FIFO. The
// actual opened descriptor must be nonblocking and regular before reading.
fn open_regular_state(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(
            "OP sender state is not a regular file",
        ));
    }
    Ok(file)
}

impl SenderStates {
    pub fn new(private_dir: &Path) -> SenderStates {
        SenderStates::with_sync(private_dir, sync_dir)
    }

    pub fn with_sync(private_dir: &Path, sync: SyncDir) -> SenderStates {
        SenderStates {
            dir: private_dir.join("op-sender-state"),
            sync,
        }
    }

    /// Takes the actor's lock without waiting: `Busy` while another call owns it.
    pub fn lock(&self, agent: &str) -> Result<ActorLock, EnrollError> {
        let file = self.lock_mode(agent, true)?;
        self.locked_actor(agent, file)
    }

    fn locked_actor(&self, agent: &str, file: OwnedActorFile) -> Result<ActorLock, EnrollError> {
        let state_dir = self
            .dir
            .canonicalize()
            .map_err(|_| EnrollError::State("OP sender lock directory could not be resolved"))?;
        let namespace = std::sync::Arc::new(self.lock_namespace(agent, &file.0)?);
        Ok(ActorLock {
            namespace,
            dispatch: std::sync::Arc::new(DispatchGate::default()),
            lifecycle: std::sync::atomic::AtomicBool::new(false),
            _file: std::sync::Arc::new(file),
            live: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            actor: agent.to_string(),
            state_dir,
        })
    }

    /// The actor's lock, shared: ordinary (unprotected) sends hold it so an
    /// operator's opt-in or a protected operation cannot interleave with
    /// them, while ordinary sends still run side by side. `Busy` while an
    /// exclusive owner holds it.
    pub fn lock_shared(&self, agent: &str) -> Result<SharedActorLock, EnrollError> {
        let file = self.lock_mode(agent, false)?;
        let namespace = self.lock_namespace(agent, &file.0)?;
        Ok(SharedActorLock {
            _file: file,
            actor: agent.to_string(),
            namespace,
        })
    }

    // Called only after the actual shared or exclusive flock is owned.
    // Failure still drops OwnedActorFile and explicitly releases that flock.
    fn lock_namespace(
        &self,
        agent: &str,
        held: &std::fs::File,
    ) -> Result<super::lock_namespace::Namespace, EnrollError> {
        let private = self.dir.parent().ok_or(EnrollError::State(
            "OP sender lock namespace is unavailable",
        ))?;
        let state_name = self.dir.file_name().ok_or(EnrollError::State(
            "OP sender lock namespace is unavailable",
        ))?;
        let relative = PathBuf::from(state_name).join(format!("{}.lock", local_id(agent)?));
        super::lock_namespace::Namespace::capture(private, relative, held)
            .map_err(|_| EnrollError::State(
                "OP sender lock namespace could not be verified; app-data storage must support stable physical file identities",
            ))
    }

    fn lock_mode(&self, agent: &str, exclusive: bool) -> Result<OwnedActorFile, EnrollError> {
        use fs2::FileExt;
        let path = self.dir.join(format!("{}.lock", local_id(agent)?));
        // A lock file needs no durability, only its directory: create it
        // private (never through a symlink) without a directory sync, so
        // platforms without one can still take locks for ordinary sends.
        super::plain_private_dir(&self.dir)
            .map_err(|_| EnrollError::State("OP sender state directory could not be secured"))?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|_| EnrollError::State("OP sender lock could not be opened"))?;
        if exclusive {
            FileExt::try_lock_exclusive(&file).map_err(|_error| {
                #[cfg(test)]
                eprintln!(
                    "[op-admit] phase=exclusive-lock kind={:?} errno={:?}",
                    _error.kind(),
                    _error.raw_os_error()
                );
                EnrollError::Busy
            })?;
        } else {
            FileExt::try_lock_shared(&file).map_err(|_error| {
                #[cfg(test)]
                eprintln!(
                    "[op-admit] phase=shared-lock kind={:?} errno={:?}",
                    _error.kind(),
                    _error.raw_os_error()
                );
                EnrollError::Busy
            })?;
        }
        Ok(OwnedActorFile(file))
    }

    fn path(&self, agent: &str) -> Result<PathBuf, EnrollError> {
        Ok(self.dir.join(format!("{}.json", local_id(agent)?)))
    }

    /// [`SenderStates::settle`] with the underlying I/O error kind kept.
    pub fn settle_io(&self) -> std::io::Result<()> {
        super::settle_dir(&self.dir, self.sync)
    }

    /// Makes whatever state entries are visible durable. A rename whose
    /// directory sync failed is still visible to the next reader in this
    /// process; settling first means no call ever acts on state a crash
    /// could still roll back.
    pub fn settle(&self) -> Result<(), EnrollError> {
        super::settle_dir(&self.dir, self.sync)
            .map_err(|_| EnrollError::State("OP sender state could not be made durable"))
    }

    pub fn load(&self, agent: &str) -> Result<SenderState, EnrollError> {
        let path = self.path(agent)?;
        let unreadable = || EnrollError::State("OP sender state is unreadable");
        // Only confirmed absence means ordinary mode. A present dangling
        // link, non-file, or failed open must never silently opt an actor out.
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SenderState::default());
            }
            Err(_) => return Err(unreadable()),
        };
        if !metadata.is_file() {
            return Err(unreadable());
        }
        let file = open_regular_state(&path).map_err(|_| unreadable())?;
        if file.metadata().map_err(|_| unreadable())?.len() > MAX_SENDER_STATE_BYTES as u64 {
            return Err(unreadable());
        }
        // The opened descriptor may grow after metadata. Never read or
        // allocate the entire damaged file before deciding it is oversized.
        let mut limited = std::io::Read::take(file, MAX_SENDER_STATE_BYTES as u64 + 1);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut limited, &mut bytes).map_err(|_| unreadable())?;
        if bytes.len() > MAX_SENDER_STATE_BYTES {
            return Err(unreadable());
        }
        serde_json::from_slice(&bytes).map_err(|_| unreadable())
    }

    /// Read-only status under the actor lock. Confirmed absence needs no
    /// directory settlement (ordinary mode works on platforms without it).
    /// Existing, linked or unreadable state never takes this absence path.
    pub(crate) fn status_locked(
        &self,
        agent: &str,
        owner: &ActorLock,
    ) -> Result<SenderState, EnrollError> {
        if !owner.owns(self, agent) {
            return Err(EnrollError::Unconfigured);
        }
        let state = match std::fs::symlink_metadata(self.path(agent)?) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(SenderState::default())
            }
            Err(_) => Err(EnrollError::State("OP sender state is unreadable")),
            Ok(_) => {
                self.settle()?;
                self.load(agent)
            }
        };
        // Settlement can run caller-supplied sync callbacks. Only the same
        // physical namespace protected by the held lock may supply status.
        if !owner.owns(self, agent) {
            return Err(EnrollError::Unconfigured);
        }
        state
    }

    /// Durably replaces the actor's state: write and fsync a temporary file,
    /// rename it over the state, then fsync the directory. Only after all of
    /// that succeeds may the caller go on to a network call.
    fn save(&self, agent: &str, state: &SenderState, owner: &ActorLock) -> Result<(), EnrollError> {
        if !owner.owns(self, agent) {
            return Err(EnrollError::Unconfigured);
        }
        let path = self.path(agent)?;
        let bytes = encoded_sender_state(state)?;
        let temp = path.with_extension(format!("tmp-{}", crate::relay::store::random_uuid()));
        super::write_private(&self.dir, &temp, &bytes, self.sync).map_err(|_| {
            let _ = std::fs::remove_file(&temp);
            EnrollError::State("OP sender state could not be saved")
        })?;
        // write_private runs caller-supplied directory sync callbacks. A
        // displaced actual actor lock cannot publish through the new path.
        if !owner.owns(self, agent) {
            let _ = std::fs::remove_file(&temp);
            return Err(EnrollError::Unconfigured);
        }
        std::fs::rename(&temp, &path).map_err(|_| {
            let _ = std::fs::remove_file(&temp);
            EnrollError::State("OP sender state could not be saved")
        })?;
        (self.sync)(&self.dir)
            .map_err(|_| EnrollError::State("OP sender state could not be made durable"))
    }

    /// The operator's explicit per-actor input. Refused while an operation
    /// that froze the previous ref is pending.
    pub fn set_approved_ref(
        &self,
        agent: &str,
        reference: Option<&str>,
    ) -> Result<(), EnrollError> {
        if let Some(reference) = reference {
            bounded(reference, "approved_enrollment_ref")?;
        }
        let owner = self.lock(agent)?;
        let mut state = self.load(agent)?;
        if let Some(pending) = &state.pending {
            return Err(EnrollError::OtherOperationPending(pending.operation));
        }
        state.approved_enrollment_ref = reference.map(str::to_string);
        self.save(agent, &state, &owner)
    }

    /// Operator recovery: drops a pending enroll or renew that failed
    /// definitively (marked terminal by `run`), or never reached its signed
    /// enrollment step, so a new operation can start. Nothing is sent.
    /// One whose signed enrollment answer was lost or unavailable may
    /// already have succeeded and is never dropped: only `run` resumes it.
    /// Neither is a pending retirement (the Engine may already have retired
    /// the incarnation). Returns the dropped operation, if any.
    pub fn abandon_pending(&self, agent: &str) -> Result<Option<Operation>, EnrollError> {
        let owner = self.lock(agent)?;
        self.abandon_pending_locked(agent, None, &owner)
    }

    pub(crate) fn abandon_pending_locked(
        &self,
        agent: &str,
        expected_request_id: Option<&str>,
        owner: &super::ActorLock,
    ) -> Result<Option<Operation>, EnrollError> {
        if !owner.owns(self, agent) {
            return Err(EnrollError::Unconfigured);
        }
        let _lifecycle = owner.try_lifecycle().ok_or(EnrollError::Busy)?;
        self.settle()?;
        let mut state = self.load(agent)?;
        match &state.pending {
            None => Ok(None),
            Some(pending)
                if expected_request_id.is_some_and(|id| id != pending.enrollment_request_id) =>
            {
                Err(EnrollError::Mismatch(
                    "the pending enrollment operation changed",
                ))
            }
            Some(pending)
                if pending.operation == Operation::Retire
                    || (!pending.terminal && pending.signature.is_some()) =>
            {
                Err(EnrollError::OtherOperationPending(pending.operation))
            }
            Some(pending) => {
                let operation = pending.operation;
                state.pending = None;
                self.save(agent, &state, owner)
                    .map_err(|error| match error {
                        // save reports this category only after the final rename;
                        // pre-replacement failures remain an unchanged StoreFailed.
                        EnrollError::State("OP sender state could not be made durable") => {
                            EnrollError::RecoveryUncertain
                        }
                        other => other,
                    })?;
                Ok(Some(operation))
            }
        }
    }
}

/// Runs (or resumes) `operation` for the Core-local actor `agent`.
///
/// Each step is saved before the network call it precedes, so a crash or a
/// lost answer resumes the same request. On any error the pending operation
/// stays as it was for a later retry; a definitive failure also marks it
/// terminal. A terminal enroll/renew is not retried implicitly: an operator
/// must explicitly abandon that exact record before a fresh operation starts.
/// Signed nonterminal uncertainty resumes the same frozen request. An operator
/// may also abandon before the signed enrollment was saved, when no enrollment
/// POST could have been dispatched.
pub fn run(
    states: &SenderStates,
    keys: &KeyStore,
    agent: &str,
    operation: Operation,
    transport: &dyn EnrollmentTransport,
) -> Result<Option<Incarnation>, EnrollError> {
    let owner = states.lock(agent)?;
    run_locked(states, keys, agent, operation, transport, &owner)
}

/// [`run`] for a caller already holding `agent`'s exclusive lock `owner`
/// (a protected send binding its bearer within its own admission).
pub fn run_locked(
    states: &SenderStates,
    keys: &KeyStore,
    agent: &str,
    operation: Operation,
    transport: &dyn EnrollmentTransport,
    owner: &ActorLock,
) -> Result<Option<Incarnation>, EnrollError> {
    if !owner.owns(states, agent) {
        return Err(EnrollError::Unconfigured);
    }
    let _lifecycle = owner.try_lifecycle().ok_or(EnrollError::Busy)?;
    // Settle prior visible writes before inspecting retry authority. Terminal
    // enroll/renew requires explicit abandonment before a fresh operation;
    // checking local key continuity cannot erase safe-abandonment evidence.
    states.settle()?;
    let state = states.load(agent)?;
    // A local renewal-key refusal is not a new transport attempt. Preserve
    // safe explicit abandonment of a definitively failed signed operation.
    if operation == Operation::Renew {
        if let Some(pending) = state
            .pending
            .as_ref()
            .filter(|p| p.operation == operation && p.terminal)
        {
            keys.settle()?;
            validate_pending_renewal_key(keys, agent, pending)?;
        }
    }
    let result = run_steps(states, keys, agent, operation, transport, owner);
    if result.as_ref().is_err_and(definitive) {
        // Best effort: an unmarked failure only means no abandonment.
        if let Ok(mut state) = states.load(agent) {
            if let Some(pending) = state.pending.as_mut().filter(|p| p.operation == operation) {
                pending.terminal = true;
                let _ = states.save(agent, &state, owner);
            }
        }
    }
    result
}

/// A failure the same request can never get past: the Engine refused it
/// with a documented code (relaygate's own 403 is
/// `sender_incarnation_invalid`), answered with a mismatch, or its
/// challenge expired. A lost or unavailable answer, a rate limit, a refused
/// bearer or an undocumented 403 (a proxy's, say) is not definitive: it says
/// nothing of an earlier attempt, which may already have completed.
fn definitive(error: &EnrollError) -> bool {
    match error {
        EnrollError::Mismatch(_) | EnrollError::Transport(TransportError::ChallengeExpired) => true,
        EnrollError::Transport(TransportError::Refused(refusal)) => matches!(
            refusal,
            Refusal::Stale
                | Refusal::Invalid
                | Refusal::EnrollmentConflict
                | Refusal::IdempotencyReused
                | Refusal::OriginalUnavailable
                | Refusal::Other
        ),
        _ => false,
    }
}

fn validate_pending_renewal_key(
    keys: &KeyStore,
    agent: &str,
    pending: &Pending,
) -> Result<(), EnrollError> {
    let key = keys
        .load(agent)?
        .ok_or(EnrollError::State("runtime key is missing"))?;
    if key.public_key() != pending.runtime_public_key {
        return Err(EnrollError::State(
            "runtime key changed under a pending operation",
        ));
    }
    Ok(())
}

fn run_steps(
    states: &SenderStates,
    keys: &KeyStore,
    agent: &str,
    operation: Operation,
    transport: &dyn EnrollmentTransport,
    owner: &ActorLock,
) -> Result<Option<Incarnation>, EnrollError> {
    // Before anything read here can lead to a network call: an earlier save
    // whose directory sync failed may be visible but not yet durable.
    states.settle()?;
    keys.settle()?;
    let mut state = states.load(agent)?;
    let mut pending = match state.pending.clone() {
        Some(pending) if pending.operation == operation => pending,
        Some(pending) => return Err(EnrollError::OtherOperationPending(pending.operation)),
        None => {
            let reference = state
                .approved_enrollment_ref
                .clone()
                .ok_or(EnrollError::Unconfigured)?;
            let current = state.incarnation.as_ref().map(|i| i.id.clone());
            let key = match (operation, &current) {
                (Operation::Enroll, None) => match keys.load(agent)? {
                    Some(key) => key,
                    None => keys.create(agent)?,
                },
                (Operation::Renew | Operation::Retire, Some(_)) => keys
                    .load(agent)?
                    .ok_or(EnrollError::State("runtime key is missing"))?,
                _ => return Err(EnrollError::NotApplicable),
            };
            let pending = Pending {
                operation,
                enrollment_request_id: crate::relay::store::random_uuid(),
                approved_enrollment_ref: reference,
                runtime_public_key: key.public_key(),
                expected_current_id: current,
                challenge: None,
                signature: None,
                retired: false,
                terminal: false,
            };
            state.pending = Some(pending.clone());
            states.save(agent, &state, owner)?;
            pending
        }
    };
    if pending.retired {
        // Retirement already confirmed: finish local cleanup, nothing remote.
        return finish_retirement(states, keys, agent, state, owner);
    }
    // A definitive enroll/renew refusal is explicitly abandonable. Do not
    // erase that fact in a retry transition whose final sync and compensating
    // restore can both fail before any HTTP. The operator must abandon this
    // exact terminal record first; signed NONterminal uncertainty still resumes
    // its frozen request below. Retirement is never abandonable and retains
    // its exact retry/local-completion path.
    if pending.terminal && matches!(operation, Operation::Enroll | Operation::Renew) {
        return Err(EnrollError::OtherOperationPending(operation));
    }
    // A saved signature does not authorize renewal with a different local key.
    // Confirm continuity before either challenge or enrollment transport.
    if operation == Operation::Renew {
        validate_pending_renewal_key(keys, agent, &pending)?;
    }
    let request = ChallengeRequest {
        operation,
        enrollment_request_id: pending.enrollment_request_id.clone(),
        approved_enrollment_ref: pending.approved_enrollment_ref.clone(),
        runtime_public_key: pending.runtime_public_key.clone(),
        expected_current_id: pending.expected_current_id.clone(),
    };
    if pending.challenge.is_none() {
        // Settlement/key callbacks may displace the actual flock namespace
        // without changing the saved lifecycle request or runtime key.
        if !owner.owns(states, agent) {
            return Err(EnrollError::Unconfigured);
        }
        let challenge = transport
            .challenge(&request)
            .map_err(EnrollError::Transport)?;
        for (value, field) in [
            (&challenge.challenge_id, "challenge_id"),
            (&challenge.challenge, "challenge"),
            (&challenge.workspace_id, "workspace_id"),
            (&challenge.agent_id, "agent_id"),
        ] {
            bounded(value, field)?;
        }
        pending.challenge = Some(challenge);
        state.pending = Some(pending.clone());
        states.save(agent, &state, owner)?;
    }
    let challenge = pending.challenge.clone().expect("set above");
    if pending.signature.is_none() {
        let key = keys
            .load(agent)?
            .ok_or(EnrollError::State("runtime key is missing"))?;
        if key.public_key() != pending.runtime_public_key {
            return Err(EnrollError::State(
                "runtime key changed under a pending operation",
            ));
        }
        let signature = key.sign_enrollment(
            operation.as_str(),
            &challenge.workspace_id,
            &challenge.agent_id,
            &pending.enrollment_request_id,
            &pending.approved_enrollment_ref,
            pending.expected_current_id.as_deref(),
            &challenge.challenge_id,
            &challenge.challenge,
        )?;
        pending.signature = Some(signature);
        state.pending = Some(pending.clone());
        states.save(agent, &state, owner)?;
    }
    // Signed retries skip both saves above, so those saves' ownership
    // checks cannot serve as the final transport fence.
    if !owner.owns(states, agent) {
        return Err(EnrollError::Unconfigured);
    }
    let issued = transport
        .enroll(&EnrollRequest {
            request,
            challenge_id: challenge.challenge_id.clone(),
            signature: pending.signature.clone().expect("set above"),
        })
        .map_err(EnrollError::Transport)?;
    if issued.workspace_id != challenge.workspace_id || issued.agent_id != challenge.agent_id {
        return Err(EnrollError::Mismatch("workspace or actor"));
    }
    if issued.runtime_public_key != pending.runtime_public_key
        || issued.approved_enrollment_ref != pending.approved_enrollment_ref
    {
        return Err(EnrollError::Mismatch("key or approved enrollment"));
    }
    bounded(&issued.id, "incarnation_id")?;
    if operation == Operation::Renew && Some(&issued.id) != pending.expected_current_id.as_ref() {
        // Renewal preserves the incarnation; a different one is not adopted.
        return Err(EnrollError::Mismatch("renewal changed the incarnation"));
    }
    if operation == Operation::Retire
        && (!issued.retired || Some(&issued.id) != pending.expected_current_id.as_ref())
    {
        // Only an explicit retirement of exactly this incarnation is confirmed.
        return Err(EnrollError::Mismatch("retirement not confirmed"));
    }
    if operation != Operation::Retire && issued.retired {
        return Err(EnrollError::Mismatch(
            "an issued incarnation is already retired",
        ));
    }
    if operation == Operation::Retire {
        // Record the confirmed retirement before touching the key, so neither
        // a failed unlink nor a crash forgets it.
        pending.retired = true;
        state.pending = Some(pending);
        states.save(agent, &state, owner)?;
        return finish_retirement(states, keys, agent, state, owner);
    }
    state.pending = None;
    state.incarnation = Some(issued.clone());
    state.bound_bearer_sha256 = transport.bearer_sha256();
    states.save(agent, &state, owner)?;
    Ok(Some(issued))
}

/// Removes the retired runtime key durably, then commits the cleared state.
/// Safe to repeat: a key already gone is still synced, and the confirmed
/// pending retirement stays until the final save succeeds.
fn finish_retirement(
    states: &SenderStates,
    keys: &KeyStore,
    agent: &str,
    mut state: SenderState,
    owner: &ActorLock,
) -> Result<Option<Incarnation>, EnrollError> {
    keys.remove(agent)?;
    state.pending = None;
    state.incarnation = None;
    state.bound_bearer_sha256 = None;
    states.save(agent, &state, owner)?;
    Ok(None)
}

// Protected-mode tests need real directory sync, which protected mode
// requires and which is Unsupported off Unix (where protected mode is
// refused instead: see `op_sender::tests` and the injected `test_sync`
// cases). They are compiled and run on Unix only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A fake Engine: issues `si_<n>`, echoes the request's key and ref, and
    /// can be told to fail a step once.
    #[derive(Default)]
    struct FakeEngine {
        challenges: RefCell<Vec<ChallengeRequest>>,
        enrolls: RefCell<Vec<EnrollRequest>>,
        fail_challenge: RefCell<Option<TransportError>>,
        fail_enroll: RefCell<Option<TransportError>>,
        lie: RefCell<Option<&'static str>>,
        /// Runs while the first call is paused inside its challenge.
        during_challenge: RefCell<Option<Box<dyn Fn()>>>,
        /// Runs when enroll is answered, before Core acts on the answer.
        during_enroll: RefCell<Option<Box<dyn Fn()>>>,
    }

    impl EnrollmentTransport for FakeEngine {
        fn challenge(&self, request: &ChallengeRequest) -> Result<Challenge, TransportError> {
            self.challenges.borrow_mut().push(request.clone());
            if let Some(hook) = self.during_challenge.borrow_mut().take() {
                hook();
            }
            if let Some(error) = self.fail_challenge.borrow_mut().take() {
                return Err(error);
            }
            let n = self.challenges.borrow().len();
            Ok(Challenge {
                challenge_id: format!("ch-{n}"),
                challenge: format!("nonce{n}"),
                workspace_id: "rw_test".into(),
                agent_id: "300000000000000001".into(),
            })
        }

        fn enroll(&self, request: &EnrollRequest) -> Result<Incarnation, TransportError> {
            self.enrolls.borrow_mut().push(request.clone());
            if let Some(hook) = self.during_enroll.borrow_mut().take() {
                hook();
            }
            if let Some(error) = self.fail_enroll.borrow_mut().take() {
                return Err(error);
            }
            let id = match request.request.operation {
                Operation::Enroll => format!("si_{}", self.enrolls.borrow().len()),
                _ => request.request.expected_current_id.clone().unwrap(),
            };
            let mut issued = Incarnation {
                id,
                issued_at: "2026-12-01T09:00:00.000Z".into(),
                workspace_id: "rw_test".into(),
                agent_id: "300000000000000001".into(),
                approved_enrollment_ref: request.request.approved_enrollment_ref.clone(),
                runtime_public_key: request.request.runtime_public_key.clone(),
                retired: request.request.operation == Operation::Retire,
            };
            match *self.lie.borrow() {
                Some("actor") => issued.agent_id = "300000000000000009".into(),
                Some("key") => issued.runtime_public_key = "other".into(),
                Some("renew") => issued.id = "si_newer".into(),
                _ => {}
            }
            Ok(issued)
        }
    }

    fn setup() -> (tempfile::TempDir, SenderStates, KeyStore) {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::new(folder.path());
        let keys = KeyStore::new(folder.path());
        (folder, states, keys)
    }

    const AGENT: &str = "gate-local-1";

    #[test]
    fn releasing_one_shared_open_preserves_an_independent_shared_owner() {
        let (_folder, states, _keys) = setup();
        let first = states.lock_shared(AGENT).unwrap();
        let first_alias = first._file.0.try_clone().unwrap();
        let independent = states.lock_shared(AGENT).unwrap();
        assert!(matches!(states.lock(AGENT), Err(EnrollError::Busy)));
        drop(first);
        assert!(first_alias.metadata().unwrap().is_file());
        assert!(
            matches!(states.lock(AGENT), Err(EnrollError::Busy)),
            "unlocking one open description must not release an independent shared owner"
        );
        drop(first_alias);
        assert!(
            matches!(states.lock(AGENT), Err(EnrollError::Busy)),
            "closing an old alias must not affect independent ownership"
        );
        drop(independent);
        assert!(states.lock(AGENT).is_ok());
    }

    // try_clone retains exactly the open-file-description reference relevant
    // to an inherited fork descriptor without introducing an unsafe fork in
    // the parallel Rust test process. These are real nonblocking OS locks.
    #[test]
    fn a_released_shared_owner_does_not_block_protected_admission_through_a_retained_descriptor() {
        let (folder, states, _keys) = setup();
        states
            .set_approved_ref(AGENT, Some("approved-original"))
            .unwrap();
        let shared = states.lock_shared(AGENT).unwrap();
        let inherited_description = shared._file.0.try_clone().unwrap();
        assert!(
            matches!(states.lock(AGENT), Err(EnrollError::Busy)),
            "live shared ownership still blocks exclusive admission"
        );
        drop(shared);
        assert!(
            inherited_description.metadata().unwrap().is_file(),
            "the descriptor alias is still open"
        );
        let admission = super::super::hook::admit(folder.path(), AGENT, Some("released-shared"))
            .expect("the actual protected shared-to-exclusive admission no longer belongs to the released owner");
        assert_eq!(admission.mode, super::super::hook::Mode::Protected);
        assert!(
            matches!(states.lock_shared(AGENT), Err(EnrollError::Busy)),
            "the new actual admission holds exclusive ownership"
        );
        drop(inherited_description);
        assert!(
            matches!(states.lock_shared(AGENT), Err(EnrollError::Busy)),
            "closing the old alias cannot unlock a new independent admission"
        );
        drop(admission);
        assert!(states.lock_shared(AGENT).is_ok());
    }

    #[test]
    fn a_released_exclusive_owner_does_not_remain_locked_by_its_retained_descriptor() {
        let (_folder, states, _keys) = setup();
        let owner = states.lock(AGENT).unwrap();
        let inherited_description = owner._file.0.try_clone().unwrap();
        assert!(matches!(states.lock_shared(AGENT), Err(EnrollError::Busy)));
        assert!(matches!(states.lock(AGENT), Err(EnrollError::Busy)));
        drop(owner);
        assert!(inherited_description.metadata().unwrap().is_file());
        let next = states
            .lock(AGENT)
            .expect("released exclusive owner cannot outlive its guard through a descriptor alias");
        assert!(matches!(states.lock_shared(AGENT), Err(EnrollError::Busy)));
        drop(inherited_description);
        assert!(
            matches!(states.lock_shared(AGENT), Err(EnrollError::Busy)),
            "old alias close must preserve the next owner's exclusion"
        );
        drop(next);
        assert!(states.lock_shared(AGENT).is_ok());
    }

    #[test]
    fn failed_post_lock_initialization_releases_the_actual_file_with_a_retained_descriptor() {
        let (folder, states, _keys) = setup();
        let locked = states.lock_mode(AGENT, true).unwrap();
        let inherited_description = locked.0.try_clone().unwrap();
        // Model the actual fallible canonicalize after successful flock: its
        // original path disappears, while the same locked inode remains open.
        let moved = folder.path().join("moved-actor-state");
        std::fs::rename(&states.dir, &moved).unwrap();
        let same_inode = SenderStates {
            dir: moved,
            sync: sync_dir,
        };
        assert!(matches!(same_inode.lock(AGENT), Err(EnrollError::Busy)));
        assert!(matches!(
            states.locked_actor(AGENT, locked),
            Err(EnrollError::State(_))
        ));
        assert!(inherited_description.metadata().unwrap().is_file());
        let next = same_inode
            .lock(AGENT)
            .expect("the canonicalize error dropped its owned flock before returning");
        drop(inherited_description);
        assert!(matches!(
            same_inode.lock_shared(AGENT),
            Err(EnrollError::Busy)
        ));
        drop(next);
        // Shared admission captures the production op-sender-state namespace.
        // Restore that directory name after testing the moved inode; the
        // hand-built same_inode path is valid only for the raw actor lock.
        std::fs::rename(&same_inode.dir, &states.dir).unwrap();
        let shared = states.lock_shared(AGENT).unwrap();
        assert!(shared.owns_namespace(folder.path(), AGENT));
    }

    #[test]
    fn only_absent_sender_state_means_default_and_present_corruption_never_opts_out() {
        let (_folder, states, _keys) = setup();
        assert_eq!(states.load(AGENT).unwrap(), SenderState::default());
        states
            .set_approved_ref(AGENT, Some("approved-original"))
            .unwrap();
        let expected = states.load(AGENT).unwrap();
        let path = states.path(AGENT).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            expected.approved_enrollment_ref.as_deref(),
            Some("approved-original")
        );
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(path.with_extension("missing-target"), &path).unwrap();
        assert!(matches!(states.load(AGENT), Err(EnrollError::State(_))));
        assert!(
            states.set_approved_ref(AGENT, None).is_err(),
            "a link is not explicit opt-out"
        );
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(states.load(AGENT), Err(EnrollError::State(_))));
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"not JSON").unwrap();
        assert!(matches!(states.load(AGENT), Err(EnrollError::State(_))));
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            states.load(AGENT).unwrap(),
            expected,
            "regular state remains usable"
        );
    }

    #[test]
    fn an_operator_can_clear_an_unsigned_challenge_failure_but_not_a_sent_enrollment() {
        use super::super::http::tests::{enrollment_answer, fake_engine};
        for challenge_fails in [true, false] {
            let (_folder, states, keys) = setup();
            states
                .set_approved_ref(AGENT, Some("enrollment-test"))
                .unwrap();
            let (url, seen) = fake_engine(Box::new(move |r| {
                if (challenge_fails && r.path.ends_with("/challenge"))
                    || (!challenge_fails && r.path.ends_with("/enroll"))
                {
                    return Some((400, r#"{"ok":false,"error":{"code":"invalid_request","message":"undocumented"}}"#.into()));
                }
                enrollment_answer(r)
            }));
            let client = super::super::http::Client::loopback_for_tests(&url, "at_test");
            assert!(matches!(
                run(&states, &keys, AGENT, Operation::Enroll, &client),
                Err(EnrollError::Transport(TransportError::Unavailable))
            ));
            let pending = states.load(AGENT).unwrap().pending.unwrap();
            assert_eq!(pending.signature.is_none(), challenge_fails);
            assert!(!pending.terminal);
            let enroll_posts = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.path.ends_with("/enroll"))
                .count();
            assert_eq!(enroll_posts, usize::from(!challenge_fails));
            if challenge_fails {
                assert_eq!(states.abandon_pending(AGENT), Ok(Some(Operation::Enroll)));
                assert_eq!(
                    states
                        .load(AGENT)
                        .unwrap()
                        .approved_enrollment_ref
                        .as_deref(),
                    Some("enrollment-test"),
                    "abandon never silently opts out"
                );
                states.set_approved_ref(AGENT, None).unwrap();
            } else {
                assert_eq!(
                    states.abandon_pending(AGENT),
                    Err(EnrollError::OtherOperationPending(Operation::Enroll))
                );
                assert_eq!(
                    states.set_approved_ref(AGENT, None),
                    Err(EnrollError::OtherOperationPending(Operation::Enroll))
                );
            }
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.path.ends_with("/enroll"))
                    .count(),
                enroll_posts,
                "operator recovery sends nothing"
            );
        }
    }

    #[test]
    fn without_an_operator_ref_enrollment_is_unconfigured_and_calls_nothing() {
        let (_f, states, keys) = setup();
        let engine = FakeEngine::default();
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Enroll, &engine),
            Err(EnrollError::Unconfigured)
        );
        assert!(engine.challenges.borrow().is_empty());
        assert!(keys.load(AGENT).unwrap().is_none());
    }

    #[test]
    fn n39_lifecycle_callbacks_cannot_overlap_or_abandon_the_same_owner_but_sequential_calls_work()
    {
        use std::rc::Rc;
        use std::sync::Arc;
        let (_folder, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let states = Arc::new(states);
        let keys = Arc::new(keys);
        let owner = Arc::new(states.lock(AGENT).unwrap());
        let original = run_locked(
            &states,
            &keys,
            AGENT,
            Operation::Enroll,
            &FakeEngine::default(),
            &owner,
        )
        .unwrap()
        .unwrap();
        let original_key = keys.load(AGENT).unwrap().unwrap().public_key();
        let nested_engine = Rc::new(FakeEngine::default());
        let observations = Rc::new(RefCell::new(None));
        let outer = FakeEngine::default();
        *outer.during_enroll.borrow_mut() = Some(Box::new({
            let states = states.clone();
            let keys = keys.clone();
            let owner = owner.clone();
            let nested = nested_engine.clone();
            let observations = observations.clone();
            move || {
                let before = states.load(AGENT).unwrap();
                let renewal = run_locked(&states, &keys, AGENT, Operation::Renew, &*nested, &owner);
                let retirement =
                    run_locked(&states, &keys, AGENT, Operation::Retire, &*nested, &owner);
                let abandon = states.abandon_pending_locked(AGENT, None, &owner);
                let cross_thread_refused = std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            matches!(
                                run_locked(
                                    &states,
                                    &keys,
                                    AGENT,
                                    Operation::Renew,
                                    &FakeEngine::default(),
                                    &owner
                                ),
                                Err(EnrollError::Busy)
                            )
                        })
                        .join()
                });
                let after = states.load(AGENT).unwrap();
                *observations.borrow_mut() = Some((
                    before,
                    after,
                    renewal,
                    retirement,
                    abandon,
                    cross_thread_refused,
                ));
            }
        }));
        let renewed = run_locked(&states, &keys, AGENT, Operation::Renew, &outer, &owner);
        let after_renew = states.load(AGENT).unwrap();
        let after_key = keys.load(AGENT).unwrap().unwrap().public_key();
        let retirement = run_locked(
            &states,
            &keys,
            AGENT,
            Operation::Retire,
            &FakeEngine::default(),
            &owner,
        );
        let retired = states.load(AGENT).unwrap();
        let retired_key = keys.load(AGENT).unwrap();
        let reenrolled = run_locked(
            &states,
            &keys,
            AGENT,
            Operation::Enroll,
            &FakeEngine::default(),
            &owner,
        );
        let (before, after, nested_renew, nested_retire, abandon, cross_thread) = observations
            .borrow_mut()
            .take()
            .expect("actual signed renewal callback ran");
        assert!(before
            .pending
            .as_ref()
            .is_some_and(|p| p.operation == Operation::Renew && p.signature.is_some()));
        assert_eq!(
            before, after,
            "nested lifecycle calls cannot publish or abandon any pending field"
        );
        assert_eq!(nested_renew, Err(EnrollError::Busy));
        assert_eq!(nested_retire, Err(EnrollError::Busy));
        assert_eq!(abandon, Err(EnrollError::Busy));
        assert!(cross_thread.unwrap());
        assert!(
            nested_engine.challenges.borrow().is_empty()
                && nested_engine.enrolls.borrow().is_empty()
        );
        assert_eq!(renewed, Ok(Some(original.clone())));
        assert_eq!(after_renew.incarnation, Some(original));
        assert!(after_renew.pending.is_none());
        assert_eq!(after_key, original_key);
        assert_eq!(retirement, Ok(None));
        assert!(
            retired.incarnation.is_none() && retired.pending.is_none() && retired_key.is_none()
        );
        assert!(
            matches!(reenrolled, Ok(Some(_))),
            "same guard permits later sequential lifecycle work"
        );
    }

    #[test]
    fn n39_lifecycle_callback_unwind_releases_only_the_in_memory_owner_and_retries_the_exact_pending_request(
    ) {
        let (_folder, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let owner = states.lock(AGENT).unwrap();
        run_locked(
            &states,
            &keys,
            AGENT,
            Operation::Enroll,
            &FakeEngine::default(),
            &owner,
        )
        .unwrap();
        let key = keys.load(AGENT).unwrap().unwrap().public_key();
        let engine = FakeEngine::default();
        *engine.during_enroll.borrow_mut() =
            Some(Box::new(|| panic!("controlled lifecycle callback unwind")));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_locked(&states, &keys, AGENT, Operation::Renew, &engine, &owner)
        }))
        .is_err();
        let pending = states.load(AGENT).unwrap().pending.unwrap();
        let retry = run_locked(&states, &keys, AGENT, Operation::Renew, &engine, &owner);
        let saved = states.load(AGENT).unwrap();
        let same_key = keys.load(AGENT).unwrap().unwrap().public_key() == key;
        assert!(unwound && pending.signature.is_some() && !pending.terminal);
        assert!(retry.is_ok() && saved.pending.is_none() && same_key);
        let sent = engine.enrolls.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0], sent[1],
            "unwind does not invent a fresh signed lifecycle request"
        );
        assert_eq!(
            sent[0].request.enrollment_request_id,
            pending.enrollment_request_id
        );
    }

    #[test]
    fn enroll_signs_the_challenge_and_stores_the_matching_incarnation() {
        let (_f, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        let issued = run(&states, &keys, AGENT, Operation::Enroll, &engine)
            .unwrap()
            .unwrap();
        assert_eq!(issued.id, "si_1");
        let key = keys.load(AGENT).unwrap().unwrap();
        let sent = &engine.enrolls.borrow()[0];
        assert_eq!(sent.request.runtime_public_key, key.public_key());
        assert_eq!(sent.request.expected_current_id, None);
        // The signature is over the challenge's Engine workspace and actor.
        let expected = key
            .sign_enrollment(
                "enroll",
                "rw_test",
                "300000000000000001",
                &sent.request.enrollment_request_id,
                "enrollment-test",
                None,
                "ch-1",
                "nonce1",
            )
            .unwrap();
        assert_eq!(sent.signature, expected);
        let state = states.load(AGENT).unwrap();
        assert_eq!(state.incarnation, Some(issued));
        assert_eq!(state.pending, None);
    }

    #[test]
    fn a_lost_answer_resumes_the_same_frozen_request_after_a_restart() {
        let (folder, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Unavailable);
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Enroll, &engine),
            Err(EnrollError::Transport(TransportError::Unavailable))
        );
        let frozen = states.load(AGENT).unwrap().pending.unwrap();
        assert!(frozen.challenge.is_some() && frozen.signature.is_some());
        // A restart: fresh handles on the same directory.
        let states = SenderStates::new(folder.path());
        let keys = KeyStore::new(folder.path());
        // The operator cannot swap the ref under the pending operation.
        assert_eq!(
            states.set_approved_ref(AGENT, Some("other")),
            Err(EnrollError::OtherOperationPending(Operation::Enroll))
        );
        run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
        let enrolls = engine.enrolls.borrow();
        assert_eq!(enrolls.len(), 2);
        assert_eq!(
            enrolls[0], enrolls[1],
            "the retry is the exact original request"
        );
        assert_eq!(
            engine.challenges.borrow().len(),
            1,
            "no new challenge or request id"
        );
    }

    #[test]
    fn a_failed_challenge_keeps_the_frozen_tuple_and_an_expired_one_is_surfaced() {
        let (_f, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        *engine.fail_challenge.borrow_mut() = Some(TransportError::Unavailable);
        assert!(run(&states, &keys, AGENT, Operation::Enroll, &engine).is_err());
        let first = states.load(AGENT).unwrap().pending.unwrap();
        *engine.fail_enroll.borrow_mut() = Some(TransportError::ChallengeExpired);
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Enroll, &engine),
            Err(EnrollError::Transport(TransportError::ChallengeExpired))
        );
        let challenges = engine.challenges.borrow();
        assert_eq!(
            challenges[0].enrollment_request_id,
            challenges[1].enrollment_request_id
        );
        let still = states.load(AGENT).unwrap().pending.unwrap();
        assert_eq!(still.enrollment_request_id, first.enrollment_request_id);
        assert_eq!(states.load(AGENT).unwrap().incarnation, None);
    }

    #[test]
    fn a_mismatched_answer_is_never_stored() {
        for lie in ["actor", "key"] {
            let (_f, states, keys) = setup();
            states
                .set_approved_ref(AGENT, Some("enrollment-test"))
                .unwrap();
            let engine = FakeEngine::default();
            *engine.lie.borrow_mut() = Some(lie);
            assert!(matches!(
                run(&states, &keys, AGENT, Operation::Enroll, &engine),
                Err(EnrollError::Mismatch(_))
            ));
            assert_eq!(states.load(AGENT).unwrap().incarnation, None, "{lie}");
        }
    }

    #[test]
    fn renewal_keeps_key_and_incarnation_and_retire_drops_both() {
        let (_f, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Renew, &engine),
            Err(EnrollError::NotApplicable)
        );
        let issued = run(&states, &keys, AGENT, Operation::Enroll, &engine)
            .unwrap()
            .unwrap();
        let key = keys.load(AGENT).unwrap().unwrap().public_key();
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Enroll, &engine),
            Err(EnrollError::NotApplicable),
            "a live incarnation is never replaced by a fresh enroll"
        );
        let renewed = run(&states, &keys, AGENT, Operation::Renew, &engine)
            .unwrap()
            .unwrap();
        assert_eq!(renewed.id, issued.id);
        assert_eq!(keys.load(AGENT).unwrap().unwrap().public_key(), key);
        assert_eq!(
            engine
                .enrolls
                .borrow()
                .last()
                .unwrap()
                .request
                .expected_current_id
                .as_deref(),
            Some(issued.id.as_str())
        );
        // A renewal answering a different incarnation is not adopted.
        *engine.lie.borrow_mut() = Some("renew");
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Renew, &engine),
            Err(EnrollError::Mismatch("renewal changed the incarnation"))
        );
        assert_eq!(
            states.load(AGENT).unwrap().incarnation.unwrap().id,
            issued.id
        );
        *engine.lie.borrow_mut() = None;
        // A definitive mismatch is terminal even when the next answer would
        // be valid: only explicit abandonment authorizes a fresh renewal.
        let terminal = states.load(AGENT).unwrap();
        let failed_request_id = terminal
            .pending
            .as_ref()
            .filter(|pending| pending.terminal && pending.signature.is_some())
            .unwrap()
            .enrollment_request_id
            .clone();
        let calls = (
            engine.challenges.borrow().len(),
            engine.enrolls.borrow().len(),
        );
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Renew, &engine),
            Err(EnrollError::OtherOperationPending(Operation::Renew))
        );
        assert_eq!(states.load(AGENT).unwrap(), terminal);
        assert_eq!(keys.load(AGENT).unwrap().unwrap().public_key(), key);
        assert_eq!(states.abandon_pending(AGENT), Ok(Some(Operation::Renew)));
        let abandoned = states.load(AGENT).unwrap();
        assert_eq!(abandoned.pending, None);
        assert_eq!(abandoned.incarnation, terminal.incarnation);
        assert_eq!(
            abandoned.approved_enrollment_ref,
            terminal.approved_enrollment_ref
        );
        assert_eq!(keys.load(AGENT).unwrap().unwrap().public_key(), key);
        assert_eq!(
            (
                engine.challenges.borrow().len(),
                engine.enrolls.borrow().len()
            ),
            calls,
            "blocked terminal retry and explicit abandon perform no transport"
        );
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Renew, &engine)
                .unwrap()
                .unwrap()
                .id,
            issued.id
        );
        assert_eq!(keys.load(AGENT).unwrap().unwrap().public_key(), key);
        assert_ne!(
            engine
                .enrolls
                .borrow()
                .last()
                .unwrap()
                .request
                .enrollment_request_id,
            failed_request_id,
            "explicit abandonment starts a fresh request rather than resetting the terminal tuple"
        );
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Retire, &engine),
            Ok(None)
        );
        assert_eq!(states.load(AGENT).unwrap().incarnation, None);
        assert!(
            keys.load(AGENT).unwrap().is_none(),
            "retire drops the runtime key"
        );
    }

    thread_local! {
        static FAIL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Directory syncs still allowed before `FAIL_SYNC` takes effect.
        static SYNCS_BEFORE_FAILING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        /// Fails syncs of exactly this directory name, whatever `FAIL_SYNC` says.
        static FAIL_DIR: RefCell<Option<&'static str>> = const { RefCell::new(None) };
    }

    fn flaky_sync(dir: &Path) -> std::io::Result<()> {
        let named = FAIL_DIR.with(|f| *f.borrow());
        if let Some(name) = named {
            if dir.file_name().is_some_and(|n| n == name) {
                return Err(std::io::Error::other("injected directory sync failure"));
            }
        }
        if FAIL_SYNC.with(std::cell::Cell::get) {
            let allowed = SYNCS_BEFORE_FAILING.with(std::cell::Cell::get);
            if allowed == 0 {
                return Err(std::io::Error::other("injected directory sync failure"));
            }
            SYNCS_BEFORE_FAILING.with(|n| n.set(allowed - 1));
        }
        crate::relay::op_sender::sync_dir(dir)
    }

    #[test]
    fn a_failed_directory_sync_stops_before_any_network_call() {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(folder.path(), flaky_sync);
        let keys = KeyStore::with_sync(folder.path(), flaky_sync);
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        FAIL_SYNC.with(|f| f.set(true));
        // The first key's directory entry, then the pending state's rename:
        // neither durability failure may reach the Engine.
        assert!(matches!(
            run(&states, &keys, AGENT, Operation::Enroll, &engine),
            Err(EnrollError::Proof(_) | EnrollError::State(_))
        ));
        assert!(engine.challenges.borrow().is_empty());
        FAIL_SYNC.with(|f| f.set(false));
        run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
        // A failure after the challenge is saved stops before enroll.
        let folder2 = tempfile::tempdir().unwrap();
        let states2 = SenderStates::with_sync(folder2.path(), flaky_sync);
        let keys2b = KeyStore::with_sync(folder2.path(), flaky_sync);
        states2
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine2 = FakeEngine::default();
        *engine2.during_challenge.borrow_mut() = Some(Box::new(|| FAIL_SYNC.with(|f| f.set(true))));
        assert!(run(&states2, &keys2b, AGENT, Operation::Enroll, &engine2).is_err());
        FAIL_SYNC.with(|f| f.set(false));
        assert!(
            engine2.enrolls.borrow().is_empty(),
            "no enroll after an unsynced challenge save"
        );
        // Once storage is healthy the same request id resumes.
        let first_id = engine2.challenges.borrow()[0].enrollment_request_id.clone();
        run(&states2, &keys2b, AGENT, Operation::Enroll, &engine2).unwrap();
        assert!(engine2
            .challenges
            .borrow()
            .iter()
            .all(|c| c.enrollment_request_id == first_id));
    }

    #[test]
    fn a_retry_never_acts_on_a_rename_whose_directory_sync_failed() {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(folder.path(), flaky_sync);
        let keys = KeyStore::with_sync(folder.path(), flaky_sync);
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        // Each state save makes three directory syncs: the private dir's
        // parent, the temp file's dir, and the dir after the rename. The
        // challenge save completes (3), the signature save syncs parent and
        // temp (2 more) and renames, then the sync after that rename fails:
        // the signed request is visible but not durable, and nothing was sent.
        *engine.during_challenge.borrow_mut() = Some(Box::new(|| {
            SYNCS_BEFORE_FAILING.with(|n| n.set(5));
            FAIL_SYNC.with(|f| f.set(true));
        }));
        assert!(run(&states, &keys, AGENT, Operation::Enroll, &engine).is_err());
        let pending = states.load(AGENT).unwrap().pending.unwrap();
        assert!(pending.signature.is_some());
        assert!(engine.enrolls.borrow().is_empty());
        // Retry with only the state directory's sync still failing (the lock
        // and its parent sync succeed): the visible signed request must be
        // settled before use, so it must not enroll.
        FAIL_SYNC.with(|f| f.set(false));
        FAIL_DIR.with(|f| *f.borrow_mut() = Some("op-sender-state"));
        assert!(matches!(
            run(&states, &keys, AGENT, Operation::Enroll, &engine),
            Err(EnrollError::State(_))
        ));
        assert!(engine.enrolls.borrow().is_empty());
        assert_eq!(engine.challenges.borrow().len(), 1);
        FAIL_DIR.with(|f| *f.borrow_mut() = None);
        // Healthy again: settles, then resumes the same request.
        FAIL_SYNC.with(|f| f.set(false));
        run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
        assert_eq!(engine.enrolls.borrow().len(), 1);
        assert_eq!(engine.challenges.borrow().len(), 1);
    }

    #[test]
    fn a_key_entry_whose_sync_failed_is_settled_before_it_is_used() {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(folder.path(), flaky_sync);
        let keys = KeyStore::with_sync(folder.path(), flaky_sync);
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        // First key: dir created (parent sync), written and synced under a
        // temporary name, published, then the key directory's sync fails.
        // The key file is visible but not durable.
        SYNCS_BEFORE_FAILING.with(|n| n.set(2));
        FAIL_SYNC.with(|f| f.set(true));
        assert!(keys.create(AGENT).is_err());
        assert!(
            keys.load(AGENT).unwrap().is_some(),
            "visible after the failed sync"
        );
        // A run while the key directory still cannot be synced fails at
        // settling the keys (state settles fine) and never reaches the
        // Engine with it.
        FAIL_SYNC.with(|f| f.set(false));
        FAIL_DIR.with(|f| *f.borrow_mut() = Some("op-sender-keys"));
        let engine = FakeEngine::default();
        assert!(matches!(
            run(&states, &keys, AGENT, Operation::Enroll, &engine),
            Err(EnrollError::Proof(ProofError::Key(_)))
        ));
        assert!(engine.challenges.borrow().is_empty());
        FAIL_DIR.with(|f| *f.borrow_mut() = None);
        run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
        // Removing an already-missing key still syncs before reporting success.
        keys.remove(AGENT).unwrap();
        FAIL_SYNC.with(|f| f.set(true));
        assert!(
            keys.remove(AGENT).is_err(),
            "not-found removal must sync too"
        );
        FAIL_SYNC.with(|f| f.set(false));
        keys.remove(AGENT).unwrap();
    }

    /// Enrolls, then returns the handles for a retirement test.
    fn enrolled() -> (tempfile::TempDir, SenderStates, KeyStore, FakeEngine) {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(folder.path(), flaky_sync);
        let keys = KeyStore::with_sync(folder.path(), flaky_sync);
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
        (folder, states, keys, engine)
    }

    // A renewal whose answer was lost may have completed: a retry's
    // undocumented 403 says nothing of it, so it stays unabandonable. Only
    // relaygate's documented refusal (`sender_incarnation_invalid`) is
    // definitive.
    #[test]
    fn an_undocumented_403_never_makes_a_possibly_completed_renewal_abandonable() {
        let (_folder, states, keys, engine) = enrolled();
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Unavailable);
        assert!(run(&states, &keys, AGENT, Operation::Renew, &engine).is_err());
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Refused(Refusal::Forbidden));
        assert!(run(&states, &keys, AGENT, Operation::Renew, &engine).is_err());
        assert_eq!(
            states.abandon_pending(AGENT),
            Err(EnrollError::OtherOperationPending(Operation::Renew))
        );
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Refused(Refusal::Invalid));
        assert!(run(&states, &keys, AGENT, Operation::Renew, &engine).is_err());
        assert_eq!(states.abandon_pending(AGENT), Ok(Some(Operation::Renew)));
    }

    #[test]
    fn an_operator_can_abandon_a_pending_enroll_or_renew_but_not_a_retirement() {
        let (_folder, states, keys, engine) = enrolled();
        // A renewal whose answer was unavailable may already have succeeded:
        // it is never abandoned, only resumed.
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Unavailable);
        assert!(run(&states, &keys, AGENT, Operation::Renew, &engine).is_err());
        assert_eq!(
            states.abandon_pending(AGENT),
            Err(EnrollError::OtherOperationPending(Operation::Renew))
        );
        // A renewal refused for good stays pending (run never drops it) ...
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Refused(Refusal::Other));
        assert!(run(&states, &keys, AGENT, Operation::Renew, &engine).is_err());
        assert_eq!(
            states.load(AGENT).unwrap().pending.map(|p| p.operation),
            Some(Operation::Renew)
        );
        assert_eq!(
            states.set_approved_ref(AGENT, Some("other")),
            Err(EnrollError::OtherOperationPending(Operation::Renew))
        );
        // ... until an operator abandons it; the incarnation is untouched.
        let before = states.load(AGENT).unwrap().incarnation;
        // A terminal refusal cannot silently lose safe abandonment by retry.
        let terminal = states.load(AGENT).unwrap();
        let calls = engine.enrolls.borrow().len();
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Renew, &engine),
            Err(EnrollError::OtherOperationPending(Operation::Renew))
        );
        assert_eq!(states.load(AGENT).unwrap(), terminal);
        assert_eq!(
            engine.enrolls.borrow().len(),
            calls,
            "no implicit terminal transport"
        );
        assert_eq!(states.abandon_pending(AGENT), Ok(Some(Operation::Renew)));
        assert_eq!(engine.enrolls.borrow().len(), calls, "nothing sent");
        let state = states.load(AGENT).unwrap();
        assert_eq!((state.pending, state.incarnation), (None, before));
        assert_eq!(states.abandon_pending(AGENT), Ok(None));
        // A pending retirement is only ever finished, never dropped.
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Unavailable);
        assert!(run(&states, &keys, AGENT, Operation::Retire, &engine).is_err());
        assert_eq!(
            states.abandon_pending(AGENT),
            Err(EnrollError::OtherOperationPending(Operation::Retire))
        );
    }

    #[test]
    fn a_retirement_whose_key_unlink_fails_is_finished_later_without_the_engine() {
        let (folder, states, keys, engine) = enrolled();
        let key_dir = folder.path().join("op-sender-keys");
        // A 0500 directory blocks the unlink, except for root (a privileged
        // runner), where this injection does not apply.
        #[cfg(unix)]
        if !nix::unistd::geteuid().is_root() {
            use std::os::unix::fs::PermissionsExt as _;
            // The Engine confirms, then the unlink itself fails.
            let dir = key_dir.clone();
            *engine.during_enroll.borrow_mut() = Some(Box::new(move || {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            }));
            assert!(run(&states, &keys, AGENT, Operation::Retire, &engine).is_err());
            let state = states.load(AGENT).unwrap();
            assert!(
                state.pending.as_ref().unwrap().retired,
                "retirement remembered"
            );
            assert!(keys.load(AGENT).unwrap().is_some(), "old key still present");
            std::fs::set_permissions(&key_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        // The same state also stands for a crash between the retired save and
        // the unlink. Retry finishes cleanup only: no challenge, no enroll.
        let (challenges, enrolls) = (
            engine.challenges.borrow().len(),
            engine.enrolls.borrow().len(),
        );
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Retire, &engine),
            Ok(None)
        );
        assert_eq!(engine.challenges.borrow().len(), challenges);
        assert_eq!(engine.enrolls.borrow().len(), enrolls);
        let state = states.load(AGENT).unwrap();
        assert_eq!((state.pending, state.incarnation), (None, None));
        assert!(keys.load(AGENT).unwrap().is_none());
    }

    #[test]
    fn a_retirement_whose_final_save_fails_is_finished_without_the_removed_key() {
        let (_folder, states, keys, engine) = enrolled();
        // After the Engine confirms: the retired save (3 directory syncs) and
        // the key removal (1) succeed, then the final state save fails.
        *engine.during_enroll.borrow_mut() = Some(Box::new(|| {
            SYNCS_BEFORE_FAILING.with(|n| n.set(4));
            FAIL_SYNC.with(|f| f.set(true));
        }));
        assert!(run(&states, &keys, AGENT, Operation::Retire, &engine).is_err());
        FAIL_SYNC.with(|f| f.set(false));
        assert!(keys.load(AGENT).unwrap().is_none(), "key already removed");
        assert!(states.load(AGENT).unwrap().pending.unwrap().retired);
        let enrolls = engine.enrolls.borrow().len();
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Retire, &engine),
            Ok(None)
        );
        assert_eq!(
            engine.enrolls.borrow().len(),
            enrolls,
            "no second retirement request"
        );
        let state = states.load(AGENT).unwrap();
        assert_eq!((state.pending, state.incarnation), (None, None));
        // Not stuck: a fresh enrollment mints a new operation with a new key.
        run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
    }

    #[test]
    fn a_second_caller_cannot_mint_replace_or_overwrite_while_one_runs() {
        let (folder, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        let dir = folder.path().to_path_buf();
        let seen = std::rc::Rc::new(RefCell::new(Vec::new()));
        let record = seen.clone();
        *engine.during_challenge.borrow_mut() = Some(Box::new(move || {
            // Separate handles, as another caller or process would have.
            let other_states = SenderStates::new(&dir);
            let other_keys = KeyStore::new(&dir);
            let idle = FakeEngine::default();
            record.borrow_mut().push(run(
                &other_states,
                &other_keys,
                AGENT,
                Operation::Enroll,
                &idle,
            ));
            record.borrow_mut().push(
                other_states
                    .set_approved_ref(AGENT, Some("other"))
                    .map(|()| None),
            );
            assert!(idle.challenges.borrow().is_empty());
        }));
        let issued = run(&states, &keys, AGENT, Operation::Enroll, &engine)
            .unwrap()
            .unwrap();
        assert_eq!(
            *seen.borrow(),
            vec![Err(EnrollError::Busy), Err(EnrollError::Busy)]
        );
        let state = states.load(AGENT).unwrap();
        assert_eq!(state.incarnation, Some(issued));
        assert_eq!(
            state.approved_enrollment_ref.as_deref(),
            Some("enrollment-test")
        );
        // Released after the call: the next caller proceeds.
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
    }

    #[test]
    fn another_pending_operation_is_never_replaced() {
        let (_f, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("enrollment-test"))
            .unwrap();
        let engine = FakeEngine::default();
        run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Unavailable);
        assert!(run(&states, &keys, AGENT, Operation::Retire, &engine).is_err());
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Renew, &engine),
            Err(EnrollError::OtherOperationPending(Operation::Retire))
        );
    }

    thread_local! {
        static FAIL_VISIBLE_ABANDON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static VISIBLE_ABANDON_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    fn abandon_sync(dir: &Path) -> std::io::Result<()> {
        if FAIL_VISIBLE_ABANDON.with(std::cell::Cell::get)
            && dir
                .file_name()
                .is_some_and(|name| name == "op-sender-state")
            && std::fs::read(dir.join(format!("{AGENT}.json")))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SenderState>(&bytes).ok())
                .is_some_and(|state| state.pending.is_none())
        {
            VISIBLE_ABANDON_HITS.with(|hits| hits.set(hits.get() + 1));
            return Err(std::io::Error::other(
                "test-only post-replacement recovery sync failure",
            ));
        }
        crate::relay::op_sender::sync_dir(dir)
    }
    #[test]
    fn explicit_abandon_distinguishes_before_replace_from_visible_uncertain_clear() {
        let (folder, _states, keys, engine) = enrolled();
        let states = SenderStates::with_sync(folder.path(), abandon_sync);
        *engine.fail_challenge.borrow_mut() = Some(TransportError::Unavailable);
        assert!(run(&states, &keys, AGENT, Operation::Renew, &engine).is_err());
        let original = states.load(AGENT).unwrap();
        assert!(original.pending.as_ref().unwrap().signature.is_none());
        let public = keys.load(AGENT).unwrap().unwrap().public_key();
        // A pre-replacement filesystem refusal leaves the exact state intact.
        let actor = states.lock(AGENT).unwrap();
        let blocked = SenderStates::with_sync(folder.path(), |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "test-only unavailable directory settlement",
            ))
        });
        let before = std::fs::read(states.path(AGENT).unwrap()).unwrap();
        assert!(matches!(
            blocked.abandon_pending_locked(AGENT, None, &actor),
            Err(EnrollError::State(_))
        ));
        assert_eq!(std::fs::read(states.path(AGENT).unwrap()).unwrap(), before);
        drop(actor);
        VISIBLE_ABANDON_HITS.with(|hits| hits.set(0));
        FAIL_VISIBLE_ABANDON.with(|fail| fail.set(true));
        let result = states.abandon_pending(AGENT);
        FAIL_VISIBLE_ABANDON.with(|fail| fail.set(false));
        assert_eq!(result, Err(EnrollError::RecoveryUncertain));
        assert_eq!(
            VISIBLE_ABANDON_HITS.with(std::cell::Cell::get),
            1,
            "fault hit only after actual pending clear became visible"
        );
        let visible = states.load(AGENT).unwrap();
        assert!(visible.pending.is_none());
        assert_eq!(visible.incarnation, original.incarnation);
        assert_eq!(
            visible.approved_enrollment_ref,
            original.approved_enrollment_ref
        );
        assert_eq!(keys.load(AGENT).unwrap().unwrap().public_key(), public);
        states.settle().unwrap();
        assert_eq!(states.abandon_pending(AGENT), Ok(None));
    }

    #[test]
    fn a_saved_signed_renewal_rechecks_the_local_key_before_any_transport() {
        for changed in [false, true] {
            let (_folder, states, keys) = setup();
            states
                .set_approved_ref(AGENT, Some("approved-original"))
                .unwrap();
            let engine = FakeEngine::default();
            run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
            *engine.fail_enroll.borrow_mut() = Some(TransportError::Unavailable);
            assert_eq!(
                run(&states, &keys, AGENT, Operation::Renew, &engine),
                Err(EnrollError::Transport(TransportError::Unavailable))
            );
            let owner = states.lock(AGENT).unwrap();
            let mut state = states.load(AGENT).unwrap();
            assert!(state.pending.as_ref().unwrap().signature.is_some());
            if changed {
                let other = tempfile::tempdir().unwrap();
                state.pending.as_mut().unwrap().runtime_public_key = KeyStore::new(other.path())
                    .create(AGENT)
                    .unwrap()
                    .public_key();
                states.save(AGENT, &state, &owner).unwrap();
            }
            let before = (
                engine.challenges.borrow().len(),
                engine.enrolls.borrow().len(),
            );
            let result = run_locked(&states, &keys, AGENT, Operation::Renew, &engine, &owner);
            if changed {
                assert_eq!(
                    result,
                    Err(EnrollError::State(
                        "runtime key changed under a pending operation"
                    ))
                );
                assert_eq!(
                    (
                        engine.challenges.borrow().len(),
                        engine.enrolls.borrow().len()
                    ),
                    before
                );
                assert_eq!(
                    states.load(AGENT).unwrap(),
                    state,
                    "no pending work replaced"
                );
            } else {
                assert!(result.unwrap().is_some());
                assert_eq!(engine.challenges.borrow().len(), before.0);
                assert_eq!(engine.enrolls.borrow().len(), before.1 + 1);
                assert!(states.load(AGENT).unwrap().pending.is_none());
            }
        }
    }

    #[test]
    fn a_failed_temporary_state_write_removes_only_the_unpublished_temporary_file() {
        let (folder, states, _keys) = setup();
        states
            .set_approved_ref(AGENT, Some("approved-original"))
            .unwrap();
        let before = std::fs::read(states.path(AGENT).unwrap()).unwrap();
        let owner = states.lock(AGENT).unwrap();
        thread_local! {
            static POST_WRITE_HIT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        }
        POST_WRITE_HIT.with(|hit| *hit.borrow_mut() = None);
        let broken = SenderStates::with_sync(folder.path(), |dir| {
            if dir.file_name() == Some(std::ffi::OsStr::new("op-sender-state")) {
                assert!(
                    std::fs::read_dir(dir).unwrap().any(|entry| entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .contains(".tmp-")),
                    "the fault is after the temporary file was actually written"
                );
                POST_WRITE_HIT.with(|hit| *hit.borrow_mut() = Some(dir.to_path_buf()));
                Err(std::io::Error::other("injected post-write directory sync"))
            } else {
                super::super::sync_dir(dir)
            }
        });
        let mut changed = states.load(AGENT).unwrap();
        changed.approved_enrollment_ref = Some("unpublished".into());
        assert!(broken.save(AGENT, &changed, &owner).is_err());
        assert_eq!(
            POST_WRITE_HIT.with(|hit| hit.borrow().clone()),
            Some(states.dir.clone()),
            "the exact post-write fault must run; an earlier save failure is not cleanup coverage"
        );
        assert_eq!(std::fs::read(states.path(AGENT).unwrap()).unwrap(), before);
        assert!(std::fs::read_dir(&states.dir).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp-")));
        assert_eq!(
            states
                .load(AGENT)
                .unwrap()
                .approved_enrollment_ref
                .as_deref(),
            Some("approved-original")
        );
    }

    #[test]
    fn terminal_signed_renewal_key_preflight_preserves_safe_abandonment_and_exact_retry() {
        for changed_key in [false, true] {
            for restore in [false, true] {
                let (folder, states, keys) = setup();
                states
                    .set_approved_ref(AGENT, Some("approved-original"))
                    .unwrap();
                let engine = FakeEngine::default();
                let issued = run(&states, &keys, AGENT, Operation::Enroll, &engine)
                    .unwrap()
                    .unwrap();
                let key_dir = folder.path().join("op-sender-keys");
                let key_path = key_dir.join(format!("{AGENT}.pkcs8"));
                let original_key = std::fs::read(&key_path).unwrap();
                *engine.fail_enroll.borrow_mut() = Some(TransportError::Refused(Refusal::Invalid));
                assert_eq!(
                    run(&states, &keys, AGENT, Operation::Renew, &engine),
                    Err(EnrollError::Transport(TransportError::Refused(
                        Refusal::Invalid
                    )))
                );
                let terminal = states.load(AGENT).unwrap();
                let pending = terminal.pending.as_ref().unwrap();
                assert!(pending.terminal && pending.signature.is_some());
                let frozen_request = engine.enrolls.borrow().last().unwrap().clone();
                let guard = states.lock(AGENT).unwrap();
                keys.remove(AGENT).unwrap();
                if changed_key {
                    keys.create(AGENT).unwrap();
                }
                let changed_bytes = std::fs::read(&key_path).ok();
                drop(guard);
                let before = (
                    engine.challenges.borrow().len(),
                    engine.enrolls.borrow().len(),
                );
                let error = run(&states, &keys, AGENT, Operation::Renew, &engine).unwrap_err();
                assert_eq!(
                    error,
                    EnrollError::State(if changed_key {
                        "runtime key changed under a pending operation"
                    } else {
                        "runtime key is missing"
                    })
                );
                assert_eq!(
                    states.load(AGENT).unwrap(),
                    terminal,
                    "local preflight must preserve the terminal signed record exactly"
                );
                assert_eq!(
                    (
                        engine.challenges.borrow().len(),
                        engine.enrolls.borrow().len()
                    ),
                    before,
                    "no challenge/enroll on local key refusal"
                );
                assert!(
                    std::fs::read(&key_path).ok() == changed_bytes,
                    "refused retry must not create or replace runtime key material"
                );
                if !restore {
                    assert_eq!(states.abandon_pending(AGENT), Ok(Some(Operation::Renew)));
                    let abandoned = states.load(AGENT).unwrap();
                    assert!(abandoned.pending.is_none());
                    assert_eq!(abandoned.incarnation, Some(issued));
                    assert!(
                        std::fs::read(&key_path).ok() == changed_bytes,
                        "explicit abandon does not invent or adopt a runtime key"
                    );
                } else {
                    let guard = states.lock(AGENT).unwrap();
                    keys.remove(AGENT).unwrap();
                    super::super::write_private(
                        &key_dir,
                        &key_path,
                        &original_key,
                        super::super::sync_dir,
                    )
                    .unwrap();
                    drop(guard);
                    assert_eq!(
                        run(&states, &keys, AGENT, Operation::Renew, &engine),
                        Err(EnrollError::OtherOperationPending(Operation::Renew))
                    );
                    assert_eq!(states.load(AGENT).unwrap(), terminal);
                    assert_eq!(
                        (
                            engine.challenges.borrow().len(),
                            engine.enrolls.borrow().len()
                        ),
                        before
                    );
                    assert_eq!(engine.enrolls.borrow().last().unwrap(), &frozen_request);
                    assert_eq!(states.abandon_pending(AGENT), Ok(Some(Operation::Renew)));
                    *engine.fail_enroll.borrow_mut() = Some(TransportError::Unavailable);
                    assert_eq!(
                        run(&states, &keys, AGENT, Operation::Renew, &engine),
                        Err(EnrollError::Transport(TransportError::Unavailable))
                    );
                    let uncertain = states.load(AGENT).unwrap();
                    let next = uncertain.pending.as_ref().unwrap();
                    assert!(!next.terminal && next.signature.is_some());
                    assert_ne!(next.enrollment_request_id, pending.enrollment_request_id);
                    let retry_request = engine.enrolls.borrow().last().unwrap().clone();
                    assert_ne!(
                        retry_request.request.enrollment_request_id,
                        frozen_request.request.enrollment_request_id
                    );
                    assert_eq!(
                        states.abandon_pending(AGENT),
                        Err(EnrollError::OtherOperationPending(Operation::Renew)),
                        "signed nonterminal may-have-sent operation cannot be abandoned"
                    );
                    let calls = (
                        engine.challenges.borrow().len(),
                        engine.enrolls.borrow().len(),
                    );
                    let renewed = run(&states, &keys, AGENT, Operation::Renew, &engine)
                        .unwrap()
                        .unwrap();
                    assert_eq!(renewed.id, issued.id);
                    assert_eq!(
                        engine.challenges.borrow().len(),
                        calls.0,
                        "saved challenge reused"
                    );
                    assert_eq!(engine.enrolls.borrow().len(), calls.1 + 1);
                    assert_eq!(
                        engine.enrolls.borrow().last().unwrap(),
                        &retry_request,
                        "exact signed NONterminal recovery, never the abandoned terminal request"
                    );
                    assert!(states.load(AGENT).unwrap().pending.is_none());
                }
            }
        }
    }
    #[test]
    fn terminal_retry_requires_explicit_abandon_without_reset_or_restore_writes() {
        thread_local! {
            static RESET_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
            static RESET_HITS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        }
        fn reset_sync(dir: &Path) -> std::io::Result<()> {
            let visible = std::fs::read(dir.join(format!("{AGENT}.json")))
                .ok()
                .and_then(|b| serde_json::from_slice::<SenderState>(&b).ok());
            if RESET_FAULT.with(std::cell::Cell::get)
                && visible
                    .as_ref()
                    .and_then(|s| s.pending.as_ref())
                    .is_some_and(|p| p.signature.is_some() && !p.terminal)
            {
                RESET_HITS.with(|n| n.set(n.get() + 1));
                return Err(std::io::Error::other(
                    "terminal reset must never become visible",
                ));
            }
            super::super::sync_dir(dir)
        }
        for abandon in [false, true] {
            let (folder, states, keys, engine) = enrolled();
            *engine.fail_enroll.borrow_mut() = Some(TransportError::Refused(Refusal::Invalid));
            assert!(run(&states, &keys, AGENT, Operation::Renew, &engine).is_err());
            let terminal = states.load(AGENT).unwrap();
            assert!(terminal.pending.as_ref().unwrap().terminal);
            let state_path = states.path(AGENT).unwrap();
            let exact_bytes = std::fs::read(&state_path).unwrap();
            let key_path = folder.path().join(format!("op-sender-keys/{AGENT}.pkcs8"));
            let key_bytes = std::fs::read(&key_path).unwrap();
            let before = (
                engine.challenges.borrow().len(),
                engine.enrolls.borrow().len(),
            );
            let broken = SenderStates::with_sync(folder.path(), reset_sync);
            RESET_HITS.with(|n| n.set(0));
            RESET_FAULT.with(|f| f.set(true));
            let result = run(&broken, &keys, AGENT, Operation::Renew, &engine);
            RESET_FAULT.with(|f| f.set(false));
            assert_eq!(
                result,
                Err(EnrollError::OtherOperationPending(Operation::Renew))
            );
            assert_eq!(
                RESET_HITS.with(std::cell::Cell::get),
                0,
                "no reset write or compensating save is attempted"
            );
            assert_eq!(
                (
                    engine.challenges.borrow().len(),
                    engine.enrolls.borrow().len()
                ),
                before
            );
            assert_eq!(std::fs::read(&state_path).unwrap(), exact_bytes);
            assert_eq!(std::fs::read(&key_path).unwrap(), key_bytes);
            let reopened = SenderStates::new(folder.path());
            reopened.settle().unwrap();
            assert_eq!(reopened.load(AGENT).unwrap(), terminal);
            if abandon {
                assert_eq!(reopened.abandon_pending(AGENT), Ok(Some(Operation::Renew)));
                assert_eq!(
                    reopened.load(AGENT).unwrap().incarnation,
                    terminal.incarnation
                );
            } else {
                assert_eq!(
                    run(&reopened, &keys, AGENT, Operation::Renew, &engine),
                    Err(EnrollError::OtherOperationPending(Operation::Renew))
                );
                assert_eq!(std::fs::read(&state_path).unwrap(), exact_bytes);
                assert_eq!(
                    (
                        engine.challenges.borrow().len(),
                        engine.enrolls.borrow().len()
                    ),
                    before
                );
                assert!(reopened.load(AGENT).unwrap().pending.unwrap().terminal);
            }
        }
    }

    #[test]
    fn terminal_enroll_requires_abandon_before_a_fresh_request_and_keeps_approval_and_key() {
        let (folder, states, keys) = setup();
        states
            .set_approved_ref(AGENT, Some("approved-original"))
            .unwrap();
        let engine = FakeEngine::default();
        *engine.fail_enroll.borrow_mut() = Some(TransportError::Refused(Refusal::Invalid));
        assert!(run(&states, &keys, AGENT, Operation::Enroll, &engine).is_err());
        let terminal = states.load(AGENT).unwrap();
        let pending = terminal.pending.as_ref().unwrap();
        assert!(pending.terminal && pending.signature.is_some());
        let state_bytes = std::fs::read(states.path(AGENT).unwrap()).unwrap();
        let key_path = folder.path().join(format!("op-sender-keys/{AGENT}.pkcs8"));
        let key_bytes = std::fs::read(&key_path).unwrap();
        let before = (
            engine.challenges.borrow().len(),
            engine.enrolls.borrow().len(),
        );
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Enroll, &engine),
            Err(EnrollError::OtherOperationPending(Operation::Enroll))
        );
        assert_eq!(
            (
                engine.challenges.borrow().len(),
                engine.enrolls.borrow().len()
            ),
            before
        );
        assert_eq!(
            std::fs::read(states.path(AGENT).unwrap()).unwrap(),
            state_bytes
        );
        assert_eq!(std::fs::read(&key_path).unwrap(), key_bytes);
        assert_eq!(states.abandon_pending(AGENT), Ok(Some(Operation::Enroll)));
        assert_eq!(
            states.load(AGENT).unwrap().approved_enrollment_ref,
            terminal.approved_enrollment_ref
        );
        assert!(states.load(AGENT).unwrap().incarnation.is_none());
        run(&states, &keys, AGENT, Operation::Enroll, &engine).unwrap();
        assert_ne!(
            engine
                .enrolls
                .borrow()
                .last()
                .unwrap()
                .request
                .enrollment_request_id,
            pending.enrollment_request_id
        );
        assert_eq!(std::fs::read(&key_path).unwrap(), key_bytes);
    }
    #[test]
    fn n47_lifecycle_transport_refuses_a_displaced_lock_and_resumes_the_exact_pending_request() {
        type Swap = (PathBuf, PathBuf, PathBuf);
        thread_local! { static SWAP: RefCell<Option<Swap>> = const { RefCell::new(None) }; }
        fn callback(dir: &Path) -> std::io::Result<()> {
            sync_dir(dir)?;
            let swap = SWAP.with(|slot| {
                let mut held = slot.borrow_mut();
                if held
                    .as_ref()
                    .is_some_and(|(expected, _, _)| expected == dir)
                {
                    held.take()
                } else {
                    None
                }
            });
            if let Some((_, lock, backup)) = swap {
                std::fs::rename(&lock, &backup)?;
                std::fs::write(lock, b"replacement unlocked file")?;
            }
            Ok(())
        }
        struct Restore {
            lock: PathBuf,
            backup: PathBuf,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                SWAP.with(|slot| {
                    slot.borrow_mut().take();
                });
                if self.backup.exists() {
                    let _ = std::fs::remove_file(&self.lock);
                    let _ = std::fs::rename(&self.backup, &self.lock);
                }
            }
        }
        for signed in [false, true] {
            for phase in ["state", "key"] {
                let (folder, plain, keys) = setup();
                plain
                    .set_approved_ref(AGENT, Some("lifecycle-owner-fixture"))
                    .unwrap();
                let engine = FakeEngine::default();
                run(&plain, &keys, AGENT, Operation::Enroll, &engine).unwrap();
                if signed {
                    *engine.fail_enroll.borrow_mut() = Some(TransportError::Unavailable);
                } else {
                    *engine.fail_challenge.borrow_mut() = Some(TransportError::Unavailable);
                }
                assert!(run(&plain, &keys, AGENT, Operation::Renew, &engine).is_err());
                let pending = plain.load(AGENT).unwrap().pending.unwrap();
                assert_eq!(pending.signature.is_some(), signed);
                let state_path = plain.path(AGENT).unwrap();
                let original = std::fs::read(&state_path).unwrap();
                let states = SenderStates::with_sync(folder.path(), callback);
                let keys = KeyStore::with_sync(folder.path(), callback);
                let lock = states
                    .dir
                    .join(format!("{}.lock", local_id(AGENT).unwrap()));
                let backup = lock.with_extension("held-backup");
                let owner = states.lock(AGENT).unwrap();
                let restore = Restore {
                    lock: lock.clone(),
                    backup: backup.clone(),
                };
                let before = (
                    engine.challenges.borrow().len(),
                    engine.enrolls.borrow().len(),
                );
                SWAP.with(|slot| {
                    *slot.borrow_mut() = Some((
                        folder.path().join(if phase == "state" {
                            "op-sender-state"
                        } else {
                            "op-sender-keys"
                        }),
                        lock,
                        backup,
                    ));
                });
                let refused = run_locked(&states, &keys, AGENT, Operation::Renew, &engine, &owner);
                let after = (
                    engine.challenges.borrow().len(),
                    engine.enrolls.borrow().len(),
                );
                let unchanged = std::fs::read(&state_path).unwrap() == original;
                let displaced = !owner.owns(&states, AGENT);
                drop(owner);
                drop(restore);
                let resumed = run(&states, &keys, AGENT, Operation::Renew, &engine);
                let enrolled = engine.enrolls.borrow().last().unwrap().clone();
                assert_eq!(refused, Err(EnrollError::Unconfigured), "{phase}/{signed}");
                assert!(displaced);
                assert!(unchanged);
                assert_eq!(after, before, "no transport under displaced guard");
                assert!(resumed.is_ok());
                assert_eq!(
                    enrolled.request.enrollment_request_id,
                    pending.enrollment_request_id
                );
                assert_eq!(
                    enrolled.request.runtime_public_key,
                    pending.runtime_public_key
                );
                assert_eq!(
                    enrolled.request.approved_enrollment_ref,
                    pending.approved_enrollment_ref
                );
                assert_eq!(
                    enrolled.request.expected_current_id,
                    pending.expected_current_id
                );
                if signed {
                    assert_eq!(
                        enrolled.challenge_id,
                        pending.challenge.unwrap().challenge_id
                    );
                    assert_eq!(Some(enrolled.signature), pending.signature);
                    assert_eq!(engine.challenges.borrow().len(), before.0);
                }
            }
        }
    }
}

#[cfg(test)]
mod ordinary_status_tests {
    use super::*;
    fn unsupported(_: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "fixture directory sync unavailable",
        ))
    }
    #[test]
    fn status_confirms_absence_without_sync_but_existing_state_fails_closed() {
        let folder = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(folder.path(), unsupported);
        let actor = states.lock("ordinary-status").unwrap();
        assert_eq!(
            states.status_locked("ordinary-status", &actor),
            Ok(SenderState::default())
        );
        let path = states.path("ordinary-status").unwrap();
        assert!(!path.exists());
        assert!(!folder.path().join("op-sender-keys").exists());
        let bytes = serde_json::to_vec(&SenderState::default()).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            states.status_locked("ordinary-status", &actor),
            Err(EnrollError::State(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(states.status_locked("ordinary-status", &actor).is_err());
        std::fs::remove_dir(&path).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(path.with_extension("missing"), &path).unwrap();
            assert!(states.status_locked("ordinary-status", &actor).is_err());
            assert!(std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink());
        }
    }
}

#[cfg(all(test, unix))]
mod state_fifo_boundary_tests {
    use super::*;
    #[test]
    fn state_post_stat_fifo_refuses_without_writer_and_regular_restore_loads() {
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        let Some(home) = super::super::fifo_test_child::home(concat!(
            module_path!(),
            "::",
            "state_post_stat_fifo_refuses_without_writer_and_regular_restore_loads"
        )) else {
            return;
        };
        let states = SenderStates::new(&home);
        states
            .set_approved_ref("state-actor", Some("state-ref"))
            .unwrap();
        let owner = states.lock("state-actor").unwrap();
        let path = states.path("state-actor").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let expected = states.load("state-actor").unwrap();
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        // Exactly the production post-stat open boundary, after replacement.
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        super::super::fifo_test_child::loading(&home);
        assert!(open_regular_state(&path).is_err());
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_fifo());
        assert!(matches!(states.lock("state-actor"), Err(EnrollError::Busy)));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(states.load("state-actor").unwrap(), expected);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        drop(owner);
        super::super::fifo_test_child::complete(&home);
    }
}

#[cfg(test)]
mod physical_namespace_tests {
    use super::*;
    thread_local! {
        static STATUS_SWAP: std::cell::RefCell<Option<(PathBuf, PathBuf)>> = const { std::cell::RefCell::new(None) };
    }
    fn swap_during_status(dir: &Path) -> std::io::Result<()> {
        let swap = STATUS_SWAP.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.as_ref().is_some_and(|(from, _)| from == dir) {
                slot.take()
            } else {
                None
            }
        });
        if let Some((from, backup)) = swap {
            std::fs::rename(&from, &backup)?;
            std::fs::create_dir(&from)?;
            // A new physical lock namespace is independently usable, but the
            // original owner must never report its absent/foreign state.
            let replacement = SenderStates::with_sync(from.parent().unwrap(), |_| Ok(()));
            replacement
                .set_approved_ref("actor", Some("replacement"))
                .map_err(|_| std::io::Error::other("fixture replacement state"))?;
        }
        Ok(())
    }
    #[test]
    fn n46_status_rechecks_its_physical_owner_after_settlement_callbacks() {
        let home = tempfile::tempdir().unwrap();
        let private = home.path().join("private");
        let original = states(&private);
        original
            .set_approved_ref("actor", Some("original"))
            .unwrap();
        let before = original.load("actor").unwrap();
        let states = SenderStates::with_sync(&private, swap_during_status);
        let owner = states.lock("actor").unwrap();
        let backup = private.join("original-state");
        STATUS_SWAP.with(|slot| *slot.borrow_mut() = Some((states.dir.clone(), backup.clone())));
        let result = states.status_locked("actor", &owner);
        let triggered = STATUS_SWAP.with(|slot| slot.borrow().is_none());
        let foreign = states.load("actor").unwrap();
        std::fs::remove_dir_all(&states.dir).unwrap();
        std::fs::rename(&backup, &states.dir).unwrap();
        let restored = states.load("actor").unwrap();
        let owns_restored = owner.owns(&states, "actor");
        drop(owner);
        assert!(triggered && owns_restored);
        assert_ne!(
            foreign, before,
            "the settlement callback actually replaced the physical namespace and state"
        );
        assert_eq!(restored, before);
        assert_eq!(result, Err(EnrollError::Unconfigured));
    }

    enum Guard {
        Exclusive(ActorLock),
        Shared(SharedActorLock),
    }
    impl Guard {
        fn take(states: &SenderStates, shared: bool) -> Self {
            if shared {
                Self::Shared(states.lock_shared("actor").unwrap())
            } else {
                Self::Exclusive(states.lock("actor").unwrap())
            }
        }
        fn owns(&self, states: &SenderStates, actor: &str) -> bool {
            match self {
                Self::Exclusive(owner) => owner.owns(states, actor),
                Self::Shared(owner) => owner.owns_namespace(states.dir.parent().unwrap(), actor),
            }
        }
        fn refuses_write(&self, states: &SenderStates, before: &[u8]) {
            if let Self::Exclusive(owner) = self {
                assert_eq!(
                    states.status_locked("actor", owner),
                    Err(EnrollError::Unconfigured)
                );
                assert_eq!(
                    states.save("actor", &SenderState::default(), owner),
                    Err(EnrollError::Unconfigured)
                );
                assert_eq!(
                    std::fs::read(states.path("actor").unwrap()).unwrap(),
                    before
                );
            }
        }
    }
    fn states(private: &Path) -> SenderStates {
        // Test-only directory sync keeps this physical-identity control portable;
        // production's platform settlement policy is unchanged.
        SenderStates::with_sync(private, |_| Ok(()))
    }
    #[test]
    fn exclusive_and_shared_guards_bind_private_state_and_actual_lock_file_identity() {
        for shared in [false, true] {
            for changed in ["private", "state", "lock"] {
                let home = tempfile::tempdir().unwrap();
                let private = home.path().join("private");
                let states = states(&private);
                states.set_approved_ref("actor", Some("original")).unwrap();
                let old = Guard::take(&states, shared);
                assert!(old.owns(&states, "actor"));
                assert!(!old.owns(&states, "other-actor"));
                let same = super::physical_namespace_tests::states(&private);
                assert!(old.owns(&same, "actor"));
                match changed {
                    "private" => {
                        std::fs::rename(&private, home.path().join("old-private")).unwrap()
                    }
                    "state" => std::fs::rename(&states.dir, private.join("old-state")).unwrap(),
                    "lock" => std::fs::rename(
                        states.dir.join("actor.lock"),
                        states.dir.join("old-actor.lock"),
                    )
                    .unwrap(),
                    _ => unreachable!(),
                }
                let replacement = states.lock("actor").unwrap();
                assert!(
                    replacement.owns(&states, "actor"),
                    "new owner: shared={shared}/change={changed}"
                );
                let mut current = SenderState::default();
                current.approved_enrollment_ref = Some("replacement".into());
                states.save("actor", &current, &replacement).unwrap();
                let exact = std::fs::read(states.path("actor").unwrap()).unwrap();
                assert!(
                    !old.owns(&states, "actor"),
                    "retired owner: shared={shared}/change={changed}"
                );
                old.refuses_write(&states, &exact);
                assert_eq!(states.load("actor").unwrap(), current);
                drop((replacement, old));
            }
        }
    }
    #[test]
    fn replacing_state_directory_cannot_reuse_the_retained_lock_inode_as_namespace_proof() {
        for shared in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let private = home.path().join("private");
            let states = states(&private);
            states.set_approved_ref("actor", Some("original")).unwrap();
            let owner = Guard::take(&states, shared);
            let previous = private.join("old-state");
            std::fs::rename(&states.dir, &previous).unwrap();
            std::fs::create_dir(&states.dir).unwrap();
            std::fs::hard_link(previous.join("actor.lock"), states.dir.join("actor.lock")).unwrap();
            std::fs::copy(previous.join("actor.json"), states.path("actor").unwrap()).unwrap();
            assert!(
                !owner.owns(&states, "actor"),
                "unchanged lock inode does not authorize a replacement state directory"
            );
            assert!(
                matches!(states.lock("actor"), Err(EnrollError::Busy)),
                "the physically retained lock is still owned"
            );
            let exact = std::fs::read(states.path("actor").unwrap()).unwrap();
            owner.refuses_write(&states, &exact);
            std::fs::remove_dir_all(&states.dir).unwrap();
            std::fs::rename(&previous, &states.dir).unwrap();
            assert!(
                owner.owns(&states, "actor"),
                "restoring the exact directory and lock preserves ordinary ownership"
            );
            drop(owner);
            assert!(states.lock("actor").unwrap().owns(&states, "actor"));
        }
    }
    #[cfg(unix)]
    #[test]
    fn unchanged_private_directory_alias_works_for_both_guards_but_repointed_alias_refuses() {
        use std::os::unix::fs::symlink;
        for shared in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let a = home.path().join("a");
            let b = home.path().join("b");
            std::fs::create_dir(&a).unwrap();
            std::fs::create_dir(&b).unwrap();
            let alias = home.path().join("private");
            symlink(&a, &alias).unwrap();
            let states = states(&alias);
            states.set_approved_ref("actor", Some("original")).unwrap();
            let owner = Guard::take(&states, shared);
            assert!(owner.owns(&states, "actor"));
            assert!(owner.owns(&super::physical_namespace_tests::states(&a), "actor"));
            std::fs::remove_file(&alias).unwrap();
            symlink(&b, &alias).unwrap();
            assert!(!owner.owns(&states, "actor"));
            std::fs::remove_file(&alias).unwrap();
            symlink(&a, &alias).unwrap();
            assert!(owner.owns(&states, "actor"));
            drop(owner);
        }
    }
}

#[cfg(test)]
mod dispatch_gate_tests {
    use super::*;

    fn poison_valid_gate(gate: &DispatchGate) -> bool {
        // Deliberately poison the short bookkeeping lock without changing its
        // valid owner/depth. Real callbacks run after this mutex is released.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = gate
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            panic!("synthetic dispatch bookkeeping poison");
        }))
        .is_err()
    }

    #[test]
    fn n38_poison_recovery_preserves_dispatch_owner_depth_and_nonwaiting_exclusion() {
        let home = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(home.path(), |_| Ok(()));
        let owner = states.lock("actor").unwrap();
        let proof = owner.proof();
        let lease = proof.lease(&states, "actor").unwrap();
        assert!(poison_valid_gate(&owner.dispatch));
        assert!(owner.dispatch.0.is_poisoned());
        let outer = lease.try_dispatch().expect("idle poisoned gate can admit");
        assert!(poison_valid_gate(&owner.dispatch));
        let nested = lease
            .try_dispatch()
            .expect("same-thread reentry survives poison");
        let depth = owner
            .dispatch
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|(_, depth)| *depth);
        drop(nested);
        let other_thread_refused =
            std::thread::scope(|scope| scope.spawn(|| lease.try_dispatch().is_none()).join());
        let remaining_depth = owner
            .dispatch
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|(_, depth)| *depth);
        drop(outer);
        let next_thread_admitted =
            std::thread::scope(|scope| scope.spawn(|| lease.try_dispatch().is_some()).join());
        let held = owner
            .dispatch
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let actual_mutex_contention_refused =
            std::thread::scope(|scope| scope.spawn(|| lease.try_dispatch().is_none()).join());
        drop(held);
        let idle_after_contention = lease.try_dispatch().is_some();
        drop(owner);
        let revoked = proof.lease(&states, "actor").is_none();
        let actual_flock_retained = matches!(states.lock("actor"), Err(EnrollError::Busy));
        drop(lease);
        let released = states.lock("actor").is_ok();
        assert_eq!(depth, Some(2));
        assert_eq!(remaining_depth, Some(1));
        assert!(other_thread_refused.unwrap());
        assert!(next_thread_admitted.unwrap());
        assert!(actual_mutex_contention_refused.unwrap());
        assert!(idle_after_contention && revoked && actual_flock_retained && released);
    }

    #[test]
    fn n38_callback_unwind_releases_dispatch_without_poisoning_its_bookkeeping_mutex() {
        let home = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(home.path(), |_| Ok(()));
        let owner = states.lock("callback-actor").unwrap();
        let proof = owner.proof();
        let lease = proof.lease(&states, "callback-actor").unwrap();
        let callback_panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _dispatch = lease.try_dispatch().unwrap();
            // Model a panic during the owned callback interval, with no
            // bookkeeping MutexGuard held by the user callback.
            panic!("synthetic callback unwind");
        }))
        .is_err();
        let poisoned = owner.dispatch.0.is_poisoned();
        let fresh_dispatch = lease.try_dispatch().is_some();
        drop(lease);
        drop(owner);
        let released = states.lock("callback-actor").is_ok();
        assert!(callback_panicked && !poisoned && fresh_dispatch && released);
    }
    #[test]
    fn n40_lifecycle_and_dispatch_share_cross_thread_exclusion_but_preserve_same_thread_reentry() {
        let home = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(home.path(), |_| Ok(()));
        let owner = states.lock("shared-lifetime").unwrap();
        let lease = owner.proof().lease(&states, "shared-lifetime").unwrap();
        let dispatch = lease.try_dispatch().unwrap();
        let lifecycle_refused =
            std::thread::scope(|scope| scope.spawn(|| owner.try_lifecycle().is_none()).join())
                .unwrap();
        let same_thread_lifecycle = owner.try_lifecycle().unwrap();
        let lifecycle_reentry_refused = owner.try_lifecycle().is_none();
        drop(same_thread_lifecycle);
        drop(dispatch);
        let lifecycle = owner.try_lifecycle().unwrap();
        let dispatch_refused =
            std::thread::scope(|scope| scope.spawn(|| lease.try_dispatch().is_none()).join())
                .unwrap();
        let same_thread_dispatch = lease.try_dispatch().is_some();
        drop(lifecycle);
        let other_dispatch =
            std::thread::scope(|scope| scope.spawn(|| lease.try_dispatch().is_some()).join())
                .unwrap();
        let other_lifecycle =
            std::thread::scope(|scope| scope.spawn(|| owner.try_lifecycle().is_some()).join())
                .unwrap();
        drop(lease);
        drop(owner);
        let released = states.lock("shared-lifetime").is_ok();
        assert!(lifecycle_refused && lifecycle_reentry_refused && dispatch_refused);
        assert!(same_thread_dispatch && other_dispatch && other_lifecycle && released);
    }
}

#[cfg(all(test, unix))]
mod state_publication_owner_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    type Action = (PathBuf, Box<dyn FnOnce()>);
    thread_local! { static ACTION: std::cell::RefCell<Option<Action>> = const { std::cell::RefCell::new(None) }; }
    fn prepublish_sync(path: &Path) -> std::io::Result<()> {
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
    struct Restore {
        lock: PathBuf,
        old: PathBuf,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTION.with(|slot| {
                slot.borrow_mut().take();
            });
            if self.old.exists() {
                let _ = std::fs::remove_file(&self.lock);
                let _ = std::fs::rename(&self.old, &self.lock);
            }
        }
    }
    #[test]
    fn n40_actual_prerename_state_sync_rechecks_actor_lock_and_removes_refused_temporary_state() {
        for replaced in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let states = SenderStates::with_sync(home.path(), prepublish_sync);
            states
                .set_approved_ref("publication-owner", Some("original-ref"))
                .unwrap();
            let owner = states.lock("publication-owner").unwrap();
            let file = states.path("publication-owner").unwrap();
            let original = std::fs::read(&file).unwrap();
            let mut next = states.load("publication-owner").unwrap();
            next.approved_enrollment_ref = Some("next-ref".into());
            let lock = states.dir.join("publication-owner.lock");
            let old = lock.with_extension("held-original");
            let restore = Restore {
                lock: lock.clone(),
                old: old.clone(),
            };
            let hit = Arc::new(AtomicUsize::new(0));
            let actual = hit.clone();
            ACTION.with(|slot| {
                *slot.borrow_mut() = Some((
                    states.dir.clone(),
                    Box::new(move || {
                        actual.fetch_add(1, Ordering::SeqCst);
                        if replaced {
                            std::fs::rename(&lock, &old).unwrap();
                            std::fs::write(&lock, b"").unwrap();
                        }
                    }),
                ));
            });
            let result = states.save("publication-owner", &next, &owner);
            let visible = std::fs::read(&file).unwrap();
            let temporaries = std::fs::read_dir(&states.dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
                .count();
            drop(restore);
            let original_owner_restored = owner.owns(&states, "publication-owner");
            let loaded = states.load("publication-owner").unwrap();
            drop(owner);
            assert_eq!(
                hit.load(Ordering::SeqCst),
                1,
                "actual write_private pre-rename sync callback"
            );
            assert_eq!(temporaries, 0);
            assert!(original_owner_restored);
            if replaced {
                assert_eq!(result, Err(EnrollError::Unconfigured));
                assert!(visible == original);
            } else {
                assert_eq!(result, Ok(()));
                assert_eq!(loaded, next);
            }
        }
    }
}

#[cfg(test)]
mod state_size_tests {
    use super::*;
    #[test]
    fn n47_sender_state_read_and_save_bounds_never_turn_oversize_into_opt_out() {
        let home = tempfile::tempdir().unwrap();
        let states = SenderStates::with_sync(home.path(), |_| Ok(()));
        let agent = "state-size-fixture";
        assert_eq!(
            states.load(agent),
            Ok(SenderState::default()),
            "confirmed initial absence"
        );
        states
            .set_approved_ref(agent, Some("operator-approved-fixture"))
            .unwrap();
        let owner = states.lock(agent).unwrap();
        let approved = states.load(agent).unwrap();
        let path = states.path(agent).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut oversized = approved.clone();
        oversized.approved_enrollment_ref = Some("x".repeat(MAX_SENDER_STATE_BYTES));
        assert!(matches!(
            states.save(agent, &oversized, &owner),
            Err(EnrollError::State(_))
        ));
        assert!(
            std::fs::read(&path).unwrap() == original,
            "refused publication leaves full original bytes"
        );
        assert_eq!(states.load(agent), Ok(approved));
        let explicit_null = serde_json::to_vec(&SenderState::default()).unwrap();
        let mut at_limit = explicit_null.clone();
        at_limit.resize(MAX_SENDER_STATE_BYTES, b' ');
        std::fs::write(&path, &at_limit).unwrap();
        assert_eq!(
            states.load(agent),
            Ok(SenderState::default()),
            "valid exact-bound explicit null stays opt-out"
        );
        at_limit.push(b' ');
        std::fs::write(&path, &at_limit).unwrap();
        assert!(matches!(
            states.load(agent),
            Err(EnrollError::State("OP sender state is unreadable"))
        ));
        assert!(matches!(
            states.status_locked(agent, &owner),
            Err(EnrollError::State("OP sender state is unreadable"))
        ));
        assert!(
            std::fs::read(&path).unwrap() == at_limit,
            "oversized history retained byte-identically"
        );
        std::fs::write(&path, &original).unwrap();
        assert!(states
            .load(agent)
            .unwrap()
            .approved_enrollment_ref
            .is_some());
        drop(owner);
        states.set_approved_ref(agent, None).unwrap();
        assert_eq!(
            states.load(agent),
            Ok(SenderState::default()),
            "normal explicit opt-out still saves and loads"
        );
        assert!(std::fs::read_dir(&states.dir).unwrap().all(|entry| !entry
            .unwrap()
            .path()
            .to_string_lossy()
            .contains("tmp-")));
    }
}
