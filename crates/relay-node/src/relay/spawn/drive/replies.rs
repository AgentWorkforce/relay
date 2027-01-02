//! Approval reply resolution and extension permission handling.
use super::{audit_line, direct_from, parse_reply, Approver, OwnerReply, ReplyDecision};
use crate::relay::contract::agents::WorkspaceLeader;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::harness::runtime::ApprovalChannel;
use crate::relay::store::{Registration, SessionKind};

impl Core {
    /// The workspace leader whose direct message `delivery` is, when it may
    /// approve or deny `reference` (`leaders_may_answer`): the sender is a
    /// listed leader by id alone, in a list read successfully within
    /// `REFRESH_AFTER`, neither the session nor its requester, the
    /// reference is one of the session's open requests that may be
    /// approved, and the organization's hold, while there is one, would
    /// deliver the message (`organization_admits`). Otherwise the message
    /// takes the ordinary path, where that hold keeps it for the person.
    async fn approving_leader(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        reference: &str,
    ) -> Option<WorkspaceLeader> {
        let sender_id = delivery.sender_id.as_deref()?;
        if !direct_from(delivery, Some(sender_id))
            || !Self::leader_may_be(registration, sender_id)
            || !self.leaders_may_answer(registration)
            || !self.organization_admits(registration, delivery)
            || self.open_request(registration, reference).await != Some(true)
            || !self
                .in_private_pair(registration, delivery, sender_id)
                .await
        {
            return None;
        }
        let leader = self
            .verified_workspace_leaders(registration)
            .await
            .into_iter()
            .find(|leader| leader.agent_id == sender_id)?;
        // Reading the list can take a while: the setting turned off, the
        // session taken over, or an organization hold begun meanwhile makes
        // no approver.
        (self
            .in_private_pair(registration, delivery, sender_id)
            .await
            && self.leaders_may_answer_now(registration)
            && self.organization_admits(registration, delivery))
        .then_some(leader)
    }

    /// Who may answer `reference` with `delivery`: the verified owner's
    /// direct message; a workspace leader's, when leaders may answer and the
    /// reference is an open request that may be approved
    /// (`approving_leader`); or the spawning agent's when it may answer
    /// (`approving_requester`), the reference is an open request that may be
    /// approved, and the organization's hold, while there is one, would
    /// deliver the message (`organization_admits`, checked before and after
    /// the request is read). A leader's or requester's reply to anything
    /// else (an answered, expired or ended request, one a leader may not
    /// answer, or one the hold keeps) is an ordinary message, so a session
    /// that ended still says so and the hold keeps it for the person.
    async fn approver(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        reference: &str,
    ) -> Option<Approver> {
        if let Some(owner_id) = self.owner_sent(registration, delivery).await {
            return Some(Approver::Owner(owner_id));
        }
        if let Some(leader) = self
            .approving_leader(registration, delivery, reference)
            .await
        {
            return Some(Approver::Leader(leader));
        }
        if let Some(delegate) = self
            .approving_delegate(registration, delivery, reference)
            .await
        {
            return Some(Approver::Delegate(delegate));
        }
        let requester = self.approving_requester(registration)?;
        if !direct_from(delivery, Some(&requester.agent_id))
            || !self.organization_admits(registration, delivery)
        {
            return None;
        }
        let open = self.open_request(registration, reference).await == Some(true);
        // Reading the request can take a while: an organization hold begun
        // meanwhile makes no approver.
        (open && self.organization_admits(registration, delivery))
            .then_some(Approver::Requester(requester))
    }

    /// Answers a pending request when `delivery` is the owner's (or an
    /// allowed spawning agent's, `approver`) `approve`/`deny`/`choose` reply
    /// to it; the first answer counts. The delivery record is saved
    /// before Codex is answered: a reply Relaycast sends again is skipped,
    /// and one whose record cannot be saved never acts (its request expires
    /// to a refusal). Anyone else's such text is an ordinary message.
    pub(crate) async fn owner_reply(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> OwnerReply {
        if let Some(provider) = crate::relay::harness::runtime::catalog(&registration.target) {
            if let Some(reply) = provider.mobile_reply(self, registration, delivery).await {
                return reply;
            }
        }
        let text = delivery.text.as_deref().unwrap_or_default();
        let Some((decision, reference)) = parse_reply(text) else {
            return OwnerReply::NotOne;
        };
        if registration.target.kind == SessionKind::External {
            return self
                .extension_permission(registration, delivery, decision, reference)
                .await;
        }
        let Some(channel) = ApprovalChannel::for_registration(self, registration) else {
            return OwnerReply::NotOne;
        };
        let Some(approver) = self.approver(registration, delivery, reference).await else {
            return OwnerReply::NotOne;
        };
        // Choice replies supply tool input. Only the verified machine owner
        // may supply it.
        if matches!(decision, ReplyDecision::Choose(_)) && !matches!(approver, Approver::Owner(_)) {
            return OwnerReply::NotOne;
        }
        if self
            .store
            .remember(|store| store.record_injected(&delivery.id))
            .is_err()
        {
            return OwnerReply::Unsaved;
        }
        let (thread, sender) = (&registration.target.id, delivery.sender_id.as_deref());
        let harness = channel.label;
        let result = channel.reply(thread, reference, sender, approver.id(), decision);
        crate::relay::diagnostics::write(format_args!(
            "{}",
            audit_line(harness, &registration.name, reference, &approver, result)
        ));
        OwnerReply::Settled(format!(
            "{harness} approval reply from {}: {result:?}",
            approver.describe()
        ))
    }

    // Third-party permissions are opt-in and owner-only. Never let an external
    // registration fall through to either built-in's request store.
    async fn extension_permission(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        decision: ReplyDecision,
        reference: &str,
    ) -> OwnerReply {
        use crate::relay::{
            harness::{extension, sessions},
            sessions::SessionPartition,
        };
        let target = &registration.target;
        let Some(id) = extension::owner(target) else {
            return OwnerReply::NotOne;
        };
        let Some(adapter) = sessions::facet(SessionPartition::Extension(id)) else {
            return OwnerReply::NotOne;
        };
        if matches!(decision, ReplyDecision::Choose(_))
            || !registration
                .spawn
                .as_ref()
                .is_some_and(|s| s.harness == id.name() && s.taken_over_at.is_none())
            || registration.archived_at.is_some()
            || !direct_from(delivery, delivery.sender_id.as_deref())
            || !self.organization_admits(registration, delivery)
            || !adapter.permission_open(target, reference)
        {
            return OwnerReply::NotOne;
        }
        let Some((_, owner)) = self.verified_owner(registration).await else {
            return OwnerReply::NotOne;
        };
        if !direct_from(delivery, Some(&owner))
            || !self
                .store
                .read(|store| store.registration_for(target) == Some(registration))
            || !adapter.permission_open(target, reference)
        {
            return OwnerReply::NotOne;
        }
        if self
            .store
            .remember(|store| store.record_injected(&delivery.id))
            .is_err()
        {
            return OwnerReply::Unsaved;
        }
        let answered = adapter.decide_permission(
            target,
            reference,
            matches!(decision, ReplyDecision::Approve),
        );
        OwnerReply::Settled(format!(
            "{} owner permission reply accepted: {answered}",
            id.label()
        ))
    }
}
