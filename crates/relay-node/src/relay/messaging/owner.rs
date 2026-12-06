//! Reading and sending as yourself for one account only
//! (`MessagingOwner`). The app names the account it shows; the core
//! refuses with `conflict`, before anything reaches Relaycast, unless that
//! account is signed in and the identity it would use was issued for it.
//! A call made just before an account switch then never reads or sends as
//! the next account: the identity is checked after it is resolved, so a
//! switch while it was being resolved is caught too.

use super::{account_key, PersonIdentity};
use crate::relay::contract::directory::MessagingOwner;
use crate::relay::daemon::Core;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::workspace::Secret;
use std::sync::PoisonError;

/// The key an identity is kept under for `owner`, as `account_key` makes
/// it for the signed-in account.
pub(super) fn owner_key(owner: &MessagingOwner) -> String {
    format!(
        "{}\u{0}{}\u{0}{}",
        owner.site_url, owner.workspace_id, owner.user_id
    )
}

/// The refusal for a call meant for another account than the one signed
/// in. Nothing was read or sent.
pub(crate) fn owner_changed() -> RpcError {
    RpcError::new(
        ErrorKind::Conflict,
        "Another account is signed in now, so nothing was read or sent for the one this was meant for.",
    )
}

impl Core {
    /// Your relay identity, as `person_identity`, and only for `expect`
    /// when it is given.
    pub(crate) async fn person_identity_as(
        &self,
        expect: Option<&MessagingOwner>,
        refresh: bool,
    ) -> Result<PersonIdentity, RpcError> {
        self.owner_signed_in(expect)?;
        let identity = self
            .person_identity(refresh)
            .await
            .map_err(|error| self.owner_error(expect, error))?;
        self.identity_is_owners(expect, &identity)?;
        // Still signed in once the identity is accepted.
        self.owner_signed_in(expect)?;
        Ok(identity)
    }

    /// Your relay identity again after `refused` was rejected, as
    /// `person_identity_refused`, and only for `expect` when it is given.
    pub(crate) async fn person_identity_refused_as(
        &self,
        expect: Option<&MessagingOwner>,
        refused: &Secret,
    ) -> Result<PersonIdentity, RpcError> {
        self.owner_signed_in(expect)?;
        let identity = self
            .person_identity_refused(refused)
            .await
            .map_err(|error| self.owner_error(expect, error))?;
        self.identity_is_owners(expect, &identity)?;
        // Still signed in once the identity is accepted.
        self.owner_signed_in(expect)?;
        Ok(identity)
    }

    /// Refuses unless `expect` (when given) is still signed in, once a read
    /// made for it is done: what it read is handed out only then.
    pub(crate) fn owner_still_signed_in(
        &self,
        expect: Option<&MessagingOwner>,
    ) -> Result<(), RpcError> {
        self.owner_signed_in(expect)
    }

    /// `error`, which resolving the identity for `expect` met: the account
    /// switch it came from when `expect` is no longer signed in (an
    /// enrolment or credential request cut short by the switch), else
    /// itself.
    fn owner_error(&self, expect: Option<&MessagingOwner>, error: RpcError) -> RpcError {
        match self.owner_signed_in(expect) {
            Err(changed) => changed,
            Ok(()) => error,
        }
    }

    /// Refuses unless `expect` (when given) is the account signed in now.
    fn owner_signed_in(&self, expect: Option<&MessagingOwner>) -> Result<(), RpcError> {
        let Some(expect) = expect else {
            return Ok(());
        };
        match self.plugins.cloud.account() {
            Some(account) if account_key(&account) == owner_key(expect) => Ok(()),
            _ => Err(owner_changed()),
        }
    }

    /// Refuses unless `identity` is the one kept for `expect` (when given):
    /// an identity resolved while the account switched is the next
    /// account's, and is kept under its key, or no longer kept at all.
    fn identity_is_owners(
        &self,
        expect: Option<&MessagingOwner>,
        identity: &PersonIdentity,
    ) -> Result<(), RpcError> {
        let Some(expect) = expect else {
            return Ok(());
        };
        let key = owner_key(expect);
        let state = self
            .messaging
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &state.identity {
            Some((owner, kept)) if *owner == key && kept.agent_id == identity.agent_id => Ok(()),
            _ => Err(owner_changed()),
        }
    }
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod tests;
