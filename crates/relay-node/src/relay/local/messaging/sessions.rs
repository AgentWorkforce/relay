//! Local session messaging runtimes: Codex, Devin, Cursor CLI, Factory Droid,
//! Copilot, Antigravity, Aside, Pi, and Oh My Pi.

use super::super::{CodexRoute, LocalInjector};
use crate::relay::harness::messaging::{
    DeliverySupport, FramingPolicy, MessagePayload, MessagingCapabilities, MessagingHarness,
};
use crate::relay::inject::{InjectOutcome, Injector};
use crate::relay::store::{SessionKind, Target};
use crate::relay::{cursor_cli, devin};
use std::sync::Arc;

const NO_SCHEDULER: &str = "scheduled delivery requires a daemon MessageScheduler";

fn capabilities_with_queue(
    wake_mechanism: &'static str,
    queue_support: DeliverySupport,
    interrupt_reason: &'static str,
    pre_tool_reason: &'static str,
) -> MessagingCapabilities {
    MessagingCapabilities {
        wake: DeliverySupport::native(wake_mechanism),
        queue_next_message: queue_support,
        interrupt: DeliverySupport::unsupported(interrupt_reason),
        pre_next_tool_use: DeliverySupport::unsupported(pre_tool_reason),
        at_a_specific_time: DeliverySupport::unsupported(NO_SCHEDULER),
    }
}

/// Codex terminal, app-server, desktop window, fleet worker, and spawned-Codex sessions.
pub(crate) struct CodexHarness {
    runtime: &'static str,
    injector: Arc<LocalInjector>,
}

impl CodexHarness {
    pub(crate) fn new(injector: Arc<LocalInjector>, runtime: &'static str) -> Self {
        Self { injector, runtime }
    }

    fn deliver_codex(
        &self,
        target: &Target,
        payload: &MessagePayload,
        hooks: bool,
    ) -> InjectOutcome {
        if crate::relay::harness::codex::runtimes::managed_message(self.runtime, target, payload) {
            return if hooks {
                self.injector
                    .codex
                    .inject_spawned(&target.id, &payload.id, &payload.text)
            } else {
                self.injector.codex.inject_queued(
                    &target.id,
                    &payload.id,
                    &payload.text,
                    &|| None,
                    true,
                )
            };
        }
        let pointer = || {
            self.injector
                .terminal_pointer(target, &payload.id, &payload.text, false)
        };
        // Another Codex home takes the hook route once Agent Relay's hook is
        // ready there (`StopHookInbox::ready_for`), else the queue; its
        // router never steers or interrupts a turn (`CodexRouter::for_home`).
        let (router, hooks) = match self.injector.codex_route(target) {
            CodexRoute::Fleet(router) | CodexRoute::Home(router, _) => (router, hooks),
            CodexRoute::Unavailable(reason) => {
                return InjectOutcome::Waiting(reason);
            }
            CodexRoute::Refused(reason) => {
                return InjectOutcome::Refused(reason);
            }
            CodexRoute::Default => (self.injector.codex.clone(), hooks),
        };
        if !self
            .injector
            .codex_input_router_matches(target, &payload.id, &router)
        {
            // No provider call happened. Retire this preparation so a fresh
            // attempt can bind the replacement instead of pinning it forever.
            self.injector
                .abandon_input_store_preparation(target, &payload.id, true);
            return InjectOutcome::Waiting(
                "Waiting for the Codex worker to be prepared again.".into(),
            );
        }
        let input_store = router
            .input_store()
            .unwrap_or(crate::relay::inject::InputStore::Unavailable);
        let outcome = if hooks {
            router.inject_with(&target.id, &payload.id, &payload.text, &pointer)
        } else {
            router.inject_queued(&target.id, &payload.id, &payload.text, &pointer, false)
        };
        if matches!(
            outcome,
            InjectOutcome::Delivered
                | InjectOutcome::Accepted(_)
                | InjectOutcome::WaitingForTurn(_)
        ) {
            self.injector
                .remember_input_store(target, &payload.id, input_store);
        }
        outcome
    }
}

