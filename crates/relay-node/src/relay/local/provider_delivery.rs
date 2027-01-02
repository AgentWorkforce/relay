//! Provider-specific reply eligibility, managed OpenCode/Grok delivery,
//! OpenCode plugin binding, Muse open-session delivery, and final-answer
//! lookups for `LocalInjector`.

use super::*;

fn muse_delivery_outcome(
    outcome: crate::relay::existing_session::Outcome,
    hosted: bool,
) -> InjectOutcome {
    use crate::relay::existing_session::{Failure, Outcome};
    match outcome {
        Outcome::Delivered { .. } => InjectOutcome::Delivered,
        Outcome::Retry(_) if hosted => {
            InjectOutcome::Retry("Paseo could not take this message.".into())
        }
        Outcome::Retry(_) => InjectOutcome::Retry("The Muse courier is unavailable.".into()),
        // Only a running turn makes the Paseo route wait. Nothing was
        // handed over, so this is `Waiting`, not `WaitingForTurn`.
        Outcome::Waiting(_) if hosted => {
            InjectOutcome::Waiting(paseo_muse::WAITING_FOR_TURN.into())
        }
        Outcome::Waiting(_) => InjectOutcome::Waiting("The Muse courier is not ready.".into()),
        Outcome::InDoubt(_) if hosted => InjectOutcome::InDoubt(
            "Paseo may have received this message; operator reconciliation is required.".into(),
        ),
        Outcome::InDoubt(_) => InjectOutcome::InDoubt(
            "Muse may have received this message; operator reconciliation is required.".into(),
        ),
        Outcome::Refused(Failure::AuthenticationUnavailable) if hosted => {
            InjectOutcome::Refused(paseo_muse::PASSWORD_REFUSAL.into())
        }
        Outcome::Refused(_) if hosted => {
            InjectOutcome::Refused("The Paseo delivery was refused.".into())
        }
        Outcome::Refused(_) => {
            InjectOutcome::Refused("The Muse courier binding was refused.".into())
        }
    }
}

fn managed_grok_outcome(outcome: crate::relay::existing_session::Outcome) -> InjectOutcome {
    use crate::relay::existing_session::Outcome;
    match outcome {
        Outcome::Delivered { .. } => InjectOutcome::Delivered,
        Outcome::Retry(_) => {
            InjectOutcome::Retry("The managed Grok endpoint is unavailable.".into())
        }
        Outcome::Waiting(_) => {
            InjectOutcome::Waiting("The managed Grok session is not ready.".into())
        }
        Outcome::InDoubt(_) => InjectOutcome::InDoubt(
            "Grok may have accepted this message; operator reconciliation is required.".into(),
        ),
        Outcome::Refused(_) => {
            InjectOutcome::Refused("The managed Grok binding was refused.".into())
        }
    }
}

fn managed_opencode_outcome(outcome: opencode_existing::Outcome) -> InjectOutcome {
    match outcome {
        opencode_existing::Outcome::Completed { .. } => InjectOutcome::Delivered,
        opencode_existing::Outcome::Waiting(_) => {
            InjectOutcome::Waiting("The managed OpenCode session is not ready.".into())
        }
        opencode_existing::Outcome::InDoubt(_) => InjectOutcome::InDoubt(
            "OpenCode may have accepted this message; operator reconciliation is required.".into(),
        ),
        opencode_existing::Outcome::Refused(_) => {
            InjectOutcome::Refused("The managed OpenCode binding was refused.".into())
        }
    }
}

