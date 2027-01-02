//! Question escalation: the message, the reply grammar, the records, and a
//! question escalated and answered through a stub Relaycast.

use super::text::{self, Asker, Choice, Question};
use super::*;
use crate::relay::store::{Registration, SessionKind, Target};
use std::io::{Read, Write};
use std::sync::Arc;

/// A registration for `target`, in the stub workspace at `base`.
pub(crate) fn registration(name: &str, target: Target, base: &str) -> Registration {
    serde_json::from_value(json!({
        "name": name,
        "agentID": format!("agent-{name}"),
        "target": target,
        "baseURL": base,
        "registeredAt": "2026-11-17T12:00:00Z",
        "workspaceKey": "rk_live_test",
    }))
    .unwrap()
}

fn choice(label: &str, description: &str) -> Choice {
    Choice {
        label: label.into(),
        description: description.into(),
    }
}

fn pick(multi: bool) -> Question {
    Question {
        id: "pick".into(),
        header: "Database".into(),
        text: "Which database should I use?".into(),
        options: vec![
            choice("Postgres", "Relational, already deployed"),
            choice("SQLite", ""),
        ],
        multi,
        free: true,
    }
}

fn input() -> Value {
    json!({"questions": [{
        "question": "Which database should I use?",
        "header": "Database",
        "options": [
            {"label": "Postgres", "description": "Relational, already deployed"},
            {"label": "SQLite", "description": ""},
        ],
        "multiSelect": false,
    }]})
}

#[test]
fn claude_and_codex_questions_are_read() {
    let claude = Question {
        id: String::new(),
        ..pick(false)
    };
    assert_eq!(text::claude_questions(&input()), vec![claude]);
    assert!(text::claude_questions(&json!({})).is_empty());
    let codex = json!({"threadId": "t", "questions": [{
        "id": "q1", "header": "Mode", "question": "Fast or safe?",
        "options": [{"label": "Fast", "description": "d"}], "isOther": true,
    }]});
    let read = text::codex_questions(&codex).unwrap();
    assert_eq!(read[0].id, "q1");
    assert!(read[0].free && !read[0].multi);
    // A secret question's answer never travels over Relaycast.
    let secret = json!({"questions": [{"id": "q1", "question": "Token?", "isSecret": true}]});
    assert_eq!(text::codex_questions(&secret), None);
}

#[test]
fn the_message_says_who_asks_what_and_how_to_answer() {
    let asker = Asker {
        reference: "q0123abcd",
        agent: "builder",
        host: "Desk.local",
        cwd: "",
        session: "sess-1",
    };
    let message = text::render(&asker, &[pick(false)], 30);
    assert_eq!(
        message,
        "[Question q0123abcd from @builder on Desk.local]\n\
         Working on: unknown\n\
         session sess-1\n\
         Database: Which database should I use?\n\
         1. Postgres — Relational, already deployed\n\
         2. SQLite\n\
         Choose a number, or answer in free text.\n\
         Reply: answer q0123abcd <n|text>. Expires in 30 min; the agent continues without it."
    );
    let free = Question {
        options: Vec::new(),
        header: String::new(),
        ..pick(false)
    };
    let message = text::render(&asker, &[pick(true), free], 30);
    assert!(message.contains("(1/2) Database: Which database should I use?"));
    assert!(
        message.contains("Choose one or more (comma-separated numbers), or answer in free text.")
    );
    assert!(message.contains("(2/2) Which database should I use?\nfree text"));
    assert!(message.contains("answer q0123abcd <n|text>; <n|text> (one per question, in order)"));
}

#[test]
fn the_repository_and_branch_are_read_from_git() {
    let temp = tempfile::tempdir().unwrap();
    let top = temp.path().join("checkout");
    std::fs::create_dir_all(top.join(".git")).unwrap();
    std::fs::create_dir_all(top.join("src/deep")).unwrap();
    std::fs::write(top.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
    std::fs::write(
        top.join(".git/config"),
        "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = git@github.com:AgentWorkforce/relay.git\n",
    )
    .unwrap();
    assert_eq!(
        text::repository(&top.join("src/deep")),
        Some(("relay".into(), "feature/x".into()))
    );
    // A detached HEAD shows its short commit; without origin, the folder.
    std::fs::write(top.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
    std::fs::write(top.join(".git/config"), "[core]\n").unwrap();
    assert_eq!(
        text::repository(&top),
        Some(("checkout".into(), "0123456".into()))
    );
    let asker = Asker {
        reference: "q0123abcd",
        agent: "builder",
        host: "Desk",
        cwd: top.to_str().unwrap(),
        session: "s",
    };
    let message = text::render(&asker, &[pick(false)], 30);
    assert!(message.contains(&format!(
        "Working on: {} (checkout @ 0123456)",
        top.display()
    )));
    assert_eq!(text::repository(&temp.path().join("elsewhere")), None);
}

#[test]
fn replies_are_parsed_in_either_form_and_any_case() {
    let parsed = |text: &str| text::parse_answer(text);
    assert_eq!(
        parsed("answer q0123ABCD 2"),
        Some(("q0123abcd".into(), "2".into()))
    );
    assert_eq!(
        parsed("  ANSWER q0123abcd: use the old one "),
        Some(("q0123abcd".into(), "use the old one".into()))
    );
    assert_eq!(
        parsed("Answer q0123abcd : 1, 2"),
        Some(("q0123abcd".into(), "1, 2".into()))
    );
    assert_eq!(
        parsed("answer q0123abcd"),
        Some(("q0123abcd".into(), "".into()))
    );
    assert_eq!(parsed("answer the question"), None);
    assert_eq!(parsed("answers q0123abcd 1"), None);
    assert_eq!(parsed("approve q0123abcd"), None);
    assert_eq!(parsed("answer q0123abcg 1"), None);
}

#[test]
fn numbers_map_to_labels_and_text_is_taken_as_written() {
    let one = [pick(false)];
    let answers = text::resolve(&one, "2").unwrap();
    assert_eq!(answers[0].values, vec!["SQLite"]);
    assert_eq!(
        text::answer_line("q0123abcd", &one, &answers),
        "[Answer to question q0123abcd] 2. SQLite"
    );
    let answers = text::resolve(&one, "whatever is cheaper").unwrap();
    assert_eq!(
        text::answer_line("q0123abcd", &one, &answers),
        "[Answer to question q0123abcd] whatever is cheaper"
    );
    assert!(text::resolve(&one, "1,2")
        .unwrap_err()
        .contains("one choice"));
    assert!(text::resolve(&one, "").is_err());
    let several = [pick(true)];
    let answers = text::resolve(&several, "2, 1,2").unwrap();
    assert_eq!(answers[0].values, vec!["SQLite", "Postgres"]);
    assert_eq!(answers[0].shown, "2. SQLite, 1. Postgres");
    let strict = [Question {
        free: false,
        ..pick(false)
    }];
    assert!(text::resolve(&strict, "maybe").is_err());
    assert!(text::resolve(&strict, "3").unwrap_err().contains("1 to 2"));
    let two = [
        pick(false),
        Question {
            header: "Port".into(),
            ..pick(false)
        },
    ];
    let answers = text::resolve(&two, "1; my own").unwrap();
    assert_eq!(
        text::answer_line("q0123abcd", &two, &answers),
        "[Answer to question q0123abcd] Database: 1. Postgres; Port: my own"
    );
    assert!(text::resolve(&two, "1").is_err());
}

/// A number that names no option is free text when the question takes free
/// text, and refused when it does not.
#[test]
fn a_number_out_of_range_is_free_text_when_the_question_takes_text() {
    let one = [pick(false)];
    for answer in ["3", "0", "1,3"] {
        let answers = text::resolve(&one, answer).unwrap();
        assert_eq!(answers[0].values, vec![answer], "{answer}");
        assert_eq!(answers[0].shown, answer);
    }
    let strict = [Question {
        free: false,
        ..pick(false)
    }];
    for answer in ["3", "0"] {
        assert!(
            text::resolve(&strict, answer)
                .unwrap_err()
                .contains("1 to 2"),
            "{answer}"
        );
    }
}

fn record(registration: &Registration, base_key: &str) -> Record {
    Record {
        target: registration.target.clone(),
        agent_id: registration.agent_id.clone(),
        agent: registration.name.clone(),
        inbox: "triage".into(),
        inbox_id: "agent-triage".into(),
        base_key: base_key.into(),
        input_hash: input_hash(&input()),
        expires: Instant::now() + TTL,
        state: State::Open,
        questions: vec![pick(false)],
        via: Via::Session,
        sending: false,
        notified: false,
        answered_in_session: false,
        confirmed: None,
        items: Vec::new(),
    }
}

/// A record reserved and sent: its reference and key.
fn reserved(registration: &Registration, base_key: &str) -> (String, String) {
    match reserve(record(registration, base_key)).unwrap() {
        Reserved::Send { reference, key } => {
            opened(&reference);
            (reference, key)
        }
        Reserved::Open { .. } => panic!("already open"),
        Reserved::InFlight => panic!("being sent"),
    }
}

#[test]
fn only_the_inbox_answers_an_open_question_once_before_it_expires() {
    let asker = registration(
        "asker-checks",
        Target::new(SessionKind::ClaudeTerminal, "sess-checks"),
        "https://cast.test",
    );
    let (reference, key) = reserved(&asker, "question-sess-checks-1");
    assert_eq!(key, format!("question-sess-checks-1-{reference}"));
    assert!(text::is_reference(&reference));
    // The same question while it is open keeps its reference.
    assert!(matches!(
        reserve(record(&asker, "question-sess-checks-1")),
        Some(Reserved::Open { reference: open, .. }) if open == reference
    ));
    let wrong = check(&reference, &asker, Some("agent-other"), "1").unwrap_err();
    assert_eq!(
        wrong,
        Unchecked::Refused(format!(
            "Only the agent question {reference} was sent to may answer it."
        ))
    );
    let unknown = check("q00000000", &asker, Some("agent-triage"), "1").unwrap_err();
    assert_eq!(unknown, Unchecked::Unknown);
    let other = registration(
        "other",
        Target::new(SessionKind::ClaudeTerminal, "sess-other"),
        "https://cast.test",
    );
    assert!(check(&reference, &other, Some("agent-triage"), "1").is_err());
    let Err(Unchecked::Refused(unreadable)) =
        check(&reference, &asker, Some("agent-triage"), "1,2")
    else {
        panic!("an unreadable answer is refused");
    };
    assert!(unreadable.contains("still open"), "{unreadable}");
    let checked = check(&reference, &asker, Some("agent-triage"), "1").unwrap();
    assert_eq!(checked.answers[0].values, vec!["Postgres"]);
    settle(&reference);
    let again = check(&reference, &asker, Some("agent-triage"), "1").unwrap_err();
    assert_eq!(
        again,
        Unchecked::Refused(format!("Question {reference} was already answered."))
    );
    // Asked again once closed: a key of its own, so it is not deduplicated.
    let (second, key) = reserved(&asker, "question-sess-checks-1");
    assert_ne!(second, reference);
    assert_eq!(key, format!("question-sess-checks-1-{second}"));
    expire_now(&second);
    let late = check(&second, &asker, Some("agent-triage"), "1").unwrap_err();
    assert_eq!(
        late,
        Unchecked::Refused(format!(
            "Question {second} expired; @asker-checks continued without it."
        ))
    );
    // Closed by the late reply, the session is still told, once.
    assert!(expire(&second).is_some());
    assert_eq!(expire(&second), None);
}

#[test]
fn an_escalated_claude_question_is_refused_not_forwarded_again() {
    let asker = registration(
        "asker-guard",
        Target::new(SessionKind::ClaudeTerminal, "sess-guard"),
        "https://cast.test",
    );
    let (reference, _) = reserved(&asker, "question-sess-guard-1");
    let reason = escalated("SESS-GUARD", &input()).unwrap();
    assert!(reason.starts_with(&format!(
        "Sent to @triage over Agent Relay as question {reference};"
    )));
    assert!(reason.ends_with("It expires in 30 min."));
    assert_eq!(escalated("sess-guard", &json!({"questions": []})), None);
    let event = json!({"request_id": "r1", "request": {
        "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": input(),
    }});
    assert_eq!(
        crate::relay::harness::claude::requests::register("sess-guard", &event),
        None
    );
    assert!(crate::relay::harness::claude::requests::unforwarded("sess-guard").is_empty());
    let due = crate::relay::harness::claude::requests::due("sess-guard");
    assert_eq!(due.len(), 1);
    assert!(due[0].1.contains("\"behavior\":\"deny\""), "{}", due[0].1);
    assert!(due[0].1.contains(&reference));
}

/// How the stub Relaycast answers a DM.
const ACCEPT: u8 = 0;
const REFUSE: u8 = 1;
/// Reads the DM, then answers nothing for a while: a send that times out.
const HANG: u8 = 2;
/// Takes the DM after a short while: a send still in flight.
const SLOW: u8 = 3;
/// Answers the DM with a server error: a send whose outcome is unknown.
const BROKEN: u8 = 4;

/// A Relaycast that knows the agent `triage` and takes DMs (refusing them
/// when `refuse`), keeping each request's line and body.
pub(crate) fn relaycast(refuse: bool) -> (String, Arc<Mutex<Vec<String>>>) {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(if refuse {
        REFUSE
    } else {
        ACCEPT
    }));
    relaycast_in(mode)
}

/// `relaycast`, answering DMs as `mode` says at the time.
fn relaycast_in(mode: Arc<std::sync::atomic::AtomicU8>) -> (String, Arc<Mutex<Vec<String>>>) {
    relaycast_with(mode, &[("triage", "agent-triage")])
}

/// `relaycast_in`, where looking up a name in the asking agent's workspace
/// finds the agent ids `agents` gives.
fn relaycast_with(
    mode: Arc<std::sync::atomic::AtomicU8>,
    agents: &[(&str, &str)],
) -> (String, Arc<Mutex<Vec<String>>>) {
    let agents: Arc<HashMap<String, String>> = Arc::new(
        agents
            .iter()
            .map(|(name, id)| (name.to_string(), id.to_string()))
            .collect(),
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (seen, mode, agents) = (seen.clone(), mode.clone(), agents.clone());
            std::thread::spawn(move || {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 8192];
                let (head, body) = loop {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break (
                            String::from_utf8_lossy(&request).into_owned(),
                            String::new(),
                        );
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break (head.to_string(), body.to_string());
                    }
                };
                let line = head.lines().next().unwrap_or_default().to_string();
                let key = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("idempotency-key:")
                            .map(|v| v.trim().to_string())
                    })
                    .unwrap_or_default();
                // Agent lookups note the credential they were made with.
                let auth = if line.starts_with("GET /v1/agents/") {
                    head.lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .starts_with("authorization:")
                                .then(|| l["authorization:".len()..].trim().to_string())
                        })
                        .map(|value| format!(" auth={value}"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                seen.lock()
                    .unwrap()
                    .push(format!("{line} key={key} {body}{auth}"));
                let mode = mode.load(std::sync::atomic::Ordering::SeqCst);
                if mode == HANG && line.starts_with("POST /v1/dm") {
                    std::thread::sleep(Duration::from_secs(5));
                    return;
                }
                if mode == SLOW && line.starts_with("POST /v1/dm") {
                    std::thread::sleep(Duration::from_millis(400));
                }
                let found = line
                    .strip_prefix("GET /v1/agents/")
                    .and_then(|rest| rest.split([' ', '?']).next())
                    .and_then(|name| agents.get(name).map(|id| (name.to_string(), id.clone())));
                let found = found.map(|(name, id)| {
                    json!({"ok": true, "data": {"id": id, "name": name}}).to_string()
                });
                let (status, reply) = if let Some(found) = found.as_deref() {
                    ("200 OK", found)
                } else if line.starts_with("GET /v1/agents/") {
                    (
                        "404 Not Found",
                        r#"{"ok":false,"error":{"code":"agent_not_found","message":"no"}}"#,
                    )
                } else if mode == BROKEN && line.starts_with("POST /v1/dm") {
                    (
                        "500 Internal Server Error",
                        r#"{"ok":false,"error":{"code":"internal","message":"boom"}}"#,
                    )
                } else if mode == REFUSE {
                    (
                        "403 Forbidden",
                        r#"{"ok":false,"error":{"code":"forbidden","message":"refused"}}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"ok":true,"data":{"id":"msg_1","conversation_id":"conv_1"}}"#,
                    )
                };
                let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            });
        }
    });
    (base, hits)
}

/// A core whose store has `asker` registered, with escalation turned on
/// (inbox `triage`) or explicitly off.
fn core(base: &str, asker: &Registration, on: bool) -> (Arc<Core>, tempfile::TempDir) {
    core_with(base, asker, on, crate::relay::daemon::Plugins::default())
}

/// `core`, built with `plugins`.
pub(crate) fn core_with(
    base: &str,
    asker: &Registration,
    on: bool,
    plugins: crate::relay::daemon::Plugins,
) -> (Arc<Core>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let core = core_in(temp.path(), base, asker, on, plugins);
    (core, temp)
}

fn asked(input: &Value) -> Asked<'_> {
    Asked {
        questions: text::claude_questions(input),
        input,
        cwd: "",
        via: Via::Session,
    }
}

#[tokio::test]
async fn off_the_question_is_asked_as_it_would_be() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-off",
        Target::new(SessionKind::ClaudeTerminal, "sess-off"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, false);
    let escalation = core.escalate_question(&asker, asked(&input())).await;
    assert_eq!(escalation.response(), json!({"escalated": false}));
    assert!(hits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn on_the_question_goes_to_the_inbox_once() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-on",
        Target::new(SessionKind::ClaudeTerminal, "sess-on"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let question = input();
    let escalation = core.escalate_question(&asker, asked(&question)).await;
    let Escalation::Sent { reference, inbox } = escalation.clone() else {
        panic!("{escalation:?}");
    };
    assert_eq!(inbox, "triage");
    let response = escalation.response();
    assert_eq!(response["escalated"], true);
    assert_eq!(response["ref"], reference.as_str());
    assert_eq!(response["inbox"], "triage");
    assert_eq!(
        response["reason"],
        format!(
            "Sent to @triage over Agent Relay as question {reference}; keep working on what does \
not depend on it and act on the reply when it arrives as a message. It expires in 30 min."
        )
    );
    let sent: Vec<String> = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("POST /v1/dm"))
        .cloned()
        .collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let key = format!("question-sess-on-{}-{reference}", input_hash(&question));
    assert!(sent[0].contains(&format!("key={key}")), "{}", sent[0]);
    assert!(sent[0].contains(&format!(
        "[Question {reference} from @asker-on on Test Desk.local]"
    )));
    assert!(sent[0].contains("\"to\":\"triage\""), "{}", sent[0]);
    // The hook firing again for the same question sends nothing more.
    let again = core.escalate_question(&asker, asked(&question)).await;
    assert_eq!(again, Escalation::Sent { reference, inbox });
    let dms = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("POST /v1/dm"))
        .count();
    assert_eq!(dms, 1);
}

