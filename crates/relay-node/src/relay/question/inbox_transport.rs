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

use super::owner_inbox;
use super::text::{self, Question};
use super::*;
use crate::relay::cloud_session::{CloudAccess, CloudAccount, CloudError};
use crate::relay::store::SessionKind;
use std::sync::Arc;

mod filing;
pub(super) mod open_items;
mod watch;

/// The account and sign-in a question's items were filed under. Every
/// later call for them (read, cancel, a refile to find a lost one) goes out
/// as that account only: after a sign-in switch the agent's proof is never
/// sent under another account's bearer.
#[derive(Clone, Debug)]
pub(super) struct Bound {
    account: CloudAccount,
    generation: u64,
}

impl Bound {
    /// The account signed in now, or `None` when signed out.
    fn now(cloud: &dyn CloudAccess) -> Option<Bound> {
        let generation = cloud.identity_sync_generation();
        let account = cloud.account()?;
        (cloud.identity_sync_generation() == generation).then_some(Bound {
            account,
            generation,
        })
    }

    /// Whether the same account and sign-in still hold.
    fn holds(&self, cloud: &dyn CloudAccess) -> bool {
        cloud.account().as_ref() == Some(&self.account)
            && cloud.identity_sync_generation() == self.generation
    }

    fn workspace(&self) -> &str {
        &self.account.workspace_id
    }
}

/// `POST path` with `body` as `bound`'s account only (refused when another
/// is signed in now): the JSON of a 2xx answer, else why not.
async fn post(cloud: &dyn CloudAccess, bound: &Bound, body: Value) -> Result<Value, CloudError> {
    let path = owner_inbox::route(bound.workspace());
    let answer = cloud
        .request_for_account(&bound.account, bound.generation, "POST", path, body)
        .await?;
    if answer.ok() {
        Ok(answer.body)
    } else {
        Err(crate::relay::cloud_session::status_error(&answer))
    }
}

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

/// Cancels `items`, and returns those not settled: an item whose cancel
/// could not be made (out of reach, or refused for now) is still open in
/// the inbox, and is kept for another try until it expires there.
async fn cancel(
    cloud: &dyn CloudAccess,
    bound: &Bound,
    (agent_id, token): (&str, &Secret),
    items: &[String],
) -> Vec<String> {
    let mut open = Vec::new();
    for item in items {
        let mut body = owner_inbox::cancel_body(item);
        body["agent_id"] = json!(agent_id);
        body["agent_token"] = json!(token.expose());
        if !settled(&post(cloud, bound, body).await) {
            open.push(item.clone());
        }
    }
    open
}

/// Whether a cancel settled its item: cancelled, or refused for good
/// because the inbox no longer has it open (gone, or already closed).
fn settled(answer: &Result<Value, CloudError>) -> bool {
    matches!(
        answer,
        Ok(_)
            | Err(CloudError::Status {
                status: 404 | 409 | 410,
                ..
            })
    )
}

/// Why a failed read means the item is gone for good: the control plane
/// refuses a cancelled item's read with 410 `question_cancelled`, so the
/// question closes now rather than at its expiry. Any other failure, a 410
/// without that code (a proxy's, say) or a 404 included, is read again later.
fn gone(error: &CloudError) -> Option<String> {
    match error {
        CloudError::Status {
            status: 410,
            code: Some(code),
            ..
        } if code == "question_cancelled" => Some("it is cancelled".into()),
        _ => None,
    }
}

/// How often the items left open on disk are looked at again.
#[cfg(not(test))]
const SWEEP_EVERY: Duration = Duration::from_secs(60);
#[cfg(test)]
const SWEEP_EVERY: Duration = Duration::from_millis(40);

/// How much sooner an inbox item expires than its question.
const ITEM_MARGIN: Duration = Duration::from_secs(60);

/// How long the watcher waits before its next read, after `failing` failed
/// reads in a row with `left` of the question's life to go: each failure
/// doubles it, up to 16 times `POLL`, except in the last two minutes, when
/// no read is put off. The inbox item closes a minute before the question,
/// and an answer it took near then must still be read in time.
fn read_wait(failing: u32, left: Duration) -> Duration {
    let backoff = if left <= ITEM_MARGIN * 2 {
        0
    } else {
        failing.min(4)
    };
    owner_inbox::POLL * 2u32.pow(backoff)
}

/// How many times an item whose filing answer was lost is filed again to
/// find it, and how long apart.
const RECOVER_TRIES: u32 = 3;
#[cfg(not(test))]
const RECOVER_WAIT: Duration = Duration::from_secs(2);
#[cfg(test)]
const RECOVER_WAIT: Duration = Duration::from_millis(30);

