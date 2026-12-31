//! Submit and read a private owner question as a kernel-identified session.
//! Cloud verifies the agent or room credential and chooses the inbox.

use super::{Outbound, OutboundError, Request};
use crate::relay::cloud_session::{status_error, CloudError};
use crate::relay::session_cli::{owner_question_id, owner_question_key};
use crate::relay::store::{Registration, Target};
use crate::relay::workspace::Secret;
use serde_json::{json, Value};

fn invalid(message: &str) -> OutboundError {
    OutboundError::new(400, "invalid_owner_question", message)
}

/// The priorities an owner question takes: `blocking` when dependent work
/// has stopped, `urgent` when the answer is time-sensitive, `normal` else.
pub(crate) const SEVERITIES: [&str; 3] = ["blocking", "urgent", "normal"];
/// The fewest and most structured choices one question carries.
pub(crate) const MIN_CHOICES: usize = 2;
pub(crate) const MAX_CHOICES: usize = 10;
/// The longest question, choice label and choice description, in UTF-16
/// code units as the inbox counts them.
const MAX_QUESTION: usize = 4_000;
const MAX_LABEL: usize = 200;
const MAX_DESCRIPTION: usize = 500;
/// The fields a structured ask takes; any other is refused.
const ASK_FIELDS: [&str; 8] = [
    "question",
    "severity",
    "idempotency_key",
    "choices",
    "yes_no",
    "multi_select",
    "allow_other",
    "expires_in_minutes",
];
/// The longest a question waits for its answer (the inbox's version-1 cap);
/// without `expires_in_minutes` it waits 60 minutes.
pub(crate) const MAX_EXPIRES_IN_MINUTES: u64 = 1_440;

/// Cloud's route for the owner's questions in `workspace`, under the
/// signed-in Desktop's `/cloud/api/v1`: it files a question, and reads one by
/// `request_id`, each call proved by the asking agent's `agent_id` and
/// `agent_token`. Hook-captured questions use the same route.
pub(crate) fn route(workspace: &str) -> String {
    format!(
        "/workspaces/{}/messaging/owner-questions",
        crate::relay::cloud_session::segment(workspace)
    )
}

/// A choice id: 1–64 ASCII letters, digits, `_` or `-` (`yes`, `no`, `o1`).
pub(crate) fn choice_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// The choices `yes_no: true` stands for.
pub(crate) fn yes_no_choices() -> Value {
    json!([{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}])
}

fn text_field(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.encode_utf16().count() <= max && !value.contains('\0')
}

/// A choice's label or description, as the inbox takes it: no control
/// character other than a tab or line break.
fn choice_text(value: &str, max: usize) -> bool {
    text_field(value, max)
        && !value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
}

fn input(request: &Request) -> Result<Value, OutboundError> {
    match (request.method.as_str(), request.query.as_slice()) {
        // The structured form: one JSON object, as `ask_owner_question` takes.
        ("POST", []) => {
            let value: Value = serde_json::from_slice(&request.body).map_err(|_| {
                invalid("Send the owner question as a JSON object, or its text with severity and idempotency_key.")
            })?;
            ask_object(&value)
        }
        // The plain form: the body is the question's text.
        ("POST", [first, second]) => {
            let (severity, key) = if first.0 == "severity" {
                (first, second)
            } else {
                (second, first)
            };
            if severity.0 != "severity" || key.0 != "idempotency_key" {
                return Err(invalid("Supply severity and idempotency_key."));
            }
            let question = std::str::from_utf8(&request.body).unwrap_or_default();
            ask_object(&json!({
                "question": question,
                "severity": severity.1,
                "idempotency_key": key.1,
            }))
        }
        ("GET", [(field, request_id)])
            if field == "request_id"
                && owner_question_id(request_id)
                && request.body.is_empty() =>
        {
            Ok(json!({"request_id": request_id}))
        }
        _ => Err(invalid(
            "Submit a question with severity and idempotency_key, or read by request_id.",
        )),
    }
}

