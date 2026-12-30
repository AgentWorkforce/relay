//! OpenCode 2's server behind the managed route's OpenCode 1 requests.
//!
//! OpenCode 2 removed every route the managed route speaks (`/session`,
//! `/session/status`, `prompt_async`, `/question`, `/global/health`) and kept
//! only `/api/*`. A binding whose `api` is [`Api::V2`] reaches its server
//! through [`V2Http`], which sends each OpenCode 1 request the route makes as
//! its OpenCode 2 equivalent and answers in OpenCode 1's shape, so delivery,
//! readback, the journal and answer correlation stay one implementation:
//!
//! - `GET /session/status` is `GET /api/session/active` (running is `busy`).
//! - `POST /session` is `POST /api/session` in the request's folder, with the
//!   permission rules renamed (`permission`/`pattern`/`action` are
//!   `action`/`resource`/`effect`) both ways, so a server that drops them is
//!   still refused.
//! - `GET /session/{id}` is `GET /api/session/{id}`.
//! - `POST /session/{id}/prompt_async` is `POST /api/session/{id}/prompt`
//!   under the same deterministic message id (OpenCode 2 returns the original
//!   item for a repeated id), queued behind any running work. OpenCode 2's
//!   prompt takes no model: a spawn's model and reasoning effort are set once,
//!   on the session it creates (`POST /session`'s `model`), and a binding's
//!   model options never change, so a prompt's are already the session's. A
//!   reasoning effort with no model cannot be set that way and is refused
//!   before anything is sent.
//! - `GET /session/{id}/message[/{mid}]` reads `/api/session/{id}/message`,
//!   newest first and page by page (at most [`PAGES`] of them); each
//!   assistant message's `parentID` is the user message before it, a
//!   completed one carries the `step-finish` part OpenCode 1 writes, and a
//!   tool the provider ran itself (`executed`) is marked `providerExecuted`
//!   as OpenCode 1 marks it.
//! - `GET /global/health` is `GET /api/info`.
//! - OpenCode 2's question tool asks through a form (`metadata.kind` is
//!   `question`, one field `q<i>` per question, its `title` the header, its
//!   `description` the question and its options' `value` the label).
//!   `GET /question` is `GET /api/form` in the folder, each question form in
//!   OpenCode 1's question-request shape (other forms are not questions and
//!   are left alone), and `POST /question/{id}/reply` is
//!   `POST /api/session/{session}/form/{id}/reply`, each question's labels
//!   as its field's answer: one string, or the list for a multiselect. The
//!   reply carries the form's session and field kinds (`reply_hints`, which
//!   `OpenCodeInjector::reply_question` adds from the request it just
//!   read), so it is one request, sent right after the caller's last check.
//!
//! OpenCode 2 accepts Basic auth only as user `opencode`, whatever
//! `OPENCODE_SERVER_USERNAME` says (`route_authorization`).
use super::{HttpResponse, HttpTransport};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::time::Duration;
use url::Url;

/// Which OpenCode server a binding's process runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Api {
    /// OpenCode 1: the routes the managed route speaks.
    #[default]
    V1,
    /// OpenCode 2: `/api/*`, reached through [`V2Http`].
    V2,
}

impl Api {
    /// OpenCode 1, which a binding written before OpenCode 2 means.
    pub fn is_v1(&self) -> bool {
        *self == Api::V1
    }
}

/// The most messages one `GET /api/session/{id}/message` returns.
const PAGE: usize = 200;

/// The most pages a transcript read follows (`cursor.next`): 10,000
/// messages, where OpenCode 1's read has no bound.
pub const PAGES: usize = 50;

/// OpenCode 1 requests, sent to an OpenCode 2 server.
pub struct V2Http<'a> {
    pub inner: &'a dyn HttpTransport,
}

fn response(status: u16, body: impl Into<Vec<u8>>) -> Option<HttpResponse> {
    Some(HttpResponse {
        status,
        body: body.into(),
    })
}

fn json_response(status: u16, value: &Value) -> Option<HttpResponse> {
    response(status, serde_json::to_vec(value).ok()?)
}

/// `{"data": X}`'s `X`.
fn data(body: &[u8]) -> Option<Value> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    Some(value.get_mut("data")?.take())
}

