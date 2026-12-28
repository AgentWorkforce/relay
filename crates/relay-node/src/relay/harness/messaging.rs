//! Harness messaging interface: the delivery intents Agent Relay can send into
//! a running or remote session, and the per-runtime trait each harness fulfills.
//!
//! A single product can host sessions under several distinct runtimes with
//! different delivery capabilities—for example `claude-terminal` (interactive
//! TTY with Mods and hooks), `claude-spawned` (daemon-owned `stream-json`
//! pipe), `claude-desktop-local` (app-hosted local `stream-json` child), and
//! `claude-cloud` (Anthropic-hosted remote session). Each runtime implements
//! [`MessagingHarness`] independently and reports honest per-target
//! [`MessagingCapabilities`].
//!
//! The five message types are:
//! - [`MessageKind::Wake`] — wake an idle session (or deliver now if idle)
//! - [`MessageKind::QueueNextMessage`] — deliver at the next turn boundary without interrupting
//! - [`MessageKind::Interrupt`] — abort or redirect an active turn as soon as possible
//! - [`MessageKind::PreNextToolUse`] — deliver right before the next tool runs
//! - [`MessageKind::AtASpecificTime`] — schedule any of the four immediate intents for a timestamp

pub mod types;

pub use types::{
    DeliveryContext, DeliverySupport, FramingPolicy, ImmediateIntent, MessageIntent, MessageKind,
    MessagePayload, MessagingCapabilities, OutboundMessage, PreToolAction, RouteMetadata,
};

use crate::relay::inject::InjectOutcome;
use crate::relay::store::Target;
use std::sync::Arc;

/// Daemon-backed scheduler that fulfills [`MessageKind::AtASpecificTime`] for
/// runtimes without a native remote scheduler.
pub trait MessageScheduler: Send + Sync {
    /// Human-readable description reported in [`MessagingCapabilities::at_a_specific_time`].
    fn mechanism(&self) -> &'static str {
        "daemon timer queue"
    }

    /// Persists and schedules `then` to run for `target` at `deliver_at_ms`.
    fn schedule(
        &self,
        target: &Target,
        payload: &MessagePayload,
        deliver_at_ms: i64,
        then: &ImmediateIntent,
    ) -> InjectOutcome;
}

impl<T: MessageScheduler + ?Sized> MessageScheduler for Arc<T> {
    fn mechanism(&self) -> &'static str {
        (**self).mechanism()
    }

    fn schedule(
        &self,
        target: &Target,
        payload: &MessagePayload,
        deliver_at_ms: i64,
        then: &ImmediateIntent,
    ) -> InjectOutcome {
        (**self).schedule(target, payload, deliver_at_ms, then)
    }
}

/// One messaging runtime (for example `claude-terminal`, `claude-spawned`,
/// `claude-desktop-local`, or `claude-cloud`).
///
/// Every delivery method may block (socket I/O, hook staging, or CLI calls) and
/// is invoked from a blocking worker thread. Implementers override the methods
/// they support; unimplemented methods refuse with the reason reported by
/// [`MessagingHarness::capabilities`].
pub trait MessagingHarness: Send + Sync {
    /// Stable runtime identifier, distinct per session runtime.
    fn runtime_id(&self) -> &'static str;

    /// Whether this runtime owns `target` right now.
    fn matches(&self, target: &Target) -> bool;

    /// Per-target capability report across all five message types.
    fn capabilities(&self, target: &Target) -> MessagingCapabilities;

    /// Wake an idle session (or deliver immediately if idle).
    fn wake(
        &self,
        target: &Target,
        _payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        refuse_from_capabilities(&self.capabilities(target), MessageKind::Wake, Some(framing))
    }

    /// Queue a message for the next turn boundary without interrupting active work.
    fn queue_next_message(
        &self,
        target: &Target,
        _payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        refuse_from_capabilities(
            &self.capabilities(target),
            MessageKind::QueueNextMessage,
            Some(framing),
        )
    }

    /// Interrupt or redirect an active turn as soon as possible.
    fn interrupt(&self, target: &Target, _payload: &MessagePayload) -> InjectOutcome {
        refuse_from_capabilities(&self.capabilities(target), MessageKind::Interrupt, None)
    }

