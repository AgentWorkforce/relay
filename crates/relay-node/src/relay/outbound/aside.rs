//! Requests from an Aside chat's bridge: what one may ask for, and which
//! chat it comes from.

use super::{Outbound, OutboundError, Request};
use crate::relay::sessions::DiscoveredSession;
use serde_json::Value;

/// Names the Aside chat a request comes from, sent by the bridge Aside's
/// daemon starts. Its value is only a claim (`Outbound::aside_caller`).
pub const ASIDE_SESSION_HEADER: &str = "x-relay-aside-session";

/// Everything a claimed Aside chat may do here. It cannot register itself:
/// only the person puts an Aside chat on the relay.
const ASIDE_ROUTES: [(&str, &str); 3] = [("GET", "/whoami"), ("GET", "/agents"), ("POST", "/send")];

tokio::task_local! {
    /// The Aside chat the request claims to come from, for `identify`.
    static ASIDE_CLAIM: String;
}

/// The Aside chat the running request claims to come from.
pub(super) fn claimed() -> Option<String> {
    ASIDE_CLAIM.try_with(Clone::clone).ok()
}

impl Outbound {
    /// Answers a request that claims to come from the Aside chat `claimed`.
    pub(super) async fn aside_route(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
        claimed: &str,
    ) -> Result<Value, OutboundError> {
        if !ASIDE_ROUTES.contains(&(request.method.as_str(), request.path.as_str())) {
            return Err(OutboundError::new(
                403,
                "aside_route_not_allowed",
                "An Aside chat's bridge can use only GET /whoami, GET /agents and POST /send.",
            ));
        }
        ASIDE_CLAIM
            .scope(claimed.to_string(), Box::pin(self.route(pid, uid, request)))
            .await
    }

    /// The registered Aside chat the bridge `pid` says it acts for. A request
    /// that makes a claim is that chat's or nobody's: a claim that does not
    /// check out never falls back to who the caller is otherwise.
    pub(super) async fn aside_caller(
        &self,
        pid: i32,
        claimed: String,
    ) -> Result<DiscoveredSession, OutboundError> {
        let directory = self.core.plugins.sessions.clone();
        if let Some(reason) = directory.aside_bridge_unsupported() {
            return Err(OutboundError::new(403, "aside_not_supported", reason));
        }
        let session =
            tokio::task::spawn_blocking(move || directory.aside_bridge_caller(pid, &claimed))
                .await
                .ok()
                .flatten()
                .ok_or_else(|| {
                    OutboundError::new(
                        403,
                        "aside_session_not_verified",
                        "Agent Relay could not verify that this comes from an Aside chat with a \
                         turn running now.",
                    )
                })?;
        let registered = self
            .core
            .store
            .read(|store| store.registration_for(&session.target).is_some());
        if !registered {
            return Err(OutboundError::new(
                403,
                "not_a_relay_session",
                "This Aside chat is not on the relay. The person can turn it on in the Agent \
                 Relay app.",
            ));
        }
        Ok(session)
    }
}
