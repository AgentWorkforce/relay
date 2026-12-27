use super::*;
use crate::relay::opencode_existing::OpenCodeInjector;
use std::sync::Mutex;

/// A server that answers each `(method, path?query)` with a scripted reply
/// and records what it was sent.
#[derive(Default)]
struct Server {
    replies: Vec<(&'static str, &'static str, u16, Value)>,
    sent: Mutex<Vec<(String, String, Option<Value>)>>,
}

impl Server {
    fn with(replies: Vec<(&'static str, &'static str, u16, Value)>) -> Server {
        Server {
            replies,
            ..Default::default()
        }
    }

    fn sent(&self) -> Vec<(String, String, Option<Value>)> {
        self.sent.lock().unwrap().clone()
    }
}

impl HttpTransport for Server {
    fn request(
        &self,
        method: &str,
        url: &str,
        _: &str,
        _: &Path,
        body: Option<&[u8]>,
        _: Duration,
    ) -> Option<HttpResponse> {
        let parsed = Url::parse(url).unwrap();
        let target = match parsed.query() {
            Some(query) => format!("{}?{query}", parsed.path()),
            None => parsed.path().to_string(),
        };
        let body = body.map(|body| serde_json::from_slice(body).unwrap());
        self.sent
            .lock()
            .unwrap()
            .push((method.into(), target.clone(), body));
        self.replies
            .iter()
            .find(|(m, path, _, _)| *m == method && *path == target)
            .map(|(_, _, status, value)| HttpResponse {
                status: *status,
                body: if value.is_null() {
                    Vec::new()
                } else {
                    serde_json::to_vec(value).unwrap()
                },
            })
    }
}

const BASE: &str = "http://127.0.0.1:4096";

fn ask(server: &Server, method: &str, path: &str, body: Option<Value>) -> HttpResponse {
    let bytes = body.map(|body| serde_json::to_vec(&body).unwrap());
    V2Http { inner: server }
        .request(
            method,
            &format!("{BASE}{path}"),
            "Basic x",
            Path::new("/work/project"),
            bytes.as_deref(),
            Duration::from_secs(5),
        )
        .unwrap()
}

fn json_of(response: &HttpResponse) -> Value {
    serde_json::from_slice(&response.body).unwrap()
}

fn session_v2() -> Value {
    json!({
        "id": "ses_exact",
        "projectID": "prj_exact",
        "title": "@agent",
        "time": {"created": 1, "updated": 2},
        "location": {"directory": "/work/project"},
        "permissions": [
            {"action": "*", "resource": "*", "effect": "allow"},
            {"action": "question", "resource": "*", "effect": "deny"},
        ],
    })
}

#[test]
fn running_sessions_read_as_busy_and_others_are_absent() {
    let server = Server::with(vec![(
        "GET",
        "/api/session/active",
        200,
        json!({"data": {"ses_exact": {"type": "running"}}}),
    )]);
    let status = ask(&server, "GET", "/session/status", None);
    assert_eq!(status.status, 200);
    assert_eq!(json_of(&status), json!({"ses_exact": {"type": "busy"}}));
}

#[test]
fn a_session_is_created_in_the_folder_with_its_rules_renamed_both_ways() {
    let server = Server::with(vec![(
        "POST",
        "/api/session",
        200,
        json!({"data": session_v2()}),
    )]);
    let rules = json!([
        {"permission": "*", "pattern": "*", "action": "allow"},
        {"permission": "question", "pattern": "*", "action": "deny"},
    ]);
    let created = ask(
        &server,
        "POST",
        "/session",
        Some(json!({"title": "@agent", "permission": rules})),
    );
    assert_eq!(created.status, 200);
    let (_, path, body) = &server.sent()[0];
    assert_eq!(path, "/api/session");
    assert_eq!(
        body.as_ref().unwrap(),
        &json!({
            "title": "@agent",
            "location": {"directory": "/work/project"},
            "permissions": [
                {"action": "*", "resource": "*", "effect": "allow"},
                {"action": "question", "resource": "*", "effect": "deny"},
            ],
        })
    );
    // The spawn's own check reads OpenCode 2's answer as OpenCode 1's.
    let id = crate::relay::harness::opencode::created_session(&created.body, &rules).unwrap();
    assert_eq!(id, "ses_exact");
    let session = json_of(&created);
    assert_eq!(session["directory"], "/work/project");
    assert_eq!(session["projectID"], "prj_exact");
}

