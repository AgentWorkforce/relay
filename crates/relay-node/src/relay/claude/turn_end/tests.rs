//! Every transcript here is made up.
use super::*;
use serde_json::json;

fn prompt(origin: Option<&str>, text: &str) -> Value {
    let mut entry = json!({"type": "user", "message": {"role": "user", "content": text}});
    if let Some(kind) = origin {
        entry["origin"] = json!({"kind": kind});
    }
    entry
}

fn person(text: &str) -> Value {
    prompt(Some("human"), text)
}

fn says(text: &str) -> Value {
    json!({"type": "assistant", "message": {"id": format!("msg {text}"),
        "stop_reason": "end_turn", "content": [{"type": "text", "text": text}]}})
}

fn wrap_up(input: Value) -> [Value; 2] {
    [
        json!({"type": "assistant", "message": {"id": "msg_wrap", "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "toolu_1", "name": WRAP_UP, "input": input}]}}),
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "Shown"}]}}),
    ]
}

fn asked(entries: &[Value]) -> bool {
    let mut state = TurnEnd::default();
    for entry in entries {
        state.consume(entry.to_string().as_bytes());
    }
    state.asked
}

/// A turn that ended on the app's question, its message asking nothing.
fn open() -> Vec<Value> {
    let [call, result] = wrap_up(json!({"recap": "Built.", "ask": "Open a PR?", "blocked": true}));
    vec![person("Build it"), call, result, says("It is built.")]
}

fn then(more: impl IntoIterator<Item = Value>) -> Vec<Value> {
    open().into_iter().chain(more).collect()
}

#[test]
fn a_wrap_up_says_whether_the_turn_asks() {
    assert!(asked(&open()));
    for input in [
        json!({"recap": "Built."}),
        json!({"recap": "Built.", "ask": "  "}),
    ] {
        let [call, result] = wrap_up(input);
        // Its word goes before the message's.
        assert!(!asked(&[person("Build it"), call, result, says("Nice?")]));
    }
}

#[test]
fn a_refused_wrap_up_asks_nothing() {
    let [call, mut result] = wrap_up(json!({"recap": "Built.", "ask": "Open a PR?"}));
    result["message"]["content"][0]["is_error"] = json!(true);
    let turn = [person("Build it"), call, result];
    assert!(!asked(&[&turn[..], &[says("It is built.")]].concat()));
    assert!(asked(&[&turn[..], &[says("Shall I open a PR?")]].concat()));
}

#[test]
fn without_a_wrap_up_the_final_message_decides() {
    assert!(asked(&[person("Build it"), says("Which one?")]));
    assert!(!asked(&[person("Build it"), says("Done.")]));
    // Text before a tool call is not how the turn ended.
    let mut early = says("Which file is it?");
    early["message"]["stop_reason"] = json!("tool_use");
    assert!(!asked(&[person("Build it"), early.clone()]));
    assert!(!asked(&[person("Build it"), early, says("Found it.")]));
}

