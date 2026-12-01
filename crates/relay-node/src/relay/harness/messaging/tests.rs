use super::*;
use crate::relay::store::SessionKind;
use std::sync::Mutex;

fn payload(id: &str, text: &str) -> MessagePayload {
    MessagePayload {
        id: id.into(),
        text: text.into(),
    }
}

fn target(kind: SessionKind, id: &str) -> Target {
    Target::new(kind, id)
}

struct RecordingHarness {
    id: &'static str,
    kind: SessionKind,
    session_prefix: &'static str,
    caps: MessagingCapabilities,
    calls: Mutex<Vec<String>>,
}

impl RecordingHarness {
    fn new(
        id: &'static str,
        kind: SessionKind,
        session_prefix: &'static str,
        caps: MessagingCapabilities,
    ) -> Self {
        Self {
            id,
            kind,
            session_prefix,
            caps,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl MessagingHarness for RecordingHarness {
    fn runtime_id(&self) -> &'static str {
        self.id
    }

    fn matches(&self, target: &Target) -> bool {
        target.kind == self.kind && target.id.starts_with(self.session_prefix)
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        self.caps.clone()
    }

    fn wake(
        &self,
        target: &Target,
        payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        self.calls.lock().unwrap().push(format!(
            "wake:{}:{}:{}:{framing:?}",
            target.id, payload.id, payload.text
        ));
        InjectOutcome::Delivered
    }

    fn queue_next_message(
        &self,
        target: &Target,
        payload: &MessagePayload,
        framing: FramingPolicy,
    ) -> InjectOutcome {
        self.calls.lock().unwrap().push(format!(
            "queue:{}:{}:{}:{framing:?}",
            target.id, payload.id, payload.text
        ));
        InjectOutcome::WaitingForTurn("queued".into())
    }

    fn interrupt(&self, target: &Target, payload: &MessagePayload) -> InjectOutcome {
        self.calls.lock().unwrap().push(format!(
            "interrupt:{}:{}:{}",
            target.id, payload.id, payload.text
        ));
        InjectOutcome::Delivered
    }

    fn pre_next_tool_use(
        &self,
        target: &Target,
        payload: &MessagePayload,
        tool_matcher: Option<&str>,
        action: PreToolAction,
    ) -> InjectOutcome {
        self.calls.lock().unwrap().push(format!(
            "pre_tool:{}:{}:{}:{}:{action:?}",
            target.id,
            payload.id,
            payload.text,
            tool_matcher.unwrap_or("*")
        ));
        InjectOutcome::Accepted("staged".into())
    }

    fn at_a_specific_time(
        &self,
        target: &Target,
        payload: &MessagePayload,
        deliver_at_ms: i64,
        then: &ImmediateIntent,
    ) -> InjectOutcome {
        self.calls.lock().unwrap().push(format!(
            "native_schedule:{}:{}:{}:{deliver_at_ms}:{}",
            target.id,
            payload.id,
            payload.text,
            then.kind().label()
        ));
        InjectOutcome::Accepted("scheduled natively".into())
    }
}

/// Minimal harness that relies entirely on default trait method implementations.
struct MinimalHarness {
    caps: MessagingCapabilities,
}

impl MessagingHarness for MinimalHarness {
    fn runtime_id(&self) -> &'static str {
        "minimal"
    }

    fn matches(&self, _target: &Target) -> bool {
        true
    }

    fn capabilities(&self, _target: &Target) -> MessagingCapabilities {
        self.caps.clone()
    }
}

#[derive(Default)]
struct RecordingScheduler {
    custom_mechanism: Option<&'static str>,
    scheduled: Mutex<Vec<String>>,
}

impl RecordingScheduler {
    fn entries(&self) -> Vec<String> {
        self.scheduled.lock().unwrap().clone()
    }
}

impl MessageScheduler for RecordingScheduler {
    fn mechanism(&self) -> &'static str {
        self.custom_mechanism.unwrap_or("daemon timer queue")
    }