#[test]
fn a_server_that_drops_the_rules_is_still_refused() {
    let mut dropped = session_v2();
    dropped["permissions"] = json!([]);
    let server = Server::with(vec![(
        "POST",
        "/api/session",
        200,
        json!({"data": dropped}),
    )]);
    let rules = json!([{"permission": "*", "pattern": "*", "action": "allow"}]);
    let created = ask(
        &server,
        "POST",
        "/session",
        Some(json!({"title": "@agent", "permission": rules})),
    );
    assert_eq!(
        crate::relay::harness::opencode::created_session(&created.body, &rules),
        Err(crate::relay::harness::opencode::RULES_REFUSED.to_string())
    );
}

#[test]
fn a_session_reads_back_in_opencode_1s_shape() {
    let server = Server::with(vec![(
        "GET",
        "/api/session/ses_exact",
        200,
        json!({"data": session_v2()}),
    )]);
    let session = json_of(&ask(&server, "GET", "/session/ses_exact", None));
    assert_eq!(session["id"], "ses_exact");
    assert_eq!(session["directory"], "/work/project");
    assert!(session.get("workspaceID").is_none());
    assert!(session["time"].get("archived").is_none());
}

#[test]
fn a_prompt_goes_out_under_its_deterministic_id_and_reads_as_accepted() {
    let server = Server::with(vec![(
        "POST",
        "/api/session/ses_exact/prompt",
        200,
        json!({"data": {"id": "msg_relay_abc", "sessionID": "ses_exact", "type": "user"}}),
    )]);
    let accepted = ask(
        &server,
        "POST",
        "/session/ses_exact/prompt_async",
        Some(json!({"messageID": "msg_relay_abc", "parts": [{"type": "text", "text": "hello"}]})),
    );
    assert_eq!(accepted.status, 204);
    assert!(accepted.body.is_empty());
    let sent = server.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].2.as_ref().unwrap(),
        &json!({"id": "msg_relay_abc", "text": "hello", "delivery": "queue"})
    );
}

#[test]
fn a_session_is_created_with_its_model_and_prompts_carry_none() {
    let server = Server::with(vec![
        ("POST", "/api/session", 200, json!({"data": session_v2()})),
        (
            "POST",
            "/api/session/ses_exact/prompt",
            200,
            json!({"data": {"id": "msg_relay_abc", "sessionID": "ses_exact"}}),
        ),
    ]);
    ask(
        &server,
        "POST",
        "/session",
        Some(json!({
            "title": "@agent",
            "permission": [],
            "model": {"providerID": "opencode", "modelID": "big-pickle", "variant": "high"},
        })),
    );
    let accepted = ask(
        &server,
        "POST",
        "/session/ses_exact/prompt_async",
        Some(json!({
            "messageID": "msg_relay_abc",
            "parts": [{"type": "text", "text": "hello"}],
            "model": {"providerID": "opencode", "modelID": "big-pickle"},
            "variant": "high",
        })),
    );
    assert_eq!(accepted.status, 204);
    let sent = server.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0].2.as_ref().unwrap()["model"],
        json!({"id": "big-pickle", "providerID": "opencode", "variant": "high"})
    );
    assert_eq!(sent[1].1, "/api/session/ses_exact/prompt");
    assert_eq!(
        sent[1].2.as_ref().unwrap(),
        &json!({"id": "msg_relay_abc", "text": "hello", "delivery": "queue"})
    );
}

#[test]
fn an_effort_without_a_model_is_refused_before_anything_is_sent() {
    let server = Server::default();
    let refused = ask(
        &server,
        "POST",
        "/session/ses_exact/prompt_async",
        Some(json!({
            "messageID": "msg_relay_abc",
            "parts": [{"type": "text", "text": "hello"}],
            "variant": "high",
        })),
    );
    assert_eq!(refused.status, 400);
    assert!(server.sent().is_empty());
}

#[test]
fn a_tool_the_provider_ran_does_not_hold_back_the_answer() {
    let messages = vec![
        json!({"id": "msg_final", "type": "assistant", "time": {"created": 3, "completed": 4},
        "finish": "stop", "content": [
            {"type": "tool", "executed": true, "state": {"status": "completed"}},
            {"type": "text", "text": "found it"},
        ]}),
        json!({"id": "msg_u", "type": "user", "text": "search", "time": {"created": 2}}),
    ];
    let server = Server::with(vec![(
        "GET",
        "/api/session/ses_exact/message?order=desc&limit=200",
        200,
        json!({"data": messages}),
    )]);
    let body = ask(&server, "GET", "/session/ses_exact/message", None).body;
    assert_eq!(
        super::super::completion(&body, "ses_exact", "msg_u"),
        Some(Ok("opencode:msg_final".into()))
    );
    let messages: Vec<Value> = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        OpenCodeInjector::answer_for_user(&messages, "ses_exact", "msg_u").as_deref(),
        Some("found it")
    );
}

