use super::*;
use crate::relay::codex::router::{CodexRouter, SystemCodexRoutes};
use crate::relay::codex::CodexConfig;
use crate::relay::harness::messaging::{
    DeliverySupport, ImmediateIntent, MessageKind, PreToolAction,
};
use crate::relay::inject::{DeliveryRoute, Injector};
use crate::relay::local::LocalConfig;
use crate::relay::outbound::ServingPath;
use crate::relay::process::{FakeProcess, FakeProcesses};
use crate::relay::store::{Registration, SessionKind, Target};
use serde_json::json;
use std::sync::Arc;

fn test_injector(home: &std::path::Path, table: Arc<FakeProcesses>) -> LocalInjector {
    let config = LocalConfig::from_env(&|_| None, home);
    let routes = Arc::new(SystemCodexRoutes::new(
        CodexConfig::from_env(&|_| None, home),
        table.clone(),
        config.uid,
    ));
    LocalInjector::new(
        config,
        table,
        CodexRouter::new(routes),
        ServingPath::default(),
    )
}

fn registration(kind: SessionKind, id: &str) -> Registration {
    serde_json::from_value(json!({
        "name": "agent",
        "agentID": "agent-1",
        "target": {"kind": kind, "id": id},
        "title": "session",
        "baseURL": "https://example.test",
        "registeredAt": "2026-11-28T00:00:00Z"
    }))
    .unwrap()
}

#[test]
fn registry_covers_every_session_kind_with_expected_runtime_order() {
    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(FakeProcesses::default());
    let injector = test_injector(home.path(), table);
    let registry = injector.messaging();

    let runtime_ids: Vec<&str> = registry
        .harnesses()
        .map(crate::relay::harness::messaging::MessagingHarness::runtime_id)
        .collect();
    assert_eq!(
        runtime_ids,
        vec![
            "claude-spawned",
            "claude-desktop-local",
            "claude-terminal",
            "claude-cloud",
            "codex",
            "devin",
            "cursor-cli",
            "droid",
            "copilot",
            "antigravity",
            "pi",
            "omp",
            "grok",
            "grok-open",
            "opencode",
            "opencode-open",
            "muse-open",
            "openclaw",
            "hermes",
        ]
    );

    // Every SessionKind resolves to a matching MessagingHarness and reports capabilities.
    for kind in [
        SessionKind::ClaudeTerminal,
        SessionKind::ClaudeCloud,
        SessionKind::Codex,
        SessionKind::Devin,
        SessionKind::CursorCli,
        SessionKind::Droid,
        SessionKind::Copilot,
        SessionKind::Antigravity,
        SessionKind::Pi,
        SessionKind::Omp,
        SessionKind::Grok,
        SessionKind::GrokOpen,
        SessionKind::OpenCode,
        SessionKind::OpenCodeOpen,
        SessionKind::MuseOpen,
        SessionKind::OpenClaw,
        SessionKind::Hermes,
    ] {
        let target = Target::new(kind, "11111111-1111-4111-8111-111111111111");
        assert!(
            registry.harness_for(&target).is_some(),
            "missing messaging harness for {}",
            kind.as_str()
        );
        let caps = registry.capabilities(&target).unwrap();
        assert!(
            caps.wake.is_supported(),
            "{} should advertise wake support",
            kind.as_str()
        );
        assert!(
            caps.queue_next_message.is_supported(),
            "{} should advertise queue_next_message support",
            kind.as_str()
        );
    }
}

#[test]
fn claude_runtime_selection_distinguishes_desktop_local_and_terminal() {
    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(FakeProcesses::default());
    let mut injector = test_injector(home.path(), table.clone());
    let session_id = "22222222-2222-4222-8222-222222222222";
    let target = Target::new(SessionKind::ClaudeTerminal, session_id);

    // Default terminal session matches `claude-terminal` with peer-framed wake.
    assert_eq!(
        injector
            .messaging()
            .harness_for(&target)
            .map(|h| h.runtime_id()),
        Some("claude-terminal")
    );
    let term_caps = injector.messaging().capabilities(&target).unwrap();
    assert!(matches!(term_caps.wake, DeliverySupport::PeerFramed { .. }));
    assert!(matches!(
        injector.messaging().deliver(
            &target,
            &OutboundMessage {
                payload: MessagePayload::new("m1", "hi"),
                intent: MessageIntent::Wake {
                    framing: FramingPolicy::NonPeerOnly,
                },
            }
        ),
        InjectOutcome::Refused(reason) if reason.contains("peer-framed")
    ));

    // When a Claude Desktop app hosts the local process, `claude-desktop-local` wins.
    let sessions_dir = injector.config.claude.registry();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::write(
        sessions_dir.join("501.json"),
        json!({
            "sessionId": session_id,
            "pid": 501,
            "messagingSocketPath": home.path().join("claude.sock"),
            "peerProtocol": 1,
            "kind": "interactive",
            "entrypoint": "claude-desktop",
            "cwd": home.path()
        })
        .to_string(),
    )
    .unwrap();
    table.insert(
        500,
        FakeProcess {
            uid: injector.config.uid,
            parent: 1,
            executable: Some("/Applications/Claude.app/Contents/MacOS/Claude".into()),
            ..Default::default()
        },
    );
    table.insert(
        501,
        FakeProcess {
            uid: injector.config.uid,
            parent: 500,
            arguments: vec![
                "claude".into(),
                "--input-format".into(),
                "stream-json".into(),
            ],
            ..Default::default()
        },
    );
    assert_eq!(
        injector
            .messaging()
            .harness_for(&target)
            .map(|h| h.runtime_id()),
        Some("claude-desktop-local")
    );

    // When a daemon-owned spawn FIFO exists, `claude-spawned` takes highest priority
    // and advertises native non-peer wake/queue.
    #[cfg(unix)]
    {
        let logs = home.path().join("spawned-agents");
        std::fs::create_dir_all(&logs).unwrap();
        let fifo = crate::relay::harness::claude::channel::input_path(&logs, session_id);
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        injector.config.spawn_logs = Some(logs);

        let registry = injector.messaging();
        assert_eq!(
            registry.harness_for(&target).map(|h| h.runtime_id()),
            Some("claude-spawned")
        );
        let spawned_caps = registry.capabilities(&target).unwrap();
        assert!(spawned_caps.wake.is_non_peer());
        assert!(spawned_caps.queue_next_message.is_non_peer());

        // NonPeerOnly wake routes to the native FIFO path (returns Waiting when no reader).
        assert_eq!(
            registry.deliver(
                &target,
                &OutboundMessage {
                    payload: MessagePayload::new("m2", "native ping"),
                    intent: MessageIntent::Wake {
                        framing: FramingPolicy::NonPeerOnly,
                    },
                }
            ),
            InjectOutcome::Waiting("Claude is not running".into())
        );
    }
}

