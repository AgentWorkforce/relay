//! OpenCode 1 to OpenCode 2 route dispatch and endpoint handlers for [`V2Http`].

use super::{
    data, json_response, response, v1_message, v1_messages, v1_question, v1_session, v1_status,
    v2_answer, v2_model, v2_rule, HttpResponse, V2Http, PAGE, PAGES,
};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

pub(super) struct RequestContext<'a> {
    pub(super) base: &'a str,
    pub(super) authorization: &'a str,
    pub(super) directory: &'a Path,
    pub(super) timeout: Duration,
}

impl RequestContext<'_> {
    fn api(&self, path: &str) -> String {
        format!("{}/api{path}", self.base)
    }
}

impl V2Http<'_> {
    pub(super) fn dispatch(
        &self,
        method: &str,
        segments: &[&str],
        ctx: &RequestContext<'_>,
        body: Option<&[u8]>,
    ) -> Option<HttpResponse> {
        match (method, segments) {
            // Status consumers need the original active map. The delivery
            // adapter below deliberately coalesces unrecognized states to idle.
            ("GET", ["session", "observed-status"]) => self.read(
                &ctx.api("/session/active"),
                ctx.authorization,
                ctx.directory,
                ctx.timeout,
                &|active| active.as_object().map(|_| active.clone()),
            ),
            ("GET", ["session", "status"]) => self.read(
                &ctx.api("/session/active"),
                ctx.authorization,
                ctx.directory,
                ctx.timeout,
                &|active| Some(v1_status(&active)),
            ),
            ("POST", ["session"]) => self.create_session(ctx, body),
            ("GET", ["session", id]) => self.read(
                &ctx.api(&format!("/session/{id}")),
                ctx.authorization,
                ctx.directory,
                ctx.timeout,
                &|session| Some(v1_session(&session)),
            ),
            ("POST", ["session", id, "prompt_async"]) => self.prompt_async(ctx, id, body),
            ("GET", ["session", id, "message", message_id]) => {
                let session_id = (*id).to_string();
                self.read(
                    &ctx.api(&format!("/session/{id}/message/{message_id}")),
                    ctx.authorization,
                    ctx.directory,
                    ctx.timeout,
                    &|message| v1_message(&message, &session_id, None),
                )
            }
            ("GET", ["session", id, "message"]) => self.list_messages(ctx, id),
            ("GET", ["global", "health"]) => self.health(ctx),
            ("GET", ["question"]) => self.list_questions(ctx),
            ("POST", ["question", id, "reply"]) => self.reply_question(ctx, id, body),
            _ => response(404, Vec::new()),
        }
    }

    fn create_session(
        &self,
        ctx: &RequestContext<'_>,
        body: Option<&[u8]>,
    ) -> Option<HttpResponse> {
        let request: Value = serde_json::from_slice(body?).ok()?;
        let mut create = json!({
            "location": {"directory": ctx.directory.to_str()?},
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
            &ctx.api("/session"),
            ctx.authorization,
            ctx.directory,
            Some(&create),
            ctx.timeout,
        )?;
        if answer.status != 200 {
            return Some(answer);
        }
        match data(&answer.body) {
            Some(session) => json_response(200, &v1_session(&session)),
            None => response(502, Vec::new()),
        }
    }

    fn prompt_async(
        &self,
        ctx: &RequestContext<'_>,
        id: &str,
        body: Option<&[u8]>,
    ) -> Option<HttpResponse> {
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
            &ctx.api(&format!("/session/{id}/prompt")),
            ctx.authorization,
            ctx.directory,
            Some(&prompt),
            ctx.timeout,
        )?;
        if answer.status != 200 {
            return Some(answer);
        }
        let taken = data(&answer.body).is_some_and(|item| {
            item["id"].as_str() == Some(message_id) && item["sessionID"].as_str() == Some(id)
        });
        // Accepted under the deterministic id, as `prompt_async`'s 204.
        if taken {
            response(204, Vec::new())
        } else {
            response(409, Vec::new())
        }
    }

    fn list_messages(&self, ctx: &RequestContext<'_>, id: &str) -> Option<HttpResponse> {
        let mut newest_first: Vec<Value> = Vec::new();
        let mut url = ctx.api(&format!("/session/{id}/message?order=desc&limit={PAGE}"));
        for _ in 0..PAGES {
            let answer = self.send(
                "GET",
                &url,
                ctx.authorization,
                ctx.directory,
                None,
                ctx.timeout,
            )?;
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
                    url = ctx.api(&format!("/session/{id}/message?cursor={next}&limit={PAGE}"));
                }
                _ => break,
            }
        }
        newest_first.reverse();
        json_response(200, &Value::Array(v1_messages(&newest_first, id)))
    }

    fn health(&self, ctx: &RequestContext<'_>) -> Option<HttpResponse> {
        let answer = self.send(
            "GET",
            &ctx.api("/info"),
            ctx.authorization,
            ctx.directory,
            None,
            ctx.timeout,
        )?;
        if answer.status != 200 {
            return Some(answer);
        }
        let info: Value = serde_json::from_slice(&answer.body).ok()?;
        json_response(200, &json!({"healthy": true, "version": info["version"]}))
    }

    fn list_questions(&self, ctx: &RequestContext<'_>) -> Option<HttpResponse> {
        let forms = self.question_forms(ctx.base, ctx.authorization, ctx.directory, ctx.timeout)?;
        let forms = match forms {
            Ok(forms) => forms,
            Err(answer) => return Some(answer),
        };
        json_response(
            200,
            &Value::Array(forms.iter().filter_map(v1_question).collect()),
        )
    }

    fn reply_question(
        &self,
        ctx: &RequestContext<'_>,
        id: &str,
        body: Option<&[u8]>,
    ) -> Option<HttpResponse> {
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
            &ctx.api(&format!("/session/{session}/form/{id}/reply")),
            ctx.authorization,
            ctx.directory,
            Some(&json!({"answer": answer})),
            ctx.timeout,
        )?;
        match answer.status {
            200 | 204 => response(200, b"true".to_vec()),
            // `FormNotFoundError`/`FormAlreadySettledError`.
            404 | 409 => response(404, Vec::new()),
            status => response(status, answer.body),
        }
    }
}