/// An OpenCode 1 permission rule as OpenCode 2 writes it, and back.
pub fn v2_rule(rule: &Value) -> Value {
    json!({"action": rule["permission"], "resource": rule["pattern"], "effect": rule["action"]})
}

pub fn v1_rule(rule: &Value) -> Value {
    json!({"permission": rule["action"], "pattern": rule["resource"], "action": rule["effect"]})
}

/// OpenCode 1's `{providerID, modelID}` and a `variant` as OpenCode 2's
/// `Model.Ref`.
fn v2_model(model: &Value) -> Option<Value> {
    let mut chosen =
        json!({"id": model["modelID"].as_str()?, "providerID": model["providerID"].as_str()?});
    if let Some(variant) = model.get("variant") {
        chosen["variant"] = variant.clone();
    }
    Some(chosen)
}

/// An OpenCode 2 `Session.Info` in OpenCode 1's session shape.
pub fn v1_session(session: &Value) -> Value {
    let mut out = Map::new();
    for key in ["id", "projectID", "title", "time"] {
        if let Some(value) = session.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    if let Some(directory) = session.pointer("/location/directory") {
        out.insert("directory".into(), directory.clone());
    }
    if let Some(rules) = session["permissions"].as_array() {
        out.insert(
            "permission".into(),
            Value::Array(rules.iter().map(v1_rule).collect()),
        );
    }
    Value::Object(out)
}

/// An OpenCode 2 message in OpenCode 1's `{info, parts}` shape, with
/// `parent` as an assistant message's `parentID`; `None` for the kinds
/// OpenCode 1 has no message for (idle, system, switches).
pub fn v1_message(message: &Value, session_id: &str, parent: Option<&str>) -> Option<Value> {
    let id = message["id"].as_str()?;
    match message["type"].as_str()? {
        "user" => {
            let parts = match message["text"].as_str() {
                Some(text) => vec![json!({"type": "text", "text": text})],
                None => Vec::new(),
            };
            Some(json!({
                "info": {"id": id, "sessionID": session_id, "role": "user", "time": message["time"]},
                "parts": parts,
            }))
        }
        "assistant" => {
            let mut parts: Vec<Value> = message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| match item["type"].as_str()? {
                    "text" => Some(json!({"type": "text", "text": item["text"]})),
                    "tool" => {
                        let mut tool = json!({"type": "tool", "state": item["state"]});
                        if item["executed"] == true {
                            tool["metadata"] = json!({"providerExecuted": true});
                        }
                        Some(tool)
                    }
                    _ => None,
                })
                .collect();
            let finish = message["finish"].as_str();
            let completed = message
                .pointer("/time/completed")
                .is_some_and(Value::is_number);
            if let (Some(finish), true) = (finish, completed) {
                parts.push(json!({
                    "type": "step-finish",
                    "sessionID": session_id,
                    "messageID": id,
                    "reason": finish,
                }));
            }
            let mut info = json!({
                "id": id,
                "sessionID": session_id,
                "role": "assistant",
                "time": message["time"],
                "error": message.get("error").cloned().unwrap_or(Value::Null),
            });
            if let Some(parent) = parent {
                info["parentID"] = json!(parent);
            }
            if let Some(finish) = finish {
                info["finish"] = json!(finish);
            }
            Some(json!({"info": info, "parts": parts}))
        }
        _ => None,
    }
}

/// OpenCode 2 messages, oldest first, in OpenCode 1's shape.
pub fn v1_messages(messages: &[Value], session_id: &str) -> Vec<Value> {
    let mut parent: Option<String> = None;
    let mut out = Vec::new();
    // OpenCode 2 opens a new assistant message for each model retry. An
    // errored attempt is not a terminal provider refusal until idle says
    // this turn failed; otherwise old errors would mask a later reply.
    let mut failed_attempt = None;
    for message in messages {
        match message["type"].as_str() {
            Some("user") => {
                parent = message["id"].as_str().map(str::to_owned);
                failed_attempt = None;
            }
            Some("assistant") => {
                failed_attempt = None;
                if let Some(converted) = v1_message(message, session_id, parent.as_deref()) {
                    if !converted["info"]["error"].is_null() {
                        failed_attempt = Some(converted);
                    } else {
                        out.push(converted);
                    }
                }
                continue;
            }
            Some("idle") => {
                if message["outcome"] == "failed" {
                    if let Some(failed) = failed_attempt.take() {
                        out.push(failed);
                    }
                }
                failed_attempt = None;
            }
            _ => {}
        }
        if let Some(converted) = v1_message(message, session_id, parent.as_deref()) {
            out.push(converted);
        }
    }
    out
}