fn bool_flag(value: &Value, name: &str) -> Result<bool, OutboundError> {
    match &value[name] {
        Value::Null => Ok(false),
        Value::Bool(flag) => Ok(*flag),
        _ => Err(invalid(&format!("Set {name} to true or false."))),
    }
}

fn checked_expiry(value: &Value) -> Result<Option<u64>, OutboundError> {
    match &value["expires_in_minutes"] {
        Value::Null => Ok(None),
        minutes => match minutes.as_u64() {
            Some(minutes @ 1..=MAX_EXPIRES_IN_MINUTES) => Ok(Some(minutes)),
            _ => Err(invalid(
                "Set expires_in_minutes to a whole number of minutes from 1 to 1440.",
            )),
        },
    }
}

fn apply_choice_options(
    body: &mut Value,
    choices: Option<Value>,
    yes_no: bool,
    multi_select: bool,
    allow_other: bool,
) -> Result<(), OutboundError> {
    let Some(choices) = choices else {
        if multi_select || allow_other {
            return Err(invalid(
                "multi_select and allow_other need choices or yes_no.",
            ));
        }
        return Ok(());
    };
    body["choices"] = choices;
    if multi_select {
        if yes_no {
            return Err(invalid("A yes/no question takes one answer."));
        }
        body["multi_select"] = json!(true);
    }
    if allow_other {
        body["allow_other"] = json!(true);
    }
    Ok(())
}

/// The inbox's body for an `ask_owner_question` object: its question,
/// severity and key, with its structured choices checked and `yes_no`
/// expanded to Yes and No. Every other field is refused, so a caller can
/// never name an owner, an agent or another inbox.
pub(crate) fn ask_object(value: &Value) -> Result<Value, OutboundError> {
    let fields = value
        .as_object()
        .ok_or_else(|| invalid("Send the owner question as a JSON object."))?;
    if let Some(field) = fields
        .keys()
        .find(|key| !ASK_FIELDS.contains(&key.as_str()))
    {
        return Err(invalid(&format!(
            "Remove {field:?}: an owner question takes question, severity, idempotency_key, choices, yes_no, multi_select, allow_other and expires_in_minutes."
        )));
    }
    let severity = value["severity"].as_str().unwrap_or_default();
    if !SEVERITIES.contains(&severity) {
        return Err(invalid("Set severity to blocking, urgent or normal."));
    }
    let key = value["idempotency_key"].as_str().unwrap_or_default();
    if !owner_question_key(key) {
        return Err(invalid(
            "Use a stable idempotency_key of 1–128 UTF-16 code units.",
        ));
    }
    let question = value["question"].as_str().unwrap_or_default().trim();
    if !text_field(question, MAX_QUESTION) {
        return Err(invalid("Send a question of 1–4000 UTF-16 code units."));
    }
    let (yes_no, multi_select, allow_other) = (
        bool_flag(value, "yes_no")?,
        bool_flag(value, "multi_select")?,
        bool_flag(value, "allow_other")?,
    );
    let choices = match (&value["choices"], yes_no) {
        (Value::Null, false) => None,
        (Value::Null, true) => Some(yes_no_choices()),
        (_, true) => return Err(invalid("Use yes_no or choices, not both.")),
        (choices, false) => Some(checked_choices(choices)?),
    };
    let mut body = json!({"question": question, "severity": severity, "idempotency_key": key});
    if let Some(minutes) = checked_expiry(value)? {
        body["expires_in_minutes"] = json!(minutes);
    }
    apply_choice_options(&mut body, choices, yes_no, multi_select, allow_other)?;
    Ok(body)
}

