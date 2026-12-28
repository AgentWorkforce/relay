//! Per-runtime [`MessagingHarness`] implementations for every harness
//! [`LocalInjector`] delivers to, unified behind [`MessagingRegistry`].

use super::LocalInjector;
use crate::relay::harness::messaging::{
    FramingPolicy, MessageIntent, MessagePayload, MessagingHarness, MessagingRegistry,
    OutboundMessage,
};
use crate::relay::harness::t3::ui::UiMessaging;
use crate::relay::inject::InjectOutcome;
use crate::relay::store::{SessionKind, Target};
use std::sync::Arc;

mod claude;
mod managed;
mod sessions;
#[cfg(test)]
mod tests;

impl LocalInjector {
    /// Builds the ordered [`MessagingRegistry`] covering every supported
    /// runtime on this computer, sharing a single `Arc<LocalInjector>` across
    /// all runtimes so `LocalConfig` is never cloned per harness.
    ///
    /// More specific runtimes (`claude-spawned`, `claude-desktop-local`) are
    /// registered ahead of broader fallbacks (`claude-terminal`).
    pub fn messaging(&self) -> MessagingRegistry {
        let shared = Arc::new(self.clone());
        let registry = MessagingRegistry::new()
            .with_harness(claude::ClaudeSpawnedHarness::new(shared.clone()))
            .with_harness(claude::ClaudeDesktopLocalHarness::new(shared.clone()))
            .with_harness(claude::ClaudeTerminalHarness::new(shared.clone()))
            .with_harness(claude::ClaudeCloudHarness::new(shared.clone()))
            .with_harness(sessions::CodexHarness::new(shared.clone()))
            .with_harness(sessions::DevinHarness::new(shared.clone()))
            .with_harness(sessions::CursorCliHarness::new(shared.clone()))
            .with_harness(sessions::DroidHarness::new(shared.clone()))
            .with_harness(sessions::CopilotHarness::new(shared.clone()))
            .with_harness(sessions::AntigravityHarness::new(shared.clone()))
            .with_harness(sessions::PiExtensionHarness::new(
                SessionKind::Pi,
                shared.clone(),
            ))
            .with_harness(sessions::PiExtensionHarness::new(
                SessionKind::Omp,
                shared.clone(),
            ))
            .with_harness(managed::GrokHarness::new(shared.clone()))
            .with_harness(managed::GrokOpenHarness::new(shared.clone()))
            .with_harness(managed::OpenCodeHarness::new(shared.clone()))
            .with_harness(managed::OpenCodeOpenHarness::new(shared.clone()))
            .with_harness(managed::MuseOpenHarness::new(shared.clone()))
            .with_harness(managed::OpenClawHarness::new(shared.clone()))
            .with_harness(managed::HermesHarness::new(shared));
        match &self.t3 {
            Some(t3) => registry.with_harness(UiMessaging(t3.clone())),
            None => registry,
        }
    }

    /// Delivers `payload` through the single [`MessagingHarness`] matching
    /// `target`, avoiding building all 19 harnesses on every send.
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
        let shared = Arc::new(self.clone());
        match target.kind {
            SessionKind::ClaudeTerminal => {
                if let Some(t3) = &self.t3 {
                    if crate::relay::claude::terminal_session(
                        &self.config.claude,
                        &*self.table,
                        &target.id,
                    )
                    .is_some_and(|session| t3.claims_ui_process(&*self.table, session.pid))
                    {
                        return InjectOutcome::Refused(
                            "This Claude chat receives Relay messages through its T3 Code thread."
                                .into(),
                        );
                    }
                }
                let spawned = claude::ClaudeSpawnedHarness::new(shared.clone());
                if spawned.matches(target) {
                    return spawned.deliver(target, &message);
                }
                let desktop = claude::ClaudeDesktopLocalHarness::new(shared.clone());
                if desktop.matches(target) {
                    return desktop.deliver(target, &message);
                }
                claude::ClaudeTerminalHarness::new(shared).deliver(target, &message)
            }
            SessionKind::ClaudeCloud => {
                claude::ClaudeCloudHarness::new(shared).deliver(target, &message)
            }
            SessionKind::Codex => sessions::CodexHarness::new(shared).deliver(target, &message),
            SessionKind::Devin => sessions::DevinHarness::new(shared).deliver(target, &message),
            SessionKind::CursorCli => {
                sessions::CursorCliHarness::new(shared).deliver(target, &message)
            }
            SessionKind::Droid => sessions::DroidHarness::new(shared).deliver(target, &message),
            SessionKind::Copilot => sessions::CopilotHarness::new(shared).deliver(target, &message),
            SessionKind::Antigravity => {
                sessions::AntigravityHarness::new(shared).deliver(target, &message)
            }
            kind @ (SessionKind::Pi | SessionKind::Omp) => {
                sessions::PiExtensionHarness::new(kind, shared).deliver(target, &message)
            }
            SessionKind::Grok => managed::GrokHarness::new(shared).deliver(target, &message),
            SessionKind::GrokOpen => {
                managed::GrokOpenHarness::new(shared).deliver(target, &message)
            }
            SessionKind::OpenCode => {
                managed::OpenCodeHarness::new(shared).deliver(target, &message)
            }
            SessionKind::OpenCodeOpen => {
                managed::OpenCodeOpenHarness::new(shared).deliver(target, &message)
            }
            SessionKind::MuseOpen => {
                managed::MuseOpenHarness::new(shared).deliver(target, &message)
            }
            SessionKind::OpenClaw => {
                managed::OpenClawHarness::new(shared).deliver(target, &message)
            }
            SessionKind::Hermes => managed::HermesHarness::new(shared).deliver(target, &message),
            SessionKind::T3 => match &self.t3 {
                Some(t3) => UiMessaging(t3.clone()).deliver(target, &message),
                None => InjectOutcome::Refused("T3 Code delivery is disabled.".into()),
            },
        }
    }
}