#[tokio::test]
async fn a_question_that_cannot_be_sent_says_why() {
    let (base, _hits) = relaycast(true);
    let asker = registration(
        "asker-refused",
        Target::new(SessionKind::ClaudeTerminal, "sess-refused"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let question = input();
    let escalation = core.escalate_question(&asker, asked(&question)).await;
    let response = escalation.response();
    assert_eq!(response["escalated"], false);
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .starts_with("the question was not sent to @triage"),
        "{response}"
    );
    // Nothing is left open: the hook lets the dialog through.
    assert_eq!(escalated("sess-refused", &question), None);
    // An inbox no agent holds, or an agent that is not registered.
    core.store
        .remember(|store| store.extras.question_escalation_inbox = Some("nobody".into()))
        .unwrap();
    let response = core
        .escalate_question(&asker, asked(&question))
        .await
        .response();
    assert_eq!(response["error"], "no agent is named @nobody");
    let stranger = registration(
        "stranger",
        Target::new(SessionKind::ClaudeTerminal, "sess-stranger"),
        &base,
    );
    let response = core
        .escalate_question(&stranger, asked(&question))
        .await
        .response();
    assert_eq!(response["error"], "@stranger is not registered");
}

/// A direct message from the agent `sender_id` names (`agent-<name>`), at
/// its address `<name>@desk`.
fn reply(id: &str, sender_id: &str, text: &str) -> Delivery {
    let name = sender_id.trim_start_matches("agent-");
    Delivery {
        id: id.into(),
        message_id: id.into(),
        reason: Some("dm".into()),
        sender: Some(name.into()),
        sender_id: Some(sender_id.into()),
        sender_address: Some(format!("{name}@desk")),
        text: Some(text.into()),
        ..Delivery::default()
    }
}

#[tokio::test]
async fn a_spawned_codex_question_is_answered_by_the_inbox() {
    let (base, hits) = relaycast(false);
    let thread = "019a0000-0000-7000-8000-00000000c0de";
    let asker = registration(
        "asker-codex",
        Target::new(SessionKind::Codex, thread),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let notice = drive::open_request(
        thread,
        json!({"id": 7, "method": "item/tool/requestUserInput", "params": {
            "threadId": thread, "turnId": "t", "itemId": "i",
            "questions": [{"id": "db", "header": "Database", "question": "Which?",
                "options": [{"label": "Postgres", "description": ""},
                            {"label": "SQLite", "description": ""}]}],
        }}),
    );
    assert!(core.escalate_codex_question(&asker, &notice).await);
    // Escalated: it is not forwarded as an approval request too.
    assert!(drive::unforwarded(thread).is_empty());
    let reference = records()
        .iter()
        .find(|(_, record)| record.target.id == thread)
        .map(|(reference, _)| reference.clone())
        .unwrap();
    let token = Secret::new("at_live_asker");
    let acting = (base.as_str(), &token);
    // Anyone else is refused, and nothing is answered.
    let wrong = reply("d-wrong", "agent-mallory", &format!("answer {reference} 1"));
    assert!(matches!(
        core.question_reply(&asker, &wrong, acting).await,
        OwnerReply::Settled(_)
    ));
    assert_eq!(drive::recorded_answer(&notice.reference), None);
    // The inbox's answer is the request's result, and the inbox hears so.
    let right = reply("d-right", "agent-triage", &format!("Answer {reference}: 2"));
    assert!(matches!(
        core.question_reply(&asker, &right, acting).await,
        OwnerReply::Settled(_)
    ));
    assert_eq!(
        drive::recorded_answer(&notice.reference),
        Some(json!({"answers": {"db": {"answers": ["SQLite"]}}}))
    );
    // A second answer finds it answered; a message that is no answer is
    // not one.
    let late = reply("d-late", "agent-triage", &format!("answer {reference} 1"));
    assert!(matches!(
        core.question_reply(&asker, &late, acting).await,
        OwnerReply::Settled(_)
    ));
    let chat = reply("d-chat", "agent-triage", "thanks");
    assert!(matches!(
        core.question_reply(&asker, &chat, acting).await,
        OwnerReply::NotOne
    ));
    let replies: Vec<String> = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.contains("key=question-reply-"))
        .cloned()
        .collect();
    assert_eq!(replies.len(), 3, "{replies:?}");
    // The refusal goes to the sender's address and does not name the inbox.
    assert!(
        replies[0].contains("Only the agent question")
            && replies[0].contains("\"address\":\"mallory@desk\"")
            && !replies[0].contains("triage"),
        "{}",
        replies[0]
    );
    assert!(replies[1].contains("\"address\":\"triage@desk\""));
    assert!(replies[1].contains(&format!(
        "Answer to question {reference} delivered to @asker-codex."
    )));
    assert!(replies[2].contains("was already answered"));
}

/// Each record is sent under a key of its own; a send whose outcome is
/// unknown keeps its record unsent, not answerable, and the same question
/// asked again is sent under the same key, so Relaycast keeps one message.
#[tokio::test]
async fn a_send_that_timed_out_is_kept_and_sent_again_under_its_key() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(HANG));
    let (base, hits) = relaycast_in(mode.clone());
    let asker = registration(
        "asker-timeout",
        Target::new(SessionKind::ClaudeTerminal, "sess-timeout"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let question = input();
    let late = core
        .escalate_question_within(&asker, asked(&question), Duration::from_millis(500))
        .await;
    let response = late.response();
    assert_eq!(response["escalated"], false, "{response}");
    assert_eq!(
        response["reason"],
        "the question was not sent within 500ms; ask it here instead"
    );
    // Kept unsent: the hook lets the dialog through, and an answer to the
    // message that may have gone out is refused.
    assert_eq!(escalated("sess-timeout", &question), None);
    let (reference, state) = records()
        .iter()
        .find(|(_, record)| record.target.id == "sess-timeout")
        .map(|(reference, record)| (reference.clone(), record.state))
        .unwrap();
    assert_eq!(state, State::Unsent);
    mode.store(ACCEPT, std::sync::atomic::Ordering::SeqCst);
    let token = Secret::new("at_live_asker");
    let acting = (base.as_str(), &token);
    let answer = reply(
        "d-timeout",
        "agent-triage",
        &format!("answer {reference} 1"),
    );
    let OwnerReply::Settled(detail) = core.question_reply(&asker, &answer, acting).await else {
        panic!("a late answer is refused");
    };
    assert!(detail.contains("is not open"), "{detail}");
    // Asked again, it is sent again under the same reference and key.
    let again = core.escalate_question(&asker, asked(&question)).await;
    assert!(
        matches!(&again, Escalation::Sent { reference: sent, .. } if *sent == reference),
        "{again:?}"
    );
    let key = format!(
        "key=question-sess-timeout-{}-{reference}",
        input_hash(&question)
    );
    let dms: Vec<String> = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("POST /v1/dm") && hit.contains("[Question"))
        .cloned()
        .collect();
    assert_eq!(dms.len(), 2, "{dms:?}");
    assert!(dms.iter().all(|dm| dm.contains(&key)), "{dms:?}");
    assert!(escalated("sess-timeout", &question).is_some());
}

#[test]
fn only_a_send_that_may_have_arrived_is_kept() {
    use relaycast::RelayError;
    assert!(outcome_unknown(&RelayError::api("internal", "boom", 500)));
    assert!(outcome_unknown(&RelayError::api("timeout", "slow", 408)));
    assert!(outcome_unknown(&RelayError::InvalidResponse("cut".into())));
    assert!(!outcome_unknown(&RelayError::api("forbidden", "no", 403)));
    assert!(!outcome_unknown(&RelayError::api(
        "rate_limited",
        "later",
        429
    )));
    assert!(!outcome_unknown(&RelayError::NotConnected));
}

/// `answer q…` is an answer only while escalation is on and the session
/// has a record of that reference; otherwise it is an ordinary message.
#[tokio::test]
async fn an_answer_to_no_question_here_passes_through() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-pass",
        Target::new(SessionKind::ClaudeTerminal, "sess-pass"),
        &base,
    );
    let (reference, _) = reserved(&asker, "question-sess-pass-1");
    let token = Secret::new("at_live_asker");
    let acting = (base.as_str(), &token);
    let answer = reply("d-pass", "agent-triage", &format!("answer {reference} 1"));
    // Off: even a question this session asked is not answered this way.
    let (off, _off_temp) = core(&base, &asker, false);
    assert!(matches!(
        off.question_reply(&asker, &answer, acting).await,
        OwnerReply::NotOne
    ));
    // On: a reference this session has no record of, or another session's.
    let (on, _on_temp) = core(&base, &asker, true);
    let unknown = reply("d-unknown", "agent-triage", "answer q00000000 1");
    assert!(matches!(
        on.question_reply(&asker, &unknown, acting).await,
        OwnerReply::NotOne
    ));
    let other = registration(
        "other-pass",
        Target::new(SessionKind::ClaudeTerminal, "sess-other-pass"),
        &base,
    );
    assert!(matches!(
        on.question_reply(&other, &answer, acting).await,
        OwnerReply::NotOne
    ));
    assert!(hits.lock().unwrap().is_empty(), "nobody is told anything");
}

/// While an answer is being delivered, a second answer waits and the
/// expiry timer leaves it to the delivery.
#[tokio::test]
async fn an_answer_being_delivered_is_not_delivered_twice() {
    let (base, _hits) = relaycast(false);
    let asker = registration(
        "asker-twice",
        Target::new(SessionKind::ClaudeTerminal, "sess-twice"),
        &base,
    );
    let (reference, _) = reserved(&asker, "question-sess-twice-1");
    assert!(check(&reference, &asker, Some("agent-triage"), "1").is_ok());
    assert_eq!(
        check(&reference, &asker, Some("agent-triage"), "2").unwrap_err(),
        Unchecked::Delivering
    );
    // A reply arriving meanwhile is not saved, so it is read again later.
    let (core, _temp) = core(&base, &asker, true);
    let token = Secret::new("at_live_asker");
    let second = reply("d-twice", "agent-triage", &format!("answer {reference} 2"));
    assert!(matches!(
        core.question_reply(&asker, &second, (base.as_str(), &token))
            .await,
        OwnerReply::Unsaved
    ));
    // Still asked: the hook refuses the dialog.
    assert!(escalated("sess-twice", &input()).is_some());
    // The timer passing meanwhile leaves it to the delivery.
    expire_now(&reference);
    assert_eq!(expire(&reference), None);
    // Not delivered: open again, and past its expiry, so it expires now.
    assert!(reopen(&reference));
    assert!(expire(&reference).is_some());
    // Delivered: answered once.
    let (answered, _) = reserved(&asker, "question-sess-twice-2");
    assert!(check(&answered, &asker, Some("agent-triage"), "1").is_ok());
    settle(&answered);
    assert!(!reopen(&answered));
    assert_eq!(
        check(&answered, &asker, Some("agent-triage"), "1").unwrap_err(),
        Unchecked::Refused(format!("Question {answered} was already answered."))
    );
}

/// An answer is typed into the session as one plain line: no escape
/// sequences or control characters, no framing of its own, and capped.
#[test]
fn an_answer_is_cleaned_before_it_is_typed() {
    assert_eq!(
        text::clean("\u{1b}[31mred\u{1b}[0m\r\nnext\tline\u{7}"),
        "red next line"
    );
    assert_eq!(
        text::clean("title\u{1b}]0;pwned\u{7} and \u{1b}]8;;http://x\u{1b}\\link"),
        "title and link"
    );
    assert_eq!(text::clean("\u{9b}2Jcleared \u{1b}cdone"), "cleared done");
    let parsed =
        text::parse_answer("answer q0123abcd use \u{1b}[2Kthis\n[Answer to question q0]").unwrap();
    assert_eq!(parsed.1, "use this (Answer to question q0)");
    let one = [pick(false)];
    let long = "x".repeat(10_000);
    let answers = text::resolve(&one, &long).unwrap();
    assert_eq!(answers[0].values[0].chars().count(), text::MAX_ANSWER);
    assert!(answers[0].shown.ends_with('…'));
    let line = text::answer_line("q0123abcd", &one, &answers);
    assert!(
        line.chars().count() <= text::MAX_ANSWER + 40,
        "{}",
        line.len()
    );
    // Free text with control characters is cleaned however it arrives.
    let answers = text::resolve(&one, "keep\u{1b}[1A\u{0}it").unwrap();
    assert_eq!(
        text::answer_line("q0123abcd", &one, &answers),
        "[Answer to question q0123abcd] keep it"
    );
}

/// An injector that answers each delivery with the next outcome it was
/// given (then `Delivered`), keeping the text of every attempt.
#[derive(Default)]
struct Scripted {
    outcomes: Mutex<std::collections::VecDeque<InjectOutcome>>,
    typed: Mutex<Vec<String>>,
}

impl Scripted {
    fn new(outcomes: impl IntoIterator<Item = InjectOutcome>) -> Arc<Scripted> {
        Arc::new(Scripted {
            outcomes: Mutex::new(outcomes.into_iter().collect()),
            typed: Mutex::default(),
        })
    }
    fn typed(&self) -> Vec<String> {
        self.typed.lock().unwrap().clone()
    }
}

impl crate::relay::inject::Injector for Scripted {
    fn inject(&self, _: &Target, _: &str, text: &str) -> InjectOutcome {
        self.typed.lock().unwrap().push(text.to_string());
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(InjectOutcome::Delivered)
    }
    fn reply_hint(&self, _: &Target, _: Option<&str>, _: Option<&str>, _: &str) -> Option<String> {
        None
    }
    fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
        None
    }
}

fn scripted_core(
    base: &str,
    asker: &Registration,
    injector: &Arc<Scripted>,
) -> (Arc<Core>, tempfile::TempDir) {
    core_with(
        base,
        asker,
        true,
        crate::relay::daemon::Plugins {
            injector: injector.clone(),
            ..crate::relay::daemon::Plugins::default()
        },
    )
}

fn state_of(reference: &str) -> Option<State> {
    records().get(reference).map(|record| record.state)
}

fn replies_to_inbox(hits: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    hits.lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.contains("key=question-reply-"))
        .cloned()
        .collect()
}

/// A Claude that is working, or waiting on a request, takes no input: the
/// answer is kept, not reported delivered, and typed once it is idle.
#[tokio::test]
async fn a_busy_claude_gets_the_answer_once_it_is_idle() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-busy",
        Target::new(SessionKind::ClaudeTerminal, "sess-busy"),
        &base,
    );
    let (reference, _) = reserved(&asker, "question-sess-busy-1");
    let injector = Scripted::new([InjectOutcome::WaitingForTurn(
        "Claude is finishing its current turn".into(),
    )]);
    let (core, _temp) = scripted_core(&base, &asker, &injector);
    let token = Secret::new("at_live_asker");
    let acting = (base.as_str(), &token);
    let answer = reply("d-busy", "agent-triage", &format!("answer {reference} 1"));
    assert!(matches!(
        core.question_reply(&asker, &answer, acting).await,
        OwnerReply::Unsaved
    ));
    assert_eq!(state_of(&reference), Some(State::Open));
    assert!(
        replies_to_inbox(&hits).is_empty(),
        "nothing is reported yet"
    );
    assert!(!core.store.read(|store| store.was_injected("d-busy")));
    // Read again on the next pass, once Claude is idle: typed, and settled.
    let OwnerReply::Settled(detail) = core.question_reply(&asker, &answer, acting).await else {
        panic!("delivered on the next pass");
    };
    assert!(detail.ends_with("answered"), "{detail}");
    assert_eq!(state_of(&reference), Some(State::Answered));
    let typed = injector.typed();
    assert_eq!(typed.len(), 2, "{typed:?}");
    assert!(
        typed.iter().all(|line| line.contains("Postgres")),
        "{typed:?}"
    );
    let replies = replies_to_inbox(&hits);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert!(
        replies[0].contains("delivered to @asker-busy"),
        "{}",
        replies[0]
    );
}

/// An answer that may or may not have arrived is never typed again, and the
/// inbox is not told it was delivered.
#[tokio::test]
async fn an_answer_in_doubt_is_not_reported_delivered_or_typed_again() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-doubt",
        Target::new(SessionKind::ClaudeTerminal, "sess-doubt"),
        &base,
    );
    let (reference, _) = reserved(&asker, "question-sess-doubt-1");
    let injector = Scripted::new([InjectOutcome::InDoubt("cut off".into())]);
    let (core, _temp) = scripted_core(&base, &asker, &injector);
    let token = Secret::new("at_live_asker");
    let acting = (base.as_str(), &token);
    let answer = reply("d-doubt", "agent-triage", &format!("answer {reference} 1"));
    assert!(matches!(
        core.question_reply(&asker, &answer, acting).await,
        OwnerReply::Settled(_)
    ));
    let replies = replies_to_inbox(&hits);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert!(
        replies[0].contains("may not have reached @asker-doubt")
            && !replies[0].contains("delivered to"),
        "{}",
        replies[0]
    );
    // A second answer is not typed.
    let again = reply(
        "d-doubt-2",
        "agent-triage",
        &format!("answer {reference} 2"),
    );
    assert!(matches!(
        core.question_reply(&asker, &again, acting).await,
        OwnerReply::Settled(_)
    ));
    assert_eq!(injector.typed().len(), 1);
}

/// Two hook calls for the same question at once send it once, and a send
/// finishing late never opens a question that was answered meanwhile.
#[tokio::test]
async fn the_same_question_asked_twice_at_once_is_sent_once() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(SLOW));
    let (base, hits) = relaycast_in(mode);
    let asker = registration(
        "asker-race",
        Target::new(SessionKind::ClaudeTerminal, "sess-race"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let question = input();
    let (first, second) = tokio::join!(
        core.escalate_question(&asker, asked(&question)),
        core.escalate_question(&asker, asked(&question)),
    );
    let Escalation::Sent { reference, .. } = &first else {
        panic!("{first:?}");
    };
    assert_eq!(first, second);
    let dms = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("POST /v1/dm"))
        .count();
    assert_eq!(dms, 1, "one message for one question");
    // A late `opened` (a send that finished after the answer) does nothing.
    assert!(check(reference, &asker, Some("agent-triage"), "1").is_ok());
    settle(reference);
    opened(reference);
    assert_eq!(state_of(reference), Some(State::Answered));
}

/// A record kept unsent is sent by one caller at a time.
#[test]
fn an_unsent_record_is_sent_by_one_caller_at_a_time() {
    let asker = registration(
        "asker-inflight",
        Target::new(SessionKind::ClaudeTerminal, "sess-inflight"),
        "https://cast.test",
    );
    let Some(Reserved::Send { reference, .. }) =
        reserve(record(&asker, "question-sess-inflight-1"))
    else {
        panic!("reserved");
    };
    assert!(
        !matches!(
            reserve(record(&asker, "question-sess-inflight-1")),
            Some(Reserved::Send { .. })
        ),
        "a second caller does not send {reference} while it is being sent"
    );
}

/// The same Claude session removed and added again is another agent: its
/// question is sent again for it, not suppressed by the old agent's.
#[tokio::test]
async fn a_session_added_again_asks_as_its_new_agent() {
    let (base, hits) = relaycast(false);
    let target = Target::new(SessionKind::ClaudeTerminal, "sess-readded");
    let old = registration("asker-readded", target.clone(), &base);
    let question = input();
    let base_key = format!("question-sess-readded-{}", input_hash(&question));
    let (old_reference, _) = reserved(&old, &base_key);
    let mut new = old.clone();
    new.agent_id = "agent-asker-readded-2".into();
    let (core, _temp) = core(&base, &new, true);
    let escalation = core.escalate_question(&new, asked(&question)).await;
    let Escalation::Sent { reference, .. } = escalation else {
        panic!("{escalation:?}");
    };
    assert_ne!(reference, old_reference);
    assert!(known(&reference, &new));
    assert_eq!(
        hits.lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.starts_with("POST /v1/dm"))
            .count(),
        1
    );
    // The old agent's question no longer stands for the session.
    let reason = escalated("sess-readded", &question).unwrap();
    assert!(reason.contains(&reference), "{reason}");
}

/// A Codex answer whose record could not be saved is still the request's
/// result: the redelivery finds it handled, and Codex has its answer.
#[tokio::test]
async fn a_codex_answer_survives_a_failed_save() {
    let (base, hits) = relaycast(false);
    let thread = "019a0000-0000-7000-8000-00000000c0df";
    let asker = registration(
        "asker-codex-save",
        Target::new(SessionKind::Codex, thread),
        &base,
    );
    let (core, temp) = core(&base, &asker, true);
    let notice = drive::open_request(
        thread,
        json!({"id": 8, "method": "item/tool/requestUserInput", "params": {
            "threadId": thread, "turnId": "t", "itemId": "i",
            "questions": [{"id": "db", "header": "Database", "question": "Which?",
                "options": [{"label": "Postgres", "description": ""},
                            {"label": "SQLite", "description": ""}]}],
        }}),
    );
    assert!(core.escalate_codex_question(&asker, &notice).await);
    let reference = records()
        .iter()
        .find(|(_, record)| record.target.id == thread)
        .map(|(reference, _)| reference.clone())
        .unwrap();
    // The store can no longer be saved.
    let store = temp
        .path()
        .join("app-data")
        .join(crate::relay::app_store::STORE_FILE);
    std::fs::write(&store, b"not a store").unwrap();
    let token = Secret::new("at_live_asker");
    let acting = (base.as_str(), &token);
    let answer = reply(
        "d-codex-save",
        "agent-triage",
        &format!("answer {reference} 2"),
    );
    let _ = core.question_reply(&asker, &answer, acting).await;
    // Redelivered while the store still cannot be saved: never acknowledged
    // without Codex having the answer.
    let _ = core.question_reply(&asker, &answer, acting).await;
    assert_eq!(
        drive::recorded_answer(&notice.reference),
        Some(json!({"answers": {"db": {"answers": ["SQLite"]}}}))
    );
    assert_eq!(state_of(&reference), Some(State::Answered));
    let replies = replies_to_inbox(&hits);
    assert!(
        replies
            .iter()
            .all(|reply| !reply.contains("already answered")),
        "{replies:?}"
    );
}

/// A late reply that closes an expired question first still leaves the
/// session its expiry notice, given once.
#[test]
fn an_expiry_closed_by_a_late_reply_still_tells_the_session() {
    let asker = registration(
        "asker-late",
        Target::new(SessionKind::ClaudeTerminal, "sess-late"),
        "https://cast.test",
    );
    let (reference, _) = reserved(&asker, "question-sess-late-1");
    expire_now(&reference);
    assert!(check(&reference, &asker, Some("agent-triage"), "1").is_err());
    assert!(expire(&reference).is_some(), "the timer still tells Claude");
    assert_eq!(expire(&reference), None, "once");
}

/// Signed in as the person `owner` (`agent-owner`), whose identity is in the
/// Relaycast at `base`.
struct Owner(String);