/// `choices` as the inbox takes them: 2–10 objects of a unique `id`, a
/// `label` and an optional `description`, and nothing else.
fn checked_choices(choices: &Value) -> Result<Value, OutboundError> {
    let refused = || {
        invalid(&format!(
            "Give {MIN_CHOICES}–{MAX_CHOICES} choices, each {{\"id\", \"label\", \"description\"?}} with a unique id of 1–64 letters, digits, _ or -, a label of 1–200 and a description of up to 500 UTF-16 code units."
        ))
    };
    let list = choices.as_array().ok_or_else(refused)?;
    if !(MIN_CHOICES..=MAX_CHOICES).contains(&list.len()) {
        return Err(refused());
    }
    let mut ids = Vec::with_capacity(list.len());
    let mut out = Vec::with_capacity(list.len());
    for choice in list {
        let fields = choice.as_object().ok_or_else(refused)?;
        if fields
            .keys()
            .any(|key| !matches!(key.as_str(), "id" | "label" | "description"))
        {
            return Err(refused());
        }
        let id = choice["id"].as_str().filter(|id| choice_id(id));
        let label = choice["label"]
            .as_str()
            .map(str::trim)
            .filter(|label| choice_text(label, MAX_LABEL));
        let (Some(id), Some(label)) = (id, label) else {
            return Err(refused());
        };
        if ids.contains(&id) {
            return Err(refused());
        }
        ids.push(id);
        let mut checked = json!({"id": id, "label": label});
        match &choice["description"] {
            Value::Null => {}
            Value::String(text) if text.trim().is_empty() => {}
            Value::String(text) if choice_text(text.trim(), MAX_DESCRIPTION) => {
                checked["description"] = json!(text.trim());
            }
            _ => return Err(refused()),
        }
        out.push(checked);
    }
    Ok(Value::Array(out))
}

/// `body` as the inbox takes it: a new question goes as version 1 of the
/// inbox (structured choices, a 60-minute default lifetime and a
/// 1440-minute cap). Added only here, past every check of what the caller
/// sent, so a checked question can be checked again unchanged.
fn for_inbox(mut body: Value) -> Value {
    if body.get("question").is_some() {
        body["inbox_version"] = json!(1);
    }
    body
}

/// Calls through Copilot's authenticated question hook use the tool's name
/// followed by a JSON object in the built-in ask_user's question field.
pub(super) fn copilot_input(question: &str) -> Option<Result<Value, OutboundError>> {
    let question = question.trim_start();
    let (tool, args) = question.split_at(question.find(char::is_whitespace)?);
    if !matches!(tool, "ask_owner_question" | "get_owner_question") {
        return None;
    }
    Some((|| {
        let value: Value = serde_json::from_str(args)
            .map_err(|_| invalid("Send the owner question arguments as a JSON object."))?;
        let args = value
            .as_object()
            .ok_or_else(|| invalid("Use a JSON object."))?;
        if tool == "ask_owner_question" {
            return ask_object(&value);
        }
        if args.len() == 1 {
            if let Some(id) = value["request_id"]
                .as_str()
                .filter(|id| owner_question_id(id))
            {
                return Ok(json!({"request_id": id}));
            }
        }
        Err(invalid("Read an owner question by its request_id alone."))
    })())
}

