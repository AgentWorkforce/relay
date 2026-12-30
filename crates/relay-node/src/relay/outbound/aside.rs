//! Requests from an Aside chat's bridge: what one may ask for, and which
//! chat it comes from.

use super::{Outbound, OutboundError, Request};
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{Registration, ReplyRoute, SessionKind};
use serde_json::{Map, Value};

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
            .map_err(|error| match error.code.as_str() {
                // The bridge never joins one (`channels::may_join`).
                "not_channel_member" => OutboundError::new(
                    403,
                    "aside_channel_not_joined",
                    "This Aside chat is not in that channel, and its bridge cannot join one. \
                     Nothing was sent.",
                ),
                _ => error,
            })
    }

    /// The message `request` answers and its route, when `session` may answer
    /// it: it was delivered there, and an Aside chat has it in a turn.
    pub(super) async fn reply_parent(
        &self,
        session: &DiscoveredSession,
        sender: &Registration,
        request: &Map<String, Value>,
    ) -> Result<Option<(String, ReplyRoute)>, OutboundError> {
        let Some(parent) = request.get("reply_to") else {
            return Ok(None);
        };
        let parent = parent
            .as_str()
            .filter(|parent| !parent.is_empty() && parent.chars().count() <= 200)
            .ok_or_else(|| {
                OutboundError::new(400, "invalid_reply_target", "The reply parent is invalid.")
            })?;
        // One read authorizes the parent and yields its route, so a parent
        // pruned meanwhile cannot pass unchecked (relay#2331).
        let route = self.core.reply_route(&sender.name, parent).ok_or_else(|| {
            OutboundError::new(
                403,
                "reply_target_not_allowed",
                "This message was not delivered to the calling session.",
            )
        })?;
        self.aside_was_shown(session, parent).await?;
        Ok(Some((parent.to_string(), route)))
    }

    /// Refuses an Aside chat's answer to a message or thread it has not been
    /// shown. The reply is allowed before Aside takes the message, so that the
    /// chat can answer as soon as its turn starts; until then the message is
    /// in Aside's queue, behind a turn that knows nothing of it.
    pub(super) async fn aside_was_shown(
        &self,
        session: &DiscoveredSession,
        parent: &str,
    ) -> Result<(), OutboundError> {
        if session.target.kind != SessionKind::Aside {
            return Ok(());
        }
        let directory = self.core.plugins.sessions.clone();
        let (id, parent) = (session.target.id.clone(), parent.to_string());
        let shown = tokio::task::spawn_blocking(move || directory.aside_was_shown(&id, &parent));
        match shown.await {
            Ok(true) => Ok(()),
            _ => Err(OutboundError::new(
                403,
                "reply_target_not_started",
                "This message is still waiting for its turn in the Aside chat, so it cannot be \
                 answered yet.",
            )),
        }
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
