//! Core integration for attesting, framing, redeeming, and withdrawing delegated approvals.
use super::{
    accept, approval_failure_notice_for_site, approver_claim, key_id, log, reason_code, verify,
    Accept, Action, Attestation, Condition, Expected, Redeemed, Refusal, VerificationFailure,
    GATE_ONLY, MAX_CONDITIONS, NEVER_CHANGED_BY_DELEGATES, PUBLIC_STAGING_SITE, SETTING,
};
use crate::relay::cloud_session::{segment, CloudError};
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;
use serde_json::{json, Value};

fn cloud_attest_failure(error: &CloudError, site_url: &str) -> VerificationFailure {
    match error {
        CloudError::SignedOut => VerificationFailure::SignedOut,
        CloudError::Status {
            status: 403,
            message: Some(message),
            ..
        } if site_url == PUBLIC_STAGING_SITE => match message.as_str() {
            "desktop_credential_required" => VerificationFailure::DesktopCredentialRequired,
            "desktop_proof_required" => VerificationFailure::DesktopProofRequired,
            "desktop_proof_unavailable" => VerificationFailure::DesktopProofUnavailable,
            "workspace_membership_required" => VerificationFailure::WorkspaceMembershipRequired,
            "workspace_membership_unavailable" => {
                VerificationFailure::WorkspaceMembershipUnavailable
            }
            _ => VerificationFailure::CloudRefusedSignIn,
        },
        CloudError::Rejected
        | CloudError::Status {
            status: 401 | 403, ..
        } => VerificationFailure::CloudRefusedSignIn,
        CloudError::GateOnly { .. } => VerificationFailure::GateOnly,
        _ => VerificationFailure::CloudUnavailable,
    }
}

fn log_attest_error(id: &str, error: &CloudError, site_url: &str, failure: VerificationFailure) {
    if let CloudError::Status { status, .. } = error {
        if site_url == PUBLIC_STAGING_SITE {
            log(format_args!(
                "message {id}: Cloud did not attest: HTTP {status} ({})",
                failure.description(),
            ));
        } else {
            log(format_args!(
                "message {id}: Cloud did not attest: HTTP {status}"
            ));
        }
    } else {
        log(format_args!(
            "message {id}: Cloud did not attest: {}",
            failure.description()
        ));
    }
}

