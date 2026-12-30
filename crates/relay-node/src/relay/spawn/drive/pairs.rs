//! Relaycast 1:1 pair conversation checks, address confirmation, and ownership verification.
use super::{
    claimed_by_signed_in, direct_from, PairConversation, ONE_TO_ONE_DM_CHANNEL, PAIR_LOOKUP_WAIT,
};
use crate::relay::claude_delivery_policy::Decision as ClaudeConsent;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::harness::runtime::ApprovalChannel;
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps;
use crate::relay::store::{Registration, ReplyRoute};
use crate::relay::workspace::{Secret, Workspace};
use std::collections::HashSet;

impl Core {
    /// The 1:1 conversation between `registration` and `peer_id`, as
    /// Relaycast lists `registration`'s conversations (`GET
    /// /v1/dm/conversations`, with its own `token`): every 1:1 conversation
    /// that includes the peer must have exactly the two of them as
    /// participants, a participant who left included. Used wherever a
    /// leader's or delegate's message counts as a 1:1 direct message, and
    /// before a notice is sent to one, never on the conversation type alone.
    pub(crate) async fn pair_conversation(
        &self,
        registration: &Registration,
        token: &Secret,
        peer_id: &str,
    ) -> PairConversation {
        self.pair_conversation_in(registration, token, peer_id, None)
            .await
    }

    /// [`Self::pair_conversation`], limited to the conversation of
    /// `channel` (`dmch_<key>` is conversation `dm_<key>`) when a reply names
    /// the one that carried it: another conversation with the peer does not
    /// decide it.
    pub(crate) async fn pair_conversation_in(
        &self,
        registration: &Registration,
        token: &Secret,
        peer_id: &str,
        channel: Option<&str>,
    ) -> PairConversation {
        self.pair_conversation_checked(registration, token, peer_id, channel)
            .await
            .0
    }

    /// [`Self::pair_conversation_in`], also saying whether an `Unknown`
    /// came from relaygate refusing the token (`is_gate_unauthenticated`),
    /// which a renewal may cure, rather than an outage, which it cannot.
    pub(crate) async fn pair_conversation_checked(
        &self,
        registration: &Registration,
        token: &Secret,
        peer_id: &str,
        channel: Option<&str>,
    ) -> (PairConversation, bool) {
        let carried = channel
            .and_then(|channel| channel.strip_prefix(ONE_TO_ONE_DM_CHANNEL))
            .map(|key| format!("dm_{key}"));
        let Ok(http) = sdk_gaps::http(&registration.base_url, token) else {
            return (PairConversation::Unknown, false);
        };
        let list = tokio::time::timeout(PAIR_LOOKUP_WAIT, sdk_gaps::dm_conversations(&http)).await;
        let list = match list {
            Ok(Ok(list)) => list,
            Ok(Err(error)) => {
                return (
                    PairConversation::Unknown,
                    sdk_gaps::is_gate_unauthenticated(&error),
                )
            }
            Err(_) => return (PairConversation::Unknown, false),
        };
        let pair: HashSet<&str> = [registration.agent_id.as_str(), peer_id].into();
        let mut found = false;
        for conversation in list.iter().filter(|c| {
            c["type"].as_str() == Some("1:1")
                && carried
                    .as_deref()
                    .is_none_or(|id| c["id"].as_str() == Some(id))
        }) {
            let ids: HashSet<&str> = conversation["participants"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["agent_id"].as_str())
                .collect();
            if !ids.contains(peer_id) {
                continue;
            }
            let others = conversation["participants"]
                .as_array()
                .map_or(0, |p| p.len());
            if ids != pair || others != 2 {
                return (PairConversation::Shared, false);
            }
            found = true;
        }
        match found {
            true => (PairConversation::Private, false),
            false => (PairConversation::Absent, false),
        }
    }

    /// `route` with its sender's exact address, when `endpoint` names that
    /// address and the route was recorded without one: a thread reply's event
    /// names its sender by id and name only, so a session answering it at the
    /// sender's address was refused whoever the sender was. Relaycast is
    /// asked for the agent under the recorded name, and its address counts
    /// only while that agent still has the recorded immutable id. Anything
    /// else (no id, another agent under the name, no answer) leaves the route
    /// as it was, and the send refused. It confirms an address only: whether
    /// the conversation is private is still checked afterwards, so a parent
    /// in a shared thread, which has no such check, is left as it was too.
    pub(crate) async fn with_confirmed_address(
        &self,
        registration: &Registration,
        route: &ReplyRoute,
        endpoint: &Endpoint,
    ) -> ReplyRoute {
        let mut route = route.clone();
        let Endpoint::Address(_) = endpoint else {
            return route;
        };
        if route.dm_channel().is_none() {
            return route;
        }
        let (None, Some(id), Some(name), Some(key)) = (
            &route.peer_address,
            &route.peer_id,
            &route.peer_name,
            &registration.workspace_key,
        ) else {
            return route;
        };
        // A node-scoped key reaches Relaycast only through Control's broker.
        let workspace = crate::relay::workspace::workspace_route(
            &registration.base_url,
            key,
            registration.control_url.as_deref(),
        );
        let Ok(http) = sdk_gaps::route_http(&workspace) else {
            return route;
        };
        let asked = tokio::time::timeout(PAIR_LOOKUP_WAIT, sdk_gaps::get_agent(&http, name)).await;
        if let Ok(Ok(Some(agent))) = asked {
            if agent["id"].as_str() == Some(id.as_str()) {
                route.peer_address = agent["address"].as_str().map(str::to_string);
            }
        }
        route
    }