impl LocalInjector {
    pub(super) fn can_reply(&self, target: &Target) -> bool {
        match target.kind {
            // T3 reopens its exact thread before the reply command can run.
            // When it runs, the socket still rechecks the caller's writer proof.
            SessionKind::Codex => self.codex_config_for(target).is_some_and(|config| {
                !codex::live_threads(&config, &*self.table, self.config.uid, [target.id.as_str()])
                    .is_empty()
            }),
            SessionKind::ClaudeTerminal => {
                claude::terminal_session(&self.config.claude, &*self.table, &target.id)
                    .is_some_and(|session| session.can_reply())
            }
            SessionKind::External | SessionKind::ClaudeCloud | SessionKind::Copilot => false,
            // An Aside chat's own shell is sandboxed away from the socket;
            // its final answer is read back instead (`final_answer`).
            SessionKind::Aside => false,
            SessionKind::Antigravity => crate::relay::antigravity::session(
                &self.config.antigravity,
                &*self.table,
                self.config.uid,
                &target.id,
            )
            .is_some(),
            SessionKind::OpenCode => self.managed.as_ref().is_some_and(|managed| {
                crate::relay::opencode::managed::can_reply(
                    managed,
                    &self.config.opencode,
                    &*self.table,
                    target,
                )
            }),
            // A Grok tool process names its session through
            // `GROK_SESSION_ID`, so an open session can answer on the socket.
            // The managed route's sessions run under a probe-launched leader
            // with no such registry entry, so no reply command is offered.
            SessionKind::GrokOpen => {
                self.config.existing_grok.is_some()
                    && crate::relay::grok::open_sessions(
                        &self.config.grok,
                        &*self.table,
                        self.config.uid,
                    )
                    .iter()
                    .any(|session| session.session_id == target.id)
            }
            SessionKind::Grok => {
                grok_caller::bound(&self.config, &self.table, &target.id).is_some()
            }
            // A Muse tool is identified by its nearest Muse ancestor: the
            // pid the registry records, or the `muse serve` process Paseo
            // is driving. While that session is open it gets the same reply
            // command as the other CLIs. The walk still stops at the first
            // Muse process, so a courier's tools are never this session.
            SessionKind::MuseOpen => {
                self.config.muse_open
                    && crate::relay::muse::open_session(
                        &self.config.muse,
                        &*self.table,
                        self.config.uid,
                        &target.id,
                    )
                    .is_some()
            }
            // Agent Relay's plugin tags each of the session's shells, so a
            // session one live plugin process holds can answer on the socket,
            // when that process holds no other session (the socket refuses a
            // tag that could name either) or the session's send token picks
            // it (`session_send_tokens`).
            SessionKind::OpenCodeOpen => {
                self.config.opencode_open
                    && crate::relay::opencode::holder(
                        &self.config.opencode,
                        &*self.table,
                        self.config.uid,
                        &target.id,
                    )
                    .is_ok_and(|(process, _)| {
                        process.sessions.len() == 1 || crate::relay::session_tokens::enabled()
                    })
            }
            SessionKind::Droid | SessionKind::Devin | SessionKind::CursorCli => {
                lock_held::can_reply(&self.config, &*self.table, target)
            }
            // A Pi or Oh My Pi session's tools run under the process holding
            // its binding, which names the caller on the socket
            // (`pi_caller`), so while that binding is live it can answer.
            // Offered only where the caller rule names the session: its
            // holder holds this one binding, across both flavors.
            SessionKind::Pi | SessionKind::Omp => {
                pi_caller::sole_binding(&self.config, &*self.table, target)
            }
            // OpenClaw's tools never run under this core's socket: its
            // answer is read back from the Gateway (`final_answer`).
            SessionKind::OpenClaw | SessionKind::Hermes | SessionKind::T3 => false,
        }
    }

    pub(super) fn deliver_managed(
        &self,
        manager: &ManagedSessions,
        target: &Target,
        binding: ManagedBinding,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        match binding {
            ManagedBinding::OpenCode(binding) => {
                self.deliver_managed_opencode(target, &binding, delivery_id, message_id, text)
            }
            ManagedBinding::Grok(binding) => {
                self.deliver_managed_grok(manager, &binding, delivery_id, message_id, text)
            }
        }
    }