impl crate::relay::cloud_session::CloudAccess for Owner {
    fn account(&self) -> Option<crate::relay::cloud_session::CloudAccount> {
        Some(crate::relay::cloud_session::CloudAccount {
            site_url: "https://agentrelay.example".into(),
            workspace_id: "cloud-workspace".into(),
            user_id: Some("user-owner".into()),
        })
    }
    fn agent_owner(&self) -> Option<crate::relay::cloud_session::AgentOwner> {
        None
    }
    fn request(
        &self,
        _: &'static str,
        path: String,
        _: Option<Value>,
    ) -> futures_util::future::BoxFuture<'_, Result<Value, crate::relay::cloud_session::CloudError>>
    {
        let base = self.0.clone();
        Box::pin(async move {
            // A Cloud from before the owner inbox took questions.
            if path.ends_with("/messaging/owner-questions") {
                return Err(crate::relay::cloud_session::CloudError::Status {
                    status: 404,
                    message: None,
                    code: None,
                });
            }
            Ok(if path.ends_with("/messaging/identity/credential") {
                json!({"identity": {"name": "owner", "agentId": "agent-owner",
                    "token": "at_live_owner", "relaycastUrl": base}})
            } else {
                Value::Null
            })
        })
    }
}

/// With no inbox set, the question goes to the owner's person identity only
/// when the asking agent's workspace holds that identity: the name alone,
/// on the same Relaycast origin, may be another workspace's agent.
#[tokio::test]
async fn the_owner_is_the_inbox_only_in_its_own_workspace() {
    for (found, sent) in [("agent-impostor", false), ("agent-owner", true)] {
        let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
        let (base, hits) = relaycast_with(mode, &[("owner", found)]);
        let session = format!("sess-owner-{sent}");
        let asker = registration(
            &format!("asker-owner-{sent}"),
            Target::new(SessionKind::ClaudeTerminal, &session),
            &base,
        );
        let (core, _temp) = core_with(
            &base,
            &asker,
            true,
            crate::relay::daemon::Plugins {
                cloud: Arc::new(Owner(base.clone())),
                ..crate::relay::daemon::Plugins::default()
            },
        );
        core.store
            .remember(|store| store.extras.question_escalation_inbox = None)
            .unwrap();
        let escalation = core.escalate_question(&asker, asked(&input())).await;
        let dms: Vec<String> = hits
            .lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.starts_with("POST /v1/dm"))
            .cloned()
            .collect();
        if sent {
            assert!(
                matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "owner"),
                "{escalation:?}"
            );
            assert_eq!(dms.len(), 1, "{dms:?}");
        } else {
            assert!(
                matches!(&escalation, Escalation::Failed(why) if why.contains("another Relaycast workspace")),
                "{escalation:?}"
            );
            assert!(dms.is_empty(), "nothing reaches @owner there: {dms:?}");
        }
    }
}

/// An agent registered through relaygate keeps no workspace key: the named
/// inbox is found with the agent's own credential, in its own workspace.
#[tokio::test]
async fn a_gate_agent_asks_the_named_inbox() {
    let (base, hits) = relaycast(false);
    let mut asker = registration(
        "asker-gate",
        Target::new(SessionKind::ClaudeTerminal, "sess-gate"),
        &base,
    );
    asker.workspace_key = None;
    let (core, _temp) = core(&base, &asker, true);
    // Without a key, the agent is not taken to be in a keyed workspace.
    assert_eq!(
        core.escalate_question(&asker, asked(&input())).await,
        Escalation::Failed(
            "the asking agent is in a different workspace from the question inbox".into()
        )
    );
    // The daemon's workspace is the gate's: the inbox is found and asked.
    core.workspace.lock().unwrap().as_mut().unwrap().gate_url = Some(base.clone());
    let escalation = core.escalate_question(&asker, asked(&input())).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "triage"),
        "{escalation:?}"
    );
    let lookups: Vec<String> = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("GET /v1/agents/triage"))
        .cloned()
        .collect();
    assert_eq!(lookups.len(), 1, "{lookups:?}");
    // Without a workspace key, with the agent's own credential.
    assert!(
        lookups[0].ends_with("auth=Bearer at_live_asker"),
        "{lookups:?}"
    );
}

/// Hosted Relaycast reads agents only with the workspace key: the named
/// inbox is looked up with it, never with the asking agent's token.
#[tokio::test]
async fn the_named_inbox_is_looked_up_with_the_workspace_key() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-keyed",
        Target::new(SessionKind::ClaudeTerminal, "sess-keyed"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let escalation = core.escalate_question(&asker, asked(&input())).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "triage"),
        "{escalation:?}"
    );
    let lookups: Vec<String> = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("GET /v1/agents/triage"))
        .cloned()
        .collect();
    assert_eq!(lookups.len(), 1, "{lookups:?}");
    assert!(
        lookups[0].ends_with("auth=Bearer rk_live_test"),
        "{lookups:?}"
    );
}

/// Escalation is on unless turned off: a store that never set it sends the
/// question to the inbox, and only an explicit off asks it in the session.
#[tokio::test]
async fn unset_escalation_is_on() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-unset",
        Target::new(SessionKind::ClaudeTerminal, "sess-unset"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    core.store
        .remember(|store| store.extras.question_escalation = None)
        .unwrap();
    assert!(core.store.read(settings::on));
    let question = input();
    let escalation = core.escalate_question(&asker, asked(&question)).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "triage"),
        "{escalation:?}"
    );
    assert!(escalated("sess-unset", &question).is_some());
    let dms = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("POST /v1/dm"))
        .count();
    assert_eq!(dms, 1);
}

/// What the question hook prints for `response`, served as the route
/// serves it: `{"ok":true,"data":…}` with 200.
fn hook_prints(escalation: &Escalation) -> Value {
    let body = json!({"ok": true, "data": escalation.response()});
    crate::relay::claude::session_hook::question_hook_output(200, body.to_string().as_bytes())
}

/// With escalation on by default, a question that is not delivered is
/// asked in the session exactly as with escalation off: the route answers
/// `escalated: false`, the hook prints `{}`, nothing is left open for the
/// spawned Claude's `can_use_tool` to refuse, and a Codex request is
/// forwarded as any other.
#[tokio::test]
async fn an_undelivered_question_is_asked_in_the_session() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, hits) = relaycast_in(mode.clone());
    let asker = registration(
        "asker-undelivered",
        Target::new(SessionKind::ClaudeTerminal, "sess-undelivered"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    core.store
        .remember(|store| store.extras.question_escalation = None)
        .unwrap();
    let question = input();
    let dms = || {
        hits.lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.starts_with("POST /v1/dm"))
            .count()
    };
    // Explicitly off: the baseline every other case must match.
    let mut off_store = core.store.read(Clone::clone);
    off_store.extras.question_escalation = Some(false);
    assert!(!settings::on(&off_store));
    assert_eq!(hook_prints(&Escalation::Off), json!({}));

    // 1. No questions in the input.
    let empty = json!({"questions": []});
    let none = core
        .escalate_question(
            &asker,
            Asked {
                questions: Vec::new(),
                input: &empty,
                cwd: "",
                via: Via::Session,
            },
        )
        .await;
    assert_eq!(none, Escalation::Off);
    assert_eq!(hook_prints(&none), json!({}));

    // 2. The agent is not registered (no credential).
    let stranger = registration(
        "stranger-undelivered",
        Target::new(SessionKind::ClaudeTerminal, "sess-stranger-undelivered"),
        &base,
    );
    let unregistered = core.escalate_question(&stranger, asked(&question)).await;
    assert!(
        matches!(&unregistered, Escalation::Failed(why) if why.contains("is not registered")),
        "{unregistered:?}"
    );
    assert_eq!(hook_prints(&unregistered), json!({}));

    // 3. No workspace connected (signed out) for a named inbox, and no
    // signed-in account for the owner's inbox.
    let workspace = core.workspace.lock().unwrap().take();
    let signed_out = core.escalate_question(&asker, asked(&question)).await;
    assert_eq!(
        signed_out,
        Escalation::Failed("no workspace is connected".into())
    );
    assert_eq!(hook_prints(&signed_out), json!({}));
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let no_owner = core.escalate_question(&asker, asked(&question)).await;
    assert!(
        matches!(&no_owner, Escalation::Failed(why) if why.starts_with("the owner's identity is unavailable")),
        "{no_owner:?}"
    );
    assert_eq!(hook_prints(&no_owner), json!({}));
    *core.workspace.lock().unwrap() = workspace;

    // 4. The inbox cannot be resolved.
    core.store
        .remember(|store| store.extras.question_escalation_inbox = Some("nobody".into()))
        .unwrap();
    let unresolved = core.escalate_question(&asker, asked(&question)).await;
    assert_eq!(
        unresolved,
        Escalation::Failed("no agent is named @nobody".into())
    );
    assert_eq!(hook_prints(&unresolved), json!({}));
    core.store
        .remember(|store| store.extras.question_escalation_inbox = Some("triage".into()))
        .unwrap();
    assert_eq!(dms(), 0, "nothing was sent so far");

    // 5. The send is refused.
    mode.store(REFUSE, std::sync::atomic::Ordering::SeqCst);
    let refused = core.escalate_question(&asker, asked(&question)).await;
    assert!(
        matches!(&refused, Escalation::Failed(why) if why.starts_with("the question was not sent to @triage")),
        "{refused:?}"
    );
    assert_eq!(hook_prints(&refused), json!({}));

    // 6. The send's outcome is unknown (a server error).
    mode.store(BROKEN, std::sync::atomic::Ordering::SeqCst);
    let unknown = core.escalate_question(&asker, asked(&question)).await;
    assert!(
        matches!(&unknown, Escalation::Failed(why) if why.starts_with("the question may not have reached @triage")),
        "{unknown:?}"
    );
    assert_eq!(hook_prints(&unknown), json!({}));

    // 7. The time limit passes.
    mode.store(HANG, std::sync::atomic::Ordering::SeqCst);
    let late = core
        .escalate_question_within(&asker, asked(&question), Duration::from_millis(300))
        .await;
    assert!(matches!(late, Escalation::TimedOut(_)), "{late:?}");
    assert_eq!(hook_prints(&late), json!({}));

    // None of them left the question open: a spawned Claude's
    // `can_use_tool` for it is forwarded, not refused.
    assert_eq!(escalated("sess-undelivered", &question), None);
}

/// A spawned Codex's question that is not sent within the limit is
/// forwarded as any other request, as with escalation off; one sent is not.
#[tokio::test]
async fn a_codex_question_not_sent_in_time_is_forwarded() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(HANG));
    let (base, _hits) = relaycast_in(mode.clone());
    let thread = "019a0000-0000-7000-8000-0000000071e0";
    let asker = registration(
        "asker-codex-late",
        Target::new(SessionKind::Codex, thread),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    core.store
        .remember(|store| store.extras.question_escalation = None)
        .unwrap();
    let notice = drive::open_request(
        thread,
        json!({"id": 9, "method": "item/tool/requestUserInput", "params": {
            "threadId": thread, "turnId": "t", "itemId": "i",
            "questions": [{"id": "db", "header": "Database", "question": "Which?",
                "options": [{"label": "Postgres", "description": ""}]}],
        }}),
    );
    let started = Instant::now();
    assert!(
        !core
            .escalate_codex_question_within(&asker, &notice, Duration::from_millis(300))
            .await
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "held past the limit"
    );
    // Still waiting to be forwarded, as with escalation off.
    let waiting: Vec<String> = drive::unforwarded(thread)
        .into_iter()
        .map(|notice| notice.reference)
        .collect();
    assert_eq!(waiting, vec![notice.reference.clone()]);
    // A refused send, an unknown outcome and an explicit off forward it too.
    for failing in [REFUSE, BROKEN] {
        mode.store(failing, std::sync::atomic::Ordering::SeqCst);
        assert!(!core.escalate_codex_question(&asker, &notice).await);
        assert_eq!(drive::unforwarded(thread).len(), 1);
    }
    core.store
        .remember(|store| store.extras.question_escalation = Some(false))
        .unwrap();
    assert!(!core.escalate_codex_question(&asker, &notice).await);
    assert_eq!(drive::unforwarded(thread).len(), 1);
    assert!(CODEX_LIMIT < Duration::from_secs(300));
}

/// The question hook's input as Codex 0.154 gives it
/// (`fixtures/questions/codex-0.154-pre-tool-use-request-user-input.json`).
fn codex_hook_fixture() -> Value {
    serde_json::from_str(include_str!(
        "../fixtures/questions/codex-0.154-pre-tool-use-request-user-input.json"
    ))
    .unwrap()
}

/// The `requestUserInput` a spawned Codex raises for the fixture's question
/// when its tool runs (`app-server-protocol` v2 `ToolRequestUserInputParams`).
fn codex_request_for(thread: &str, id: u64) -> Value {
    json!({"id": id, "method": "item/tool/requestUserInput", "params": {
        "threadId": thread, "turnId": "t", "itemId": "call_question_1",
        "questions": [{"id": "database", "header": "Database",
            "question": "Which database should the service use?",
            "isOther": true, "isSecret": false,
            "options": [{"label": "Postgres", "description": "Shared server"},
                        {"label": "SQLite", "description": "One file"}]}],
    }})
}

/// How many questions were sent: DMs by idempotency key, since the SDK
/// retries a server error under the same key.
pub(crate) fn dm_count(hits: &Arc<Mutex<Vec<String>>>) -> usize {
    hits.lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("POST /v1/dm"))
        .filter_map(|hit| {
            hit.split(" key=")
                .nth(1)?
                .split(' ')
                .next()
                .map(str::to_string)
        })
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

/// Codex's question hook, with escalation on by default: the question goes
/// to the inbox once, the tool call is refused with the reason, and the
/// inbox's answer is typed into the session.
#[tokio::test]
async fn a_codex_hook_question_goes_to_the_inbox() {
    let (base, hits) = relaycast(false);
    let fixture = codex_hook_fixture();
    let thread = fixture["input"]["session_id"].as_str().unwrap();
    let asker = registration(
        "asker-codex-hook",
        Target::new(SessionKind::Codex, thread),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    core.store
        .remember(|store| store.extras.question_escalation = None)
        .unwrap();
    let input = &fixture["input"]["tool_input"];
    let reason = core
        .escalate_codex_hook_question(&asker, "request_user_input", input, "/work/project")
        .await
        .expect("sent");
    assert!(
        reason.starts_with("Sent to @triage over Agent Relay as question q"),
        "{reason}"
    );
    assert_eq!(dm_count(&hits), 1);
    let sent = hits
        .lock()
        .unwrap()
        .iter()
        .find(|hit| hit.starts_with("POST /v1/dm"))
        .cloned()
        .unwrap();
    assert!(
        sent.contains("Which database should the service use?"),
        "{sent}"
    );
    // Asked again by the same turn: the open question, not a second DM.
    let again = core
        .escalate_codex_hook_question(&asker, "request_user_input", input, "/work/project")
        .await;
    assert_eq!(again.as_deref(), Some(reason.as_str()));
    assert_eq!(dm_count(&hits), 1);
    let (reference, via) = records()
        .iter()
        .find(|(_, record)| record.target.id == thread)
        .map(|(reference, record)| (reference.clone(), record.via.clone()))
        .unwrap();
    assert_eq!(via, Via::Session, "the answer is typed into the session");
    assert!(reason.contains(&reference));
    // Codex lets the person type their own answer: free text is taken.
    let questions = text::codex_tool_questions("request_user_input", input).unwrap();
    assert!(questions.iter().all(|question| question.free));
}

/// A question the hook cannot send is asked as usual: the hook answers no
/// reason (Codex runs the tool and shows its dialog), and a spawned Codex's
/// `requestUserInput` that follows goes to the session's owner as any other
/// request, without a second inbox attempt or wait. Off, nothing is sent.
#[tokio::test]
async fn a_codex_hook_question_that_cannot_be_sent_is_asked_once_as_usual() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(REFUSE));
    let (base, hits) = relaycast_in(mode.clone());
    let fixture = codex_hook_fixture();
    let input = fixture["input"]["tool_input"].clone();
    for (n, failing) in [REFUSE, BROKEN, HANG].into_iter().enumerate() {
        mode.store(failing, std::sync::atomic::Ordering::SeqCst);
        let thread = format!("019a0000-0000-7000-8000-0000000071{n:02}");
        let asker = registration(
            &format!("asker-codex-hook-{n}"),
            Target::new(SessionKind::Codex, &thread),
            &base,
        );
        let (core, _temp) = core(&base, &asker, true);
        let before = dm_count(&hits);
        let reason = core
            .escalate_codex_hook_question_within(
                &asker,
                "request_user_input",
                &input,
                "",
                Duration::from_millis(300),
            )
            .await;
        assert_eq!(reason, None, "mode {failing}");
        let attempted = dm_count(&hits);
        assert!(attempted <= before + 1, "one attempt");
        // The tool runs: a spawned Codex raises requestUserInput, which is
        // forwarded, not escalated again.
        let notice = drive::open_request(&thread, codex_request_for(&thread, 40 + n as u64));
        assert!(!core.escalate_codex_question(&asker, &notice).await);
        assert_eq!(dm_count(&hits), attempted, "no second inbox attempt");
        assert_eq!(drive::unforwarded(&thread).len(), 1, "forwarded as usual");
        assert_eq!(
            escalated(&thread, &input),
            None,
            "nothing is left open for the question"
        );
    }
    // Off: the hook answers nothing and sends nothing.
    mode.store(ACCEPT, std::sync::atomic::Ordering::SeqCst);
    let asker = registration(
        "asker-codex-hook-off",
        Target::new(SessionKind::Codex, "019a0000-0000-7000-8000-00000000710f"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, false);
    let before = dm_count(&hits);
    assert_eq!(
        core.escalate_codex_hook_question(&asker, "request_user_input", &input, "")
            .await,
        None
    );
    assert_eq!(dm_count(&hits), before);
}

/// Input that is not `request_user_input`'s, or that names no question,
/// is never escalated: Codex shows whatever it is as usual.
#[tokio::test]
async fn a_codex_hook_input_that_does_not_parse_is_asked_as_usual() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-codex-hook-bad",
        Target::new(SessionKind::Codex, "019a0000-0000-7000-8000-0000000071bb"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    for bad in [
        json!({}),
        json!({"questions": []}),
        json!({"questions": "Which?"}),
        json!({"questions": [{"question": "No id"}]}),
        json!({"command": "ls"}),
    ] {
        assert_eq!(
            core.escalate_codex_hook_question(&asker, "request_user_input", &bad, "")
                .await,
            None,
            "{bad}"
        );
    }
    // A session that is not on the relay is not asked for either.
    let stranger = registration(
        "stranger-codex-hook",
        Target::new(SessionKind::Codex, "019a0000-0000-7000-8000-0000000071cc"),
        &base,
    );
    let input = codex_hook_fixture()["input"]["tool_input"].clone();
    assert_eq!(
        core.escalate_codex_hook_question(&stranger, "request_user_input", &input, "")
            .await,
        None
    );
    assert_eq!(dm_count(&hits), 0);
}

/// A spawner whose agents still run.
struct Running;

impl crate::relay::spawn::launch::Spawner for Running {
    fn available(&self) -> Vec<crate::relay::harness::HarnessId> {
        Vec::new()
    }
    fn launch(
        &self,
        _: &crate::relay::spawn::launch::Launch,
        _: crate::relay::spawn::launch::Started,
    ) -> Result<crate::relay::spawn::launch::Launched, crate::relay::spawn::launch::LaunchError>
    {
        Err(crate::relay::spawn::launch::LaunchError::Unavailable(
            "a test spawner".into(),
        ))
    }
    fn alive(&self, _: &Target, _: Option<&crate::relay::spawn::launch::SpawnedProcess>) -> bool {
        true
    }
    fn stop(&self, _: &Target, _: Option<&crate::relay::spawn::launch::SpawnedProcess>) {}
}

/// `name` spawned here with a process of its own, as a spawned Devin or
/// Claude has.
fn spawned_with_process(name: &str, target: Target, base: &str) -> Registration {
    let mut registration = registration(name, target, base);
    registration.spawn = Some(
        serde_json::from_value(json!({"nodeID": "node-1", "nodeName": "desk",
            "invocationID": format!("inv-{name}"), "harness": "devin",
            "process": {"pid": 4242, "start": 7}}))
        .unwrap(),
    );
    registration
}