/// Files `body` again under its same key, which gives back the item a lost
/// filing may have made, and cancels it: tried a few times while the inbox
/// is out of reach, then left to expire there, which is logged.
async fn recover(
    cloud: Arc<dyn CloudAccess>,
    bound: Bound,
    (agent_id, token): (String, Secret),
    body: Value,
) {
    for attempt in 1..=RECOVER_TRIES {
        let answer = post(cloud.as_ref(), &bound, body.clone()).await;
        if let Filed::Item(id) = filed(&answer) {
            cancel(cloud.as_ref(), &bound, (&agent_id, &token), &[id]).await;
            return;
        }
        if !maybe_filed(&answer) {
            // Refused: no item to find (or another account is signed in).
            return;
        }
        if attempt < RECOVER_TRIES {
            tokio::time::sleep(RECOVER_WAIT).await;
        }
    }
    crate::relay::diagnostics::write(format_args!(
        "an owner-inbox item whose filing answer was lost could not be found to cancel \
after {RECOVER_TRIES} tries; it stays in the inbox until it expires"
    ));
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
    cloud: Arc<dyn CloudAccess>,
    bound: Bound,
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
            let (cloud, bound) = (cloud.clone(), bound.clone());
            async move { (index, post(cloud.as_ref(), &bound, body).await) }
        })
        .collect();
    let mut outcomes: Vec<Option<Filed>> = vec![None; total];
    let mut lost: Vec<usize> = Vec::new();
    let mut abandoned = false;
    // Abandons, apart from the filings still answering: cancels `ids` at
    // once, and recovers each lost one on its own (`recover`), so neither a
    // slow cancel nor a slow refile holds up another item.
    let let_go = |ids: Vec<String>, refile: Vec<usize>| {
        if !ids.is_empty() {
            let (cloud, bound, agent_id, token) = (
                cloud.clone(),
                bound.clone(),
                agent_id.clone(),
                token.clone(),
            );
            tokio::spawn(async move {
                cancel(cloud.as_ref(), &bound, (&agent_id, &token), &ids).await;
            });
        }
        for index in refile {
            tokio::spawn(recover(
                cloud.clone(),
                bound.clone(),
                (agent_id.clone(), token.clone()),
                bodies[index].clone(),
            ));
        }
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
    /// While the core runs, every `SWEEP_EVERY`: items left behind since
    /// (by an account switch, or a cancel that did not go through) are
    /// cancelled once they can be, until they expire.
    pub(crate) async fn cancel_left_inbox_items_loop(self: Arc<Self>) {
        while !self.stopping() {
            self.cancel_left_inbox_items().await;
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    }

    /// Cancels the inbox items of questions an earlier run filed (or this
    /// one left under an account since signed out) and that nothing here
    /// waits on, as their answers would go nowhere. Items of another
    /// account than the one signed in now are kept for when it signs in
    /// again, until they expire. Returns how many are kept so.
    pub(crate) async fn cancel_left_inbox_items(&self) -> usize {
        let dir = self.config.app_data_dir.clone();
        let entries = open_items::read(&dir);
        let now = Bound::now(self.plugins.cloud.as_ref());
        let now_ms = super::now_ms();
        let mut kept = 0;
        for (reference, entry) in entries {
            // A question this run still has (being filed, open, or having
            // its answer delivered) is its own watcher's to settle.
            let live = state_of(&reference)
                .is_some_and(|state| !matches!(state, State::Answered | State::Expired));
            if live || entry.expires_ms <= now_ms {
                continue;
            }
            let Some(bound) = now.as_ref().filter(|bound| {
                bound.account.site_url == entry.site_url
                    && bound.account.workspace_id == entry.workspace_id
                    && bound.account.user_id == entry.user_id
            }) else {
                kept += 1;
                continue;
            };
            match self.agent_credential(&entry.agent) {
                Some((registration, token)) if registration.agent_id == entry.agent_id => {
                    let open = cancel(
                        self.plugins.cloud.as_ref(),
                        bound,
                        (&entry.agent_id, &token),
                        &entry.items,
                    )
                    .await;
                    if !open.is_empty() {
                        // Not settled yet (out of reach, say): kept, and
                        // tried again at the next sweep.
                        kept += 1;
                        open_items::keep_only(&dir, &reference, open);
                        continue;
                    }
                    crate::relay::diagnostics::write(format_args!(
                        "question {reference}'s owner-inbox items were cancelled: an earlier run \
filed them and nothing here reads their answer now"
                    ));
                }
                _ => crate::relay::diagnostics::write(format_args!(
                    "question {reference}'s owner-inbox items could not be cancelled: its agent \
@{} is gone; they expire in the inbox",
                    entry.agent
                )),
            }
            open_items::forget(&dir, &reference);
        }
        kept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An owner can answer a question a spawned agent asked as its spawn's
    /// agent before the spawn saved its registration: the answer waits for
    /// that registration while the spawn's intent holds the session, and is
    /// dropped as before once nothing holds it.
    #[tokio::test]
    async fn an_answer_before_the_spawn_saves_its_registration_waits_for_it() {
        use crate::relay::question::tests::{core_with, registration, relaycast};
        use crate::relay::spawn::intents;
        use crate::relay::store::Target;
        let (base, _hits) = relaycast(false);
        let target = Target::new(SessionKind::Grok, "01a2ac49-1111-7c12-84ab-3ea665a6557d");
        let asker = registration("asker-early", target.clone(), &base);
        let (core, _temp) = core_with(
            &base,
            &asker,
            true,
            crate::relay::daemon::Plugins::default(),
        );
        core.store
            .remember(|store| store.registrations.retain(|r| r.target != target))
            .unwrap();
        let open = |base_key: &str| {
            let record = Record {
                target: target.clone(),
                agent_id: asker.agent_id.clone(),
                agent: asker.name.clone(),
                inbox: owner_inbox::INBOX.into(),
                inbox_id: String::new(),
                base_key: base_key.into(),
                input_hash: "early".into(),
                expires: Instant::now() + TTL,
                state: State::Open,
                questions: Vec::new(),
                via: Via::Session,
                sending: false,
                notified: false,
                answered_in_session: false,
                confirmed: None,
                items: Vec::new(),
            };
            match reserve(record).unwrap() {
                Reserved::Send { reference, .. } => {
                    opened(&reference);
                    reference
                }
                _ => panic!("not reserved"),
            }
        };
        let answer = vec![text::Answer {
            values: vec!["Yes".into()],
            shown: "Yes".into(),
            brief: None,
        }];

        // The spawn still holds the session as this agent: kept for later.
        let mut intent = intents::tests::intent("asker-early");
        intent.target = Some(target.clone());
        intent.created_ms = chrono::Utc::now().timestamp_millis();
        intent.agent_id = Some(asker.agent_id.clone());
        intent.token = Some(crate::relay::workspace::Secret::new("at_live_early"));
        intents::put(&core.config.app_data_dir, &intent).unwrap();
        let waiting = open("question-early-1");
        assert!(matches!(
            core.deliver_inbox_answers(&waiting, &answer).await,
            Delivered::Later
        ));
        assert_eq!(records().get(&waiting).map(|r| r.state), Some(State::Open));

        // Nothing holds it any more: nobody to tell, as before.
        intent.ended = true;
        intents::put(&core.config.app_data_dir, &intent).unwrap();
        let gone = open("question-early-2");
        assert!(matches!(
            core.deliver_inbox_answers(&gone, &answer).await,
            Delivered::Done
        ));
        assert_eq!(records().get(&gone).map(|r| r.state), Some(State::Expired));
    }

    #[test]
    fn only_a_cancelled_item_closes_the_question_on_a_failed_read() {
        let status = |status, code: Option<&str>| CloudError::Status {
            status,
            message: None,
            code: code.map(Into::into),
        };
        assert!(gone(&status(410, Some("question_cancelled"))).is_some());
        assert!(gone(&status(410, None)).is_none(), "a 410 without the code");
        assert!(gone(&status(410, Some("binding_gone"))).is_none());
        for transient in [404, 409, 429, 500, 503] {
            assert!(
                gone(&status(transient, Some("question_cancelled"))).is_none(),
                "{transient}"
            );
        }
        assert!(gone(&CloudError::SignedOut).is_none());
        assert!(gone(&CloudError::Rejected).is_none());
    }

    #[test]
    fn failing_reads_back_off_but_not_near_the_end() {
        let plenty = TTL;
        assert_eq!(read_wait(0, plenty), owner_inbox::POLL);
        assert_eq!(read_wait(2, plenty), owner_inbox::POLL * 4);
        assert_eq!(read_wait(9, plenty), owner_inbox::POLL * 16);
        // In the last two minutes, a failing inbox is still read every
        // `POLL`, so an answer the item took before it closed is not missed.
        assert_eq!(read_wait(9, ITEM_MARGIN * 2), owner_inbox::POLL);
        assert_eq!(read_wait(9, Duration::from_secs(5)), owner_inbox::POLL);
    }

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