    /// Deliver a message right before the next tool call executes.
    fn pre_next_tool_use(
        &self,
        target: &Target,
        _payload: &MessagePayload,
        _tool_matcher: Option<&str>,
        _action: PreToolAction,
    ) -> InjectOutcome {
        refuse_from_capabilities(
            &self.capabilities(target),
            MessageKind::PreNextToolUse,
            None,
        )
    }

    /// Schedule an immediate intent natively inside the harness for `deliver_at_ms`.
    fn at_a_specific_time(
        &self,
        target: &Target,
        _payload: &MessagePayload,
        _deliver_at_ms: i64,
        _then: &ImmediateIntent,
    ) -> InjectOutcome {
        refuse_from_capabilities(
            &self.capabilities(target),
            MessageKind::AtASpecificTime,
            None,
        )
    }

    /// Validates `message` against [`MessagingHarness::capabilities`] and
    /// dispatches to the matching primitive method.
    fn deliver(&self, target: &Target, message: &OutboundMessage) -> InjectOutcome {
        let caps = self.capabilities(target);
        let kind = message.intent.kind();
        let framing = match &message.intent {
            MessageIntent::Wake { framing } | MessageIntent::QueueNextMessage { framing } => {
                Some(*framing)
            }
            _ => None,
        };
        if let Some(reason) = caps.support_for(kind).refusal_reason(kind, framing) {
            return InjectOutcome::Refused(reason);
        }
        match &message.intent {
            MessageIntent::Wake { framing } => self.wake(target, &message.payload, *framing),
            MessageIntent::QueueNextMessage { framing } => {
                self.queue_next_message(target, &message.payload, *framing)
            }
            MessageIntent::Interrupt => self.interrupt(target, &message.payload),
            MessageIntent::PreNextToolUse {
                tool_matcher,
                action,
            } => self.pre_next_tool_use(target, &message.payload, tool_matcher.as_deref(), *action),
            MessageIntent::AtASpecificTime {
                deliver_at_ms,
                then,
            } => {
                if let Some(reason) = caps
                    .support_for(then.kind())
                    .refusal_reason(then.kind(), then.framing())
                {
                    return InjectOutcome::Refused(reason);
                }
                self.at_a_specific_time(target, &message.payload, *deliver_at_ms, then)
            }
        }
    }
}

fn refuse_from_capabilities(
    caps: &MessagingCapabilities,
    kind: MessageKind,
    framing: Option<FramingPolicy>,
) -> InjectOutcome {
    let reason = caps
        .support_for(kind)
        .refusal_reason(kind, framing)
        .unwrap_or_else(|| format!("{} is not implemented on this runtime", kind.label()));
    InjectOutcome::Refused(reason)
}

impl<T: MessagingHarness + ?Sized> MessagingHarness for Arc<T> {
    fn runtime_id(&self) -> &'static str {
        (**self).runtime_id()
    }

    fn matches(&self, target: &Target) -> bool {
        (**self).matches(target)
    }

    fn capabilities(&self, target: &Target) -> MessagingCapabilities {
        (**self).capabilities(target)
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        (**self).wake(target, payload, framing)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        (**self).queue_next_message(target, payload, framing)
    }

    fn interrupt(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        (**self).interrupt(target, payload)
    }

    fn pre_next_tool_use(
        &self,
        target: &Target,
        payload: &MessagePayload,
        tool_matcher: Option<&str>,
        action: PreToolAction,
    ) -> InjectOutcome {
        (**self).pre_next_tool_use(target, payload, tool_matcher, action)
    }

    fn at_a_specific_time(
        &self,
        target: &Target,
        payload: &MessagePayload,
        deliver_at_ms: i64,
        then: &ImmediateIntent,
    ) -> InjectOutcome {
        (**self).at_a_specific_time(target, payload, deliver_at_ms, then)
    }

    fn deliver(&self, target: &Target, message: &OutboundMessage) -> InjectOutcome {
        (**self).deliver(target, message)
    }
}

type Selector = Arc<dyn Fn(&Target, Option<&MessagePayload>) -> Option<&'static str> + Send + Sync>;

/// Ordered registry of [`MessagingHarness`] runtimes with optional daemon-backed
/// scheduling for [`MessageKind::AtASpecificTime`].
///
/// Built-in runtime catalogs resolve a scoped target exactly once. Ordered
/// first-match dispatch remains available for standalone transports.
#[derive(Clone, Default)]
pub struct MessagingRegistry {
    harnesses: Vec<(
        Option<crate::relay::sessions::SessionPartition>,
        Arc<dyn MessagingHarness>,
    )>,
    selectors: std::collections::HashMap<crate::relay::sessions::SessionPartition, Selector>,
    scheduler: Option<Arc<dyn MessageScheduler>>,
}