    fn schedule(
        &self,
        target: &Target,
        payload: &MessagePayload,
        deliver_at_ms: i64,
        then: &ImmediateIntent,
    ) -> InjectOutcome {
        self.scheduled.lock().unwrap().push(format!(
            "{}:{}:{}:{deliver_at_ms}:{}",
            target.id,
            payload.id,
            payload.text,
            then.kind().label()
        ));
        InjectOutcome::Accepted("scheduled by daemon".into())
    }
}

/// Scheduler relying on the trait's default `mechanism()` implementation.
struct DefaultMechanismScheduler;

impl MessageScheduler for DefaultMechanismScheduler {
    fn schedule(
        &self,
        _target: &Target,
        _payload: &MessagePayload,
        _deliver_at_ms: i64,
        _then: &ImmediateIntent,
    ) -> InjectOutcome {
        InjectOutcome::Accepted("default".into())
    }
}

#[test]
fn message_kind_labels_and_serde_round_trip() {
    let cases = [
        (MessageKind::Wake, "wake"),
        (MessageKind::QueueNextMessage, "queue_next_message"),
        (MessageKind::Interrupt, "interrupt"),
        (MessageKind::PreNextToolUse, "pre_next_tool_use"),
        (MessageKind::AtASpecificTime, "at_a_specific_time"),
    ];
    for (kind, expected) in cases {
        assert_eq!(kind.label(), expected);
        let json = serde_json::to_value(kind).unwrap();
        assert_eq!(json, expected);
        assert_eq!(serde_json::from_value::<MessageKind>(json).unwrap(), kind);
    }
}

#[test]
fn intent_helpers_and_round_trips() {
    let wake = ImmediateIntent::Wake {
        framing: FramingPolicy::NonPeerOnly,
    };
    let queue = ImmediateIntent::QueueNextMessage {
        framing: FramingPolicy::Any,
    };
    let interrupt = ImmediateIntent::Interrupt;
    let pre_tool = ImmediateIntent::PreNextToolUse {
        tool_matcher: Some("Bash".into()),
        action: PreToolAction::DenyAndRedirect,
    };

    assert_eq!(wake.kind(), MessageKind::Wake);
    assert_eq!(wake.framing(), Some(FramingPolicy::NonPeerOnly));
    assert_eq!(queue.kind(), MessageKind::QueueNextMessage);
    assert_eq!(queue.framing(), Some(FramingPolicy::Any));
    assert_eq!(interrupt.kind(), MessageKind::Interrupt);
    assert_eq!(interrupt.framing(), None);
    assert_eq!(pre_tool.kind(), MessageKind::PreNextToolUse);
    assert_eq!(pre_tool.framing(), None);

    for immediate in [
        wake.clone(),
        queue.clone(),
        interrupt.clone(),
        pre_tool.clone(),
    ] {
        let intent = MessageIntent::from_immediate(immediate.clone());
        assert_eq!(intent.kind(), immediate.kind());
        assert_eq!(intent.framing(), immediate.framing());
        assert_eq!(intent.clone().into_immediate(), Some(immediate));

        let message = OutboundMessage {
            payload: payload("m1", "check status"),
            intent,
        };
        let encoded = serde_json::to_value(&message).unwrap();
        let decoded: OutboundMessage = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, message);
    }

    let scheduled = MessageIntent::AtASpecificTime {
        deliver_at_ms: 1_795_000_000_000,
        then: wake,
    };
    assert_eq!(scheduled.kind(), MessageKind::AtASpecificTime);
    assert_eq!(scheduled.framing(), Some(FramingPolicy::NonPeerOnly));
    assert_eq!(scheduled.clone().into_immediate(), None);

    let scheduled_interrupt = MessageIntent::AtASpecificTime {
        deliver_at_ms: 1_795_000_000_000,
        then: ImmediateIntent::Interrupt,
    };
    assert_eq!(scheduled_interrupt.framing(), None);

    // Defaults deserialize cleanly when optional fields are omitted.
    let minimal_wake: MessageIntent = serde_json::from_value(serde_json::json!({
        "type": "wake"
    }))
    .unwrap();
    assert_eq!(
        minimal_wake,
        MessageIntent::Wake {
            framing: FramingPolicy::PreferNonPeer
        }
    );
    let minimal_pre_tool: MessageIntent = serde_json::from_value(serde_json::json!({
        "type": "pre_next_tool_use"
    }))
    .unwrap();
    assert_eq!(
        minimal_pre_tool,
        MessageIntent::PreNextToolUse {
            tool_matcher: None,
            action: PreToolAction::InjectContext,
        }
    );

    // JsonSchema generation works for the wire-facing types.
    let _ = schemars::schema_for!(OutboundMessage);
    let _ = schemars::schema_for!(MessagingCapabilities);
}

