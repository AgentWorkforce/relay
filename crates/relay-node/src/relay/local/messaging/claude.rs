//! Claude Code messaging runtimes:
//! - `claude-spawned`: daemon-owned headless `stream-json` sessions
//! - `claude-desktop-local`: app-hosted local `stream-json` sessions (Claude Desktop,
//!   Conductor, Paseo, T3 Code)
//! - `claude-terminal`: interactive terminal sessions
//! - `claude-cloud`: Anthropic-hosted cloud / remote folder sessions

use super::super::LocalInjector;
use crate::relay::claude;
use crate::relay::harness::claude as claude_harness;
use crate::relay::harness::messaging::{
    DeliverySupport, FramingPolicy, MessagePayload, MessagingCapabilities, MessagingHarness,
};
use crate::relay::inject::InjectOutcome;
use crate::relay::store::{SessionKind, Target};
use std::path::Path;
use std::sync::Arc;

const NO_SCHEDULER: &str = "scheduled delivery requires a daemon MessageScheduler";

/// Sends to a local Claude Code terminal/app session via its peer inbox socket,
/// applying the compact pointer when enabled and direct delivery is on.
fn send_peer_inbox(
    injector: &LocalInjector,
    target: &Target,
    payload: &MessagePayload,
) -> InjectOutcome {
    let text = injector
        .terminal_pointer(target, &payload.id, &payload.text, true)
        .unwrap_or_else(|| payload.text.clone());
    claude::send_to_terminal(
        &injector.config.claude,
        &*injector.table,
        &target.id,
        &payload.id,
        &text,
    )
}

fn peer_inbox_capabilities(interrupt_reason: &'static str) -> MessagingCapabilities {
    MessagingCapabilities {
        wake: DeliverySupport::peer_framed("Claude peer inbox socket"),
        queue_next_message: DeliverySupport::peer_framed("Claude peer inbox socket"),
        interrupt: DeliverySupport::unsupported(interrupt_reason),
        pre_next_tool_use: DeliverySupport::unsupported(
            "PreToolUse steering hook is not wired for this runtime yet",
        ),
        at_a_specific_time: DeliverySupport::unsupported(NO_SCHEDULER),
    }
}

/// Daemon-spawned Claude Code (`claude -p --input-format stream-json`).
///
/// Framing selection:
/// - `NonPeerOnly` or `payload.is_native()`: writes only to the `stream-json`
///   stdin FIFO (never falls back to the peer inbox).
/// - `PreferNonPeer`: uses the `stream-json` stdin FIFO whenever it has a live
///   reader, falling back to the peer inbox only before any native write when
///   no FIFO reader is available.
/// - `Any`: preserves peer-framed delivery via the session's peer inbox socket
///   (keeping cross-session consent rules for ordinary agent messages).
pub(super) struct ClaudeSpawnedHarness {
    injector: Arc<LocalInjector>,
}

impl ClaudeSpawnedHarness {
    pub(super) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }

    fn spawn_logs(&self) -> Option<&Path> {
        self.injector.config.spawn_logs.as_deref()
    }

    fn deliver_fifo_or_peer(
        &self,
        target: &Target,
        payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        if framing == FramingPolicy::NonPeerOnly || payload.is_native() {
            let Some(logs) = self.spawn_logs() else {
                return InjectOutcome::Refused(
                    "Spawned Claude stdin channel is unavailable.".into(),
                );
            };
            return claude_harness::deliver_native(logs, &target.id, &payload.text, &payload.id);
        }
        if framing == FramingPolicy::PreferNonPeer {
            if let Some(logs) = self
                .spawn_logs()
                .filter(|logs| claude_harness::channel::reading(logs, &target.id))
            {
                // Never fall back to the peer inbox after attempting a native
                // FIFO write, so an in-doubt or turn-waiting native turn cannot
                // double-deliver.
                return claude_harness::deliver_native(
                    logs,
                    &target.id,
                    &payload.text,
                    &payload.id,
                );
            }
        }
        send_peer_inbox(&self.injector, target, payload)
    }
}

