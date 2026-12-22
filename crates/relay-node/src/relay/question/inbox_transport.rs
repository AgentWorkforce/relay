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
use std::sync::Arc;

/// What filing one item did: its id, or why it was not filed (refused, not
/// served, or an outcome not known).
#[derive(Clone)]
enum Filed {
    Item(String),
    Not(String),
}

fn filed(answer: &Result<Value, CloudError>) -> Filed {
    match answer {
        Ok(answer) => match owner_inbox::request_id(answer) {
            Some(id) => Filed::Item(id),
            None => Filed::Not("the inbox answered without a request id".into()),
        },
        Err(error) => Filed::Not(error.to_string()),
    }
}

/// Whether a filing that failed may still have filed its item: its answer
/// was lost on the way back (unreachable, or the server failed after
/// taking it), or came back as a success without a readable id; not
/// refused.
fn maybe_filed(answer: &Result<Value, CloudError>) -> bool {
    match answer {
        Ok(answer) => owner_inbox::request_id(answer).is_none(),
        Err(error) => matches!(
            error,
            CloudError::Unreachable | CloudError::Status { status: 500.., .. }
        ),
    }
}

/// The ids of the items that were filed.
fn filed_ids(outcomes: &[Filed]) -> Vec<String> {
    outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            Filed::Item(id) => Some(id.clone()),
            Filed::Not(_) => None,
        })
        .collect()
}

/// The longest filing a question's items may take: well inside the hook's
/// own limit (`ROUTE_LIMIT`), so a slow inbox still leaves time to send the
/// question as a direct message instead.
#[cfg(not(test))]
const FILE_LIMIT: Duration = Duration::from_secs(8);
#[cfg(test)]
const FILE_LIMIT: Duration = Duration::from_millis(300);

/// How long a question that fell back to a direct message keeps its same
/// asks from trying the inbox: a caller that waited on the failed attempt
/// sends the same direct message (one record) instead of filing a second
/// item beside it.
const FELL_BACK_FOR: Duration = Duration::from_secs(20);

/// Questions that fell back to a direct message: by base key and agent id.
fn fell_back() -> MutexGuard<'static, HashMap<(String, String), Instant>> {
    static FELL: OnceLock<Mutex<HashMap<(String, String), Instant>>> = OnceLock::new();
    let mut fell = FELL
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    fell.retain(|_, at| at.elapsed() < FELL_BACK_FOR);
    fell
}

/// Releases `reference`, which the inbox did not take, so the question goes
/// as a direct message; its same asks follow it there for a while.
fn fall_back(reference: &str, base_key: &str, agent_id: &str) {
    fell_back().insert((base_key.to_string(), agent_id.to_string()), Instant::now());
    release(reference);
}

/// The idempotency key of item `index`: the record's key hashed, so a long
/// session id never makes two items share a key.
fn item_key(key: &str, index: usize) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("question-{hex}-{index}")
}