/// OpenCode 2's running sessions as OpenCode 1's status map.
pub fn v1_status(active: &Value) -> Value {
    let statuses = active
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, status)| {
            let kind = if status["type"] == "running" {
                "busy"
            } else {
                "idle"
            };
            (id.clone(), json!({"type": kind}))
        })
        .collect::<Map<_, _>>();
    Value::Object(statuses)
}

/// An OpenCode 2 question form (`QuestionTool`'s `form.ask`) as OpenCode
/// 1's question request `{id, sessionID, questions, tool?}`; `None` for any
/// other form, or a field that is not one of its questions.
pub fn v1_question(form: &Value) -> Option<Value> {
    if form.pointer("/metadata/kind").and_then(Value::as_str) != Some("question") {
        return None;
    }
    let questions = form["fields"]
        .as_array()?
        .iter()
        .enumerate()
        .map(|(index, field)| {
            if field["key"].as_str()? != format!("q{index}") {
                return None;
            }
            let multiple = match field["type"].as_str()? {
                "string" => false,
                "multiselect" => true,
                _ => return None,
            };
            let options = field["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|option| {
                    let mut choice = json!({"label": option["value"].as_str()?});
                    if let Some(description) = option.get("description") {
                        choice["description"] = description.clone();
                    }
                    Some(choice)
                })
                .collect::<Option<Vec<Value>>>()?;
            let mut question = json!({
                "question": field["description"].as_str()?,
                "header": field["title"].clone(),
                "options": options,
                "multiple": multiple,
            });
            if let Some(custom) = field.get("custom") {
                question["custom"] = custom.clone();
            }
            Some(question)
        })
        .collect::<Option<Vec<Value>>>()?;
    let mut request = json!({
        "id": form["id"].as_str()?,
        "sessionID": form["sessionID"].as_str()?,
        "questions": questions,
    });
    if let Some(tool) = form.pointer("/metadata/tool") {
        request["tool"] = json!({"messageID": tool["messageID"], "callID": tool["id"]});
    }
    Some(request)
}

/// What a reply to the question form `request` (as [`v1_question`] lists
/// it) needs besides the answers: `{sessionID, multiple: [bool per
/// question]}`. `None` for a request not in that shape.
pub fn reply_hints(request: &Value) -> Option<Value> {
    let multiple = request["questions"]
        .as_array()?
        .iter()
        .map(|question| question["multiple"].as_bool())
        .collect::<Option<Vec<bool>>>()?;
    Some(json!({"sessionID": request["sessionID"].as_str()?, "multiple": multiple}))
}

/// OpenCode 1's answers (one list of labels per question) as the question
/// form's `answer`, by [`reply_hints`]: each field `q<i>` its labels, one
/// string for a single-answer question (several joined) and the list for a
/// multiple one. `None` when the answers do not match the questions.
pub fn v2_answer(hints: &Value, answers: &[Value]) -> Option<Value> {
    let multiple = hints["multiple"].as_array()?;
    if multiple.len() != answers.len() {
        return None;
    }
    let mut answer = Map::new();
    for (index, (multiple, labels)) in multiple.iter().zip(answers).enumerate() {
        let labels = labels
            .as_array()?
            .iter()
            .map(|label| label.as_str().map(str::to_string))
            .collect::<Option<Vec<String>>>()?;
        if labels.is_empty() {
            continue;
        }
        let value = match multiple.as_bool()? {
            true => json!(labels),
            false => json!(labels.join(", ")),
        };
        answer.insert(format!("q{index}"), value);
    }
    Some(Value::Object(answer))
}

