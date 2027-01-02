//! Owner-native input selection and Cloud-attested owner-bot authority verification.
use super::{direct_from, OWNER_DELEGATE_WAIT};
use crate::relay::cloud_session::{
    CloudAccount, OwnerInputAttestation, OwnerInputBinding, OwnerInputVerdict,
};
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::owner_input::{Authority, Failure, NativeSelection};
use crate::relay::sdk_gaps;
use crate::relay::spawn::report_back;
use crate::relay::store::{Registration, SessionKind};
use crate::relay::workspace::Workspace;

fn native_input_unselected(selected: bool, reason: &'static str) -> Failure {
    if selected {
        Failure::Refused(reason)
    } else {
        Failure::NotOwner(reason)
    }
}

impl Core {
    /// Whether `delivery` selects owner-native input (the owner or an
    /// account-attested owner bot), including a pinned selection on retry.
    pub(crate) async fn owner_native_selection(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Result<NativeSelection, Failure> {
        if self.native_input_selected(registration, delivery) {
            return Ok(NativeSelection::Required);
        }
        // Once a peer inbox route has accepted this message, a retry must
        // observe that handoff. It cannot become native input if the app
        // window or the mobile-continuation setting changes in the meantime.
        if registration.target.kind == SessionKind::Codex
            && registration.spawn.is_none()
            && self.peer_handoff_selected(delivery)
        {
            return Ok(NativeSelection::Peer);
        }
        if !direct_from(delivery, delivery.sender_id.as_deref()) {
            return Ok(NativeSelection::Peer);
        }
        // Nothing selected this delivery yet, so no native attempt can be
        // outstanding. A session whose host owns its input has no owner
        // route at all; keep its fresh message on the inbox route.
        if self.owner_route_absent(registration).await {
            return Ok(NativeSelection::Peer);
        }
        let pending = self.begin_native_verification(registration, delivery)?;
        let result = self
            .native_input_authority_checked_selected(registration, delivery, false)
            .await;
        match result {
            Ok(_) => Ok(NativeSelection::Verified),
            Err(Failure::Waiting(reason)) => {
                self.abandon_native_verification(&pending)?;
                Err(Failure::Waiting(reason))
            }
            // A definitive denial is not an ordinary-peer verdict. Keep
            // the write-ahead selection until settlement confirms absence.
            Err(Failure::Refused(reason)) => Err(Failure::Refused(reason)),
            Err(Failure::NotOwner(_)) => {
                self.abandon_native_verification(&pending)?;
                self.store
                    .reload()
                    .map_err(|_| Failure::Waiting("Waiting for the latest native selections."))?;
                if self.native_input_selected(registration, delivery) {
                    Err(Failure::Waiting(
                        "Waiting to reverify concurrent native selection.",
                    ))
                } else {
                    Ok(NativeSelection::Peer)
                }
            }
        }
    }

    /// Whether this person's session has a verified host that owns input but
    /// no native owner route. A fresh owner message takes its peer inbox route;
    /// a previously pinned native message never changes framing. Unknown is
    /// never absent.
    pub(crate) async fn owner_route_absent(&self, registration: &Registration) -> bool {
        // An Antigravity conversation the person opened themselves (not one
        // Relay spawned through `agy`) never has an owner route: Antigravity
        // owns its input, and Relay reaches it only through its lifecycle
        // hooks' inbox. Paired T3 UI threads likewise own their input; MCP
        // queues peer-framed messages without native owner authority. Refusing would lose the owner's message for good.
        if matches!(
            registration.target.kind,
            SessionKind::Antigravity | SessionKind::T3
        ) && registration.spawn.is_none()
        {
            return true;
        }
        if registration.target.kind == SessionKind::Codex && registration.spawn.is_none() {
            let (directory, target) = (self.plugins.sessions.clone(), registration.target.clone());
            return tokio::task::spawn_blocking(move || {
                directory.codex_app_host_owns_input(&target)
            })
            .await
            .ok()
            .flatten()
                == Some(true);
        }
        if registration.target.kind != SessionKind::ClaudeTerminal || registration.spawn.is_some() {
            return false;
        }
        #[cfg(unix)]
        if self.managed_headless_declared(registration) {
            return false;
        }
        let (directory, target) = (self.plugins.sessions.clone(), registration.target.clone());
        let host_owned =
            tokio::task::spawn_blocking(move || directory.claude_host_owns_input(&target))
                .await
                .ok()
                .flatten()
                == Some(true);
        // A channel declared while the probe ran still takes precedence.
        #[cfg(unix)]
        if host_owned && self.managed_headless_declared(registration) {
            return false;
        }
        host_owned
    }

    #[cfg(test)]
    pub(crate) async fn owner_native_turn(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        self.owner_native_selection(registration, delivery)
            .await
            .is_ok_and(|selected| selected != NativeSelection::Peer)
    }

    /// Sender trust is independent of the availability of a native route.
    /// A verified sender must wait for that route, never become a peer
    /// because its runtime is busy, unsupported or temporarily unreachable.
    pub(crate) async fn verified_native_input(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        self.native_input_authority(registration, delivery)
            .await
            .is_some()
    }

    /// Whether Agent Relay Cloud attests `delivery`'s direct sender, for this
    /// exact message, recipient and session, as a bot the signed-in owner of
    /// this computer operates (the owner-input verdict
    /// `CloudAccess::attest_owner_input`). The verdict is matched by
    /// immutable ids only, never a name, a roster entry or the message's
    /// text, and the platform gives none for a worker an owned bot launched
    /// or for another owner's bot. The owner's own message is not one: it
    /// is the person's, not a delegate's. Anything short of a current
    /// positive verdict (an ordinary peer, a refusal, an outage, a timeout)
    /// is `None`, so the message stays a peer's. `Some` holds when the
    /// verdict expires; the line is handed over only before then
    /// (`Core::owner_delegate_current`). Selects nothing and grants no
    /// approval: it only decides `policy::owner_delegate_line`.
    pub(crate) async fn owner_delegate_sent(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<i64> {
        if !direct_from(delivery, delivery.sender_id.as_deref())
            || self
                .current_identity()
                .is_some_and(|person| delivery.sender_id.as_deref() == Some(&person.agent_id))
        {
            return None;
        }
        // The line is never worth holding a peer's message up for: past
        // the wait the message goes on as a peer's.
        let verdict = tokio::time::timeout(
            OWNER_DELEGATE_WAIT,
            self.native_input_authority_checked_selected(registration, delivery, false),
        )
        .await;
        match verdict {
            Ok(Ok(authority)) if !direct_from(delivery, Some(&authority.owner_agent_id)) => {
                authority.expires_at_ms
            }
            _ => None,
        }
    }

    pub(crate) async fn native_input_authority(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<Authority> {
        self.native_input_authority_checked(registration, delivery)
            .await
            .ok()
    }

    pub(crate) async fn native_input_authority_checked(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Result<Authority, Failure> {
        self.native_input_authority_checked_selected(
            registration,
            delivery,
            self.native_input_selected(registration, delivery),
        )
        .await
    }

    async fn native_input_authority_checked_selected(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        selected: bool,
    ) -> Result<Authority, Failure> {
        // A fresh sender with no applicable signed-in owner may remain a
        // peer. A previously selected delivery must never take that branch.
        if !direct_from(delivery, delivery.sender_id.as_deref()) {
            return Err(native_input_unselected(
                selected,
                "Native input requires an exact direct sender.",
            ));
        }
        let account = self
            .plugins
            .cloud
            .account()
            .filter(|account| account.user_id.as_ref().is_some_and(|id| !id.is_empty()))
            .ok_or_else(|| {
                native_input_unselected(selected, "Native input requires a signed-in owner.")
            })?;
        let generation = self.plugins.cloud.identity_sync_generation();
        let workspace = self
            .workspace()
            .ok_or(Failure::Waiting("Waiting for the native workspace."))?;
        if !self.owned_in(&workspace, registration) {
            return Err(native_input_unselected(
                selected,
                "Native input ownership or workspace changed.",
            ));
        }
        let owner_id = self
            .verify_native_owner_identity(
                registration,
                delivery,
                &workspace,
                &account,
                generation,
                selected,
            )
            .await?;
        let expires_at_ms = if direct_from(delivery, Some(&owner_id)) {
            None
        } else {
            Some(
                self.attest_owner_bot_expiry(
                    registration,
                    delivery,
                    &account,
                    generation,
                    selected,
                )
                .await?,
            )
        };
        let authority = Authority {
            account,
            generation,
            expires_at_ms,
            recipient: registration.clone(),
            owner_agent_id: owner_id,
        };
        authority.check(self, registration)?;
        Ok(authority)
    }

    fn native_input_account_current(&self, account: &CloudAccount, generation: u64) -> bool {
        self.plugins.cloud.account().as_ref() == Some(account)
            && self.plugins.cloud.identity_sync_generation() == generation
    }

    async fn verify_native_owner_identity(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        workspace: &Workspace,
        account: &CloudAccount,
        generation: u64,
        selected: bool,
    ) -> Result<String, Failure> {
        let owner = self
            .person_identity(false)
            .await
            .map_err(|_| Failure::Waiting("Waiting for the owner's Relay identity."))?;
        let http = sdk_gaps::workspace_http(workspace)
            .map_err(|_| Failure::Waiting("Waiting for workspace verification."))?;
        let record = sdk_gaps::get_agent(&http, &owner.name)
            .await
            .map_err(|_| Failure::Waiting("Waiting to verify the owner's immutable identity."))?
            .ok_or(Failure::Waiting(
                "Waiting for the owner's immutable identity.",
            ))?;
        let exact_owner = owner.base_url == registration.base_url
            && record["id"].as_str() == Some(owner.agent_id.as_str());
        if !self.native_input_account_current(account, generation) {
            return Err(
                if exact_owner && direct_from(delivery, Some(&owner.agent_id)) {
                    Failure::Refused("Native input account, owner or recipient binding changed.")
                } else {
                    Failure::Waiting("Waiting to reverify after the account changed.")
                },
            );
        }
        if !self.owned_here(registration) {
            return Err(Failure::Refused(
                "Native input ownership or workspace changed.",
            ));
        }
        if !exact_owner {
            return Err(native_input_unselected(
                selected,
                "The owner's immutable identity binding changed.",
            ));
        }
        Ok(owner.agent_id)
    }

    async fn attest_owner_bot_expiry(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        account: &CloudAccount,
        generation: u64,
        selected: bool,
    ) -> Result<i64, Failure> {
        let Some(user) = account.user_id.as_ref() else {
            return Err(native_input_unselected(
                selected,
                "Native input requires a signed-in owner.",
            ));
        };
        let binding = OwnerInputBinding {
            workspace_id: account.workspace_id.clone(),
            owner_user_id: user.clone(),
            sender_agent_id: delivery.sender_id.clone().unwrap_or_default(),
            recipient_agent_id: registration.agent_id.clone(),
            session_id: registration.target.id.clone(),
            message_id: delivery.message_id.clone(),
        };
        let verdict = tokio::time::timeout(
            report_back::REQUESTER_WAIT,
            self.plugins.cloud.attest_owner_input(binding.clone()),
        )
        .await
        .map_err(|_| Failure::Waiting("Waiting for the owner-bot input verdict."))?;
        // A stale negative has no standing in the new account. A valid
        // positive still reaches the binding check and refuses the change.
        if !self.native_input_account_current(account, generation)
            && !matches!(verdict, OwnerInputVerdict::Verified(_))
        {
            return Err(Failure::Waiting(
                "Waiting to reverify after the account changed.",
            ));
        }
        if !self.owned_here(registration) {
            return Err(Failure::Refused(
                "Native input ownership or workspace changed.",
            ));
        }
        let proof = self.map_owner_input_verdict(registration, delivery, verdict, selected)?;
        self.validate_owner_input_proof(proof, &binding)
    }

    fn map_owner_input_verdict(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        verdict: OwnerInputVerdict,
        selected: bool,
    ) -> Result<OwnerInputAttestation, Failure> {
        match verdict {
            OwnerInputVerdict::Verified(proof) => Ok(proof),
            OwnerInputVerdict::NotOwner if selected => {
                if self.native_input_confirmed(registration, delivery) {
                    Err(Failure::Waiting(
                        "Waiting to reverify the selected owner-bot input.",
                    ))
                } else {
                    Err(Failure::Refused(
                        "Interrupted native input verification could not be confirmed.",
                    ))
                }
            }
            OwnerInputVerdict::NotOwner => Err(Failure::NotOwner(
                "The platform verified this is an ordinary peer.",
            )),
            OwnerInputVerdict::Unsupported if selected => {
                if self.native_input_confirmed(registration, delivery) {
                    Err(Failure::Waiting(
                        "The selected owner-bot input needs a supported account adapter.",
                    ))
                } else {
                    Err(Failure::Refused(
                        "Interrupted native input verification needs a supported account adapter.",
                    ))
                }
            }
            OwnerInputVerdict::Unsupported => Err(Failure::NotOwner(
                "This account adapter supports only ordinary peer input.",
            )),
            OwnerInputVerdict::Refused => Err(Failure::Refused(
                "The platform refused this exact owner-input binding.",
            )),
            OwnerInputVerdict::Unavailable => {
                Err(Failure::Waiting("Waiting for the owner-bot input verdict."))
            }
        }
    }

    fn validate_owner_input_proof(
        &self,
        proof: OwnerInputAttestation,
        binding: &OwnerInputBinding,
    ) -> Result<i64, Failure> {
        let now = self.owner_input_now_ms();
        if proof.binding != *binding || proof.expires_at_ms > now.saturating_add(60_000) {
            return Err(Failure::Waiting(
                "The owner-bot proof could not be validated; waiting to reverify.",
            ));
        }
        if proof.expires_at_ms <= now {
            return Err(Failure::Waiting(
                "The owner-bot proof expired; waiting to reverify.",
            ));
        }
        Ok(proof.expires_at_ms)
    }
}