/// A spawned agent whose process ended is not told its question expired,
/// whatever its harness, and the inbox's late answer is refused with the
/// question closed; one whose process runs is told.
#[tokio::test]
async fn an_ended_spawned_agent_is_not_told_and_its_late_answer_is_refused() {
    let (base, hits) = relaycast(false);
    let ended = spawned_with_process(
        "asker-ended",
        Target::new(SessionKind::Devin, "spawned-ended"),
        &base,
    );
    let injector = Scripted::new([]);
    // The default spawner answers that nothing it started still runs.
    let (core, _temp) = scripted_core(&base, &ended, &injector);
    let input = input();
    let Escalation::Sent { reference, .. } = core.escalate_question(&ended, asked(&input)).await
    else {
        panic!("sent");
    };
    assert!(core.tell_expired(&ended.target, &reference).await);
    assert!(injector.typed().is_empty(), "an ended agent is not told");
    let token = Secret::new("at_live_asker");
    let answer = reply("d-ended", "agent-triage", &format!("answer {reference} 1"));
    let OwnerReply::Settled(detail) = core
        .question_reply(&ended, &answer, (base.as_str(), &token))
        .await
    else {
        panic!("refused");
    };
    assert!(detail.contains("is closed"), "{detail}");
    assert!(injector.typed().is_empty(), "nothing is typed into it");
    assert_eq!(state_of(&reference), Some(State::Expired));
    assert!(replies_to_inbox(&hits)
        .iter()
        .any(|reply| reply.contains("has ended")));

    let running = spawned_with_process(
        "asker-running",
        Target::new(SessionKind::Devin, "spawned-running"),
        &base,
    );
    let typed = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &running,
        true,
        crate::relay::daemon::Plugins {
            injector: typed.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    let Escalation::Sent { reference, .. } = core.escalate_question(&running, asked(&input)).await
    else {
        panic!("sent");
    };
    assert!(core.tell_expired(&running.target, &reference).await);
    assert_eq!(typed.typed().len(), 1, "a running agent is told");
}

/// Cases 3 and 4 with a Codex target, through the hook's own entry:
/// signed out (no workspace for a named inbox, no account for the owner's)
/// and an inbox that cannot be found each answer no reason, so Codex shows
/// the question.
#[tokio::test]
async fn a_codex_hook_question_is_asked_as_usual_when_signed_out_or_unresolved() {
    let (base, hits) = relaycast(false);
    let input = codex_hook_fixture()["input"]["tool_input"].clone();
    let asker = registration(
        "asker-codex-hook-34",
        Target::new(SessionKind::Codex, "019a0000-0000-7000-8000-0000000071ee"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let workspace = core.workspace.lock().unwrap().take();
    assert_eq!(
        core.escalate_codex_hook_question(&asker, "request_user_input", &input, "")
            .await,
        None
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    assert_eq!(
        core.escalate_codex_hook_question(&asker, "request_user_input", &input, "")
            .await,
        None
    );
    *core.workspace.lock().unwrap() = workspace;
    core.store
        .remember(|store| store.extras.question_escalation_inbox = Some("nobody".into()))
        .unwrap();
    assert_eq!(
        core.escalate_codex_hook_question(&asker, "request_user_input", &input, "")
            .await,
        None
    );
    assert_eq!(dm_count(&hits), 0);
}

/// Devin's question hook, through the route's shared path: the question in
/// Devin's shape goes to the inbox once, and its answer is typed into the
/// session; refused, it is asked in Devin as usual.
#[tokio::test]
async fn a_devin_question_goes_to_the_inbox() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, hits) = relaycast_in(mode.clone());
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/questions/devin-3000.12.57-pre-tool-use-ask-user-question.json"
    ))
    .unwrap();
    let input = fixture["input"]["tool_input"].clone();
    let asker = registration(
        "asker-devin",
        Target::new(SessionKind::Devin, "real-gallium"),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let devin = |input: &Value| Asked {
        questions: text::hook_questions(input),
        input: &fixture["input"]["tool_input"],
        cwd: "",
        via: Via::Session,
    };
    let sent = core.escalate_question(&asker, devin(&input)).await;
    assert!(
        matches!(&sent, Escalation::Sent { inbox, .. } if inbox == "triage"),
        "{sent:?}"
    );
    assert_eq!(dm_count(&hits), 1);
    let dm = hits
        .lock()
        .unwrap()
        .iter()
        .find(|hit| hit.starts_with("POST /v1/dm"))
        .cloned()
        .unwrap();
    assert!(dm.contains("Which auth method should the API use?"), "{dm}");
    // Another session's question, refused by Relaycast: no reason, so
    // Devin's hook prints nothing and Devin shows it.
    mode.store(REFUSE, std::sync::atomic::Ordering::SeqCst);
    let other = registration(
        "asker-devin-2",
        Target::new(SessionKind::Devin, "real-argon"),
        &base,
    );
    let (second, _second_temp) = self::core(&base, &other, true);
    let refused = second.escalate_question(&other, devin(&input)).await;
    let body = json!({"ok": true, "data": refused.response()});
    assert_eq!(
        crate::relay::devin::question_hook_output(200, body.to_string().as_bytes()),
        None
    );
}

/// Copilot's `ask_user` (`fixtures/questions/copilot-1.0.94-...`): sent once
/// to the inbox with its choices; refused, or of another shape, Copilot
/// asks as usual.
#[tokio::test]
async fn a_copilot_question_goes_to_the_inbox() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, hits) = relaycast_in(mode.clone());
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/questions/copilot-1.0.94-pre-tool-use-ask-user.json"
    ))
    .unwrap();
    let args = fixture["input"]["toolArgs"].clone();
    let sid = fixture["input"]["sessionId"].as_str().unwrap();
    let asker = registration(
        "asker-copilot",
        Target::new(SessionKind::Copilot, sid),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let reason = core
        .escalate_copilot_question(&asker, &args, "")
        .await
        .expect("sent");
    assert!(reason.starts_with("Sent to @triage"), "{reason}");
    assert_eq!(dm_count(&hits), 1);
    let dm = hits
        .lock()
        .unwrap()
        .iter()
        .find(|hit| hit.starts_with("POST /v1/dm"))
        .cloned()
        .unwrap();
    assert!(dm.contains("After the deploy"), "{dm}");
    for bad in [
        json!({}),
        json!({"question": ""}),
        json!({"question": "Which?", "choices": [1]}),
        json!({"question": "Which?", "choices": "A"}),
        json!({"question": "Which?", "allowFreeform": "yes"}),
        json!({"message": "Which?"}),
    ] {
        assert_eq!(
            core.escalate_copilot_question(&asker, &bad, "").await,
            None,
            "{bad}"
        );
    }
    assert_eq!(dm_count(&hits), 1);
    mode.store(REFUSE, std::sync::atomic::Ordering::SeqCst);
    let other = registration(
        "asker-copilot-2",
        Target::new(SessionKind::Copilot, "019a0000-0000-7000-8000-00000000c012"),
        &base,
    );
    let (second, _second_temp) = self::core(&base, &other, true);
    assert_eq!(
        second
            .escalate_copilot_question_within(&other, &args, "", Duration::from_millis(300))
            .await,
        None
    );
    let questions = text::copilot_questions(&args).unwrap();
    assert_eq!(questions[0].options.len(), 2);
    assert!(questions[0].free);
}

/// A hook's question in the shared shape.
fn hook_asked(input: &Value) -> Asked<'_> {
    Asked {
        questions: text::hook_questions(input),
        input,
        cwd: "",
        via: Via::Session,
    }
}

/// A spawner whose agents' processes are all running, or none.
struct HostRunning(bool);

impl crate::relay::spawn::launch::Spawner for HostRunning {
    fn available(&self) -> Vec<crate::relay::harness::HarnessId> {
        Vec::new()
    }
    fn launch(
        &self,
        _: &crate::relay::spawn::launch::Launch,
        _: crate::relay::spawn::launch::Started,
    ) -> Result<crate::relay::spawn::launch::Launched, crate::relay::spawn::launch::LaunchError>
    {
        Err(crate::relay::spawn::launch::LaunchError::Unavailable(
            "test".into(),
        ))
    }
    fn alive(
        &self,
        _: &Target,
        process: Option<&crate::relay::spawn::launch::SpawnedProcess>,
    ) -> bool {
        self.0 && process.is_some()
    }
    fn stop(&self, _: &Target, _: Option<&crate::relay::spawn::launch::SpawnedProcess>) {}
}

/// The Devin hooks' setting, turned off since the hook was installed.
struct DevinHooksOff;

impl crate::relay::agents::SettingsExtension for DevinHooksOff {
    fn get(&self) -> Map<String, Value> {
        Map::from_iter([(crate::relay::devin::SETTING.to_string(), json!(false))])
    }
    fn set(&self, _: &str, _: &Value) -> Option<Result<(), String>> {
        None
    }
}

/// A question whose answer could never reach its session is not sent: a
/// Devin session whose delivery hooks were turned off (and that Agent Relay
/// did not spawn), an already-open Grok session
/// Grok no longer lists. It is asked in the session as usual.
#[tokio::test]
async fn a_question_whose_answer_cannot_reach_the_session_is_asked_as_usual() {
    let (base, hits) = relaycast(false);
    let input = json!({"questions": [{"question": "Which?", "options": ["A", "B"]}]});
    let devin = registration(
        "asker-devin-off",
        Target::new(SessionKind::Devin, "real-off"),
        &base,
    );
    let (core, _temp) = core_with(
        &base,
        &devin,
        true,
        crate::relay::daemon::Plugins {
            settings: vec![Arc::new(DevinHooksOff)],
            ..crate::relay::daemon::Plugins::default()
        },
    );
    assert_eq!(
        core.escalate_question(&devin, hook_asked(&input)).await,
        Escalation::Off
    );
    // A Devin this computer spawned is answered through its ACP host: with
    // the delivery hooks off its question goes to the inbox only while the
    // spawner finds that host running, never for a spawn record alone.
    let mut spawned = registration(
        "asker-devin-spawned",
        Target::new(SessionKind::Devin, "real-spawned"),
        &base,
    );
    spawned.spawn = Some(
        serde_json::from_value(json!({"nodeID": "node", "nodeName": "desk",
            "invocationID": "inv", "harness": "devin",
            "process": {"pid": 4242, "start": 7}}))
        .unwrap(),
    );
    let mut no_process = spawned.clone();
    no_process.spawn.as_mut().unwrap().process = None;
    for (asker, running, sent) in [
        (&spawned, true, true),
        (&spawned, false, false),
        (&no_process, true, false),
    ] {
        let (spawned_core, _spawned_temp) = core_with(
            &base,
            asker,
            true,
            crate::relay::daemon::Plugins {
                settings: vec![Arc::new(DevinHooksOff)],
                spawner: Arc::new(HostRunning(running)),
                ..crate::relay::daemon::Plugins::default()
            },
        );
        let escalation = spawned_core
            .escalate_question(asker, hook_asked(&input))
            .await;
        assert_eq!(
            matches!(escalation, Escalation::Sent { .. }),
            sent,
            "running {running}, process {:?}: {escalation:?}",
            asker.spawn.as_ref().unwrap().process
        );
    }
    assert_eq!(dm_count(&hits), 1);
    hits.lock().unwrap().clear();
    let grok = registration(
        "asker-grok-gone",
        Target::new(
            SessionKind::GrokOpen,
            "019a0000-0000-7000-8000-00000000c0d0",
        ),
        &base,
    );
    let (core, _temp) = self::core(&base, &grok, true);
    assert_eq!(
        core.escalate_question(&grok, hook_asked(&input)).await,
        Escalation::Off
    );
    assert_eq!(dm_count(&hits), 0);
}

/// An answer the session only queued (a Devin session whose hooks drain it
/// at its next turn) is not reported delivered: the inbox is told it waits
/// for the session's next turn.
#[tokio::test]
async fn a_queued_answer_is_not_reported_delivered() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-queued",
        Target::new(SessionKind::Devin, "real-queued"),
        &base,
    );
    let (reference, _) = reserved(&asker, "question-real-queued-1");
    let injector = Scripted::new([InjectOutcome::Accepted(
        "in the session's inbox; its next lifecycle hook boundary drains it".into(),
    )]);
    let (core, _temp) = scripted_core(&base, &asker, &injector);
    let token = Secret::new("at_live_asker");
    let answer = reply("d-queued", "agent-triage", &format!("answer {reference} 1"));
    let OwnerReply::Settled(_) = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await
    else {
        panic!("settled");
    };
    let replies = replies_to_inbox(&hits);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert!(!replies[0].contains("delivered to"), "{}", replies[0]);
    assert!(replies[0].contains("next turn"), "{}", replies[0]);
    assert_eq!(
        state_of(&reference),
        Some(State::Answered),
        "not typed again"
    );
}

/// The caps hold on every question shape: Codex's (hook and spawned
/// request) and Copilot's.
#[test]
fn every_question_shape_keeps_the_caps() {
    let codex = |questions: usize, options: usize| {
        json!({"questions": (0..questions).map(|i| json!({"id": format!("q{i}"), "header": "H",
            "question": format!("Q{i}?"),
            "options": (0..options).map(|j| json!({"label": format!("o{j}"), "description": ""}))
                .collect::<Vec<_>>()})).collect::<Vec<_>>()})
    };
    assert!(text::codex_questions(&codex(text::MAX_QUESTIONS, text::MAX_OPTIONS)).is_some());
    assert!(text::codex_questions(&codex(text::MAX_QUESTIONS + 1, 2)).is_none());
    assert!(text::codex_questions(&codex(1, text::MAX_OPTIONS + 1)).is_none());
    assert!(
        text::codex_tool_questions("request_user_input", &codex(text::MAX_QUESTIONS + 1, 2))
            .is_none()
    );
    let copilot = |choices: usize| json!({"question": "Which?", "choices": (0..choices).map(|j| format!("c{j}")).collect::<Vec<_>>()});
    assert!(text::copilot_questions(&copilot(text::MAX_OPTIONS)).is_some());
    assert!(text::copilot_questions(&copilot(text::MAX_OPTIONS + 1)).is_none());
}

/// A question fixture's `input`.
fn question_fixture(text: &str) -> Value {
    serde_json::from_str::<Value>(text).unwrap()["input"].clone()
}

/// The Copilot CLI 1.0.112's `ask_user` (`fixtures/questions/copilot-1.0.112-
/// ...`), captured live: its `elicitation` form, sent to the inbox as one
/// choice that also takes the sender's own words.
#[tokio::test]
async fn a_copilot_cli_form_question_goes_to_the_inbox() {
    let (base, hits) = relaycast(false);
    let input = question_fixture(include_str!(
        "../fixtures/questions/copilot-1.0.112-pre-tool-use-ask-user.json"
    ));
    let args = &input["toolArgs"];
    let asker = registration(
        "asker-copilot-cli",
        Target::new(SessionKind::Copilot, input["sessionId"].as_str().unwrap()),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let reason = core
        .escalate_copilot_question(&asker, args, "/work/project")
        .await
        .expect("sent");
    assert!(reason.starts_with("Sent to @triage"), "{reason}");
    assert_eq!(dm_count(&hits), 1);
    let dm = hits
        .lock()
        .unwrap()
        .iter()
        .find(|hit| hit.starts_with("POST /v1/dm"))
        .cloned()
        .unwrap();
    for part in [
        "Colour: Which colour should the button be?",
        "1. Red",
        "2. Blue",
        "Choose a number, or answer in free text.",
    ] {
        assert!(dm.contains(part), "{part} not in {dm}");
    }
    // The same arguments as a JSON string, as GitHub's hook reference
    // shows `toolArgs`: the open question, not a second message.
    let again = core
        .escalate_copilot_question(&asker, &json!(args.to_string()), "/work/project")
        .await;
    assert_eq!(again, Some(reason));
    assert_eq!(dm_count(&hits), 1);
    let questions = text::copilot_questions(args).unwrap();
    let answers = text::resolve(&questions, "2").unwrap();
    assert_eq!(answers[0].values, vec!["Blue".to_string()]);
}

/// Every field kind the Copilot CLI's `ask_user` form has, from the live
/// four-field capture, and the shapes it never asks, which Copilot keeps.
#[test]
fn copilot_form_fields_become_questions() {
    let input = question_fixture(include_str!(
        "../fixtures/questions/copilot-1.0.112-pre-tool-use-ask-user-form.json"
    ));
    let questions = text::copilot_questions(&input["toolArgs"]).unwrap();
    let by_id = |id: &str| questions.iter().find(|q| q.id == id).unwrap().clone();
    assert_eq!(questions.len(), 4);
    assert!(questions[0]
        .text
        .starts_with("Please provide these project settings.\n"));
    assert!(questions.iter().all(|q| q.free));
    let labels = |q: &Question| {
        q.options
            .iter()
            .map(|c| c.label.clone())
            .collect::<Vec<_>>()
    };
    let platforms = by_id("platforms");
    assert!(platforms.multi);
    assert_eq!(platforms.header, "Platforms");
    assert_eq!(labels(&platforms), ["macOS", "Linux", "Windows"]);
    let cache = by_id("cache");
    assert!(!cache.multi);
    assert_eq!(
        cache.options,
        vec![choice("Yes", "default"), choice("No", "")]
    );
    let name = by_id("name");
    assert!(name.options.is_empty());
    assert_eq!(name.header, "Project name");
    let env = by_id("env");
    assert_eq!(labels(&env), ["Development", "Staging", "Production"]);
    assert_eq!(env.options[1].description, "default");
    // One answer per field, in the order the message lists them.
    let order: Vec<String> = questions.iter().map(|q| q.id.clone()).collect();
    let answer: Vec<&str> = order
        .iter()
        .map(|id| match id.as_str() {
            "platforms" => "1,2",
            "cache" => "2",
            "name" => "relay-hooks",
            _ => "3",
        })
        .collect();
    let answers = text::resolve(&questions, &answer.join("; ")).unwrap();
    let line = text::answer_line("q0000abcd", &questions, &answers);
    for part in [
        "Platforms: 1. macOS, 2. Linux",
        "Enable caching: 2. No",
        "Project name: relay-hooks",
        "Environment: 3. Production",
    ] {
        assert!(line.contains(part), "{part} not in {line}");
    }

    let field = |field: Value| json!({"message": "Which?", "requestedSchema": {"properties": {"f": field}}});
    let one = text::copilot_questions(&field(json!({"type": "integer", "title": "Port"}))).unwrap();
    assert_eq!(
        (one[0].header.as_str(), one[0].text.as_str()),
        ("Port", "Which?")
    );
    let described = text::copilot_questions(&field(
        json!({"type": "string", "description": "Lower case", "oneOf": [{"const": "a", "title": "A"}]}),
    ))
    .unwrap();
    assert_eq!(described[0].text, "Which? (Lower case)");
    assert_eq!(described[0].options, vec![choice("A", "")]);
    let many = |n: usize| {
        let values: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
        field(json!({"type": "string", "enum": values}))
    };
    assert!(text::copilot_questions(&many(text::MAX_OPTIONS)).is_some());
    for bad in [
        many(text::MAX_OPTIONS + 1),
        field(json!({"type": "object"})),
        field(json!({"title": "No type"})),
        field(json!({"type": "string", "enum": [1, 2]})),
        field(json!({"type": "string", "oneOf": [{"title": "No const"}]})),
        field(json!({"type": "array", "items": {"type": "string"}})),
        json!({"message": "Which?", "requestedSchema": {"properties": {}}}),
        json!({"message": "", "requestedSchema": {"properties": {"f": {"type": "string"}}}}),
        json!({"message": "Which?", "mode": "url", "url": "https://example.com",
            "requestedSchema": {"properties": {"f": {"type": "string"}}}}),
        json!({"message": "Which?", "requestedSchema": {"properties":
            (0..=text::MAX_QUESTIONS).map(|i| (format!("f{i}"), json!({"type": "string"})))
                .collect::<serde_json::Map<String, Value>>()}}),
    ] {
        assert_eq!(text::copilot_questions(&bad), None, "{bad}");
    }
    for bad in [json!("not json"), json!("[1]"), json!(7), Value::Null] {
        assert_eq!(text::copilot_args(&bad), None, "{bad}");
    }
    let args = json!({"message": "Which?"});
    assert_eq!(
        text::copilot_args(&json!(args.to_string())),
        Some(args.clone())
    );
    assert_eq!(text::copilot_args(&args), Some(args));
}

/// Codex 0.154 (from its source), 0.170 and 0.179 (captured live) hand
/// `request_user_input` to the PreToolUse hook in one shape; each is read
/// whole, each question taking an answer in the user's own words.
#[test]
fn codex_hook_payloads_keep_their_shape_across_versions() {
    for (version, text) in [
        (
            "0.154",
            include_str!("../fixtures/questions/codex-0.154-pre-tool-use-request-user-input.json"),
        ),
        (
            "0.170",
            include_str!("../fixtures/questions/codex-0.170-pre-tool-use-request-user-input.json"),
        ),
        (
            "0.179",
            include_str!("../fixtures/questions/codex-0.179-pre-tool-use-request-user-input.json"),
        ),
    ] {
        let input = question_fixture(text);
        for key in ["session_id", "turn_id", "cwd"] {
            assert!(input[key].is_string(), "{version}: {key}");
        }
        assert_eq!(input["hook_event_name"], "PreToolUse", "{version}");
        assert_eq!(input["tool_name"], "request_user_input", "{version}");
        let asked = input["tool_input"]["questions"].as_array().unwrap();
        let questions =
            text::codex_tool_questions(input["tool_name"].as_str().unwrap(), &input["tool_input"])
                .unwrap();
        assert_eq!(questions.len(), asked.len(), "{version}");
        for (question, raw) in questions.iter().zip(asked) {
            assert_eq!(question.id, raw["id"].as_str().unwrap(), "{version}");
            assert_eq!(question.text, raw["question"].as_str().unwrap());
            assert_eq!(
                question.options.len(),
                raw["options"].as_array().unwrap().len()
            );
            assert!(question.free && !question.multi, "{version}");
        }
    }
}

/// Codex 0.180's `request_user_input_async` (captured live from an
/// app-server thread) asks `{questions: [{title, options: [label]}]}`: read
/// whole, each question taking an answer in the person's own words. Any
/// other shape is not read, and Codex runs the tool.
#[test]
fn codex_0_180_async_questions_are_read() {
    let input = question_fixture(include_str!(
        "../fixtures/questions/codex-0.180-pre-tool-use-request-user-input-async.json"
    ));
    assert_eq!(input["hook_event_name"], "PreToolUse");
    assert_eq!(input["tool_name"], "request_user_input_async");
    let tool = input["tool_name"].as_str().unwrap();
    assert!(crate::relay::codex::stop_hook::QUESTION_TOOLS.contains(&tool));
    let questions =
        text::codex_tool_questions(input["tool_name"].as_str().unwrap(), &input["tool_input"])
            .unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].text, "Pick a colour?");
    assert_eq!(
        questions[0]
            .options
            .iter()
            .map(|choice| choice.label.as_str())
            .collect::<Vec<_>>(),
        ["Red", "Blue"]
    );
    assert!(questions[0].free && !questions[0].multi);
    // No options: one open question.
    let open =
        text::codex_tool_questions(tool, &json!({"questions": [{"title": "Why?"}]})).unwrap();
    assert!(open[0].options.is_empty() && open[0].free);
    for bad in [
        json!({"questions": []}),
        json!({"questions": [{"title": "  "}]}),
        json!({"questions": [{"title": "Pick?", "options": "Red"}]}),
        json!({"questions": [{"title": "Pick?", "options": [{"x": 1}]}]}),
        json!({"questions": [{"options": ["Red"]}]}),
        json!({"questions": [{"title": "Secret?", "isSecret": true}]}),
        json!({"questions": [{"title": "Normal?"}, {"title": "Secret?", "isSecret": true}]}),
    ] {
        assert!(text::codex_tool_questions(tool, &bad).is_none(), "{bad}");
    }
}