impl V2Http<'_> {
    /// The pending forms in `directory` (`GET /api/form`), or the server's
    /// answer when it is not 200.
    fn question_forms(
        &self,
        base: &str,
        authorization: &str,
        directory: &Path,
        timeout: Duration,
    ) -> Option<Result<Vec<Value>, HttpResponse>> {
        let mut url = Url::parse(&format!("{base}/api/form")).ok()?;
        url.query_pairs_mut()
            .append_pair("location[directory]", directory.to_str()?);
        let answer = self.send("GET", url.as_str(), authorization, directory, None, timeout)?;
        if answer.status != 200 {
            return Some(Err(answer));
        }
        match data(&answer.body) {
            Some(Value::Array(forms)) => Some(Ok(forms)),
            _ => Some(Err(HttpResponse {
                status: 502,
                body: Vec::new(),
            })),
        }
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        authorization: &str,
        directory: &Path,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Option<HttpResponse> {
        let bytes = body.map(|body| serde_json::to_vec(body).unwrap_or_default());
        self.inner.request(
            method,
            url,
            authorization,
            directory,
            bytes.as_deref(),
            timeout,
        )
    }

    /// A read whose OpenCode 2 answer is `{"data": X}`: `convert(X)` with
    /// the same status, other statuses as they are.
    fn read(
        &self,
        url: &str,
        authorization: &str,
        directory: &Path,
        timeout: Duration,
        convert: &dyn Fn(Value) -> Option<Value>,
    ) -> Option<HttpResponse> {
        let answer = self.send("GET", url, authorization, directory, None, timeout)?;
        if answer.status != 200 {
            return Some(answer);
        }
        match data(&answer.body).and_then(convert) {
            Some(value) => json_response(200, &value),
            // Not OpenCode 2's shape: not the server the binding names.
            None => response(502, Vec::new()),
        }
    }
}