#[test]
fn a_message_written_in_pieces_is_read_as_one() {
    let piece = |text: &str| {
        json!({"type": "assistant", "message": {"id": "msg_1", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": text}]}})
    };
    assert!(!asked(&[
        person("Go"),
        piece("Is it ready?\n"),
        piece("\nYes, it is.")
    ]));
    assert!(asked(&[
        person("Go"),
        piece("It is ready.\n"),
        piece("Ship it?")
    ]));
}

#[test]
fn the_person_answers_it() {
    for entry in [
        person("Yes"),
        prompt(None, "Yes"),
        prompt(None, "<system-reminder>\nnote\n</system-reminder>\n\nYes"),
        prompt(None, "[Request interrupted by user]"),
    ] {
        assert!(!asked(&then([entry.clone()])), "{entry}");
    }
}

#[test]
fn a_turn_the_person_did_not_start_leaves_it_open() {
    for entry in [
        prompt(Some("peer"), "The build passed"),
        prompt(Some("task-notification"), "<task-notification>done"),
        prompt(Some("plugin"), "[Agent Relay native input — from @a]\nhi"),
        prompt(None, "<ci-monitor-event>green"),
        prompt(
            None,
            "<system-reminder>\nnote\n</system-reminder>\n\n<side-sessions-event>done",
        ),
        prompt(None, "<task_event id=\"1\">done"),
        prompt(None, "[via Agent Relay — from @a]\nhi"),
        prompt(
            None,
            "Another Claude session sent a message:\n[via Agent Relay — from @a]\nhi",
        ),
        prompt(None, "[Relay Connect room message — from @a]\nhi"),
        person("[Relay Connect room message — from @a]\nhi"),
        prompt(
            None,
            "[Agent Relay automated notice — author: a (service)]\nhi",
        ),
        person("[Agent Relay automated notice — author: a (service)]\nhi"),
    ] {
        assert!(asked(&then([entry.clone()])), "while it runs: {entry}");
        assert!(asked(&then([entry.clone(), says("Noted.")])), "{entry}");
        // It can still be withdrawn.
        let [call, result] = wrap_up(json!({"recap": "No longer needed."}));
        assert!(!asked(&then([entry, call, result, says("Never mind.")])));
    }
}

#[test]
fn notes_and_subagents_change_nothing() {
    let mut note = prompt(None, "a note");
    note["isMeta"] = json!(true);
    let mut summary = prompt(None, "a summary");
    summary["isCompactSummary"] = json!(true);
    assert!(asked(&then([note, summary])));
    let mut subagent = says("Which one?");
    subagent["isSidechain"] = json!(true);
    assert!(!asked(&[person("Go"), says("Done."), subagent.clone()]));
    let mut done = says("Done.");
    done["isSidechain"] = json!(true);
    let mut task = person("Look into it");
    task["isSidechain"] = json!(true);
    assert!(asked(&then([task, subagent, done])));
}

/// What an agent asks the one that messaged it is not the person's to answer.
#[test]
fn a_question_to_another_agent_is_not_the_persons() {
    for entry in [
        prompt(Some("peer"), "Look into it"),
        prompt(None, "[Agent Relay native input — from @a]\nLook into it"),
    ] {
        assert!(!asked(&[entry.clone(), says("Which one?")]), "{entry}");
        let [call, result] = wrap_up(json!({"recap": "Stuck.", "ask": "Which one?"}));
        assert!(asked(&[entry, call, result, says("I asked.")]));
    }
    // A finished task's turn reports to the person.
    let task = prompt(Some("task-notification"), "<task-notification>done");
    assert!(asked(&[task, says("It is built. Ship it?")]));
}

#[test]
fn a_message_the_stop_hook_hands_over_leaves_the_question_open() {
    let mut hook = prompt(None, "Stop hook feedback:\n[via Agent Relay — from @a]\nhi");
    hook["isMeta"] = json!(true);
    assert!(asked(&[
        person("Go"),
        says("Shall I go on?"),
        hook.clone(),
        says("Noted.")
    ]));
    assert!(!asked(&[
        person("Go"),
        says("Done."),
        hook,
        says("Which one do you mean?")
    ]));
}

/// A stop hook can send the agent on after it ended its turn.
#[test]
fn a_continued_turn_is_judged_by_how_it_ends_at_last() {
    let mut hook = prompt(None, "Stop hook feedback");
    hook["isMeta"] = json!(true);
    assert!(!asked(&[
        person("Go"),
        says("Shall I go on?"),
        hook,
        says("Went on. Done.")
    ]));
}

#[test]
fn a_transcript_is_followed_as_it_grows() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    assert!(!has_open_question(&path));
    let mut file = std::fs::File::create(&path).unwrap();
    for entry in open() {
        writeln!(file, "{entry}").unwrap();
    }
    assert!(has_open_question(&path));
    let answer = person("Yes").to_string();
    write!(file, "{}", &answer[..20]).unwrap();
    assert!(has_open_question(&path), "a torn line says nothing yet");
    writeln!(file, "{}", &answer[20..]).unwrap();
    assert!(!has_open_question(&path));
    // Shortened: read again from the start.
    let lines: Vec<String> = open().iter().map(Value::to_string).collect();
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    assert!(has_open_question(&path));
}

#[test]
fn a_long_transcript_is_read_from_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let lines: Vec<String> = open().iter().map(Value::to_string).collect();
    let text = lines.join("\n") + "\n";
    std::fs::write(&path, &text).unwrap();
    // From inside the first line, the prompt.
    assert!(read(&path, text.len() as u64 - 10).unwrap());
}
