//! Cloud checks both ends of the exact pending message against immutable bindings.
use crate::relay::cloud_session::segment;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::inject::InjectOutcome;
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;
use serde_json::{json, Value};

pub(crate) const REFUSAL: &str = "Antigravity delivery requires verified ownership.";

fn same_owner(answer: &Value, sender: &str, owner: &str) -> bool {
    !sender.trim().is_empty()
        && !owner.trim().is_empty()
        && answer["classification"].as_str() == Some("owner")
        && answer["originating_agent_id"].as_str() == Some(sender)
        && answer["authorizing_human_id"].as_str() == Some(owner)
}

pub(crate) fn has_ownership_inputs(delivery: &Delivery) -> bool {
    !delivery.message_id.trim().is_empty()
        && delivery
            .sender_id
            .as_ref()
            .is_some_and(|id| !id.trim().is_empty())
}

impl Core {
    pub(crate) async fn withdraw_antigravity(
        &self,
        registration: &Registration,
        message_id: &str,
    ) -> InjectOutcome {
        let injector = self.plugins.injector.clone();
        let target = registration.target.clone();
        let message_id = message_id.to_owned();
        tokio::task::spawn_blocking(move || injector.withdraw_antigravity(&target, &message_id))
            .await
            .unwrap_or_else(|_| {
                InjectOutcome::WaitingForTurn(
                    "Could not confirm withdrawal of the Antigravity delivery offer.".into(),
                )
            })
    }

    pub(crate) async fn antigravity_owner_verified(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        token: &Secret,
    ) -> bool {
        let generation = self.plugins.cloud.identity_sync_generation();
        let Some(account) = self.plugins.cloud.account() else {
            return false;
        };
        let (Some(owner), Some(sender)) =
            (account.user_id.as_deref(), delivery.sender_id.as_deref())
        else {
            return false;
        };
        let Some(workspace) = self.workspace() else {
            return false;
        };
        if workspace.base_url != registration.base_url
            || self.key_for(registration).as_ref() != Some(&workspace.key)
            || !has_ownership_inputs(delivery)
        {
            return false;
        }
        let path = format!(
            "/workspaces/{}/messaging/native-authority",
            segment(&account.workspace_id)
        );
        let body = json!({
            "recipient_agent_id": registration.agent_id,
            "recipient_token": token.expose(),
            "message_id": delivery.message_id,
        });
        self.plugins
            .cloud
            .request("POST", path, Some(body))
            .await
            .is_ok_and(|answer| same_owner(&answer, sender, owner))
            && self.plugins.cloud.identity_sync_generation() == generation
            && self.plugins.cloud.account() == Some(account)
            && self.workspace().as_ref() == Some(&workspace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_verdict_cannot_prove_a_different_owner() {
        // Cloud uses this same response for an unknown and a differently owned sender.
        let peer = json!({"classification": "peer", "originating_agent_id": "sender", "authorizing_human_id": null});
        assert!(!same_owner(&peer, "sender", "person"));
        // Cloud may also return early, before verifying the pending delivery.
        let early = json!({"classification": "peer", "originating_agent_id": null, "authorizing_human_id": null});
        assert!(!same_owner(&early, "sender", "person"));
    }

    #[test]
    fn requires_matching_verified_identity_for_both_ends() {
        let mut answer = json!({"classification": "owner", "originating_agent_id": "sender", "authorizing_human_id": "person"});
        assert!(same_owner(&answer, "sender", "person"));
        assert!(!same_owner(&answer, "other", "person"));
        assert!(!same_owner(&answer, "sender", "other"));
        answer["classification"] = json!("peer");
        assert!(!same_owner(&answer, "sender", "person"));
        assert!(!same_owner(&Value::Null, "", ""));
    }
}