#[test]
fn delivery_support_classification_and_framing_policy() {
    let native = DeliverySupport::native("mod prompt.submit");
    let peer = DeliverySupport::peer_framed("peer inbox socket");
    let emulated = DeliverySupport::emulated("PreToolUse deny at next tool");
    let unsupported = DeliverySupport::unsupported("no local hooks");

    assert!(native.is_supported());
    assert!(native.is_non_peer());
    assert!(native.satisfies(FramingPolicy::NonPeerOnly));
    assert!(native.satisfies(FramingPolicy::PreferNonPeer));
    assert!(native.satisfies(FramingPolicy::Any));
    assert_eq!(
        native.refusal_reason(MessageKind::Wake, Some(FramingPolicy::NonPeerOnly)),
        None
    );

    assert!(peer.is_supported());
    assert!(!peer.is_non_peer());
    assert!(!peer.satisfies(FramingPolicy::NonPeerOnly));
    assert!(peer.satisfies(FramingPolicy::PreferNonPeer));
    assert!(peer.satisfies(FramingPolicy::Any));
    assert_eq!(
        peer.refusal_reason(MessageKind::Wake, Some(FramingPolicy::NonPeerOnly)),
        Some("wake is only available via peer-framed delivery on this runtime".into())
    );
    assert_eq!(
        peer.refusal_reason(MessageKind::Wake, Some(FramingPolicy::PreferNonPeer)),
        None
    );
    assert_eq!(peer.refusal_reason(MessageKind::Wake, None), None);

    assert!(emulated.is_supported());
    assert!(emulated.is_non_peer());
    assert!(emulated.satisfies(FramingPolicy::NonPeerOnly));
    assert_eq!(emulated.refusal_reason(MessageKind::Interrupt, None), None);

    assert!(!unsupported.is_supported());
    assert!(!unsupported.is_non_peer());
    assert!(!unsupported.satisfies(FramingPolicy::Any));
    assert_eq!(
        unsupported.refusal_reason(MessageKind::PreNextToolUse, None),
        Some("no local hooks".into())
    );
}

#[test]
fn capabilities_helpers_and_daemon_scheduler_upgrade() {
    let empty = MessagingCapabilities::all_unsupported("not wired");
    assert!(!empty.any_immediate_supported());
    for kind in [
        MessageKind::Wake,
        MessageKind::QueueNextMessage,
        MessageKind::Interrupt,
        MessageKind::PreNextToolUse,
        MessageKind::AtASpecificTime,
    ] {
        assert_eq!(
            empty.support_for(kind),
            &DeliverySupport::unsupported("not wired")
        );
    }

    // Cannot schedule if no immediate delivery mode works at all.
    let still_empty = empty.clone().with_daemon_scheduler("daemon timer");
    assert!(!still_empty.at_a_specific_time.is_supported());

    // Any supported immediate mode enables daemon scheduling.
    for mut caps in [
        MessagingCapabilities {
            wake: DeliverySupport::native("asyncRewake"),
            ..empty.clone()
        },
        MessagingCapabilities {
            queue_next_message: DeliverySupport::native("Stop hook"),
            ..empty.clone()
        },
        MessagingCapabilities {
            interrupt: DeliverySupport::native("stream-json interrupt"),
            ..empty.clone()
        },
        MessagingCapabilities {
            pre_next_tool_use: DeliverySupport::native("PreToolUse hook"),
            ..empty.clone()
        },
    ] {
        assert!(caps.any_immediate_supported());
        caps = caps.with_daemon_scheduler("daemon timer");
        assert_eq!(
            caps.at_a_specific_time,
            DeliverySupport::native("daemon timer")
        );
    }

    // Native scheduling is preserved rather than overwritten by the daemon scheduler.
    let native_scheduled = MessagingCapabilities {
        wake: DeliverySupport::native("cloud"),
        at_a_specific_time: DeliverySupport::native("RemoteTrigger"),
        ..empty
    }
    .with_daemon_scheduler("daemon timer");
    assert_eq!(
        native_scheduled.at_a_specific_time,
        DeliverySupport::native("RemoteTrigger")
    );
}

