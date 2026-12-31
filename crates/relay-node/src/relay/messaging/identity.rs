//! Person relay identity lookup, Cloud credential refresh, and gate enrolment.

use super::{
    account_key, gate_identity_error, gate_person_name, person_channel, person_gate_waiting,
    sign_in_required, stored_workspace_of, text, workspace_changed, PersonIdentity,
};
use crate::relay::cloud_session::{segment, CloudAccount, CloudError};
use crate::relay::daemon::Core;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::push::PushTarget;
use crate::relay::workspace::{validated_base_url, Secret, Workspace};
use serde_json::json;

impl Core {
    /// The identity in memory, when it belongs to the account signed in
    /// now. Anything read for another account is forgotten.
    pub(crate) fn current_identity(&self) -> Option<PersonIdentity> {
        let key = self.plugins.cloud.account().map(|a| account_key(&a));
        let mut state = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (&state.identity, key) {
            (Some((owner, identity)), Some(key)) if *owner == key => Some(identity.clone()),
            (None, _) => None,
            _ => {
                state.reset();
                None
            }
        }
    }

    /// Your relay identity for the signed-in account, from memory or Cloud
    /// (or relaygate, on a gate-only install). `refresh` asks again, for a
    /// token Relaycast refused.
    pub(crate) async fn person_identity(&self, refresh: bool) -> Result<PersonIdentity, RpcError> {
        let refused = refresh
            .then(|| self.current_identity().map(|identity| identity.token))
            .flatten();
        self.person_identity_unless(refresh, refused).await
    }

    /// Your relay identity again after `refused` (the token a call used)
    /// was rejected. With a key this asks Cloud again, as
    /// `person_identity(true)` does. Through a gate, a token renewed
    /// meanwhile is kept: only `refused` is never handed out again.
    pub(crate) async fn person_identity_refused(
        &self,
        refused: &Secret,
    ) -> Result<PersonIdentity, RpcError> {
        self.person_identity_unless(true, Some(refused.clone()))
            .await
    }

    async fn person_identity_unless(
        &self,
        refresh: bool,
        refused: Option<Secret>,
    ) -> Result<PersonIdentity, RpcError> {
        let Some(account) = self.plugins.cloud.account() else {
            // Signed out: forget what was read for the last account.
            self.current_identity();
            return Err(sign_in_required());
        };
        let gate_url = self.person_gate_url();
        if let Some(identity) = self.current_identity().filter(|identity| {
            !refresh
                && !self.person_gate_due()
                && !self.person_token_refused(&identity.token)
                && gate_url
                    .as_ref()
                    .is_none_or(|gate| *gate == identity.base_url)
        }) {
            return Ok(identity);
        }
        if let Some(gate_url) = gate_url {
            return self
                .person_identity_at_gate(&account, &gate_url, refused.as_ref())
                .await;
        }
        let path = format!(
            "/workspaces/{}/messaging/identity/credential",
            segment(&account.workspace_id)
        );
        let asked_in = self.stored_workspace();
        let body = match self
            .plugins
            .cloud
            .request("POST", path, Some(json!({})))
            .await
        {
            Ok(body) => body,
            Err(CloudError::GateOnly { relaygate_url }) => {
                let gate_url = self.adopt_gate_url(&account, asked_in, relaygate_url)?;
                return self
                    .person_identity_at_gate(&account, &gate_url, refused.as_ref())
                    .await;
            }
            Err(CloudError::SignedOut | CloudError::Rejected) => return Err(sign_in_required()),
            Err(error) => return Err(RpcError::cloud(&error)),
        };
        // Signed out, or another account signed in, while it was asked
        // for: the credential may be the next account's session's, and is
        // not this account's to keep or hand out (as at the gate).
        if self.plugins.cloud.account().map(|a| account_key(&a)) != Some(account_key(&account)) {
            return Err(sign_in_required());
        }
        let identity = &body["identity"];
        let (Some(name), Some(agent_id), Some(token), Some(base_url)) = (
            text(&identity["name"]),
            text(&identity["agentId"]),
            text(&identity["token"]),
            identity["relaycastUrl"]
                .as_str()
                .and_then(validated_base_url),
        ) else {
            return Err(RpcError::new(
                ErrorKind::CloudFailed,
                "Agent Relay did not return your relay identity.",
            ));
        };
        let identity = PersonIdentity {
            name,
            agent_id,
            token: Secret::new(token),
            base_url,
        };
        {
            let mut state = self
                .messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .identity
                .as_ref()
                .is_some_and(|(owner, _)| *owner != account_key(&account))
            {
                state.reset();
            }
            state.identity = Some((account_key(&account), identity.clone()));
            state.gate = None;
            state.refused = None;
        }
        if let Some(core) = self.arc() {
            tokio::spawn(async move { core.sync_agents().await });
        }
        Ok(identity)
    }