/// The async format may gain an id without becoming a synchronous question.
#[test]
fn codex_async_question_with_id_keeps_its_title_and_choices() {
    let input =
        json!({"questions": [{"id": "q1", "title": "Pick a colour?", "options": ["Red", "Blue"]}]});
    let questions = text::codex_tool_questions("request_user_input_async", &input).unwrap();
    assert_eq!(questions[0].text, "Pick a colour?");
    assert_eq!(
        questions[0]
            .options
            .iter()
            .map(|choice| choice.label.as_str())
            .collect::<Vec<_>>(),
        ["Red", "Blue"]
    );
    assert!(questions[0].free && !questions[0].multi);
    assert!(text::codex_tool_questions("request_user_input", &input).is_none());
    assert!(text::codex_tool_questions("another_tool", &input).is_none());
    let sync =
        json!({"questions": [{"id": "q1", "question": "Sync?", "options": [{"label": "Red"}]}]});
    assert!(text::codex_tool_questions("request_user_input_async", &sync).is_none());
}

#[tokio::test]
async fn the_sync_codex_hook_keeps_its_own_inbox_tool_name() {
    let (base, _hits) = relaycast(false);
    let fixture = codex_hook_fixture();
    let input = &fixture["input"];
    let asker = registration(
        "asker-codex-sync",
        Target::new(SessionKind::Codex, "codex-sync-inbox-source"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "expired"})]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &Scripted::new([]));
    core.escalate_codex_hook_question(
        &asker,
        input["tool_name"].as_str().unwrap(),
        &input["tool_input"],
        "/work/project",
    )
    .await
    .expect("filed");
    let filed = cloud.calls("file");
    assert_eq!(filed.len(), 1);
    assert_eq!(filed[0]["source"]["tool"], "request_user_input");
}

/// Codex 0.180's async question, with nobody named, is filed in the owner's
/// inbox with a severity and its options as choices, and the tapped choice
/// is typed into the session as the person's next message.
#[tokio::test]
async fn a_codex_0_180_async_question_is_filed_in_the_owners_inbox() {
    let (base, hits) = relaycast(false);
    let mut input = question_fixture(include_str!(
        "../fixtures/questions/codex-0.180-pre-tool-use-request-user-input-async.json"
    ));
    input["tool_input"]["questions"][0]["id"] = json!("async-question-1");
    let thread = input["session_id"].as_str().unwrap();
    let asker = registration(
        "asker-codex-async",
        Target::new(SessionKind::Codex, thread),
        &base,
    );
    let cloud = InboxCloud::new([
        json!({"status": "pending"}),
        json!({"data": {"status": "answered", "answer": "Blue", "choice_ids": ["o2"], "choice_id": "o2"}}),
    ]);
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let reason = core
        .escalate_codex_hook_question(
            &asker,
            "request_user_input_async",
            &input["tool_input"],
            "/work/project",
        )
        .await
        .expect("filed");
    assert!(reason.contains("Needs your input"), "{reason}");
    let filed = cloud.calls("file");
    assert_eq!(filed.len(), 1, "{filed:?}");
    let body = &filed[0];
    assert_eq!(body["source"]["tool"], input["tool_name"]);
    assert!(body["question"]
        .as_str()
        .unwrap()
        .starts_with("Pick a colour?"));
    assert_eq!(body["severity"], "blocking");
    assert_eq!(body["choices"][0]["label"], "Red");
    assert_eq!(body["choices"][1]["label"], "Blue");
    let (reference, via) = records()
        .iter()
        .find(|(_, record)| record.target.id == thread)
        .map(|(reference, record)| (reference.clone(), record.via.clone()))
        .unwrap();
    assert_eq!(via, Via::Session, "the answer is typed into the session");
    until("the answer", || !injector.typed().is_empty()).await;
    assert_eq!(
        injector.typed(),
        vec![format!("[Answer to question {reference}] 2. Blue")]
    );
    assert!(
        hits.lock()
            .unwrap()
            .iter()
            .all(|hit| !hit.starts_with("POST /v1/dm")),
        "no direct message"
    );
}

/// Antigravity's `ask_question` (`fixtures/questions/agy-1.6.1-...`, from
/// agy's own hook reference and tool schema): sent once to the inbox, each
/// question with its options and Antigravity's write-in; another shape asks
/// nothing, and Antigravity shows it.
#[tokio::test]
async fn an_antigravity_question_goes_to_the_inbox() {
    let (base, hits) = relaycast(false);
    let input = question_fixture(include_str!(
        "../fixtures/questions/agy-1.6.1-pre-tool-use-ask-question.json"
    ));
    assert_eq!(
        input["toolCall"]["name"],
        crate::relay::antigravity::QUESTION_TOOL
    );
    let args = &input["toolCall"]["args"];
    let asker = registration(
        "asker-agy",
        Target::new(
            SessionKind::Antigravity,
            input["conversationId"].as_str().unwrap(),
        ),
        &base,
    );
    let (core, _temp) = core(&base, &asker, true);
    let reason = core
        .escalate_antigravity_question_within(&asker, args, "/work/project", ROUTE_LIMIT)
        .await
        .expect("sent");
    assert!(reason.starts_with("Sent to @triage"), "{reason}");
    assert_eq!(
        core.escalate_antigravity_question_within(&asker, args, "/work/project", ROUTE_LIMIT)
            .await,
        Some(reason),
        "the open question, not a second message"
    );
    assert_eq!(dm_count(&hits), 1);
    let dm = hits
        .lock()
        .unwrap()
        .iter()
        .find(|hit| hit.starts_with("POST /v1/dm"))
        .cloned()
        .unwrap();
    for part in [
        "(1/2) Which cache should the service use?",
        "2. In-memory",
        "(2/2) Which endpoints should be cached?",
        "Choose one or more (comma-separated numbers), or answer in free text.",
    ] {
        assert!(dm.contains(part), "{part} not in {dm}");
    }
    let questions = text::antigravity_questions(args).unwrap();
    assert!(!questions[0].multi && questions[1].multi);
    assert!(questions.iter().all(|q| q.free));
    let answers = text::resolve(&questions, "1; 1,3").unwrap();
    assert_eq!(answers[1].values, ["GET /items", "GET /orders"]);
    for bad in [
        json!({}),
        json!({"questions": []}),
        json!({"questions": [{"question": "Which?"}]}),
        json!({"questions": [{"question": "Which?", "options": [{"label": "A"}]}]}),
        json!({"questions": [{"question": "", "options": ["A", "B"]}]}),
        json!({"questions": [{"question": "Which?", "options": ["A", "B"], "is_multi_select": "yes"}]}),
    ] {
        assert_eq!(text::antigravity_questions(&bad), None, "{bad}");
        assert_eq!(
            core.escalate_antigravity_question_within(&asker, &bad, "", ROUTE_LIMIT)
                .await,
            None,
            "{bad}"
        );
    }
    assert_eq!(dm_count(&hits), 1);
}

/// A Cloud that serves the owner inbox's question routes: it keeps what was
/// filed and cancelled, and answers each item's read with the next status
/// it was given (the last one from then on).
#[derive(Default)]
struct InboxCloud {
    calls: Mutex<Vec<(String, String, Option<Value>)>>,
    /// Items filed, by idempotency key: filing a key again gives its item.
    keys: Mutex<HashMap<String, String>>,
    /// How many filings file their item but lose the answer on the way.
    lose: std::sync::atomic::AtomicUsize,
    /// The filing of the item whose key ends with this answers after the
    /// delay.
    slow: Option<(String, Duration)>,
    /// How long a cancel takes.
    cancel_delay: Duration,
    reads: Mutex<std::collections::VecDeque<Value>>,
    /// Filing is refused with this, after `file_delay`.
    file_error: Option<crate::relay::cloud_session::CloudError>,
    file_delay: Duration,
    /// The Relaycast origin the owner's person identity is on, for the
    /// direct-message fallback.
    relaycast: String,
    /// Another account signed in (`ws-2`, a new sign-in generation).
    switched: std::sync::atomic::AtomicBool,
    /// A filing made again under a key ending with this waits for a permit.
    refile_gate: Option<(String, Arc<tokio::sync::Semaphore>)>,
    /// Every cancel fails as out of reach while this is set.
    cancel_fails: std::sync::atomic::AtomicBool,
    /// Another account signs in while a read is answered.
    switch_on_read: std::sync::atomic::AtomicBool,
    /// Every read is refused with this, while set.
    read_error: Mutex<Option<crate::relay::cloud_session::CloudError>>,
}

impl InboxCloud {
    fn switch_account(&self) {
        self.switched
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// The first account signs in again.
    fn switch_back(&self) {
        self.switched
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    fn fail_cancels(&self, fail: bool) {
        self.cancel_fails
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }
    fn new(reads: impl IntoIterator<Item = Value>) -> Arc<InboxCloud> {
        Arc::new(InboxCloud {
            reads: Mutex::new(reads.into_iter().collect()),
            ..InboxCloud::default()
        })
    }
    fn refusing(
        relaycast: &str,
        error: Option<crate::relay::cloud_session::CloudError>,
        delay: Duration,
    ) -> Arc<InboxCloud> {
        Arc::new(InboxCloud {
            file_error: error,
            file_delay: delay,
            relaycast: relaycast.into(),
            ..InboxCloud::default()
        })
    }
    /// The bodies of calls of `kind`: `file` (with a question), `read`
    /// (a request id alone) or `cancel`.
    fn calls(&self, kind: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, _, body)| body.clone())
            .filter(|body| kind_of(body) == kind)
            .collect()
    }
    fn paths(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(method, path, _)| format!("{method} {path}"))
            .collect()
    }
}

fn kind_of(body: &Value) -> &'static str {
    if body.get("question").is_some() {
        "file"
    } else if body["cancel"] == true {
        "cancel"
    } else {
        "read"
    }
}

impl crate::relay::cloud_session::CloudAccess for InboxCloud {
    fn account(&self) -> Option<crate::relay::cloud_session::CloudAccount> {
        let switched = self.switched.load(std::sync::atomic::Ordering::SeqCst);
        Some(crate::relay::cloud_session::CloudAccount {
            site_url: "https://agentrelay.example".into(),
            workspace_id: if switched { "ws-2" } else { "ws-1" }.into(),
            user_id: Some(if switched { "user-other" } else { "user-owner" }.into()),
        })
    }
    fn identity_sync_generation(&self) -> u64 {
        u64::from(self.switched.load(std::sync::atomic::Ordering::SeqCst))
    }
    /// As the real session does: refused unless the account and sign-in
    /// it is bound to are still the ones signed in; then `request`.
    fn request_for_account<'a>(
        &'a self,
        account: &'a crate::relay::cloud_session::CloudAccount,
        generation: u64,
        method: &'static str,
        path: String,
        body: Value,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<crate::relay::cloud_http::Answer, crate::relay::cloud_session::CloudError>,
    > {
        Box::pin(async move {
            if self.account().as_ref() != Some(account)
                || self.identity_sync_generation() != generation
            {
                return Err(crate::relay::cloud_session::CloudError::Rejected);
            }
            let body = self.request(method, path, Some(body)).await?;
            Ok(crate::relay::cloud_http::Answer {
                status: 200,
                body,
                retry_after_secs: None,
            })
        })
    }
    fn agent_owner(&self) -> Option<crate::relay::cloud_session::AgentOwner> {
        None
    }
    fn request(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
    ) -> futures_util::future::BoxFuture<'_, Result<Value, crate::relay::cloud_session::CloudError>>
    {
        self.calls
            .lock()
            .unwrap()
            .push((method.into(), path.clone(), body.clone()));
        if path.ends_with("/messaging/identity/credential") {
            let base = self.relaycast.clone();
            return Box::pin(async move {
                Ok(
                    json!({"identity": {"name": "owner", "agentId": "agent-owner",
                    "token": "at_live_owner", "relaycastUrl": base}}),
                )
            });
        }
        let body = body.unwrap_or_default();
        if kind_of(&body) == "file" && (self.file_error.is_some() || !self.file_delay.is_zero()) {
            let (error, delay) = (self.file_error.clone(), self.file_delay);
            return Box::pin(async move {
                tokio::time::sleep(delay).await;
                match error {
                    Some(error) => Err(error),
                    None => Ok(json!({"data": {"request_id": "huq_late0001"}})),
                }
            });
        }
        if kind_of(&body) == "file" {
            let key = body["idempotency_key"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let (id, again) = {
                let mut keys = self.keys.lock().unwrap();
                let again = keys.contains_key(&key);
                let next = format!("huq_item{:04}", keys.len() + 1);
                (keys.entry(key.clone()).or_insert(next).clone(), again)
            };
            let gate = self
                .refile_gate
                .as_ref()
                .filter(|(suffix, _)| again && key.ends_with(suffix.as_str()))
                .map(|(_, gate)| gate.clone());
            let answer = json!({"data": {"request_id": id, "status": "pending"}});
            let lost = self
                .lose
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |left| left.checked_sub(1),
                )
                .is_ok();
            let delay = self
                .slow
                .as_ref()
                .filter(|(suffix, _)| key.ends_with(suffix.as_str()))
                .map(|(_, delay)| *delay)
                .unwrap_or_default();
            return Box::pin(async move {
                tokio::time::sleep(delay).await;
                if let Some(gate) = gate {
                    let _ = gate.acquire().await;
                }
                if lost {
                    return Err(crate::relay::cloud_session::CloudError::Unreachable);
                }
                Ok(answer)
            });
        }
        if kind_of(&body) == "cancel" && self.cancel_fails.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Box::pin(async { Err(crate::relay::cloud_session::CloudError::Unreachable) });
        }
        if kind_of(&body) == "cancel" && !self.cancel_delay.is_zero() {
            let delay = self.cancel_delay;
            return Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(json!({"status": "cancelled"}))
            });
        }
        if kind_of(&body) == "read" {
            if let Some(error) = self.read_error.lock().unwrap().clone() {
                return Box::pin(async move { Err(error) });
            }
        }
        if kind_of(&body) == "read"
            && self
                .switch_on_read
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.switch_account();
        }
        let answer = match kind_of(&body) {
            "read" => {
                let mut reads = self.reads.lock().unwrap();
                if reads.len() > 1 {
                    reads.pop_front().unwrap()
                } else {
                    reads
                        .front()
                        .cloned()
                        .unwrap_or(json!({"status": "pending"}))
                }
            }
            _ => json!({"status": "cancelled"}),
        };
        Box::pin(async move { Ok(answer) })
    }
}

