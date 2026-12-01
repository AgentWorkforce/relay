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

use super::{bounded, local_id, KeyStore, ProofError};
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
    /// The Engine's `rw_` workspace and numeric actor, which every send signs.
    pub workspace_id: String,
    pub agent_id: String,
    pub approved_enrollment_ref: String,
    pub runtime_public_key: String,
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
}

/// An actor's OP sender state, saved beside its runtime key.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderState {
    /// Operator-supplied, per actor. `None` means OP sending is unconfigured.
    pub approved_enrollment_ref: Option<String>,
    pub incarnation: Option<Incarnation>,
    pub pending: Option<Pending>,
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
    /// The Engine refused, with its error code (`sender_enrollment_conflict`,
    /// `sender_incarnation_stale`, …).
    Refused(String),
}

/// `POST /v1/agent/sender-incarnation/challenge` and `/enroll`, through
/// whichever authenticated path (direct or Gate) the actor uses.
pub trait EnrollmentTransport {
    fn challenge(&self, request: &ChallengeRequest) -> Result<Challenge, TransportError>;
    fn enroll(&self, request: &EnrollRequest) -> Result<Incarnation, TransportError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum EnrollError {
    /// No operator-supplied approved enrollment ref for this actor.
    Unconfigured,
    /// Renew or retire with nothing enrolled, or enroll over a live one.
    NotApplicable,
    /// Another operation is pending. It must finish (or be resolved by an
    /// operator) first; it is never silently replaced.
    OtherOperationPending(Operation),
    Transport(TransportError),
    /// The Engine's answer did not match this request: nothing was stored.
    Mismatch(&'static str),
    Proof(ProofError),
    State(&'static str),
}

impl From<ProofError> for EnrollError {
    fn from(error: ProofError) -> EnrollError {
        EnrollError::Proof(error)
    }
}

/// Per-actor state files, beside the runtime keys.
pub struct SenderStates {
    dir: PathBuf,
}

impl SenderStates {
    pub fn new(private_dir: &Path) -> SenderStates {
        SenderStates {
            dir: private_dir.join("op-sender-state"),
        }
    }

    fn path(&self, agent: &str) -> Result<PathBuf, EnrollError> {
        Ok(self.dir.join(format!("{}.json", local_id(agent)?)))
    }

    pub fn load(&self, agent: &str) -> Result<SenderState, EnrollError> {
        match std::fs::read(self.path(agent)?) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|_| EnrollError::State("OP sender state is unreadable")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(SenderState::default())
            }
            Err(_) => Err(EnrollError::State("OP sender state could not be read")),
        }
    }

    /// Durably replaces the actor's state (write, fsync, rename).
    pub fn save(&self, agent: &str, state: &SenderState) -> Result<(), EnrollError> {
        let path = self.path(agent)?;
        let bytes = serde_json::to_vec(state).expect("state always serializes");
        let temp = path.with_extension(format!("tmp-{}", crate::relay::store::random_uuid()));
        super::write_private(&self.dir, &temp, &bytes)
            .map_err(|_| EnrollError::State("OP sender state could not be saved"))?;
        std::fs::rename(&temp, &path).map_err(|_| {
            let _ = std::fs::remove_file(&temp);
            EnrollError::State("OP sender state could not be saved")
        })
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
        let mut state = self.load(agent)?;
        if let Some(pending) = &state.pending {
            return Err(EnrollError::OtherOperationPending(pending.operation));
        }
        state.approved_enrollment_ref = reference.map(str::to_string);
        self.save(agent, &state)
    }
}

/// Runs (or resumes) `operation` for the Core-local actor `agent`.
///
/// Each step is saved before the network call it precedes, so a crash or a
/// lost answer resumes the same request. On any error the pending operation
/// stays as it was for a later retry.
pub fn run(
    states: &SenderStates,
    keys: &KeyStore,
    agent: &str,
    operation: Operation,
    transport: &dyn EnrollmentTransport,
) -> Result<Option<Incarnation>, EnrollError> {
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
            };
            state.pending = Some(pending.clone());
            states.save(agent, &state)?;
            pending
        }
    };
    let request = ChallengeRequest {
        operation,
        enrollment_request_id: pending.enrollment_request_id.clone(),
        approved_enrollment_ref: pending.approved_enrollment_ref.clone(),
        runtime_public_key: pending.runtime_public_key.clone(),
        expected_current_id: pending.expected_current_id.clone(),
    };
    if pending.challenge.is_none() {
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
        states.save(agent, &state)?;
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
        states.save(agent, &state)?;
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
    state.pending = None;
    let result = match operation {
        Operation::Retire => {
            state.incarnation = None;
            None
        }
        Operation::Enroll | Operation::Renew => {
            state.incarnation = Some(issued.clone());
            Some(issued)
        }
    };
    states.save(agent, &state)?;
    if operation == Operation::Retire {
        keys.remove(agent)?;
    }
    Ok(result)
}

#[cfg(test)]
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
    }

    impl EnrollmentTransport for FakeEngine {
        fn challenge(&self, request: &ChallengeRequest) -> Result<Challenge, TransportError> {
            self.challenges.borrow_mut().push(request.clone());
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
        assert_eq!(
            run(&states, &keys, AGENT, Operation::Renew, &engine)
                .unwrap()
                .unwrap()
                .id,
            issued.id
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
}