impl MessagingRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_harness(mut self, harness: impl MessagingHarness + 'static) -> Self {
        self.harnesses.push((None, Arc::new(harness)));
        self
    }

    // A provider with multiple runtimes classifies once per delivery. A failed
    // or ambiguous selection must never fall through to another transport.
    pub(crate) fn select_partition(
        mut self,
        partition: crate::relay::sessions::SessionPartition,
        select: impl Fn(&Target, Option<&MessagePayload>) -> Option<&'static str>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        for (scope, _) in &mut self.harnesses {
            *scope = Some(partition);
        }
        self.selectors.insert(partition, Arc::new(select));
        self
    }

    pub(crate) fn extend_partition(
        &mut self,
        partition: crate::relay::sessions::SessionPartition,
        routes: Self,
    ) {
        if let Some(select) = routes.selectors.get(&partition) {
            self.selectors.insert(partition, select.clone());
        }
        self.harnesses.extend(
            routes
                .harnesses
                .into_iter()
                .map(|(_, route)| (Some(partition), route)),
        );
    }

    pub fn with_scheduler(mut self, scheduler: impl MessageScheduler + 'static) -> Self {
        self.scheduler = Some(Arc::new(scheduler));
        self
    }

    pub fn harnesses(&self) -> impl Iterator<Item = &dyn MessagingHarness> {
        self.harnesses.iter().map(|(_, harness)| harness.as_ref())
    }

    pub fn get(&self, runtime_id: &str) -> Option<&dyn MessagingHarness> {
        self.harnesses()
            .find(|harness| harness.runtime_id() == runtime_id)
    }

    pub fn harness_for(&self, target: &Target) -> Option<&dyn MessagingHarness> {
        self.resolve(target, None)
    }

    fn resolve(
        &self,
        target: &Target,
        payload: Option<&MessagePayload>,
    ) -> Option<&dyn MessagingHarness> {
        let partition = crate::relay::sessions::SessionPartition::for_target(target);
        if let Some(select) = self.selectors.get(&partition) {
            let id = select(target, payload)?;
            return self
                .harnesses
                .iter()
                .find(|(scope, h)| *scope == Some(partition) && h.runtime_id() == id)
                .map(|(_, h)| h.as_ref());
        }
        self.harnesses
            .iter()
            .find(|(scope, harness)| {
                scope.is_none_or(|p| p.contains(target)) && harness.matches(target)
            })
            .map(|(_, h)| h.as_ref())
    }

    /// Capabilities for `target`, reflecting the registry's daemon scheduler
    /// when attached.
    pub fn capabilities(&self, target: &Target) -> Option<MessagingCapabilities> {
        let caps = self.harness_for(target)?.capabilities(target);
        Some(match &self.scheduler {
            Some(scheduler) => caps.with_daemon_scheduler(scheduler.mechanism()),
            None => caps,
        })
    }

    /// Routes `message` to the first matching harness, falling back to the
    /// daemon [`MessageScheduler`] for [`MessageIntent::AtASpecificTime`] when
    /// the harness has no native scheduler.
    pub fn deliver(&self, target: &Target, message: &OutboundMessage) -> InjectOutcome {
        let Some(harness) = self.resolve(target, Some(&message.payload)) else {
            return InjectOutcome::Refused(format!(
                "no messaging harness matches session kind {}",
                target.kind.as_str()
            ));
        };
        if let MessageIntent::AtASpecificTime {
            deliver_at_ms,
            then,
        } = &message.intent
        {
            let caps = harness.capabilities(target);
            if let Some(reason) = caps
                .support_for(then.kind())
                .refusal_reason(then.kind(), then.framing())
            {
                return InjectOutcome::Refused(reason);
            }
            if caps.at_a_specific_time.is_supported() {
                return harness.at_a_specific_time(target, &message.payload, *deliver_at_ms, then);
            }
            if let Some(scheduler) = &self.scheduler {
                return scheduler.schedule(target, &message.payload, *deliver_at_ms, then);
            }
        }
        harness.deliver(target, message)
    }
}

#[cfg(test)]
mod tests;