impl MessagingHarness for CodexHarness {
    fn runtime_id(&self) -> &'static str {
        self.runtime
    }

    fn matches(&self, target: &Target) -> bool {
        crate::relay::harness::codex::runtimes::message_runtime(&self.injector, target, None)
            .is_some_and(|r| r.id == self.runtime)
    }

    fn capabilities(&self, target: &Target) -> MessagingCapabilities {
        let queue_support = if self.injector.hinted_router(target).is_t3_thread(&target.id) {
            DeliverySupport::unsupported(crate::relay::codex::router::T3_QUEUE_UNSUPPORTED)
        } else {
            DeliverySupport::native("Codex FIFO queue / app-server (no mid-turn hook)")
        };
        capabilities_with_queue(
            "Codex router (app-server / desktop window / queue)",
            queue_support,
            "Codex interrupt is reserved for stall recovery",
            "Codex PreToolUse only escalates user questions",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_codex(target, payload, true)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_codex(target, payload, false)
    }
}

/// Devin CLI (local lock-held inbox + hooks) with remote cloud fallback.
pub(in crate::relay::local) struct DevinHarness {
    injector: Arc<LocalInjector>,
}

impl DevinHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_devin(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        match devin::send_with_legacy_dev(
            &self.injector.config.devin,
            &*self.injector.table,
            self.injector.config.uid,
            &target.id,
            &payload.id,
            &payload.text,
            self.injector.config.development_build,
        ) {
            InjectOutcome::Waiting(reason) => self
                .injector
                .config
                .sources
                .remote
                .send(&self.injector.config, target, &payload.text)
                .unwrap_or(InjectOutcome::Waiting(reason)),
            outcome => outcome,
        }
    }
}

impl MessagingHarness for DevinHarness {
    fn runtime_id(&self) -> &'static str {
        "devin"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::Devin
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        capabilities_with_queue(
            "Devin inbox hooks / remote cloud",
            DeliverySupport::unsupported(
                "Devin's shared inbox drains on PostToolUse mid-turn; stop-only queueing is not wired yet",
            ),
            "Devin sessions have no direct interrupt route",
            "Devin PreToolUse only escalates AskUserQuestion",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_devin(target, payload)
    }
}

/// Cursor CLI and Cursor editor sessions (store.db lock + `postToolUse`/`stop` hooks).
pub(in crate::relay::local) struct CursorCliHarness {
    injector: Arc<LocalInjector>,
}

impl CursorCliHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_cursor(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        cursor_cli::send(
            &self.injector.config.cursor,
            &*self.injector.table,
            self.injector.config.uid,
            &target.id,
            &payload.id,
            &payload.text,
        )
    }
}

impl MessagingHarness for CursorCliHarness {
    fn runtime_id(&self) -> &'static str {
        "cursor-cli"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::CursorCli
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        capabilities_with_queue(
            "Cursor waiting stop hook",
            DeliverySupport::unsupported(
                "Cursor's shared inbox drains on postToolUse mid-turn; stop-only queueing is not wired yet",
            ),
            "Cursor CLI sessions have no direct interrupt route",
            "Cursor CLI delivers via postToolUse / stop hooks",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_cursor(target, payload)
    }
}

/// Persistent Relay-owned Factory Droid JSON-RPC session.
pub(in crate::relay::local) struct DroidHarness {
    injector: Arc<LocalInjector>,
}

impl DroidHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_droid(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        crate::relay::harness::droid::deliver(
            &crate::relay::droid::DroidConfig::from_local(&self.injector.config),
            &*self.injector.table,
            &target.id,
            &payload.id,
            &payload.text,
        )
        .unwrap_or_else(|| {
            InjectOutcome::Waiting("The Relay-owned Droid runtime is not running.".into())
        })
    }
}

impl MessagingHarness for DroidHarness {
    fn runtime_id(&self) -> &'static str {
        "droid"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::Droid
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        capabilities_with_queue(
            "Factory Droid JSON-RPC",
            DeliverySupport::native("Factory Droid JSON-RPC"),
            "Factory Droid sessions have no direct interrupt route",
            "Factory Droid sessions run no PreToolUse steering hook",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_droid(target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_droid(target, payload)
    }
}

/// Copilot chat in VS Code / desktop (verified hooks, requires registration identity).
pub(in crate::relay::local) struct CopilotHarness {
    injector: Arc<LocalInjector>,
}

impl CopilotHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_copilot(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        let Some(registration) = payload.registration() else {
            return InjectOutcome::Refused(
                "A Copilot chat takes messages only through its registered Relay identity.".into(),
            );
        };
        crate::relay::copilot::send(
            &self.injector.config.copilot,
            &*self.injector.table,
            self.injector.config.uid,
            &target.id,
            &format!("{}:{}", registration.agent_id, registration.registered_at),
            &payload.id,
            &payload.text,
        )
    }
}

