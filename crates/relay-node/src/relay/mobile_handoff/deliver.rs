//! Admission, journal commit, and outcome mapping for mobile turns
//! (`Core::deliver_mobile_turn`).

use super::{journal, scope, Binding};
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::inject::InjectOutcome;
use crate::relay::owner_input::Authority;
use crate::relay::store::Registration;

fn retired_outcome() -> InjectOutcome {
    InjectOutcome::Refused("This native delivery or recipient has been retired.".into())
}

fn unreadable_outcome() -> InjectOutcome {
    InjectOutcome::Waiting("Waiting to read the current native input state.".into())
}

fn disabled_outcome() -> InjectOutcome {
    InjectOutcome::Refused("The native mobile route was turned off before submission.".into())
}

struct TurnCommit<'a> {
    registration: &'a Registration,
    delivery: &'a Delivery,
    authority: Option<&'a Authority>,
    #[cfg(unix)]
    managed_route: Option<&'a crate::relay::managed_native::MobileRoute>,
}

impl Core {
    /// Queues `text` for the session's plugin to submit as a user turn.
    /// With `owner_only`, `delivery` must be the verified owner's own
    /// direct message; otherwise it is a teammate's, delivered under the
    /// owner's binding so that any tool approval the turn raises still goes
    /// to the owner, never to the sender.
    pub(crate) async fn deliver_mobile_turn(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        owner_only: bool,
    ) -> InjectOutcome {
        let (authority, binding) = match self
            .resolve_mobile_turn_binding(registration, delivery, owner_only)
            .await
        {
            Ok(resolved) => resolved,
            Err(outcome) => return outcome,
        };
        // The organization's hand-over gate, with no await before the journal
        // takes the turn.
        if let Some(authority) = &authority {
            if let Err(failure) = authority.check(self, registration) {
                return failure.outcome();
            }
        }
        if let Some(waiting) = self.hand_over_held(registration, delivery) {
            return waiting;
        }
        #[cfg(test)]
        self.take_mobile_before_journal();
        #[cfg(unix)]
        let managed_route = match self
            .lock_mobile_route_if_owner(registration, delivery, owner_only)
            .await
        {
            Ok(route) => route,
            Err(outcome) => return outcome,
        };
        let commit_ctx = TurnCommit {
            registration,
            delivery,
            authority: authority.as_ref(),
            #[cfg(unix)]
            managed_route: managed_route.as_ref(),
        };
        let result = journal::edit_with_commit(
            &self.config.app_data_dir,
            |queue| self.enqueue_mobile_turn(queue, binding, &delivery.id, text, !owner_only),
            |&(_, _, new), commit| self.commit_mobile_turn(&commit_ctx, new, commit),
        );
        #[cfg(unix)]
        drop(managed_route);
        self.finish_mobile_turn_result(registration, result)
    }

    /// `deliver_mobile_turn` for the verified owner's own direct message.
    #[cfg(test)]
    pub(crate) async fn deliver_mobile_owner(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
    ) -> InjectOutcome {
        self.deliver_mobile_turn(registration, delivery, text, true)
            .await
    }

    async fn resolve_mobile_turn_binding(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        owner_only: bool,
    ) -> Result<(Option<Authority>, Binding), InjectOutcome> {
        let authority = if owner_only {
            Some(
                self.native_input_authority_checked(registration, delivery)
                    .await
                    .map_err(|failure| failure.outcome())?,
            )
        } else {
            None
        };
        let binding = if let Some(authority) = &authority {
            if !self.mobile_handoff_enabled(registration) {
                return Err(InjectOutcome::Refused(
                    "This session has no enabled native mobile route.".into(),
                ));
            }
            self.mobile_handoff_registration(registration)
                .map(|canonical| Binding {
                    scope: scope(&canonical),
                    owner: authority.owner_agent_id.clone(),
                })
        } else {
            self.mobile_handoff_binding(registration).await
        };
        let Some(binding) = binding else {
            return Err(InjectOutcome::Refused(
                "The native mobile session binding changed.".into(),
            ));
        };
        Ok((authority, binding))
    }

    #[cfg(unix)]
    async fn lock_mobile_route_if_owner(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        owner_only: bool,
    ) -> Result<Option<crate::relay::managed_native::MobileRoute>, InjectOutcome> {
        if owner_only {
            self.lock_managed_mobile(registration, delivery).await
        } else {
            Ok(None)
        }
    }

    fn admit_mobile_turn(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        authority: Option<&Authority>,
    ) -> Result<(), InjectOutcome> {
        if let Some(authority) = authority {
            self.store.reload().map_err(|_| unreadable_outcome())?;
            authority
                .check(self, registration)
                .map_err(|failure| failure.outcome())?;
            if self.native_input_retired(registration, delivery) {
                return Err(retired_outcome());
            }
            if !self.store.read(|store| store.mobile_claude_handoff_on()) {
                return Err(disabled_outcome());
            }
            if !self.mobile_handoff_enabled(registration) {
                return Err(InjectOutcome::Waiting(
                    "Waiting for the selected Claude mobile route.".into(),
                ));
            }
        }
        self.hand_over_held(registration, delivery)
            .map_or(Ok(()), Err)
    }