fn inbox_core(
    base: &str,
    asker: &Registration,
    cloud: &Arc<InboxCloud>,
    injector: &Arc<Scripted>,
) -> (Arc<Core>, tempfile::TempDir) {
    let (core, temp) = core_with(
        base,
        asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    // Nobody named: the owner's inbox.
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    (core, temp)
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// With nobody named, a question is filed in the owner's inbox with a
/// severity and its options as choices, proved by the asking agent's own
/// token; the tapped choice is typed into the session, and no direct
/// message is sent.
#[tokio::test]
async fn a_question_is_filed_in_the_owners_inbox_and_its_tapped_answer_typed() {
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-inbox",
        Target::new(SessionKind::ClaudeTerminal, "sess-inbox"),
        &base,
    );
    let cloud = InboxCloud::new([
        json!({"status": "pending"}),
        json!({"data": {"status": "answered", "answer": "SQLite", "choice_ids": ["o2"], "choice_id": "o2"}}),
    ]);
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let escalation = core.escalate_question(&asker, asked(&input())).await;
    let Escalation::Sent { reference, inbox } = &escalation else {
        panic!("{escalation:?}");
    };
    assert_eq!(inbox, owner_inbox::INBOX);
    assert!(reason(inbox, reference).contains("Needs your input"));
    let filed = cloud.calls("file");
    assert_eq!(filed.len(), 1, "{filed:?}");
    assert!(cloud
        .paths()
        .iter()
        .all(|path| path == "POST /workspaces/ws-1/messaging/owner-questions"));
    let body = filed[0].clone();
    assert_eq!(body["severity"], "blocking");
    assert_eq!(
        body["expires_in_minutes"], 29,
        "a minute before the question"
    );
    assert_eq!(body["agent_id"], "agent-asker-inbox");
    assert_eq!(body["agent_token"], "at_live_asker");
    assert_eq!(body["choices"][0]["id"], "o1");
    assert_eq!(body["choices"][0]["label"], "Postgres");
    assert_eq!(body["choices"][1]["label"], "SQLite");
    assert_eq!(body["source"]["harness"], "Claude Code");
    assert_eq!(body["source"]["tool"], "AskUserQuestion");
    let key = body["idempotency_key"].as_str().unwrap();
    assert!(
        key.starts_with("question-") && key.ends_with("-0") && key.len() <= 128,
        "{key}"
    );
    until("the answer", || !injector.typed().is_empty()).await;
    assert_eq!(
        injector.typed(),
        vec![format!("[Answer to question {reference}] 2. SQLite")]
    );
    until("the record settled", || {
        state_of(reference) == Some(State::Answered)
    })
    .await;
    assert!(
        hits.lock()
            .unwrap()
            .iter()
            .all(|hit| !hit.starts_with("POST /v1/dm")),
        "no direct message: {:?}",
        hits.lock().unwrap()
    );
    // Asked again once answered: a new item, not the old one replayed.
    let again = core.escalate_question(&asker, asked(&input())).await;
    assert!(matches!(&again, Escalation::Sent { reference: other, .. } if other != reference));
}

/// A gate-only install files in the inbox too, proved by the agent's
/// relaygate token, which the site checks with relaygate.
#[tokio::test]
async fn a_gate_only_question_is_filed_in_the_inbox() {
    let (base, _hits) = relaycast(false);
    let asker = registration(
        "asker-gate-inbox",
        Target::new(SessionKind::ClaudeTerminal, "sess-gate-inbox"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    core.workspace.lock().unwrap().as_mut().unwrap().gate_url = Some(base.clone());
    assert!(core.delegation_unavailable().is_some(), "gate-only");
    let escalation = core.escalate_question(&asker, asked(&input())).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == owner_inbox::INBOX),
        "{escalation:?}"
    );
    let filed = cloud.calls("file");
    assert_eq!(filed.len(), 1, "{filed:?}");
    assert_eq!(filed[0]["agent_id"], "agent-asker-gate-inbox");
}

/// The same question asked again while it is open is not filed again; a
/// direct message cannot answer an inbox question.
#[tokio::test]
async fn an_open_inbox_question_is_filed_once_and_no_dm_answers_it() {
    let (base, _hits) = relaycast(false);
    let asker = registration(
        "asker-inbox-once",
        Target::new(SessionKind::ClaudeTerminal, "sess-inbox-once"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let first = core.escalate_question(&asker, asked(&input())).await;
    let second = core.escalate_question(&asker, asked(&input())).await;
    let (Escalation::Sent { reference: a, .. }, Escalation::Sent { reference: b, .. }) =
        (&first, &second)
    else {
        panic!("{first:?} {second:?}");
    };
    assert_eq!(a, b);
    assert_eq!(cloud.calls("file").len(), 1);
    let token = Secret::new("at_live_asker");
    let answer = reply("d-inbox-once", "agent-owner", &format!("answer {a} 1"));
    let outcome = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await;
    assert!(!matches!(outcome, OwnerReply::Settled(ref detail) if detail.ends_with("answered")));
    assert_eq!(state_of(a), Some(State::Open));
    assert!(injector.typed().is_empty());
}

/// An item that expires or is cancelled in the inbox closes the question:
/// the session is told to continue without it, once.
#[tokio::test]
async fn an_item_closed_in_the_inbox_tells_the_session_to_go_on() {
    let (base, _hits) = relaycast(false);
    // A spawned Claude whose process runs: a session that is still there.
    let asker = spawned_with_process(
        "asker-inbox-closed",
        Target::new(SessionKind::ClaudeTerminal, "sess-inbox-closed"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "expired"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let Escalation::Sent { reference, .. } = core.escalate_question(&asker, asked(&input())).await
    else {
        panic!("filed");
    };
    until("the session told", || !injector.typed().is_empty()).await;
    assert_eq!(injector.typed(), vec![text::expired_line(&reference)]);
    assert_eq!(state_of(&reference), Some(State::Expired));
    // The item still open is cancelled; the closed one needs nothing.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(injector.typed().len(), 1, "told once");
}

/// An item cancelled in the inbox, whose read the control plane refuses as
/// `question_cancelled` (410), closes the question at once rather than at
/// its expiry; any other refusal of the read is only read again later.
#[tokio::test]
async fn a_read_refused_as_cancelled_tells_the_session_to_go_on() {
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-inbox-gone",
        Target::new(SessionKind::ClaudeTerminal, "sess-inbox-gone"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    *cloud.read_error.lock().unwrap() = Some(crate::relay::cloud_session::CloudError::Status {
        status: 410,
        message: Some("The owner question was cancelled.".into()),
        code: Some("question_cancelled".into()),
    });
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let Escalation::Sent { reference, .. } = core.escalate_question(&asker, asked(&input())).await
    else {
        panic!("filed");
    };
    until("the session told", || !injector.typed().is_empty()).await;
    assert_eq!(injector.typed(), vec![text::expired_line(&reference)]);
    assert_eq!(state_of(&reference), Some(State::Expired));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(injector.typed().len(), 1, "told once");
}

/// A read refused for another reason (here a 410 with no cancelled code,
/// as a proxy might send) leaves the question open, to be read again.
#[tokio::test]
async fn a_read_refused_otherwise_keeps_the_question_open() {
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-inbox-refused",
        Target::new(SessionKind::ClaudeTerminal, "sess-inbox-refused"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    *cloud.read_error.lock().unwrap() = Some(crate::relay::cloud_session::CloudError::Status {
        status: 410,
        message: None,
        code: None,
    });
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let Escalation::Sent { reference, .. } = core.escalate_question(&asker, asked(&input())).await
    else {
        panic!("filed");
    };
    until("a read refused", || !cloud.calls("read").is_empty()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(injector.typed().is_empty(), "not told");
    assert_eq!(state_of(&reference), Some(State::Open));
}

/// Several questions in one call are filed as one item each, answered
/// together; a free-text answer is taken where the question takes words.
#[tokio::test]
async fn several_questions_are_several_items_answered_together() {
    let (base, _hits) = relaycast(false);
    let asker = registration(
        "asker-inbox-many",
        Target::new(SessionKind::ClaudeTerminal, "sess-inbox-many"),
        &base,
    );
    let input = json!({"questions": [
        {"question": "Ship it?", "header": "Ship", "options": [
            {"label": "Yes", "description": ""}, {"label": "No", "description": ""}],
         "multiSelect": false},
        {"question": "Which port?", "header": "Port", "options": [
            {"label": "8080", "description": ""}, {"label": "9090", "description": ""}],
         "multiSelect": false}]});
    let cloud = InboxCloud::new([
        json!({"status": "answered", "choice_ids": ["yes"], "answer": "Yes"}),
        json!({"status": "answered", "choice_ids": ["o2"], "answer": "9090"}),
    ]);
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let asked = Asked {
        questions: text::claude_questions(&input),
        input: &input,
        cwd: "",
        via: Via::Session,
    };
    let Escalation::Sent { reference, .. } = core.escalate_question(&asker, asked).await else {
        panic!("filed");
    };
    let filed = cloud.calls("file");
    assert_eq!(filed.len(), 2);
    let first = filed[0].clone();
    assert_eq!(first["choices"][0]["id"], "yes");
    assert!(first["question"]
        .as_str()
        .unwrap()
        .starts_with("(1 of 2) Ship: Ship it?"));
    until("the answer", || !injector.typed().is_empty()).await;
    assert_eq!(
        injector.typed(),
        vec![format!(
            "[Answer to question {reference}] Ship: 1. Yes; Port: 2. 9090"
        )]
    );
}

/// An inbox that refuses the question (an expired sign-in, a 403, an older
/// route shape) or does not answer in time is no reason to lose it: it goes
/// to the owner as a direct message, as before the inbox took questions.
#[tokio::test]
async fn a_refusing_or_slow_inbox_falls_back_to_a_direct_message() {
    use crate::relay::cloud_session::CloudError;
    let cases = [
        ("rejected", Some(CloudError::Rejected), Duration::ZERO),
        (
            "forbidden",
            Some(CloudError::Status {
                status: 403,
                message: None,
                code: None,
            }),
            Duration::ZERO,
        ),
        (
            "old-shape",
            Some(CloudError::Status {
                status: 422,
                message: None,
                code: None,
            }),
            Duration::ZERO,
        ),
        ("slow", None, Duration::from_millis(600)),
    ];
    for (case, error, delay) in cases {
        let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
        let (base, hits) = relaycast_with(mode, &[("owner", "agent-owner")]);
        let asker = registration(
            &format!("asker-fallback-{case}"),
            Target::new(SessionKind::ClaudeTerminal, format!("sess-fallback-{case}")),
            &base,
        );
        let cloud = InboxCloud::refusing(&base, error, delay);
        let injector = Scripted::new([]);
        let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
        let escalation = core.escalate_question(&asker, asked(&input())).await;
        assert!(
            matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "owner"),
            "{case}: {escalation:?}"
        );
        let dms = hits
            .lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.starts_with("POST /v1/dm"))
            .count();
        assert_eq!(dms, 1, "{case}");
        if case == "slow" {
            // The late item is cancelled once it is filed.
            until("the late item cancelled", || {
                !cloud.calls("cancel").is_empty()
            })
            .await;
            assert_eq!(cloud.calls("cancel")[0]["request_id"], "huq_late0001");
        }
    }
}

/// A spawned Codex's request whose item closes in the inbox is answered
/// with no answers at once, not left waiting for the question's expiry.
#[tokio::test]
async fn a_codex_request_is_released_when_its_item_closes() {
    let (base, _hits) = relaycast(false);
    let thread = "thread-inbox-codex";
    let asker = registration(
        "asker-inbox-codex",
        Target::new(SessionKind::Codex, thread),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "cancelled"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let notice = drive::open_request(
        thread,
        json!({"id": 9, "method": "item/tool/requestUserInput", "params": {
            "threadId": thread, "turnId": "t", "itemId": "i",
            "questions": [{"id": "db", "header": "Database", "question": "Which?",
                "options": [{"label": "Postgres", "description": ""},
                            {"label": "SQLite", "description": ""}]}],
        }}),
    );
    assert!(core.escalate_codex_question(&asker, &notice).await);
    assert_eq!(cloud.calls("file").len(), 1, "filed in the inbox");
    until("the request answered", || {
        drive::recorded_answer(&notice.reference).is_some()
    })
    .await;
    assert_eq!(
        drive::recorded_answer(&notice.reference),
        Some(json!({"answers": {}}))
    );
    assert!(
        injector.typed().is_empty(),
        "a Codex request is answered, not typed"
    );
}

/// A question that just fell back to a direct message is not filed in the
/// inbox by its same ask a moment later: one record, one direct message.
#[tokio::test]
async fn the_same_ask_after_a_fallback_follows_it_to_the_direct_message() {
    use crate::relay::cloud_session::CloudError;
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, hits) = relaycast_with(mode, &[("owner", "agent-owner")]);
    let asker = registration(
        "asker-fell-back",
        Target::new(SessionKind::ClaudeTerminal, "sess-fell-back"),
        &base,
    );
    let cloud = InboxCloud::refusing(
        &base,
        Some(CloudError::Rejected),
        Duration::from_millis(100),
    );
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    // Asked twice at once: the second waits on the first's filing, which
    // the inbox refuses after a moment.
    let input = input();
    let (first, second) = tokio::join!(
        core.escalate_question(&asker, asked(&input)),
        core.escalate_question(&asker, asked(&input)),
    );
    let (Escalation::Sent { reference: a, .. }, Escalation::Sent { reference: b, .. }) =
        (&first, &second)
    else {
        panic!("{first:?} {second:?}");
    };
    assert_eq!(a, b, "the one direct message");
    assert_eq!(cloud.calls("file").len(), 1, "tried in the inbox once");
    let dms = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("POST /v1/dm"))
        .count();
    assert_eq!(dms, 1);
}

/// A spawned Grok's question, in the shape Grok 1.0.116's hook hands it
/// over (`fixtures/questions/grok-1.0.116-...`): it goes to the inbox once
/// with its two questions and their options, and the inbox's answer, the
/// multi-select one with two choices, is handed to the session's message
/// delivery (a stand-in here) as one line naming each choice.
#[tokio::test]
async fn a_grok_question_reaches_the_inbox_and_its_answer_is_handed_on_as_one_line() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/questions/grok-1.0.116-pre-tool-use-ask-user-question.json"
    ))
    .unwrap();
    let input = fixture["input"]["tool_input"].clone();
    let (base, hits) = relaycast(false);
    let asker = registration(
        "asker-grok",
        Target::new(
            SessionKind::Grok,
            fixture["input"]["session_id"].as_str().unwrap(),
        ),
        &base,
    );
    let injector = Scripted::new([]);
    let (core, _temp) = scripted_core(&base, &asker, &injector);
    let escalation = core.escalate_question(&asker, hook_asked(&input)).await;
    let Escalation::Sent { reference, inbox } = escalation else {
        panic!("{escalation:?}");
    };
    assert_eq!(inbox, "triage");
    assert_eq!(dm_count(&hits), 1);
    let sent = hits
        .lock()
        .unwrap()
        .iter()
        .find(|hit| hit.starts_with("POST /v1/dm"))
        .cloned()
        .unwrap();
    for text in ["Which features should I add?", "Billing", "Beacon"] {
        assert!(sent.contains(text), "{text}: {sent}");
    }
    assert!(sent.contains("Choose one or more"), "{sent}");
    let token = Secret::new("at_live_asker");
    let answer = reply(
        "d-grok",
        "agent-triage",
        &format!("answer {reference} 1,3; Atlas"),
    );
    let OwnerReply::Settled(_) = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await
    else {
        panic!("settled");
    };
    let typed = injector.typed();
    assert_eq!(typed.len(), 1, "{typed:?}");
    for choice in ["Auth", "Billing", "Atlas"] {
        assert!(typed[0].contains(choice), "{choice}: {}", typed[0]);
    }
    assert!(!typed[0].contains("Search"), "{}", typed[0]);
    assert_eq!(state_of(&reference), Some(State::Answered));
}

/// `core_with`, in `dir`: a second core in the same `dir` is the first one
/// restarted.
fn core_in(
    dir: &std::path::Path,
    base: &str,
    asker: &Registration,
    on: bool,
    plugins: crate::relay::daemon::Plugins,
) -> Arc<Core> {
    let temp = dir;
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(temp.join("core.sock")).unwrap(),
        home: temp.into(),
        app_data_dir: temp.join("app-data"),
        env: std::collections::BTreeMap::new(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let (core, _signals) = Core::with_plugins(config, plugins);
    *core.workspace.lock().unwrap() = Some(crate::relay::workspace::Workspace {
        key: Secret::new("rk_live_test"),
        base_url: base.into(),
        workspace_id: None,
        source: crate::relay::workspace::WorkspaceSource::Cloud,
        control_url: None,
        gate_url: None,
    });
    let asker = asker.clone();
    core.store
        .remember(|store| {
            store
                .tokens
                .insert(asker.name.clone(), Secret::new("at_live_asker"));
            store.registrations.push(asker);
            if on {
                store.extras.question_escalation = Some(true);
                store.extras.question_escalation_inbox = Some("triage".into());
            } else {
                // Escalation is on unless turned off: off is explicit.
                store.extras.question_escalation = Some(false);
            }
        })
        .unwrap();
    core
}

/// A managed OpenCode server as the injector reads it: its pending
/// questions (`None`: not readable), and the replies it was given.
struct OpenCodeServer {
    pending: Mutex<Option<Vec<Value>>>,
    replies: Mutex<Vec<(String, Value)>>,
    outcome: Mutex<crate::relay::opencode_existing::ReplyOutcome>,
    /// How long each read of the pending questions takes.
    slow: Mutex<Duration>,
}

impl OpenCodeServer {
    fn new() -> Arc<OpenCodeServer> {
        Arc::new(OpenCodeServer {
            pending: Mutex::new(Some(Vec::new())),
            replies: Mutex::default(),
            outcome: Mutex::new(crate::relay::opencode_existing::ReplyOutcome::Taken),
            slow: Mutex::new(Duration::ZERO),
        })
    }
    fn ask(&self, pending: Option<Vec<Value>>) {
        *self.pending.lock().unwrap() = pending;
    }
}

impl crate::relay::inject::Injector for OpenCodeServer {
    fn inject(&self, _: &Target, _: &str, _: &str) -> InjectOutcome {
        InjectOutcome::Delivered
    }
    fn reply_hint(&self, _: &Target, _: Option<&str>, _: Option<&str>, _: &str) -> Option<String> {
        None
    }
    fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
        None
    }
    fn opencode_questions(&self, registration: &Registration) -> Option<Vec<Value>> {
        let slow = *self.slow.lock().unwrap();
        std::thread::sleep(slow);
        // Each session's own questions, from a shared list.
        self.pending.lock().unwrap().clone().map(|pending| {
            pending
                .into_iter()
                .filter(|request| request["sessionID"] == registration.target.id.as_str())
                .collect()
        })
    }
    fn opencode_reply(
        &self,
        _: &Registration,
        request: &str,
        answers: &Value,
        proceed: &(dyn Fn() -> bool + Send + Sync),
    ) -> crate::relay::opencode_existing::ReplyOutcome {
        if !proceed() {
            return crate::relay::opencode_existing::ReplyOutcome::Held;
        }
        self.replies
            .lock()
            .unwrap()
            .push((request.to_string(), answers.clone()));
        *self.outcome.lock().unwrap()
    }
}

/// The no-answer reply is the one a real OpenCode 1.18.31 took, with its
/// turn going on (`fixtures/questions/opencode-1.18.31-question-list.json`).
#[test]
fn the_no_answer_reply_is_the_captured_one() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/questions/opencode-1.18.31-question-list.json"
    ))
    .unwrap();
    assert_eq!(
        fixture["no_answer"]["request"]["answers"],
        json!([[text::NO_ANSWER]])
    );
    assert_eq!(fixture["reject"]["ends_turn"], true);
}

/// The questions `server` was answered with `text::NO_ANSWER`.
fn no_answers(server: &OpenCodeServer) -> Vec<String> {
    server
        .replies
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, answers)| *answers == json!([[text::NO_ANSWER]]))
        .map(|(request, _)| request.clone())
        .collect()
}

/// `registration` as an agent Agent Relay spawned.
fn spawned(mut registration: Registration) -> Registration {
    registration.spawn = Some(
        serde_json::from_value(json!({"nodeID": "node-1", "nodeName": "desk",
            "invocationID": "inv-1", "harness": "opencode"}))
        .unwrap(),
    );
    registration
}

/// OpenCode's pending question for `session`, as `GET /question` lists it
/// (`fixtures/questions/opencode-1.18.31-question-list.json`), under `id`.
fn opencode_request(session: &str, id: &str) -> Value {
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/questions/opencode-1.18.31-question-list.json"
    ))
    .unwrap();
    let mut request = fixture["list"][0].clone();
    request["id"] = json!(id);
    request["sessionID"] = json!(session);
    request
}

fn opencode_core(
    base: &str,
    asker: &Registration,
    server: &Arc<OpenCodeServer>,
) -> (Arc<Core>, tempfile::TempDir) {
    core_with(
        base,
        asker,
        true,
        crate::relay::daemon::Plugins {
            injector: server.clone(),
            ..crate::relay::daemon::Plugins::default()
        },
    )
}

fn reference_for(target: &str) -> String {
    records()
        .iter()
        .find(|(_, record)| record.target.id == target)
        .map(|(reference, _)| reference.clone())
        .unwrap()
}

/// A managed OpenCode question goes to the inbox once and stays in
/// OpenCode's dialog; the inbox's answer is OpenCode's reply, once.
#[tokio::test]
async fn an_opencode_question_is_answered_from_the_inbox_once() {
    let (base, hits) = relaycast(false);
    let session = "ses_oc_answered";
    let asker = registration(
        "asker-oc",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    let (core, _temp) = opencode_core(&base, &asker, &server);
    server.ask(Some(vec![opencode_request(session, "que_oc_1")]));
    core.poll_opencode_questions().await;
    assert!(pending_for_status(&core.store.snapshot())[&asker.target].blocking);
    core.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 1, "once");
    let reference = reference_for(session);
    let dm = hits
        .lock()
        .unwrap()
        .iter()
        .find(|hit| hit.starts_with("POST /v1/dm"))
        .cloned()
        .unwrap();
    assert!(
        dm.contains("Which package managers should CI test?"),
        "{dm}"
    );
    let token = Secret::new("at_live_asker");
    let answer = reply("d-oc", "agent-triage", &format!("answer {reference} 1"));
    let OwnerReply::Settled(_) = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await
    else {
        panic!("answered");
    };
    assert!(!pending_for_status(&core.store.snapshot()).contains_key(&asker.target));
    assert_eq!(
        server.replies.lock().unwrap().as_slice(),
        [("que_oc_1".to_string(), json!([["pnpm"]]))]
    );
    assert_eq!(state_of(&reference), Some(State::Answered));
}

/// The first answer wins: a question answered in OpenCode's own dialog is
/// closed, and the inbox's late answer is refused without touching OpenCode.
/// A read that fails leaves the question as it is.
#[tokio::test]
async fn an_opencode_question_answered_in_the_session_refuses_the_inbox() {
    let (base, hits) = relaycast(false);
    let session = "ses_oc_session";
    let asker = registration(
        "asker-oc-2",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    let (core, _temp) = opencode_core(&base, &asker, &server);
    server.ask(Some(vec![opencode_request(session, "que_oc_2")]));
    core.poll_opencode_questions().await;
    let reference = reference_for(session);
    // Not readable: nothing changes.
    server.ask(None);
    core.poll_opencode_questions().await;
    assert_eq!(state_of(&reference), Some(State::Open));
    // Answered in OpenCode: closed.
    server.ask(Some(Vec::new()));
    core.poll_opencode_questions().await;
    assert_eq!(state_of(&reference), Some(State::Answered));
    let token = Secret::new("at_live_asker");
    let answer = reply("d-oc-2", "agent-triage", &format!("answer {reference} 1"));
    let OwnerReply::Settled(detail) = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await
    else {
        panic!("refused");
    };
    assert!(
        detail.contains("no longer open in the session: it was answered or dismissed there"),
        "{detail}"
    );
    assert!(server.replies.lock().unwrap().is_empty());
    let questions = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("POST /v1/dm") && hit.contains("[Question"))
        .count();
    assert_eq!(questions, 1);
}

