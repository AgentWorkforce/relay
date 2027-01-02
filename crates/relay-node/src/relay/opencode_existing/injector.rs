//! OpenCode message injection, acceptance polling, reconciliation, question
//! replies, and final answer lookup.

use super::auth::route_authorization;
use super::http::SystemHttp;
use super::journal::{Claim, Journal};
use super::native;
use super::types::{
    binding_valid, printable, session_matches, transport, user_message_state, Binding, Clock,
    Failure, HttpTransport, Outcome, ReplyOutcome, Request, SystemClock, UserMessageState,
    MAX_BODY,
};
use super::v2::{self, Api};
use crate::relay::existing_session::platform;
use crate::relay::process::ProcessTable;
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn build_prompt_body(request: &Request<'_>, user_message_id: &str) -> Vec<u8> {
    let mut payload = json!({
        "messageID": user_message_id,
        "parts": [{"type": "text", "text": request.text}],
    });
    let options = &request.binding.model_options;
    if let Some((provider, model)) = options.model.as_deref().and_then(|id| id.split_once('/')) {
        payload["model"] = json!({"providerID":provider,"modelID":model});
    }
    if let Some(variant) = &options.reasoning_effort {
        payload["variant"] = json!(variant);
    }
    payload.to_string().into_bytes()
}

fn classify_prompt_failure(status: u16) -> Outcome {
    // A transient refusal after a non-idempotent POST cannot prove that
    // OpenCode did not enqueue the message before failing. Keep the durable
    // claim and never turn it into a resend.
    if status == 429 || (500..=599).contains(&status) {
        return Outcome::InDoubt(Failure::EndpointUnavailable);
    }
    let failure = match status {
        401 | 403 => Failure::AuthenticationRefused,
        404 => Failure::SessionMismatch,
        _ => Failure::ProviderRefused,
    };
    Outcome::Refused(failure)
}

pub struct OpenCodeInjector {
    pub(super) table: Arc<dyn ProcessTable>,
    pub(super) http: Arc<dyn HttpTransport>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) journal: Journal,
}

impl OpenCodeInjector {
    pub(crate) fn new(
        table: Arc<dyn ProcessTable>,
        http: Arc<dyn HttpTransport>,
        clock: Arc<dyn Clock>,
        journal_directory: &Path,
    ) -> std::io::Result<Self> {
        Ok(Self {
            table,
            http,
            clock,
            journal: Journal::new(journal_directory)?,
        })
    }

    /// This computer's injector. On Windows, where OpenCode's served and
    /// plugin routes are not available, an error that says so.
    pub(crate) fn system(
        table: Arc<dyn ProcessTable>,
        journal_directory: &Path,
    ) -> std::io::Result<Self> {
        if let Some(reason) = platform::unsupported("OpenCode") {
            return Err(std::io::Error::new(ErrorKind::Unsupported, reason));
        }
        Self::new(
            table,
            Arc::new(SystemHttp),
            Arc::new(SystemClock),
            journal_directory,
        )
    }