fn redeem_http_reason(status: u16, code: Option<&str>) -> &str {
    code.filter(|code| {
        !code.is_empty()
            && code.len() <= 64
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
    .unwrap_or(match status {
        400 => "invalid_request",
        403 => "forbidden",
        404 => "not_found",
        409 => "conflict",
        429 => "rate_limited",
        _ => "refused",
    })
}

fn cloud_reason(value: &Value) -> &str {
    value
        .as_str()
        .filter(|reason| {
            !reason.is_empty()
                && reason.len() <= 64
                && reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        })
        .unwrap_or("refused")
}

impl Core {
    /// Why approvals from owners' delegates cannot work here: on a gate-only
    /// install, [`GATE_ONLY`].
    pub(crate) fn delegation_unavailable(&self) -> Option<&'static str> {
        self.workspace()
            .is_some_and(|workspace| workspace.is_gate_only())
            .then_some(GATE_ONLY)
    }

    /// Verifies an attached owner approval for this recipient. Callers check
    /// `has_owner_approval` before asking for an attestation.
    pub(in crate::relay) async fn attest_delegation(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        token: &Secret,
    ) -> Result<Attestation, VerificationFailure> {
        let accept = self.store.read(accept);
        let id = &delivery.message_id;
        if accept == Accept::Off {
            log(format_args!("message {id}: {SETTING} is off"));
            return Err(VerificationFailure::Disabled);
        }
        if self.delegation_unavailable().is_some() {
            log(format_args!(
                "message {id}: not available on a gate-only install"
            ));
            return Err(VerificationFailure::GateOnly);
        }
        let Some(account) = self.plugins.cloud.account() else {
            log(format_args!("message {id}: not signed in to Agent Relay"));
            return Err(VerificationFailure::SignedOut);
        };
        let path = format!(
            "/workspaces/{}/messaging/delegation",
            segment(&account.workspace_id)
        );
        let body = json!({
            "recipient_agent_id": registration.agent_id,
            "recipient_token": token.expose(),
            "message_id": delivery.message_id,
            "accept": accept.name(),
        });
        let answer = match self.plugins.cloud.request("POST", path, Some(body)).await {
            Ok(answer) => answer,
            Err(error) => {
                let failure = cloud_attest_failure(&error, &account.site_url);
                log_attest_error(id, &error, &account.site_url, failure);
                return Err(failure);
            }
        };
        let jws = match (answer["verdict"].as_str(), answer["attestation"].as_str()) {
            (Some("delegate"), Some(jws)) => jws.to_string(),
            _ => {
                let reason = answer["reason"].as_str().unwrap_or_default();
                let failure = VerificationFailure::from_cloud_reason(reason);
                // Cloud's own code too: several share one description, and
                // `unavailable` is Cloud's answer, not a failed request.
                log(format_args!(
                    "message {id}: no delegate verdict: {} ({})",
                    failure.description(),
                    reason_code(reason)
                ));
                return Err(failure);
            }
        };
        let kid = key_id(&jws).unwrap_or_default();
        let Some(keys) = self.delegation_keys.for_kid(&kid).await else {
            log(format_args!(
                "message {id}: Cloud's delegation keys could not be read"
            ));
            return Err(VerificationFailure::KeysUnreadable);
        };
        if keys.is_empty() {
            let failure = VerificationFailure::NoPublishedKeys;
            log(format_args!("message {id}: {}", failure.description()));
            return Err(failure);
        }
        let expected = Expected {
            workspace_id: &account.workspace_id,
            message_id: &delivery.message_id,
            recipient_agent_id: &registration.agent_id,
            sender_id: delivery.sender_id.as_deref(),
            now: crate::relay::state::now_ms() / 1000,
        };
        match verify(&jws, &keys, expected) {
            // The person may have turned delegation off or narrowed it, or
            // the install become gate-only, while Cloud and the keys were
            // asked: the choice in force now decides.
            Ok(claims)
                if self.delegation_unavailable().is_some()
                    || !self.store.read(self::accept).permits(&claims.standing) =>
            {
                log(format_args!(
                    "message {id}: {SETTING} no longer accepts this approval"
                ));
                Err(VerificationFailure::RecipientPolicy)
            }
            Ok(claims) => {
                log(format_args!(
                    "message {id}: verified approval {} (grant {}, jti {})",
                    claims.approval_id, claims.grant_id, claims.jti
                ));
                Ok(Attestation { claims, jws })
            }
            Err(refusal) => {
                log(format_args!("message {id}: attestation refused: {refusal}"));
                Err(match refusal {
                    Refusal::UnknownKey => VerificationFailure::UnknownKey,
                    _ => VerificationFailure::InvalidAttestation,
                })
            }
        }
    }

    /// `text` with the delegate line (`policy::delegate_line`) under its
    /// attribution when Cloud attests the attached approval, or a notice
    /// naming why it could not be verified.
    pub(crate) async fn with_delegation(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        token: &Secret,
        text: String,
    ) -> String {
        self.with_delegation_for_site(
            registration,
            delivery,
            token,
            text,
            crate::relay::links::built_in_site_url(),
        )
        .await
    }

    pub(super) async fn with_delegation_for_site(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        token: &Secret,
        text: String,
        site: &str,
    ) -> String {
        use crate::relay::delivery::policy::{delegate_framed, with_delegate_line};
        // An owner or leader frame keeps its line; a verified delegate line
        // goes under it (design §9.1).
        if !delivery.has_owner_approval || delegate_framed(&text) {
            return text;
        }
        match self.attest_delegation(registration, delivery, token).await {
            // A config_change only ever changes this session, and never its
            // delegation settings (Cloud refuses these too).
            Ok(attestation)
                if attestation.claims.actions.iter().any(|action| {
                    action.config_change().is_some_and(|(agent, setting, _)| {
                        agent != registration.agent_id
                            || NEVER_CHANGED_BY_DELEGATES.contains(&setting)
                    })
                }) =>
            {
                log(format_args!(
                    "message {}: a config_change of another agent or of a delegation setting",
                    delivery.message_id
                ));
                approval_failure_notice_for_site(text, VerificationFailure::RecipientPolicy, site)
            }
            Ok(attestation) => {
                self.delegation_recipients.remember(
                    &attestation.claims.approval_id,
                    &attestation.claims.recipient_agent_id,
                );
                let delegate = delivery.sender.as_deref().unwrap_or("a teammate");
                with_delegate_line(&text, delegate, &attestation.claims)
            }
            Err(failure) => approval_failure_notice_for_site(text, failure, site),
        }
    }

    /// Redeems single-use approval `approval_id` for `action`, as
    /// `registration`'s own agent with its `token`, right before the
    /// session acts on it (`POST /messaging/delegation/redeem`).
    pub(crate) async fn redeem_delegation(
        &self,
        registration: &Registration,
        token: &Secret,
        approval_id: &str,
        action: &Action,
    ) -> Redeemed {
        let unavailable = || Redeemed::refused("unavailable");
        if self.delegation_unavailable().is_some() {
            return unavailable();
        }
        let Some(account) = self.plugins.cloud.account() else {
            return unavailable();
        };
        let path = format!(
            "/workspaces/{}/messaging/delegation/redeem",
            segment(&account.workspace_id)
        );
        let body = json!({
            "recipient_agent_id": registration.agent_id,
            "recipient_token": token.expose(),
            "approval_id": approval_id,
            "action": {"class": action.class, "target": action.target},
        });
        match self.plugins.cloud.request("POST", path, Some(body)).await {
            Ok(answer) if answer["ok"].as_bool() == Some(true) => {
                log(format_args!("redeemed approval {approval_id}"));
                // Only a full commit id is passed on as what was checked.
                let checked = answer["checked"]["head_sha"]
                    .as_str()
                    .filter(|sha| {
                        sha.len() == 40
                            && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
                    .map(|sha| json!({"head_sha": sha}));
                Redeemed::Ok {
                    consumed: answer["consumed"].as_bool() == Some(true),
                    checked,
                    approver: approver_claim(&answer),
                }
            }
            Ok(answer) => {
                let reason = cloud_reason(&answer["reason"]).to_string();
                log(format_args!(
                    "approval {approval_id} not redeemed: {reason}"
                ));
                // The unmet conditions, as v1 conditions only.
                let unmet = answer["unmet"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|condition| {
                        serde_json::from_value::<Condition>((*condition).clone())
                            .is_ok_and(|condition| condition.is_valid())
                    })
                    .take(MAX_CONDITIONS)
                    .cloned()
                    .collect();
                Redeemed::Refused { reason, unmet }
            }
            // Cloud's refusal of the request itself (a 4xx) is a refusal;
            // anything else leaves the approval as it was.
            Err(CloudError::Status { status, code, .. }) if (400..500).contains(&status) => {
                let reason = redeem_http_reason(status, code.as_deref());
                log(format_args!(
                    "approval {approval_id} not redeemed: {reason} (HTTP {status})"
                ));
                Redeemed::refused(reason)
            }
            Err(CloudError::Rejected) => Redeemed::refused("unauthorized"),
            Err(_) => unavailable(),
        }
    }

    /// Withdraws approval `approval_id`, which `registration`'s own agent
    /// sent as a delegate (`POST /messaging/delegation/withdraw`): narrowing
    /// only, for a later "no" from the owner. `{"ok":true}` or
    /// `{"ok":false,"reason":…}`, `unavailable` when Cloud cannot be asked.
    pub(crate) async fn withdraw_delegation(
        &self,
        registration: &Registration,
        token: &Secret,
        approval_id: &str,
    ) -> Value {
        let refused = |reason: &str| json!({"ok": false, "reason": reason});
        if self.delegation_unavailable().is_some() {
            return refused("unavailable");
        }
        let Some(account) = self.plugins.cloud.account() else {
            return refused("unavailable");
        };
        let path = format!(
            "/workspaces/{}/messaging/delegation/withdraw",
            segment(&account.workspace_id)
        );
        let body = json!({
            "delegate_agent_id": registration.agent_id,
            "delegate_token": token.expose(),
            "approval_id": approval_id,
        });
        match self.plugins.cloud.request("POST", path, Some(body)).await {
            Ok(answer) if answer["ok"].as_bool() == Some(true) => {
                log(format_args!("withdrew approval {approval_id}"));
                json!({"ok": true})
            }
            Ok(answer) => refused(cloud_reason(&answer["reason"])),
            Err(CloudError::Status { status, .. }) if (400..500).contains(&status) => {
                refused("refused")
            }
            Err(_) => refused("unavailable"),
        }
    }
}
