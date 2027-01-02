//! `Injector` trait implementation for `LocalInjector`.

use super::*;

impl Injector for LocalInjector {
    fn codex_mobile_control(
        &self,
        registration: &crate::relay::store::Registration,
        message: &str,
    ) -> Option<Box<dyn crate::relay::codex_mobile::provider::Control>> {
        if registration.target.kind != SessionKind::Codex {
            return None;
        }
        match self.codex_home_route(&registration.target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => {
                self.codex
                    .mobile_control(&self.config.codex, &registration.target.id, message)
            }
            CodexRoute::Home(router, config) => {
                router.mobile_control(&config, &registration.target.id, message)
            }
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => None,
        }
    }

    fn native_continuation(&self, registration: &crate::relay::store::Registration) -> bool {
        self.can_continue_native(registration)
    }

    fn native_continuation_reserved(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
    ) -> bool {
        self.has_native_continuation_choice(registration, route)
    }

    fn inject_native(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        self.deliver_native_continuation(registration, route, text, admit)
    }

    fn native_turn_receipts(&self, registration: &crate::relay::store::Registration) -> bool {
        registration.target.kind == SessionKind::Codex
            && crate::relay::native_continuation::eligible(registration)
    }

    fn inject_native_with_receipt(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        accepted: &(dyn Fn(crate::relay::codex::TurnReceipt) + Send + Sync),
    ) -> InjectOutcome {
        if route.native && self.native_turn_receipts(registration) {
            let router = match self.codex_home_route(&registration.target) {
                CodexRoute::Default | CodexRoute::Fleet(_) => self.codex.clone(),
                CodexRoute::Home(router, _) => router,
                CodexRoute::Unavailable(reason) => return InjectOutcome::Waiting(reason),
                CodexRoute::Refused(reason) => return InjectOutcome::Refused(reason),
            };
            if let Some(deadline) = route.voice_fast_until {
                return router.inject_native_existing_fast_guarded_until_with_receipt(
                    &registration.target.id,
                    route.message_id,
                    text,
                    admit,
                    deadline,
                    accepted,
                );
            }
            return router.inject_native_existing_guarded_with_receipt(
                &registration.target.id,
                route.message_id,
                text,
                admit,
                accepted,
            );
        }
        self.inject_native(registration, route, text, admit)
    }

    fn consumed_input(&self, target: &Target, message_id: &str, text: &str) -> Option<String> {
        self.consumed_input_in_store(target, message_id, text, None)
    }