/// A reply OpenCode refuses is not tried again: the question stays in its
/// dialog and the inbox is told. A session that left the relay closes its
/// questions. Off, or a question of another shape, sends nothing.
#[tokio::test]
async fn an_opencode_reply_is_one_attempt_and_off_sends_nothing() {
    let (base, hits) = relaycast(false);
    let session = "ses_oc_refused";
    let asker = registration(
        "asker-oc-3",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    let (core, _temp) = opencode_core(&base, &asker, &server);
    server.ask(Some(vec![opencode_request(session, "que_oc_3")]));
    core.poll_opencode_questions().await;
    let reference = reference_for(session);
    *server.outcome.lock().unwrap() = crate::relay::opencode_existing::ReplyOutcome::Refused;
    let token = Secret::new("at_live_asker");
    let answer = reply("d-oc-3", "agent-triage", &format!("answer {reference} 2"));
    let OwnerReply::Settled(detail) = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await
    else {
        panic!("refused");
    };
    assert!(detail.contains("still open in the session"), "{detail}");
    let again = reply("d-oc-3b", "agent-triage", &format!("answer {reference} 1"));
    let _ = core
        .question_reply(&asker, &again, (base.as_str(), &token))
        .await;
    assert_eq!(server.replies.lock().unwrap().len(), 1, "one attempt");
    let questions = |hits: &Arc<Mutex<Vec<String>>>| {
        hits.lock()
            .unwrap()
            .iter()
            .filter(|hit| hit.starts_with("POST /v1/dm") && hit.contains("[Question"))
            .count()
    };
    let sent = questions(&hits);

    // Off: a new question is not sent; another shape is not either.
    core.store
        .remember(|store| store.extras.question_escalation = Some(false))
        .unwrap();
    server.ask(Some(vec![opencode_request(session, "que_oc_4")]));
    core.poll_opencode_questions().await;
    core.store
        .remember(|store| store.extras.question_escalation = None)
        .unwrap();
    server.ask(Some(vec![json!({"id": "que_oc_5", "sessionID": session,
        "questions": [{"question": "Which?", "options": "a, b"}]})]));
    core.poll_opencode_questions().await;
    assert_eq!(questions(&hits), sent);

    // A session that left the relay: its open questions close.
    let session_gone = "ses_oc_gone";
    let gone = registration(
        "asker-oc-4",
        Target::new(SessionKind::OpenCode, session_gone),
        &base,
    );
    let (core, _temp) = opencode_core(&base, &gone, &server);
    server.ask(Some(vec![opencode_request(session_gone, "que_oc_6")]));
    core.poll_opencode_questions().await;
    let reference = reference_for(session_gone);
    core.store
        .remember(|store| store.registrations.clear())
        .unwrap();
    core.poll_opencode_questions().await;
    assert_eq!(state_of(&reference), Some(State::Answered));
}

/// Every outcome of the inbox's answer to an OpenCode question is told as
/// it is: no longer open there (answered or dismissed: it cannot tell),
/// unknown once the reply went out, refused, or not reachable. No text
/// carries a type name.
#[tokio::test]
async fn each_opencode_reply_outcome_is_told_as_it_is() {
    use crate::relay::opencode_existing::ReplyOutcome;
    let (base, hits) = relaycast(false);
    for (n, outcome, told, state) in [
        (
            1,
            ReplyOutcome::NoLongerPending,
            "no longer open in the session: it was answered or dismissed there",
            State::Answered,
        ),
        (
            2,
            ReplyOutcome::Unknown,
            "may have reached",
            State::Answered,
        ),
        (
            3,
            ReplyOutcome::Refused,
            "OpenCode did not take it. It is still open in the session: answer it there",
            State::Expired,
        ),
        (
            4,
            ReplyOutcome::Unavailable,
            "its OpenCode server could not be reached",
            State::Expired,
        ),
    ] {
        let session = format!("ses_oc_outcome_{n}");
        let asker = registration(
            &format!("asker-oc-outcome-{n}"),
            Target::new(SessionKind::OpenCode, &session),
            &base,
        );
        let server = OpenCodeServer::new();
        *server.outcome.lock().unwrap() = outcome;
        let (core, _temp) = opencode_core(&base, &asker, &server);
        server.ask(Some(vec![opencode_request(
            &session,
            &format!("que_outcome_{n}"),
        )]));
        core.poll_opencode_questions().await;
        let reference = reference_for(&session);
        let token = Secret::new("at_live_asker");
        let answer = reply(
            &format!("d-oc-outcome-{n}"),
            "agent-triage",
            &format!("answer {reference} 1"),
        );
        let _ = core
            .question_reply(&asker, &answer, (base.as_str(), &token))
            .await;
        let said = replies_to_inbox(&hits)
            .iter()
            .find(|reply| reply.contains(&reference))
            .cloned()
            .unwrap_or_default();
        assert!(said.contains(told), "{outcome:?}: {said}");
        assert!(
            !said.contains("ReplyOutcome") && !said.contains("Failure"),
            "{said}"
        );
        assert_eq!(state_of(&reference), Some(state), "{outcome:?}");
    }
}

/// A core that restarts does not send a still-pending OpenCode question
/// again: what it tried is kept in its own data.
#[tokio::test]
async fn an_opencode_question_is_not_sent_again_after_a_restart() {
    let (base, hits) = relaycast(false);
    let session = "ses_oc_restart";
    let asker = registration(
        "asker-oc-restart",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    server.ask(Some(vec![opencode_request(session, "que_oc_restart")]));
    let dir = tempfile::tempdir().unwrap();
    let plugins = || crate::relay::daemon::Plugins {
        injector: server.clone(),
        ..crate::relay::daemon::Plugins::default()
    };
    let first = core_in(dir.path(), &base, &asker, true, plugins());
    first.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 1);
    drop(first);
    // A restart loses the records held in memory.
    records().retain(|_, record| record.target.id != session);
    let restarted = core_in(dir.path(), &base, &asker, true, plugins());
    restarted.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 1, "not sent again");
}

/// A question left open in OpenCode is offered once however long it stays
/// open: its entry is kept while it is pending, even past the time an
/// entry of a question gone from the list would be dropped.
#[tokio::test]
async fn an_opencode_question_left_open_is_not_offered_again() {
    let (base, hits) = relaycast(false);
    let session = "ses_oc_left_open";
    let asker = registration(
        "asker-oc-left",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    server.ask(Some(vec![opencode_request(session, "que_oc_left")]));
    let (core, _temp) = opencode_core(&base, &asker, &server);
    let path = core.config.app_data_dir.join(OPENCODE_TRIED_FILE);
    let key = format!("{}:que_oc_left", asker.target.key());
    let long_ago = now_ms() - 2 * (TTL + KEEP).as_millis() as u64;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({ key.clone(): long_ago })).unwrap(),
    )
    .unwrap();
    core.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 0, "still pending: not offered again");
    let kept: std::collections::BTreeMap<String, u64> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(now_ms() - kept[&key] < 60_000, "kept fresh while pending");
}

/// A record that does not parse starts a new one: the questions pending
/// then are offered once more, and then not again.
#[tokio::test]
async fn an_unparseable_opencode_record_starts_a_new_one() {
    let (base, hits) = relaycast(false);
    let session = "ses_oc_torn";
    let asker = registration(
        "asker-oc-torn",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    server.ask(Some(vec![opencode_request(session, "que_oc_torn")]));
    let (core, _temp) = opencode_core(&base, &asker, &server);
    let path = core.config.app_data_dir.join(OPENCODE_TRIED_FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"").unwrap();
    core.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 1);
    let record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(record
        .get(format!("{}:que_oc_torn", asker.target.key()))
        .is_some());
    records().retain(|_, record| record.target.id != session);
    core.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 1, "then not again");
}

/// A free-text answer reaches OpenCode as the inbox wrote it: brackets and
/// spacing stay; only what a terminal would act on comes out.
#[tokio::test]
async fn an_opencode_free_text_answer_is_sent_as_written() {
    let (base, _hits) = relaycast(false);
    let session = "ses_oc_text";
    let asker = registration(
        "asker-oc-text",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    let (core, _temp) = opencode_core(&base, &asker, &server);
    server.ask(Some(vec![opencode_request(session, "que_oc_text")]));
    core.poll_opencode_questions().await;
    let reference = reference_for(session);
    let token = Secret::new("at_live_asker");
    let answer = reply(
        "d-oc-text",
        "agent-triage",
        &format!("answer {reference} [1, 2]  as  a list\u{1b}[31m"),
    );
    let _ = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await;
    assert_eq!(
        server.replies.lock().unwrap().as_slice(),
        [("que_oc_text".to_string(), json!([["[1, 2]  as  a list"]]))]
    );
}

/// The organization's hold on messages from outside its admins holds an
/// inbox's OpenCode answer too: nothing reaches OpenCode until it lifts.
#[tokio::test]
async fn an_opencode_answer_waits_for_the_organizations_hold() {
    let (base, _hits) = relaycast(false);
    let session = "ses_oc_held";
    let asker = registration(
        "asker-oc-held",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    let (core, _temp) = opencode_core(&base, &asker, &server);
    server.ask(Some(vec![opencode_request(session, "que_oc_held")]));
    core.poll_opencode_questions().await;
    let reference = reference_for(session);
    assert!(
        core.set_organization_hold(Some(std::collections::BTreeSet::from(
            ["admin".to_string()]
        )))
    );
    let token = Secret::new("at_live_asker");
    let answer = reply(
        "d-oc-held",
        "agent-triage",
        &format!("answer {reference} 1"),
    );
    assert!(matches!(
        core.question_reply(&asker, &answer, (base.as_str(), &token))
            .await,
        OwnerReply::Unsaved
    ));
    assert!(server.replies.lock().unwrap().is_empty(), "held");
    assert_eq!(state_of(&reference), Some(State::Open));
    core.set_organization_hold(None);
    let OwnerReply::Settled(_) = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await
    else {
        panic!("let through");
    };
    assert_eq!(server.replies.lock().unwrap().len(), 1);
}

/// One slow OpenCode server does not hold up another session's questions:
/// sessions are read at the same time.
#[tokio::test]
async fn slow_opencode_sessions_are_read_at_the_same_time() {
    let (base, hits) = relaycast(false);
    let server = OpenCodeServer::new();
    // Each read takes 1.5 s: read one after the other they take three, so
    // a loaded machine's slack never passes for reading at the same time.
    *server.slow.lock().unwrap() = Duration::from_millis(1500);
    let first = registration(
        "asker-oc-slow-1",
        Target::new(SessionKind::OpenCode, "ses_oc_slow_1"),
        &base,
    );
    let (core, _temp) = opencode_core(&base, &first, &server);
    let second = registration(
        "asker-oc-slow-2",
        Target::new(SessionKind::OpenCode, "ses_oc_slow_2"),
        &base,
    );
    core.store
        .remember(|store| {
            store
                .tokens
                .insert(second.name.clone(), Secret::new("at_live_asker"));
            store.registrations.push(second.clone());
        })
        .unwrap();
    server.ask(Some(vec![
        opencode_request("ses_oc_slow_1", "que_oc_slow_1"),
        opencode_request("ses_oc_slow_2", "que_oc_slow_2"),
    ]));
    let started = Instant::now();
    core.poll_opencode_questions().await;
    assert!(
        started.elapsed() < Duration::from_millis(2900),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(dm_count(&hits), 2);
}

/// A spawned OpenCode agent's question, which nobody watches in a dialog,
/// goes to the inbox, and the inbox's answer is the tool's result. With
/// escalation off it is answered with no answer at once through OpenCode's
/// own API, so the agent goes on; a person's managed session keeps its
/// question in its dialog.
#[tokio::test]
async fn a_spawned_opencode_question_goes_to_the_inbox_or_gets_no_answer() {
    let (base, hits) = relaycast(false);
    let session = "ses_oc_spawned";
    let asker = spawned(registration(
        "asker-oc-spawned",
        Target::new(SessionKind::OpenCode, session),
        &base,
    ));
    let server = OpenCodeServer::new();
    let (core, _temp) = opencode_core(&base, &asker, &server);
    server.ask(Some(vec![opencode_request(session, "que_sp_1")]));
    core.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 1);
    assert!(no_answers(&server).is_empty());
    // Still open: offered once, and left alone while it waits.
    core.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 1);
    assert!(no_answers(&server).is_empty());
    let reference = reference_for(session);
    let token = Secret::new("at_live_asker");
    let answer = reply("d-sp", "agent-triage", &format!("answer {reference} 2"));
    let OwnerReply::Settled(_) = core
        .question_reply(&asker, &answer, (base.as_str(), &token))
        .await
    else {
        panic!("answered");
    };
    assert!(!pending_for_status(&core.store.snapshot()).contains_key(&asker.target));
    assert_eq!(
        server.replies.lock().unwrap().as_slice(),
        [("que_sp_1".to_string(), json!([["npm"]]))]
    );
    // OpenCode took it and no longer lists it: nothing more is sent.
    server.ask(Some(Vec::new()));
    core.poll_opencode_questions().await;
    assert!(no_answers(&server).is_empty());

    // Off: a spawned agent's question gets no answer, a person's nothing.
    let (off_base, off_hits) = relaycast(false);
    let person = registration(
        "asker-oc-person",
        Target::new(SessionKind::OpenCode, "ses_oc_person"),
        &off_base,
    );
    let agent = spawned(registration(
        "asker-oc-agent",
        Target::new(SessionKind::OpenCode, "ses_oc_agent"),
        &off_base,
    ));
    let server = OpenCodeServer::new();
    let (core, _temp) = core_with(
        &off_base,
        &person,
        false,
        crate::relay::daemon::Plugins {
            injector: server.clone(),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.registrations.push(agent.clone()))
        .unwrap();
    server.ask(Some(vec![
        opencode_request("ses_oc_person", "que_person"),
        opencode_request("ses_oc_agent", "que_agent"),
    ]));
    core.poll_opencode_questions().await;
    assert_eq!(dm_count(&off_hits), 0);
    assert_eq!(no_answers(&server), ["que_agent"]);
}

/// A spawned OpenCode agent's question that cannot reach the inbox, or
/// that expired there, is answered with no answer rather than left waiting
/// for ever.
#[tokio::test]
async fn a_spawned_opencode_question_not_with_the_inbox_gets_no_answer() {
    // The inbox refuses the send.
    let (base, _hits) = relaycast(true);
    let session = "ses_oc_spawn_refused";
    let asker = spawned(registration(
        "asker-oc-refused",
        Target::new(SessionKind::OpenCode, session),
        &base,
    ));
    let server = OpenCodeServer::new();
    let (core, _temp) = opencode_core(&base, &asker, &server);
    server.ask(Some(vec![opencode_request(session, "que_sp_refused")]));
    core.poll_opencode_questions().await;
    assert_eq!(no_answers(&server), ["que_sp_refused"]);

    // Sent, then expired before any answer: the next pass answers it.
    let (base, hits) = relaycast(false);
    let session = "ses_oc_expiring";
    let asker = spawned(registration(
        "asker-oc-expiring",
        Target::new(SessionKind::OpenCode, session),
        &base,
    ));
    let server = OpenCodeServer::new();
    let (core, _temp) = opencode_core(&base, &asker, &server);
    server.ask(Some(vec![opencode_request(session, "que_sp_expiring")]));
    core.poll_opencode_questions().await;
    assert_eq!(dm_count(&hits), 1);
    assert!(no_answers(&server).is_empty());
    let reference = reference_for(session);
    expire_now(&reference);
    core.expire_question(&reference).await;
    assert_eq!(state_of(&reference), Some(State::Expired));
    core.poll_opencode_questions().await;
    assert_eq!(no_answers(&server), ["que_sp_expiring"]);
    assert_eq!(dm_count(&hits), 1, "never offered again");
}

/// With nobody named, a managed OpenCode question is filed in the owner's
/// inbox, and the tapped choice is the reply to OpenCode's question, once.
#[tokio::test]
async fn an_opencode_question_is_answered_from_the_owners_inbox() {
    let (base, hits) = relaycast(false);
    let session = "ses_oc_owner_inbox";
    let asker = registration(
        "asker-oc-inbox",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    let cloud = InboxCloud::new([json!({"status": "answered", "choice_ids": ["o1"]})]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: server.clone(),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    server.ask(Some(vec![opencode_request(session, "que_oc_inbox")]));
    core.poll_opencode_questions().await;
    let filed = cloud.calls("file");
    assert_eq!(filed.len(), 1, "{filed:?}");
    assert_eq!(filed[0]["source"]["tool"], "question");
    let reference = reference_for(session);
    until("the reply", || !server.replies.lock().unwrap().is_empty()).await;
    assert_eq!(
        server.replies.lock().unwrap().as_slice(),
        [("que_oc_inbox".to_string(), json!([["pnpm"]]))]
    );
    until("the record settled", || {
        state_of(&reference) == Some(State::Answered)
    })
    .await;
    assert_eq!(dm_count(&hits), 0, "no direct message");
}

#[test]
fn pi_ask_users_context_goes_with_its_first_question() {
    let questions = text::pi_questions(&json!({
        "question": "Ship it?",
        "context": "  The canary is green.  ",
        "options": [{"title": "Yes"}, {"title": "No"}],
    }));
    assert_eq!(questions.len(), 1);
    assert_eq!(
        questions[0].text,
        "Ship it?\n\nContext: The canary is green."
    );
    let long = "x".repeat(5000);
    let questions = text::pi_questions(&json!({"question": "Q?", "context": long}));
    assert_eq!(
        questions[0].text.chars().count(),
        "Q?\n\nContext: ".len() + 1000
    );
    let questions = text::pi_questions(&json!({"question": "Q?", "context": "  "}));
    assert_eq!(questions[0].text, "Q?");
}

/// An organization hold holds the owner's inbox answer to an OpenCode
/// question, as it holds any answer: nothing reaches OpenCode until it
/// lifts, and the answer is not lost. An answer OpenCode could not be sent
/// (its server out of reach) is likewise kept and sent at the next look.
#[tokio::test]
async fn a_held_or_unreachable_opencode_inbox_answer_waits_and_is_kept() {
    use crate::relay::opencode_existing::ReplyOutcome;
    let (base, _hits) = relaycast(false);
    let session = "ses_oc_owner_inbox_held";
    let asker = registration(
        "asker-oc-inbox-held",
        Target::new(SessionKind::OpenCode, session),
        &base,
    );
    let server = OpenCodeServer::new();
    let cloud = InboxCloud::new([json!({"status": "answered", "choice_ids": ["o1"]})]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: server.clone(),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    core.claude_delivery
        .set_organization_hold(Some(["an-admin".to_string()].into()));
    server.ask(Some(vec![opencode_request(session, "que_oc_held")]));
    core.poll_opencode_questions().await;
    let reference = reference_for(session);
    until("the answer was read", || !cloud.calls("read").is_empty()).await;
    // Several looks (`owner_inbox::POLL`) go by while it is held.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        server.replies.lock().unwrap().is_empty(),
        "a held answer never reaches OpenCode"
    );
    assert_eq!(state_of(&reference), Some(State::Open));

    // The hold lifts, but OpenCode's server is out of reach: kept again.
    *server.outcome.lock().unwrap() = ReplyOutcome::Unavailable;
    core.claude_delivery.set_organization_hold(None);
    until("a reply was tried", || {
        !server.replies.lock().unwrap().is_empty()
    })
    .await;
    until("the record reopened", || {
        state_of(&reference) == Some(State::Open)
    })
    .await;

    // Reachable again: the owner's answer is the reply, once.
    *server.outcome.lock().unwrap() = ReplyOutcome::Taken;
    until("the record settled", || {
        state_of(&reference) == Some(State::Answered)
    })
    .await;
    let replies = server.replies.lock().unwrap().clone();
    assert!(replies.len() >= 2, "{replies:?}");
    assert!(replies
        .iter()
        .all(|reply| *reply == ("que_oc_held".to_string(), json!([["pnpm"]]))));
}

/// An older registration kept no workspace key: on the connected
/// workspace's origin the owner is still looked up with that workspace's
/// key (as `key_for` reads such a registration), so a question the inbox
/// refused still reaches the owner as a direct message.
#[tokio::test]
async fn an_older_registration_looks_the_owner_up_with_the_workspace_key() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, hits) = relaycast_with(mode, &[("owner", "agent-owner")]);
    let mut asker = registration(
        "asker-older",
        Target::new(SessionKind::ClaudeTerminal, "sess-older"),
        &base,
    );
    asker.workspace_key = None;
    let cloud = InboxCloud::refusing(
        &base,
        Some(crate::relay::cloud_session::CloudError::Rejected),
        Duration::ZERO,
    );
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let escalation = core.escalate_question(&asker, asked(&input())).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "owner"),
        "{escalation:?}"
    );
    let lookups: Vec<String> = hits
        .lock()
        .unwrap()
        .iter()
        .filter(|hit| hit.starts_with("GET /v1/agents/owner"))
        .cloned()
        .collect();
    assert_eq!(lookups.len(), 1, "{lookups:?}");
    assert!(
        lookups[0].ends_with("auth=Bearer rk_live_test"),
        "{lookups:?}"
    );
}

/// A node-scoped workspace key never goes to Relaycast: the owner is
/// looked up through Control, which brokers that read.
#[tokio::test]
async fn a_node_scoped_workspace_looks_the_owner_up_through_control() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, hits) = relaycast_with(mode, &[("owner", "agent-owner")]);
    let mut asker = registration(
        "asker-node",
        Target::new(SessionKind::ClaudeTerminal, "sess-node"),
        &base,
    );
    asker.workspace_key = Some(Secret::new("sh_wk_fixture0123456789"));
    let cloud = InboxCloud::refusing(
        &base,
        Some(crate::relay::cloud_session::CloudError::Rejected),
        Duration::ZERO,
    );
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    {
        let mut workspace = core.workspace.lock().unwrap();
        let workspace = workspace.as_mut().unwrap();
        workspace.key = Secret::new("sh_wk_fixture0123456789");
        workspace.control_url = Some(base.clone());
    }
    let _ = core.escalate_question(&asker, asked(&input())).await;
    let hits = hits.lock().unwrap().clone();
    let brokered = hits
        .iter()
        .filter(|hit| hit.starts_with("GET /relay-node/v1/agents/owner"))
        .count();
    assert_eq!(brokered, 1, "{hits:?}");
    assert!(
        hits.iter()
            .all(|hit| !hit.starts_with("GET /v1/agents/owner")),
        "{hits:?}"
    );
}

/// Two questions, filed as two items.
fn two_questions() -> Value {
    json!({"questions": [
        {"question": "Ship it?", "header": "Ship", "options": [
            {"label": "Yes", "description": ""}, {"label": "No", "description": ""}],
         "multiSelect": false},
        {"question": "Which port?", "header": "Port", "options": [
            {"label": "8080", "description": ""}, {"label": "9090", "description": ""}],
         "multiSelect": false}]})
}

