//! Claude Code delivery consent controls and approval handling.

use super::policy::Delivery;
use super::DeliveryOutcome;
use crate::relay::backoff::WorkspaceScope;
use crate::relay::claude_delivery_policy::{Decision as ClaudeConsent, PriorOutcome};
use crate::relay::contract::claude_delivery::ClaudeDeliveryStatus;
use crate::relay::daemon::Core;
use crate::relay::protocol::RpcError;
use crate::relay::store::{Registration, SessionKind};
use crate::relay::workspace::Secret;
use std::sync::Arc;

fn claude_policy_error(error: String) -> RpcError {
    RpcError::new(
        crate::relay::protocol::ErrorKind::StoreFailed,
        format!("Could not save Claude Code delivery choices. {error}"),
    )
}

impl Core {
    pub(super) fn scope_claude_delivery(&self) -> Result<(), String> {
        let Some(workspace) = self.workspace() else {
            // Discovery can briefly have no answer while registrations still
            // drain. Keep the last durable scope instead of treating absence
            // as a workspace change and erasing its safety state.
            return Ok(());
        };
        let scope =
            WorkspaceScope::credential(&workspace.base_url, &workspace.key, "Claude delivery")
                .key()
                .to_string();
        self.claude_delivery.use_workspace(&scope).map(drop)
    }

    pub fn claude_delivery_status(&self) -> ClaudeDeliveryStatus {
        let _ = self.scope_claude_delivery();
        let registrations = self.store.read(|store| store.registrations.clone());
        self.claude_delivery.status(&registrations)
    }

    pub fn set_claude_delivery_restricted(&self, restricted: bool) -> Result<(), RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        self.claude_delivery
            .set_restricted(restricted)
            .map_err(claude_policy_error)?;
        self.request_claude_drains();
        Ok(())
    }

    pub fn set_claude_session_delivery(
        &self,
        session_id: &str,
        direct: bool,
    ) -> Result<(), RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        let known = self.store.read(|store| {
            store.registrations.iter().any(|registration| {
                registration.target.kind == SessionKind::ClaudeTerminal
                    && registration.target.id == session_id
            })
        });
        if !known {
            return Err(RpcError::invalid_params(
                "Choose a local Claude Code session.",
            ));
        }
        self.claude_delivery
            .set_session(session_id, direct)
            .map_err(claude_policy_error)?;
        self.request_claude_drains();
        Ok(())
    }

    pub fn set_claude_sender_delivery(
        &self,
        sender: &str,
        name: &str,
        allowed: bool,
    ) -> Result<(), RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        if allowed && self.claude_delivery.organization_holds() {
            return Err(RpcError::setting_refused(
                crate::relay::claude_delivery_policy::ORGANIZATION_HOLD_REFUSAL.to_string(),
            ));
        }
        if sender.trim().is_empty() || sender.len() > 512 || name.len() > 256 {
            return Err(RpcError::invalid_params("Choose a valid workspace member."));
        }
        self.claude_delivery
            .set_sender(sender, name, allowed)
            .map_err(claude_policy_error)?;
        self.request_claude_drains();
        Ok(())
    }

    fn request_claude_drains(&self) {
        for name in self.store.read(|store| {
            store
                .registrations
                .iter()
                .filter(|registration| registration.target.kind == SessionKind::ClaudeTerminal)
                .map(|registration| registration.name.clone())
                .collect::<Vec<_>>()
        }) {
            self.request_drain(&name);
        }
    }

    fn hold_claude_delivery(&self, registration: &Registration, delivery: &Delivery) {
        let reason = if self.claude_delivery.organization_holds() {
            crate::relay::claude_delivery_policy::ORGANIZATION_HOLD_REASON
        } else {
            "Waiting for your approval in Agent Relay."
        };
        match self.claude_delivery.hold(registration, delivery) {
            Ok(true) => self.record(
                registration,
                delivery,
                DeliveryOutcome::Waiting,
                Some(reason.into()),
            ),
            Ok(false) => {}
            Err(error) => self.record(
                registration,
                delivery,
                DeliveryOutcome::Failed,
                Some(format!("Could not save the approval request — {error}")),
            ),
        }
    }

    pub fn approve_claude_delivery(&self, id: &str) -> Result<bool, RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        let agent = self
            .claude_delivery
            .approve(id)
            .map_err(claude_policy_error)?;
        if let Some(agent) = &agent {
            self.request_drain(agent);
        }
        Ok(agent.is_some())
    }

    pub fn dismiss_claude_delivery(&self, id: &str) -> Result<bool, RpcError> {
        self.scope_claude_delivery().map_err(claude_policy_error)?;
        let agent = self
            .claude_delivery
            .dismiss(id)
            .map_err(claude_policy_error)?;
        if let Some(agent) = &agent {
            self.request_drain(agent);
        }
        Ok(agent.is_some())
    }

    /// Applies the chat's delivery consent `decision` to `delivery`: `true`
    /// when it delivers; otherwise holds, dismisses, re-reads or settles
    /// the delivery as the decision says and answers `false`.
    pub(super) async fn apply_consent(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        decision: ClaudeConsent,
        from_push: bool,
        (workspace, base, token): (&WorkspaceScope, &str, &Secret),
    ) -> bool {
        match decision {
            ClaudeConsent::Deliver => true,
            ClaudeConsent::Hold => {
                self.hold_claude_delivery(registration, delivery);
                false
            }
            ClaudeConsent::Dismiss => {
                if self
                    .relaycast_ack(workspace, base, token, &delivery.id)
                    .await
                {
                    self.claude_delivery.finish(&delivery.id);
                }
                self.record(
                    registration,
                    delivery,
                    DeliveryOutcome::Skipped,
                    Some("Dismissed by the local user.".into()),
                );
                false
            }
            ClaudeConsent::ReadQueue => {
                if from_push {
                    self.request_drain(&registration.name);
                } else {
                    // The full queue record is also missing an authenticated
                    // address. Keep it visible for a one-time choice, but do
                    // not offer a persistent sender exception.
                    self.hold_claude_delivery(registration, delivery);
                }
                false
            }
            ClaudeConsent::Handled(outcome) => {
                self.settle_handled_consent(
                    registration,
                    delivery,
                    outcome,
                    (workspace, base, token),
                )
                .await;
                false
            }
        }
    }

    async fn settle_handled_consent(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        outcome: PriorOutcome,
        (workspace, base, token): (&WorkspaceScope, &str, &Secret),
    ) {
        let recorded = match &outcome {
            PriorOutcome::Delivered => self.store.remember(|store| {
                store.record_injected(&delivery.id);
            }),
            PriorOutcome::InDoubt => self.store.remember(|store| {
                store.record_in_doubt(&delivery.id);
            }),
            PriorOutcome::Refused(reason) => self.store.remember(|store| {
                store.queue_refusal_with_reason(&delivery.id, &registration.agent_id, Some(reason));
            }),
        };
        if recorded.is_err() {
            return;
        }
        match outcome {
            PriorOutcome::Delivered => {
                let _ = self
                    .relaycast_ack(workspace, base, token, &delivery.id)
                    .await;
            }
            PriorOutcome::InDoubt => {
                let _ = self
                    .relaycast_fail(
                        workspace,
                        base,
                        token,
                        &delivery.id,
                        "in doubt, not resent",
                        false,
                    )
                    .await;
            }
            PriorOutcome::Refused(_) => {
                self.settle_refused_delivery(registration, token, &delivery.id)
                    .await;
            }
        }
        self.claude_delivery.finish(&delivery.id);
    }
}
