use super::super::delivery::hook_claimed;
use super::super::sessions::take_answer;
use super::*;
use crate::relay::codex::turn_hook::{Claimed, TurnInbox};
use crate::relay::inject::InjectOutcome;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

const SID: &str = "1069773c-0824-4fad-b7f9-d3dc3c4ed148";
const START: i64 = 1_800_000_000_000;

struct Chat {
    _home: tempfile::TempDir,
    config: CopilotConfig,
    clock: Arc<AtomicI64>,
}

impl Chat {
    fn new() -> Chat {
        let home = tempfile::tempdir().unwrap();
        let mut config = CopilotConfig::from_env(&|_| None, home.path());
        let clock = Arc::new(AtomicI64::new(START));
        let now = clock.clone();
        config.inbox = Arc::new(
            TurnInbox::open(config.state().join("claims.json"))
                .retain_claims()
                .with_clock(move || now.load(Ordering::SeqCst)),
        );
        config.prepare().unwrap();
        std::fs::create_dir_all(config.sessions().join(SID)).unwrap();
        Chat {
            _home: home,
            config,
            clock,
        }
    }
    fn at(&self, after_ms: i64) {
        self.clock.store(START + after_ms, Ordering::SeqCst);
    }
    fn text(message: &str) -> String {
        format!(
            "[via Agent Relay ref {}]\nHello Copilot",
            crate::relay::delivery::policy::MessageRef::of(message)
        )
    }
    fn offer(&self, message: &str) {
        self.config
            .inbox
            .offer(
                &format!("{SID}:binding"),
                &format!("{SID}:{message}"),
                &Chat::text(message),
            )
            .unwrap();
    }
    /// One poll of a waiting stop hook, as `hook_answer` makes it once the
    /// caller is verified: `None` releases the hook at once.
    fn stop(&self) -> Option<Value> {
        let payload = json!({"sessionId":SID,"relayEvent":"stop","stopReason":"end_turn","relayBinding":"binding"});
        if release_stop(&self.config, SID) {
            return None;
        }
        take_answer(&self.config, &payload, SID, "stop")
    }
    /// One tool-route handoff, as `hook_answer` makes it for a tool event:
    /// never recorded as handed over by a stop.
    fn tool(&self) -> Option<Value> {
        let payload = json!({"sessionId":SID,"relayEvent":"tool","relayBinding":"binding"});
        take_answer(&self.config, &payload, SID, "tool")
    }
    fn outcome(&self, message: &str) -> InjectOutcome {
        match self.config.inbox.claimed(&format!("{SID}:{message}")) {
            Claimed::Hook { at_ms } => hook_claimed(&self.config, SID, message, at_ms),
            other => panic!("not hook-claimed: {other:?}"),
        }
    }
    fn journal(&self, rows: &[Value]) {
        std::fs::write(
            self.config.sessions().join(SID).join("events.jsonl"),
            rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
    }
}

/// The observed Copilot 1.6.2 sequence: a stop hook takes the message, the
/// next agentStop starts 9 s later, Copilot records the message only once
/// that stop returns.
#[test]
fn a_stop_after_a_held_continuation_returns_at_once_and_the_delivery_is_acknowledged() {
    let chat = Chat::new();
    chat.offer("m1");
    // An ordinary waiting stop takes it.
    let answer = chat.stop().unwrap();
    assert_eq!(answer["decision"], "block");
    let reason = answer["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("Hello Copilot"));
    chat.journal(&[
        json!({"type":"hook.end","data":{"hookType":"agentStop","success":true,"output":answer}}),
    ]);
    // The next agentStop: released on its first poll, with no answer.
    chat.at(9_000);
    assert_eq!(chat.stop(), None);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::Accepted(_)));
    // Copilot may take longer than the first 30 s; the release restarted it.
    chat.at(35_000);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::Accepted(_)));
    // Copilot records the held turn once that stop returned.
    chat.journal(&[
        json!({"type":"hook.end","data":{"hookType":"agentStop","success":true,"output":answer}}),
        json!({"type":"user.message","data":{"content":reason}}),
    ]);
    assert_eq!(chat.outcome("m1"), InjectOutcome::Delivered);
    // The turn it started ends with a stop that waits again.
    chat.at(60_000);
    assert_eq!(chat.stop(), Some(json!({})));
}

