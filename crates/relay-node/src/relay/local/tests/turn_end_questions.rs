//! A question that ended a Claude turn, from its transcript to the work
//! evidence `sessions.list` is made of. The transcript is made up.
use super::*;
use crate::relay::session_status::SessionWorkState as State;
use serde_json::json;

#[test]
fn a_claude_session_shows_the_question_its_turn_ended_on() {
    let world = world();
    let config = world.sessions.config.claude.clone();
    let registry = config.registry();
    let project = config.projects().join("-code-app");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    world.table.insert(
        300,
        FakeProcess {
            arguments: vec!["claude".into()],
            has_terminal: true,
            ..process(1, 100)
        },
    );
    let claims = |pid: i32, status: &str| {
        std::fs::write(
            registry.join(format!("{pid}.json")),
            json!({"sessionId": CLAUDE, "pid": pid, "procStart": 100, "peerProtocol": 1,
                "messagingSocketPath": "/synthetic/claude.sock", "cwd": "/code/app",
                "kind": "interactive", "status": status})
            .to_string(),
        )
        .unwrap();
    };
    let person = json!({"type": "user", "origin": {"kind": "human"},
        "message": {"content": "Fix it"}});
    let asks = json!({"type": "assistant", "message": {"id": "msg_1", "stop_reason": "end_turn",
        "content": [{"type": "text", "text": "Fixed.\n\nShould I push it?"}]}});
    let transcript = project.join(format!("{CLAUDE}.jsonl"));
    let write = |entries: &[&serde_json::Value]| {
        let text: String = entries.iter().map(|entry| format!("{entry}\n")).collect();
        std::fs::write(&transcript, text).unwrap();
    };
    let target = Target::new(SessionKind::ClaudeTerminal, CLAUDE);
    let read = || {
        let found = world
            .sessions
            .work_observations(std::slice::from_ref(&target));
        found.get(&target).map(|work| (work.state, work.asked))
    };

    claims(300, "idle");
    assert_eq!(read(), Some((State::Idle, false)), "no transcript yet");
    write(&[&person, &asks]);
    assert_eq!(read(), Some((State::Idle, true)));
    claims(300, "busy");
    write(&[&person, &asks, &person]);
    assert_eq!(read(), Some((State::Working, false)));
}