fn response(value: Value, expected_id: Option<&str>) -> Result<Value, OutboundError> {
    let question = value.get("data").unwrap_or(&value);
    if question["request_id"].as_str().is_none_or(|id| {
        !owner_question_id(id) || expected_id.is_some_and(|expected| expected != id)
    }) || !matches!(
        question["status"].as_str(),
        Some("pending" | "answered" | "expired" | "cancelled")
    ) {
        return Err(OutboundError::new(
            502,
            "invalid_owner_question_response",
            "Agent Relay did not return a valid owner question. Reuse the same key if retrying.",
        ));
    }
    // The chosen ids: `choice_ids`, or the single `choice_id` alone.
    let mut choice_ids: Vec<&str> = question["choice_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| choice_id(id))
        .collect();
    if choice_ids.is_empty() {
        choice_ids.extend(question["choice_id"].as_str().filter(|id| choice_id(id)));
    }
    // Return only the question result, never upstream credentials or extra fields.
    Ok(json!({
        "request_id": question["request_id"],
        "status": question["status"],
        "severity": question["severity"],
        "answer": question["answer"],
        "choice_id": choice_ids.first(),
        "choice_ids": choice_ids,
        "other": question["other"].as_str(),
        "expires_at": question["expires_at"],
    }))
}

fn cloud_error(error: CloudError) -> OutboundError {
    match error {
        CloudError::SignedOut | CloudError::Rejected | CloudError::AccessBlocked(_) => {
            OutboundError::new(403, "owner_inbox_unavailable", error.to_string())
        }
        CloudError::Status {
            status, message, ..
        } if (400..500).contains(&status) => OutboundError::new(
            status,
            "owner_question_refused",
            message.unwrap_or_else(|| {
                format!("Agent Relay refused the owner question (HTTP {status}).")
            }),
        ),
        _ => OutboundError::new(
            503,
            "owner_inbox_unavailable",
            "Agent Relay could not reach the owner inbox. Reuse the same key if retrying.",
        ),
    }
}

impl Outbound {
    pub(super) async fn owner_question(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
        connect: bool,
    ) -> Result<Value, OutboundError> {
        let body = input(request)?;
        let expected_id = body["request_id"].as_str().map(str::to_owned);
        let value = if connect {
            let (caller, room) = self.connect_session(pid, uid).await?;
            self.admit(&caller.target.key())?;
            if room.is_control_room() {
                // Its seat bearer is the self-hosted Control's alone.
                return Err(OutboundError::new(
                    501,
                    "owner_inbox_unavailable",
                    "A self-hosted Relay Connect room has no owner inbox. Report the blocker to whoever assigned the work.",
                ));
            }
            let cloud = self.core.plugins.connect_cloud.clone();
            let connect_id = room.connect_id.clone();
            let body = for_inbox(body);
            tokio::task::spawn_blocking(move || {
                cloud.owner_question(room.site(), &room.connect_id, &room.token, &body)
            })
            .await
            .map_err(|_| {
                crate::relay::connect::connect_internal_error("owner_question", &connect_id)
            })??
        } else {
            let (caller, registration, token) = self.authorize(pid, uid).await?;
            if registration.target != caller.target {
                return Err(OutboundError::not_registered());
            }
            return self
                .workspace_owner_question(registration, token, body)
                .await;
        };
        response(value, expected_id.as_deref())
    }

    /// Called only after the Copilot hook proved the chat from its held
    /// runtime and the account generation was checked.
    pub(super) async fn copilot_owner_question(
        &self,
        target: &Target,
        body: Value,
    ) -> Result<Value, OutboundError> {
        let workspace = self
            .core
            .workspace()
            .ok_or_else(|| OutboundError::not_registered())?;
        let (registration, token) = self
            .core
            .store
            .read(|store| {
                let current = store.registration_for(target)?;
                store
                    .credential_named(current.display_name())
                    .filter(|(registered, _)| {
                        registered.target == *target
                            && registered.base_url == workspace.base_url
                            && self.core.key_for(registered).as_ref() == Some(&workspace.key)
                    })
            })
            .ok_or_else(|| OutboundError::not_registered())?;
        self.workspace_owner_question(registration, token, body)
            .await
    }

    async fn workspace_owner_question(
        &self,
        registration: Registration,
        token: Secret,
        mut body: Value,
    ) -> Result<Value, OutboundError> {
        if registration.missing_since.is_some() {
            return Err(OutboundError::not_registered());
        }
        self.admit(&registration.target.key())?;
        let cloud = &self.core.plugins.cloud;
        let generation = cloud.identity_sync_generation();
        let account = cloud
            .account()
            .ok_or_else(|| cloud_error(CloudError::SignedOut))?;
        // Stores from the first build kept no key on the registration: its
        // key is then the current one when the origin matches (`key_for`).
        let key = self.core.key_for(&registration);
        let matches_workspace = self.core.store.read(|store| {
            store.cloud.as_ref().is_some_and(|workspace| {
                workspace.account_workspace_id.as_deref() == Some(account.workspace_id.as_str())
                    && workspace.base_url == registration.base_url
                    && !workspace.key.expose().is_empty()
                    && key.as_ref() == Some(&workspace.key)
                    && registration.gate.is_none()
            }) && store.owner_of(&registration.agent_id).is_none_or(|owner| {
                // An owner saved before a Cloud workspace was attached
                // names none; the key and origin above tie it to this one.
                account.user_id.as_ref() == Some(&owner.user_id)
                    && owner
                        .workspace_id
                        .as_deref()
                        .is_none_or(|id| id == account.workspace_id)
            })
        });
        if !matches_workspace {
            return Err(OutboundError::new(
                403,
                "owner_inbox_unavailable",
                "This session does not belong to the signed-in Agent Relay workspace. Rejoin the session before asking an owner question.",
            ));
        }
        let path = route(&account.workspace_id);
        let expected_id = body["request_id"].as_str().map(str::to_owned);
        body = for_inbox(body);
        body["agent_id"] = json!(registration.agent_id);
        body["agent_token"] = json!(token.expose());
        let answer = cloud
            .request_for_account(&account, generation, "POST", path, body)
            .await
            .map_err(cloud_error)?;
        if cloud.account().as_ref() != Some(&account)
            || cloud.identity_sync_generation() != generation
        {
            return Err(cloud_error(CloudError::Rejected));
        }
        if answer.status == 429 {
            return Err(OutboundError::owner_question_rate_limit(
                "Workspace",
                answer.retry_after_secs,
            ));
        }
        if !answer.ok() {
            return Err(cloud_error(status_error(&answer)));
        }
        response(answer.body, expected_id.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(extra: Value) -> Result<Value, OutboundError> {
        let mut value = json!({
            "question": "  Ship the release?  ",
            "severity": "blocking",
            "idempotency_key": "release-1",
        });
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        ask_object(&value)
    }

    #[test]
    fn a_yes_no_question_is_sent_with_yes_and_no_choices() {
        let body = ask(json!({"yes_no": true})).unwrap();
        assert_eq!(
            body,
            json!({
                "question": "Ship the release?",
                "severity": "blocking",
                "idempotency_key": "release-1",
                "choices": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}],
            })
        );
        assert!(
            body.get("yes_no").is_none(),
            "yes_no never reaches the inbox"
        );
        assert!(ask(json!({"yes_no": true, "multi_select": true})).is_err());
        assert!(ask(json!({"yes_no": true, "choices": yes_no_choices()})).is_err());
        assert!(ask(json!({"yes_no": "yes"})).is_err());
        // An open question carries no choice fields.
        let open = ask(json!({"yes_no": false})).unwrap();
        assert!(open.get("choices").is_none());
    }

    #[test]
    fn every_severity_is_taken_and_nothing_else() {
        for severity in SEVERITIES {
            assert_eq!(
                ask(json!({"severity": severity})).unwrap()["severity"],
                severity
            );
        }
        for severity in [json!("low"), json!(""), Value::Null, json!(1)] {
            assert!(ask(json!({"severity": severity})).is_err(), "{severity}");
        }
    }

    #[test]
    fn choices_are_checked_and_passed_as_the_inbox_takes_them() {
        let body = ask(json!({
            "choices": [
                {"id": "main", "label": " Use main ", "description": "The default"},
                {"id": "next_2", "label": "Use next", "description": "  "},
                {"id": "o-3", "label": "Wait"},
            ],
            "multi_select": true,
            "allow_other": true,
        }))
        .unwrap();
        assert_eq!(
            body["choices"],
            json!([
                {"id": "main", "label": "Use main", "description": "The default"},
                {"id": "next_2", "label": "Use next"},
                {"id": "o-3", "label": "Wait"},
            ])
        );
        assert_eq!(body["multi_select"], true);
        assert_eq!(body["allow_other"], true);
        let choice = |n: usize| json!({"id": format!("o{n}"), "label": format!("Option {n}")});
        let ten: Vec<Value> = (1..=10).map(choice).collect();
        assert!(ask(json!({"choices": ten})).is_ok());
        for refused in [
            json!([choice(1)]),
            Value::Array((1..=11).map(choice).collect()),
            json!([choice(1), choice(1)]),
            json!([choice(1), {"id": "bad id", "label": "x"}]),
            json!([choice(1), {"id": "", "label": "x"}]),
            json!([choice(1), {"id": "x".repeat(65), "label": "x"}]),
            json!([choice(1), {"id": "b", "label": " "}]),
            json!([choice(1), {"id": "b", "label": "x".repeat(201)}]),
            json!([choice(1), {"id": "b", "label": "x", "description": "x".repeat(501)}]),
            json!([choice(1), {"id": "b", "label": "x", "owner": "other"}]),
            json!([choice(1), {"id": "b", "label": "x\u{7}y"}]),
            json!([choice(1), {"id": "b", "label": "x", "description": "a\u{1b}[31m"}]),
            json!([choice(1), "b"]),
            json!("o1,o2"),
        ] {
            assert!(ask(json!({"choices": refused})).is_err(), "{refused}");
        }
        assert!(ask(json!({"multi_select": true})).is_err());
        assert!(ask(json!({"allow_other": true})).is_err());
        // A line break in a description is fine.
        assert!(ask(
            json!({"choices": [choice(1), {"id": "b", "label": "x", "description": "a\nb"}]})
        )
        .is_ok());
    }

    /// What the probe sends (`SessionCommand::owner_question_body`) passes
    /// the socket's check unchanged, for every option it can carry.
    #[test]
    fn a_checked_question_passes_the_check_again_unchanged() {
        for extra in [
            json!({}),
            json!({"yes_no": true, "expires_in_minutes": 90}),
            json!({"choices": [{"id": "a", "label": "A", "description": "First"}, {"id": "b", "label": "B"}],
                   "multi_select": true, "allow_other": true}),
        ] {
            let checked = ask(extra).unwrap();
            assert!(checked.get("inbox_version").is_none());
            assert_eq!(ask_object(&checked).unwrap(), checked);
            assert_eq!(for_inbox(checked.clone())["inbox_version"], 1);
        }
        assert!(for_inbox(json!({"request_id": "huq_abcdefgh"}))
            .get("inbox_version")
            .is_none());
    }

    #[test]
    fn a_question_waits_up_to_a_day() {
        assert!(ask(json!({})).unwrap().get("expires_in_minutes").is_none());
        assert_eq!(
            ask(json!({"expires_in_minutes": 1440})).unwrap()["expires_in_minutes"],
            1440
        );
        for minutes in [json!(0), json!(1441), json!(1.5), json!("60"), json!(-1)] {
            assert!(
                ask(json!({"expires_in_minutes": minutes})).is_err(),
                "{minutes}"
            );
        }
    }

    #[test]
    fn a_caller_can_name_no_owner_agent_or_other_field() {
        for field in ["agent_id", "agent_token", "owner", "workspace_id", "source"] {
            let error = ask(json!({ field: "x" })).unwrap_err();
            assert_eq!(error.code, "invalid_owner_question");
        }
    }

    #[test]
    fn the_plain_and_json_socket_forms_build_the_same_body() {
        let request = |query: Vec<(&str, &str)>, body: &str| Request {
            method: "POST".into(),
            path: "/owner/questions".into(),
            query: query
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            headers: Default::default(),
            body: body.as_bytes().to_vec(),
        };
        let plain = input(&request(
            vec![("idempotency_key", "k1"), ("severity", "urgent")],
            "Which branch?",
        ))
        .unwrap();
        let structured = input(&request(
            vec![],
            r#"{"question":"Which branch?","severity":"urgent","idempotency_key":"k1"}"#,
        ))
        .unwrap();
        assert_eq!(plain, structured);
        let yes_no = input(&request(
            vec![],
            r#"{"question":"Ship?","severity":"normal","idempotency_key":"k2","yes_no":true}"#,
        ))
        .unwrap();
        assert_eq!(yes_no["choices"], yes_no_choices());
        assert!(input(&request(vec![], "Which branch?")).is_err());
        assert!(input(&request(vec![("severity", "urgent")], "Which branch?")).is_err());
    }

    #[test]
    fn a_read_returns_the_chosen_ids_and_nothing_upstream_added() {
        let answered = response(
            json!({"data": {
                "request_id": "huq_abcdefgh", "status": "answered", "severity": "blocking",
                "answer": "Yes", "choice_ids": ["yes"], "choice_id": "yes",
                "agent_token": "secret", "owner": {"id": "u1"},
            }}),
            Some("huq_abcdefgh"),
        )
        .unwrap();
        assert_eq!(
            answered,
            json!({
                "request_id": "huq_abcdefgh", "status": "answered", "severity": "blocking",
                "answer": "Yes", "choice_id": "yes", "choice_ids": ["yes"], "other": null,
                "expires_at": null,
            })
        );
        // A lone choice_id is read as the one chosen id.
        let single = response(
            json!({"request_id": "huq_abcdefgh", "status": "answered", "choice_id": "no"}),
            None,
        )
        .unwrap();
        assert_eq!(single["choice_ids"], json!(["no"]));
        let several = response(
            json!({"request_id": "huq_abcdefgh", "status": "answered", "choice_ids": ["o1", "bad id", "o3"]}),
            None,
        )
        .unwrap();
        assert_eq!(several["choice_ids"], json!(["o1", "o3"]));
        assert_eq!(several["choice_id"], "o1");
        let pending = response(
            json!({"request_id": "huq_abcdefgh", "status": "pending"}),
            None,
        )
        .unwrap();
        assert_eq!(pending["choice_ids"], json!([]));
        assert_eq!(pending["choice_id"], Value::Null);
        assert!(response(
            json!({"request_id": "huq_abcdefgh", "status": "cancelled"}),
            None
        )
        .is_ok());
        assert!(response(
            json!({"request_id": "huq_abcdefgh", "status": "answered"}),
            Some("huq_other123")
        )
        .is_err());
    }

    #[test]
    fn one_route_files_and_reads() {
        assert_eq!(
            route("ws 1"),
            "/workspaces/ws%201/messaging/owner-questions"
        );
    }

    #[test]
    fn copilot_takes_the_structured_form() {
        let ask = copilot_input(
            r#"ask_owner_question {"question":"Ship?","severity":"normal","idempotency_key":"k","yes_no":true}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ask["choices"], yes_no_choices());
        assert!(copilot_input(
            r#"ask_owner_question {"question":"Ship?","severity":"normal","idempotency_key":"k","owner":"x"}"#
        )
        .unwrap()
        .is_err());
        assert_eq!(
            copilot_input(r#"get_owner_question {"request_id":"huq_abcdefgh"}"#)
                .unwrap()
                .unwrap(),
            json!({"request_id": "huq_abcdefgh"})
        );
        assert!(copilot_input("Which branch?").is_none());
        // Any whitespace after the tool's name, never Copilot's own dialog.
        let spaced = copilot_input(
            "  ask_owner_question\n{\"question\":\"Ship?\",\"severity\":\"urgent\",\"idempotency_key\":\"k\"}",
        )
        .unwrap()
        .unwrap();
        assert_eq!(spaced["severity"], "urgent");
    }
}