    /// Whether the reply `delivery` from `sender_id` came in the private
    /// 1:1 conversation of `registration` and the sender: the conversation
    /// that carried it when the delivery names its channel, else every 1:1
    /// conversation with the sender.
    pub(super) async fn in_private_pair(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        sender_id: &str,
    ) -> bool {
        let Some((_, token)) = self
            .agent_credential(&registration.name)
            .filter(|(current, _)| current.agent_id == registration.agent_id)
        else {
            return false;
        };
        self.pair_conversation_in(
            registration,
            &token,
            sender_id,
            delivery.channel_id.as_deref(),
        )
        .await
            == PairConversation::Private
    }

    /// Whether Relaycast still gives the saved `name` (a requester's or a
    /// listed leader's) its immutable `id` in `registration`'s workspace;
    /// `None` when it could not be asked, so the notice is sent again later.
    pub(super) async fn holds_name(
        &self,
        registration: &Registration,
        name: &str,
        id: &str,
    ) -> Option<bool> {
        let workspace = self.workspace()?;
        if workspace.base_url != registration.base_url
            || registration.workspace_key.as_ref() != Some(&workspace.key)
        {
            return Some(false);
        }
        let http = sdk_gaps::workspace_http(&workspace).ok()?;
        let agent = sdk_gaps::get_agent(&http, name).await.ok()?;
        Some(agent.is_some_and(|agent| agent["id"].as_str() == Some(id)))
    }

    /// Whether the organization's hold, while there is one, lets
    /// `delivery` into `registration` act for the person: only when the
    /// delivery policy's own decision for it is to deliver it
    /// (`ClaudeDeliveryPolicy::organization_decision`, the rule `decide`
    /// applies). Without a hold, always.
    pub(super) fn organization_admits(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        self.claude_delivery
            .organization_decision(registration, delivery)
            .is_none_or(|decision| decision == ClaudeConsent::Deliver)
    }

    /// Whether this computer's ownership is verified for `registration`:
    /// its node is claimed by the signed-in person and `registration` is in
    /// their workspace.
    pub(crate) fn owned_here(&self, registration: &Registration) -> bool {
        self.workspace()
            .is_some_and(|workspace| self.owned_in(&workspace, registration))
    }

    /// [`Self::owned_here`] against one reading of the workspace.
    pub(super) fn owned_in(&self, workspace: &Workspace, registration: &Registration) -> bool {
        claimed_by_signed_in(self)
            && workspace.base_url == registration.base_url
            && registration.workspace_key.as_ref() == Some(&workspace.key)
    }

    /// The signed-in person's relay identity, when this computer's node is
    /// claimed by them, `registration` is in their workspace, and Relaycast
    /// still gives the name their immutable id: (name, agent id).
    pub(crate) async fn verified_owner(
        &self,
        registration: &Registration,
    ) -> Option<(String, String)> {
        let workspace = self.workspace()?;
        if !self.owned_in(&workspace, registration) {
            return None;
        }
        let owner = self.person_identity(false).await.ok()?;
        let http = sdk_gaps::workspace_http(&workspace).ok()?;
        let holds = sdk_gaps::get_agent(&http, &owner.name)
            .await
            .ok()
            .flatten()
            .is_some_and(|agent| agent["id"].as_str() == Some(owner.agent_id.as_str()));
        (owner.base_url == registration.base_url && holds).then_some((owner.name, owner.agent_id))
    }

    /// The verified owner's id, when `delivery` is their direct message to a
    /// spawned Codex or Claude the desktop drives.
    pub(super) async fn owner_sent(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<String> {
        let driven = ApprovalChannel::for_registration(self, registration).is_some();
        if !driven || !direct_from(delivery, delivery.sender_id.as_deref()) {
            return None;
        }
        let (_, owner_id) = self.verified_owner(registration).await?;
        direct_from(delivery, Some(&owner_id)).then_some(owner_id)
    }

    /// Whether `delivery` is the verified owner's direct message (from the
    /// desktop or a phone) to an agent spawned here, not taken over, whose
    /// harness takes native input. Codex and Claude take it as a plain user
    /// turn (`owner_native_turn`); every other such harness takes it as
    /// native input that keeps the reply context, so the agent can still
    /// answer the owner.
    pub(crate) async fn owner_to_spawned(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        let spawned = registration
            .spawn
            .as_ref()
            .is_some_and(|spawn| spawn.taken_over_at.is_none());
        if !spawned
            || !direct_from(delivery, delivery.sender_id.as_deref())
            || !self.plugins.spawner.native_input(&registration.target)
        {
            return false;
        }
        // Someone else's message never waits on Relaycast: the identity
        // already in memory names the only id the lookup could confirm.
        if self
            .current_identity()
            .is_some_and(|person| delivery.sender_id.as_deref() != Some(person.agent_id.as_str()))
        {
            return false;
        }
        self.verified_owner(registration)
            .await
            .is_some_and(|(_, owner_id)| direct_from(delivery, Some(&owner_id)))
    }
}