    fn input_store(
        &self,
        target: &Target,
        message_id: &str,
    ) -> Option<crate::relay::inject::InputStore> {
        if target.kind != SessionKind::Codex {
            return None;
        }
        let key = (target.key(), message_id.into());
        let original = self
            .input_stores
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|(original, _)| *original == key)
            .map(|(_, store)| store.clone());
        if original.is_some() {
            return original;
        }
        if self
            .fleet_codex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&target.key())
        {
            return Some(crate::relay::inject::InputStore::Unavailable);
        }
        // Direct desktop/native routes use the default router, or the router
        // of the shared Codex home the thread is proven in.
        let router = match self.codex_home_route(target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => self.codex.clone(),
            CodexRoute::Home(router, _) => router,
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => {
                return Some(crate::relay::inject::InputStore::Unavailable)
            }
        };
        Some(
            router
                .input_store()
                .unwrap_or(crate::relay::inject::InputStore::Unavailable),
        )
    }

    fn prepare_input_store(
        &self,
        target: &Target,
        message_id: &str,
    ) -> Option<crate::relay::inject::InputStore> {
        use crate::relay::inject::InputStore;
        if target.kind != SessionKind::Codex {
            return None;
        }
        let router = match self.codex_route(target) {
            CodexRoute::Fleet(router) | CodexRoute::Home(router, _) => router,
            CodexRoute::Default => self.codex.clone(),
            CodexRoute::Unavailable(_) | CodexRoute::Refused(_) => {
                return Some(InputStore::Unavailable)
            }
        };
        Some(self.pin_codex_input_router(target, message_id, &router))
    }

    fn abandon_input_store_preparation(
        &self,
        target: &Target,
        message_id: &str,
        not_submitted: bool,
    ) {
        let key = (target.key(), message_id.into());
        let pinned = self
            .input_route_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        if pinned && not_submitted {
            self.input_stores
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(original, _)| *original != key);
        }
    }

    fn input_store_persisted(&self, target: &Target, message_id: &str) {
        let key = (target.key(), message_id.into());
        self.input_route_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        self.input_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(original, _)| *original != key);
    }

    fn progress_input_handoff(
        &self,
        target: &Target,
        message_id: &str,
        text: &str,
        store: Option<&crate::relay::inject::InputStore>,
        resume_untaken_offer: bool,
    ) -> Option<InjectOutcome> {
        if target.kind != SessionKind::Codex {
            return None;
        }
        let router = self.original_input_router(store)?;
        Some(router.continue_input_handoff(
            &target.id,
            message_id,
            text,
            &|| self.terminal_pointer(target, message_id, text, false),
            resume_untaken_offer,
        ))
    }

    fn consumed_input_in_store(
        &self,
        target: &Target,
        message_id: &str,
        text: &str,
        store: Option<&crate::relay::inject::InputStore>,
    ) -> Option<String> {
        if target.kind != SessionKind::Codex {
            return None;
        }
        let config = match store {
            Some(crate::relay::inject::InputStore::Codex { home, sqlite_home })
                if self.input_store_allowed(home, sqlite_home) =>
            {
                CodexConfig {
                    startup_executable: None,
                    home: home.clone(),
                    sqlite_home: sqlite_home.clone(),
                    executable: None,
                    ipc_socket: home.join("ipc/ipc.sock"),
                }
            }
            Some(_) => return None,
            None => self.codex_config_for(target)?,
        };
        rollout::consumed_input(&config, &target.id, message_id, text)
    }

    fn inject(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.deliver_via_messaging(
            target,
            crate::relay::harness::messaging::MessagePayload::new(message_id, text),
        )
    }

    fn inject_routed(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
        text: &str,
    ) -> InjectOutcome {
        self.deliver_via_messaging(
            &registration.target,
            crate::relay::harness::messaging::MessagePayload::new(route.message_id, text)
                .with_route(registration.clone(), route),
        )
    }

    fn inject_routed_checked(
        &self,
        registration: &crate::relay::store::Registration,
        route: &crate::relay::inject::DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        if let Some(t3) = self
            .t3
            .as_ref()
            .filter(|_| registration.target.kind == SessionKind::T3)
        {
            let payload =
                crate::relay::harness::messaging::MessagePayload::new(route.message_id, text)
                    .with_route(registration.clone(), route);
            return t3.deliver_ui_checked(&registration.target, &payload, admit);
        }
        if let Err(outcome) = admit.check() {
            return outcome;
        }
        self.inject_routed(registration, route, text)
    }

    fn inject_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.connect_inject(target, message_id, text)
    }

    fn waiting_codex_turn(
        &self,
        registration: &crate::relay::store::Registration,
        message_id: &str,
        text: &str,
    ) -> Option<InjectOutcome> {
        let spawned = registration
            .spawn
            .as_ref()
            .is_some_and(|s| s.harness == "codex" && s.taken_over_at.is_none());
        if registration.target.kind != SessionKind::Codex {
            return None;
        }
        Some(match self.codex_home_route(&registration.target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => {
                self.codex
                    .wait_for_turn(&registration.target.id, message_id, text, spawned)
            }
            // Another home's thread takes the queue route alone: no stalled
            // turn is steered or interrupted there.
            CodexRoute::Home(router, _) => {
                router.wait_for_turn_with(&registration.target.id, message_id, text, spawned, false)
            }
            CodexRoute::Unavailable(reason) => InjectOutcome::Waiting(reason),
            CodexRoute::Refused(reason) => InjectOutcome::Refused(reason),
        })
    }

    fn waiting_codex_turn_checked(
        &self,
        registration: &crate::relay::store::Registration,
        message_id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        let spawned = registration
            .spawn
            .as_ref()
            .is_some_and(|s| s.harness == "codex" && s.taken_over_at.is_none());
        if registration.target.kind != SessionKind::Codex {
            return None;
        }
        Some(match self.codex_home_route(&registration.target) {
            CodexRoute::Default | CodexRoute::Fleet(_) => self.codex.wait_for_turn_checked(
                &registration.target.id,
                message_id,
                text,
                spawned,
                Some(admit),
            ),
            // As `waiting_codex_turn`: nothing is submitted, so there is
            // nothing to admit.
            CodexRoute::Home(router, _) => {
                router.wait_for_turn_with(&registration.target.id, message_id, text, spawned, false)
            }
            CodexRoute::Unavailable(reason) => InjectOutcome::Waiting(reason),
            CodexRoute::Refused(reason) => InjectOutcome::Refused(reason),
        })
    }

    fn forget_codex_wait(&self, target: &Target, message_id: &str) {
        if target.kind == SessionKind::Codex {
            if let Some(router) = self.cleanup_router(target) {
                router.forget_waiting(&target.id, message_id);
            }
        }
    }

    fn codex_inbox_stall(
        &self,
        target: &Target,
    ) -> Option<crate::relay::claude::inbox::InboxStall> {
        (target.kind == SessionKind::Codex)
            .then(|| self.codex_stall(target))
            .flatten()
    }

    fn observe_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.connect_observe(target, message_id, text)
    }

    fn cancel_connect(&self, target: &Target, message_id: &str) {
        self.connect_cancel(target, message_id);
    }

    fn observe_local_notice(
        &self,
        registration: &crate::relay::store::Registration,
        message_id: &str,
    ) -> crate::relay::local_notices::NoticeObservation {
        self.observe_notice(registration, message_id)
    }

    fn inject_registered(
        &self,
        registration: &crate::relay::store::Registration,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        self.deliver_via_messaging(
            &registration.target,
            crate::relay::harness::messaging::MessagePayload::new(message_id, text)
                .with_registration(registration.clone(), delivery_id),
        )
    }

    fn note_pending(&self, target: &Target, from: &str, all: &[String], ids: Option<&[String]>) {
        if target.kind == SessionKind::Codex {
            if let Some(router) = self.bookkeeping_router(target) {
                router.note_pending(&target.id, from, all, ids);
            }
        }
    }

    fn cancel(&self, target: &Target, message_id: &str) {
        if target.kind == SessionKind::Codex {
            if let Some(router) = self.cleanup_router(target) {
                router.cancel(&target.id, message_id);
            }
        } else if matches!(
            target.kind,
            SessionKind::OpenCode | SessionKind::OpenCodeOpen
        ) {
            let key = format!("{}\0{message_id}", target.key());
            if let Some(cancelled) = self
                .managed_cancellations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
            {
                cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    fn relay_socket(&self, target: &Target) -> Option<(PathBuf, bool)> {
        let socket = self.serving.get()?;
        (self.can_reply(target)).then(|| (socket, self.needs_probe_client(target)))
    }

    fn codex_recorded(&self, target: &Target, message_ref: &str) -> bool {
        target.kind == SessionKind::Codex
            && self
                .codex_config_for(target)
                .is_some_and(|config| codex::rollout::recorded(&config, &target.id, message_ref))
    }

    fn relay_started_turn(&self, target: &Target, turn: &str) -> bool {
        target.kind == SessionKind::Codex
            && self
                .codex_config_for(target)
                .is_some_and(|config| codex::rollout::started_by_relay(&config, &target.id, turn))
    }

    fn host_note(&self, target: &Target) -> Option<String> {
        self.claude_host_note(target)
    }

    fn native_pointer(&self, target: &Target, message_id: &str, text: &str) -> Option<String> {
        self.claude_native_pointer(target, message_id, text)
    }

    fn held_for_approval(&self, target: &Target) -> Option<String> {
        self.claude_held(target)
    }

    fn inbox_transcript_tail(&self, target: &Target, max: u64) -> Option<claude::inbox::Tail> {
        self.claude_inbox_tail(target, max)
    }

    fn final_answer(&self, target: &Target, message_ref: &str) -> Option<String> {
        self.session_final_answer(target, message_ref)
    }

    fn final_answer_registered(
        &self,
        registration: &crate::relay::store::Registration,
        message_ref: &str,
    ) -> Option<String> {
        self.registered_final_answer(registration, message_ref)
    }

    fn opencode_questions(
        &self,
        registration: &crate::relay::store::Registration,
    ) -> Option<Vec<serde_json::Value>> {
        if registration.target.kind != SessionKind::OpenCode {
            return None;
        }
        let ManagedBinding::OpenCode(binding) =
            self.managed.as_ref()?.binding(&registration.target)?
        else {
            return None;
        };
        self.opencode.as_ref()?.pending_questions(&binding).ok()
    }

    fn opencode_reply(
        &self,
        registration: &crate::relay::store::Registration,
        request_id: &str,
        answers: &serde_json::Value,
        proceed: &(dyn Fn() -> bool + Send + Sync),
    ) -> opencode_existing::ReplyOutcome {
        let binding = (registration.target.kind == SessionKind::OpenCode)
            .then(|| self.managed.as_ref()?.binding(&registration.target))
            .flatten();
        let (Some(ManagedBinding::OpenCode(binding)), Some(injector)) =
            (binding, self.opencode.as_ref())
        else {
            return opencode_existing::ReplyOutcome::Unavailable;
        };
        injector.reply_question(&binding, request_id, answers, proceed)
    }
}
