//! Escalation through the owner's inbox (`owner_inbox`): filing a record's
//! questions, watching them for their answer, and handing the answer to the
//! session as the direct-message transport would.
//!
//! A record filed here has no `inbox_id`, so no direct message can answer
//! it (`check` refuses every sender). Its items are watched every
//! `owner_inbox::POLL` while it is open. When every item is answered the
//! answers are delivered once (`Record::state` goes `Delivering`, then
//! `Answered`); an item that expired or was cancelled in the inbox closes the
//! question as its own expiry would. When the question expires here first,
//! its items are cancelled.

use super::owner_inbox::{self, Source, Status};
use super::text::{self, Answer, Question};
use super::*;
use crate::relay::cloud_session::CloudError;
use crate::relay::store::SessionKind;

/// What filing one item did.
enum Filed {
    Item(String),
    /// The route is not served here, or nobody is signed in: the question
    /// goes as a direct message.
    NotServed,
    /// Refused, or failed: why. `unknown` when it may still have been filed.
    Failed {
        why: String,
        unknown: bool,
    },
}

fn filed(answer: Result<Value, CloudError>) -> Filed {
    match answer {
        Ok(answer) => match owner_inbox::request_id(&answer) {
            Some(id) => Filed::Item(id),
            None => Filed::Failed {
                why: "the inbox answered without a request id".into(),
                unknown: true,
            },
        },
        Err(CloudError::SignedOut | CloudError::GateOnly { .. }) => Filed::NotServed,
        Err(CloudError::Status {
            status: 404 | 405 | 501,
            ..
        }) => Filed::NotServed,
        Err(error @ CloudError::Unreachable) => Filed::Failed {
            why: error.to_string(),
            unknown: true,
        },
        Err(error @ CloudError::Status { status, .. }) if status >= 500 || status == 408 => {
            Filed::Failed {
                why: error.to_string(),
                unknown: true,
            }
        }
        Err(error) => Filed::Failed {
            why: error.to_string(),
            unknown: false,
        },
    }
}

/// Adds the asking agent's proof to `body`: its id and its own Relaycast
/// token, from which the inbox derives the owner.
fn prove(body: &mut Value, registration: &Registration, token: &Secret) {
    body["agent_id"] = json!(registration.agent_id);
    body["agent_token"] = json!(token.expose());
}

/// The tool a harness asks with, as its hooks name it.
fn tool(kind: SessionKind, via: &Via) -> &'static str {
    match (kind, via) {
        (_, Via::Codex { .. }) => "requestUserInput",
        (SessionKind::Codex, _) => "request_user_input",
        (SessionKind::ClaudeTerminal | SessionKind::ClaudeCloud, _) => "AskUserQuestion",
        (SessionKind::Copilot, _) => "ask_user",
        (SessionKind::Grok | SessionKind::GrokOpen, _) => "ask_user_question",
        (SessionKind::Devin, _) => "ask_user_question",
        _ => "",
    }
}

