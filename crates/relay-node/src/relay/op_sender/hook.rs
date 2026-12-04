//! The opt-in hook from the session socket's `/send` into protected sends.
//!
//! Every `/send` first takes an admission under the actor's lock, after
//! settling its OP state. The journal is settled too for a keyed request
//! or an actor with an approved ref (an unkeyed send by an actor with none
//! can be no retry of a journaled operation). Signing, binding and resending
//! also require runtime-key settlement. Cached receipts and exact-original
//! outcome-only recovery do not depend on the runtime key or its settlement.
//! A fault in any storage a send depends on fails it
//! closed; an ordinary unkeyed send depends on the OP state alone. An actor
//! is in protected mode
//! when an operator has set its approved enrollment ref, or when the
//! caller's Idempotency-Key already names a journaled protected operation
//! (which stays protected even after an opt-out; opting out only affects
//! new operations). Ordinary sends hold the lock shared, so an opt-in cannot
//! interleave with them; a protected operation holds it exclusively from
//! admission through dispatch.
//!
//! In protected mode only DMs and DM-thread replies with a caller-supplied
//! Idempotency-Key are allowed; channel posts, channel-thread replies, files
//! and owner approvals are refused, and nothing ever falls back to an
//! unsigned send.

use super::enrollment::EnrollmentTransport;
use super::enrollment::{ActorLock, EnrollError, SenderStates, SharedActorLock};
use super::http::{Client, Receipt, SendError};
use super::journal::{Outbox, Prepared};
use super::KeyStore;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What a session asked to send, as the protected path needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target<'a> {
    /// A new DM to a recipient by name.
    Name(&'a str),
    /// A new DM to an exact address.
    Address(&'a str),
    /// A reply beneath an original message.
    Reply(&'a str),
}

/// The path and exact body a protected send carries, matching the
/// ordinary SDK bodies (DM `mode: "wait"`; reply text only).
pub fn request(target: &Target<'_>, text: &str) -> (String, Value) {
    match target {
        Target::Name(name) => (
            "/v1/dm".into(),
            json!({"to": name, "text": text, "mode": "wait"}),
        ),
        Target::Address(address) => ("/v1/dm".into(), json!({"address": address, "text": text})),
        Target::Reply(parent) => (
            format!("/v1/messages/{parent}/replies"),
            json!({"text": text}),
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Ordinary,
    Protected,
}

enum AdmissionLock {
    Shared { _guard: SharedActorLock },
    Exclusive(ActorLock),
}

/// One `/send`'s admission: its mode and the actor lock held for as long as
/// this value lives (shared for ordinary sends, exclusive for protected).
/// ```
/// use agent_relay_node::relay::op_sender::hook::Admission;
/// fn checked_presence(admission: &Admission) -> bool { admission.journaled() }
/// ```
/// ```compile_fail
/// use agent_relay_node::relay::op_sender::hook::Admission;
/// fn override_presence(admission: &mut Admission) { admission.journaled = false; }
/// ```
pub struct Admission {
    pub mode: Mode,
    /// The caller's key already names a journaled operation (decided under
    /// the lock): a failure from here on cannot promise that nothing of it
    /// was ever sent.
    journaled: bool,
    /// The answer claim a new operation records (`Store::socket_reply_target`
    /// at this first attempt); an existing operation keeps its own.
    pub answer: Option<super::journal::AnswerPlan>,
    private_dir: PathBuf,
    agent: String,
    request_key: Option<String>,
    lock: AdmissionLock,
}

impl Admission {
    /// Journal presence was decided under the held actor guard and is immutable.
    pub fn journaled(&self) -> bool {
        self.journaled
    }

    // Read-only journal checks may use the existing ordinary shared guard.
    // It prevents protected mutation for this actor but never grants signing,
    // state changes, preparation or dispatch authority.
    pub(crate) fn owns_ordinary_namespace(&self, private: &Path, actor: &str) -> bool {
        self.mode == Mode::Ordinary
            && !self.journaled
            && self.agent == actor
            && matches!(&self.lock, AdmissionLock::Shared { _guard }
                if _guard.owns_namespace(private, actor)
                    && _guard.owns_namespace(&self.private_dir, actor))
    }

    pub(crate) fn actor_lock(&self) -> Result<&ActorLock, SendError> {
        match &self.lock {
            AdmissionLock::Exclusive(lock) if self.mode == Mode::Protected => Ok(lock),
            _ => Err(SendError::Unconfigured),
        }
    }
}

fn lock_error(error: EnrollError) -> SendError {
    match error {
        EnrollError::Busy => SendError::Busy,
        _ => SendError::Storage,
    }
}

/// Decides the mode for one `/send` by `agent` (Core-local id) under its
/// lock, after settling. Unreadable or unsettleable state is an error,
/// never an ordinary send.
pub fn admit(
    private_dir: &Path,
    agent: &str,
    request_key: Option<&str>,
) -> Result<Admission, SendError> {
    admit_with_sync(private_dir, agent, request_key, super::sync_dir)
}

/// `admit` with an injectable directory sync (tests; platforms).
pub fn admit_with_sync(
    private_dir: &Path,
    agent: &str,
    request_key: Option<&str>,
    sync: super::SyncDir,
) -> Result<Admission, SendError> {
    admit_with_transition(private_dir, agent, request_key, sync, || {})
}

fn admit_with_transition(
    private_dir: &Path,
    agent: &str,
    request_key: Option<&str>,
    sync: super::SyncDir,
    mut after_shared: impl FnMut(),
) -> Result<Admission, SendError> {
    let states = SenderStates::with_sync(private_dir, sync);
    let outbox = Outbox::with_sync(private_dir, sync);
    let decide = |lock: AdmissionLock| -> Result<Admission, SendError> {
        // Settle everything the mode decision reads (state, journal). A
        // Windows explicitly lacks directory sync and may still send
        // ordinarily. Unexpected Unsupported on Unix is a storage failure,
        // including after a visible but unsettled opt-out. Runtime keys are
        // settled before signing/binding/resend, not before receipt recovery.
        let mut durable = true;
        let mut settled = |result: std::io::Result<()>| match result {
            Ok(()) => Ok(()),
            Err(error) if cfg!(windows) && error.kind() == std::io::ErrorKind::Unsupported => {
                durable = false;
                Ok(())
            }
            Err(_error) => {
                #[cfg(test)]
                eprintln!(
                    "[op-admit] phase=settle kind={:?} errno={:?}",
                    _error.kind(),
                    _error.raw_os_error()
                );
                Err(SendError::Storage)
            }
        };
        settled(states.settle_io())?;
        let state = states.load(agent).map_err(|_| SendError::Storage)?;
        // An unkeyed send by an actor with no approved ref can be neither
        // protected nor the retry of a journaled operation: it never
        // depends on the journal. A keyed or opted-in one does, fail-closed.
        if request_key.is_some() || state.approved_enrollment_ref.is_some() {
            settled(outbox.settle())?;
        }
        let journaled = match request_key {
            Some(key) => outbox.has_entry(agent, key)?,
            None => false,
        };
        let mode = if state.approved_enrollment_ref.is_some() || journaled {
            Mode::Protected
        } else {
            Mode::Ordinary
        };
        if mode == Mode::Protected && !durable {
            return Err(SendError::Storage);
        }
        Ok(Admission {
            mode,
            journaled,
            answer: None,
            private_dir: private_dir.to_path_buf(),
            agent: agent.to_string(),
            request_key: request_key.map(str::to_string),
            lock,
        })
    };
    // An opt-out between checks must not return an ordinary send holding
    // exclusive authority. Retry under shared admission; bound repeated
    // operator toggling rather than retaining a blocking exclusive guard.
    for _ in 0..4 {
        let shared = decide(AdmissionLock::Shared {
            _guard: states.lock_shared(agent).map_err(lock_error)?,
        })?;
        if shared.mode == Mode::Ordinary {
            return Ok(shared);
        }
        drop(shared);
        after_shared();
        let exclusive = decide(AdmissionLock::Exclusive(
            states.lock(agent).map_err(lock_error)?,
        ))?;
        if exclusive.mode == Mode::Protected {
            return Ok(exclusive);
        }
        drop(exclusive);
    }
    Err(SendError::Busy)
}

/// A protected operation prepared under its admission's exclusive lock:
/// durable as Pending (or already answered) before any claim or message POST.
/// Preparation may renew a Gate bearer binding or query an original outcome;
/// those lifecycle/recovery calls can precede a fresh message journal entry.
pub struct ProtectedOp {
    outbox: Outbox,
    client: Client,
    prepared: Prepared,
    /// Outcome-only only because the actor's own same-family binding renewal
    /// is unfinished, and allowed to finish it and send (see `dispatch`).
    resumable: bool,
    /// The request as prepared, to prepare it again under the same lock.
    source: Resume,
    /// The key named an operation already journaled before this call.
    journaled: bool,
    /// Outcome-only only because its own same-family renewal is unfinished.
    awaits_renewal: bool,
    /// Made a recovery (`recovery_only`): for the rest of its request it may
    /// only learn its original outcome, never be admitted to send.
    outcome_only: bool,
    lock: ActorLock,
}

struct Resume {
    private_dir: PathBuf,
    agent: String,
    path: String,
    body: Value,
    request_key: String,
}

/// Every local, deterministic check for a protected send, and the durable
/// Pending operation, before the caller claims anything or sends.
#[allow(clippy::too_many_arguments)]
pub fn prepare(
    admission: Admission,
    base_url: &str,
    bearer: &str,
    target: &Target<'_>,
    text: &str,
    request_key: &str,
    gate: bool,
) -> Result<ProtectedOp, SendError> {
    validate_admission(&admission, request_key)?;
    let client = Client::new(base_url, bearer).map_err(SendError::Configuration)?;
    prepare_with(admission, client, target, text, request_key, gate)
}

fn validate_admission(admission: &Admission, request_key: &str) -> Result<(), SendError> {
    admission.actor_lock()?;
    if admission.request_key.as_deref() != Some(request_key) {
        return Err(SendError::Proof(super::ProofError::InvalidField(
            "request_key",
        )));
    }
    Ok(())
}

/// `prepare` over a given client (tests use a loopback one).
pub fn prepare_with(
    admission: Admission,
    client: Client,
    target: &Target<'_>,
    text: &str,
    request_key: &str,
    gate: bool,
) -> Result<ProtectedOp, SendError> {
    validate_admission(&admission, request_key)?;
    let AdmissionLock::Exclusive(lock) = admission.lock else {
        return Err(SendError::Unconfigured);
    };
    let (path, body) = request(target, text);
    let dir = &admission.private_dir;
    let outbox = Outbox::new(dir);
    let (states, keys) = (SenderStates::new(dir), KeyStore::new(dir));
    // A fresh operation is signed by the current incarnation: a Gate bearer
    // is bound to it before anything is journaled or sent, once the request
    // itself is known to be a valid protected operation.
    if gate && !admission.journaled {
        super::check_path(&path).map_err(SendError::Proof)?;
        super::bounded(request_key, "request_key").map_err(SendError::Proof)?;
        bind_locked(&states, &keys, &admission.agent, &client, &lock)?;
    }
    #[cfg(test)]
    test_hold::wait_if_armed(dir);
    // The keyed operation is selected and checked first (origin, actor,
    // cached answer, original or changed authority) ...
    let mut prepared = outbox.prepare_locked_with(
        &states,
        &keys,
        &admission.agent,
        &path,
        &body,
        request_key,
        &client,
        &lock,
        admission.answer.clone(),
    )?;
    // ... and only a resend by the still-current incarnation needs its
    // bearer bound. A cached answer or an outcome-only lookup (which
    // relaygate allows on any valid token) never renews anything.
    if gate
        && admission.journaled
        && matches!(
            prepared,
            Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                still_bound: true,
                ..
            })
        )
    {
        let current = states
            .load(&admission.agent)
            .map_err(|_| SendError::Storage)?;
        if current.bound_bearer_sha256 != client.bearer_sha256() {
            // A valid bearer can learn an immutable original even when the
            // local runtime key is gone. New binding is a resend condition,
            // not a prerequisite for recovering an accepted/deleted result.
            if let Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                still_bound,
                ..
            }) = &mut prepared
            {
                *still_bound = false;
            }
            prepared = match outbox.dispatch_for_rebind(prepared, &client) {
                Ok(receipt) => {
                    Prepared::Done(crate::relay::op_sender::journal::Completed(Ok(receipt)))
                }
                Err(SendError::OriginalUnavailable) => {
                    Prepared::Done(crate::relay::op_sender::journal::Completed(Err(
                        SendError::OriginalUnavailable,
                    )))
                }
                // Only the canonical missing outcome reaches binding. Any
                // eventual POST still goes through current route/claim gates.
                Err(SendError::NotAccepted) => {
                    bind_locked(&states, &keys, &admission.agent, &client, &lock)?;
                    outbox.prepare_locked_with(
                        &states,
                        &keys,
                        &admission.agent,
                        &path,
                        &body,
                        request_key,
                        &client,
                        &lock,
                        admission.answer.clone(),
                    )?
                }
                Err(other) => return Err(other),
            };
        } else {
            bind_locked(&states, &keys, &admission.agent, &client, &lock)?;
        }
    }
    let awaits_renewal = admission.journaled
        && !matches!(prepared, Prepared::Done(_))
        && prepared.awaits_same_family_renewal(
            &states
                .load(&admission.agent)
                .map_err(|_| SendError::Storage)?,
        );
    let source = Resume {
        private_dir: dir.clone(),
        agent: admission.agent.clone(),
        path,
        body,
        request_key: request_key.to_string(),
    };
    let resumable = gate && awaits_renewal;
    let outcome_only = !resumable
        && !matches!(
            prepared,
            Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                still_bound: true,
                ..
            })
        );
    Ok(ProtectedOp {
        outbox,
        client,
        prepared,
        resumable,
        source,
        journaled: admission.journaled,
        awaits_renewal,
        outcome_only,
        lock,
    })
}

