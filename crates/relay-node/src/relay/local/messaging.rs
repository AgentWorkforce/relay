//! Per-runtime [`MessagingHarness`] implementations for every harness
//! [`LocalInjector`] delivers to, unified behind [`MessagingRegistry`].

use super::LocalInjector;
use crate::relay::harness::messaging::{
    FramingPolicy, MessageIntent, MessagePayload, MessagingRegistry, OutboundMessage,
};
use crate::relay::inject::InjectOutcome;
use crate::relay::store::{SessionKind, Target};

mod claude;
mod managed;
mod sessions;
#[cfg(test)]
mod tests;

impl LocalInjector {
    /// Builds the ordered [`MessagingRegistry`] covering every supported
    /// runtime on this computer.
    ///
    /// More specific runtimes (`claude-spawned`, `claude-desktop-local`) are
    /// registered ahead of broader fallbacks (`claude-terminal`).
    pub fn messaging(&self) -> MessagingRegistry {
        MessagingRegistry::new()
            .with_harness(claude::ClaudeSpawnedHarness::new(self.clone()))
            .with_harness(claude::ClaudeDesktopLocalHarness::new(self.clone()))
            .with_harness(claude::ClaudeTerminalHarness::new(self.clone()))
            .with_harness(claude::ClaudeCloudHarness::new(self.clone()))
            .with_harness(sessions::CodexHarness::new(self.clone()))
            .with_harness(sessions::DevinHarness::new(self.clone()))
            .with_harness(sessions::CursorCliHarness::new(self.clone()))
            .with_harness(sessions::DroidHarness::new(self.clone()))
            .with_harness(sessions::CopilotHarness::new(self.clone()))
            .with_harness(sessions::AntigravityHarness::new(self.clone()))
            .with_harness(sessions::PiExtensionHarness::new(
                SessionKind::Pi,
                self.clone(),
            ))
            .with_harness(sessions::PiExtensionHarness::new(
                SessionKind::Omp,
                self.clone(),
            ))
            .with_harness(managed::GrokHarness::new(self.clone()))
            .with_harness(managed::GrokOpenHarness::new(self.clone()))
            .with_harness(managed::OpenCodeHarness::new(self.clone()))
            .with_harness(managed::OpenCodeOpenHarness::new(self.clone()))
            .with_harness(managed::MuseOpenHarness::new(self.clone()))
            .with_harness(managed::OpenClawHarness::new(self.clone()))
            .with_harness(managed::HermesHarness::new(self.clone()))
    }

    /// Delivers `payload` through [`Self::messaging`] with a `Wake` intent
    /// (`FramingPolicy::PreferNonPeer`), the default behavior for `Injector`.
    pub(super) fn deliver_via_messaging(
        &self,
        target: &Target,
        payload: MessagePayload,
    ) -> InjectOutcome {
        let message = OutboundMessage {
            payload,
            intent: MessageIntent::Wake {
                framing: FramingPolicy::PreferNonPeer,
            },
        };
        self.messaging().deliver(target, &message)
    }
}