#[test]
fn default_trait_methods_refuse_honestly() {
    let t = target(SessionKind::ClaudeTerminal, "s1");
    let p = payload("m1", "hi");

    let unsupported = MinimalHarness {
        caps: MessagingCapabilities::all_unsupported("unimplemented"),
    };
    assert_eq!(
        unsupported.wake(&t, &p, FramingPolicy::PreferNonPeer),
        InjectOutcome::Refused("unimplemented".into())
    );
    assert_eq!(
        unsupported.queue_next_message(&t, &p, FramingPolicy::Any),
        InjectOutcome::Refused("unimplemented".into())
    );
    assert_eq!(
        unsupported.interrupt(&t, &p),
        InjectOutcome::Refused("unimplemented".into())
    );
    assert_eq!(
        unsupported.pre_next_tool_use(&t, &p, None, PreToolAction::InjectContext),
        InjectOutcome::Refused("unimplemented".into())
    );
    assert_eq!(
        unsupported.at_a_specific_time(&t, &p, 1_795_000_000_000, &ImmediateIntent::Interrupt),
        InjectOutcome::Refused("unimplemented".into())
    );

    // If a harness advertises support without overriding the method, the fallback
    // refusal names the primitive instead of silently succeeding.
    let advertised_only = MinimalHarness {
        caps: MessagingCapabilities {
            wake: DeliverySupport::native("declared"),
            queue_next_message: DeliverySupport::native("declared"),
            interrupt: DeliverySupport::native("declared"),
            pre_next_tool_use: DeliverySupport::native("declared"),
            at_a_specific_time: DeliverySupport::native("declared"),
        },
    };
    assert_eq!(
        advertised_only.wake(&t, &p, FramingPolicy::NonPeerOnly),
        InjectOutcome::Refused("wake is not implemented on this runtime".into())
    );
    assert_eq!(
        advertised_only.deliver(
            &t,
            &OutboundMessage {
                payload: p.clone(),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 1000,
                    then: ImmediateIntent::Interrupt,
                },
            }
        ),
        InjectOutcome::Refused("at_a_specific_time is not implemented on this runtime".into())
    );
}