/// relaygate binds an incarnation to the exact bearer it was enrolled or
/// renewed with, and refuses a protected send on any other. A bearer not
/// recorded as bound is bound by renewing the current incarnation with it,
/// within the caller's exclusive admission (no second lock): the same
/// runtime key and incarnation (a different one is refused, never adopted),
/// with relaygate checking Control's current approval. Never a new key or
/// incarnation, and an ordinary Gate registration is never taken as
/// approval. Nothing to bind without an approved, enrolled incarnation.
fn bind_locked(
    states: &SenderStates,
    keys: &KeyStore,
    agent: &str,
    client: &Client,
    owner: &ActorLock,
) -> Result<(), SendError> {
    use super::enrollment::{run_locked, EnrollmentTransport as _, Operation};
    let state = states.load(agent).map_err(|_| SendError::Storage)?;
    if state.approved_enrollment_ref.is_none() || state.incarnation.is_none() {
        return Ok(());
    }
    if state.approved_enrollment_ref.as_deref()
        != state
            .incarnation
            .as_ref()
            .map(|issued| issued.approved_enrollment_ref.as_str())
    {
        return Err(SendError::Unconfigured);
    }
    match &state.pending {
        None if state.bound_bearer_sha256 == client.bearer_sha256() => return Ok(()),
        None => {}
        // An unfinished renewal is resumed with this bearer.
        Some(pending) if pending.terminal => return Err(super::http::lifecycle_error(pending)),
        Some(pending) if pending.operation == Operation::Renew => {}
        Some(_) => return Err(SendError::LifecyclePending),
    }
    // Automatic binding is continuity of the enrolled runtime key, never an
    // implicit replacement after a restore. Recovery was selected before here.
    keys.settle_io().map_err(|_| SendError::Storage)?;
    let key = keys
        .load(agent)
        .map_err(|error| bind_failure(&EnrollError::Proof(error), Some(state.pending.as_ref())))?
        .ok_or_else(|| {
            bind_failure(
                &EnrollError::State("runtime key is missing"),
                Some(state.pending.as_ref()),
            )
        })?;
    let Some(incarnation) = state.incarnation.as_ref() else {
        return Err(SendError::Unconfigured);
    };
    if key.public_key() != incarnation.runtime_public_key {
        return Err(state
            .pending
            .as_ref()
            .map(super::http::lifecycle_error)
            .unwrap_or(SendError::Unconfigured));
    }
    match run_locked(states, keys, agent, Operation::Renew, client, owner) {
        Ok(_) => Ok(()),
        // relaygate refused the bearer itself (401): the renewal stays
        // pending, and the caller may renew the Gate registration once.
        Err(EnrollError::Transport(super::TransportError::Refused(
            super::Refusal::Unauthorized,
        ))) => Err(SendError::Refused(super::Refusal::Unauthorized)),
        Err(EnrollError::Busy) => Err(SendError::Busy),
        Err(EnrollError::Unconfigured | EnrollError::NotApplicable) => Err(SendError::Unconfigured),
        // Only a durable pending operation is lifecycle work to wait for:
        // the visible state is settled first, so a pending record whose save
        // was never made durable is no such work.
        Err(error) => {
            let state = states
                .settle_io()
                .ok()
                .and_then(|()| states.load(agent).ok());
            if let Some(pending) = state
                .as_ref()
                .and_then(|state| state.pending.as_ref())
                .filter(|pending| pending.terminal)
            {
                return Err(super::http::lifecycle_error(pending));
            }
            Err(bind_failure(
                &error,
                state.as_ref().map(|state| state.pending.as_ref()),
            ))
        }
    }
}