    /// The relaygate your identity enrols at: the gate-only workspace's, or
    /// one kept in the store (adopted from a `gate_only` refusal) before
    /// the workspace was resolved again. None with a workspace key.
    fn person_gate_url(&self) -> Option<String> {
        self.workspace()
            .filter(Workspace::is_gate_only)
            .and_then(|workspace| workspace.gate_url)
            .or_else(|| {
                self.store.read(|store| {
                    store
                        .cloud
                        .as_ref()
                        .and_then(|cloud| cloud.gate_url.as_deref())
                        .and_then(validated_base_url)
                })
            })
    }

    /// Which stored workspace a request was made in: its key, address and
    /// Agent Relay workspace. Another workspace saved meanwhile differs.
    fn stored_workspace(&self) -> Option<(Secret, String, Option<String>)> {
        self.store.read(stored_workspace_of)
    }

    /// The gate a `gate_only` refusal of the identity route named, kept in
    /// the store as a gate-only resolve keeps it, unless a gate is known
    /// already (then that one is used). A refusal that names no valid gate
    /// leaves nothing to message through. `account` asked while `asked_in`
    /// was stored: a refusal that arrives after a sign-out, another account
    /// or another workspace belongs to none of them and is neither kept nor
    /// used.
    fn adopt_gate_url(
        &self,
        account: &CloudAccount,
        asked_in: Option<(Secret, String, Option<String>)>,
        offered: Option<String>,
    ) -> Result<String, RpcError> {
        if self.plugins.cloud.account().map(|a| account_key(&a)) != Some(account_key(account)) {
            return Err(sign_in_required());
        }
        // As the file holds it now: another process may have saved the
        // workspace you switched to.
        let unchanged = self
            .store
            .update_latest(|store| stored_workspace_of(store) == asked_in)
            .unwrap_or_else(|_| self.stored_workspace() == asked_in);
        if !unchanged {
            return Err(workspace_changed());
        }
        if let Some(known) = self.person_gate_url() {
            return Ok(known);
        }
        let gate = offered.ok_or_else(|| {
            RpcError::new(
                ErrorKind::CloudRefused,
                "Messaging as yourself is unavailable: this workspace is gate-only, and Agent Relay named no relaygate to message through.",
            )
        })?;
        // A failed save is not fatal here: you still message through the
        // gate now, and the next refusal adopts it again.
        // Checked again as it saves, so a workspace saved in between keeps
        // its own credentials and the gate is not used either.
        let saved = self.store.update_latest(|store| {
            if stored_workspace_of(store) != asked_in {
                return false;
            }
            if let Some(cloud) = store.cloud.as_mut().filter(|c| c.gate_url.is_none()) {
                cloud.gate_url = Some(gate.clone());
            }
            true
        });
        if let Ok(false) = saved {
            return Err(workspace_changed());
        }
        Ok(gate)
    }

    /// Whether relaygate rejected `token`, your identity's `rg_` token.
    fn person_token_refused(&self, token: &Secret) -> bool {
        self.messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refused
            .as_ref()
            == Some(token)
    }

    /// Whether your identity's `rg_` token (gate-only) is due for renewal.
    pub(crate) fn person_gate_due(&self) -> bool {
        let state = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .gate
            .as_ref()
            .is_some_and(|gate| gate.due(chrono::Utc::now()))
    }