impl HttpTransport for V2Http<'_> {
    fn request(
        &self,
        method: &str,
        url: &str,
        authorization: &str,
        directory: &Path,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Option<HttpResponse> {
        let parsed = Url::parse(url).ok()?;
        if parsed.scheme() != "http" {
            // OpenCode 2 has no plugin socket route.
            return response(404, Vec::new());
        }
        let base = parsed.origin().ascii_serialization();
        let segments: Vec<&str> = parsed.path().trim_matches('/').split('/').collect();
        let api = |path: &str| format!("{base}/api{path}");
        match (method, segments.as_slice()) {
            // Status consumers need the original active map. The delivery
            // adapter below deliberately coalesces unrecognized states to idle.
            ("GET", ["session", "observed-status"]) => self.read(
                &api("/session/active"),
                authorization,
                directory,
                timeout,
                &|active| active.as_object().map(|_| active.clone()),
            ),
            ("GET", ["session", "status"]) => self.read(
                &api("/session/active"),
                authorization,
                directory,
                timeout,
                &|active| Some(v1_status(&active)),
            ),
            ("POST", ["session"]) => {
                let request: Value = serde_json::from_slice(body?).ok()?;
                let mut create = json!({
                    "location": {"directory": directory.to_str()?},
                });
                if let Some(title) = request.get("title") {
                    create["title"] = title.clone();
                }
                if let Some(rules) = request["permission"].as_array() {
                    create["permissions"] = Value::Array(rules.iter().map(v2_rule).collect());
                }
                if let Some(model) = request.get("model") {
                    create["model"] = v2_model(model)?;
                }
                let answer = self.send(
                    "POST",
                    &api("/session"),
                    authorization,
                    directory,
                    Some(&create),
                    timeout,
                )?;
                if answer.status != 200 {
                    return Some(answer);
                }
                match data(&answer.body) {
                    Some(session) => json_response(200, &v1_session(&session)),
                    None => response(502, Vec::new()),
                }
            }
            ("GET", ["session", id]) => self.read(
                &api(&format!("/session/{id}")),
                authorization,
                directory,
                timeout,
                &|session| Some(v1_session(&session)),
            ),
            ("POST", ["session", id, "prompt_async"]) => {
                let request: Value = serde_json::from_slice(body?).ok()?;
                let message_id = request["messageID"].as_str()?;
                let text = request["parts"]
                    .as_array()?
                    .iter()
                    .filter(|part| part["type"] == "text")
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                // The session was created with the binding's model and effort
                // (see the module's notes); an effort alone was never set.
                if request.get("variant").is_some() && request.get("model").is_none() {
                    return response(400, Vec::new());
                }
                let prompt = json!({"id": message_id, "text": text, "delivery": "queue"});
                let answer = self.send(
                    "POST",
                    &api(&format!("/session/{id}/prompt")),
                    authorization,
                    directory,
                    Some(&prompt),
                    timeout,
                )?;
                if answer.status != 200 {
                    return Some(answer);
                }
                let taken = data(&answer.body).is_some_and(|item| {
                    item["id"].as_str() == Some(message_id)
                        && item["sessionID"].as_str() == Some(id)
                });
                // Accepted under the deterministic id, as `prompt_async`'s 204.
                if taken {
                    response(204, Vec::new())
                } else {
                    response(409, Vec::new())
                }
            }
            ("GET", ["session", id, "message", message_id]) => {
                let session_id = id.to_string();
                self.read(
                    &api(&format!("/session/{id}/message/{message_id}")),
                    authorization,
                    directory,
                    timeout,
                    &|message| v1_message(&message, &session_id, None),
                )
            }
            ("GET", ["session", id, "message"]) => {
                let mut newest_first: Vec<Value> = Vec::new();
                let mut url = api(&format!("/session/{id}/message?order=desc&limit={PAGE}"));
                for _ in 0..PAGES {
                    let answer = self.send("GET", &url, authorization, directory, None, timeout)?;
                    if answer.status != 200 {
                        return Some(answer);
                    }
                    let Ok(mut page) = serde_json::from_slice::<Value>(&answer.body) else {
                        return response(502, Vec::new());
                    };
                    let Some(messages) = page["data"].as_array_mut().map(std::mem::take) else {
                        return response(502, Vec::new());
                    };
                    let full = messages.len() >= PAGE;
                    newest_first.extend(messages);
                    match page.pointer("/cursor/next").and_then(Value::as_str) {
                        Some(next) if full => {
                            url = api(&format!("/session/{id}/message?cursor={next}&limit={PAGE}"));
                        }
                        _ => break,
                    }
                }
                newest_first.reverse();
                json_response(200, &Value::Array(v1_messages(&newest_first, id)))
            }
            ("GET", ["global", "health"]) => {
                let answer = self.send(
                    "GET",
                    &api("/info"),
                    authorization,
                    directory,
                    None,
                    timeout,
                )?;
                if answer.status != 200 {
                    return Some(answer);
                }
                let info: Value = serde_json::from_slice(&answer.body).ok()?;
                json_response(200, &json!({"healthy": true, "version": info["version"]}))
            }
            ("GET", ["question"]) => {
                let forms = self.question_forms(&base, authorization, directory, timeout)?;
                let forms = match forms {
                    Ok(forms) => forms,
                    Err(answer) => return Some(answer),
                };
                json_response(
                    200,
                    &Value::Array(forms.iter().filter_map(v1_question).collect()),
                )
            }
            ("POST", ["question", id, "reply"]) => {
                // One request: the form's session and field kinds come with
                // the answers (`reply_hints`), so nothing is read between the
                // caller's last check and the reply.
                let request: Value = serde_json::from_slice(body?).ok()?;
                let (Some(answers), Some(hints)) =
                    (request["answers"].as_array(), request.get("opencode2"))
                else {
                    return response(400, Vec::new());
                };
                let (Some(session), Some(answer)) =
                    (hints["sessionID"].as_str(), v2_answer(hints, answers))
                else {
                    return response(400, Vec::new());
                };
                let answer = self.send(
                    "POST",
                    &api(&format!("/session/{session}/form/{id}/reply")),
                    authorization,
                    directory,
                    Some(&json!({"answer": answer})),
                    timeout,
                )?;
                match answer.status {
                    200 | 204 => response(200, b"true".to_vec()),
                    // `FormNotFoundError`/`FormAlreadySettledError`.
                    404 | 409 => response(404, Vec::new()),
                    status => response(status, answer.body),
                }
            }
            _ => response(404, Vec::new()),
        }
    }
}

#[cfg(test)]
#[path = "v2_tests.rs"]
mod tests;
