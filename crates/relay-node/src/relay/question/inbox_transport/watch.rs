//! Watching filed owner-inbox items and delivering their answers back to the
//! asking session.

use super::owner_inbox::{self, Status};
use super::text::{self, Answer, Question};
use super::*;

/// What reading one owner-inbox item returned.
enum ReadItem {
    Pending,
    Answered(Answer),
    Closed(String),
    Failed,
}

fn expire_silently(reference: &str) {
    if let Some(record) = records().get_mut(reference) {
        record.state = State::Expired;
        record.notified = true;
    }
}

impl Core {
    /// Reads `reference`'s items until they are all answered, one closes,
    /// or the question closes here; then delivers, closes or cancels.
    /// Returns the items still open in the inbox: all of them when another
    /// account signed in (left under the one they were filed under), and
    /// any whose cancel did not go through; they stay on disk for the
    /// sweep (`cancel_left_inbox_items`).
    pub(super) async fn watch_question_items(
        &self,
        reference: &str,
        registration: &Registration,
        bound: &Bound,
        token: &Secret,
    ) -> Vec<String> {
        let (items, questions) = match records().get(reference) {
            Some(record) => (record.items.clone(), record.questions.clone()),
            None => return Vec::new(),
        };
        let mut answers: Vec<Option<Answer>> = vec![None; items.len()];
        // Reads that failed in a row: each doubles the wait, up to 16 times
        // `POLL`, so a refusing or unreachable inbox is not read every few
        // seconds for the question's whole life.
        let mut failing: u32 = 0;
        let mut token = token.clone();
        loop {
            let left = records()
                .get(reference)
                .map(|record| record.expires.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            tokio::time::sleep(read_wait(failing, left)).await;
            self.renew_agent_token(registration, &mut token);
            // Another account signed in: nothing more is sent for these
            // items, which stay with the account they were filed under and
            // expire there; the session is told the question closed.
            if !bound.holds(self.plugins.cloud.as_ref()) {
                crate::relay::diagnostics::write(format_args!(
                    "question {reference} closed: the account it was filed under is no longer \
signed in"
                ));
                self.close_inbox_question(reference).await;
                return items;
            }
            match state_of(reference) {
                Some(State::Open) => {}
                // Closed here (expired, or answered in the session's own
                // dialog): the owner no longer needs to answer.
                Some(State::Expired | State::Answered) => {
                    return self.cancel_items(registration, &token, bound, &items).await;
                }
                _ => return Vec::new(),
            }
            if let Some(why) = self
                .poll_open_items(
                    registration,
                    bound,
                    &token,
                    &items,
                    &questions,
                    &mut answers,
                    &mut failing,
                )
                .await
            {
                return self
                    .finish_closed_inbox_question(
                        reference,
                        registration,
                        bound,
                        &token,
                        &items,
                        &answers,
                        &why,
                    )
                    .await;
            }
            if let Some(done) = self.deliver_ready_answers(reference, bound, &answers).await {
                return done;
            }
        }
    }

    /// Updates `token` to the agent's current credential when a relaygate
    /// token is renewed while the question is open.
    fn renew_agent_token(&self, registration: &Registration, token: &mut Secret) {
        if let Some((current, renewed)) = self.agent_credential(&registration.name) {
            if current.agent_id == registration.agent_id {
                *token = renewed;
            }
        }
    }

    async fn read_one_item(
        &self,
        registration: &Registration,
        bound: &Bound,
        token: &Secret,
        item: &str,
        question: &Question,
    ) -> ReadItem {
        let mut body = owner_inbox::read_body(item);
        prove(&mut body, registration, token);
        let view = match post(self.plugins.cloud.as_ref(), bound, body).await {
            Ok(view) => view,
            Err(error) => {
                return match gone(&error) {
                    Some(why) => ReadItem::Closed(why),
                    // Unreachable or refused for now: looked at again later.
                    None => ReadItem::Failed,
                };
            }
        };
        match owner_inbox::status(question, &view) {
            Status::Pending => ReadItem::Pending,
            Status::Answered(answer) => ReadItem::Answered(answer),
            Status::Closed(why) => ReadItem::Closed(why),
        }
    }

    async fn poll_open_items(
        &self,
        registration: &Registration,
        bound: &Bound,
        token: &Secret,
        items: &[String],
        questions: &[Question],
        answers: &mut [Option<Answer>],
        failing: &mut u32,
    ) -> Option<String> {
        for (index, item) in items.iter().enumerate() {
            if answers[index].is_some() {
                continue;
            }
            match self
                .read_one_item(registration, bound, token, item, &questions[index])
                .await
            {
                ReadItem::Pending => *failing = 0,
                ReadItem::Answered(answer) => {
                    *failing = 0;
                    answers[index] = Some(answer);
                }
                ReadItem::Closed(why) => return Some(why),
                ReadItem::Failed => *failing = failing.saturating_add(1),
            }
        }
        None
    }

    async fn finish_closed_inbox_question(
        &self,
        reference: &str,
        registration: &Registration,
        bound: &Bound,
        token: &Secret,
        items: &[String],
        answers: &[Option<Answer>],
        why: &str,
    ) -> Vec<String> {
        crate::relay::diagnostics::write(format_args!(
            "question {reference} closed in the owner's inbox: {why}"
        ));
        // The session (and a spawned Codex's request) is told first:
        // cancelling what is still open is best effort and may be slow.
        self.close_inbox_question(reference).await;
        let open: Vec<String> = items
            .iter()
            .zip(answers)
            .filter(|(_, answer)| answer.is_none())
            .map(|(item, _)| item.clone())
            .collect();
        self.cancel_items(registration, token, bound, &open).await
    }

    async fn deliver_ready_answers(
        &self,
        reference: &str,
        bound: &Bound,
        answers: &[Option<Answer>],
    ) -> Option<Vec<String>> {
        if !answers.iter().all(Option::is_some) {
            return None;
        }
        // The account may have changed while the last read was in
        // flight: an answer read under the one no longer signed in
        // is not delivered.
        if !bound.holds(self.plugins.cloud.as_ref()) {
            crate::relay::diagnostics::write(format_args!(
                "question {reference} closed: the account it was filed under signed out while its answer was read"
            ));
            self.close_inbox_question(reference).await;
            return Some(Vec::new());
        }
        let answers: Vec<Answer> = answers.iter().flatten().cloned().collect();
        match self.deliver_inbox_answers(reference, &answers).await {
            Delivered::Done => Some(Vec::new()),
            Delivered::Later => None,
        }
    }

    /// Closes `reference` before its expiry, as its expiry would: a running
    /// session is told to continue without it, and a spawned Codex's request
    /// is answered with no answers now rather than at the request's deadline.
    async fn close_inbox_question(&self, reference: &str) {
        let via = records()
            .get(reference)
            .map(|record| (record.target.clone(), record.via.clone()));
        close_now(reference);
        self.expire_question(reference).await;
        if let Some((target, Via::Codex { request })) = via {
            let _ = drive::answer_question(&target.id, &request, json!({ "answers": {} }));
        }
    }

    /// Hands `answers` to the session that asked `reference`, once.
    pub(super) async fn deliver_inbox_answers(
        &self,
        reference: &str,
        answers: &[Answer],
    ) -> Delivered {
        let Some((target, agent_id, questions, via)) = take(reference) else {
            return Delivered::Done;
        };
        let registration = match self
            .resolve_inbox_registration(reference, &target, &agent_id)
            .await
        {
            Ok(registration) => registration,
            Err(delivered) => return delivered,
        };
        match via {
            Via::Session => {
                self.deliver_session_inbox_answer(reference, &registration, &questions, answers)
                    .await
            }
            Via::Codex { request } => self.deliver_codex_inbox_answer(
                reference,
                &registration,
                &request,
                &questions,
                answers,
            ),
            Via::OpenCode { request } => {
                self.deliver_opencode_inbox_answer(reference, &registration, request, answers)
                    .await
            }
        }
    }

    async fn resolve_inbox_registration(
        &self,
        reference: &str,
        target: &Target,
        agent_id: &str,
    ) -> Result<Registration, Delivered> {
        let saved = || {
            self.store
                .read(|store| store.registration_for(target).cloned())
                .filter(|registration| registration.agent_id == agent_id)
        };
        if let Some(registration) = saved() {
            return Ok(registration);
        }
        // A spawn that sent the question as its agent before saving
        // its registration (`spawn::intents::started_unsaved`) still
        // holds the session: the answer waits for that registration,
        // until the question expires.
        let (app_data_dir, held) = (self.config.app_data_dir.clone(), target.clone());
        let starting = tokio::task::spawn_blocking(move || {
            crate::relay::spawn::intents::started_unsaved(&app_data_dir, &held)
        })
        .await
        .ok()
        .flatten()
        .is_some_and(|(registration, _)| registration.agent_id == agent_id);
        if starting {
            return Err(self.reopen_or_expire(reference).await);
        }
        // The spawn may have saved its registration and ended its
        // intent between the two reads: one last look.
        if let Some(registration) = saved() {
            return Ok(registration);
        }
        // The session is gone, or is another agent now: nobody to tell.
        expire_silently(reference);
        Err(Delivered::Done)
    }

    async fn reopen_or_expire(&self, reference: &str) -> Delivered {
        if reopen(reference) {
            self.expire_question(reference).await;
            return Delivered::Done;
        }
        Delivered::Later
    }

    async fn deliver_session_inbox_answer(
        &self,
        reference: &str,
        registration: &Registration,
        questions: &[Question],
        answers: &[Answer],
    ) -> Delivered {
        if self.spawned_process_alive(registration).await == Some(false) {
            expire_silently(reference);
            return Delivered::Done;
        }
        let id = format!("question-answer-{reference}");
        let delivery = Delivery {
            id: id.clone(),
            message_id: id,
            reason: Some("dm".into()),
            ..Delivery::default()
        };
        let line = text::answer_line(reference, questions, answers);
        match self
            .deliver_session_text(registration, &delivery, line, InputSource::Requester)
            .await
        {
            InjectOutcome::Retry(_)
            | InjectOutcome::Waiting(_)
            | InjectOutcome::WaitingForTurn(_) => self.reopen_or_expire(reference).await,
            InjectOutcome::Refused(why) => {
                crate::relay::diagnostics::write(format_args!(
                    "the answer to question {reference} was not delivered: {why}"
                ));
                // Closed as at its expiry: the session is told to go on.
                self.close_inbox_question(reference).await;
                Delivered::Done
            }
            InjectOutcome::InDoubt(_) | InjectOutcome::Delivered | InjectOutcome::Accepted(_) => {
                settle(reference);
                crate::relay::diagnostics::write(format_args!(
                    "answer to question {reference} from the owner's inbox delivered to @{}",
                    registration.name
                ));
                Delivered::Done
            }
        }
    }

    fn deliver_codex_inbox_answer(
        &self,
        reference: &str,
        registration: &Registration,
        request: &str,
        questions: &[Question],
        answers: &[Answer],
    ) -> Delivered {
        let value = codex_answer(questions, answers);
        match drive::answer_question(&registration.target.id, request, value) {
            ReplyResult::Answered => settle(reference),
            _ => expire_silently(reference),
        }
        Delivered::Done
    }

    /// A spawned OpenCode: the answer is the reply to its question,
    /// once; an expired one is answered with no answer by its poll.
    async fn deliver_opencode_inbox_answer(
        &self,
        reference: &str,
        registration: &Registration,
        request: String,
        answers: &[Answer],
    ) -> Delivered {
        use crate::relay::opencode_existing::ReplyOutcome;
        // The organization's hold holds the owner's answer as it
        // holds one delivered to any session: kept for later.
        let id = format!("question-answer-{reference}");
        let delivery = Delivery {
            id: id.clone(),
            message_id: id,
            reason: Some("dm".into()),
            ..Delivery::default()
        };
        if self.organization_now_holds(registration, &delivery) {
            return self.reopen_or_expire(reference).await;
        }
        let values: Value = answers.iter().map(|answer| json!(answer.values)).collect();
        let injector = self.plugins.injector.clone();
        let held = registration.clone();
        let epoch = self.claude_delivery.hold_epoch();
        let replied = tokio::task::spawn_blocking(move || {
            injector.opencode_reply(&held, &request, &values, &|| epoch.unchanged())
        })
        .await
        .unwrap_or(ReplyOutcome::Unknown);
        match replied {
            // Taken, or it may have landed: never sent again.
            ReplyOutcome::Taken | ReplyOutcome::Unknown => settle(reference),
            // Answered in OpenCode's own dialog first.
            ReplyOutcome::NoLongerPending => close_in_session(reference),
            ReplyOutcome::Refused => expire_silently(reference),
            // Nothing was sent (the server was out of reach, or the
            // delivery policy changed while the reply was checked),
            // so the owner's answer is kept and tried again at the
            // next look, until the question's expiry answers it with
            // no answer.
            ReplyOutcome::Unavailable | ReplyOutcome::Held => {
                return self.reopen_or_expire(reference).await;
            }
        }
        Delivered::Done
    }
}