    /// The transport for the binding's server (`transport`).
    pub(super) fn http_for(&self, binding: &Binding) -> Box<dyn HttpTransport + '_> {
        transport(&*self.http, binding)
    }

    pub fn message_id(request: &Request<'_>) -> String {
        format!(
            "msg_relay_{}",
            &Journal::digest(&[
                request.delivery_id,
                request.message_id,
                &request.binding.session_id,
                request.text,
            ])[..32]
        )
    }

    /// Read-only liveness used by the managed picker. It proves the exact
    /// process credential and exact provider session without creating a turn.
    pub fn verify_binding(&self, binding: &Binding, timeout: Duration) -> bool {
        let cancelled = AtomicBool::new(false);
        let request = Request {
            binding,
            relay_workspace_id: &binding.relay_workspace_id,
            delivery_id: "picker-readback",
            message_id: "picker-readback",
            text: "picker-readback",
            timeout,
            cancelled: &cancelled,
        };
        binding_valid(binding, &binding.relay_workspace_id) && self.session_auth(&request).is_ok()
    }

    pub fn inject(&self, request: &Request<'_>) -> Outcome {
        if !Self::valid_request(request) {
            return Outcome::Refused(Failure::InvalidBinding);
        }
        let result = self.journal.with_lock(request.binding, || {
            self.previous_native(request)
                .unwrap_or_else(|| self.inject_locked(request, None))
        });
        result.unwrap_or(Outcome::InDoubt(Failure::JournalUnavailable))
    }

    pub(super) fn valid_request(request: &Request<'_>) -> bool {
        !(!binding_valid(request.binding, request.relay_workspace_id)
            || !printable(request.delivery_id, 256)
            || !printable(request.message_id, 256)
            || request.text.is_empty()
            || request.text.len() > 65_536
            || !(Duration::from_secs(1)..=Duration::from_secs(120)).contains(&request.timeout))
    }

    fn release_and_return(&self, request: &Request<'_>, outcome: Outcome) -> Outcome {
        if self.journal.release(request).is_ok() {
            outcome
        } else {
            Outcome::InDoubt(Failure::JournalUnavailable)
        }
    }

    pub(super) fn inject_locked(
        &self,
        request: &Request<'_>,
        admit: Option<&dyn crate::relay::inject::NativeAdmission>,
    ) -> Outcome {
        match self.journal.claim(request) {
            Ok(Claim::Completed(receipt_id)) => return Outcome::Completed { receipt_id },
            Ok(Claim::Reconcile) => return self.reconcile(request),
            Ok(Claim::Mismatch) => return Outcome::Refused(Failure::SessionMismatch),
            Ok(Claim::Send) => {}
            Err(_) => return Outcome::InDoubt(Failure::JournalUnavailable),
        }

        let (authorization, base) = match self.preflight(request) {
            Ok(value) => value,
            Err(outcome) => return self.release_and_return(request, outcome),
        };
        let user_message_id = Self::message_id(request);
        let body = build_prompt_body(request, &user_message_id);
        let prompt = format!("{base}/session/{}/prompt_async", request.binding.session_id);
        // All provider reads are complete. Recheck the core's current owner,
        // scope and opt-in at the last boundary before mutating this session.
        if let Err(outcome) = native::may_submit(request, admit) {
            return self.release_and_return(request, outcome);
        }

        let response = self.http_for(request.binding).request(
            "POST",
            &prompt,
            &authorization,
            &request.binding.directory,
            Some(&body),
            request.timeout.min(Duration::from_secs(30)),
        );
        let Some(response) = response else {
            return Outcome::InDoubt(Failure::TimedOut);
        };
        if response.status != 204 {
            let outcome = classify_prompt_failure(response.status);
            return if matches!(outcome, Outcome::InDoubt(_)) {
                outcome
            } else {
                self.release_and_return(request, outcome)
            };
        }
        if self.journal.replace(request, "accepted", None).is_err() {
            return Outcome::InDoubt(Failure::JournalUnavailable);
        }
        self.wait_for_acceptance(request, &authorization, &base, &user_message_id)
    }

    /// A prior pending/accepted record is never sent again. When OpenCode can
    /// prove the deterministic user message, continue readback to a terminal
    /// receipt; otherwise leave the record quarantined for operator action.
    fn reconcile(&self, request: &Request<'_>) -> Outcome {
        let (authorization, base) = match self.session_auth(request) {
            Ok(value) => value,
            Err(_) => return Outcome::InDoubt(Failure::PriorAttemptUncertain),
        };
        let user_message_id = Self::message_id(request);
        let user_url = format!(
            "{base}/session/{}/message/{user_message_id}",
            request.binding.session_id
        );
        let Some(user) = self.http_for(request.binding).request(
            "GET",
            &user_url,
            &authorization,
            &request.binding.directory,
            None,
            request.timeout.min(Duration::from_secs(10)),
        ) else {
            return Outcome::InDoubt(Failure::PriorAttemptUncertain);
        };
        if user.status != 200
            || user_message_state(&user.body, request, &user_message_id)
                != UserMessageState::Matched
        {
            return Outcome::InDoubt(Failure::PriorAttemptUncertain);
        }
        self.complete(request, &user_message_id)
    }

    fn session_auth(&self, request: &Request<'_>) -> Result<(String, String), Outcome> {
        let auth = route_authorization(&*self.table, request.binding).map_err(Outcome::Refused)?;
        let base = request.binding.endpoint.trim_end_matches('/').to_string();
        let session_url = format!("{base}/session/{}", request.binding.session_id);
        let response = self
            .http_for(request.binding)
            .request(
                "GET",
                &session_url,
                &auth,
                &request.binding.directory,
                None,
                request.timeout.min(Duration::from_secs(10)),
            )
            .ok_or(Outcome::Waiting(Failure::EndpointUnavailable))?;
        if response.status == 401 || response.status == 403 {
            return Err(Outcome::Refused(Failure::AuthenticationRefused));
        }
        if response.status != 200 || !session_matches(&response.body, request.binding) {
            return Err(Outcome::Refused(Failure::SessionMismatch));
        }
        Ok((auth, base))
    }

    /// The binding's route, proven as delivery proves it (the exact server
    /// process, its credentials, and the session's identity): its
    /// `Authorization` header and base URL.
    fn bound_route(&self, binding: &Binding) -> Result<(String, String), Failure> {
        let auth = route_authorization(&*self.table, binding)?;
        let base = binding.endpoint.trim_end_matches('/').to_string();
        let response = self
            .http_for(binding)
            .request(
                "GET",
                &format!("{base}/session/{}", binding.session_id),
                &auth,
                &binding.directory,
                None,
                Duration::from_secs(5),
            )
            .ok_or(Failure::EndpointUnavailable)?;
        if response.status == 401 || response.status == 403 {
            return Err(Failure::AuthenticationRefused);
        }
        if response.status != 200 || !session_matches(&response.body, binding) {
            return Err(Failure::SessionMismatch);
        }
        Ok((auth, base))
    }

    /// The questions OpenCode's question tool is waiting on in the bound
    /// session (`GET /question`, OpenCode 1.18): each `{id, sessionID,
    /// questions, tool?}`, only this session's. Only a server the binding
    /// still proves is asked.
    pub fn pending_questions(&self, binding: &Binding) -> Result<Vec<Value>, Failure> {
        if binding.endpoint.starts_with("unix:") {
            // The plugin socket answers delivery's requests only.
            return Err(Failure::InvalidBinding);
        }
        let (auth, base) = self.bound_route(binding)?;
        let response = self
            .http_for(binding)
            .request(
                "GET",
                &format!("{base}/question"),
                &auth,
                &binding.directory,
                None,
                Duration::from_secs(5),
            )
            .ok_or(Failure::EndpointUnavailable)?;
        if response.status != 200 || response.body.len() > MAX_BODY {
            return Err(Failure::EndpointUnavailable);
        }
        let listed: Value =
            serde_json::from_slice(&response.body).map_err(|_| Failure::EndpointUnavailable)?;
        Ok(listed
            .as_array()
            .into_iter()
            .flatten()
            .filter(|request| {
                request["sessionID"].as_str() == Some(binding.session_id.as_str())
                    && request["id"].as_str().is_some_and(|id| printable(id, 256))
            })
            .cloned()
            .collect())
    }

    /// Answers the bound session's question `request_id` with `answers` (one
    /// list of labels per question), once: `POST /question/{id}/reply`. No
    /// outcome is retried.
    pub fn reply_question(
        &self,
        binding: &Binding,
        request_id: &str,
        answers: &Value,
        proceed: &(dyn Fn() -> bool + Send + Sync),
    ) -> ReplyOutcome {
        if binding.endpoint.starts_with("unix:")
            || !printable(request_id, 256)
            || !request_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            || !answers.is_array()
        {
            return ReplyOutcome::Unavailable;
        }
        let Ok((auth, base)) = self.bound_route(binding) else {
            return ReplyOutcome::Unavailable;
        };
        // Only a question of this session that is still waiting is answered.
        let Ok(pending) = self.pending_questions(binding) else {
            return ReplyOutcome::Unavailable;
        };
        let Some(request) = pending
            .iter()
            .find(|request| request["id"].as_str() == Some(request_id))
        else {
            return ReplyOutcome::NoLongerPending;
        };
        // OpenCode 2's form reply needs the form's session and each field's
        // kind: they go with the answers, from the request just read, so the
        // reply is one request right after `proceed` (`v2`). OpenCode 1's
        // body is unchanged.
        let body = match binding.api {
            Api::V1 => json!({"answers": answers}),
            Api::V2 => match v2::reply_hints(request) {
                Some(hints) => json!({"answers": answers, "opencode2": hints}),
                None => return ReplyOutcome::Unavailable,
            },
        };
        let Ok(body) = serde_json::to_vec(&body) else {
            return ReplyOutcome::Unavailable;
        };
        // The checks above took time: what let the answer through must
        // still stand right before it goes.
        if !proceed() {
            return ReplyOutcome::Held;
        }
        let response = self.http_for(binding).request(
            "POST",
            &format!("{base}/question/{request_id}/reply"),
            &auth,
            &binding.directory,
            Some(&body),
            Duration::from_secs(10),
        );
        match response {
            // No full answer to a request that went out: it may have landed.
            None => ReplyOutcome::Unknown,
            Some(response) if response.status == 200 => ReplyOutcome::Taken,
            // OpenCode answers a question it no longer waits on with 404.
            Some(response) if response.status == 404 => ReplyOutcome::NoLongerPending,
            Some(_) => ReplyOutcome::Refused,
        }
    }

    /// Reads the completed answer for the exact Relay message reference.
    /// Native turns use the private index; peer turns use their text marker.
    /// The managed-session registry has already re-verified `binding`; this
    /// method repeats the process, listener and provider checks before using
    /// credentials or transcript data.
    pub fn final_answer(&self, binding: &Binding, message_ref: &str) -> Option<String> {
        if !native::valid_reference(message_ref) {
            return None;
        }
        // A known native reference never falls through to marker matching,
        // including while its receipt is pending or unreadable.
        if self.has_native_reference(binding, message_ref) {
            return self.native_final_answer(binding, message_ref);
        }
        let messages = self.answer_messages(binding)?;
        let user_id = messages.iter().find_map(|message| {
            let info = message.get("info")?;
            if info.get("role")?.as_str()? != "user"
                || info.get("sessionID")?.as_str()? != binding.session_id
            {
                return None;
            }
            let carries_ref = message.get("parts")?.as_array()?.iter().any(|part| {
                part.get("type").and_then(Value::as_str) == Some("text")
                    && part
                        .get("text")
                        .and_then(Value::as_str)
                        .and_then(crate::relay::delivery::policy::MessageRef::in_text)
                        .as_deref()
                        == Some(message_ref)
            });
            carries_ref
                .then(|| info.get("id").and_then(Value::as_str).map(str::to_owned))
                .flatten()
        })?;
        Self::answer_for_user(&messages, &binding.session_id, &user_id)
    }

    pub(super) fn preflight(&self, request: &Request<'_>) -> Result<(String, String), Outcome> {
        let (auth, base) = self.session_auth(request)?;
        let status = self
            .http_for(request.binding)
            .request(
                "GET",
                &format!("{base}/session/status"),
                &auth,
                &request.binding.directory,
                None,
                request.timeout.min(Duration::from_secs(10)),
            )
            .ok_or(Outcome::Waiting(Failure::EndpointUnavailable))?;
        if status.status == 401 || status.status == 403 {
            return Err(Outcome::Refused(Failure::AuthenticationRefused));
        }
        if status.status != 200 {
            return Err(Outcome::Waiting(Failure::EndpointUnavailable));
        }
        let value: Value = serde_json::from_slice(&status.body)
            .map_err(|_| Outcome::Waiting(Failure::EndpointUnavailable))?;
        if value
            .get(&request.binding.session_id)
            .and_then(|status| status.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|status| status != "idle")
        {
            return Err(Outcome::Waiting(Failure::SessionBusy));
        }
        Ok((auth, base))
    }

    /// The message is delivered once OpenCode's transcript holds the exact
    /// user message under our deterministic id and text: the turn it starts
    /// can run for as long as it needs, and its answer is read back later
    /// (`final_answer`). A transient read failure keeps polling; only a
    /// message that never appears by the deadline, or appears different,
    /// leaves the delivery in doubt.
    fn wait_for_acceptance(
        &self,
        request: &Request<'_>,
        authorization: &str,
        base: &str,
        user_message_id: &str,
    ) -> Outcome {
        let deadline = self.clock.now() + request.timeout;
        let user_url = format!(
            "{base}/session/{}/message/{user_message_id}",
            request.binding.session_id
        );
        loop {
            if request.cancelled.load(Ordering::SeqCst) {
                return Outcome::InDoubt(Failure::CancelledAfterAcceptance);
            }
            if self.clock.now() >= deadline {
                return Outcome::InDoubt(Failure::TimedOut);
            }
            let user = self.http_for(request.binding).request(
                "GET",
                &user_url,
                authorization,
                &request.binding.directory,
                None,
                Duration::from_secs(10),
            );
            match user
                .as_ref()
                .map(|user| (user.status, user.body.as_slice()))
            {
                Some((401 | 403, _)) => return Outcome::InDoubt(Failure::AuthenticationRefused),
                Some((200, body)) => match user_message_state(body, request, user_message_id) {
                    UserMessageState::Matched => return self.complete(request, user_message_id),
                    // OpenCode can publish the message envelope before its
                    // parts are materialized. Keep polling the exact
                    // deterministic id; a temporary empty envelope is neither
                    // acceptance nor a mismatch.
                    UserMessageState::Pending => {}
                    UserMessageState::Mismatch => {
                        return Outcome::InDoubt(Failure::SessionMismatch)
                    }
                },
                // Not there yet, or a transient failure: keep reading until
                // the deadline, never sending again.
                Some((404 | 429 | 500..=599, _)) | None => {}
                Some(_) => return Outcome::InDoubt(Failure::ProviderRefused),
            }
            self.clock.sleep(Duration::from_millis(250));
        }
    }

    /// Records the receipt: the exact user message OpenCode holds.
    pub(super) fn complete(&self, request: &Request<'_>, user_message_id: &str) -> Outcome {
        let receipt_id = format!("opencode:{user_message_id}");
        if self
            .journal
            .replace(request, "completed", Some(&receipt_id))
            .is_ok()
        {
            Outcome::Completed { receipt_id }
        } else {
            Outcome::InDoubt(Failure::JournalUnavailable)
        }
    }
}
