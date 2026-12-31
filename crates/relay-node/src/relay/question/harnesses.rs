//! Harness-specific question escalation entry points (Codex, Copilot,
//! Antigravity).

use super::records::{
    note_hook_attempt, reason, take_hook_attempt, Via, CODEX_LIMIT, ROUTE_LIMIT, TTL,
};
use super::{settings, text, Asked, Escalation};
use crate::relay::codex::app_server::drive;
use crate::relay::daemon::Core;
use crate::relay::store::Registration;
use serde_json::Value;
use std::time::Duration;

impl Core {
    /// Answers a spawned Codex's `requestUserInput` `notice` through the
    /// question inbox when escalation is on: true once it was sent, and the
    /// request now waits as long as the question does. False when it was not
    /// sent within `CODEX_LIMIT`, or not at all: the request is then
    /// forwarded as it would be with escalation off.
    pub(crate) async fn escalate_codex_question(
        &self,
        registration: &Registration,
        notice: &drive::Notice,
    ) -> bool {
        self.escalate_codex_question_within(registration, notice, CODEX_LIMIT)
            .await
    }

    /// `escalate_codex_question` within `limit`.
    pub(crate) async fn escalate_codex_question_within(
        &self,
        registration: &Registration,
        notice: &drive::Notice,
        limit: Duration,
    ) -> bool {
        if !self.store.read(settings::on) {
            return false;
        }
        let Some(params) = drive::user_input(&notice.reference) else {
            return false;
        };
        let Some(questions) = text::codex_questions(&params) else {
            return false;
        };
        // The question hook already tried it, and could not send it: it is
        // asked as it would be without escalation, with no second wait.
        if take_hook_attempt(&registration.target.id, &questions) {
            return false;
        }
        let cwd = registration
            .spawn
            .as_ref()
            .and_then(|spawn| spawn.worker_cwd.clone())
            .unwrap_or_default();
        let asked = Asked {
            questions,
            input: &params,
            cwd: &cwd,
            via: Via::Codex {
                request: notice.reference.clone(),
            },
        };
        match self
            .escalate_question_within(registration, asked, limit)
            .await
        {
            Escalation::Sent { .. } => {
                drive::escalate(&notice.reference, TTL);
                true
            }
            Escalation::Off => false,
            Escalation::Failed(error) | Escalation::TimedOut(error) => {
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not escalated: {error}",
                    registration.name
                ));
                false
            }
        }
    }

    /// Codex's question hook: `input` is the named question tool's arguments,
    /// from `registration`'s session. The reason its tool call is refused
    /// with when the question went to the inbox; `None` when it did not, and
    /// Codex shows it as it would without escalation. A spawned Codex's
    /// `requestUserInput` for a question the hook could not send is not
    /// tried again (`escalate_codex_question`).
    pub(crate) async fn escalate_codex_hook_question(
        &self,
        registration: &Registration,
        tool: &str,
        input: &Value,
        cwd: &str,
    ) -> Option<String> {
        self.escalate_codex_hook_question_within(registration, tool, input, cwd, ROUTE_LIMIT)
            .await
    }

    /// `escalate_codex_hook_question` within `limit`.
    pub(crate) async fn escalate_codex_hook_question_within(
        &self,
        registration: &Registration,
        tool: &str,
        input: &Value,
        cwd: &str,
        limit: Duration,
    ) -> Option<String> {
        let questions = text::codex_tool_questions(tool, input)?;
        let asked = Asked {
            questions: questions.clone(),
            input,
            cwd,
            via: Via::Session,
        };
        // Both hook tools answer through the session. Keep the validated
        // tool name for the inbox without changing the delivery route.
        match self
            .escalate_question_within_as(registration, None, asked, Some(tool), limit)
            .await
        {
            Escalation::Sent { reference, inbox } => Some(reason(&inbox, &reference)),
            Escalation::Off => None,
            Escalation::Failed(error) | Escalation::TimedOut(error) => {
                note_hook_attempt(&registration.target.id, &questions);
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not escalated: {error}",
                    registration.name
                ));
                None
            }
        }
    }

    /// Copilot's `ask_user` (`args`), from `registration`'s session: the
    /// reason its tool call is denied with once the question went to the
    /// inbox; `None` otherwise, and Copilot asks as usual.
    pub(crate) async fn escalate_copilot_question(
        &self,
        registration: &Registration,
        args: &Value,
        cwd: &str,
    ) -> Option<String> {
        self.escalate_copilot_question_within(registration, args, cwd, ROUTE_LIMIT)
            .await
    }

    /// `escalate_copilot_question` within `limit`.
    pub(crate) async fn escalate_copilot_question_within(
        &self,
        registration: &Registration,
        args: &Value,
        cwd: &str,
        limit: Duration,
    ) -> Option<String> {
        let args = &text::copilot_args(args)?;
        let questions = text::copilot_questions(args)?;
        self.escalate_tool_question_within(registration, questions, args, cwd, limit)
            .await
    }

    /// Antigravity's `ask_question` (`args`), from `registration`'s
    /// conversation, sent within `limit` (at most `ROUTE_LIMIT`, less when
    /// the hook has less time left): the reason its tool call is denied with
    /// once the question went to the inbox; `None` otherwise, and
    /// Antigravity asks as usual.
    pub(crate) async fn escalate_antigravity_question_within(
        &self,
        registration: &Registration,
        args: &Value,
        cwd: &str,
        limit: Duration,
    ) -> Option<String> {
        let questions = text::antigravity_questions(args)?;
        self.escalate_tool_question_within(registration, questions, args, cwd, limit)
            .await
    }

    /// A tool's question a hook refuses once it is sent (Copilot's,
    /// Antigravity's): the reason to refuse it with, or `None`, and the
    /// harness asks as usual.
    async fn escalate_tool_question_within(
        &self,
        registration: &Registration,
        questions: Vec<text::Question>,
        input: &Value,
        cwd: &str,
        limit: Duration,
    ) -> Option<String> {
        let asked = Asked {
            questions,
            input,
            cwd,
            via: Via::Session,
        };
        match self
            .escalate_question_within(registration, asked, limit)
            .await
        {
            Escalation::Sent { reference, inbox } => Some(reason(&inbox, &reference)),
            Escalation::Off => None,
            Escalation::Failed(error) | Escalation::TimedOut(error) => {
                crate::relay::diagnostics::write(format_args!(
                    "question from @{} not escalated: {error}",
                    registration.name
                ));
                None
            }
        }
    }
}
