//! Source evidence can advance independently of a claim's origin publication.
use super::*;

pub(super) fn policy_metadata(delivery: &Delivery) -> Option<Delivery> {
    if delivery.sender.as_ref().map_or(0, String::len)
        + delivery.sender_address.as_ref().map_or(0, String::len)
        > MAX_POLICY_BYTES
    {
        return None;
    }
    Some(Delivery {
        id: delivery.id.clone(),
        message_id: delivery.message_id.clone(),
        sender: delivery.sender.clone(),
        sender_address: delivery.sender_address.clone(),
        ..Default::default()
    })
}
pub(super) fn preserve_address(policy: &mut Delivery, previous: &Delivery) {
    if policy.sender_address.is_none() && previous.sender_address.is_some() {
        policy.sender_address = previous.sender_address.clone();
        policy.sender = previous.sender.clone();
    }
}
fn same_source(current: &Offer, old: &Offer) -> bool {
    current.source_revision == old.source_revision
        && current.operation == old.operation
        && current.registration == old.registration
        && current.message == old.message
}
fn busy(origin: &Option<Origin>) -> bool {
    matches!(
        origin,
        Some(Origin::Reserving | Origin::Deferring | Origin::Committing)
    )
}
impl Core {
    pub(super) fn defer_devin_policy(&self, old: &Offer, delivery: &Delivery) {
        let Some(operation) = old.operation else {
            return;
        };
        if !busy(&old.origin) {
            return;
        }
        let Some(mut policy) = policy_metadata(delivery) else {
            return;
        };
        #[cfg(test)]
        let _ = inbox::test_sync::io_event("before-policy-candidate");
        // One bounded resnapshot: origin-only completion may have advanced,
        // but removed/replaced operations or newer source evidence always win.
        let current = {
            let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
            let offers = &mut state.devin_offers;
            let Some(index) = offers.entries.iter().position(|o| same_source(o, old)) else {
                return;
            };
            let in_progress = busy(&offers.entries[index].origin);
            if !in_progress
                && !matches!(
                    offers.entries[index].origin,
                    Some(Origin::Claimed(_) | Origin::Staged(_))
                )
            {
                return;
            }
            let Some(revision) = offers.revision.checked_add(1) else {
                return;
            };
            let offer = &mut offers.entries[index];
            if let Some((_, previous)) = &offer.deferred_policy {
                preserve_address(&mut policy, previous);
            }
            preserve_address(&mut policy, &offer.policy);
            // Record newer accepted metadata as deny-only evidence before
            // ANY fallible proof, even if this operation already completed.
            // Failure must not leave an older admin policy usable.
            offer.deferred_policy = Some((operation, policy));
            offer.revision = revision;
            offer.source_revision = revision;
            offers.revision = revision;
            if in_progress {
                return;
            }
            offers.entries[index].clone()
        };
        let Some(origin @ (Origin::Claimed(_) | Origin::Staged(_))) = current.origin.as_ref()
        else {
            return;
        };
        #[cfg(test)]
        if inbox::test_sync::io_event("policy-retry-proof").is_err() {
            return;
        }
        // Only this saved exact receipt or stage object may authorize refresh.
        // No filesystem work occurs under the global delivery mutex.
        if !matches!(
            origin.retained(&self.devin_inbox_config(), &current),
            Ok(true)
        ) {
            return;
        }
        #[cfg(test)]
        let _ = inbox::test_sync::io_event("policy-retry-validated");
        let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        if !state
            .devin_offers
            .entries
            .iter()
            .any(|o| o.revision == current.revision && same_source(o, &current))
        {
            return;
        }
        state.devin_offers.publish_with_policy(
            &current.registration,
            current.message.clone(),
            delivery,
            Some(origin.clone()),
        );
    }
}

pub(super) fn refresh_origin(
    config: &DevinConfig,
    registration: &Registration,
    message: &PendingMessage,
    previous: Option<&Offer>,
) -> Option<Origin> {
    if let Some(old) = previous {
        let origin = old.origin.as_ref()?;
        // A canonical source retry may refine policy for an exact own claim
        // whose stage was removed. An in-progress operation may still refresh
        // from its source-known stage; this changes policy, never its origin
        // or operation token, and does not manufacture a new reservation.
        let verified = match origin {
            Origin::Staged(_) | Origin::Claimed(_) => {
                matches!(origin.retained(config, old), Ok(true))
            }
            Origin::UnverifiedClaim(_) => false,
            Origin::Reserving | Origin::Deferring | Origin::Committing => inbox::staged_origin(
                config,
                &registration.target.id,
                &message.message_id,
                &message.text,
            )
            .is_some(),
        };
        if !verified {
            return None;
        }
        return Some(origin.clone());
    }
    // Creating a new offer still requires the exact source-known stage.
    inbox::staged_origin(
        config,
        &registration.target.id,
        &message.message_id,
        &message.text,
    )
    .map(Origin::Staged)
}