    fn deliver_managed_opencode(
        &self,
        target: &Target,
        binding: &opencode_existing::Binding,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        let Some(injector) = &self.opencode else {
            return InjectOutcome::Refused("The managed OpenCode route is unavailable.".into());
        };
        let key = format!("{}\0{message_id}", target.key());
        let cancelled = Arc::new(AtomicBool::new(false));
        self.managed_cancellations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), cancelled.clone());
        let request = opencode_existing::Request {
            binding,
            relay_workspace_id: &binding.relay_workspace_id,
            delivery_id,
            message_id,
            text,
            timeout: Duration::from_secs(120),
            cancelled: &cancelled,
        };
        let outcome = injector.inject(&request);
        self.managed_cancellations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        managed_opencode_outcome(outcome)
    }

    fn deliver_managed_grok(
        &self,
        manager: &ManagedSessions,
        binding: &crate::relay::existing_session::Binding,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        use crate::relay::existing_session::{self, grok, Provider};
        let authority = Arc::new(grok::SystemAuthority::new(self.table.clone()));
        let adapter = Arc::new(grok::GrokAdapter::new(
            binding.workspace_id.clone(),
            binding.owner_id.clone(),
            binding.owner_uid,
            authority.clone(),
            Arc::new(grok::SystemAcpTransport::new(authority)),
        ));
        let journal = match existing_session::Journal::new(manager.journal("grok")) {
            Ok(journal) => journal,
            // Nothing has been sent yet.
            Err(_) => {
                return InjectOutcome::Retry(
                    "The managed Grok delivery journal is unavailable.".into(),
                )
            }
        };
        let Some(coordinator) = existing_session::Coordinator::new(
            existing_session::Gate::enabled([Provider::Grok]),
            journal,
            vec![adapter],
        ) else {
            return InjectOutcome::Refused("The managed Grok route is unavailable.".into());
        };
        let request = existing_session::Request {
            binding,
            delivery_id,
            message_id,
            text,
            timeout: Duration::from_secs(30),
        };
        managed_grok_outcome(coordinator.inject(&request))
    }

    /// The binding for an open OpenCode agent's session: the one live
    /// process whose plugin holds it, proven and read back over its socket.
    pub(super) fn opencode_open_binding(
        &self,
        registration: &crate::relay::store::Registration,
    ) -> Result<opencode_existing::Binding, InjectOutcome> {
        if !self.config.opencode_open {
            return Err(InjectOutcome::Refused(
                "The OpenCode plugin route is turned off.".into(),
            ));
        }
        let (process, session) = crate::relay::opencode::holder(
            &self.config.opencode,
            &*self.table,
            self.config.uid,
            &registration.target.id,
        )
        .map_err(|miss| match miss {
            crate::relay::opencode::Miss::NotOpen => InjectOutcome::Waiting(
                "This OpenCode session is not open with the Agent Relay plugin right now; it will be delivered when it is."
                    .into(),
            ),
            crate::relay::opencode::Miss::Ambiguous => InjectOutcome::Waiting(
                "This OpenCode session is open in more than one OpenCode window; close all but one."
                    .into(),
            ),
        })?;
        crate::relay::opencode::binding(
            &*self.table,
            &opencode_existing::SystemHttp,
            &process,
            &session,
            &registration.agent_id,
            &registration.name,
        )
        .map_err(|_| InjectOutcome::Retry("This OpenCode session could not be verified.".into()))
    }

    fn muse_transport(
        &self,
        open: &crate::relay::muse::OpenSession,
    ) -> (Arc<dyn muse_open::Courier>, Arc<dyn muse_open::Receipts>) {
        // A Paseo serve session is addressed by `PASEO_AGENT_ID` on the
        // daemon that owns its MSP connection. A TUI still gets one courier
        // pointed at the target's store: a shared courier would look for its
        // registry and the receipt in the probe's store and miss a session
        // Paseo keeps elsewhere.
        if let Some(agent_id) = open.paseo_agent.clone() {
            // `PASEO_LISTEN` on the serve process, or on its daemon
            // parent, overrides `daemon.listen`. The URL stays on loopback.
            let endpoint = paseo_muse::agents_endpoint(
                crate::relay::paseo::home_of(&*self.table, open.session.pid).as_deref(),
                paseo_muse::listen_of(&*self.table, open.session.pid).as_deref(),
            );
            let (courier, receipts) =
                paseo_muse::PaseoCourier::system(agent_id, endpoint, open.store.clone());
            (Arc::new(courier), Arc::new(receipts))
        } else {
            (
                Arc::new(muse_open::SystemCourier::for_open_session(
                    open.store.clone(),
                )),
                Arc::new(muse_open::SystemReceipts::new(&open.store)),
            )
        }
    }

    /// One relayed message into an open Muse session. A TUI is reached by a
    /// probe-owned courier, and the receipt is `inbox_item_drained` in the
    /// target log. A Paseo `muse serve` session is not in Muse's registry, so
    /// that courier's `send_session_message` cannot find it. That host is
    /// reached through Paseo's daemon `send_agent_prompt`, and the receipt
    /// is the serve log's `turn_queue_submit`. Dedupe and never-resend come
    /// from the shared journal.
    pub(super) fn inject_muse_open(
        &self,
        registration: &crate::relay::store::Registration,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> InjectOutcome {
        let target_id = &registration.target.id;
        let Some(journal) = &self.config.existing_muse_journal else {
            return InjectOutcome::Refused("The Muse courier route is turned off.".into());
        };
        // Prove the session is still one this user has open — a TUI in
        // Muse's registry, or the `muse serve` Paseo is driving — and read
        // its exact workspace from the kernel. The store is the one that
        // holds the session log: the probe's for a TUI, the serve process's
        // own when Paseo started it somewhere else.
        let Some(open) = crate::relay::muse::open_session(
            &self.config.muse,
            &*self.table,
            self.config.uid,
            target_id,
        ) else {
            return InjectOutcome::Waiting(
                "This Muse session is not open right now; it will be delivered when it is.".into(),
            );
        };
        // Remember the store before the workspace check. The answer is read
        // from it after this process exits, including when delivery retries
        // because the kernel working directory could not be read.
        crate::relay::muse::remember_store(journal, target_id, &open.store);
        let Some(workspace_root) = crate::relay::muse::session_cwd(&*self.table, open.session.pid)
        else {
            return InjectOutcome::Retry("This Muse session's workspace is unavailable.".into());
        };
        let target = muse_open::Target {
            session_id: target_id.clone(),
            workspace_root,
            // Stable, non-empty identity for the delivery journal; the route's
            // real authority is the live-registry and kernel-workspace proof.
            workspace_id: registration.agent_id.clone(),
            owner_id: registration.name.clone(),
            owner_uid: self.config.uid,
        };
        // Muse answers a relayed message only as a request its person passed
        // on; see `muse::framed`.
        let text = crate::relay::muse::framed(text);
        let hosted = open.paseo_agent.is_some();
        let (courier, receipts) = self.muse_transport(&open);
        let outcome = muse_open::deliver(muse_open::Delivery {
            journal_dir: journal,
            courier,
            receipts,
            target: &target,
            delivery_id,
            message_id,
            text: &text,
            timeout: muse_open::DELIVERY_TIMEOUT,
        });
        muse_delivery_outcome(outcome, hosted)
    }

    pub(super) fn session_final_answer(
        &self,
        target: &Target,
        message_ref: &str,
    ) -> Option<String> {
        match target.kind {
            SessionKind::Copilot => {
                crate::relay::copilot::final_answer(&self.config.copilot, &target.id, message_ref)
            }
            SessionKind::Aside => self.aside_answer(target, message_ref),
            SessionKind::Antigravity => crate::relay::antigravity::final_answer(
                &self.config.antigravity,
                &target.id,
                message_ref,
            ),
            SessionKind::OpenClaw | SessionKind::Hermes => self.gateway_answer(target, message_ref),
            SessionKind::Codex if is_uuid(&target.id) => {
                codex::final_answer(&self.codex_config_for(target)?, &target.id, message_ref)
            }
            SessionKind::ClaudeTerminal => {
                claude::final_answer(&self.config.claude, &*self.table, &target.id, message_ref)
            }
            SessionKind::MuseOpen if self.config.muse_open => {
                self.muse_final_answer(target, message_ref)
            }
            _ => None,
        }
    }

    fn muse_final_answer(&self, target: &Target, message_ref: &str) -> Option<String> {
        // Muse answers the courier that delivered the message; its reply,
        // or its final text, is read from its session log. A Paseo serve
        // keeps that log in its own store. Remember the store while the
        // process is open. After it exits, a remembered log is the only
        // one read, including when its turn has not ended yet.
        let open = crate::relay::muse::open_session(
            &self.config.muse,
            &*self.table,
            self.config.uid,
            &target.id,
        );
        if let (Some(journal), Some(open)) = (&self.config.existing_muse_journal, &open) {
            crate::relay::muse::remember_store(journal, &target.id, &open.store);
        }
        let store = match open {
            Some(open) => open.store,
            None => self
                .config
                .existing_muse_journal
                .as_deref()
                .and_then(|journal| crate::relay::muse::remembered_store(journal, &target.id))
                .filter(|store| crate::relay::muse::session_log(store, &target.id).is_some())
                .unwrap_or_else(|| self.config.muse.clone()),
        };
        crate::relay::muse::final_answer(&store, &target.id, message_ref)
    }

    pub(super) fn registered_final_answer(
        &self,
        registration: &crate::relay::store::Registration,
        message_ref: &str,
    ) -> Option<String> {
        if let Some(extension) = self.config.extension(registration.target.kind) {
            return crate::relay::pi::final_answer(
                extension,
                self.config.uid,
                registration,
                message_ref,
            );
        }
        if registration.target.kind == SessionKind::OpenCodeOpen {
            let pinned = registration.route_binding.as_deref()?;
            if !crate::relay::opencode::is_route_reference(pinned, &registration.target.id) {
                return None;
            }
            let binding = self.opencode_open_binding(registration).ok()?;
            let journal = self.config.opencode_open_journal.as_ref()?;
            return opencode_existing::OpenCodeInjector::system(self.table.clone(), journal)
                .ok()?
                .final_answer(&binding, message_ref);
        }
        if registration.target.kind != SessionKind::OpenCode {
            return self.session_final_answer(&registration.target, message_ref);
        }
        let ManagedBinding::OpenCode(binding) =
            self.managed.as_ref()?.binding(&registration.target)?
        else {
            return None;
        };
        self.opencode.as_ref()?.final_answer(&binding, message_ref)
    }
}