/// Tests only: holds a protected operation after its lock-held admission,
/// before anything of it is journaled, until released.
#[cfg(test)]
pub(crate) mod test_hold {
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::Mutex;

    type Hold = (PathBuf, Sender<()>, Receiver<()>);
    static HOLDS: Mutex<Vec<Hold>> = Mutex::new(Vec::new());

    /// The next operation under `dir` signals `entered` and waits (at most
    /// 30 s) for `release`.
    pub(crate) fn arm(dir: &Path) -> (Receiver<()>, Sender<()>) {
        let (entered, entering) = channel();
        let (release, releasing) = channel();
        HOLDS
            .lock()
            .unwrap()
            .push((dir.to_path_buf(), entered, releasing));
        (entering, release)
    }

    pub(super) fn wait_if_armed(dir: &Path) {
        let hold = {
            let mut holds = HOLDS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let at = holds.iter().position(|(d, _, _)| d == dir);
            at.map(|at| holds.remove(at))
        };
        if let Some((_, entered, release)) = hold {
            let _ = entered.send(());
            let _ = release.recv_timeout(std::time::Duration::from_secs(30));
        }
    }
}

/// A binding renewal's failure, given whether a durable pending operation
/// exists (None: the state could not be settled or read). Pending: lifecycle
/// work to wait for. None pending: a missing or corrupt runtime key is an
/// unusable enrollment (never replaced); any other failure, a key or state
/// that could not be read or made durable included, is storage.
fn bind_failure(
    error: &EnrollError,
    pending: Option<Option<&super::enrollment::Pending>>,
) -> SendError {
    match (pending, error) {
        (Some(Some(pending)), _) => super::http::lifecycle_error(pending),
        (
            Some(None),
            EnrollError::State("runtime key is missing")
            | EnrollError::Proof(super::ProofError::Key(
                "unreadable runtime key" | "runtime key is too large",
            )),
        ) => SendError::Unconfigured,
        _ => SendError::Storage,
    }
}

impl ProtectedOp {
    pub(crate) fn journal_actor(&self) -> &str {
        &self.source.agent
    }

    /// The caller's key named an operation journaled before this call: an
    /// earlier attempt may already have been accepted, so no failure of
    /// this call may promise that nothing was sent.
    pub fn journaled(&self) -> bool {
        self.journaled
    }

    /// Recovery only: an operation journaled before this call is answered
    /// from its journal or its original outcome alone, never sent again, so
    /// it needs none of the checks a new send does (a reply's parent route,
    /// a binding renewal). `None` when the key names no such operation.
    pub fn recovery_only(mut self) -> Option<ProtectedOp> {
        if !self.journaled {
            return None;
        }
        if let Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
            still_bound, ..
        }) = &mut self.prepared
        {
            *still_bound = false;
        }
        self.resumable = false;
        self.awaits_renewal = false;
        self.outcome_only = true;
        Some(self)
    }

    /// A recovery: its request may never re-admit it to send (even if, say,
    /// a Gate renewal finds its reply's parent route again).
    pub fn outcome_only(&self) -> bool {
        self.outcome_only
    }

    /// The automatic answer this operation claims before an actual send:
    /// `Some(target)` when its journal entry fixed one.
    pub fn answer_plan(&self) -> Option<super::journal::AnswerPlan> {
        self.prepared.answer_plan()
    }

    /// An operation awaiting its own same-family renewal first learns its
    /// original outcome, under this lock: an accepted original (or a
    /// definite deleted one) is then answered from the journal with no
    /// destination check, renewal or claim. Otherwise it is prepared again,
    /// still awaiting, for the normal path (current checks, renewal, send).
    pub fn reconcile_awaiting(mut self) -> ProtectedOp {
        if !self.awaits_renewal {
            return self;
        }
        let prepared = std::mem::replace(
            &mut self.prepared,
            Prepared::Done(crate::relay::op_sender::journal::Completed(Err(
                SendError::InDoubt,
            ))),
        );
        match self.outbox.dispatch(prepared, &self.client) {
            Ok(receipt) => {
                self.prepared =
                    Prepared::Done(crate::relay::op_sender::journal::Completed(Ok(receipt)));
                self.awaits_renewal = false;
            }
            Err(SendError::OriginalUnavailable) => {
                self.prepared = Prepared::Done(crate::relay::op_sender::journal::Completed(Err(
                    SendError::OriginalUnavailable,
                )));
                self.awaits_renewal = false;
            }
            Err(_) => {
                let source = &self.source;
                let dir = &source.private_dir;
                match self.outbox.prepare_locked(
                    &SenderStates::new(dir),
                    &KeyStore::new(dir),
                    &source.agent,
                    &source.path,
                    &source.body,
                    &source.request_key,
                    &self.client,
                    &self.lock,
                ) {
                    // Settled meanwhile (a recorded acceptance or refusal):
                    // answered from the journal, awaiting nothing.
                    Ok(again) if again.completed() => {
                        self.prepared = again;
                        self.awaits_renewal = false;
                    }
                    Ok(again) => self.prepared = again,
                    Err(error) => {
                        self.prepared =
                            Prepared::Done(crate::relay::op_sender::journal::Completed(Err(error)));
                        self.awaits_renewal = false;
                    }
                }
            }
        }
        self
    }

    /// Answered without sending anything: from the journal, or by the
    /// original outcome alone (`still_bound` false).
    /// Not one that is outcome-only only while its own same-family renewal
    /// is unfinished: that one may yet be sent (after the renewal and the
    /// current destination checks), so it is no recovery.
    pub fn answers_without_sending(&self) -> bool {
        // A settled result (recorded acceptance or refusal) always answers.
        self.prepared.completed()
            || !self.awaits_renewal
                && !matches!(
                    self.prepared,
                    Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                        still_bound: true,
                        ..
                    })
                )
    }

    /// Already answered from the journal (a recorded acceptance or
    /// refusal): the caller must take no side effect (such as an
    /// automatic-answer claim) before returning it.
    pub fn completed(&self) -> bool {
        self.prepared.completed()
    }

    /// The network part; the actor lock is released when this returns.
    ///
    /// An operation awaiting only its actor's own same-family binding
    /// renewal first asks for its original outcome. Only when the original
    /// was never accepted is that renewal finished (same key, incarnation and
    /// approval, still under this lock) and the frozen request sent, after
    /// it has been prepared and checked again.
    pub fn dispatch(self) -> Result<Receipt, SendError> {
        self.dispatch_inner(None, None)
    }

    /// [`ProtectedOp::dispatch`], running `before_send` (the operation's
    /// answer claim) immediately before an actual send (a first send, a
    /// resend, a resumed send), never before a cached answer or an
    /// outcome lookup. Its failure sends nothing.
    pub fn dispatch_with(
        self,
        before_send: &mut dyn FnMut() -> Result<(), SendError>,
    ) -> Result<Receipt, SendError> {
        self.dispatch_inner(Some(before_send), None)
    }

    /// Reports a permanent dispatch downgrade before an outcome request can
    /// return401 and release the actor guard for Gate renewal.
    pub(crate) fn dispatch_with_recovery_observer(
        self,
        before_send: &mut dyn FnMut() -> Result<(), SendError>,
        on_outcome_only: &mut dyn FnMut(),
    ) -> Result<Receipt, SendError> {
        self.dispatch_inner(Some(before_send), Some(on_outcome_only))
    }

    fn dispatch_inner(
        mut self,
        before_send: Option<&mut dyn FnMut() -> Result<(), SendError>>,
        on_outcome_only: Option<&mut dyn FnMut()>,
    ) -> Result<Receipt, SendError> {
        if self.resumable && !self.prepared.own_renewal_allowed_now()? {
            self.resumable = false;
            self.outcome_only = true;
        }
        // Pending downgrades are observed by the journal immediately before
        // its reload/outcome lookup. Cached results need no callback at all.
        if !self.resumable {
            let result = self.outbox.dispatch_observed(
                self.prepared,
                &self.client,
                before_send,
                on_outcome_only,
            );
            // Preserve original-outcome priority: a known accepted/deleted
            // original wins without lifecycle intervention. If recovery
            // remains uncertain, expose a settled terminal renewal's
            // operator guidance rather than suggesting endless retries.
            let uncertain = matches!(&result, Err(SendError::InDoubt | SendError::Unconfigured))
                || matches!(&result, Err(SendError::OutcomeRefused(refusal))
                    if *refusal != super::Refusal::Unauthorized);
            if self.journaled && uncertain {
                let states = SenderStates::new(&self.source.private_dir);
                // Guidance is secondary to the frozen dispatch outcome.
                // Failure to settle/read cannot make a possible original unsent.
                if let Some(state) = states
                    .settle_io()
                    .ok()
                    .and_then(|()| states.load(&self.source.agent).ok())
                {
                    if let Some(pending) = state.pending.as_ref().filter(|p| p.terminal) {
                        return Err(super::http::lifecycle_error(pending));
                    }
                }
            }
            return result;
        }
        let resume = &self.source;
        match self.outbox.dispatch_for_rebind(self.prepared, &self.client) {
            // The outcome-only lookup found no accepted original.
            Err(SendError::NotAccepted) => {
                let dir = &resume.private_dir;
                let (states, keys) = (SenderStates::new(dir), KeyStore::new(dir));
                bind_locked(&states, &keys, &resume.agent, &self.client, &self.lock)?;
                let again = self.outbox.prepare_locked(
                    &states,
                    &keys,
                    &resume.agent,
                    &resume.path,
                    &resume.body,
                    &resume.request_key,
                    &self.client,
                    &self.lock,
                )?;
                if !matches!(
                    again,
                    Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                        still_bound: true,
                        ..
                    })
                ) {
                    return Err(SendError::Unconfigured);
                }
                self.outbox
                    .dispatch_observed(again, &self.client, before_send, on_outcome_only)
            }
            other => other,
        }
    }
}