#[test]
fn harness_deliver_enforces_capabilities_and_framing_before_dispatch() {
    let peer_only = RecordingHarness::new(
        "claude-desktop-local",
        SessionKind::ClaudeTerminal,
        "desk-",
        MessagingCapabilities {
            wake: DeliverySupport::peer_framed("peer inbox socket"),
            queue_next_message: DeliverySupport::native("Stop hook"),
            interrupt: DeliverySupport::emulated("PreToolUse deny"),
            pre_next_tool_use: DeliverySupport::native("PreToolUse hook"),
            at_a_specific_time: DeliverySupport::native("native timer"),
        },
    );
    let t = target(SessionKind::ClaudeTerminal, "desk-1");

    // NonPeerOnly refuses peer-framed wake without invoking `wake`.
    assert_eq!(
        peer_only.deliver(
            &t,
            &OutboundMessage {
                payload: payload("m1", "wake up"),
                intent: MessageIntent::Wake {
                    framing: FramingPolicy::NonPeerOnly,
                },
            }
        ),
        InjectOutcome::Refused(
            "wake is only available via peer-framed delivery on this runtime".into()
        )
    );
    assert!(peer_only.calls().is_empty());

    // Scheduled NonPeerOnly wake also fails fast inside `deliver`.
    assert_eq!(
        peer_only.deliver(
            &t,
            &OutboundMessage {
                payload: payload("m2", "wake later"),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 5000,
                    then: ImmediateIntent::Wake {
                        framing: FramingPolicy::NonPeerOnly,
                    },
                },
            }
        ),
        InjectOutcome::Refused(
            "wake is only available via peer-framed delivery on this runtime".into()
        )
    );
    assert!(peer_only.calls().is_empty());

    // Allowed intents dispatch cleanly.
    assert_eq!(
        peer_only.deliver(
            &t,
            &OutboundMessage {
                payload: payload("m3", "wake ok"),
                intent: MessageIntent::Wake {
                    framing: FramingPolicy::PreferNonPeer,
                },
            }
        ),
        InjectOutcome::Delivered
    );
    assert_eq!(
        peer_only.deliver(
            &t,
            &OutboundMessage {
                payload: payload("m4", "after turn"),
                intent: MessageIntent::QueueNextMessage {
                    framing: FramingPolicy::NonPeerOnly,
                },
            }
        ),
        InjectOutcome::WaitingForTurn("queued".into())
    );
    assert_eq!(
        peer_only.deliver(
            &t,
            &OutboundMessage {
                payload: payload("m5", "stop now"),
                intent: MessageIntent::Interrupt,
            }
        ),
        InjectOutcome::Delivered
    );
    assert_eq!(
        peer_only.deliver(
            &t,
            &OutboundMessage {
                payload: payload("m6", "use rg"),
                intent: MessageIntent::PreNextToolUse {
                    tool_matcher: Some("Bash".into()),
                    action: PreToolAction::DenyAndRedirect,
                },
            }
        ),
        InjectOutcome::Accepted("staged".into())
    );
    assert_eq!(
        peer_only.deliver(
            &t,
            &OutboundMessage {
                payload: payload("m7", "at noon"),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 9000,
                    then: ImmediateIntent::QueueNextMessage {
                        framing: FramingPolicy::NonPeerOnly,
                    },
                },
            }
        ),
        InjectOutcome::Accepted("scheduled natively".into())
    );

    assert_eq!(
        peer_only.calls(),
        vec![
            "wake:desk-1:m3:wake ok:PreferNonPeer",
            "queue:desk-1:m4:after turn:NonPeerOnly",
            "interrupt:desk-1:m5:stop now",
            "pre_tool:desk-1:m6:use rg:Bash:DenyAndRedirect",
            "native_schedule:desk-1:m7:at noon:9000:queue_next_message",
        ]
    );
}