/// Pages of OpenCode 2's transcript, newest first, chained by `cursor.next`.
struct Pages {
    pages: Vec<Vec<Value>>,
    sent: Mutex<Vec<String>>,
}

impl HttpTransport for Pages {
    fn request(
        &self,
        _: &str,
        url: &str,
        _: &str,
        _: &Path,
        _: Option<&[u8]>,
        _: Duration,
    ) -> Option<HttpResponse> {
        let parsed = Url::parse(url).unwrap();
        self.sent
            .lock()
            .unwrap()
            .push(parsed.query().unwrap_or_default().into());
        let index = parsed
            .query_pairs()
            .find(|(key, _)| key == "cursor")
            .map_or(0, |(_, value)| {
                value.trim_start_matches('p').parse().unwrap()
            });
        let body = json!({
            "data": self.pages[index],
            "cursor": {"next": format!("p{}", index + 1)},
        });
        Some(HttpResponse {
            status: 200,
            body: serde_json::to_vec(&body).unwrap(),
        })
    }
}

#[test]
fn a_long_turn_is_read_back_to_its_prompt() {
    let step = |n: usize| {
        json!({"id": format!("msg_step{n:03}"), "type": "assistant", "finish": "tool-calls",
               "time": {"created": n, "completed": n},
               "content": [{"type": "tool", "state": {"status": "completed"}}]})
    };
    let final_answer = json!({"id": "msg_final", "type": "assistant", "finish": "stop",
        "time": {"created": 999, "completed": 999}, "content": [{"type": "text", "text": "done"}]});
    let mut first = vec![final_answer];
    first.extend((0..199).rev().map(|n| step(n + 100)));
    let mut second: Vec<Value> = (0..100).rev().map(step).collect();
    second.push(json!({"id": "msg_u", "type": "user", "text": "go", "time": {"created": 0}}));
    let server = Pages {
        pages: vec![first, second],
        sent: Mutex::default(),
    };
    let body = V2Http { inner: &server }
        .request(
            "GET",
            &format!("{BASE}/session/ses_exact/message"),
            "Basic x",
            Path::new("/work/project"),
            None,
            Duration::from_secs(5),
        )
        .unwrap()
        .body;
    assert_eq!(
        *server.sent.lock().unwrap(),
        ["order=desc&limit=200", "cursor=p1&limit=200"],
        "a short page ends the read"
    );
    assert_eq!(
        super::super::completion(&body, "ses_exact", "msg_u"),
        Some(Ok("opencode:msg_final".into()))
    );
}

#[test]
fn a_prompt_taken_under_another_id_is_a_conflict() {
    let server = Server::with(vec![(
        "POST",
        "/api/session/ses_exact/prompt",
        200,
        json!({"data": {"id": "msg_other", "sessionID": "ses_exact"}}),
    )]);
    let answer = ask(
        &server,
        "POST",
        "/session/ses_exact/prompt_async",
        Some(json!({"messageID": "msg_relay_abc", "parts": [{"type": "text", "text": "hi"}]})),
    );
    assert_eq!(answer.status, 409);
}

fn transcript() -> Value {
    // Newest first, as `order=desc` answers.
    json!({"data": [
        {"id": "msg_idle", "type": "idle", "outcome": "succeeded", "time": {"created": 5}},
        {"id": "msg_final", "type": "assistant", "time": {"created": 4, "completed": 4},
         "finish": "stop", "content": [{"type": "text", "text": "ok"}]},
        {"id": "msg_tool", "type": "assistant", "time": {"created": 3, "completed": 3},
         "finish": "tool-calls", "content": [{"type": "tool", "state": {"status": "completed"}}]},
        {"id": "msg_relay_abc", "type": "user", "text": "hello", "time": {"created": 2}},
    ]})
}

