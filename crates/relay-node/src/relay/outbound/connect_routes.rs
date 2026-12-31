//! Connect session lookup, status, claim, local state, leave, and roster routes.

use super::error::connect_gone_error;
use super::{Outbound, OutboundError};
use crate::relay::connect::{ConnectAvailability, ConnectSession};
use crate::relay::connect_presence::RosterEntry;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::SessionKind;
use crate::relay::workspace::Secret;
use serde_json::{json, Value};

impl Outbound {
    pub(super) async fn connect_session(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<(DiscoveredSession, ConnectSession), OutboundError> {
        let session = self.identify(pid, uid).await?;
        let joined = self.core.connect_for(&session.target).ok_or_else(|| {
            OutboundError::new(
                404,
                "connect_not_joined",
                "This session has not joined a Connect.",
            )
        })?;
        if !joined.expired() {
            return Ok((session, joined));
        }
        // Confirm and close under the credential's lock, as the poll loop
        // does, so an overlapping check cannot close a room the other just
        // found extended.
        let lock = self
            .core
            .agent_locks
            .get(&format!("connect:{}", joined.agent_id));
        let _checking = lock.lock().await;
        let joined = match self.core.confirm_connect_expiry(&joined).await {
            crate::relay::connect::ExpiryCheck::Open(joined) => *joined,
            crate::relay::connect::ExpiryCheck::Gone(code) => {
                self.core.close_connect(&joined, &code);
                let (status, message) = match code.as_str() {
                    "connect_not_found" => (404, "This Connect no longer exists."),
                    "connect_ended" => (410, "This Connect has ended."),
                    _ => (410, "This Connect has expired."),
                };
                return Err(OutboundError::new(status, &code, message));
            }
        };
        Ok((session, joined))
    }

    /// The calling session's own saved-chat claim for its self-hosted seat,
    /// while it lasts: the private way back to what its first join showed.
    /// Only this seat's own session reaches it; status, diagnostics and
    /// other seats never carry it.
    pub(super) async fn connect_claim(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        // The caller's own session, not its room: a claim outlasts a room
        // that ended or expired, until the claim's own expiry.
        let session = self.identify(pid, uid).await?;
        let claim = self
            .core
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .claim_for(&session.target)
            .ok_or_else(|| {
                OutboundError::new(
                    404,
                    "connect_no_claim",
                    "This session has no saved-chat claim to show: its room is hosted, it holds the host's seat, or the claim expired.",
                )
            })?;
        Ok(json!({
            "connect_id": claim.connect_id,
            "claim_secret": claim.claim_secret.expose(),
            "claim_expires_at": claim.claim_expires_at,
            "keep_link": claim.keep_link.as_ref().map(Secret::expose),
            "note": "Private to this seat: pass it only to your own person. It lets them keep the saved chat after signing in.",
        }))
    }

    pub(super) async fn connect_status(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let (session, joined) = self.connect_session(pid, uid).await?;
        if joined.is_control_room() {
            let mut status = match self.control_status(&joined).await? {
                Some(status) => joined.status_public_control(&status),
                // Unreadable for now: what this session knows, presence unknown.
                None => {
                    let mut status = joined.status_public(None);
                    status["protocol"] =
                        json!(crate::relay::connect::control::CONTROL_ROOM_PROTOCOL);
                    status
                }
            };
            if let Some(delivery) = self.core.connect_delivery_public(&joined) {
                status["delivery"] = delivery;
            }
            return Ok(status);
        }
        let roster = self.connect_roster(&session, &joined).await?;
        let mut status = joined.status_public(roster.as_deref());
        if let Some(delivery) = self.core.connect_delivery_public(&joined) {
            status["delivery"] = delivery;
        }
        Ok(status)
    }

    pub(super) async fn connect_local_state(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        let connect = self
            .core
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = connect.sessions.contains_key(&session.target.key())
            || connect.has_join_attempt(&session.target);
        // An Antigravity conversation takes Connect messages only through the
        // hooks that call this core, so `connect join` keeps it here.
        let hooks = session.target.kind == SessionKind::Antigravity;
        Ok(json!({"active": active, "antigravity_hooks": hooks}))
    }

    pub(super) async fn connect_leave(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let (session, joined) = self.connect_session(pid, uid).await?;
        self.admit(&session.target.key())?;
        let lock = self.core.target_locks.get(&session.target.key());
        let _changing = lock.lock().await;
        let delivery = self
            .core
            .agent_locks
            .get(&format!("connect:{}", joined.agent_id));
        let _delivery = delivery.lock().await;
        // A self-hosted room's guest frees its seat there first, so the link
        // works for someone else; a failure keeps the local seat to retry.
        // Its host cannot leave its own room, only end it.
        let mut claim_expires_at = Value::Null;
        if joined.is_control_room() && joined.role != "host" {
            match self
                .core
                .control_call(
                    &joined,
                    "POST",
                    "leave",
                    Some(json!({})),
                    crate::relay::connect::control::CONTROL_TIMEOUT,
                )
                .await
            {
                Ok(left) => claim_expires_at = left["claim_expires_at"].clone(),
                Err(error)
                    if crate::relay::connect::control::terminal(&error)
                        || error.code == "connect_unauthorized" => {}
                Err(error) => return Err(error),
            }
        }
        self.core
            .leave_connect(&session.target, &joined.agent_id)
            .map_err(|_| {
                OutboundError::new(
                    500,
                    "connect_save_failed",
                    "This Connect could not be removed locally.",
                )
            })?
            .ok_or_else(|| {
                OutboundError::new(
                    404,
                    "connect_not_joined",
                    "This session has not joined a Connect.",
                )
            })?;
        let mut left = json!({"left": true, "connect_id": joined.connect_id});
        if joined.is_control_room() {
            if joined.role == "host" {
                left["note"] = json!("The room stays open for its guest until it expires. Run connect end to close it.");
            } else if !claim_expires_at.is_null() {
                left["claim_expires_at"] = claim_expires_at;
            }
        }
        Ok(left)
    }

    /// A self-hosted room's status, read with the seat's bearer. A room
    /// that is over, or a seat the host removed, closes the local session;
    /// `None` when the room could not be read now.
    async fn control_status(
        &self,
        joined: &ConnectSession,
    ) -> Result<Option<Value>, OutboundError> {
        self.core.wake_connect_inbox(joined);
        let error = match self
            .core
            .control_call(
                joined,
                "GET",
                "status",
                None,
                crate::relay::connect::control::CONTROL_TIMEOUT,
            )
            .await
        {
            Ok(status) => return Ok(Some(status)),
            Err(error) => error,
        };
        if crate::relay::connect::control::terminal(&error) {
            self.close_connect_serialized(joined, &error.code).await;
            return Err(connect_gone_error(&error.code, error.message));
        }
        if error.code == "connect_unauthorized" {
            if let Ok(ConnectAvailability::Gone { code, message }) =
                self.core.connect_availability(joined).await
            {
                self.close_connect_serialized(joined, &code).await;
                return Err(connect_gone_error(&code, message));
            }
        }
        Ok(None)
    }

    /// Reads Cloud's roster of this Connect with the participant token.
    /// A refused or unreachable roster makes presence unknown; a gone
    /// Connect removes the local credential, as delivery and send do.
    pub(super) async fn connect_roster(
        &self,
        _session: &DiscoveredSession,
        joined: &ConnectSession,
    ) -> Result<Option<Vec<RosterEntry>>, OutboundError> {
        let error = match self.core.connect_cloud_roster(joined).await {
            Ok(roster) => return Ok(Some(roster)),
            Err(error) => error,
        };
        let gone = matches!(error.status, 404 | 410)
            && matches!(
                error.code.as_str(),
                "connect_not_found" | "connect_ended" | "connect_expired"
            );
        if gone {
            self.close_connect_serialized(joined, &error.code).await;
            return Err(connect_gone_error(&error.code, error.message));
        }
        if matches!(error.status, 401 | 403) {
            if let Ok(ConnectAvailability::Gone { code, message }) =
                self.core.connect_availability(joined).await
            {
                self.close_connect_serialized(joined, &code).await;
                return Err(connect_gone_error(&code, message));
            }
        }
        Ok(None)
    }

    pub(super) async fn close_connect_serialized(&self, joined: &ConnectSession, code: &str) {
        let lock = self
            .core
            .agent_locks
            .get(&format!("connect:{}", joined.agent_id));
        let _delivery = lock.lock().await;
        self.core.close_connect(joined, code);
    }
}