    fn enqueue_mobile_turn(
        &self,
        queue: &mut journal::Journal,
        binding: Binding,
        delivery_id: &str,
        text: &str,
        teammate: bool,
    ) -> Result<(journal::Outcome, bool, bool), String> {
        let key = binding.scope.clone();
        let before = (queue.status(&key), queue.notice(&key));
        let now = crate::relay::state::now_ms();
        queue.prune(|id| self.store.read(|store| store.was_handled(id)));
        let new = !queue.contains_delivery(delivery_id);
        let outcome = queue.enqueue_from(binding, delivery_id, text, teammate, now)?;
        let changed = before != (queue.status(&key), queue.notice(&key));
        Ok((outcome, changed, new))
    }

    fn commit_mobile_turn(
        &self,
        ctx: &TurnCommit<'_>,
        new: bool,
        commit: journal::Commit<'_>,
    ) -> Result<Result<(), InjectOutcome>, String> {
        if let Err(outcome) = self.admit_mobile_turn(ctx.registration, ctx.delivery, ctx.authority)
        {
            return Ok(Err(outcome));
        }
        #[cfg(not(unix))]
        let _ = new;
        #[cfg(unix)]
        let route = ctx.managed_route.filter(|_| new);
        #[cfg(unix)]
        if let Some(route) = route {
            if let Err(outcome) = route.claim() {
                return Ok(Err(outcome));
            }
            if let Err(outcome) =
                self.admit_mobile_turn(ctx.registration, ctx.delivery, ctx.authority)
            {
                route.release_unsubmitted();
                return Ok(Err(outcome));
            }
        }
        #[cfg(test)]
        #[cfg(unix)]
        self.take_mobile_before_commit();
        let saved = self.persist_mobile_turn_if_allowed(ctx, commit);
        #[cfg(unix)]
        if let Some(route) = route.filter(|_| matches!(&saved, Ok(Err(_)))) {
            route.release_unsubmitted();
        }
        saved
    }

    fn persist_mobile_turn_if_allowed(
        &self,
        ctx: &TurnCommit<'_>,
        commit: journal::Commit<'_>,
    ) -> Result<Result<(), InjectOutcome>, String> {
        let Some(authority) = ctx.authority else {
            return commit.write().map(Ok);
        };
        self.store
            .with_latest_locked(|store| {
                if let Err(failure) = authority.check_persisted(store, self.owner_input_now_ms()) {
                    return Ok(Err(failure.outcome()));
                }
                if store.native_input_retired(ctx.registration, ctx.delivery) {
                    return Ok(Err(retired_outcome()));
                }
                if !store.mobile_claude_handoff_on() {
                    return Ok(Err(disabled_outcome()));
                }
                commit.write().map(Ok)
            })
            .unwrap_or_else(|_| Ok(Err(unreadable_outcome())))
    }

    fn finish_mobile_turn_result(
        &self,
        registration: &Registration,
        result: Result<Result<(journal::Outcome, bool, bool), InjectOutcome>, String>,
    ) -> InjectOutcome {
        let result = match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(outcome)) => return outcome,
            Err(error) => Err(error),
        };
        if result.as_ref().is_ok_and(|(_, changed, _)| *changed) {
            self.mobile_handoff_changed(registration);
        }
        if result
            .as_ref()
            .is_ok_and(|(outcome, _, new)| *new && matches!(outcome, journal::Outcome::Waiting))
        {
            self.mobile_claude_plugins.ring(&registration.target);
        }
        result
            .map(|(outcome, _, _)| outcome)
            .map(delivery_outcome)
            .unwrap_or_else(InjectOutcome::Retry)
    }

    #[cfg(test)]
    fn take_mobile_before_journal(&self) {
        if let Some(before) = self
            .owner_input_before_mobile_journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            before();
        }
    }

    #[cfg(test)]
    #[cfg(unix)]
    fn take_mobile_before_commit(&self) {
        if let Some(before) = self
            .owner_input_before_mobile_commit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            before();
        }
    }
}

pub(super) fn delivery_outcome(outcome: journal::Outcome) -> InjectOutcome {
    match outcome {
        journal::Outcome::Started => InjectOutcome::Delivered,
        journal::Outcome::Waiting => {
            InjectOutcome::Waiting("Waiting for Claude's mobile control mod.".into())
        }
        journal::Outcome::Unavailable => InjectOutcome::Refused("Restart or reload Claude to enable mobile control, then send the message again. This message was not submitted.".into()),
        journal::Outcome::Failed => InjectOutcome::Refused(
            "Claude could not start the mobile message. The message was not submitted.".into(),
        ),
        journal::Outcome::Refused(reason) => InjectOutcome::Refused(reason.notice().into()),
        journal::Outcome::InDoubt => InjectOutcome::InDoubt(
            "Claude's native submission was not confirmed; the message will not be sent again."
                .into(),
        ),
    }
}
