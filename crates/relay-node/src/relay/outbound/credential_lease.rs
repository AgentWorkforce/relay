//! The session socket's credential lease routes (`relay::credential_lease`),
//! each as the calling session's own agent:
//!
//! - `POST /credentials/lease` with `{"target":"gcp:prod:readonly",
//!   "ttl_seconds"?, "approval_ref"?, "refresh"?}`: the held lease when it
//!   is fresh, else a new one from the broker. `{"ok":true,"status":
//!   "issued","lease":{…},"credential":{"kind":"env","env":{…}}}`, or
//!   `{"ok":false,"status":"approval_required"|"pending"|"denied"|
//!   "unavailable",…}`.
//! - `POST /credentials/list`: the leases the session holds here and the
//!   broker's active ones, never a credential.
//! - `POST /credentials/revoke?lease_id=<id>`: dropped here, revoked there.
//!
//! None of them is in the sandbox allowlist (`session_cli::
//! ALLOWED_SUBCOMMANDS`): a relayed message must not be able to have a
//! sandboxed session lease a provider credential without a person allowing
//! the command.

use super::{payload, Outbound, OutboundError, Purpose, Request};
use crate::relay::credential_lease::{is_plain_id, LeaseRequest};
use serde_json::Value;

impl Outbound {
    /// `POST /credentials/lease`.
    pub(super) async fn lease_credential_route(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let lease = LeaseRequest::from_fields(&payload(request, Purpose::Json)?)?;
        let (session, registration, token, _permit) = self.authorize(pid, uid).await?;
        self.admit(&session.target.key())?;
        Ok(self
            .core
            .lease_credential(&registration, &token, &lease)
            .await)
    }

    /// `POST /credentials/list`.
    pub(super) async fn list_credential_leases_route(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<Value, OutboundError> {
        let (_, registration, token, _permit) = self.authorize(pid, uid).await?;
        Ok(self
            .core
            .list_credential_leases(&registration, &token)
            .await)
    }

    /// `POST /credentials/revoke?lease_id=<id>`.
    pub(super) async fn revoke_credential_lease_route(
        &self,
        pid: i32,
        uid: u32,
        query: &[(String, String)],
    ) -> Result<Value, OutboundError> {
        let lease_id = query
            .iter()
            .rev()
            .find(|(key, _)| key == "lease_id")
            .map(|(_, value)| value.as_str())
            .filter(|id| is_plain_id(id))
            .ok_or_else(|| {
                OutboundError::new(
                    400,
                    "invalid_revoke",
                    "Name the lease: ?lease_id= as the lease listed it.",
                )
            })?
            .to_string();
        let (_, registration, token, _permit) = self.authorize(pid, uid).await?;
        Ok(self
            .core
            .revoke_credential_lease(&registration, &token, &lease_id)
            .await)
    }
}
