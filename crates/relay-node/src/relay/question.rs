//! Question escalation: a question a session asks its person (Claude's
//! `AskUserQuestion`, a spawned Codex's `item/tool/requestUserInput`, and
//! the others `coverage` lists) is
//! taken over and the session keeps working. With nobody named in
//! `question_escalation_inbox` it is filed in the owner's Agent Relay inbox
//! ("Needs your input") with a severity and its options as structured
//! choices, answered there with a tap (`owner_inbox`, `inbox_transport`).
//! Where that inbox is not served, or `question_escalation_inbox` names an
//! agent, it is sent over Relaycast as a direct message instead, to the
//! owner's person identity or that agent, as follows.
//!
//! The direct-message inbox answers with `answer <ref> <n|text>`; only the
//! inbox, by its immutable agent id, may. The answer reaches the session as
//! one line of native input. A question not answered within 30 minutes
//! expires: a session still running whose question a hook refused (Claude
//! Code, Codex, Devin, Grok, Copilot) is told to continue without it, and a
//! spawned Codex's `requestUserInput` is answered with no answers, as an
//! unanswered request always is.
//!
//! Unlike the spawn approval requests (`harness::claude::requests`), the
//! question's text and options are copied into the message: that is what
//! the inbox needs to answer it. The setting is on unless turned off; a
//! question that cannot be delivered is asked in the session as it would be
//! with the setting off.
//!
//! Records are kept in memory only, for an hour past their expiry so a late
//! reply still hears why it was not delivered. A record is kept before its
//! message is sent, under an idempotency key of its own (the session, what
//! was asked, and the record's reference). When the send fails outright the
//! record is dropped; when its outcome is unknown (a timeout, an answer that
//! could not be read) it is kept unsent: a reply to it is refused, and the
//! same question asked again is sent again under the same key, so Relaycast
//! keeps one message however many times it was tried.
//!
//! A record is sent by one caller at a time (`Record::sending`): the same
//! question asked again while its message is on the way waits for that
//! send's outcome instead of sending it again, and only a record still
//! unsent is opened by a send that finishes.
//!
//! A reply to a question is only taken as an answer while escalation is on
//! and the asking session has a record of that reference; any other
//! `answer q…` message is an ordinary direct message. While an answer is
//! being delivered the record is `Delivering`: a second reply and the expiry
//! timer wait for the outcome, so one question is never answered twice. An
//! answer the session cannot take yet (a spawned Claude still in its turn)
//! is not acknowledged: the question opens again and the same reply is read
//! again on a later pass. An answer that may have arrived is never typed
//! again, and the inbox is told it may not have.
//!
//! A managed OpenCode session's question is read from its own server
//! (`opencode_question_loop`) and stays open in OpenCode's dialog as well:
//! the first answer wins. One answered there is closed, and the inbox's
//! late answer is refused; the inbox's answer is one reply to OpenCode.
//!
//! A question past its expiry tells its session so once, whichever
//! of the timer and a late reply closes it first (`Record::notified`).

pub mod coverage;
pub mod owner_inbox;
pub mod settings;
pub mod text;

mod harnesses;
mod opencode;
mod records;
mod reply;

pub use records::{escalated, input_hash, reason, Via, CODEX_LIMIT, ROUTE_LIMIT, TTL};
pub(crate) use records::{pending_for_status, PendingQuestion};

use crate::relay::client;
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps;
use crate::relay::store::Registration;
use crate::relay::workspace::Secret;
use opencode::close_in_session;
use opencode::now_ms;
#[cfg(test)]
use opencode::{close_answered_in_session, OPENCODE_TRIED_FILE};
#[cfg(test)]
use records::{check, expire, expire_now, known, set_state, Unchecked, KEEP};
use records::{
    open_for, opened, outcome_unknown, records, release, reopen, reserve, settle, Record, Reserved,
    Sending, State, IN_FLIGHT_POLL,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use text::{Answer, Asker, Question};

// Re-exported for child modules (`inbox_transport`, `tests`) that import `super::*`.
use crate::relay::codex::app_server::drive;
use crate::relay::codex::app_server::drive::ReplyResult;
use crate::relay::delivery::policy::Delivery;
use crate::relay::delivery::session_text::InputSource;
use crate::relay::inject::InjectOutcome;
#[cfg(test)]
use crate::relay::spawn::drive::OwnerReply;
use crate::relay::store::Target;

/// Codex's answer to `requestUserInput` for `answers`.
fn codex_answer(questions: &[Question], answers: &[Answer]) -> Value {
    let mut map = Map::new();
    for (question, answer) in questions.iter().zip(answers) {
        map.insert(question.id.clone(), json!({ "answers": answer.values }));
    }
    json!({ "answers": map })
}

/// What escalating a question did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Escalation {
    /// The setting is off: the session asks as it would.
    Off,
    Sent {
        reference: String,
        inbox: String,
    },
    Failed(String),
    /// Not sent within the route's time limit: the session asks as it would,
    /// and a late answer is refused.
    TimedOut(String),
}