#[test]
fn the_transcript_reads_oldest_first_with_parents_and_step_finishes() {
    let server = Server::with(vec![(
        "GET",
        "/api/session/ses_exact/message?order=desc&limit=200",
        200,
        transcript(),
    )]);
    let messages = json_of(&ask(&server, "GET", "/session/ses_exact/message", None));
    let messages = messages.as_array().unwrap();
    assert_eq!(messages.len(), 3, "idle markers have no OpenCode 1 message");
    assert_eq!(messages[0]["info"]["role"], "user");
    assert_eq!(
        messages[0]["parts"],
        json!([{"type": "text", "text": "hello"}])
    );
    assert_eq!(messages[1]["info"]["parentID"], "msg_relay_abc");
    assert_eq!(messages[2]["info"]["parentID"], "msg_relay_abc");
    assert!(messages[2]["parts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|part| part["type"] == "step-finish" && part["reason"] == "stop"));
    // The delivery receipt and the answer skip the tool step.
    let body = serde_json::to_vec(messages).unwrap();
    assert_eq!(
        super::super::completion(&body, "ses_exact", "msg_relay_abc"),
        Some(Ok("opencode:msg_final".into()))
    );
    assert_eq!(
        OpenCodeInjector::answer_for_user(messages, "ses_exact", "msg_relay_abc").as_deref(),
        Some("ok")
    );
}

#[test]
fn a_failed_first_reply_is_an_error_in_opencode_1s_shape() {
    let failed = json!({"data": [
        {"id": "msg_a", "type": "assistant", "time": {"created": 2},
         "error": {"name": "ProviderError", "data": {"message": "no credits"}}, "content": []},
        {"id": "msg_u", "type": "user", "text": "hello", "time": {"created": 1}},
    ]});
    let server = Server::with(vec![(
        "GET",
        "/api/session/ses_exact/message?order=desc&limit=200",
        200,
        failed,
    )]);
    let body = ask(&server, "GET", "/session/ses_exact/message", None).body;
    assert_eq!(
        crate::relay::harness::opencode::first_response(&body),
        Err("no credits".into())
    );
    assert_eq!(
        super::super::completion(&body, "ses_exact", "msg_u"),
        Some(Err(super::super::Failure::ProviderRefused))
    );
}

#[test]
fn one_message_reads_back_for_acceptance() {
    let server = Server::with(vec![(
        "GET",
        "/api/session/ses_exact/message/msg_relay_abc",
        200,
        json!({"data": {"id": "msg_relay_abc", "type": "user", "text": "hello", "time": {"created": 2}}}),
    )]);
    let message = json_of(&ask(
        &server,
        "GET",
        "/session/ses_exact/message/msg_relay_abc",
        None,
    ));
    assert_eq!(message["info"]["id"], "msg_relay_abc");
    assert_eq!(message["info"]["sessionID"], "ses_exact");
    assert_eq!(message["parts"][0]["text"], "hello");
}

#[test]
fn questions_list_none_and_health_reports_the_version() {
    let server = Server::with(vec![(
        "GET",
        "/api/info",
        200,
        json!({"version": "2.5.1", "pid": 1, "urls": [], "paths": {"tmp": "/tmp"}}),
    )]);
    let questions = ask(&server, "GET", "/question", None);
    assert_eq!((questions.status, json_of(&questions)), (200, json!([])));
    assert_eq!(
        ask(&server, "POST", "/question/que_1/reply", Some(json!({}))).status,
        404
    );
    let health = json_of(&ask(&server, "GET", "/global/health", None));
    assert_eq!(health["version"], "2.5.1");
}

#[test]
fn an_answer_not_in_opencode_2s_shape_is_not_trusted() {
    let server = Server::with(vec![(
        "GET",
        "/api/session/ses_exact",
        200,
        json!({"id": "ses_exact"}),
    )]);
    assert_eq!(ask(&server, "GET", "/session/ses_exact", None).status, 502);
}

#[test]
fn a_binding_without_an_api_is_opencode_1_and_writes_none() {
    assert_eq!(Api::default(), Api::V1);
    let value: Value = serde_json::to_value(Api::V2).unwrap();
    assert_eq!(value, json!("v2"));
}

#[test]
fn an_opencode_1_binding_reads_and_writes_exactly_as_before() {
    let written = json!({
        "relay_workspace_id": "rw",
        "owner_id": "owner",
        "session_id": "ses_exact",
        "endpoint": "http://127.0.0.1:4096/",
        "server_pid": 42,
        "server_start": 7,
        "server_uid": 501,
        "executable": "/opt/opencode/bin/opencode",
        "directory": "/work/project",
        "project_id": "prj_exact",
        "opencode_workspace_id": null,
        "credential_reference": "probe:opencode:x",
    });
    let binding: super::super::Binding = serde_json::from_value(written.clone()).unwrap();
    assert_eq!(binding.api, Api::V1);
    assert_eq!(serde_json::to_value(&binding).unwrap(), written);
    let v2 = super::super::Binding {
        api: Api::V2,
        ..binding
    };
    let value = serde_json::to_value(&v2).unwrap();
    assert_eq!(value["api"], "v2");
    let back: super::super::Binding = serde_json::from_value(value).unwrap();
    assert_eq!(back.api, Api::V2);
}
