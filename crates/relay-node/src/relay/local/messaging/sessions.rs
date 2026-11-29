//! Local session messaging runtimes: Codex, Devin, Cursor CLI, Factory Droid,
//! Copilot, Antigravity, Pi, and Oh My Pi.

use super::super::LocalInjector;
use crate::relay::harness::messaging::{
    DeliverySupport, FramingPolicy, MessagePayload, MessagingCapabilities, MessagingHarness,
};
use crate::relay::inject::InjectOutcome;
use crate::relay::store::{SessionKind, Target};
use crate::relay::{cursor_cli, devin};

const NO_SCHEDULER: &str = "scheduled delivery requires a daemon MessageScheduler";

fn native_turn_capabilities(
    wake_mechanism: &'static str,
    queue_mechanism: &'static str,
    interrupt_reason: &'static str,
    pre_tool_reason: &'static str,
) -> MessagingCapabilities {
    MessagingCapabilities {
        wake: DeliverySupport::native(wake_mechanism),
        queue_next_message: DeliverySupport::native(queue_mechanism),
        interrupt: DeliverySupport::unsupported(interrupt_reason),
        pre_next_tool_use: DeliverySupport::unsupported(pre_tool_reason),
        at_a_specific_time: DeliverySupport::unsupported(NO_SCHEDULER),
    }
}

/// Codex terminal, app-server, desktop window, and spawned-Codex sessions.
pub(super) struct CodexHarness {
    injector: LocalInjector,
}

impl CodexHarness {
    pub(super) fn new(injector: LocalInjector) -> Self {
        Self { injector }
    }

    fn deliver_codex(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        let spawned = payload.registration().is_some_and(|registration| {
            registration
                .spawn
                .as_ref()
                .is_some_and(|spawn| spawn.harness == "codex" && spawn.taken_over_at.is_none())
        });
        if spawned {
            return self
                .injector
                .codex
                .inject_spawned(&target.id, &payload.id, &payload.text);
        }
        let pointer = || {
            self.injector
                .terminal_pointer(target, &payload.id, &payload.text, false)
        };
        self.injector
            .codex
            .inject_with(&target.id, &payload.id, &payload.text, &pointer)
    }
}

impl MessagingHarness for CodexHarness {
    fn runtime_id(&self) -> &'static str {
        "codex"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::Codex
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        native_turn_capabilities(
            "Codex router (app-server / desktop window / queue)",
            "Codex FIFO queue / app-server",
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
        self.deliver_codex(target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_codex(target, payload)
    }
}

/// Devin CLI (local lock-held inbox + hooks) with remote cloud fallback.
pub(super) struct DevinHarness {
    injector: LocalInjector,
}

impl DevinHarness {
    pub(super) fn new(injector: LocalInjector) -> Self {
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
        native_turn_capabilities(
            "Devin inbox hooks / remote cloud",
            "Devin inbox hooks (PostToolUse / Stop)",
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

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_devin(target, payload)
    }
}

/// Cursor CLI and Cursor editor sessions (store.db lock + `postToolUse`/`stop` hooks).
pub(super) struct CursorCliHarness {
    injector: LocalInjector,
}

impl CursorCliHarness {
    pub(super) fn new(injector: LocalInjector) -> Self {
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
        native_turn_capabilities(
            "Cursor waiting stop hook",
            "Cursor postToolUse / stop hooks",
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

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_cursor(target, payload)
    }
}

/// Persistent Relay-owned Factory Droid JSON-RPC session.
pub(super) struct DroidHarness {
    injector: LocalInjector,
}

impl DroidHarness {
    pub(super) fn new(injector: LocalInjector) -> Self {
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
        native_turn_capabilities(
            "Factory Droid JSON-RPC",
            "Factory Droid JSON-RPC",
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
pub(super) struct CopilotHarness {
    injector: LocalInjector,
}

impl CopilotHarness {
    pub(super) fn new(injector: LocalInjector) -> Self {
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
        native_turn_capabilities(
            "Copilot waiting stop hook",
            "Copilot postToolUse / agentStop hooks",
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

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_copilot(target, payload)
    }
}

/// Antigravity desktop conversation (verified hooks, requires registration identity).
pub(super) struct AntigravityHarness {
    injector: LocalInjector,
}

impl AntigravityHarness {
    pub(super) fn new(injector: LocalInjector) -> Self {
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
        native_turn_capabilities(
            "Antigravity waiting stop hook",
            "Antigravity lifecycle hooks",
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

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_antigravity(target, payload)
    }
}

/// Pi (`pi`) and Oh My Pi (`omp`) sessions connected through the bundled extension.
pub(super) struct PiExtensionHarness {
    kind: SessionKind,
    injector: LocalInjector,
}

impl PiExtensionHarness {
    pub(super) fn new(kind: SessionKind, injector: LocalInjector) -> Self {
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
        native_turn_capabilities(
            "Pi extension inbox",
            "Pi extension inbox",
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