impl Escalation {
    /// The `POST /claude/question` answer.
    pub fn response(&self) -> Value {
        match self {
            Escalation::Off => json!({ "escalated": false }),
            Escalation::Sent { reference, inbox } => json!({
                "escalated": true,
                "ref": reference,
                "inbox": inbox,
                "reason": reason(inbox, reference),
            }),
            Escalation::Failed(error) => json!({ "escalated": false, "error": error }),
            Escalation::TimedOut(reason) => json!({ "escalated": false, "reason": reason }),
        }
    }
}

/// A question to escalate.
pub struct Asked<'a> {
    pub questions: Vec<Question>,
    /// What was asked, as the harness gave it: hashed for idempotency.
    pub input: &'a Value,
    pub cwd: &'a str,
    pub via: Via,
}

impl Core {
    /// `escalate_question` within `limit`. Past it the escalation is dropped
    /// where it was: a record whose message was being sent stays unsent, so
    /// an answer to it is refused and the same question asked again is sent
    /// under the same idempotency key.
    pub(crate) async fn escalate_question_within(
        &self,
        registration: &Registration,
        asked: Asked<'_>,
        limit: Duration,
    ) -> Escalation {
        self.escalate_question_within_as(registration, None, asked, None, limit)
            .await
    }

    /// `escalate_question_within`, sent with `held`, the token of a spawn
    /// that has not saved `registration` yet, when the store holds none
    /// for it.
    pub(crate) async fn escalate_question_within_as(
        &self,
        registration: &Registration,
        held: Option<Secret>,
        asked: Asked<'_>,
        source_tool: Option<&str>,
        limit: Duration,
    ) -> Escalation {
        match tokio::time::timeout(
            limit,
            self.escalate_question_as(registration, held, asked, source_tool),
        )
        .await
        {
            Ok(escalation) => escalation,
            Err(_) => {
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not escalated within {limit:?}",
                    registration.name,
                ));
                Escalation::TimedOut(format!(
                    "the question was not sent within {limit:?}; ask it here instead"
                ))
            }
        }
    }

    /// Sends `asked`, from `registration`'s session, to the question inbox
    /// when escalation is on. The same question asked again while it is open
    /// is not sent again.
    pub(crate) async fn escalate_question(
        &self,
        registration: &Registration,
        asked: Asked<'_>,
    ) -> Escalation {
        self.escalate_question_as(registration, None, asked, None)
            .await
    }

    async fn escalate_question_as(
        &self,
        registration: &Registration,
        held: Option<Secret>,
        asked: Asked<'_>,
        source_tool: Option<&str>,
    ) -> Escalation {
        if !self.store.read(settings::on) || asked.questions.is_empty() {
            return Escalation::Off;
        }
        // An answer the session could never take strands the question: it
        // is asked in the session instead.
        if asked.via == Via::Session && !self.answer_reaches(registration).await {
            return Escalation::Off;
        }
        let input_hash = input_hash(asked.input);
        let session = &registration.target.id;
        let base_key = format!("question-{session}-{input_hash}");
        if let Some((reference, inbox)) = open_for(&base_key, &registration.agent_id) {
            return Escalation::Sent { reference, inbox };
        }
        // A launched agent acts through its relaygate registration; a
        // spawn that has not saved it yet, through the token it holds.
        let Some((base_url, token)) = self
            .agent_credential(&registration.name)
            .filter(|(current, _)| current.agent_id == registration.agent_id)
            .map(|(current, token)| (current.base_url, token))
            // A saved agent of the same name but another id is not this
            // one: `held` is this intent's own agent's token.
            .or_else(|| held.map(|token| (registration.base_url.clone(), token)))
        else {
            return Escalation::Failed(format!("@{} is not registered", registration.name));
        };
        // The owner's inbox first, unless questions go to a named agent;
        // where it is not served, a direct message as before.
        if self.store.read(settings::inbox).is_none() {
            if let Some(escalation) = self
                .escalate_to_owner_inbox(
                    registration,
                    &asked,
                    source_tool,
                    &token,
                    &base_key,
                    &input_hash,
                )
                .await
            {
                return escalation;
            }
        }
        let (inbox, inbox_id) = match self.question_inbox(registration, (&base_url, &token)).await {
            Ok(inbox) => inbox,
            Err(error) => return Escalation::Failed(error),
        };
        let record = Record {
            target: registration.target.clone(),
            agent_id: registration.agent_id.clone(),
            agent: registration.name.clone(),
            inbox: inbox.clone(),
            inbox_id,
            base_key,
            input_hash,
            expires: Instant::now() + TTL,
            state: State::Open,
            questions: asked.questions.clone(),
            via: asked.via,
            sending: false,
            notified: false,
            answered_in_session: false,
            confirmed: None,
            items: Vec::new(),
        };
        let (reference, key) = loop {
            match reserve(record.clone()) {
                Some(Reserved::Send { reference, key }) => break (reference, key),
                Some(Reserved::Open { reference, inbox }) => {
                    return Escalation::Sent { reference, inbox }
                }
                // Another call is sending the same question: its outcome
                // decides this one's (open, or sent again when it failed).
                Some(Reserved::InFlight) => tokio::time::sleep(IN_FLIGHT_POLL).await,
                None => return Escalation::Failed("no question reference could be made".into()),
            }
        };
        let _sending = Sending(reference.clone());
        let message = text::render(
            &Asker {
                reference: &reference,
                agent: &registration.name,
                host: &self.config.host_name,
                cwd: asked.cwd,
                session,
            },
            &asked.questions,
            TTL.as_secs() / 60,
        );
        let sent = client::send_dm(
            &base_url,
            &token,
            &Endpoint::Name(inbox.clone()),
            &message,
            Some(key),
        )
        .await;
        if let Err(error) = sent {
            if outcome_unknown(&error) {
                // It may have been sent: kept unsent, so a reply to it is
                // refused and asking again sends it under the same key.
                return Escalation::Failed(format!(
                    "the question may not have reached @{inbox}: {error}"
                ));
            }
            release(&reference);
            return Escalation::Failed(format!("the question was not sent to @{inbox}: {error}"));
        }
        opened(&reference);
        crate::relay::diagnostics::write(format_args!(
            "question {reference} from @{} sent to @{inbox}",
            registration.name
        ));
        if let Some(core) = self.arc() {
            let reference = reference.clone();
            tokio::spawn(async move {
                tokio::time::sleep(TTL).await;
                core.expire_question(&reference).await;
            });
        }
        Escalation::Sent { reference, inbox }
    }

    /// A client to look an agent up by name where the asking agent sends.
    /// Hosted Relaycast reads agents only with the workspace key, so the
    /// connected workspace's route is used when the asking agent was
    /// registered with it: with its key, or (an older registration, which
    /// kept none) on its origin, as `key_for` reads it. A node-scoped key
    /// goes to Control, which brokers this read. Otherwise (a gate-only
    /// install, or a relaygate registration) the agent's own credential.
    fn lookup_http(
        &self,
        registration: &Registration,
        (acting_base, acting_token): (&str, &Secret),
    ) -> Result<crate::relay::diagnostic_http::HttpClient, String> {
        let workspace = self.workspace().filter(|workspace| {
            !workspace.is_gate_only()
                && registration.gate.is_none()
                && workspace.base_url == acting_base
                && registration.base_url == acting_base
                && registration
                    .workspace_key
                    .as_ref()
                    .is_none_or(|key| *key == workspace.key)
        });
        match workspace {
            Some(workspace) => sdk_gaps::workspace_http(&workspace).map_err(|error| *error),
            None => sdk_gaps::http(acting_base, acting_token),
        }
        .map_err(|error| format!("the workspace is unreachable: {error}"))
    }

    /// The inbox's name and immutable id: the owner's person identity, or
    /// the agent `question_escalation_inbox` names, in the asking agent's
    /// workspace. `acting` is the base and token the question is sent with.
    async fn question_inbox(
        &self,
        registration: &Registration,
        (acting_base, acting_token): (&str, &Secret),
    ) -> Result<(String, String), String> {
        let Some(name) = self.store.read(settings::inbox) else {
            let owner = self.person_identity(false).await.map_err(|error| {
                format!("the owner's identity is unavailable: {}", error.message)
            })?;
            let elsewhere = || "the owner's identity is in another Relaycast workspace".to_string();
            if owner.base_url != registration.base_url && owner.base_url != acting_base {
                return Err(elsewhere());
            }
            // The question is sent by name with the asking agent's own
            // credential, so the name must find the owner's identity in the
            // asking agent's workspace: one origin holds many workspaces,
            // and another may have an agent of that name.
            let http = self.lookup_http(registration, (acting_base, acting_token))?;
            let found = sdk_gaps::get_agent(&http, &owner.name)
                .await
                .map_err(|error| format!("@{} could not be looked up: {error}", owner.name))?;
            if found
                .as_ref()
                .and_then(|agent| agent["id"].as_str())
                .is_none_or(|id| id != owner.agent_id)
            {
                return Err(elsewhere());
            }
            return Ok((owner.name, owner.agent_id));
        };
        if name.eq_ignore_ascii_case(&registration.name) {
            return Err(format!("@{name} cannot answer its own questions"));
        }
        let workspace = self.workspace().ok_or("no workspace is connected")?;
        // The inbox is named in the person's workspace: the asking agent must
        // be in it, by its key, or (registered through relaygate, which
        // keeps no key) the workspace is that gate's.
        let same_workspace = workspace.base_url == registration.base_url
            && match registration.workspace_key.as_ref() {
                Some(key) => *key == workspace.key,
                None => workspace.is_gate_only(),
            };
        if !same_workspace {
            return Err(
                "the asking agent is in a different workspace from the question inbox".into(),
            );
        }
        // Found by name in the workspace the question is sent in.
        let http = self.lookup_http(registration, (acting_base, acting_token))?;
        let agent = sdk_gaps::get_agent(&http, &name)
            .await
            .map_err(|error| format!("@{name} could not be looked up: {error}"))?
            .ok_or_else(|| format!("no agent is named @{name}"))?;
        let id = agent["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| format!("@{name} has no agent id"))?;
        Ok((name, id.to_string()))
    }
}

mod inbox_transport;

#[cfg(test)]
pub(crate) mod tests;