/// Cancels `items`, best effort: an item left open in the inbox only
/// expires there.
async fn cancel(
    cloud: &dyn crate::relay::cloud_session::CloudAccess,
    path: &str,
    (agent_id, token): (&str, &Secret),
    items: &[String],
) {
    for item in items {
        let mut body = owner_inbox::cancel_body(item);
        body["agent_id"] = json!(agent_id);
        body["agent_token"] = json!(token.expose());
        let _ = cloud.request("POST", path.to_string(), Some(body)).await;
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
        (SessionKind::OpenCode | SessionKind::OpenCodeOpen, _) => "question",
        (SessionKind::Antigravity, _) => crate::relay::antigravity::QUESTION_TOOL,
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

/// Files `bodies` together and sends what each filing did to `sent` once
/// they all answered. Unless the question is kept (`kept` answered), every
/// item filed is cancelled: those filed before it was let go at once, the
/// rest as their filing answers; an item whose answer was lost is filed
/// again under its same key to learn its id, then cancelled too.
async fn file_items(
    cloud: Arc<dyn crate::relay::cloud_session::CloudAccess>,
    path: String,
    (agent_id, token): (String, Secret),
    bodies: Vec<Value>,
    mut sent: tokio::sync::oneshot::Sender<Vec<Filed>>,
    mut kept: tokio::sync::oneshot::Receiver<()>,
) {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let total = bodies.len();
    let mut filing: FuturesUnordered<_> = bodies
        .iter()
        .cloned()
        .enumerate()
        .map(|(index, body)| {
            let (cloud, path) = (cloud.clone(), path.clone());
            async move { (index, cloud.request("POST", path, Some(body)).await) }
        })
        .collect();
    let mut outcomes: Vec<Option<Filed>> = vec![None; total];
    let mut lost: Vec<usize> = Vec::new();
    let mut abandoned = false;
    // Abandons, apart from the filings still answering: cancels `ids` at
    // once, then refiles each lost one and cancels its item as its id comes
    // back, so a slow refile never keeps a known item answerable.
    let let_go = |ids: Vec<String>, refile: Vec<usize>| {
        let (cloud, path, agent_id, token) =
            (cloud.clone(), path.clone(), agent_id.clone(), token.clone());
        let bodies: Vec<Value> = refile.iter().map(|&index| bodies[index].clone()).collect();
        tokio::spawn(async move {
            cancel(cloud.as_ref(), &path, (&agent_id, &token), &ids).await;
            for body in bodies {
                let answer = cloud.request("POST", path.clone(), Some(body)).await;
                if let Filed::Item(id) = filed(&answer) {
                    cancel(cloud.as_ref(), &path, (&agent_id, &token), &[id]).await;
                }
            }
        })
    };
    loop {
        tokio::select! {
            next = filing.next() => {
                let Some((index, answer)) = next else { break };
                let outcome = filed(&answer);
                if abandoned {
                    let (ids, refile) = match &outcome {
                        Filed::Item(id) => (vec![id.clone()], Vec::new()),
                        Filed::Not(_) if maybe_filed(&answer) => (Vec::new(), vec![index]),
                        Filed::Not(_) => (Vec::new(), Vec::new()),
                    };
                    let_go(ids, refile);
                } else if maybe_filed(&answer) {
                    lost.push(index);
                }
                outcomes[index] = Some(outcome);
            }
            // The caller stopped waiting (`FILE_LIMIT`): let go of what is
            // filed already, without waiting for the rest.
            () = sent.closed(), if !abandoned => {
                abandoned = true;
                let ids = filed_ids(&outcomes.iter().flatten().cloned().collect::<Vec<_>>());
                let_go(ids, std::mem::take(&mut lost));
            }
        }
    }
    if abandoned {
        return;
    }
    let outcomes: Vec<Filed> = outcomes.into_iter().flatten().collect();
    let ids = filed_ids(&outcomes);
    if sent.send(outcomes).is_err() {
        let_go(ids, lost);
        return;
    }
    if (&mut kept).await.is_err() {
        let_go(ids, lost);
    }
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
        // On a gate-only install the token is the agent's relaygate token,
        // which the site checks with relaygate against this user's synced
        // Desktop identities.
        let account = self.plugins.cloud.account()?;
        if fell_back().contains_key(&(base_key.to_string(), registration.agent_id.clone())) {
            return None;
        }
        let asker = format!("@{} on {}", registration.name, self.config.host_name);
        let total = asked.questions.len();
        // A question whose options, listed in words, cannot all be read in
        // one inbox item goes as a direct message, which takes any length.
        if !asked
            .questions
            .iter()
            .enumerate()
            .all(|(index, question)| owner_inbox::fits(question, index, total, &asker))
        {
            return None;
        }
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
            answered_in_session: false,
        };
        let fell =
            || fell_back().contains_key(&(base_key.to_string(), registration.agent_id.clone()));
        let (reference, key) = loop {
            match reserve(record.clone()) {
                // An attempt this ask waited on marks its fall back before
                // it lets its reservation go: one that fell back between
                // this ask's last look and its reservation is followed.
                Some(Reserved::Send { reference, .. }) if fell() => {
                    release(&reference);
                    return None;
                }
                Some(Reserved::Send { reference, key }) => break (reference, key),
                Some(Reserved::Open { reference, inbox }) => {
                    return Some(Escalation::Sent { reference, inbox })
                }
                Some(Reserved::InFlight) => {
                    tokio::time::sleep(IN_FLIGHT_POLL).await;
                    // The attempt waited on fell back: so does this ask.
                    if fell() {
                        return None;
                    }
                }
                None => {
                    return Some(Escalation::Failed(
                        "no question reference could be made".into(),
                    ))
                }
            }
        };
        let _sending = Sending(reference.clone());
        // Each filing attempt's items are its own: an attempt a caller's
        // deadline cut off cancels what it filed, and the same question
        // asked again must not be handed one of those cancelled items back.
        let mut attempt = [0_u8; 8];
        if getrandom::getrandom(&mut attempt).is_err() {
            attempt = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64)
                .to_le_bytes();
        }
        let key = format!(
            "{key}-{}",
            attempt
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        let source = Source {
            harness: owner_inbox::harness(registration.target.kind).to_string(),
            session_id: registration.target.id.clone(),
            tool: tool(registration.target.kind, &asked.via).to_string(),
            place: place(asked.cwd),
        };
        let path = owner_inbox::route(&account.workspace_id);
        let bodies: Vec<Value> = asked
            .questions
            .iter()
            .enumerate()
            .map(|(index, question)| {
                let mut body = owner_inbox::ask_body(
                    question,
                    (index, total),
                    &asker,
                    &source,
                    &item_key(&key, index),
                    // A minute short of the question's own expiry, so an
                    // answer the inbox took is always read before it closes.
                    TTL.as_secs() / 60 - 1,
                );
                prove(&mut body, registration, token);
                body
            })
            .collect();
        // Filed together, apart from this call. The filing keeps what it
        // filed until this call keeps the question (`keep`); when it does
        // not (past `FILE_LIMIT`, or another item failed), every item filed
        // is cancelled as soon as its filing answers, and one whose answer
        // was lost is filed again under its same key, which gives back the
        // item it may have made, to cancel that too.
        let (sent, outcome) = tokio::sync::oneshot::channel::<Vec<Filed>>();
        let (keep, kept) = tokio::sync::oneshot::channel::<()>();
        {
            let cloud = self.plugins.cloud.clone();
            let (path, agent_id, token) =
                (path.clone(), registration.agent_id.clone(), token.clone());
            tokio::spawn(file_items(
                cloud,
                path,
                (agent_id, token),
                bodies,
                sent,
                kept,
            ));
        }
        let mut outcome = outcome;
        let outcomes = match tokio::time::timeout(FILE_LIMIT, &mut outcome).await {
            Ok(Ok(outcomes)) => outcomes,
            _ => {
                // Dropping `keep` and closing `outcome` tells the filing to
                // cancel what it filed and what it still files.
                outcome.close();
                drop(keep);
                fall_back(&reference, base_key, &registration.agent_id);
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not filed in the owner's inbox within {FILE_LIMIT:?}; \
sent as a direct message",
                    registration.name
                ));
                return None;
            }
        };
        let items = filed_ids(&outcomes);
        if items.len() != outcomes.len() {
            let why = outcomes
                .iter()
                .find_map(|outcome| match outcome {
                    Filed::Not(why) => Some(why.clone()),
                    Filed::Item(_) => None,
                })
                .unwrap_or_default();
            // `keep` dropped: the filing cancels every item it filed.
            drop(keep);
            fall_back(&reference, base_key, &registration.agent_id);
            crate::relay::diagnostics::write(format_args!(
                "question from @{} not filed in the owner's inbox ({why}); sent as a direct \
message",
                registration.name
            ));
            return None;
        }
        if let Some(record) = records().get_mut(&reference) {
            record.items = items;
        }
        let _ = keep.send(());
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

    /// Cancels `items` of `registration`'s question, best effort.
    async fn cancel_items(
        &self,
        registration: &Registration,
        token: &Secret,
        workspace: &str,
        items: &[String],
    ) {
        cancel(
            self.plugins.cloud.as_ref(),
            &owner_inbox::route(workspace),
            (&registration.agent_id, token),
            items,
        )
        .await;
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
        // Reads that failed in a row: each doubles the wait, up to 16 times
        // `POLL`, so a refusing or unreachable inbox is not read every few
        // seconds for the question's whole life.
        let mut failing: u32 = 0;
        let mut token = token.clone();
        loop {
            tokio::time::sleep(owner_inbox::POLL * 2u32.pow(failing.min(4))).await;
            // The agent's current token: a relaygate token is renewed while
            // the question is open, and the old one may be refused.
            if let Some((current, renewed)) = self.agent_credential(&registration.name) {
                if current.agent_id == registration.agent_id {
                    token = renewed;
                }
            }
            let token = &token;
            match state_of(reference) {
                Some(State::Open) => {}
                // Closed here (expired, or answered in the session's own
                // dialog): the owner no longer needs to answer.
                Some(State::Expired | State::Answered) => {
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
                    // Unreachable or refused for now: looked at again later.
                    failing = failing.saturating_add(1);
                    continue;
                };
                failing = 0;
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
                // The session (and a spawned Codex's request) is told first:
                // cancelling what is still open is best effort and may be slow.
                self.close_inbox_question(reference).await;
                let open: Vec<String> = items
                    .iter()
                    .zip(&answers)
                    .filter(|(_, answer)| answer.is_none())
                    .map(|(item, _)| item.clone())
                    .collect();
                self.cancel_items(registration, token, workspace, &open)
                    .await;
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
                        // Closed as at its expiry: the session is told to go on.
                        self.close_inbox_question(reference).await;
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
            // A spawned OpenCode: the answer is the reply to its question,
            // once; an expired one is answered with no answer by its poll.
            Via::OpenCode { request } => {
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
                if self.organization_now_holds(&registration, &delivery) {
                    if reopen(reference) {
                        self.expire_question(reference).await;
                        return Delivered::Done;
                    }
                    return Delivered::Later;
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
                    ReplyOutcome::Refused => closed(reference),
                    // Nothing was sent (the server was out of reach, or the
                    // delivery policy changed while the reply was checked),
                    // so the owner's answer is kept and tried again at the
                    // next look, until the question's expiry answers it with
                    // no answer.
                    ReplyOutcome::Unavailable | ReplyOutcome::Held => {
                        if reopen(reference) {
                            self.expire_question(reference).await;
                            return Delivered::Done;
                        }
                        return Delivered::Later;
                    }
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
    fn only_an_answer_with_a_request_id_is_a_filed_item() {
        assert!(matches!(
            filed(&Ok(json!({"data": {"request_id": "huq_12345678"}}))),
            Filed::Item(id) if id == "huq_12345678"
        ));
        assert!(matches!(filed(&Ok(json!({}))), Filed::Not(_)));
        for error in [
            CloudError::SignedOut,
            CloudError::Rejected,
            CloudError::Unreachable,
            CloudError::Status {
                status: 403,
                message: None,
                code: None,
            },
        ] {
            let lost = matches!(error, CloudError::Unreachable);
            let answer = Err(error);
            assert!(matches!(filed(&answer), Filed::Not(_)));
            assert_eq!(maybe_filed(&answer), lost);
        }
        let failed = Err(CloudError::Status {
            status: 502,
            message: None,
            code: None,
        });
        assert!(maybe_filed(&failed));
        // A success without a readable id may have filed its item too.
        assert!(maybe_filed(&Ok(json!({"data": {"status": "pending"}}))));
        assert!(!maybe_filed(&Ok(
            json!({"data": {"request_id": "huq_12345678"}})
        )));
    }

    #[test]
    fn item_keys_differ_by_item_and_stay_short() {
        let long = format!("question-{}-0123456789abcdef-q0011aabb", "s".repeat(300));
        let (first, second) = (item_key(&long, 0), item_key(&long, 1));
        assert_ne!(first, second);
        assert!(first.len() <= 128 && first.is_ascii(), "{first}");
        assert_eq!(first, item_key(&long, 0), "stable");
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
