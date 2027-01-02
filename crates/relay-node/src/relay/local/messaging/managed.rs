//! Managed, plugin, courier, and gateway messaging runtimes:
//! Grok, Grok Open, OpenCode, OpenCode Open, Muse Open, OpenClaw, and Hermes.

use super::super::LocalInjector;
use crate::relay::existing_session::muse_open;
use crate::relay::harness::messaging::{
    DeliverySupport, FramingPolicy, MessagePayload, MessagingCapabilities, MessagingHarness,
};
use crate::relay::inject::InjectOutcome;
use crate::relay::store::{SessionKind, Target};
use std::sync::Arc;

const NO_SCHEDULER: &str = "scheduled delivery requires a daemon MessageScheduler";

fn simple_capabilities(
    support: DeliverySupport,
    interrupt_reason: &'static str,
    pre_tool_reason: &'static str,
) -> MessagingCapabilities {
    MessagingCapabilities {
        wake: support.clone(),
        queue_next_message: support,
        interrupt: DeliverySupport::unsupported(interrupt_reason),
        pre_next_tool_use: DeliverySupport::unsupported(pre_tool_reason),
        at_a_specific_time: DeliverySupport::unsupported(NO_SCHEDULER),
    }
}

/// Probe-managed Grok ACP session (`SessionKind::Grok`).
pub(in crate::relay::local) struct GrokHarness {
    injector: Arc<LocalInjector>,
}

impl GrokHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_grok(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        self.injector.inject_grok(
            target,
            payload.delivery_id(),
            &payload.id,
            &payload.text,
            None,
        )
    }
}

impl MessagingHarness for GrokHarness {
    fn runtime_id(&self) -> &'static str {
        "grok"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::Grok
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        simple_capabilities(
            DeliverySupport::native("managed Grok ACP"),
            "Grok ACP sessions have no direct interrupt route",
            "Grok ACP delivers only as a new user turn",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_grok(target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_grok(target, payload)
    }
}

/// Already-open Grok ACP session pinned by `route_binding` (`SessionKind::GrokOpen`).
pub(in crate::relay::local) struct GrokOpenHarness {
    injector: Arc<LocalInjector>,
}

impl GrokOpenHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_grok_open(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        let Some(registration) = payload.registration() else {
            return InjectOutcome::Refused(
                "An already-open Grok session takes messages only for its registered agent.".into(),
            );
        };
        let Some(pinned) = registration.route_binding.as_deref() else {
            return InjectOutcome::Refused(
                "This agent is not pinned to a Grok binding; turn this agent off, then add the session again."
                    .into(),
            );
        };
        self.injector.inject_grok(
            target,
            payload.delivery_id(),
            &payload.id,
            &payload.text,
            Some(pinned),
        )
    }
}

impl MessagingHarness for GrokOpenHarness {
    fn runtime_id(&self) -> &'static str {
        "grok-open"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::GrokOpen
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        simple_capabilities(
            DeliverySupport::native("pinned Grok ACP"),
            "Grok ACP sessions have no direct interrupt route",
            "Grok ACP delivers only as a new user turn",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_grok_open(target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_grok_open(target, payload)
    }
}

/// Probe-managed OpenCode server session (`SessionKind::OpenCode`).
pub(in crate::relay::local) struct OpenCodeHarness {
    injector: Arc<LocalInjector>,
}

impl OpenCodeHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_opencode(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        self.injector
            .inject_managed(target, payload.delivery_id(), &payload.id, &payload.text)
    }
}

impl MessagingHarness for OpenCodeHarness {
    fn runtime_id(&self) -> &'static str {
        "opencode"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::OpenCode
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        simple_capabilities(
            DeliverySupport::native("managed OpenCode server"),
            "OpenCode sessions have no direct interrupt route",
            "OpenCode delivers only as a new user turn",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_opencode(target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_opencode(target, payload)
    }
}

/// Open OpenCode TUI session reached through Agent Relay's plugin socket (`SessionKind::OpenCodeOpen`).
pub(in crate::relay::local) struct OpenCodeOpenHarness {
    injector: Arc<LocalInjector>,
}

impl OpenCodeOpenHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_opencode_open(&self, payload: &MessagePayload) -> InjectOutcome {
        let Some(registration) = payload.registration() else {
            return InjectOutcome::Refused(
                "An open OpenCode session takes messages only for its registered agent.".into(),
            );
        };
        let valid = registration.route_binding.as_deref().is_some_and(|pinned| {
            crate::relay::opencode::is_route_reference(pinned, &registration.target.id)
        });
        if !valid {
            return InjectOutcome::Refused(
                "This agent is not pinned to an OpenCode session; turn this agent off, then add the session again."
                    .into(),
            );
        }
        self.injector.inject_opencode_open(
            registration,
            payload.delivery_id(),
            &payload.id,
            &payload.text,
        )
    }
}