    /// Whether your identity's `rg_` token (gate-only) has expired.
    fn person_gate_expired(&self) -> bool {
        let state = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .gate
            .as_ref()
            .is_some_and(|gate| gate.expired(chrono::Utc::now()))
    }

    /// The renewal key of your gate identity, `@name`, when it is held.
    pub(crate) fn person_gate_channel(&self) -> Option<String> {
        let state = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.gate.as_ref()?;
        state
            .identity
            .as_ref()
            .map(|(_, identity)| person_channel(&identity.name))
    }

    /// Enrols (or enrols again, for a new token) your identity at
    /// `gate_url` as one more agent: [`gate_person_name`], the device token,
    /// and the recovery proof kept for that name. One enrolment runs at a
    /// time; a caller that waited for another's uses the token it got.
    /// `refused`: a token the gate rejected, never handed out again.
    ///
    /// A token that is due but has not expired keeps working: when
    /// enrolling again fails, or the gate's wait after a failure is not
    /// over, it is returned instead of the error. Without one, the wait is
    /// an error that says when to try again; no request is sent before it.
    async fn person_identity_at_gate(
        &self,
        account: &CloudAccount,
        gate_url: &str,
        refused: Option<&Secret>,
    ) -> Result<PersonIdentity, RpcError> {
        let user_id = account
            .user_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(sign_in_required)?;
        let name = gate_person_name(user_id);
        let channel = person_channel(&name);
        let lock = self.gate_locks.get(&channel);
        let _enrolling = lock.lock().await;
        if let Some(refused) = refused {
            let mut state = self
                .messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .identity
                .as_ref()
                .is_some_and(|(_, identity)| identity.token == *refused)
            {
                state.refused = Some(refused.clone());
            }
        }
        let held = self.current_identity().filter(|identity| {
            identity.base_url == gate_url
                && identity.name == name
                && !self.person_token_refused(&identity.token)
        });
        if let Some(identity) = held.clone().filter(|_| !self.person_gate_due()) {
            return Ok(identity);
        }
        let usable = held.filter(|_| !self.person_gate_expired());
        if let Some((wait, why)) = self.person_renewal_wait(&channel) {
            return usable.ok_or_else(|| person_gate_waiting(wait, why));
        }
        let enrolled = self.enrol_at_gate(gate_url, &name, None).await;
        // Signed out, or another account signed in, while it enrolled:
        // neither the new token nor the one held before is this person's
        // to keep or hand out.
        if self.plugins.cloud.account().map(|a| account_key(&a)) != Some(account_key(account)) {
            return Err(sign_in_required());
        }
        let (issued, enrolment) = match enrolled {
            Ok(enrolled) => enrolled,
            Err(error) => {
                // Signed out, nothing was sent: nothing to wait for.
                if error.data.kind != ErrorKind::NotSignedIn || self.device_token().await.is_ok() {
                    self.person_renewal_failed(&channel, &error);
                }
                return usable.ok_or_else(|| gate_identity_error(error));
            }
        };
        let identity = PersonIdentity {
            name,
            agent_id: issued.agent_id,
            token: issued.token,
            base_url: gate_url.to_owned(),
        };
        {
            let mut state = self
                .messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state
                .identity
                .as_ref()
                .is_some_and(|(owner, _)| *owner != account_key(account))
            {
                state.reset();
            }
            state.identity = Some((account_key(account), identity.clone()));
            state.gate = Some(enrolment);
            state.refused = None;
        }
        self.forget_gate_renewal(&channel);
        if let Some(core) = self.arc() {
            tokio::spawn(async move { core.sync_agents().await });
        }
        Ok(identity)
    }

    /// The push channel for your identity, once it is known.
    pub(crate) fn person_push_target(&self) -> Option<PushTarget> {
        let identity = self
            .current_identity()
            .filter(|identity| !self.person_token_refused(&identity.token))?;
        let workspace = self.person_scope(&identity);
        Some(PushTarget {
            agent: person_channel(&identity.name),
            base_url: identity.base_url,
            token: identity.token,
            workspace,
            machine_address: None,
        })
    }

    pub(crate) fn is_person(&self, agent: &str) -> bool {
        self.current_identity()
            .is_some_and(|identity| person_channel(&identity.name) == agent)
    }
}