// Protected-mode tests need real directory sync, which protected mode
// requires and which is Unsupported off Unix (where protected mode is
// refused instead: see `op_sender::tests` and the injected `test_sync`
// cases). They are compiled and run on Unix only.
#[cfg(all(test, unix))]
mod tests {
    use super::super::http::tests::{enrolled, enrollment_answer, fake_engine};
    use super::*;

    #[test]
    fn n19_ordinary_namespace_rejects_same_path_directory_and_lock_replacements() {
        let home = tempfile::tempdir().unwrap();
        let private = home.path().join("private");
        let moved = home.path().join("previous-private");
        let admission = admit(&private, "local-1", None).unwrap();
        assert!(admission.owns_ordinary_namespace(&private, "local-1"));
        assert!(!admission.owns_ordinary_namespace(&private, "other-actor"));
        std::fs::rename(&private, &moved).unwrap();
        let replacement = admit(&private, "local-1", None).unwrap();
        assert!(
            !admission.owns_ordinary_namespace(&private, "local-1"),
            "same spelling now names a different physical directory"
        );
        assert!(
            !admission.owns_ordinary_namespace(&moved, "local-1"),
            "moving the old directory does not authorize a new namespace alias"
        );
        assert!(replacement.owns_ordinary_namespace(&private, "local-1"));
        drop(replacement);
        let stable = admit(&private, "local-1", None).unwrap();
        std::fs::rename(private.join("op-sender-state"), private.join("old-state")).unwrap();
        let new_lock = admit(&private, "local-1", None).unwrap();
        assert!(
            !stable.owns_ordinary_namespace(&private, "local-1"),
            "the directory is unchanged but the held actor lock is not its current lock"
        );
        assert!(new_lock.owns_ordinary_namespace(&private, "local-1"));
        let mut wrong_mode = new_lock;
        wrong_mode.mode = Mode::Protected;
        assert!(!wrong_mode.owns_ordinary_namespace(&private, "local-1"));
        drop((wrong_mode, stable, admission));
    }