impl MessagingHarness for ClaudeSpawnedHarness {
    fn runtime_id(&self) -> &'static str {
        "claude-spawned"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::ClaudeTerminal
            && self
                .spawn_logs()
                .is_some_and(|logs| claude_harness::channel::has_input(logs, &target.id))
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        MessagingCapabilities {
            wake: DeliverySupport::native("stream-json stdin FIFO"),
            queue_next_message: DeliverySupport::native("stream-json stdin FIFO"),
            interrupt: DeliverySupport::unsupported(
                "stream-json interrupt control frame is not wired yet",
            ),
            pre_next_tool_use: DeliverySupport::unsupported(
                "PreToolUse steering hook is not wired for this runtime yet",
            ),
            at_a_specific_time: DeliverySupport::unsupported(NO_SCHEDULER),
        }
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_fifo_or_peer(target, payload, framing)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_fifo_or_peer(target, payload, framing)
    }
}

/// App-hosted local Claude Code chat (Claude Desktop, Conductor, Paseo, T3 Code).
///
/// The host app owns `stream-json` input, so `$.prompt.submit` is unavailable
/// and messages arrive over the local peer inbox socket.
pub(super) struct ClaudeDesktopLocalHarness {
    injector: Arc<LocalInjector>,
}

impl ClaudeDesktopLocalHarness {
    pub(super) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }
}

impl MessagingHarness for ClaudeDesktopLocalHarness {
    fn runtime_id(&self) -> &'static str {
        "claude-desktop-local"
    }

    fn matches(&self, target: &Target) -> bool {
        if target.kind != SessionKind::ClaudeTerminal {
            return false;
        }
        let registry = claude::registry(&self.injector.config.claude, &*self.injector.table);
        let Some(session) = registry
            .sessions
            .iter()
            .find(|session| session.session_id == target.id)
        else {
            return false;
        };
        claude::is_app_hosted_chat(&*self.injector.table, session, &registry)
            || claude::is_conductor_chat(
                &*self.injector.table,
                self.injector.config.uid,
                session,
                &registry.sessions,
            )
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        peer_inbox_capabilities(
            "app-hosted Claude sessions do not expose a local interrupt channel",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        send_peer_inbox(&self.injector, target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        send_peer_inbox(&self.injector, target, payload)
    }
}

/// Interactive terminal Claude Code session (fallback for `SessionKind::ClaudeTerminal`).
pub(super) struct ClaudeTerminalHarness {
    injector: Arc<LocalInjector>,
}

impl ClaudeTerminalHarness {
    pub(super) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }
}

impl MessagingHarness for ClaudeTerminalHarness {
    fn runtime_id(&self) -> &'static str {
        "claude-terminal"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::ClaudeTerminal
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        peer_inbox_capabilities(
            "interactive terminal Claude sessions have no direct interrupt route",
        )
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        send_peer_inbox(&self.injector, target, payload)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        send_peer_inbox(&self.injector, target, payload)
    }
}

/// Anthropic-hosted Claude Desktop cloud / `claude.ai/code` session.
pub(super) struct ClaudeCloudHarness {
    injector: Arc<LocalInjector>,
}

impl ClaudeCloudHarness {
    pub(super) fn new(injector: Arc<LocalInjector>) -> Self {
        Self { injector }
    }
    fn deliver_cloud(&self, target: &Target, text: &str) -> InjectOutcome {
        self.injector
            .config
            .sources
            .remote
            .send(&self.injector.config, target, text)
            .unwrap_or_else(|| {
                claude::send_to_cloud(
                    &self.injector.config.claude,
                    &self.injector.claude,
                    &target.id,
                    text,
                )
            })
    }
}

impl MessagingHarness for ClaudeCloudHarness {
    fn runtime_id(&self) -> &'static str {
        "claude-cloud"
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == SessionKind::ClaudeCloud
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        MessagingCapabilities {
            wake: DeliverySupport::native("claude --print --cloud"),
            queue_next_message: DeliverySupport::native("claude --print --cloud"),
            interrupt: DeliverySupport::unsupported(
                "Claude cloud sessions have no local control plane",
            ),
            pre_next_tool_use: DeliverySupport::unsupported(
                "Claude cloud sessions run no local hooks",
            ),
            at_a_specific_time: DeliverySupport::unsupported(NO_SCHEDULER),
        }
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_cloud(target, &payload.text)
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        _framing: FramingPolicy,
    ) -> InjectOutcome {
        self.deliver_cloud(target, &payload.text)
    }
}