/// `repo (branch)`, or the folder's name.
fn place(cwd: &str) -> String {
    let path = std::path::Path::new(cwd);
    match text::repository(path) {
        Some((repo, branch)) => format!("{repo} ({branch})"),
        None => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

/// The record's state now, or `None` once it is gone.
fn state_of(reference: &str) -> Option<State> {
    records().get(reference).map(|record| record.state)
}

/// Takes an open record for delivery, past its answer: its agent's id, its
/// questions and its harness. `None` when it is not open.
fn take(reference: &str) -> Option<(Target, String, Vec<Question>, Via)> {
    let mut records = records();
    let record = records.get_mut(reference)?;
    if record.state != State::Open {
        return None;
    }
    record.state = State::Delivering;
    Some((
        record.target.clone(),
        record.agent_id.clone(),
        record.questions.clone(),
        record.via.clone(),
    ))
}

/// Closes `reference` now, for the session to be told as at its expiry.
fn close_now(reference: &str) {
    if let Some(record) = records().get_mut(reference) {
        if record.state.pending() {
            record.state = State::Open;
            record.expires = Instant::now();
        }
    }
}

/// What delivering an answer did.
enum Delivered {
    Done,
    /// The session could not take it yet: tried again at the next look.
    Later,
}

impl Core {
    /// Files `asked` as items in the owner's inbox: `None` when the inbox
    /// is not served here (or nobody is signed in) and the question goes as
    /// a direct message instead.
    pub(super) async fn escalate_to_owner_inbox(
        &self,
        registration: &Registration,
        asked: &Asked<'_>,
        token: &Secret,
        base_key: &str,
        input_hash: &str,
    ) -> Option<Escalation> {
        let account = self.plugins.cloud.account()?;
        let record = Record {
            target: registration.target.clone(),
            agent_id: registration.agent_id.clone(),
            agent: registration.name.clone(),
            inbox: owner_inbox::INBOX.into(),
            // No direct message answers it.
            inbox_id: String::new(),
            base_key: base_key.to_string(),
            input_hash: input_hash.to_string(),
            expires: Instant::now() + TTL,
            state: State::Open,
            questions: asked.questions.clone(),
            via: asked.via.clone(),
            sending: false,
            notified: false,
            items: Vec::new(),
        };
        let (reference, key) = loop {
            match reserve(record.clone()) {
                Some(Reserved::Send { reference, key }) => break (reference, key),
                Some(Reserved::Open { reference, inbox }) => {
                    return Some(Escalation::Sent { reference, inbox })
                }
                Some(Reserved::InFlight) => tokio::time::sleep(IN_FLIGHT_POLL).await,
                None => {
                    return Some(Escalation::Failed(
                        "no question reference could be made".into(),
                    ))
                }
            }
        };
        let _sending = Sending(reference.clone());
        let source = Source {
            harness: owner_inbox::harness(registration.target.kind).to_string(),
            session_id: registration.target.id.clone(),
            tool: tool(registration.target.kind, &asked.via).to_string(),
            place: place(asked.cwd),
        };
        let asker = format!("@{} on {}", registration.name, self.config.host_name);
        let path = owner_inbox::route(&account.workspace_id);
        let total = asked.questions.len();
        let mut items = Vec::with_capacity(total);
        for (index, question) in asked.questions.iter().enumerate() {
            let mut body = owner_inbox::ask_body(
                question,
                (index, total),
                &asker,
                &source,
                &format!("{key}-{index}"),
                TTL.as_secs() / 60,
            );
            prove(&mut body, registration, token);
            let answer = self
                .plugins
                .cloud
                .request("POST", path.clone(), Some(body))
                .await;
            match filed(answer) {
                Filed::Item(id) => items.push(id),
                Filed::NotServed if items.is_empty() => {
                    release(&reference);
                    return None;
                }
                Filed::NotServed => {
                    self.cancel_items(registration, token, &account.workspace_id, &items)
                        .await;
                    release(&reference);
                    return None;
                }
                Filed::Failed { why, unknown } => {
                    if unknown {
                        // It may have been filed: kept unsent, so asking again
                        // files it under the same keys, which the inbox
                        // replays.
                        return Some(Escalation::Failed(format!(
                            "the question may not have reached {}: {why}",
                            owner_inbox::INBOX
                        )));
                    }
                    self.cancel_items(registration, token, &account.workspace_id, &items)
                        .await;
                    release(&reference);
                    return Some(Escalation::Failed(format!(
                        "the question was not filed in {}: {why}",
                        owner_inbox::INBOX
                    )));
                }
            }
        }
        if let Some(record) = records().get_mut(&reference) {
            record.items = items;
        }
        opened(&reference);
        crate::relay::diagnostics::write(format_args!(
            "question {reference} from @{} filed in the owner's inbox",
            registration.name
        ));
        if let Some(core) = self.arc() {
            let watched = reference.clone();
            let (workspace, token) = (account.workspace_id.clone(), token.clone());
            let registration = registration.clone();
            tokio::spawn(async move {
                core.watch_question_items(&watched, &registration, &workspace, &token)
                    .await;
            });
            let expiring = reference.clone();
            let core = self.arc();
            tokio::spawn(async move {
                tokio::time::sleep(TTL).await;
                if let Some(core) = core {
                    core.expire_question(&expiring).await;
                }
            });
        }
        Some(Escalation::Sent {
            reference,
            inbox: owner_inbox::INBOX.into(),
        })
    }

    /// Cancels `items`, best effort: an item left open in the inbox only
    /// expires there.
    async fn cancel_items(
        &self,
        registration: &Registration,
        token: &Secret,
        workspace: &str,
        items: &[String],
    ) {
        let path = owner_inbox::route(workspace);
        for item in items {
            let mut body = owner_inbox::cancel_body(item);
            prove(&mut body, registration, token);
            let _ = self
                .plugins
                .cloud
                .request("POST", path.clone(), Some(body))
                .await;
        }
    }

    /// Reads `reference`'s items until they are all answered, one closes,
    /// or the question closes here; then delivers, closes or cancels.
    async fn watch_question_items(
        &self,
        reference: &str,
        registration: &Registration,
        workspace: &str,
        token: &Secret,
    ) {
        let (items, questions) = match records().get(reference) {
            Some(record) => (record.items.clone(), record.questions.clone()),
            None => return,
        };
        let mut answers: Vec<Option<Answer>> = vec![None; items.len()];
        loop {
            tokio::time::sleep(owner_inbox::POLL).await;
            match state_of(reference) {
                Some(State::Open) => {}
                // Closed here (expired): the owner no longer needs to answer.
                Some(State::Expired) => {
                    self.cancel_items(registration, token, workspace, &items)
                        .await;
                    return;
                }
                _ => return,
            }
            let mut closed = None;
            for (index, item) in items.iter().enumerate() {
                if answers[index].is_some() {
                    continue;
                }
                let mut body = owner_inbox::read_body(item);
                prove(&mut body, registration, token);
                let path = owner_inbox::route(workspace);
                let Ok(view) = self.plugins.cloud.request("POST", path, Some(body)).await else {
                    // Unreachable for now: looked at again next time.
                    continue;
                };
                match owner_inbox::status(&questions[index], &view) {
                    Status::Pending => {}
                    Status::Answered(answer) => answers[index] = Some(answer),
                    Status::Closed(why) => {
                        closed = Some(why);
                        break;
                    }
                }
            }
            if let Some(why) = closed {
                crate::relay::diagnostics::write(format_args!(
                    "question {reference} closed in the owner's inbox: {why}"
                ));
                let open: Vec<String> = items
                    .iter()
                    .zip(&answers)
                    .filter(|(_, answer)| answer.is_none())
                    .map(|(item, _)| item.clone())
                    .collect();
                self.cancel_items(registration, token, workspace, &open)
                    .await;
                close_now(reference);
                self.expire_question(reference).await;
                return;
            }
            if answers.iter().all(Option::is_some) {
                let answers: Vec<Answer> = answers.iter().flatten().cloned().collect();
                match self.deliver_inbox_answers(reference, &answers).await {
                    Delivered::Done => return,
                    Delivered::Later => continue,
                }
            }
        }
    }

    /// Hands `answers` to the session that asked `reference`, once.
    async fn deliver_inbox_answers(&self, reference: &str, answers: &[Answer]) -> Delivered {
        let Some((target, agent_id, questions, via)) = take(reference) else {
            return Delivered::Done;
        };
        let Some(registration) = self
            .store
            .read(|store| store.registration_for(&target).cloned())
            .filter(|registration| registration.agent_id == agent_id)
        else {
            // The session is gone, or is another agent now: nobody to tell.
            if let Some(record) = records().get_mut(reference) {
                record.state = State::Expired;
                record.notified = true;
            }
            return Delivered::Done;
        };
        let closed = |reference: &str| {
            if let Some(record) = records().get_mut(reference) {
                record.state = State::Expired;
                record.notified = true;
            }
        };
        match via {
            Via::Session => {
                if self.spawned_process_alive(&registration).await == Some(false) {
                    closed(reference);
                    return Delivered::Done;
                }
                let id = format!("question-answer-{reference}");
                let delivery = Delivery {
                    id: id.clone(),
                    message_id: id,
                    reason: Some("dm".into()),
                    ..Delivery::default()
                };
                let line = text::answer_line(reference, &questions, answers);
                match self
                    .deliver_session_text(&registration, &delivery, line, InputSource::Requester)
                    .await
                {
                    InjectOutcome::Retry(_)
                    | InjectOutcome::Waiting(_)
                    | InjectOutcome::WaitingForTurn(_) => {
                        if reopen(reference) {
                            self.expire_question(reference).await;
                            return Delivered::Done;
                        }
                        Delivered::Later
                    }
                    InjectOutcome::Refused(why) => {
                        crate::relay::diagnostics::write(format_args!(
                            "the answer to question {reference} was not delivered: {why}"
                        ));
                        closed(reference);
                        Delivered::Done
                    }
                    InjectOutcome::InDoubt(_)
                    | InjectOutcome::Delivered
                    | InjectOutcome::Accepted(_) => {
                        settle(reference);
                        crate::relay::diagnostics::write(format_args!(
                            "answer to question {reference} from the owner's inbox delivered to @{}",
                            registration.name
                        ));
                        Delivered::Done
                    }
                }
            }
            Via::Codex { request } => {
                let value = codex_answer(&questions, answers);
                match drive::answer_question(&registration.target.id, &request, value) {
                    ReplyResult::Answered => settle(reference),
                    _ => closed(reference),
                }
                Delivered::Done
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unserved_routes_and_signed_out_fall_back_to_a_direct_message() {
        let status = |status| CloudError::Status {
            status,
            message: None,
            code: None,
        };
        for error in [
            CloudError::SignedOut,
            CloudError::GateOnly {
                relaygate_url: None,
            },
            status(404),
            status(405),
            status(501),
        ] {
            assert!(matches!(filed(Err(error)), Filed::NotServed));
        }
        assert!(matches!(
            filed(Err(status(503))),
            Filed::Failed { unknown: true, .. }
        ));
        assert!(matches!(
            filed(Err(CloudError::Unreachable)),
            Filed::Failed { unknown: true, .. }
        ));
        assert!(matches!(
            filed(Err(status(403))),
            Filed::Failed { unknown: false, .. }
        ));
        assert!(matches!(
            filed(Ok(json!({"data": {"request_id": "huq_12345678"}}))),
            Filed::Item(id) if id == "huq_12345678"
        ));
        assert!(matches!(
            filed(Ok(json!({}))),
            Filed::Failed { unknown: true, .. }
        ));
    }

    #[test]
    fn each_harness_names_its_ask_tool() {
        assert_eq!(
            tool(SessionKind::ClaudeTerminal, &Via::Session),
            "AskUserQuestion"
        );
        assert_eq!(
            tool(SessionKind::Codex, &Via::Session),
            "request_user_input"
        );
        assert_eq!(
            tool(
                SessionKind::Codex,
                &Via::Codex {
                    request: "r".into()
                }
            ),
            "requestUserInput"
        );
        assert_eq!(tool(SessionKind::Copilot, &Via::Session), "ask_user");
    }
}