impl MessagingHarness for CopilotHarness {
    fn runtime_id(&self) -> &'static str {
        "copilot"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::Copilot
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        capabilities_with_queue(
            "Copilot waiting stop hook",
            DeliverySupport::unsupported(
                "Copilot's shared inbox drains on postToolUse mid-turn; stop-only queueing is not wired yet",
            ),
            "Copilot chats have no direct interrupt route",
            "Copilot preToolUse only escalates ask_user",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_copilot(target, payload)
    }
}

/// Antigravity desktop conversation (verified hooks, requires registration identity).
pub(in crate::relay::local) struct AntigravityHarness {
    injector: Arc<LocalInjector>,
}

impl AntigravityHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_antigravity(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        let Some(registration) = payload.registration() else {
            return InjectOutcome::Refused(
                "An Antigravity conversation takes messages only through its registered Relay identity."
                    .into(),
            );
        };
        crate::relay::antigravity::send(
            &self.injector.config.antigravity,
            &*self.injector.table,
            self.injector.config.uid,
            &target.id,
            &format!("{}:{}", registration.agent_id, registration.registered_at),
            &payload.id,
            &payload.text,
        )
    }
}

impl MessagingHarness for AntigravityHarness {
    fn runtime_id(&self) -> &'static str {
        "antigravity"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::Antigravity
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        capabilities_with_queue(
            "Antigravity waiting stop hook",
            DeliverySupport::unsupported(
                "Antigravity's shared inbox drains on mid-turn hooks; stop-only queueing is not wired yet",
            ),
            "Antigravity conversations have no direct interrupt route",
            "Antigravity delivers via tool/stop lifecycle hooks",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_antigravity(target, payload)
    }
}

/// A chat in the Aside browser, through `aside session queue`. A message
/// always waits for the running turn to end: Aside also has `session steer`,
/// which Agent Relay never uses, so another agent cannot redirect a turn
/// that is already acting in the person's browser.
pub(in crate::relay::local) struct AsideHarness {
    injector: Arc<LocalInjector>,
}

impl AsideHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_aside(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        crate::relay::aside::send(
            &self.injector.config.aside,
            &*self.injector.table,
            self.injector.config.uid,
            &target.id,
            &payload.id,
            &payload.text,
        )
    }
}

impl MessagingHarness for AsideHarness {
    fn runtime_id(&self) -> &'static str {
        "aside"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::Aside
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        capabilities_with_queue(
            "aside session queue",
            DeliverySupport::native("aside session queue"),
            "Agent Relay never interrupts an Aside turn that is using the person's browser",
            "Agent Relay does not steer Aside turns; messages wait for the turn to end",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_aside(target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_aside(target, payload)
    }
}

/// Pi (`pi`) and Oh My Pi (`omp`) sessions connected through the bundled extension.
pub(in crate::relay::local) struct PiExtensionHarness {
    kind: SessionKind,
    injector: Arc<LocalInjector>,
}

impl PiExtensionHarness {
    pub(in crate::relay::local) fn new(kind: SessionKind, injector: Arc<LocalInjector>) -> Self {
        Self { kind, injector }
    }

    fn deliver_extension(&self, payload: &MessagePayload) -> InjectOutcome {
        let Some(registration) = payload.registration() else {
            return InjectOutcome::Refused(
                "This agent takes messages only through its registered agent.".into(),
            );
        };
        match self.injector.config.extension(self.kind) {
            Some(extension) => crate::relay::pi::send(
                extension,
                &*self.injector.table,
                self.injector.config.uid,
                registration,
                &payload.id,
                &payload.text,
            ),
            None => InjectOutcome::Refused("This harness has no extension route.".into()),
        }
    }
}

impl MessagingHarness for PiExtensionHarness {
    fn runtime_id(&self) -> &'static str {
        self.kind.as_str()
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == self.kind
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        capabilities_with_queue(
            "Pi extension inbox",
            DeliverySupport::native("Pi extension inbox"),
            "Pi extension sessions have no direct interrupt route",
            "Pi extension delivers only as a new user turn",
        )
    }

    fn wake(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_extension(payload)
    }

    fn queue_next_message(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_extension(payload)
    }
}