#[test]
fn registry_routes_by_runtime_order_and_integrates_daemon_scheduler() {
    // Models separate Claude runtimes sharing SessionKind::ClaudeTerminal:
    // more specific `claude-spawned` matches before broader `claude-terminal`.
    let spawned = Arc::new(RecordingHarness::new(
        "claude-spawned",
        SessionKind::ClaudeTerminal,
        "spawn-",
        MessagingCapabilities {
            wake: DeliverySupport::native("stream-json stdin"),
            queue_next_message: DeliverySupport::native("stream-json stdin"),
            interrupt: DeliverySupport::native("stream-json control interrupt"),
            pre_next_tool_use: DeliverySupport::native("PreToolUse hook"),
            at_a_specific_time: DeliverySupport::unsupported("no native scheduler"),
        },
    ));
    let terminal = Arc::new(RecordingHarness::new(
        "claude-terminal",
        SessionKind::ClaudeTerminal,
        "",
        MessagingCapabilities {
            wake: DeliverySupport::native("mod prompt.submit"),
            queue_next_message: DeliverySupport::native("Stop hook"),
            interrupt: DeliverySupport::emulated("PreToolUse deny"),
            pre_next_tool_use: DeliverySupport::native("PreToolUse hook"),
            at_a_specific_time: DeliverySupport::unsupported("no native scheduler"),
        },
    ));
    let cloud = Arc::new(RecordingHarness::new(
        "claude-cloud",
        SessionKind::ClaudeCloud,
        "",
        MessagingCapabilities {
            wake: DeliverySupport::native("claude --print --cloud"),
            queue_next_message: DeliverySupport::native("claude --print --cloud"),
            interrupt: DeliverySupport::unsupported("cloud sessions have no local control plane"),
            pre_next_tool_use: DeliverySupport::unsupported("cloud sessions run no local hooks"),
            at_a_specific_time: DeliverySupport::native("RemoteTrigger"),
        },
    ));

    let scheduler = Arc::new(RecordingScheduler {
        custom_mechanism: Some("relay-node timer store"),
        scheduled: Mutex::new(Vec::new()),
    });

    let registry = MessagingRegistry::new()
        .with_harness(spawned.clone())
        .with_harness(terminal.clone())
        .with_harness(cloud.clone())
        .with_scheduler(scheduler.clone());

    assert_eq!(
        registry
            .harnesses()
            .map(MessagingHarness::runtime_id)
            .collect::<Vec<_>>(),
        vec!["claude-spawned", "claude-terminal", "claude-cloud"]
    );
    assert_eq!(
        registry
            .get("claude-terminal")
            .map(MessagingHarness::runtime_id),
        Some("claude-terminal")
    );
    assert!(registry.get("unknown").is_none());

    let spawn_target = target(SessionKind::ClaudeTerminal, "spawn-1");
    let term_target = target(SessionKind::ClaudeTerminal, "term-1");
    let cloud_target = target(SessionKind::ClaudeCloud, "session_1");
    let codex_target = target(SessionKind::Codex, "thread-1");

    assert_eq!(
        registry
            .harness_for(&spawn_target)
            .map(MessagingHarness::runtime_id),
        Some("claude-spawned")
    );
    assert_eq!(
        registry
            .harness_for(&term_target)
            .map(MessagingHarness::runtime_id),
        Some("claude-terminal")
    );
    assert!(registry.harness_for(&codex_target).is_none());
    assert!(registry.capabilities(&codex_target).is_none());

    // Registry capabilities reflect the daemon scheduler for runtimes without one,
    // while keeping cloud's native RemoteTrigger.
    assert_eq!(
        registry
            .capabilities(&term_target)
            .unwrap()
            .at_a_specific_time,
        DeliverySupport::native("relay-node timer store")
    );
    assert_eq!(
        registry
            .capabilities(&cloud_target)
            .unwrap()
            .at_a_specific_time,
        DeliverySupport::native("RemoteTrigger")
    );

    // Scheduled delivery on `claude-terminal` falls back to the daemon scheduler.
    assert_eq!(
        registry.deliver(
            &term_target,
            &OutboundMessage {
                payload: payload("m1", "check deploy"),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 1_800_000_000_000,
                    then: ImmediateIntent::Wake {
                        framing: FramingPolicy::NonPeerOnly,
                    },
                },
            }
        ),
        InjectOutcome::Accepted("scheduled by daemon".into())
    );
    assert_eq!(
        scheduler.entries(),
        vec!["term-1:m1:check deploy:1800000000000:wake"]
    );

    // Scheduled delivery on `claude-cloud` uses its native scheduler when `then` is supported...
    assert_eq!(
        registry.deliver(
            &cloud_target,
            &OutboundMessage {
                payload: payload("m2", "nightly check"),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 1_800_000_001_000,
                    then: ImmediateIntent::Wake {
                        framing: FramingPolicy::NonPeerOnly,
                    },
                },
            }
        ),
        InjectOutcome::Accepted("scheduled natively".into())
    );
    assert_eq!(
        cloud.calls(),
        vec!["native_schedule:session_1:m2:nightly check:1800000001000:wake"]
    );

    // ...and fails fast at schedule time when `then` is unsupported on the target runtime.
    assert_eq!(
        registry.deliver(
            &cloud_target,
            &OutboundMessage {
                payload: payload("m3", "abort later"),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 1_800_000_002_000,
                    then: ImmediateIntent::Interrupt,
                },
            }
        ),
        InjectOutcome::Refused("cloud sessions have no local control plane".into())
    );

    // Immediate interrupt goes to `claude-spawned`, not `claude-terminal`.
    assert_eq!(
        registry.deliver(
            &spawn_target,
            &OutboundMessage {
                payload: payload("m4", "pivot"),
                intent: MessageIntent::Interrupt,
            }
        ),
        InjectOutcome::Delivered
    );
    assert_eq!(spawned.calls(), vec!["interrupt:spawn-1:m4:pivot"]);
    assert!(terminal.calls().is_empty());

    // Unmatched session kind refuses cleanly.
    assert_eq!(
        registry.deliver(
            &codex_target,
            &OutboundMessage {
                payload: payload("m5", "hello"),
                intent: MessageIntent::Wake {
                    framing: FramingPolicy::Any,
                },
            }
        ),
        InjectOutcome::Refused("no messaging harness matches session kind codex".into())
    );

    // Without a scheduler attached, `AtASpecificTime` refuses using the harness's reason
    // and capabilities keep `Unsupported`.
    let no_scheduler = MessagingRegistry::new().with_harness(terminal.clone());
    assert!(!no_scheduler
        .capabilities(&term_target)
        .unwrap()
        .at_a_specific_time
        .is_supported());
    assert_eq!(
        no_scheduler.deliver(
            &term_target,
            &OutboundMessage {
                payload: payload("m6", "later"),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 1_800_000_003_000,
                    then: ImmediateIntent::Wake {
                        framing: FramingPolicy::Any,
                    },
                },
            }
        ),
        InjectOutcome::Refused("no native scheduler".into())
    );

    // Default `MessageScheduler::mechanism` works out of the box.
    let default_sched_registry = MessagingRegistry::new()
        .with_harness(terminal.clone())
        .with_scheduler(DefaultMechanismScheduler);
    assert_eq!(
        default_sched_registry
            .capabilities(&term_target)
            .unwrap()
            .at_a_specific_time,
        DeliverySupport::native("daemon timer queue")
    );
    assert_eq!(
        default_sched_registry.deliver(
            &term_target,
            &OutboundMessage {
                payload: payload("m7", "later"),
                intent: MessageIntent::AtASpecificTime {
                    deliver_at_ms: 1_800_000_004_000,
                    then: ImmediateIntent::Interrupt,
                },
            }
        ),
        InjectOutcome::Accepted("default".into())
    );

    // Direct calls through `Arc<T>` forward all trait methods transparently.
    assert_eq!(
        terminal.wake(&term_target, &payload("m8", "w"), FramingPolicy::Any),
        InjectOutcome::Delivered
    );
    assert_eq!(
        terminal.queue_next_message(&term_target, &payload("m9", "q"), FramingPolicy::Any),
        InjectOutcome::WaitingForTurn("queued".into())
    );
    assert_eq!(
        terminal.pre_next_tool_use(
            &term_target,
            &payload("m10", "p"),
            None,
            PreToolAction::InjectContext
        ),
        InjectOutcome::Accepted("staged".into())
    );
    assert_eq!(
        terminal.interrupt(&term_target, &payload("m11", "i")),
        InjectOutcome::Delivered
    );
    assert_eq!(
        cloud.at_a_specific_time(
            &cloud_target,
            &payload("m12", "s"),
            1_800_000_005_000,
            &ImmediateIntent::Interrupt
        ),
        InjectOutcome::Accepted("scheduled natively".into())
    );
}