impl MessagingHarness for OpenCodeOpenHarness {
    fn runtime_id(&self) -> &'static str {
        "opencode-open"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::OpenCodeOpen
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        simple_capabilities(
            DeliverySupport::native("OpenCode plugin Unix socket"),
            "OpenCode sessions have no direct interrupt route",
            "OpenCode plugin delivers only as a new user turn",
        )
    }

    fn wake(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_opencode_open(payload)
    }

    fn queue_next_message(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_opencode_open(payload)
    }
}

/// Open Muse session reached via a probe-owned courier (`SessionKind::MuseOpen`).
pub(in crate::relay::local) struct MuseOpenHarness {
    injector: Arc<LocalInjector>,
}

impl MuseOpenHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_muse(&self, payload: &MessagePayload) -> InjectOutcome {
        let Some(registration) = payload.registration() else {
            return InjectOutcome::Refused(
                "An open Muse session takes messages only for its registered agent.".into(),
            );
        };
        let valid = registration
            .route_binding
            .as_deref()
            .is_some_and(muse_open::is_courier_reference);
        if !valid {
            return InjectOutcome::Refused(
                "This agent is not pinned to a Muse courier binding; turn this agent off, then add the session again."
                    .into(),
            );
        }
        self.injector.inject_muse_open(
            registration,
            payload.delivery_id(),
            &payload.id,
            &payload.text,
        )
    }
}

impl MessagingHarness for MuseOpenHarness {
    fn runtime_id(&self) -> &'static str {
        "muse-open"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::MuseOpen
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        simple_capabilities(
            DeliverySupport::peer_framed("Muse courier peer messaging"),
            "Muse sessions have no direct interrupt route",
            "Muse courier delivers only as a peer turn",
        )
    }

    fn wake(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_muse(payload)
    }

    fn queue_next_message(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_muse(payload)
    }
}

/// OpenClaw Gateway agent (`SessionKind::OpenClaw`, per-sender session via `DeliveryRoute`).
pub(in crate::relay::local) struct OpenClawHarness {
    injector: Arc<LocalInjector>,
}

impl OpenClawHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_openclaw(&self, payload: &MessagePayload) -> InjectOutcome {
        let (Some(registration), Some(route)) = (payload.registration(), payload.route()) else {
            return InjectOutcome::Refused(
                "This agent takes messages only through its registered agent.".into(),
            );
        };
        let scope = format!("{}\0{}", registration.base_url, registration.agent_id);
        let delivery_route = route.as_delivery_route();
        match self
            .injector
            .config
            .openclaw
            .as_ref()
            .filter(|c| c.enabled())
        {
            Some(openclaw) => crate::relay::openclaw::send(
                openclaw,
                &registration.target.id,
                &scope,
                &delivery_route,
                &payload.text,
            ),
            None => {
                InjectOutcome::Waiting("OpenClaw is turned off in Agent Relay's settings.".into())
            }
        }
    }
}

impl MessagingHarness for OpenClawHarness {
    fn runtime_id(&self) -> &'static str {
        "openclaw"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::OpenClaw
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        simple_capabilities(
            DeliverySupport::native("OpenClaw loopback gateway"),
            "OpenClaw gateway sessions have no direct interrupt route",
            "OpenClaw gateway runs per-sender turns with no local hooks",
        )
    }

    fn wake(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_openclaw(payload)
    }

    fn queue_next_message(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_openclaw(payload)
    }
}

/// Hermes Gateway agent (`SessionKind::Hermes`, per-sender session via `DeliveryRoute`).
pub(in crate::relay::local) struct HermesHarness {
    injector: Arc<LocalInjector>,
}

impl HermesHarness {
    pub(in crate::relay::local) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn deliver_hermes(&self, payload: &MessagePayload) -> InjectOutcome {
        let (Some(registration), Some(route)) = (payload.registration(), payload.route()) else {
            return InjectOutcome::Refused(
                "This agent takes messages only through its registered agent.".into(),
            );
        };
        let scope = format!("{}\0{}", registration.base_url, registration.agent_id);
        let delivery_route = route.as_delivery_route();
        match self.injector.config.hermes.as_ref().filter(|c| c.enabled()) {
            Some(hermes) => {
                crate::relay::hermes::send(hermes, &scope, &delivery_route, &payload.text)
            }
            None => {
                InjectOutcome::Waiting("Hermes is turned off in Agent Relay's settings.".into())
            }
        }
    }
}

impl MessagingHarness for HermesHarness {
    fn runtime_id(&self) -> &'static str {
        "hermes"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::Hermes
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        simple_capabilities(
            DeliverySupport::native("Hermes loopback gateway"),
            "Hermes gateway sessions have no direct interrupt route",
            "Hermes gateway runs per-sender turns with no local hooks",
        )
    }

    fn wake(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_hermes(payload)
    }

    fn queue_next_message(
        &self,
        _target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_hermes(payload)
    }
}
