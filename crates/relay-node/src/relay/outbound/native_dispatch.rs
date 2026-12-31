//! A compiled application extension's independently verified native call.
//! This is deliberately not an HTTP route, serialized proof, PID override or
//! sender field. A socket client cannot construct one by naming a session.
use super::*;
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{OwnSocketClaim, Registration};
use crate::relay::workspace::Secret;
use serde_json::{Map, Value};

/// An application extension must independently establish this exact native
/// call and bind it to the original request, idempotency key, account and
/// registration. Rechecks are synchronous: they must perform no network I/O,
/// never mint, renew or refresh a credential, and never disclose one. A
/// private provider adapter may compare a local credential's fingerprint
/// (with no network I/O) to notice a sign-out or account change. They must
/// refuse expiry, teardown, revocation, account changes and a different
/// operation. The proof is moved into one send.
///
/// Implementations are trusted compiled Core plugins, not session input.
/// This interface establishes no native provenance on their behalf.
pub trait VerifiedNativeSend: Send + Sync {
    fn current_session(
        &self,
        core: &Core,
        request: &Map<String, Value>,
        idempotency_key: &str,
    ) -> Result<DiscoveredSession, OutboundError>;
}

pub(super) enum Caller {
    Process { pid: i32, uid: u32 },
    Verified(Box<dyn VerifiedNativeSend>),
}

fn stale() -> OutboundError {
    OutboundError::new(
        409,
        "native_send_authority_changed",
        "Native call authority is unavailable or changed. No new send was dispatched.",
    )
}

impl Caller {
    pub(super) fn validate_request(
        &self,
        request: &Map<String, Value>,
        key: Option<&str>,
    ) -> Result<(), OutboundError> {
        if matches!(self, Self::Process { .. }) {
            return Ok(());
        }
        // Start with a narrow direct-text path. Attachments, channel joins and
        // owner approval transport need their own separately reviewed guards.
        if request
            .keys()
            .any(|key| !matches!(key.as_str(), "to" | "address" | "text" | "reply_to"))
            || !key.is_some_and(|key| {
                !key.is_empty() && key.len() <= 200 && !key.chars().any(char::is_control)
            })
        {
            return Err(OutboundError::new(
                400,
                "native_send_request_unsupported",
                "This native transport requires a keyed direct text message.",
            ));
        }
        Ok(())
    }

    pub(super) async fn authorize(
        &self,
        outbound: &Outbound,
        request: &Map<String, Value>,
        key: Option<&str>,
    ) -> Result<(DiscoveredSession, Registration, Secret), OutboundError> {
        match self {
            Self::Process { pid, uid } => outbound.authorize_sender(*pid, *uid).await,
            Self::Verified(proof) => {
                let session =
                    proof.current_session(&outbound.core, request, key.ok_or_else(stale)?)?;
                if !session.live {
                    return Err(stale());
                }
                let (session, registration, token) =
                    outbound.authorize_registered_session(session).await?;
                let (registration, token) = registration
                    .alias_credential()
                    .unwrap_or((registration, token));
                self.recheck(outbound, request, key, &session, &registration)?;
                Ok((session, registration, token))
            }
        }
    }

    /// A verified native call sends direct text only, each HTTP attempt
    /// after its own authority recheck (never an SDK repeat).
    pub(super) fn direct_only(&self) -> bool {
        matches!(self, Self::Verified(_))
    }

    /// [`Caller::recheck`] after this send claimed its automatic answer and
    /// before anything may have reached Relaycast: a refusal undoes this
    /// send's own claim, so the automatic answer stays the fallback.
    pub(super) fn recheck_before_send(
        &self,
        outbound: &Outbound,
        request: &Map<String, Value>,
        key: Option<&str>,
        (session, sender): (&DiscoveredSession, &Registration),
        claim: &mut Option<OwnSocketClaim<'_>>,
    ) -> Result<(), OutboundError> {
        self.recheck(outbound, request, key, session, sender)
            .inspect_err(|_| {
                if let Some(claim) = claim.take() {
                    claim.release();
                }
            })
    }

    pub(super) fn recheck(
        &self,
        outbound: &Outbound,
        request: &Map<String, Value>,
        key: Option<&str>,
        session: &DiscoveredSession,
        sender: &Registration,
    ) -> Result<(), OutboundError> {
        let Self::Verified(proof) = self else {
            return Ok(());
        };
        let current = proof.current_session(&outbound.core, request, key.ok_or_else(stale)?)?;
        if !current.live || current.target != session.target {
            return Err(stale());
        }
        let same = outbound.core.store.read(|store| {
            store
                .credential_named(&sender.name)
                .is_some_and(|(live, _)| {
                    live.agent_id == sender.agent_id
                        && live.target == sender.target
                        && live.registered_at == sender.registered_at
                        && live.base_url == sender.base_url
                        && live.workspace_key == sender.workspace_key
                })
        });
        if same {
            Ok(())
        } else {
            Err(stale())
        }
    }
}

impl Outbound {
    /// Claims the automatic answer a direct message replaces, before it is
    /// sent; a channel post replaces none. When the claim cannot be saved
    /// nothing may be sent.
    pub(super) fn claim_for_send(
        &self,
        sender: &Registration,
        endpoint: Option<&Endpoint>,
        reply_to: Option<&str>,
    ) -> Result<Option<OwnSocketClaim<'_>>, OutboundError> {
        endpoint
            .map(|endpoint| {
                self.core
                    .claim_own_socket_reply(&sender.name, endpoint, reply_to)
                    .map_err(|error| OutboundError::from_rpc(&error, "save_failed"))
            })
            .transpose()
    }

    pub(super) async fn authorize_registered_session(
        &self,
        session: DiscoveredSession,
    ) -> Result<(DiscoveredSession, Registration, Secret), OutboundError> {
        let registration = self
            .core
            .once_spawns_save(|store| store.registration_for(&session.target).cloned())
            .await
            .ok_or_else(|| OutboundError::not_registered())?;
        let (registration, token) =
            self.core
                .agent_credential(&registration.name)
                .ok_or_else(|| {
                    OutboundError::new(
                        403,
                        "not_a_relay_session",
                        format!("@{} has no token in this app.", registration.name),
                    )
                })?;
        Ok((session, registration, token))
    }

    /// A trusted application plugin's native call, using the ordinary send
    /// pipeline and all its recipient, parent, alias, rate and receipt gates.
    /// No Core RPC accepts this authority, and nothing here creates an agent.
    pub async fn send_verified_native(
        &self,
        proof: impl VerifiedNativeSend + 'static,
        request: &Map<String, Value>,
        idempotency_key: String,
    ) -> Result<Value, OutboundError> {
        self.send_with_caller(
            Caller::Verified(Box::new(proof)),
            request,
            Some(idempotency_key),
        )
        .await
    }
}
