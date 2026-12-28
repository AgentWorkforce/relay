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

fn wake_msg(id: &str, text: &str, framing: FramingPolicy) -> OutboundMessage {
    OutboundMessage {
        payload: MessagePayload::new(id, text),
        intent: MessageIntent::Wake { framing },
    }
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
            "codex-spawned",
            "codex-desktop",
            "codex-terminal",
            "codex",
            "devin",
            "cursor-cli",
            "droid",
            "copilot",
            "antigravity",
            "aside",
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
    // Hook-only runtimes whose shared inbox drains on PostToolUse mid-turn honestly
    // report `queue_next_message` as unsupported until stop-only queueing is wired.
    for kind in [
        SessionKind::ClaudeTerminal,
        SessionKind::ClaudeCloud,
        SessionKind::Codex,
        SessionKind::Devin,
        SessionKind::CursorCli,
        SessionKind::Droid,
        SessionKind::Copilot,
        SessionKind::Antigravity,
        SessionKind::Aside,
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
        let expects_queue = !matches!(
            kind,
            SessionKind::Devin
                | SessionKind::CursorCli
                | SessionKind::Copilot
                | SessionKind::Antigravity
        );
        assert_eq!(
            caps.queue_next_message.is_supported(),
            expects_queue,
            "unexpected queue_next_message support for {}",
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

    // A second legacy row can survive PID reuse. It must not turn an
    // otherwise routable message into a permanent refusal.
    table.insert(
        502,
        FakeProcess {
            uid: injector.config.uid,
            ..Default::default()
        },
    );
    std::fs::write(sessions_dir.join("502.json"), json!({
        "sessionId":session_id, "pid":502, "messagingSocketPath":home.path().join("old.sock"), "peerProtocol":1
    }).to_string()).unwrap();
    assert!(injector.messaging().harness_for(&target).is_some());

    // When a daemon-owned spawn FIFO exists, `claude-spawned` takes highest priority
    // and advertises native non-peer wake/queue.
    #[cfg(unix)]
    {
        let logs = home.path().join("spawned-agents");
        std::fs::create_dir_all(&logs).unwrap();
        let fifo = crate::relay::harness::claude::channel::input_path(&logs, session_id);
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        Arc::make_mut(&mut injector.config).spawn_logs = Some(logs);

        let registry = injector.messaging();
        assert_eq!(
            registry.harness_for(&target).map(|h| h.runtime_id()),
            Some("claude-spawned")
        );
        let spawned_caps = registry.capabilities(&target).unwrap();
        assert!(spawned_caps.wake.is_non_peer());
        assert!(spawned_caps.queue_next_message.is_non_peer());

        // NonPeerOnly wake routes strictly to the native FIFO path (Waiting when no reader).
        assert_eq!(
            registry.deliver(
                &target,
                &wake_msg("m2", "native ping", FramingPolicy::NonPeerOnly)
            ),
            InjectOutcome::Waiting("Claude is not running".into())
        );

        // PreferNonPeer falls back to the peer inbox when no FIFO reader is attached.
        let peer_inbox_retry =
            InjectOutcome::Retry("could not read that Claude Code session's inbox key".into());
        assert_eq!(
            registry.deliver(
                &target,
                &wake_msg("m3", "prefer native", FramingPolicy::PreferNonPeer)
            ),
            peer_inbox_retry
        );

        // With a live FIFO reader, PreferNonPeer stays on the native stream-json FIFO
        // (waiting for idle without falling back to the peer inbox, then writing natively).
        use std::io::Read;
        use std::os::unix::fs::OpenOptionsExt;
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        assert_eq!(
            registry.deliver(
                &target,
                &wake_msg("m4a", "wait for idle", FramingPolicy::PreferNonPeer)
            ),
            InjectOutcome::WaitingForTurn("Claude is finishing its current turn".into())
        );
        let log_path = crate::relay::harness::claude::channel::log_path(
            injector.config.spawn_logs.as_deref().unwrap(),
            session_id,
        );
        std::fs::write(&log_path, "{\"type\":\"result\"}\n").unwrap();
        assert_eq!(
            registry.deliver(
                &target,
                &wake_msg("m4", "native over fifo", FramingPolicy::PreferNonPeer)
            ),
            InjectOutcome::Delivered
        );
        let mut written = String::new();
        let _ = reader.read_to_string(&mut written);
        assert!(
            written.contains("native over fifo"),
            "expected PreferNonPeer to write to stream-json FIFO, got: {written:?}"
        );

        // FramingPolicy::Any (non-native payload) keeps peer inbox delivery even with a live FIFO.
        assert_eq!(
            registry.deliver(
                &target,
                &wake_msg("m5", "peer agent msg", FramingPolicy::Any)
            ),
            peer_inbox_retry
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

#[test]
fn mid_turn_hook_runtimes_refuse_queue_next_message() {
    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(FakeProcesses::default());
    let injector = test_injector(home.path(), table);
    let registry = injector.messaging();

    for kind in [
        SessionKind::Devin,
        SessionKind::CursorCli,
        SessionKind::Copilot,
        SessionKind::Antigravity,
    ] {
        let target = Target::new(kind, "44444444-4444-4444-8444-444444444444");
        let outcome = registry.deliver(
            &target,
            &OutboundMessage {
                payload: MessagePayload::new("m1", "after this turn"),
                intent: MessageIntent::QueueNextMessage {
                    framing: FramingPolicy::Any,
                },
            },
        );
        assert!(
            matches!(outcome, InjectOutcome::Refused(ref reason) if reason.contains("mid-turn")),
            "{} should refuse queue_next_message while shared inbox drains mid-turn, got {:?}",
            kind.as_str(),
            outcome
        );
    }
}

#[test]
fn native_owner_route_still_reaches_peer_framed_claude_terminal() {
    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(FakeProcesses::default());
    let injector = test_injector(home.path(), table);
    let reg = registration(
        SessionKind::ClaudeTerminal,
        "55555555-5555-4555-8555-555555555555",
    );
    let route = DeliveryRoute {
        delivery_id: "d1",
        message_id: "m1",
        native: true,
        ..Default::default()
    };
    assert_eq!(
        injector.inject_routed(&reg, &route, "owner dm"),
        InjectOutcome::Waiting("that Claude Code session is not running".into())
    );
}

#[test]
fn codex_harness_routes_fleet_targets_through_fleet_router() {
    use super::super::{FleetCodexBinding, FleetCodexRouter};

    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(FakeProcesses::default());
    let injector = test_injector(home.path(), table.clone());
    let target = Target::new(SessionKind::Codex, "66666666-6666-4666-8666-666666666666");

    injector.fleet_codex.lock().unwrap().insert(
        target.key(),
        FleetCodexRouter {
            binding: FleetCodexBinding {
                worker_name: "fleet-codex".into(),
                pid: 777,
                start: 77,
                config: injector.config.codex.clone(),
            },
            router: injector.codex.clone(),
        },
    );
    table.insert(
        777,
        FakeProcess {
            uid: injector.config.uid,
            start: 77,
            ..Default::default()
        },
    );
    assert_eq!(
        injector.inject(&target, "m1", "wake fleet"),
        InjectOutcome::Waiting("The fleet worker registration is temporarily unavailable.".into())
    );
    assert_eq!(
        injector.messaging().deliver(
            &target,
            &OutboundMessage {
                payload: MessagePayload::new("m2", "queue fleet"),
                intent: MessageIntent::QueueNextMessage {
                    framing: FramingPolicy::Any,
                },
            }
        ),
        InjectOutcome::Waiting("The fleet worker registration is temporarily unavailable.".into())
    );
}

#[test]
fn codex_runtime_follows_the_verified_owner_and_refuses_foreign_context() {
    use crate::relay::codex::processes::tests::{
        codex_process, process, trusted_table, writer, OTHER, SESSION,
    };
    let home = tempfile::tempdir().unwrap();
    let lock = |id: &str| writer(&home.path().join(".codex"), id);
    let table = Arc::new(trusted_table());
    let injector = test_injector(home.path(), table.clone());
    let uid = injector.config.uid;
    let routes = injector.messaging();
    let t = Target::new(SessionKind::Codex, SESSION);
    let route = || routes.harness_for(&t).unwrap().runtime_id();
    assert_eq!(route(), "codex");
    table.insert(
        501,
        FakeProcess {
            uid,
            open_files: vec![lock(SESSION)],
            has_terminal: true,
            ..codex_process(5, &["codex"])
        },
    );
    assert_eq!(route(), "codex-terminal");
    let executable = std::path::PathBuf::from("/Applications/Codex.app/Contents/Resources/codex");
    table.trust(executable.clone());
    table.insert(
        500,
        FakeProcess {
            uid,
            executable: Some("/Applications/Codex.app/Contents/MacOS/Codex".into()),
            ..process(1, 2)
        },
    );
    table.insert(
        501,
        FakeProcess {
            uid,
            parent: 500,
            executable: Some(executable),
            open_files: vec![lock(SESSION)],
            ..codex_process(7, &["codex", "app-server"])
        },
    );
    assert_eq!(route(), "codex-desktop");
    let mut msg = wake_msg("id", "hello", FramingPolicy::Any);
    msg.payload = msg
        .payload
        .with_registration(registration(SessionKind::Codex, OTHER), "delivery");
    assert!(matches!(
        routes.deliver(&t, &msg),
        InjectOutcome::Refused(_)
    ));
}

#[test]
fn managed_capabilities_require_the_right_spawn_and_end_at_takeover() {
    use crate::relay::harness::{codex::runtimes, runtime::ApprovalChannel};
    let home = tempfile::tempdir().unwrap();
    let injector = test_injector(home.path(), Arc::new(FakeProcesses::default()));
    let mut r = registration(SessionKind::Codex, "11111111-2222-3333-4444-555555555555");
    assert!(ApprovalChannel::for_spawn(&r).is_none());
    r.spawn = Some(
        serde_json::from_value(json!({
            "harness":"codex","nodeID":"n","nodeName":"node","invocationID":"inv"
        }))
        .unwrap(),
    );
    let route = |reg: &Registration| {
        let payload = MessagePayload::new("id", "text").with_registration(reg.clone(), "delivery");
        runtimes::message_runtime(&injector, &reg.target, Some(&payload))
            .unwrap()
            .id
    };
    assert_eq!(route(&r), "codex-spawned");
    assert_eq!(ApprovalChannel::for_spawn(&r).unwrap().label, "Codex");
    r.spawn.as_mut().unwrap().harness = "claude".into();
    assert!(ApprovalChannel::for_spawn(&r).is_none());
    r.target.kind = SessionKind::ClaudeTerminal;
    assert_eq!(ApprovalChannel::for_spawn(&r).unwrap().label, "Claude");
    r.target.kind = SessionKind::ClaudeCloud;
    assert!(ApprovalChannel::for_spawn(&r).is_none());
    r.target.kind = SessionKind::Codex;
    let spawn = r.spawn.as_mut().unwrap();
    spawn.harness = "codex".into();
    spawn.taken_over_at = Some("2026-11-28T00:00:00Z".into());
    assert_eq!(route(&r), "codex");
    assert!(ApprovalChannel::for_spawn(&r).is_none());
}

#[test]
fn kind_catalogs_route_exact_sessions_without_granting_control_or_inventing_work() {
    use crate::relay::{
        contract::agents::SessionNavigation, harness::runtime, local::LocalSessions,
    };
    use SessionKind::*;
    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(FakeProcesses::default());
    let injector = test_injector(home.path(), table.clone());
    let local = LocalSessions::new((*injector.config).clone(), table);
    let registry = injector.messaging();
    let mut targets = Vec::new();
    for kind in [
        Grok,
        GrokOpen,
        OpenCode,
        OpenCodeOpen,
        MuseOpen,
        Pi,
        Omp,
        Devin,
        Droid,
        CursorCli,
        Copilot,
        Antigravity,
        Aside,
        OpenClaw,
        Hermes,
    ] {
        let target = Target::new(kind, "shared");
        let provider = runtime::catalog(&target).expect("missing built-in runtime catalog");
        let direct = provider.messaging(Arc::new(injector.clone()));
        for routes in [&direct, &registry] {
            let handler = routes.harness_for(&target).unwrap();
            assert_eq!(handler.runtime_id(), kind.as_str());
            assert!(handler.matches(&target));
        }
        assert_eq!(provider.pending(&target), Default::default());
        assert!(provider.channel(&target).is_none());
        assert!(!provider.permission_open(&target, "ticket"));
        assert!(!provider.decide_permission(&target, "ticket", true));
        assert_eq!(
            provider.navigate(&local, &target),
            SessionNavigation::unavailable()
        );
        targets.push(target);
    }
    assert!(facets::work(&local, &targets).is_empty());
}

#[test]
fn shared_discovery_never_allows_a_sibling_or_wrong_session_to_send() {
    use SessionKind::*;
    let home = tempfile::tempdir().unwrap();
    let injector = test_injector(home.path(), Arc::new(FakeProcesses::default()));
    let registry = injector.messaging();
    for (kind, sibling) in [
        (Pi, Omp),
        (Grok, GrokOpen),
        (OpenCode, OpenCodeOpen),
        (OpenClaw, Hermes),
    ] {
        let target = Target::new(kind, "shared");
        for foreign in [
            registration(sibling, "shared"),
            registration(kind, "different"),
        ] {
            let mut msg = wake_msg("id", "hello", FramingPolicy::Any);
            msg.payload = msg.payload.with_registration(foreign, "delivery");
            for outcome in [
                registry.deliver(&target, &msg),
                injector.deliver_via_messaging(&target, msg.payload),
            ] {
                assert!(
                    matches!(outcome, InjectOutcome::Refused(reason) if reason.contains("no messaging harness"))
                );
            }
        }
    }
}