    #[test]
    fn n19_ordinary_namespace_rejects_symlink_repoint_after_actual_admission() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let a = home.path().join("a");
        let b = home.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let alias = home.path().join("private");
        symlink(&a, &alias).unwrap();
        let admission = admit(&alias, "local-1", None).unwrap();
        assert!(admission.owns_ordinary_namespace(&alias, "local-1"));
        assert!(admission.owns_ordinary_namespace(&a, "local-1"));
        std::fs::remove_file(&alias).unwrap();
        symlink(&b, &alias).unwrap();
        let replacement = admit(&alias, "local-1", None).unwrap();
        assert!(
            !admission.owns_ordinary_namespace(&alias, "local-1"),
            "both current path spellings resolving to B cannot prove the held lock in A"
        );
        assert!(!admission.owns_ordinary_namespace(&b, "local-1"));
        assert!(replacement.owns_ordinary_namespace(&alias, "local-1"));
        std::fs::remove_file(&alias).unwrap();
        assert!(!replacement.owns_ordinary_namespace(&alias, "local-1"));
        drop((replacement, admission));
    }

    #[test]
    fn n19_ordinary_namespace_fifo_rebind_refuses_without_a_writer_and_restores_exact_scope() {
        use std::os::unix::ffi::OsStrExt as _;
        let Some(home) = super::super::fifo_test_child::home(concat!(
            module_path!(),
            "::",
            "n19_ordinary_namespace_fifo_rebind_refuses_without_a_writer_and_restores_exact_scope"
        )) else {
            return;
        };
        let private = home.join("private");
        let moved = home.join("original-private");
        let admission = admit(&private, "local-1", None).unwrap();
        assert!(admission.owns_ordinary_namespace(&private, "local-1"));
        std::fs::rename(&private, &moved).unwrap();
        let path = std::ffi::CString::new(private.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        // Only this exact, reaped child can be stopped by the parent's finite
        // watchdog. No writer/rescue opens the FIFO or manufactures success.
        super::super::fifo_test_child::loading(&home);
        assert!(!admission.owns_ordinary_namespace(&private, "local-1"));
        use std::os::unix::fs::FileTypeExt as _;
        assert!(std::fs::symlink_metadata(&private)
            .unwrap()
            .file_type()
            .is_fifo());
        std::fs::remove_file(&private).unwrap();
        std::fs::rename(&moved, &private).unwrap();
        assert!(
            admission.owns_ordinary_namespace(&private, "local-1"),
            "identical retained directory/actor lock restored, not a guessed new namespace"
        );
        let states = SenderStates::new(&private);
        assert!(
            matches!(states.lock("local-1"), Err(EnrollError::Busy)),
            "actual shared admission still excludes the independent exclusive lock"
        );
        drop(admission);
        let fresh = admit(&private, "local-1", None).unwrap();
        assert!(fresh.owns_ordinary_namespace(&private, "local-1"));
        drop(fresh);
        super::super::fifo_test_child::complete(&home);
    }

    #[test]
    fn opting_out_between_shared_and_exclusive_checks_returns_shared_ordinary_admission() {
        let (url, _seen) = fake_engine(dm_answer());
        let (folder, states, _keys, _client) = enrolled(&url);
        let admission = admit_with_transition(
            folder.path(),
            "local-1",
            None,
            super::super::sync_dir,
            || states.set_approved_ref("local-1", None).unwrap(),
        )
        .unwrap();
        assert_eq!(admission.mode, Mode::Ordinary);
        assert!(matches!(admission.lock, AdmissionLock::Shared { .. }));
        let second = states
            .lock_shared("local-1")
            .expect("ordinary sends coexist under shared locks");
        drop(second);
        drop(admission);
    }

    fn dm_answer() -> super::super::http::tests::Responder {
        Box::new(|r| match r.path.as_str() {
            "/v1/dm" => Some((
                201,
                json!({"ok": true, "data": {"id": "77", "message": {"id": "77"}}}).to_string(),
            )),
            _ => enrollment_answer(r),
        })
    }

    #[test]
    fn admission_follows_the_settled_ref_and_existing_journal_keys() {
        let (url, _seen) = fake_engine(dm_answer());
        let (folder, states, _keys, client) = enrolled(&url);
        let dir = folder.path();
        assert_eq!(admit(dir, "local-9", None).unwrap().mode, Mode::Ordinary);
        assert_eq!(admit(dir, "local-1", None).unwrap().mode, Mode::Protected);
        // A protected operation under key k1, then an opt-out.
        let op = prepare_with(
            admit(dir, "local-1", Some("k1")).unwrap(),
            client,
            &Target::Name("w"),
            "hi",
            "k1",
            false,
        )
        .unwrap();
        assert_eq!(op.dispatch().unwrap().message_id, "77");
        states.set_approved_ref("local-1", None).unwrap();
        // New operations are ordinary again; the journaled key stays protected.
        assert_eq!(
            admit(dir, "local-1", Some("k2")).unwrap().mode,
            Mode::Ordinary
        );
        assert_eq!(
            admit(dir, "local-1", Some("k1")).unwrap().mode,
            Mode::Protected
        );
    }

    #[test]
    fn an_ordinary_admission_blocks_an_opt_in_and_a_protected_one_blocks_everything() {
        let (url, _seen) = fake_engine(dm_answer());
        let (folder, states, _keys, _client) = enrolled(&url);
        let dir = folder.path();
        states.set_approved_ref("local-1", None).unwrap();
        let ordinary = admit(dir, "local-1", None).unwrap();
        assert_eq!(ordinary.mode, Mode::Ordinary);
        // Another ordinary send may run beside it...
        assert!(admit(dir, "local-1", None).is_ok());
        // ...but an opt-in cannot land while it is in flight.
        assert_eq!(
            states.set_approved_ref("local-1", Some("enrollment-test")),
            Err(EnrollError::Busy)
        );
        drop(ordinary);
        states
            .set_approved_ref("local-1", Some("enrollment-test"))
            .unwrap();
        let protected = admit(dir, "local-1", None).unwrap();
        assert_eq!(protected.mode, Mode::Protected);
        assert!(matches!(admit(dir, "local-1", None), Err(SendError::Busy)));
    }

    #[test]
    fn changing_an_ordinary_admissions_mode_does_not_grant_an_exclusive_lock() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, states, _keys, client) = enrolled(&url);
        states.set_approved_ref("local-1", None).unwrap();
        let mut admission = admit(folder.path(), "local-1", Some("forged")).unwrap();
        admission.mode = Mode::Protected;
        let before = seen.lock().unwrap().len();
        assert!(matches!(
            prepare_with(admission, client, &Target::Name("w"), "hi", "forged", false),
            Err(SendError::Unconfigured)
        ));
        assert_eq!(seen.lock().unwrap().len(), before);
        assert!(!Outbox::new(folder.path())
            .has_entry("local-1", "forged")
            .unwrap());
    }

    #[test]
    fn a_terminal_renewal_requires_explicit_operator_recovery() {
        use std::sync::{
            atomic::{AtomicBool, Ordering::SeqCst},
            Arc,
        };
        let refuse = Arc::new(AtomicBool::new(false));
        let armed = refuse.clone();
        let (url, seen) = fake_engine(Box::new(move |r| {
            if armed.load(SeqCst) && r.path == "/v1/agent/sender-incarnation/challenge" {
                super::super::http::tests::fail(409, "sender_incarnation_stale")
            } else {
                enrollment_answer(r)
            }
        }));
        let (folder, states, _keys, _) = enrolled(&url);
        refuse.store(true, SeqCst);
        let attempt = || {
            prepare_with(
                admit(folder.path(), "local-1", Some("terminal")).unwrap(),
                Client::loopback_for_tests(&url, "at_changed"),
                &Target::Name("w"),
                "hi",
                "terminal",
                true,
            )
        };
        assert!(matches!(attempt(), Err(SendError::LifecycleTerminal)));
        assert!(states.load("local-1").unwrap().pending.unwrap().terminal);
        let before = seen.lock().unwrap().len();
        assert!(matches!(attempt(), Err(SendError::LifecycleTerminal)));
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "no automatic abandon or replacement"
        );
        assert_eq!(
            states.abandon_pending("local-1").unwrap(),
            Some(super::super::Operation::Renew)
        );
    }

    #[test]
    fn an_admission_cannot_prepare_a_different_key() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, _, _, client) = enrolled(&url);
        let before = seen.lock().unwrap().len();
        assert!(matches!(
            prepare_with(
                admit(folder.path(), "local-1", Some("one")).unwrap(),
                client,
                &Target::Name("w"),
                "hi",
                "two",
                false
            ),
            Err(SendError::Proof(_))
        ));
        assert_eq!(seen.lock().unwrap().len(), before);
        assert!(!Outbox::new(folder.path())
            .has_entry("local-1", "two")
            .unwrap());
    }

    // CORE2DD-9: a bearer to bind but no runtime key (and nothing pending):
    // an unusable enrollment, with no challenge, enrollment or send, no
    // pending operation and no replacement key.
    #[test]
    fn a_missing_runtime_key_is_an_unusable_enrollment_not_a_pending_one() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, states, _keys, _client) = enrolled(&url);
        let dir = folder.path();
        let keys = dir.join("op-sender-keys");
        for entry in std::fs::read_dir(&keys).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        let before = seen.lock().unwrap().len();
        let result = prepare_with(
            admit(dir, "local-1", Some("k9")).unwrap(),
            Client::loopback_for_tests(&url, "at_changed"),
            &Target::Name("w"),
            "hi",
            "k9",
            true,
        );
        assert!(matches!(result, Err(SendError::Unconfigured)));
        assert_eq!(seen.lock().unwrap().len(), before, "no request");
        assert!(states.load("local-1").unwrap().pending.is_none());
        assert_eq!(std::fs::read_dir(&keys).unwrap().count(), 0, "no new key");
    }

    // COREB212-6: an unreadable (corrupt) runtime key, nothing pending: an
    // unusable enrollment too, with no request, no pending operation, and
    // the key file left as it is.
    #[test]
    fn an_unreadable_runtime_key_is_an_unusable_enrollment_not_a_pending_one() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, states, _keys, _client) = enrolled(&url);
        let dir = folder.path();
        let keys = dir.join("op-sender-keys");
        let files: Vec<_> = std::fs::read_dir(&keys)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        for file in &files {
            std::fs::write(file, b"not a pkcs8 key").unwrap();
        }
        let before = seen.lock().unwrap().len();
        let result = prepare_with(
            admit(dir, "local-1", Some("k10")).unwrap(),
            Client::loopback_for_tests(&url, "at_changed"),
            &Target::Name("w"),
            "hi",
            "k10",
            true,
        );
        assert!(
            matches!(result, Err(SendError::Unconfigured)),
            "{:?}",
            result.err()
        );
        assert_eq!(seen.lock().unwrap().len(), before, "no request");
        assert!(states.load("local-1").unwrap().pending.is_none());
        for file in &files {
            assert_eq!(
                std::fs::read(file).unwrap(),
                b"not a pkcs8 key",
                "key untouched"
            );
        }
    }

    #[test]
    fn n39_oversized_regular_runtime_key_is_unusable_without_transport_or_replacement() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, states, _keys, _client) = enrolled(&url);
        let dir = folder.path();
        let files = std::fs::read_dir(dir.join("op-sender-keys"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 1);
        let oversized = vec![b'x'; 65537];
        std::fs::write(&files[0], &oversized).unwrap();
        let before = seen.lock().unwrap().len();
        let result = prepare_with(
            admit(dir, "local-1", Some("oversized-runtime-key")).unwrap(),
            Client::loopback_for_tests(&url, "at_changed"),
            &Target::Name("w"),
            "hi",
            "oversized-runtime-key",
            true,
        );
        let pending = states.load("local-1").unwrap().pending;
        let calls = seen.lock().unwrap().len() - before;
        let key_bytes = std::fs::read(&files[0]).unwrap();
        let journaled = Outbox::new(dir).has_entry("local-1", "oversized-runtime-key");
        drop(seen);
        assert!(matches!(result, Err(SendError::Unconfigured)));
        assert!(pending.is_none());
        assert_eq!(calls, 0, "no challenge, enrollment or send");
        assert!(key_bytes == oversized, "malformed key is not replaced");
        assert_eq!(journaled, Ok(false));
    }

    // CORED3-4: only missing or corrupt key material is an unusable
    // enrollment; a key or state that could not be read or made durable is
    // storage; lifecycle work only when a pending operation is durable.
    #[test]
    fn binding_failures_are_classified_by_their_cause_and_durable_pending_state() {
        use super::super::ProofError;
        let durable = EnrollError::Proof(ProofError::Key("runtime key could not be made durable"));
        let unread = EnrollError::Proof(ProofError::Key("runtime key could not be read"));
        let corrupt = EnrollError::Proof(ProofError::Key("unreadable runtime key"));
        let missing = EnrollError::State("runtime key is missing");
        let oversized = EnrollError::Proof(ProofError::Key("runtime key is too large"));
        assert_eq!(bind_failure(&durable, Some(None)), SendError::Storage);
        assert_eq!(bind_failure(&unread, Some(None)), SendError::Storage);
        assert_eq!(bind_failure(&corrupt, Some(None)), SendError::Unconfigured);
        assert_eq!(bind_failure(&missing, Some(None)), SendError::Unconfigured);
        assert_eq!(
            bind_failure(&oversized, Some(None)),
            SendError::Unconfigured
        );
        assert_eq!(bind_failure(&oversized, None), SendError::Storage);
        // Pending state that could not be settled is no lifecycle work.
        assert_eq!(bind_failure(&missing, None), SendError::Storage);
        let mut pending = super::super::enrollment::Pending {
            operation: super::super::Operation::Renew,
            enrollment_request_id: "classification".into(),
            approved_enrollment_ref: "approved".into(),
            runtime_public_key: "public".into(),
            expected_current_id: None,
            challenge: None,
            signature: None,
            retired: false,
            terminal: false,
        };
        assert_eq!(
            bind_failure(&durable, Some(Some(&pending))),
            SendError::LifecycleUnsigned
        );
        pending.signature = Some("saved-signature".into());
        assert_eq!(
            bind_failure(&durable, Some(Some(&pending))),
            SendError::LifecyclePending
        );
        assert_eq!(
            bind_failure(&oversized, Some(Some(&pending))),
            SendError::LifecyclePending
        );
        pending.terminal = true;
        assert_eq!(
            bind_failure(&durable, Some(Some(&pending))),
            SendError::LifecycleTerminal
        );
        pending.operation = super::super::Operation::Retire;
        pending.signature = None;
        assert_eq!(
            bind_failure(&durable, Some(Some(&pending))),
            SendError::LifecyclePending
        );
    }

    // COREF828-9: a settled result (here a recorded acceptance) answers
    // without sending even when the operation was left marked as awaiting
    // its renewal (as after a reprepare that settled it).
    #[test]
    fn a_settled_result_always_answers_without_sending() {
        let (url, _seen) = fake_engine(dm_answer());
        let (folder, _states, _keys, client) = enrolled(&url);
        let dir = folder.path();
        let op = prepare_with(
            admit(dir, "local-1", Some("k-settled")).unwrap(),
            Client::loopback_for_tests(&url, "at_test"),
            &Target::Name("w"),
            "hi",
            "k-settled",
            false,
        )
        .unwrap();
        assert_eq!(op.dispatch().unwrap().message_id, "77");
        let mut again = prepare_with(
            admit(dir, "local-1", Some("k-settled")).unwrap(),
            client,
            &Target::Name("w"),
            "hi",
            "k-settled",
            false,
        )
        .unwrap();
        assert!(again.completed());
        again.awaits_renewal = true;
        assert!(again.answers_without_sending());
    }

    #[test]
    fn unreadable_state_is_an_error_never_an_ordinary_send() {
        let folder = tempfile::tempdir().unwrap();
        SenderStates::new(folder.path())
            .set_approved_ref("local-2", None)
            .unwrap();
        std::fs::write(
            folder.path().join("op-sender-state/local-2.json"),
            b"not json",
        )
        .unwrap();
        assert!(matches!(
            admit(folder.path(), "local-2", None),
            Err(SendError::Storage)
        ));
    }

    #[test]
    fn bodies_match_the_ordinary_sdk_shapes() {
        assert_eq!(
            request(&Target::Name("alice"), "hi"),
            (
                "/v1/dm".into(),
                json!({"to": "alice", "text": "hi", "mode": "wait"})
            )
        );
        assert_eq!(
            request(&Target::Address("alice@node"), "hi"),
            (
                "/v1/dm".into(),
                json!({"address": "alice@node", "text": "hi"})
            )
        );
        assert_eq!(
            request(&Target::Reply("42"), "hi"),
            ("/v1/messages/42/replies".into(), json!({"text": "hi"}))
        );
    }

    #[test]
    fn deterministic_failures_happen_in_prepare_before_any_network() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, _states, _keys, client) = enrolled(&url);
        let dir = folder.path();
        let before = seen.lock().unwrap().len();
        // Plain-HTTP base: refused by the production client constructor.
        assert!(matches!(
            prepare(
                admit(dir, "local-1", Some("k3")).unwrap(),
                &url,
                "at_test",
                &Target::Name("w"),
                "x",
                "k3",
                false
            ),
            Err(SendError::Configuration(
                super::super::http::ClientConfigurationError::InvalidOrigin
            ))
        ));
        // Non-numeric parent: not a proof operation.
        assert!(matches!(
            prepare_with(
                admit(dir, "local-1", Some("k4")).unwrap(),
                client,
                &Target::Reply("abc"),
                "x",
                "k4",
                false
            ),
            Err(SendError::Proof(_))
        ));
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "no request before dispatch"
        );
    }

    fn unsupported(_: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no directory sync here",
        ))
    }

    #[test]
    fn unexpected_unsupported_directory_sync_cannot_downgrade_to_ordinary() {
        let (url, _seen) = fake_engine(dm_answer());
        let (folder, states, _keys, _client) = enrolled(&url);
        let dir = folder.path();
        // This test module runs on Unix: Unsupported is unexpected here,
        // rather than evidence of Windows's explicitly weaker policy.
        assert!(matches!(
            admit_with_sync(dir, "local-9", None, unsupported),
            Err(SendError::Storage)
        ));
        // ...a protected actor is refused rather than sent unsigned.
        assert!(matches!(
            admit_with_sync(dir, "local-1", None, unsupported),
            Err(SendError::Storage)
        ));
        let _ = states;
    }

    #[test]
    fn an_opt_out_visible_before_failed_directory_sync_stays_closed() {
        fn after_opt_out(dir: &Path) -> std::io::Result<()> {
            let state = std::fs::read(dir.join("local-1.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
            if state.is_some_and(|s| s["approved_enrollment_ref"].is_null()) {
                unsupported(dir)
            } else {
                super::super::sync_dir(dir)
            }
        }
        let (url, seen) = fake_engine(dm_answer());
        let (folder, states, _keys, _client) = enrolled(&url);
        let broken = SenderStates::with_sync(folder.path(), after_opt_out);
        assert!(broken.set_approved_ref("local-1", None).is_err());
        assert!(
            states
                .load("local-1")
                .unwrap()
                .approved_enrollment_ref
                .is_none(),
            "rename was visible"
        );
        let before = seen.lock().unwrap().len();
        assert!(matches!(
            admit_with_sync(folder.path(), "local-1", None, after_opt_out),
            Err(SendError::Storage)
        ));
        assert_eq!(seen.lock().unwrap().len(), before, "no unsigned HTTP");
        assert_eq!(
            admit(folder.path(), "local-1", None).unwrap().mode,
            Mode::Ordinary,
            "successful settlement permits explicit opt-out"
        );
    }

    #[test]
    fn a_journal_lookup_that_cannot_tell_is_an_error_not_absence() {
        let (url, _seen) = fake_engine(dm_answer());
        let (folder, states, _keys, _client) = enrolled(&url);
        let dir = folder.path();
        states.set_approved_ref("local-1", None).unwrap();
        let outbox_dir = dir.join("op-sender-outbox");
        std::fs::create_dir_all(&outbox_dir).unwrap();
        // Real absence: ordinary.
        assert_eq!(
            admit(dir, "local-1", Some("kx")).unwrap().mode,
            Mode::Ordinary
        );
        // A non-directory where the journal should be: the entry's existence
        // cannot be told (for any user, root or a capability included).
        std::fs::remove_dir(&outbox_dir).unwrap();
        std::fs::write(&outbox_dir, b"not a directory").unwrap();
        let outcome = admit(dir, "local-1", Some("kx")).map(|a| a.mode);
        std::fs::remove_file(&outbox_dir).unwrap();
        assert!(matches!(outcome, Err(SendError::Storage)), "{outcome:?}");
    }

    #[test]
    fn a_send_answered_from_the_journal_is_completed_before_any_side_effect() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, _states, _keys, client) = enrolled(&url);
        let dir = folder.path();
        let op = prepare_with(
            admit(dir, "local-1", Some("k9")).unwrap(),
            client,
            &Target::Name("w"),
            "hi",
            "k9",
            false,
        )
        .unwrap();
        assert!(!op.completed(), "a new operation is ready, not completed");
        assert_eq!(op.dispatch().unwrap().message_id, "77");
        let sends = seen.lock().unwrap().len();
        let client = super::super::http::Client::loopback_for_tests(&url, "at_test");
        let again = prepare_with(
            admit(dir, "local-1", Some("k9")).unwrap(),
            client,
            &Target::Name("w"),
            "hi",
            "k9",
            false,
        )
        .unwrap();
        assert!(again.completed(), "the recorded acceptance is completed");
        assert_eq!(again.dispatch().unwrap().message_id, "77");
        assert_eq!(
            seen.lock().unwrap().len(),
            sends,
            "no network for a completed operation"
        );
    }

    #[test]
    fn public_prepare_checks_ordinary_mode_and_key_before_constructing_a_client() {
        let folder = tempfile::tempdir().unwrap();
        let ordinary = admit(folder.path(), "ordinary", None).unwrap();
        assert!(matches!(
            prepare(
                ordinary,
                "not a URL",
                "",
                &Target::Name("alice"),
                "text",
                "key",
                false
            ),
            Err(SendError::Unconfigured)
        ));
        let mut shared = admit(folder.path(), "ordinary", Some("key")).unwrap();
        shared.mode = Mode::Protected;
        assert!(matches!(
            prepare(
                shared,
                "not a URL",
                "",
                &Target::Name("alice"),
                "text",
                "key",
                false
            ),
            Err(SendError::Unconfigured)
        ));
        let (url, seen) = fake_engine(dm_answer());
        let (folder, _states, _keys, _client) = enrolled(&url);
        let before = seen.lock().unwrap().len();
        assert!(matches!(
            prepare(
                admit(folder.path(), "local-1", Some("key")).unwrap(),
                "not a URL",
                "",
                &Target::Name("alice"),
                "text",
                "other-key",
                false
            ),
            Err(SendError::Proof(super::super::ProofError::InvalidField(
                "request_key"
            )))
        ));
        assert!(matches!(
            prepare(
                admit(folder.path(), "local-1", Some("key")).unwrap(),
                "not a URL",
                "",
                &Target::Name("alice"),
                "text",
                "key",
                false
            ),
            Err(SendError::Configuration(_))
        ));
        assert_eq!(seen.lock().unwrap().len(), before);
    }

    #[test]
    fn protected_wrapper_reloads_a_cached_answer_before_requiring_a_callback() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let mut admission = admit(folder.path(), "local-1", Some("stale-wrapper")).unwrap();
        admission.answer = Some(super::super::journal::AnswerPlan {
            target: Some("42".into()),
            pre_queue: false,
        });
        let (path, body) = request(&Target::Name("alice"), "text");
        let first = outbox
            .prepare_locked_with(
                &states,
                &keys,
                "local-1",
                &path,
                &body,
                "stale-wrapper",
                &client,
                admission.actor_lock().unwrap(),
                admission.answer.clone(),
            )
            .unwrap();
        let stale = prepare_with(
            admission,
            Client::loopback_for_tests(&url, "at_test"),
            &Target::Name("alice"),
            "text",
            "stale-wrapper",
            false,
        )
        .unwrap();
        let receipt = outbox
            .dispatch_with(first, &client, &mut || Ok(()))
            .unwrap();
        assert_eq!(stale.dispatch().unwrap(), receipt);
        let before = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/v1/dm")
            .count();
        assert_eq!(before, 1);
        let mut pending = admit(folder.path(), "local-1", Some("pending-wrapper")).unwrap();
        pending.answer = Some(super::super::journal::AnswerPlan {
            target: Some("43".into()),
            pre_queue: false,
        });
        let pending = prepare_with(
            pending,
            client,
            &Target::Name("alice"),
            "text",
            "pending-wrapper",
            false,
        )
        .unwrap();
        assert_eq!(pending.dispatch(), Err(SendError::AnswerUnknown));
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|r| r.path == "/v1/dm")
                .count(),
            before
        );
    }

    #[test]
    fn explicit_recovery_clears_renewal_and_notifies_once_before_original_lookup() {
        let (url, seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            "/v1/agent/sender-incarnation/outcome" => Some((
                200,
                json!({"ok":true,"data":{"status":"missing"}}).to_string(),
            )),
            "/v1/dm" => panic!("recovery cannot POST"),
            _ => enrollment_answer(r),
        }));
        let (folder, _states, _keys, _) = enrolled(&url);
        let prepare = || {
            prepare_with(
                admit(folder.path(), "local-1", Some("recovery-once")).unwrap(),
                Client::loopback_for_tests(&url, "at_test"),
                &Target::Name("worker"),
                "hi",
                "recovery-once",
                false,
            )
            .unwrap()
        };
        // The first admitted operation is journaled but has never dispatched.
        drop(prepare());
        let mut pending = prepare();
        assert!(pending.journaled());
        // Control the flags of a same-family renewal without manufacturing
        // a successful renewal or bypassing any journal/transport check.
        pending.awaits_renewal = true;
        pending.resumable = true;
        assert!(!pending.answers_without_sending());
        let recovery = pending.recovery_only().unwrap();
        assert!(recovery.answers_without_sending());
        assert!(recovery.outcome_only());
        let mut claims = 0;
        let mut notifications = 0;
        assert_eq!(
            recovery.dispatch_with_recovery_observer(
                &mut || {
                    claims += 1;
                    Ok(())
                },
                &mut || {
                    notifications += 1;
                },
            ),
            Err(SendError::Unconfigured)
        );
        assert_eq!((claims, notifications), (0, 1));
        let calls = seen.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                .count(),
            1
        );
        assert!(!calls.iter().any(|r| r.path == "/v1/dm"));
    }

    #[test]
    fn automatic_binding_never_changes_the_issued_approval_but_cached_own_receipts_survive() {
        let (url, seen) = fake_engine(dm_answer());
        let (folder, states, keys, client) = enrolled(&url);
        let cached = prepare_with(
            admit(folder.path(), "local-1", Some("ref-cached")).unwrap(),
            client,
            &Target::Name("worker"),
            "hi",
            "ref-cached",
            false,
        )
        .unwrap()
        .dispatch()
        .unwrap();
        let issued = states.load("local-1").unwrap().incarnation.unwrap();
        states
            .set_approved_ref("local-1", Some("new-configured-approval"))
            .unwrap();
        let frozen = states.load("local-1").unwrap();
        let before = seen.lock().unwrap().len();
        assert!(matches!(
            prepare_with(
                admit(folder.path(), "local-1", Some("ref-new")).unwrap(),
                Client::loopback_for_tests(&url, "at_changed"),
                &Target::Name("worker"),
                "hi",
                "ref-new",
                true
            ),
            Err(SendError::Unconfigured)
        ));
        assert_eq!(states.load("local-1").unwrap(), frozen);
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "no automatic challenge, renewal, or send"
        );
        let recovered = prepare_with(
            admit(folder.path(), "local-1", Some("ref-cached")).unwrap(),
            Client::loopback_for_tests(&url, "at_changed"),
            &Target::Name("worker"),
            "hi",
            "ref-cached",
            true,
        )
        .unwrap()
        .dispatch()
        .unwrap();
        assert_eq!(recovered, cached);
        assert_eq!(seen.lock().unwrap().len(), before);
        // The explicit lifecycle API can still renew under the new operator input.
        let renewed = super::super::enrollment::run(
            &states,
            &keys,
            "local-1",
            super::super::Operation::Renew,
            &Client::loopback_for_tests(&url, "at_changed"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(renewed.id, issued.id);
        assert_eq!(renewed.approved_enrollment_ref, "new-configured-approval");
    }
    #[test]
    fn n10_lost_key_preserves_unsigned_or_signed_renewal_guidance_without_transport() {
        use super::super::http::tests::fail;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for signed in [false, true] {
            for damage in ["missing", "corrupt", "wrong"] {
                let phase = Arc::new(AtomicUsize::new(0));
                let active = phase.clone();
                let (url, seen) = fake_engine(Box::new(move |request| {
                    if active.load(Ordering::SeqCst) != 0
                        && ((!signed && request.path.ends_with("/challenge"))
                            || (signed && request.path.ends_with("/enroll")))
                    {
                        return fail(503, "unavailable");
                    }
                    enrollment_answer(request)
                }));
                let (folder, states, keys, _client) = enrolled(&url);
                phase.store(1, Ordering::SeqCst);
                let changed = || Client::loopback_for_tests(&url, "at_new_bearer");
                let expected = if signed {
                    SendError::LifecyclePending
                } else {
                    SendError::LifecycleUnsigned
                };
                let first = prepare_with(
                    admit(folder.path(), "local-1", Some("n10-renew-one")).unwrap(),
                    changed(),
                    &Target::Name("w"),
                    "hi",
                    "n10-renew-one",
                    true,
                );
                assert!(matches!(first, Err(ref error) if error == &expected));
                let prior = states.load("local-1").unwrap();
                assert_eq!(prior.pending.as_ref().unwrap().signature.is_some(), signed);
                assert!(!prior.pending.as_ref().unwrap().terminal);
                let path = folder.path().join("op-sender-keys/local-1.pkcs8");
                match damage {
                    "missing" => keys.remove("local-1").unwrap(),
                    "corrupt" => std::fs::write(&path, b"not a pkcs8 key").unwrap(),
                    _ => {
                        keys.remove("local-1").unwrap();
                        keys.create("local-1").unwrap();
                    }
                }
                let bytes = std::fs::read(&path).ok();
                let count = seen.lock().unwrap().len();
                let next = prepare_with(
                    admit(folder.path(), "local-1", Some("n10-renew-two")).unwrap(),
                    changed(),
                    &Target::Name("w"),
                    "hi",
                    "n10-renew-two",
                    true,
                );
                assert!(
                    matches!(next, Err(ref error) if error == &expected),
                    "{damage}/signed={signed}"
                );
                assert_eq!(
                    seen.lock().unwrap().len(),
                    count,
                    "no challenge, binding, outcome or POST on lost-key classification"
                );
                assert_eq!(states.load("local-1").unwrap(), prior);
                assert_eq!(
                    std::fs::read(&path).ok(),
                    bytes,
                    "no key creation/replacement"
                );
                if signed {
                    assert!(
                        states.abandon_pending("local-1").is_err(),
                        "signed uncertain renewal cannot be abandoned"
                    );
                } else {
                    assert_eq!(
                        states.abandon_pending("local-1").unwrap(),
                        Some(super::super::Operation::Renew)
                    );
                }
            }
        }
    }

    #[test]
    fn n46_prepare_keeps_known_original_outcomes_when_later_state_reads_fail() {
        use std::sync::{Arc, Mutex};
        struct Restore {
            path: std::path::PathBuf,
            backup: std::path::PathBuf,
        }
        impl Restore {
            fn restore(&self) {
                if self.backup.exists() {
                    std::fs::remove_dir(&self.path).unwrap();
                    std::fs::rename(&self.backup, &self.path).unwrap();
                }
            }
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                self.restore();
            }
        }
        for accepted in [true, false] {
            let fault: Arc<Mutex<Option<(std::path::PathBuf, std::path::PathBuf)>>> =
                Arc::default();
            let at_outcome = fault.clone();
            let (url, seen) = fake_engine(Box::new(move |request| {
                if request.path == "/v1/agent/sender-incarnation/outcome" {
                    let (path, backup) = at_outcome.lock().unwrap().take().unwrap();
                    std::fs::rename(&path, &backup).unwrap();
                    std::fs::create_dir(&path).unwrap();
                    if accepted {
                        super::super::http::tests::ok(serde_json::json!({
                            "status":"accepted", "message_id":"500000000000000009",
                            "outcome":{"id":"500000000000000009"}
                        }))
                    } else {
                        super::super::http::tests::fail(410, "sender_original_unavailable")
                    }
                } else {
                    enrollment_answer(request)
                }
            }));
            let (folder, states, _keys, client) = enrolled(&url);
            let original = states.load("local-1").unwrap();
            let initial = prepare_with(
                admit(folder.path(), "local-1", Some("n46-known-original")).unwrap(),
                client,
                &Target::Name("w"),
                "hi",
                "n46-known-original",
                false,
            )
            .unwrap();
            drop(initial); // A real durable Pending, never dispatched.
            let restore = Restore {
                path: folder.path().join("op-sender-state/local-1.json"),
                backup: folder.path().join("op-sender-state/local-1.original"),
            };
            *fault.lock().unwrap() = Some((restore.path.clone(), restore.backup.clone()));
            let before = seen.lock().unwrap().len();
            let admission = admit(folder.path(), "local-1", Some("n46-known-original")).unwrap();
            let journaled = admission.journaled;
            let result = prepare_with(
                admission,
                Client::loopback_for_tests(&url, "at_changed"),
                &Target::Name("w"),
                "hi",
                "n46-known-original",
                true,
            )
            .and_then(ProtectedOp::dispatch);
            let calls = seen.lock().unwrap()[before..].to_vec();
            let load_failed = states.load("local-1").is_err();
            let fault_hit = fault.lock().unwrap().is_none();
            restore.restore();
            let restored = states.load("local-1").unwrap();
            drop(seen); // The actual HTTP worker is joined before assertions.
            assert!(journaled && fault_hit && load_failed);
            assert_eq!(restored, original);
            assert_eq!(
                calls.len(),
                1,
                "outcome-only recovery never binds, renews or posts a DM"
            );
            assert_eq!(calls[0].path, "/v1/agent/sender-incarnation/outcome");
            if accepted {
                assert_eq!(result.unwrap().message_id, "500000000000000009");
            } else {
                assert_eq!(result, Err(SendError::OriginalUnavailable));
            }
        }
    }

    #[test]
    fn n35_failed_lifecycle_guidance_preserves_actual_uncertainty_and_terminal_outcomes() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        };
        struct Restore {
            path: std::path::PathBuf,
            old: std::path::PathBuf,
        }
        impl Restore {
            fn restore(&self) {
                if self.old.exists() {
                    if self.path.is_dir() {
                        std::fs::remove_dir(&self.path).unwrap();
                    } else {
                        std::fs::remove_file(&self.path).unwrap();
                    }
                    std::fs::rename(&self.old, &self.path).unwrap();
                }
            }
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                self.restore();
            }
        }
        for phase in ["load", "settle", "accepted", "deleted"] {
            type Fault = Box<dyn FnOnce() + Send>;
            let fault: Arc<Mutex<Option<Fault>>> = Arc::default();
            let serving = fault.clone();
            let hit = Arc::new(AtomicBool::new(false));
            let hit_at_http = hit.clone();
            let (url, seen) = fake_engine(Box::new(move |request| {
                let applies = request.path == "/v1/agent/sender-incarnation/outcome"
                    || (request.path == "/v1/dm" && matches!(phase, "accepted" | "deleted"));
                if applies {
                    serving
                        .lock()
                        .unwrap()
                        .take()
                        .expect("one real HTTP fault boundary")();
                    hit_at_http.store(true, Ordering::SeqCst);
                }
                match request.path.as_str() {
                    "/v1/dm" if phase == "accepted" => Some((
                        201,
                        json!({"ok":true,"data":{"id":"77","message":{"id":"77"}}}).to_string(),
                    )),
                    "/v1/dm" if phase == "deleted" => {
                        super::super::http::tests::fail(410, "sender_original_unavailable")
                    }
                    "/v1/dm" => None,
                    "/v1/agent/sender-incarnation/outcome" => {
                        super::super::http::tests::fail(503, "unavailable")
                    }
                    _ => enrollment_answer(request),
                }
            }));
            let (folder, states, _keys, client) = enrolled(&url);
            let original = states.load("local-1").unwrap();
            let before_prepare = seen.lock().unwrap().len();
            // A genuinely fresh admission is not marked journaled. First make
            // the real durable Pending entry and drop its owner WITHOUT HTTP.
            // The next exact admission must select that existing operation.
            let pending = prepare_with(
                admit(folder.path(), "local-1", Some("n35-guidance")).unwrap(),
                Client::loopback_for_tests(&url, "at_test"),
                &Target::Name("w"),
                "hi",
                "n35-guidance",
                false,
            )
            .unwrap();
            drop(pending);
            let op = prepare_with(
                admit(folder.path(), "local-1", Some("n35-guidance")).unwrap(),
                client,
                &Target::Name("w"),
                "hi",
                "n35-guidance",
                false,
            )
            .unwrap();
            assert!(
                op.journaled,
                "actual same-key admission must reach post-dispatch lifecycle guidance"
            );
            assert_eq!(
                seen.lock().unwrap().len(),
                before_prepare,
                "preparation/drop never dispatched a hidden request"
            );
            let state_dir = folder.path().join("op-sender-state");
            let path = if phase == "settle" {
                state_dir
            } else {
                state_dir.join("local-1.json")
            };
            let restore = Restore {
                old: path.with_extension("guidance-original"),
                path,
            };
            let changed = restore.path.clone();
            let backup = restore.old.clone();
            *fault.lock().unwrap() = Some(Box::new(move || {
                std::fs::rename(&changed, &backup).unwrap();
                if phase == "settle" {
                    std::fs::write(&changed, b"not a state directory").unwrap();
                } else {
                    std::fs::create_dir(&changed).unwrap();
                }
            }));
            let before = seen.lock().unwrap().len();
            let result = op.dispatch();
            let calls = seen.lock().unwrap()[before..].to_vec();
            let settle_failed = states.settle_io().is_err();
            let load_failed = states.load("local-1").is_err();
            let files: Vec<_> = std::fs::read_dir(folder.path().join("op-sender-outbox"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            let journal: Value =
                serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
            // Restore exact file namespace after the consumed operation/actor lease
            // and before hard assertions or fixture-home cleanup.
            restore.restore();
            assert!(hit.load(Ordering::SeqCst) && fault.lock().unwrap().is_none());
            assert!(load_failed);
            assert_eq!(
                settle_failed,
                phase == "settle",
                "{phase}: distinct actual settle/read fault"
            );
            assert_eq!(states.load("local-1").unwrap(), original);
            assert_eq!(files.len(), 1);
            assert_eq!(calls.iter().filter(|r| r.path == "/v1/dm").count(), 1);
            assert_eq!(
                calls
                    .iter()
                    .filter(|r| r.path == "/v1/agent/sender-incarnation/outcome")
                    .count(),
                usize::from(matches!(phase, "load" | "settle"))
            );
            assert_eq!(calls[0].header("Idempotency-Key"), Some("n35-guidance"));
            match phase {
                "accepted" => {
                    assert_eq!(result.unwrap().message_id, "77");
                    assert_eq!(journal["status"], "accepted");
                }
                "deleted" => {
                    assert_eq!(result, Err(SendError::OriginalUnavailable));
                    assert_eq!(journal["status"], "refused");
                }
                _ => {
                    assert_eq!(result, Err(SendError::InDoubt));
                    assert_eq!(journal["status"], "pending");
                }
            }
            assert_eq!(journal["may_have_sent"], true);
            assert_eq!(journal["dispatch_revision"], 1);
        }
    }
}