#[test]
fn without_a_held_continuation_a_stop_still_waits() {
    let chat = Chat::new();
    // Nothing handed over: the stop polls (`{}`), as before.
    assert!(!release_stop(&chat.config, SID));
    assert_eq!(chat.stop(), Some(json!({})));
    // A message handed over as tool context is not a held continuation.
    chat.offer("tool");
    let payload = json!({"sessionId":SID,"relayEvent":"tool","relayBinding":"binding"});
    let tool = take_answer(&chat.config, &payload, SID, "tool").unwrap();
    assert!(tool["additionalContext"].is_string());
    assert_eq!(chat.stop(), Some(json!({})));
    // A stop continuation already recorded is not held.
    chat.offer("recorded");
    let answer = chat.stop().unwrap();
    chat.journal(&[json!({"type":"user.message","data":{"content":answer["reason"]}})]);
    assert_eq!(chat.stop(), Some(json!({})));
    // Another chat's held continuation does not release this chat's stop.
    chat.offer("other");
    chat.stop().unwrap();
    assert!(!release_stop(
        &chat.config,
        "69e50b90-b873-4de0-a36d-c9152a45e772"
    ));
}

#[test]
fn a_held_continuation_is_never_handed_over_twice() {
    let chat = Chat::new();
    chat.offer("m1");
    chat.offer("m2");
    let first = chat.stop().unwrap();
    assert!(first["reason"]
        .as_str()
        .unwrap()
        .contains(&Chat::text("m1")[..20]));
    // Every later stop is released with no answer while m1 is held; neither
    // m1 nor the next offer is handed over meanwhile.
    for after in [9_000, 10_000, 40_000] {
        chat.at(after);
        assert_eq!(chat.stop(), None);
    }
    assert!(chat
        .config
        .inbox
        .offer(
            &format!("{SID}:binding"),
            &format!("{SID}:m1"),
            &Chat::text("m1")
        )
        .is_err());
    assert!(chat.config.inbox.has_offered(&format!("{SID}:binding")));
    // Once m1 is recorded, the next stop takes m2, not m1 again.
    chat.journal(&[json!({"type":"user.message","data":{"content":first["reason"]}})]);
    let second = chat.stop().unwrap();
    let reason = second["reason"].as_str().unwrap();
    let m2 = crate::relay::delivery::policy::MessageRef::of("m2");
    assert!(reason.contains(&format!("ref {m2}]")));
    assert_eq!(chat.outcome("m1"), InjectOutcome::Delivered);
}

#[test]
fn the_acceptance_window_is_bounded() {
    // No release: the original 30 s window.
    let chat = Chat::new();
    chat.offer("m1");
    chat.stop().unwrap();
    chat.at(29_000);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::Accepted(_)));
    chat.at(31_000);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::InDoubt(_)));

    // A release restarts it for 30 s from that release.
    let chat = Chat::new();
    chat.offer("m1");
    chat.stop().unwrap();
    chat.at(9_000);
    assert_eq!(chat.stop(), None);
    chat.at(38_000);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::Accepted(_)));
    chat.at(40_000);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::InDoubt(_)));

    // Repeated stops cannot extend it past LIMIT from the handoff, and stops
    // wait as usual after that.
    let chat = Chat::new();
    chat.offer("m1");
    chat.stop().unwrap();
    chat.at(115_000);
    assert_eq!(chat.stop(), None);
    chat.at(119_000);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::Accepted(_)));
    let limit = LIMIT.as_millis() as i64;
    chat.at(limit);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::InDoubt(_)));
    assert_eq!(chat.stop(), Some(json!({})));
    // In doubt is final: a late receipt still acknowledges, nothing resends.
    assert!(chat.config.inbox.claimed(&format!("{SID}:m1")) != Claimed::Free);
}

#[test]
fn a_release_does_not_extend_a_tool_route_claim() {
    let chat = Chat::new();
    chat.offer("m1");
    chat.stop().unwrap();
    chat.offer("m2");
    let tool = chat.tool().unwrap();
    assert!(tool["additionalContext"]
        .as_str()
        .unwrap()
        .contains("Hello Copilot"));
    // A stop released for the stop-handed m1.
    chat.at(9_000);
    assert_eq!(chat.stop(), None);
    chat.at(35_000);
    assert!(matches!(chat.outcome("m1"), InjectOutcome::Accepted(_)));
    assert!(matches!(chat.outcome("m2"), InjectOutcome::InDoubt(_)));
}
