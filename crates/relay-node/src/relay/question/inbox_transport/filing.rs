//! Filing questions in the owner's inbox and cancelling them.

use super::owner_inbox::{self, Source};
use super::*;

impl Core {
    /// Files `asked` as items in the owner's inbox: `None` when the inbox
    /// is not served here (or nobody is signed in) and the question goes as
    /// a direct message instead.
    pub(in crate::relay::question) async fn escalate_to_owner_inbox(
        &self,
        registration: &Registration,
        asked: &Asked<'_>,
        source_tool: Option<&str>,
        token: &Secret,
        base_key: &str,
        input_hash: &str,
    ) -> Option<Escalation> {
        // On a gate-only install the token is the agent's relaygate token,
        // which the site checks with relaygate against this user's synced
        // Desktop identities.
        // Every call for this question's items goes out as this account.
        let bound = Bound::now(self.plugins.cloud.as_ref())?;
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
            confirmed: None,
        };
        let (reference, key) = match self
            .reserve_inbox_record(record, base_key, &registration.agent_id)
            .await
        {
            Ok(Some(reserved)) => reserved,
            Ok(None) => return None,
            Err(escalation) => return Some(escalation),
        };
        let _sending = Sending(reference.clone());
        let bodies =
            build_inbox_bodies(registration, asked, source_tool, token, &asker, &key, total);
        let (sent, outcome) = tokio::sync::oneshot::channel::<Vec<Filed>>();
        let (keep, kept) = tokio::sync::oneshot::channel::<()>();
        // Filed together, apart from this call. The filing keeps what it
        // filed until this call keeps the question (`keep`); when it does
        // not (past `FILE_LIMIT`, or another item failed), every item filed
        // is cancelled as soon as its filing answers, and one whose answer
        // was lost is filed again under its same key, which gives back the
        // item it may have made, to cancel that too.
        {
            let cloud = self.plugins.cloud.clone();
            let (agent_id, token) = (registration.agent_id.clone(), token.clone());
            tokio::spawn(file_items(
                cloud,
                bound.clone(),
                (agent_id, token),
                bodies,
                sent,
                kept,
            ));
        }
        let items = self
            .await_inbox_filing(&reference, registration, base_key, outcome, keep)
            .await?;
        if let Some(record) = records().get_mut(&reference) {
            record.items = items.clone();
        }
        // Kept on disk while it is open: a core that restarts cancels them,
        // as nothing would be left to read their answer.
        open_items::remember(
            &self.config.app_data_dir,
            &reference,
            open_items::Entry::new(&bound, registration, items),
        );
        opened(&reference);
        crate::relay::diagnostics::write(format_args!(
            "question {reference} from @{} filed in the owner's inbox",
            registration.name
        ));
        self.spawn_inbox_tasks(&reference, registration, &bound, token);
        Some(Escalation::Sent {
            reference,
            inbox: owner_inbox::INBOX.into(),
        })
    }

    async fn reserve_inbox_record(
        &self,
        record: Record,
        base_key: &str,
        agent_id: &str,
    ) -> Result<Option<(String, String)>, Escalation> {
        let fell = || fell_back().contains_key(&(base_key.to_string(), agent_id.to_string()));
        loop {
            match reserve(record.clone()) {
                // An attempt this ask waited on marks its fall back before
                // it lets its reservation go: one that fell back between
                // this ask's last look and its reservation is followed.
                Some(Reserved::Send { reference, .. }) if fell() => {
                    release(&reference);
                    return Ok(None);
                }
                Some(Reserved::Send { reference, key }) => return Ok(Some((reference, key))),
                Some(Reserved::Open { reference, inbox }) => {
                    return Err(Escalation::Sent { reference, inbox });
                }
                Some(Reserved::InFlight) => {
                    tokio::time::sleep(IN_FLIGHT_POLL).await;
                    // The attempt waited on fell back: so does this ask.
                    if fell() {
                        return Ok(None);
                    }
                }
                None => {
                    return Err(Escalation::Failed(
                        "no question reference could be made".into(),
                    ));
                }
            }
        }
    }

    async fn await_inbox_filing(
        &self,
        reference: &str,
        registration: &Registration,
        base_key: &str,
        mut outcome: tokio::sync::oneshot::Receiver<Vec<Filed>>,
        keep: tokio::sync::oneshot::Sender<()>,
    ) -> Option<Vec<String>> {
        let outcomes = match tokio::time::timeout(FILE_LIMIT, &mut outcome).await {
            Ok(Ok(outcomes)) => outcomes,
            _ => {
                // Dropping `keep` and closing `outcome` tells the filing to
                // cancel what it filed and what it still files.
                outcome.close();
                drop(keep);
                fall_back(reference, base_key, &registration.agent_id);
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
            fall_back(reference, base_key, &registration.agent_id);
            crate::relay::diagnostics::write(format_args!(
                "question from @{} not filed in the owner's inbox ({why}); sent as a direct \
message",
                registration.name
            ));
            return None;
        }
        let _ = keep.send(());
        Some(items)
    }

    fn spawn_inbox_tasks(
        &self,
        reference: &str,
        registration: &Registration,
        bound: &Bound,
        token: &Secret,
    ) {
        if let Some(core) = self.arc() {
            let watched = reference.to_string();
            let (bound, token) = (bound.clone(), token.clone());
            let registration = registration.clone();
            tokio::spawn(async move {
                // Left open under an account no longer signed in: kept on
                // disk, to be cancelled once that account is back.
                let left = core
                    .watch_question_items(&watched, &registration, &bound, &token)
                    .await;
                open_items::keep_only(&core.config.app_data_dir, &watched, left);
            });
            let expiring = reference.to_string();
            let core = self.arc();
            tokio::spawn(async move {
                tokio::time::sleep(TTL).await;
                if let Some(core) = core {
                    core.expire_question(&expiring).await;
                }
            });
        }
    }

    /// Cancels `items` of `registration`'s question; returns those still
    /// open in the inbox.
    pub(super) async fn cancel_items(
        &self,
        registration: &Registration,
        token: &Secret,
        bound: &Bound,
        items: &[String],
    ) -> Vec<String> {
        cancel(
            self.plugins.cloud.as_ref(),
            bound,
            (&registration.agent_id, token),
            items,
        )
        .await
    }
}

fn build_inbox_bodies(
    registration: &Registration,
    asked: &Asked<'_>,
    source_tool: Option<&str>,
    token: &Secret,
    asker: &str,
    base_key: &str,
    total: usize,
) -> Vec<Value> {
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
        "{base_key}-{}",
        attempt
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let source = Source {
        harness: owner_inbox::harness(registration.target.kind).to_string(),
        session_id: registration.target.id.clone(),
        tool: source_tool
            .unwrap_or_else(|| tool(registration.target.kind, &asked.via))
            .to_string(),
        place: place(asked.cwd),
    };
    asked
        .questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let mut body = owner_inbox::ask_body(
                question,
                (index, total),
                asker,
                &source,
                &item_key(&key, index),
                // A minute short of the question's own expiry, so an
                // answer the inbox took is read before it closes.
                (TTL - ITEM_MARGIN).as_secs() / 60,
            );
            prove(&mut body, registration, token);
            body
        })
        .collect()
}
