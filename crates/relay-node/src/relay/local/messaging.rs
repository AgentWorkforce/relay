//! Per-runtime [`MessagingHarness`](crate::relay::harness::messaging::MessagingHarness) implementations for every harness
//! [`LocalInjector`] delivers to, unified behind [`MessagingRegistry`].

use super::LocalInjector;
use crate::relay::harness::messaging::{
    FramingPolicy, MessageIntent, MessagePayload, MessagingRegistry, OutboundMessage,
};
use crate::relay::inject::InjectOutcome;
use crate::relay::store::Target;
use std::sync::Arc;

pub(crate) mod claude;
pub(super) mod managed;
pub(crate) mod sessions;
#[cfg(test)]
mod tests;

use crate::relay::harness::sessions as facets;
use crate::relay::sessions::SessionPartition;

impl LocalInjector {
    pub(crate) fn runtime_context(
        &self,
    ) -> (
        &super::LocalConfig,
        &dyn crate::relay::process::ProcessTable,
    ) {
        (&self.config, &*self.table)
    }

    /// Builds the ordered [`MessagingRegistry`] covering every supported
    /// runtime on this computer, sharing a single `Arc<LocalInjector>` across
    /// all runtimes so `LocalConfig` is never cloned per harness.
    ///
    /// The provider selects the transport using current runtime evidence.
    pub fn messaging(&self) -> MessagingRegistry {
        facets::messaging(Arc::new(self.clone()))
    }

    /// Delivers `payload` through the single [`MessagingHarness`](crate::relay::harness::messaging::MessagingHarness) matching
    /// `target`, avoiding building unrelated harnesses on every send.
    ///
    /// Native payloads request `FramingPolicy::PreferNonPeer`: runtimes with a
    /// native channel (like `claude-spawned`) honor `payload.is_native()` and
    /// write only to their native channel, while `PeerFramed` runtimes (like
    /// interactive `claude-terminal` or `muse-open`) still accept owner DMs.
    /// Ordinary `Injector` deliveries use `FramingPolicy::Any` so peer-framed
    /// consent rules (such as Claude's cross-session inbox) are preserved.
    pub(super) fn deliver_via_messaging(
        &self,
        target: &Target,
        payload: MessagePayload,
    ) -> InjectOutcome {
        let framing = if payload.is_native() {
            FramingPolicy::PreferNonPeer
        } else {
            FramingPolicy::Any
        };
        let message = OutboundMessage {
            payload,
            intent: MessageIntent::Wake { framing },
        };
        let Some(provider) = facets::facet(SessionPartition::for_target(target)) else {
            return InjectOutcome::Refused("No messaging adapter for this target.".into());
        };
        provider
            .messaging(Arc::new(self.clone()))
            .deliver(target, &message)
    }
}