fn asked_two(input: &Value) -> Asked<'_> {
    Asked {
        questions: text::claude_questions(input),
        input,
        cwd: "",
        via: Via::Session,
    }
}

fn cancelled_ids(cloud: &InboxCloud) -> std::collections::BTreeSet<String> {
    cloud
        .calls("cancel")
        .iter()
        .filter_map(|body| body["request_id"].as_str().map(str::to_string))
        .collect()
}

/// An item the inbox filed but whose answer was lost on the way back is not
/// left open where nobody reads it: filed again under its same key, it
/// gives its id back, and is cancelled with the others when the question
/// goes as a direct message.
#[tokio::test]
async fn a_filed_item_whose_answer_was_lost_is_found_and_cancelled() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, hits) = relaycast_with(mode, &[("owner", "agent-owner")]);
    let asker = registration(
        "asker-lost-answer",
        Target::new(SessionKind::ClaudeTerminal, "sess-lost-answer"),
        &base,
    );
    let cloud = Arc::new(InboxCloud {
        relaycast: base.clone(),
        lose: 1.into(),
        ..InboxCloud::default()
    });
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let input = two_questions();
    let escalation = core.escalate_question(&asker, asked_two(&input)).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "owner"),
        "{escalation:?}"
    );
    assert!(hits
        .lock()
        .unwrap()
        .iter()
        .any(|hit| hit.starts_with("POST /v1/dm")));
    until("both items cancelled", || cancelled_ids(&cloud).len() == 2).await;
    assert_eq!(
        cancelled_ids(&cloud),
        ["huq_item0001", "huq_item0002"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
}

/// When filing takes too long, the items already filed are cancelled at
/// once, not after the slowest filing answers.
#[tokio::test]
async fn items_filed_before_a_slow_one_are_cancelled_without_waiting_for_it() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, _hits) = relaycast_with(mode, &[("owner", "agent-owner")]);
    let asker = registration(
        "asker-slow-item",
        Target::new(SessionKind::ClaudeTerminal, "sess-slow-item"),
        &base,
    );
    let cloud = Arc::new(InboxCloud {
        relaycast: base.clone(),
        slow: Some(("-1".into(), Duration::from_secs(4))),
        ..InboxCloud::default()
    });
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let input = two_questions();
    let escalation = core.escalate_question(&asker, asked_two(&input)).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "owner"),
        "{escalation:?}"
    );
    // Well before the slow filing answers.
    until("the fast item cancelled", || {
        !cancelled_ids(&cloud).is_empty()
    })
    .await;
    assert_eq!(cancelled_ids(&cloud).len(), 1);
}

/// An item closed in the inbox tells the session at once; cancelling the
/// other items still open is best effort and does not hold it up.
#[tokio::test]
async fn a_closed_item_tells_the_session_before_the_rest_are_cancelled() {
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-close-first",
        Target::new(SessionKind::ClaudeTerminal, "sess-close-first"),
        &base,
    );
    let cloud = Arc::new(InboxCloud {
        reads: Mutex::new([json!({"status": "expired"})].into_iter().collect()),
        cancel_delay: Duration::from_secs(4),
        ..InboxCloud::default()
    });
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let input = two_questions();
    let Escalation::Sent { reference, .. } =
        core.escalate_question(&asker, asked_two(&input)).await
    else {
        panic!("filed");
    };
    until("the session told", || !injector.typed().is_empty()).await;
    assert_eq!(injector.typed(), vec![text::expired_line(&reference)]);
}

/// When a lost item is refiled to learn its id, the items already known are
/// cancelled first: a slow refile never leaves them answerable beside the
/// direct message.
#[tokio::test]
async fn known_items_are_cancelled_before_a_lost_one_is_refiled() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, _hits) = relaycast_with(mode, &[("owner", "agent-owner")]);
    let asker = registration(
        "asker-lost-slow",
        Target::new(SessionKind::ClaudeTerminal, "sess-lost-slow"),
        &base,
    );
    // The first item's filing is slow and its answer lost; its refile waits
    // until the test lets it go, so the order is checked, not the timing.
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let cloud = Arc::new(InboxCloud {
        relaycast: base.clone(),
        lose: 1.into(),
        slow: Some(("-0".into(), Duration::from_millis(100))),
        refile_gate: Some(("-0".into(), gate.clone())),
        ..InboxCloud::default()
    });
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let input = two_questions();
    let escalation = core.escalate_question(&asker, asked_two(&input)).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "owner"),
        "{escalation:?}"
    );
    until("the known item cancelled", || {
        !cancelled_ids(&cloud).is_empty()
    })
    .await;
    assert_eq!(
        cancelled_ids(&cloud),
        ["huq_item0002".to_string()].into_iter().collect(),
        "the known item goes first, while the lost one is still refiling"
    );
    gate.add_permits(1);
    until("the refiled item cancelled too", || {
        cancelled_ids(&cloud).len() == 2
    })
    .await;
}

/// An item whose filing answer was lost, and whose first refile is lost
/// too, is found by a later try and cancelled; each lost item is recovered
/// on its own, without waiting for another item's cancel.
#[tokio::test]
async fn a_lost_item_is_found_by_a_later_try_and_recovered_on_its_own() {
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(ACCEPT));
    let (base, _hits) = relaycast_with(mode, &[("owner", "agent-owner")]);
    let asker = registration(
        "asker-lost-twice",
        Target::new(SessionKind::ClaudeTerminal, "sess-lost-twice"),
        &base,
    );
    // Both filings lose their answer, and so does the first refile; a cancel
    // takes far longer than the whole recovery.
    let cloud = Arc::new(InboxCloud {
        relaycast: base.clone(),
        lose: 3.into(),
        cancel_delay: Duration::from_secs(5),
        ..InboxCloud::default()
    });
    let injector = Scripted::new([]);
    let (core, _temp) = inbox_core(&base, &asker, &cloud, &injector);
    let input = two_questions();
    let escalation = core.escalate_question(&asker, asked_two(&input)).await;
    assert!(
        matches!(&escalation, Escalation::Sent { inbox, .. } if inbox == "owner"),
        "{escalation:?}"
    );
    // Both items are found and their cancels sent, each as soon as its own
    // recovery finds it: no cancel answers within the test.
    until("both items found and cancelled", || {
        cancelled_ids(&cloud).len() == 2
    })
    .await;
    assert!(
        cloud.calls("file").len() >= 5,
        "{:?}",
        cloud.calls("file").len()
    );
}

/// After another account signs in, nothing more is sent for a question's
/// items under its bearer, and the question closes as at its expiry.
#[tokio::test]
async fn an_account_switch_closes_the_question_and_sends_nothing_more() {
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-switch",
        Target::new(SessionKind::ClaudeTerminal, "sess-switch"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let input = two_questions();
    let Escalation::Sent { reference, .. } =
        core.escalate_question(&asker, asked_two(&input)).await
    else {
        panic!("filed");
    };
    until("an item read", || !cloud.calls("read").is_empty()).await;
    cloud.switch_account();
    let sent = cloud.calls.lock().unwrap().len();
    until("the session told", || !injector.typed().is_empty()).await;
    assert_eq!(injector.typed(), vec![text::expired_line(&reference)]);
    tokio::time::sleep(owner_inbox::POLL * 5).await;
    assert_eq!(
        cloud.calls.lock().unwrap().len(),
        sent,
        "no read or cancel goes out under the other account"
    );
    // Its items stay on disk, to be cancelled once that account is back;
    // under the other account, nothing is cancelled.
    let dir = core.config.app_data_dir.clone();
    assert!(super::inbox_transport::open_items::read(&dir).contains_key(&reference));
    assert_eq!(core.cancel_left_inbox_items().await, 1);
    assert_eq!(cloud.calls.lock().unwrap().len(), sent);
}

/// A filed question's items are kept on disk while it is open and dropped
/// once it closes; at start, a core cancels the items an earlier run left
/// open for a question it does not have.
#[tokio::test]
async fn items_left_open_by_an_earlier_run_are_cancelled_at_start() {
    use super::inbox_transport::open_items;
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-restart",
        Target::new(SessionKind::ClaudeTerminal, "sess-restart"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let dir = core.config.app_data_dir.clone();
    let input = two_questions();
    let Escalation::Sent { reference, .. } =
        core.escalate_question(&asker, asked_two(&input)).await
    else {
        panic!("filed");
    };
    let kept = open_items::read(&dir);
    assert_eq!(kept[&reference].items, ["huq_item0001", "huq_item0002"]);
    assert_eq!(kept[&reference].agent_id, asker.agent_id);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join(open_items::FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "owner-only");
    }
    // An open question this run has is left alone at start.
    core.cancel_left_inbox_items().await;
    assert!(cloud.calls("cancel").is_empty());

    // One an earlier run filed, which this run does not have, is cancelled.
    let mut left = kept[&reference].clone();
    left.items = vec!["huq_left0001".into()];
    open_items::remember(&dir, "qdeadbeef", left);
    core.cancel_left_inbox_items().await;
    assert_eq!(
        cancelled_ids(&cloud),
        ["huq_left0001".to_string()].into_iter().collect()
    );
    assert!(!open_items::read(&dir).contains_key("qdeadbeef"));

    // Closing the question drops its entry.
    expire_now(&reference);
    core.expire_question(&reference).await;
    until("its entry dropped", || {
        !open_items::read(&dir).contains_key(&reference)
    })
    .await;
}

/// A saved item whose cancel does not go through (the inbox out of reach,
/// say at a start while offline) is kept, and cancelled at a later sweep.
#[tokio::test]
async fn a_left_item_whose_cancel_fails_is_kept_for_the_next_sweep() {
    use super::inbox_transport::open_items;
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-cancel-fails",
        Target::new(SessionKind::ClaudeTerminal, "sess-cancel-fails"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let dir = core.config.app_data_dir.clone();
    let input = two_questions();
    let Escalation::Sent { reference, .. } =
        core.escalate_question(&asker, asked_two(&input)).await
    else {
        panic!("filed");
    };
    let mut left = open_items::read(&dir)[&reference].clone();
    left.items = vec!["huq_left0001".into(), "huq_left0002".into()];
    open_items::remember(&dir, "qcafef00d", left);
    cloud.fail_cancels(true);
    assert_eq!(core.cancel_left_inbox_items().await, 1, "kept, not dropped");
    assert_eq!(
        open_items::read(&dir)["qcafef00d"].items,
        ["huq_left0001", "huq_left0002"]
    );
    cloud.fail_cancels(false);
    assert_eq!(core.cancel_left_inbox_items().await, 0);
    assert!(!open_items::read(&dir).contains_key("qcafef00d"));
    assert!(cancelled_ids(&cloud).contains("huq_left0002"));
}

/// The watcher's own cancel that does not go through keeps the items on
/// disk for the sweep, rather than forgetting them.
#[tokio::test]
async fn a_watchers_failed_cancel_keeps_its_items_on_disk() {
    use super::inbox_transport::open_items;
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-watch-cancel-fails",
        Target::new(SessionKind::ClaudeTerminal, "sess-watch-cancel-fails"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let dir = core.config.app_data_dir.clone();
    let input = two_questions();
    let Escalation::Sent { reference, .. } =
        core.escalate_question(&asker, asked_two(&input)).await
    else {
        panic!("filed");
    };
    until("an item read", || !cloud.calls("read").is_empty()).await;
    cloud.fail_cancels(true);
    expire_now(&reference);
    core.expire_question(&reference).await;
    until("the watcher tried its cancels", || {
        cloud.calls("cancel").len() >= 2
    })
    .await;
    tokio::time::sleep(owner_inbox::POLL * 3).await;
    assert_eq!(
        open_items::read(&dir)[&reference].items,
        ["huq_item0001", "huq_item0002"],
        "kept for the sweep"
    );
}

/// The sweep goes on while the core runs: items an account switch left
/// behind after a clean start are cancelled once that account is back.
#[tokio::test]
async fn the_sweep_goes_on_and_cancels_items_once_their_account_is_back() {
    use super::inbox_transport::open_items;
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-sweep-on",
        Target::new(SessionKind::ClaudeTerminal, "sess-sweep-on"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let dir = core.config.app_data_dir.clone();
    // A clean start: nothing on disk.
    tokio::spawn(core.clone().cancel_left_inbox_items_loop());
    tokio::time::sleep(Duration::from_millis(150)).await;
    let input = two_questions();
    let Escalation::Sent { reference, .. } =
        core.escalate_question(&asker, asked_two(&input)).await
    else {
        panic!("filed");
    };
    until("an item read", || !cloud.calls("read").is_empty()).await;
    cloud.switch_account();
    until("the session told", || !injector.typed().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(open_items::read(&dir).contains_key(&reference));
    assert!(cancelled_ids(&cloud).is_empty());
    cloud.switch_back();
    until("its items cancelled by the sweep", || {
        cancelled_ids(&cloud).len() == 2
    })
    .await;
    until("its entry dropped", || {
        !open_items::read(&dir).contains_key(&reference)
    })
    .await;
}

/// The sweep leaves alone a question this run is still filing: its entry
/// is written before the record is marked open.
#[tokio::test]
async fn the_sweep_leaves_a_question_still_being_filed_alone() {
    use super::inbox_transport::open_items;
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-sweep-unsent",
        Target::new(SessionKind::ClaudeTerminal, "sess-sweep-unsent"),
        &base,
    );
    let cloud = InboxCloud::new([json!({"status": "pending"})]);
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let dir = core.config.app_data_dir.clone();
    let input = two_questions();
    let Escalation::Sent { reference, .. } =
        core.escalate_question(&asker, asked_two(&input)).await
    else {
        panic!("filed");
    };
    // As between `remember` and `opened`: on disk, not open yet.
    set_state(&reference, State::Unsent);
    core.cancel_left_inbox_items().await;
    assert!(cloud.calls("cancel").is_empty(), "nothing cancelled");
    assert!(open_items::read(&dir).contains_key(&reference));
    set_state(&reference, State::Open);
}

/// An answer read while the account changed is not delivered: the
/// question closes instead.
#[tokio::test]
async fn an_answer_read_as_the_account_changes_is_not_delivered() {
    let (base, _hits) = relaycast(false);
    let asker = spawned_with_process(
        "asker-switch-mid-read",
        Target::new(SessionKind::ClaudeTerminal, "sess-switch-mid-read"),
        &base,
    );
    let cloud = Arc::new(InboxCloud {
        reads: Mutex::new([json!({"status": "answered", "choice_ids": ["yes"]})].into()),
        switch_on_read: true.into(),
        ..InboxCloud::default()
    });
    let injector = Scripted::new([]);
    let (core, _temp) = core_with(
        &base,
        &asker,
        true,
        crate::relay::daemon::Plugins {
            cloud: cloud.clone(),
            injector: injector.clone(),
            spawner: Arc::new(Running),
            ..crate::relay::daemon::Plugins::default()
        },
    );
    core.store
        .remember(|store| store.extras.question_escalation_inbox = None)
        .unwrap();
    let input = json!({"questions": [
        {"question": "Ship it?", "header": "Ship", "options": [
            {"label": "Yes", "description": ""}, {"label": "No", "description": ""}],
         "multiSelect": false}]});
    let Escalation::Sent { reference, .. } =
        core.escalate_question(&asker, asked_two(&input)).await
    else {
        panic!("filed");
    };
    until("the session told", || !injector.typed().is_empty()).await;
    assert_eq!(
        injector.typed(),
        vec![text::expired_line(&reference)],
        "closed, not answered"
    );
}

#[test]
fn a_long_session_line_keeps_every_question_s_typed_words() {
    let label = |c: char| "x".repeat(99) + &c.to_string();
    let ask = |header: &str, labels: &[String]| Question {
        id: String::new(),
        header: header.into(),
        text: String::new(),
        options: labels
            .iter()
            .map(|label| Choice {
                label: label.clone(),
                description: String::new(),
            })
            .collect(),
        multi: true,
        free: true,
    };
    let (a, b, c) = (label('a'), label('b'), label('c'));
    let first = ask("First", &[a.clone(), b.clone()]);
    let second = ask("Second", &[c.clone(), "d".into()]);
    let mixed = |labels: &[(usize, &String)], words: &str| Answer {
        values: labels
            .iter()
            .map(|(_, label)| (*label).clone())
            .chain([words.to_string()])
            .collect(),
        shown: labels
            .iter()
            .map(|(number, label)| format!("{number}. {label}"))
            .chain([words.to_string()])
            .collect::<Vec<_>>()
            .join(", "),
        brief: Some(text::with_typed(
            &text::numbered(labels.iter().map(|(number, _)| *number)),
            words,
        )),
    };
    let long = format!("{} keep the logs", "y".repeat(3_980));
    let answers = [
        mixed(&[(1, &a), (2, &b)], &long),
        mixed(&[(1, &c)], "only after a backup"),
    ];
    let questions = [first.clone(), second.clone()];
    let line = text::answer_line("q0123abcd", &questions, &answers);
    assert!(line.contains(&format!("First: options 1, 2; typed: {long}")));
    assert!(line.ends_with("Second: option 1; typed: only after a backup"));
    // A line that fits keeps its labels.
    let short = [mixed(&[(2, &"d".to_string())], "now")];
    assert_eq!(
        text::answer_line("q0123abcd", std::slice::from_ref(&second), &short),
        "[Answer to question q0123abcd] 2. d, now"
    );
    // Where even the short form does not fit, the line says it is cut.
    let longer = format!("{} only after a backup", "z".repeat(80));
    let answers = [mixed(&[(1, &a)], &long), mixed(&[(1, &c)], &longer)];
    let line = text::answer_line("q0123abcd", &questions, &answers);
    let body = line
        .strip_prefix("[Answer to question q0123abcd] ")
        .unwrap();
    assert_eq!(body.chars().count(), text::MAX_ANSWER);
    assert!(
        line.ends_with(text::CUT_NOTE),
        "{}",
        &line[line.len() - 120..]
    );
}

#[test]
fn a_choice_only_answer_with_long_labels_gives_way_to_a_later_condition() {
    let ask = |header: &str, labels: Vec<String>| Question {
        id: String::new(),
        header: header.into(),
        text: String::new(),
        options: labels
            .into_iter()
            .map(|label| Choice {
                label,
                description: String::new(),
            })
            .collect(),
        multi: true,
        free: true,
    };
    let labels: Vec<String> = (0..10).map(|n| format!("{n}{}", "L".repeat(189))).collect();
    let first = ask("First", labels.clone());
    let second = ask("Second", vec!["go".into(), "stop".into()]);
    let questions = [first.clone(), second.clone()];
    // First: all ten long labels by number (as text::resolve gives them).
    let all = (1..=10)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let chose = text::resolve(std::slice::from_ref(&first), &all).unwrap();
    assert_eq!(
        chose[0].brief.as_deref(),
        Some("options 1, 2, 3, 4, 5, 6, 7, 8, 9, 10")
    );
    let words = format!("{} only after a backup", "w".repeat(2_280));
    let typed = Answer {
        values: vec!["go".into(), words.clone()],
        shown: format!("1. go, {words}"),
        brief: Some(text::with_typed("option 1", &words)),
    };
    let line = text::answer_line("q0123abcd", &questions, &[chose[0].clone(), typed]);
    assert!(!line.ends_with(text::CUT_NOTE));
    assert!(line.starts_with("[Answer to question q0123abcd] First: options 1, 2, 3"));
    assert!(line.ends_with("only after a backup"));
}

#[test]
fn status_only_exposes_open_unexpired_questions_for_the_exact_registration() {
    use crate::relay::store::Store;
    let target = Target::new(SessionKind::OpenCode, "ses_statusProof");
    let mut store = Store::default();
    let asker = registration("status-proof", target.clone(), "https://cast.test");
    store.registrations.push(asker.clone());
    let (reference, _) = reserved(&asker, "question-status-proof");
    assert!(!pending_for_status(&store)[&target].blocking);
    store.registrations[0].agent_id.push('2');
    assert!(pending_for_status(&store).is_empty());
    store.registrations[0] = asker.clone();
    store.registrations[0].target.kind = SessionKind::OpenCodeOpen;
    assert!(pending_for_status(&store).is_empty());
    store.registrations[0] = asker;
    records().get_mut(&reference).unwrap().via = Via::OpenCode {
        request: "req".into(),
    };
    let agent = &store.registrations[0].agent_id;
    let ids = vec!["req".to_string()];
    let now = crate::relay::state::now_ms();
    assert!(!pending_for_status(&store)[&target].blocking);
    close_answered_in_session(&target, Some((agent, &ids, (Instant::now(), now - 60_000))));
    assert!(!pending_for_status(&store)[&target].blocking);
    close_answered_in_session(&target, Some((agent, &ids, (Instant::now(), now))));
    assert!(pending_for_status(&store)[&target].blocking);
    for state in [
        State::Delivering,
        State::Answered,
        State::Unsent,
        State::Expired,
    ] {
        records().get_mut(&reference).unwrap().state = state;
        assert!(pending_for_status(&store).is_empty());
    }
    {
        let mut records = records();
        let item = records.get_mut(&reference).unwrap();
        item.state = State::Open;
        item.expires = Instant::now();
    }
    assert!(pending_for_status(&store).is_empty());
    records().remove(&reference);
}