#[test]
fn registration_and_route_bound_harnesses_enforce_authority() {
    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(FakeProcesses::default());
    let injector = test_injector(home.path(), table);

    // Calling `inject` without a registration refuses for every identity-bound harness.
    let expected = [
        (
            SessionKind::GrokOpen,
            "An already-open Grok session takes messages only for its registered agent.",
        ),
        (
            SessionKind::MuseOpen,
            "An open Muse session takes messages only for its registered agent.",
        ),
        (
            SessionKind::OpenCodeOpen,
            "An open OpenCode session takes messages only for its registered agent.",
        ),
        (
            SessionKind::Copilot,
            "A Copilot chat takes messages only through its registered Relay identity.",
        ),
        (
            SessionKind::Antigravity,
            "An Antigravity conversation takes messages only through its registered Relay identity.",
        ),
        (
            SessionKind::Pi,
            "This agent takes messages only through its registered agent.",
        ),
        (
            SessionKind::Omp,
            "This agent takes messages only through its registered agent.",
        ),
        (
            SessionKind::OpenClaw,
            "This agent takes messages only through its registered agent.",
        ),
        (
            SessionKind::Hermes,
            "This agent takes messages only through its registered agent.",
        ),
    ];
    for (kind, expected_reason) in expected {
        let target = Target::new(kind, "33333333-3333-4333-8333-333333333333");
        assert_eq!(
            injector.inject(&target, "m1", "hi"),
            InjectOutcome::Refused(expected_reason.into()),
            "kind {}",
            kind.as_str()
        );
    }

    // Gateway harnesses with a registration + route report Waiting when disabled in settings.
    for (kind, expected_wait) in [
        (
            SessionKind::OpenClaw,
            "OpenClaw is turned off in Agent Relay's settings.",
        ),
        (
            SessionKind::Hermes,
            "Hermes is turned off in Agent Relay's settings.",
        ),
    ] {
        let reg = registration(kind, "agent-main");
        let route = DeliveryRoute {
            delivery_id: "d1",
            message_id: "m1",
            sender: Some("alice"),
            ..Default::default()
        };
        assert_eq!(
            injector.inject_routed(&reg, &route, "hello"),
            InjectOutcome::Waiting(expected_wait.into())
        );
    }

    // Unsupported intents refuse honestly via capabilities.
    let cloud = Target::new(SessionKind::ClaudeCloud, "session_01abc");
    assert_eq!(
        injector.messaging().deliver(
            &cloud,
            &OutboundMessage {
                payload: MessagePayload::new("m1", "stop"),
                intent: MessageIntent::Interrupt,
            }
        ),
        InjectOutcome::Refused("Claude cloud sessions have no local control plane".into())
    );
    assert_eq!(
        injector.messaging().deliver(
            &cloud,
            &OutboundMessage {
                payload: MessagePayload::new("m2", "steer"),
                intent: MessageIntent::PreNextToolUse {
                    tool_matcher: Some("Bash".into()),
                    action: PreToolAction::InjectContext,
                },
            }
        ),
        InjectOutcome::Refused("Claude cloud sessions run no local hooks".into())
    );
    assert!(matches!(
        injector.messaging().deliver(
            &cloud,
            &OutboundMessage {
                payload: MessagePayload::new("m3", "later"),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 1_800_000_000_000,
                    then: ImmediateIntent::Wake {
                        framing: FramingPolicy::NonPeerOnly,
                    },
                },
            }
        ),
        InjectOutcome::Refused(reason) if reason.contains("MessageScheduler")
    ));
    assert_eq!(
        injector
            .messaging()
            .capabilities(&cloud)
            .unwrap()
            .support_for(MessageKind::Wake),
        &DeliverySupport::native("claude --print --cloud")
    );
}
