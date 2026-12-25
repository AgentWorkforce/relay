//! `POST /claude/question`: Claude Code's PreToolUse hook for
//! `AskUserQuestion` hands the question over before it is shown. With
//! question escalation on, it goes to the question inbox
//! (`crate::relay::question`) and the hook refuses the tool call with the
//! reason this returns, so the session keeps working; otherwise the hook
//! lets the dialog through. An error also lets it through.
//!
//! The hook waits for this route at most its own timeout, which Agent Relay
//! installs as 30 s (`claude::session_hook::QUESTION_HOOK_TIMEOUT`); a
//! Claude Code that gave up on the hook would show the dialog while the
//! question was also sent. So the route answers within `question::ROUTE_LIMIT`
//! (20 s): past it, it answers `{"escalated":false,"reason":…}`, the dialog
//! is shown, and a message that may have gone out is kept unsent, so a late
//! answer to it is refused.

use super::{payload, Outbound, OutboundError, Purpose};
use crate::relay::question::{self, text, Asked, Via};
use crate::relay::store::SessionKind;
use serde_json::{Map, Value};

impl Outbound {
    pub(super) async fn question_route(
        &self,
        pid: i32,
        uid: u32,
        request: &super::Request,
    ) -> Result<Value, OutboundError> {
        let arrived = std::time::Instant::now();
        let fields = payload(request, Purpose::Json)?;
        let session = match self.identify(pid, uid).await {
            Ok(session) => session,
            Err(error) => match self.opencode_plugin_caller(pid, uid, &fields).await {
                Some(session) => session,
                None => return Err(error),
            },
        };
        self.admit(&session.target.key())?;
        let cwd = question_cwd(&fields, session.directory.as_deref());
        // A hook that handed over no whole question is refused before any
        // wait for a spawn's registration.
        let input = fields.get("tool_input").unwrap_or(&Value::Null);
        let questions = route_questions(&fields, session.target.kind);
        if questions.is_empty() {
            return Err(OutboundError::new(
                400,
                "question_invalid",
                "tool_input.questions holds no question",
            ));
        }
        let lookup = |target: &crate::relay::store::Target| {
            self.core
                .store
                .read(|store| store.registration_for(target).cloned())
        };
        // Set once every other check passed and only the store was asked.
        let mut looked_up = false;
        let first = question_registration(&fields, &session.target, |target| {
            looked_up = true;
            lookup(target)
        });
        // A spawned session runs its first task while its launch is still
        // waiting for the harness's receipt, before the spawn saves its
        // registration: a question asked then waits for it, while the
        // spawn's intent holds this session and a send still fits after.
        let registration = match first {
            Ok(registration) => registration,
            // With escalation off the question would be asked in the
            // session anyway, so it is not kept waiting for a registration.
            Err(error) if looked_up && self.core.store.read(question::settings::on) => {
                let app_data_dir = self.core.config.app_data_dir.clone();
                let target = session.target.clone();
                let budget = spawn_wait(&fields, arrived.elapsed());
                let held = target.clone();
                await_registration(
                    || lookup(&target),
                    move || crate::relay::spawn::intents::started_unsaved(&app_data_dir, &held),
                    budget,
                )
                .await
                .ok_or(error)?
            }
            Err(error) => return Err(error),
        };
        // A Pi or omp session asks through the extension, whose process is
        // the caller: its registration must speak for that live binding (pid,
        // start time and instance): pinned to it, or handed to it by a
        // `/reload` or resume as delivery follows, or it is not this one.
        if matches!(session.target.kind, SessionKind::Pi | SessionKind::Omp) {
            let (sessions, pinned) = (self.core.plugins.sessions.clone(), registration.clone());
            let accepted = tokio::task::spawn_blocking(move || sessions.route_accepts(&pinned))
                .await
                .unwrap_or(false);
            if !accepted {
                return Err(OutboundError::new(
                    404,
                    "question_session_unknown",
                    "this session is not registered with Agent Relay",
                ));
            }
        }
        let asked = Asked {
            questions,
            input,
            cwd: &cwd,
            via: Via::Session,
        };
        // A caller that waits less than the route's own limit (the Pi and
        // omp extension, which shares its time across cores) says so: the
        // question is sent only while a full send still fits in what is
        // left of it, caller checks included.
        // All time since the question arrived (any wait for a spawn's
        // registration included) comes out of the route's own limit too.
        let Some(limit) = send_limit(&fields, arrived.elapsed())
            .map(|limit| limit.min(question::ROUTE_LIMIT.saturating_sub(arrived.elapsed())))
            .filter(|limit| *limit >= MIN_SEND)
        else {
            return Ok(serde_json::json!({"escalated": false,
                "reason": "too little of the caller's time is left to send the question"}));
        };
        Ok(self
            .core
            .escalate_question_within(&registration, asked, limit)
            .await
            .response())
    }
}

impl Outbound {
    /// Agent Relay's OpenCode plugin asks from inside the OpenCode process
    /// itself, which may hold several sessions, so its own pid names none
    /// of them alone. The session the request names is taken only when the
    /// caller is that OpenCode process (never a shell or tool under it) and
    /// its plugin record holds that session: a child process cannot speak
    /// as its OpenCode, and the plugin speaks only for its own sessions.
    async fn opencode_plugin_caller(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
    ) -> Option<crate::relay::sessions::DiscoveredSession> {
        if uid != self.uid
            || fields.get("tool_name").and_then(Value::as_str) != Some(OPENCODE_QUESTION_TOOL)
        {
            return None;
        }
        let session = fields.get("session_id")?.as_str()?.to_string();
        let sessions = self.core.plugins.sessions.clone();
        tokio::task::spawn_blocking(move || sessions.opencode_plugin_caller(pid, &session))
            .await
            .ok()
            .flatten()
    }
}

/// The least time a send is given; less is not tried.
const MIN_SEND: std::time::Duration = std::time::Duration::from_secs(2);

/// Time kept back for the answer to reach the caller.
const SEND_MARGIN: std::time::Duration = std::time::Duration::from_secs(1);

/// The send limit for a question whose caller gave `budget_ms` (its own
/// time left when it asked), `elapsed` after it arrived: `ROUTE_LIMIT`, or
/// less when the caller's time is shorter; `None` when too little is left.
fn send_limit(
    fields: &Map<String, Value>,
    elapsed: std::time::Duration,
) -> Option<std::time::Duration> {
    let Some(budget) = fields.get("budget_ms").and_then(Value::as_u64) else {
        return Some(question::ROUTE_LIMIT);
    };
    let left = std::time::Duration::from_millis(budget)
        .checked_sub(elapsed + SEND_MARGIN)?
        .min(question::ROUTE_LIMIT);
    (left >= MIN_SEND).then_some(left)
}

/// How often a question from a spawn in flight looks for its registration.
const SPAWN_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a question from a spawn in flight may wait for its
/// registration, `elapsed` after it arrived: whatever leaves a full
/// `MIN_SEND` of the send limit afterwards (and so of the route's own
/// limit and the caller's `budget_ms`); zero when nothing is left.
fn spawn_wait(fields: &Map<String, Value>, elapsed: std::time::Duration) -> std::time::Duration {
    send_limit(fields, elapsed)
        // Time already spent since arrival counts against the route's own
        // limit too, with or without a caller budget.
        .map(|limit| limit.min(question::ROUTE_LIMIT.saturating_sub(elapsed + SEND_MARGIN)))
        .map_or(std::time::Duration::ZERO, |limit| {
            // One poll of margin: a registration found on the last poll
            // still leaves a full `MIN_SEND`.
            limit.saturating_sub(MIN_SEND + SPAWN_POLL)
        })
}

/// The registration `lookup` finds, looked for again every `SPAWN_POLL`
/// while `in_flight` says a spawn still holds the session, for at most
/// `budget`. `None` at once when there is none and no spawn holds it, as
/// for any unregistered session; `None` too when the spawn ends without
/// saving one, or the budget runs out.
///
/// `in_flight` reads the intents file, so it runs off the async workers. A
/// spawn that saves its registration and ends its intent between the two
/// reads is caught by one last look once `in_flight` says no.
async fn await_registration(
    lookup: impl Fn() -> Option<crate::relay::store::Registration>,
    in_flight: impl Fn() -> bool + Clone + Send + 'static,
    budget: std::time::Duration,
) -> Option<crate::relay::store::Registration> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if let Some(found) = lookup() {
            return Some(found);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        // A stalled read must not hold the route past its deadline.
        let holds =
            match tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(in_flight.clone()))
                .await
            {
                Ok(joined) => joined.unwrap_or(false),
                Err(_) => return lookup(),
            };
        if !holds {
            return lookup();
        }
        tokio::time::sleep_until((now + SPAWN_POLL).min(deadline)).await;
    }
}

/// The questions in a hook's `fields`. A hook that cut the input short
/// (Grok's `toolInputTruncated`) does not hand over the whole question, so
/// it asks nothing and the harness shows it.
fn route_questions(fields: &Map<String, Value>, kind: SessionKind) -> Vec<text::Question> {
    let truncated = fields.get("toolInputTruncated") == Some(&Value::Bool(true))
        || fields.get("tool_input_truncated") == Some(&Value::Bool(true));
    if truncated {
        return Vec::new();
    }
    let tool_input = fields.get("tool_input").unwrap_or(&Value::Null);
    match kind {
        SessionKind::Pi | SessionKind::Omp => text::pi_questions(tool_input),
        SessionKind::OpenCodeOpen => text::opencode_questions(tool_input).unwrap_or_default(),
        _ => text::hook_questions(tool_input),
    }
}

/// OpenCode's ask-the-user tool, as its plugin hook `tool.execute.before`
/// names it (OpenCode 1.18).
const OPENCODE_QUESTION_TOOL: &str = "question";

/// The ask-the-user tools Agent Relay's Pi and omp extension hands over:
/// omp's built-in `ask`; Pi has none, so the tools of the question
/// extensions people install (`@juicesharp/rpiv-ask-user-question`'s
/// `ask_user_question`, `pi-ask-user`'s `ask_user`), the `question` tool of
/// Pi's own example, and the extension's own `ask_user_question` where no
/// other is loaded. omp loads Pi extensions too, so either takes any.
pub(crate) const PI_QUESTION_TOOLS: [&str; 4] =
    ["ask", "ask_user_question", "ask_user", "question"];

fn question_cwd(fields: &Map<String, Value>, fallback: Option<&str>) -> String {
    fields
        .get("cwd")
        .and_then(Value::as_str)
        .or(fallback)
        .unwrap_or_default()
        .to_string()
}

/// Grok's ask-the-user tool, as its hooks name it (Grok 1.0.77 to 1.0.116).
const GROK_QUESTION_TOOL: &str = "ask_user_question";

/// The registration of the session that sent `fields`: it must be its
/// harness's own ask-the-user tool (Claude Code's `AskUserQuestion`,
/// Devin's and Grok's `ask_user_question`, OpenCode's `question`, one of
/// `PI_QUESTION_TOOLS` for Pi and omp), from the caller's own session.
fn question_registration(
    fields: &Map<String, Value>,
    target: &crate::relay::store::Target,
    registration_for: impl FnOnce(
        &crate::relay::store::Target,
    ) -> Option<crate::relay::store::Registration>,
) -> Result<crate::relay::store::Registration, OutboundError> {
    // Each harness's own ask-the-user tool, from its own kind of session.
    let tool = match target.kind {
        SessionKind::ClaudeTerminal | SessionKind::ClaudeCloud => "AskUserQuestion",
        SessionKind::Devin => crate::relay::devin::QUESTION_TOOL,
        // Grok runs Claude Code's hooks from `~/.claude/settings.json`, and
        // matches `AskUserQuestion` to its own `ask_user_question`, which
        // is the name it gives the hook.
        SessionKind::Grok | SessionKind::GrokOpen => GROK_QUESTION_TOOL,
        SessionKind::OpenCodeOpen => OPENCODE_QUESTION_TOOL,
        _ => "AskUserQuestion",
    };
    let named = fields.get("tool_name").and_then(Value::as_str);
    let own = match target.kind {
        SessionKind::Pi | SessionKind::Omp => {
            named.is_some_and(|named| PI_QUESTION_TOOLS.contains(&named))
        }
        _ => named == Some(tool),
    };
    if !own {
        let expected = match target.kind {
            SessionKind::Pi | SessionKind::Omp => PI_QUESTION_TOOLS.join(", "),
            _ => tool.to_string(),
        };
        return Err(OutboundError::new(
            400,
            "question_invalid",
            format!("tool_name must be {expected}"),
        ));
    }
    let unknown = || {
        OutboundError::new(
            404,
            "question_session_unknown",
            "this session is not registered with Agent Relay",
        )
    };
    let covered = matches!(
        target.kind,
        SessionKind::ClaudeTerminal
            | SessionKind::ClaudeCloud
            | SessionKind::Devin
            | SessionKind::Grok
            | SessionKind::GrokOpen
            | SessionKind::Pi
            | SessionKind::Omp
            | SessionKind::OpenCodeOpen
    );
    let same = fields
        .get("session_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id.eq_ignore_ascii_case(&target.id));
    if !covered || !same {
        return Err(unknown());
    }
    registration_for(target).ok_or_else(unknown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::Target;
    use serde_json::json;

    fn fields(session: &str, tool: &str) -> Map<String, Value> {
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": session,
            "cwd": "/tmp",
            "tool_name": tool,
            "tool_input": {"questions": [{"question": "Which?", "header": "Pick",
                "options": [{"label": "A", "description": ""}], "multiSelect": false}]},
        })
        .as_object()
        .unwrap()
        .clone()
    }

    /// Devin's own session asking with its own tool, in the shape Devin's
    /// hook gives (`fixtures/questions/devin-3000.12.57-...`); Claude's tool
    /// name from a Devin session, or Devin's from Claude's, is refused.
    #[test]
    fn a_devin_session_asks_with_its_own_tool() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/questions/devin-3000.12.57-pre-tool-use-ask-user-question.json"
        ))
        .unwrap();
        let fields = fixture["input"].as_object().unwrap().clone();
        let devin = Target::new(SessionKind::Devin, "real-gallium");
        let found = |target: &Target| {
            Some(crate::relay::question::tests::registration(
                "asker",
                target.clone(),
                "https://cast.test",
            ))
        };
        assert!(question_registration(&fields, &devin, found).is_ok());
        let questions = text::hook_questions(&fields["tool_input"]);
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].text, "Which auth method should the API use?");
        assert_eq!(questions[0].options.len(), 2);
        assert!(!questions[0].multi && questions[0].free);
        let mut claude_tool = fields.clone();
        claude_tool.insert("tool_name".into(), json!("AskUserQuestion"));
        assert_eq!(
            question_registration(&claude_tool, &devin, found)
                .unwrap_err()
                .status,
            400
        );
        let claude = Target::new(SessionKind::ClaudeTerminal, "real-gallium");
        assert_eq!(
            question_registration(&fields, &claude, found)
                .unwrap_err()
                .status,
            400
        );
        // An argument shape Devin's schema does not give asks nothing, so
        // the route refuses it and the hook lets Devin show the question.
        for bad in [
            json!({}),
            json!({"questions": "x"}),
            json!({"questions": [{"prompt": "?"}]}),
        ] {
            assert!(text::hook_questions(&bad).is_empty(), "{bad}");
        }
    }

    /// Grok runs Agent Relay's Claude Code hook and names the tool its own
    /// way (`fixtures/questions/grok-1.0.77-...`): a Grok session, managed
    /// or already open, asks with `ask_user_question`; the hook's deny is
    /// the shape Grok reads.
    #[test]
    fn a_grok_session_asks_through_the_claude_hook() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/questions/grok-1.0.77-pre-tool-use-ask-user-question.json"
        ))
        .unwrap();
        let fields = fixture["input"].as_object().unwrap().clone();
        let session = fields["session_id"].as_str().unwrap();
        let found = |target: &Target| {
            Some(crate::relay::question::tests::registration(
                "asker",
                target.clone(),
                "https://cast.test",
            ))
        };
        for kind in [SessionKind::Grok, SessionKind::GrokOpen] {
            let target = Target::new(kind, session);
            assert!(
                question_registration(&fields, &target, found).is_ok(),
                "{kind:?}"
            );
            let mut claude_tool = fields.clone();
            claude_tool.insert("tool_name".into(), json!("AskUserQuestion"));
            assert_eq!(
                question_registration(&claude_tool, &target, found)
                    .unwrap_err()
                    .status,
                400
            );
        }
        let questions = text::hook_questions(&fields["tool_input"]);
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].options[1].label, "Jest");
        let sent = json!({"ok": true, "data": {"escalated": true, "ref": "q1",
            "inbox": "triage", "reason": "Sent to @triage as q1."}});
        let out = crate::relay::claude::session_hook::question_hook_output(
            200,
            sent.to_string().as_bytes(),
        );
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            out["hookSpecificOutput"]["permissionDecisionReason"],
            "Sent to @triage as q1."
        );
    }

    /// Grok 1.0.116's own payload, captured live
    /// (`fixtures/questions/grok-1.0.116-...`): it still names the tool
    /// `ask_user_question` for a hook matching `AskUserQuestion`, from a
    /// Grok session of either kind; two questions are read whole, the first
    /// multi-select by Grok's `multi_select`, neither with a header; an
    /// input Grok did not cut is read, one it cut asks nothing.
    #[test]
    fn grok_1_0_116_asks_in_its_own_captured_shape() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/questions/grok-1.0.116-pre-tool-use-ask-user-question.json"
        ))
        .unwrap();
        let fields = fixture["input"].as_object().unwrap().clone();
        assert_eq!(fields["toolInputTruncated"], false);
        let session = fields["session_id"].as_str().unwrap();
        let found = |target: &Target| {
            Some(crate::relay::question::tests::registration(
                "asker",
                target.clone(),
                "https://cast.test",
            ))
        };
        for kind in [SessionKind::Grok, SessionKind::GrokOpen] {
            let target = Target::new(kind, session);
            assert!(
                question_registration(&fields, &target, found).is_ok(),
                "{kind:?}"
            );
        }
        let questions = route_questions(&fields, SessionKind::Grok);
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].text, "Which features should I add?");
        assert!(questions[0].multi && questions[0].free);
        assert_eq!(
            questions[0]
                .options
                .iter()
                .map(|choice| choice.label.as_str())
                .collect::<Vec<_>>(),
            ["Auth", "Search", "Billing"]
        );
        assert_eq!(questions[0].options[2].description, "Stripe billing");
        assert!(questions[0].header.is_empty());
        assert!(!questions[1].multi);
        assert_eq!(questions[1].options[1].label, "Beacon");
        let mut cut = fields.clone();
        cut.insert("toolInputTruncated".into(), json!(true));
        assert!(route_questions(&cut, SessionKind::Grok).is_empty());
    }

    /// Answers `caller` for the pid of the hook process of a Grok session,
    /// as Agent Relay's caller proof does for a hook under Grok with
    /// `GROK_SESSION_ID`, and lists that session.
    struct GrokCaller {
        pid: i32,
        session: crate::relay::sessions::DiscoveredSession,
    }

    impl crate::relay::sessions::SessionDirectory for GrokCaller {
        fn sessions(&self) -> Vec<crate::relay::sessions::DiscoveredSession> {
            vec![self.session.clone()]
        }
        fn caller(
            &self,
            pid: i32,
        ) -> Result<crate::relay::sessions::DiscoveredSession, crate::relay::sessions::CallerMiss>
        {
            if pid == self.pid {
                Ok(self.session.clone())
            } else {
                Err(crate::relay::sessions::CallerMiss::NotASession)
            }
        }
    }

    struct NoDirect;

    impl crate::relay::setup::DirectDelivery for NoDirect {
        fn delivers_directly(&self) -> bool {
            false
        }
        fn managed_value(&self) -> Option<String> {
            None
        }
        fn user_choice(&self) -> Option<String> {
            None
        }
        fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
            Ok(())
        }
    }

    /// `POST /claude/question` with Grok 1.0.116's own payloads, captured
    /// live from its terminal and over ACP (`fixtures/questions/grok-1.0.116-*`),
    /// from the hook process of an already-open and a managed Grok session:
    /// the route sends the question to the inbox and its answer is the deny
    /// Grok honours. Another process's call, or a cut input, sends nothing.
    #[tokio::test]
    async fn grok_1_0_116_questions_go_through_the_route() {
        use crate::relay::question::tests::{core_with, dm_count, registration, relaycast};
        const HOOK: i32 = 4242;
        for (fixture, kind) in [
            (
                include_str!(
                    "../fixtures/questions/grok-1.0.116-pre-tool-use-ask-user-question.json"
                ),
                SessionKind::GrokOpen,
            ),
            (
                include_str!(
                    "../fixtures/questions/grok-1.0.116-acp-pre-tool-use-ask-user-question.json"
                ),
                SessionKind::Grok,
            ),
        ] {
            let fixture: Value = serde_json::from_str(fixture).unwrap();
            let input = &fixture["input"];
            let target = Target::new(kind, input["session_id"].as_str().unwrap());
            let (base, hits) = relaycast(false);
            let asker = registration(&format!("asker-{}", kind.as_str()), target.clone(), &base);
            let session = crate::relay::sessions::DiscoveredSession {
                target,
                title: "Grok".into(),
                directory: input["cwd"].as_str().map(str::to_string),
                updated_at_ms: None,
                host: None,
                live: true,
                holder: None,
            };
            let (core, _temp) = core_with(
                &base,
                &asker,
                true,
                crate::relay::daemon::Plugins {
                    sessions: std::sync::Arc::new(GrokCaller { pid: HOOK, session }),
                    ..crate::relay::daemon::Plugins::default()
                },
            );
            let outbound = Outbound::new(core, std::sync::Arc::new(NoDirect));
            let post = |body: &Value| super::super::Request {
                method: "POST".into(),
                path: "/claude/question".into(),
                query: vec![],
                headers: Default::default(),
                body: serde_json::to_vec(body).unwrap(),
            };
            let uid = crate::relay::peer::current_uid();
            let mut cut = input.clone();
            cut["toolInputTruncated"] = json!(true);
            let refused = outbound.handle(HOOK, uid, &post(&cut)).await.unwrap_err();
            assert_eq!(refused.status, 400, "{kind:?}");
            let stranger = outbound.handle(HOOK + 1, uid, &post(input)).await;
            assert!(stranger.is_err(), "{kind:?}");
            assert_eq!(dm_count(&hits), 0, "{kind:?}");
            let sent = outbound.handle(HOOK, uid, &post(input)).await.unwrap();
            assert_eq!(sent["escalated"], true, "{kind:?}: {sent}");
            assert_eq!(sent["inbox"], "triage");
            assert_eq!(dm_count(&hits), 1, "{kind:?}");
            let out = crate::relay::claude::session_hook::question_hook_output(
                200,
                json!({"ok": true, "data": sent}).to_string().as_bytes(),
            );
            assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
            assert_eq!(
                out["hookSpecificOutput"]["permissionDecisionReason"],
                sent["reason"]
            );
        }
    }

    /// A spawned session runs its first task while its launch still waits
    /// for the harness's receipt, so its question can arrive before the
    /// spawn saves its registration (seen live: a spawned Grok's first tool
    /// call at 08:20:35.8Z, its registration at 08:20:38Z). While the
    /// spawn's intent holds the session, the question waits and is sent
    /// once the registration is saved. With no spawn holding it, an
    /// unregistered session is refused at once, as before.
    #[tokio::test]
    async fn a_question_from_a_spawn_in_flight_waits_for_its_registration() {
        use crate::relay::question::tests::{core_with, dm_count, registration, relaycast};
        use crate::relay::spawn::intents;
        use crate::relay::workspace::Secret;
        const HOOK: i32 = 4343;
        let fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/questions/grok-1.0.116-acp-pre-tool-use-ask-user-question.json"
        ))
        .unwrap();
        let input = fixture["input"].clone();
        let target = Target::new(SessionKind::Grok, input["session_id"].as_str().unwrap());
        let (base, hits) = relaycast(false);
        let asker = registration("asker-spawned", target.clone(), &base);
        let session = crate::relay::sessions::DiscoveredSession {
            target: target.clone(),
            title: "Grok".into(),
            directory: input["cwd"].as_str().map(str::to_string),
            updated_at_ms: None,
            host: None,
            live: true,
            holder: None,
        };
        let (core, _temp) = core_with(
            &base,
            &asker,
            true,
            crate::relay::daemon::Plugins {
                sessions: std::sync::Arc::new(GrokCaller { pid: HOOK, session }),
                ..crate::relay::daemon::Plugins::default()
            },
        );
        // Not saved yet: the spawn is still launching.
        core.store
            .remember(|store| store.registrations.retain(|r| r.target != target))
            .unwrap();
        let outbound = Outbound::new(core.clone(), std::sync::Arc::new(NoDirect));
        let post = super::super::Request {
            method: "POST".into(),
            path: "/claude/question".into(),
            query: vec![],
            headers: Default::default(),
            body: serde_json::to_vec(&input).unwrap(),
        };
        let uid = crate::relay::peer::current_uid();

        // No spawn holds the session: refused without waiting.
        let started = std::time::Instant::now();
        let refused = outbound.handle(HOOK, uid, &post).await.unwrap_err();
        assert_eq!(refused.status, 404);
        assert_eq!(refused.code, "question_session_unknown");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        // A spawn that ended without saving one is no reason to wait.
        let app_data_dir = core.config.app_data_dir.clone();
        let mut intent = intents::tests::intent("asker-spawned");
        intent.target = Some(target.clone());
        intent.created_ms = chrono::Utc::now().timestamp_millis();
        intent.ended = true;
        intents::put(&app_data_dir, &intent).unwrap();
        let started = std::time::Instant::now();
        let refused = outbound.handle(HOOK, uid, &post).await.unwrap_err();
        assert_eq!(refused.code, "question_session_unknown");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        // The spawn has started the session and saves its registration
        // about 200 ms after the question arrives.
        intent.ended = false;
        intents::put(&app_data_dir, &intent).unwrap();
        let saver = {
            let (core, asker) = (core.clone(), asker.clone());
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                // As the spawn saves it: the registration with its token.
                core.store
                    .remember(|store| {
                        store
                            .tokens
                            .insert(asker.name.clone(), Secret::new("at_live_asker"));
                        store.registrations.push(asker);
                    })
                    .unwrap();
            })
        };
        let started = std::time::Instant::now();
        let sent = outbound.handle(HOOK, uid, &post).await.unwrap();
        saver.await.unwrap();
        assert!(started.elapsed() >= std::time::Duration::from_millis(200));
        assert_eq!(sent["escalated"], true, "{sent}");
        assert_eq!(sent["inbox"], "triage");
        assert_eq!(dm_count(&hits), 1);
    }

    /// A spawn that saves its registration and ends its intent between the
    /// wait's two reads is still found: the last look comes after the
    /// intent is gone.
    #[tokio::test]
    async fn a_registration_saved_as_the_intent_ends_is_still_found() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let target = Target::new(SessionKind::Grok, "01a2ac49-9115-7c12-84ab-3ea665a6557d");
        let saved = Arc::new(AtomicBool::new(false));
        let found = crate::relay::question::tests::registration(
            "asker",
            target.clone(),
            "https://cast.example",
        );
        let lookup = {
            let saved = saved.clone();
            move || saved.load(Ordering::SeqCst).then(|| found.clone())
        };
        // The spawn saves its registration and ends its intent together,
        // as `in_flight` is asked.
        let in_flight = {
            let saved = saved.clone();
            move || {
                saved.store(true, Ordering::SeqCst);
                false
            }
        };
        let got = await_registration(lookup, in_flight, std::time::Duration::from_secs(5)).await;
        assert_eq!(got.map(|r| r.target), Some(target));
    }

    /// The wait leaves a full send inside the route's and the caller's time.
    #[test]
    fn a_spawn_wait_leaves_room_for_the_send() {
        let none = Map::new();
        assert_eq!(
            spawn_wait(&none, std::time::Duration::ZERO),
            question::ROUTE_LIMIT - SEND_MARGIN - MIN_SEND - SPAWN_POLL
        );
        // Time spent before the wait comes out of it, even with no budget.
        assert_eq!(
            spawn_wait(&none, std::time::Duration::from_secs(3)),
            question::ROUTE_LIMIT
                - std::time::Duration::from_secs(3)
                - SEND_MARGIN
                - MIN_SEND
                - SPAWN_POLL
        );
        let mut short = Map::new();
        short.insert("budget_ms".into(), json!(5_000));
        assert_eq!(
            spawn_wait(&short, std::time::Duration::from_secs(1)),
            std::time::Duration::from_secs(1) - SPAWN_POLL
        );
        short.insert("budget_ms".into(), json!(2_500));
        assert_eq!(
            spawn_wait(&short, std::time::Duration::ZERO),
            std::time::Duration::ZERO
        );
    }

    /// Grok 1.0.116 over ACP, as Agent Relay runs it, from a live transcript
    /// (`fixtures/questions/grok-1.0.116-acp-...`): the hook process names
    /// the session by `GROK_SESSION_ID`; the deny it printed is exactly what
    /// Agent Relay's question hook prints for a sent question; Grok ran
    /// Agent Relay's own installed hook for the call too, blocked the tool
    /// with the reason, reported it to the client as a failed tool call, and
    /// ended the turn normally after the model read the reason.
    #[test]
    fn grok_1_0_116_over_acp_honours_the_deny_and_ends_its_turn() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/questions/grok-1.0.116-acp-pre-tool-use-ask-user-question.json"
        ))
        .unwrap();
        let session = fixture["input"]["session_id"].as_str().unwrap();
        assert_eq!(fixture["hook_environment"]["GROK_SESSION_ID"], session);
        assert_eq!(fixture["input"]["tool_name"], GROK_QUESTION_TOOL);
        let reason = crate::relay::question::reason("triage", "q0123abcd");
        let printed = crate::relay::claude::session_hook::question_hook_output(
            200,
            json!({"ok": true, "data": {"escalated": true, "ref": "q0123abcd",
                "inbox": "triage", "reason": reason}})
            .to_string()
            .as_bytes(),
        );
        assert_eq!(fixture["hook_output"], printed);
        let frames = fixture["acp"].as_array().unwrap();
        assert_eq!(frames[0]["result"]["sessionId"], session);
        let update = |kind: &str| {
            frames
                .iter()
                .position(|frame| frame["params"]["update"]["sessionUpdate"] == kind)
                .unwrap_or_else(|| panic!("no {kind}"))
        };
        let (called, ran, failed) = (
            update("tool_call"),
            update("hook_execution"),
            update("tool_call_update"),
        );
        assert_eq!(
            frames[called]["params"]["update"]["title"],
            GROK_QUESTION_TOOL
        );
        let runs = frames[ran]["params"]["update"]["runs"].as_array().unwrap();
        assert!(runs.iter().any(|run| run["status"]["blocked"] == true
            && run["status"]["error"] == format!("denied: {reason}")));
        // Entry [1] of the global settings' PreToolUse list, as it stood in
        // the run, is Agent Relay's installed question hook; Grok ran it.
        let installed = &fixture["global_claude_settings_pre_tool_use"][1];
        assert_eq!(installed["matcher"], "AskUserQuestion");
        assert!(installed["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(&format!(
                " {} ",
                crate::relay::claude::session_hook::QUESTION_SUBCOMMAND
            )));
        assert!(runs.iter().any(
            |run| run["name"] == "global/settings:pre_tool_use[1].hooks[0]"
                && run["status"]["status"] == "success"
        ));
        let failure = &frames[failed]["params"]["update"];
        assert_eq!(failure["status"], "failed");
        assert_eq!(
            failure["content"][0]["content"]["text"],
            format!("Hook denied: {reason}")
        );
        let ended = frames.len() - 1;
        assert!(called < ran && ran < failed && failed < ended);
        assert_eq!(frames[ended]["id"], 3);
        assert_eq!(frames[ended]["result"]["stopReason"], "end_turn");
        let said: String = frames[failed..]
            .iter()
            .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
            .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
            .collect();
        assert!(said.contains(&reason), "{said}");
    }

    /// The hook's questions are read strictly: options may be labelled
    /// objects or plain labels; any other shape asks nothing, so the route
    /// refuses it and the harness shows its question.
    /// Claude's "Other" choice is its own free text, never a numbered
    /// choice; a question set over the caps asks nothing.
    #[test]
    fn claudes_other_choice_is_not_numbered_and_large_sets_are_not_read() {
        let claude = json!({"questions": [{"question": "Which?", "header": "Pick",
            "options": [{"label": "A", "description": ""},
                        {"label": "Other", "description": "", "isOther": true}],
            "multiSelect": false}]});
        let questions = text::hook_questions(&claude);
        assert_eq!(questions[0].options.len(), 1);
        assert_eq!(questions[0].options[0].label, "A");
        assert!(questions[0].free);
        let many = json!({"questions": (0..=text::MAX_QUESTIONS)
            .map(|i| json!({"question": format!("Q{i}?")}))
            .collect::<Vec<_>>()});
        assert!(text::hook_questions(&many).is_empty());
        let wide = json!({"questions": [{"question": "Which?",
            "options": (0..=text::MAX_OPTIONS).map(|i| format!("o{i}")).collect::<Vec<_>>()}]});
        assert!(text::hook_questions(&wide).is_empty());
        let at_caps = json!({"questions": (0..text::MAX_QUESTIONS)
            .map(|i| json!({"question": format!("Q{i}?"),
                "options": (0..text::MAX_OPTIONS).map(|j| format!("o{j}")).collect::<Vec<_>>()}))
            .collect::<Vec<_>>()});
        assert_eq!(text::hook_questions(&at_caps).len(), text::MAX_QUESTIONS);
    }

    /// Pi's and omp's own tool names from their own sessions, in the shapes
    /// their extension hands over (`fixtures/questions/pi-1.2.0-...`,
    /// `omp-18.12.6-...`), and only pinned to the live binding.
    #[test]
    fn pi_and_omp_ask_with_their_own_tools_from_their_pinned_session() {
        let read = |name: &str| -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("src/relay/fixtures/questions")
                        .join(name),
                )
                .unwrap(),
            )
            .unwrap()
        };
        let session = "12345678-1234-4234-8234-123456789abc";
        for (kind, name, other) in [
            (
                SessionKind::Pi,
                "pi-1.2.0-tool-call-question.json",
                "AskUserQuestion",
            ),
            (
                SessionKind::Omp,
                "omp-18.12.6-tool-call-ask.json",
                "ask_question",
            ),
        ] {
            let event = read(name)["event"].clone();
            let fields = json!({"hook_event_name": "PreToolUse", "session_id": session,
                "tool_name": event["toolName"], "tool_input": event["input"], "cwd": "/work"})
            .as_object()
            .unwrap()
            .clone();
            let target = Target::new(kind, session);
            let mut found = crate::relay::question::tests::registration(
                "asker",
                target.clone(),
                "https://cast.test",
            );
            found.route_binding = Some(format!("{}:42:7:abc", kind.as_str()));
            let registration =
                question_registration(&fields, &target, |_| Some(found.clone())).unwrap();
            let mut wrong = fields.clone();
            wrong.insert("tool_name".into(), json!(other));
            assert_eq!(
                question_registration(&wrong, &target, |_| Some(found.clone()))
                    .unwrap_err()
                    .status,
                400
            );
            let questions = route_questions(&fields, kind);
            assert_eq!(questions.len(), 1, "{kind:?}");
            assert!(questions[0].text.ends_with('?'));
            assert_eq!(questions[0].options.len(), 2);
        }
    }

    /// Pi's shapes (a question at the top level, omp's `multi`) are read
    /// for Pi and omp alone; every other harness keeps the strict shape.
    #[test]
    fn pi_shapes_are_read_for_pi_and_omp_only() {
        let fields = |input: Value| json!({"tool_input": input}).as_object().unwrap().clone();
        let top = fields(json!({"question": "Which?", "options": [{"label": "A"}]}));
        let multi = fields(json!({"questions": [{"question": "Which?", "multi": true,
            "options": [{"label": "A"}, {"label": "B"}]}]}));
        for kind in [SessionKind::Pi, SessionKind::Omp] {
            assert_eq!(route_questions(&top, kind).len(), 1, "{kind:?}");
            assert!(route_questions(&multi, kind)[0].multi, "{kind:?}");
        }
        for kind in [
            SessionKind::ClaudeTerminal,
            SessionKind::Devin,
            SessionKind::Grok,
        ] {
            assert!(route_questions(&top, kind).is_empty(), "{kind:?}");
            assert!(!route_questions(&multi, kind)[0].multi, "{kind:?}");
        }
    }

    /// A caller's own time left bounds the send: a full limit with none
    /// given, the caller's time less the margin and what the checks took,
    /// and nothing when too little is left.
    #[test]
    fn the_callers_time_bounds_the_send() {
        use std::time::Duration;
        let fields = |budget: Option<u64>| {
            let mut fields = Map::new();
            if let Some(budget) = budget {
                fields.insert("budget_ms".into(), json!(budget));
            }
            fields
        };
        assert_eq!(
            send_limit(&fields(None), Duration::ZERO),
            Some(question::ROUTE_LIMIT)
        );
        assert_eq!(
            send_limit(&fields(Some(60_000)), Duration::ZERO),
            Some(question::ROUTE_LIMIT)
        );
        assert_eq!(
            send_limit(&fields(Some(18_000)), Duration::from_secs(5)),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            send_limit(&fields(Some(3_500)), Duration::from_secs(1)),
            None
        );
        assert_eq!(send_limit(&fields(Some(500)), Duration::ZERO), None);
    }

    fn fixture(name: &str) -> Value {
        serde_json::from_str(
            &std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("src/relay/fixtures/questions")
                    .join(name),
            )
            .unwrap(),
        )
        .unwrap()
    }

    /// Every Pi and omp question tool, as the real CLI hands it to an
    /// extension's `tool_call` handler (captured from Pi 1.2.0 and omp
    /// 18.12.6), is read with its options, choice mode and own-words answer
    /// kept, from either harness's session.
    #[test]
    fn every_captured_pi_and_omp_question_tool_is_read() {
        let session = "12345678-1234-4234-8234-123456789abc";
        for (name, multi, labels) in [
            (
                "pi-1.2.0-tool-call-question.json",
                false,
                ["Vitest", "Jest"],
            ),
            (
                "pi-1.2.0-tool-call-ask-user-question-rpiv.json",
                false,
                ["Vitest", "Jest"],
            ),
            (
                "pi-1.2.0-tool-call-ask-user.json",
                false,
                ["Vitest", "Jest"],
            ),
            ("omp-18.12.6-tool-call-ask.json", false, ["Vitest", "Jest"]),
        ] {
            let event = fixture(name)["event"].clone();
            assert_eq!(event["type"], "tool_call", "{name}");
            let fields = json!({"session_id": session, "tool_name": event["toolName"],
                "tool_input": event["input"]})
            .as_object()
            .unwrap()
            .clone();
            for kind in [SessionKind::Pi, SessionKind::Omp] {
                let target = Target::new(kind, session);
                let found = |target: &Target| {
                    Some(crate::relay::question::tests::registration(
                        "asker",
                        target.clone(),
                        "https://cast.test",
                    ))
                };
                assert!(
                    question_registration(&fields, &target, found).is_ok(),
                    "{name}"
                );
                let questions = route_questions(&fields, kind);
                assert_eq!(questions.len(), 1, "{name}");
                // `pi-ask-user`'s `context` goes with its question.
                let asked = match event["input"]["context"].as_str() {
                    Some(context) => {
                        format!("Which test framework should we use?\n\nContext: {context}")
                    }
                    None => "Which test framework should we use?".to_string(),
                };
                assert_eq!(questions[0].text, asked, "{name}");
                let read: Vec<&str> = questions[0]
                    .options
                    .iter()
                    .map(|o| o.label.as_str())
                    .collect();
                assert_eq!(read, labels, "{name}");
                assert_eq!(questions[0].multi, multi, "{name}");
                assert!(questions[0].free, "{name}");
            }
        }
        // pi-ask-user's own switches.
        let fields = |input: Value| json!({"tool_input": input}).as_object().unwrap().clone();
        let strict = fields(json!({"question": "Which?", "allowMultiple": true,
            "allowFreeform": false, "options": [{"title": "A"}, {"title": "B"}]}));
        let read = route_questions(&strict, SessionKind::Pi);
        assert!(read[0].multi && !read[0].free);
        assert_eq!(read[0].options[1].label, "B");
    }

    /// OpenCode's question tool, as a real OpenCode 1.18.31 hands it to a
    /// plugin's `tool.execute.before` hook, from an OpenCode session in a
    /// terminal: read as its server's questions are; another tool name, or
    /// another session's id, is refused.
    #[test]
    fn opencode_in_a_terminal_asks_with_its_own_question_tool() {
        let captured = fixture("opencode-1.18.31-tool-execute-before-question.json");
        let session = captured["input"]["sessionID"].as_str().unwrap();
        let fields = json!({"hook_event_name": "PreToolUse", "session_id": session,
            "tool_name": captured["input"]["tool"], "tool_input": captured["output"]["args"],
            "cwd": "/work"})
        .as_object()
        .unwrap()
        .clone();
        let target = Target::new(SessionKind::OpenCodeOpen, session);
        let found = |target: &Target| {
            Some(crate::relay::question::tests::registration(
                "asker",
                target.clone(),
                "https://cast.test",
            ))
        };
        assert!(question_registration(&fields, &target, found).is_ok());
        let questions = route_questions(&fields, SessionKind::OpenCodeOpen);
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].header, "Framework");
        assert_eq!(questions[0].options.len(), 2);
        assert!(questions[0].free && !questions[0].multi);
        let mut claude_tool = fields.clone();
        claude_tool.insert("tool_name".into(), json!("AskUserQuestion"));
        assert_eq!(
            question_registration(&claude_tool, &target, found)
                .unwrap_err()
                .status,
            400
        );
        let other = Target::new(SessionKind::OpenCodeOpen, "ses_someoneelse1");
        assert_eq!(
            question_registration(&fields, &other, found)
                .unwrap_err()
                .status,
            404
        );
        // A spawned or managed OpenCode is read from its server, not here.
        let managed = Target::new(SessionKind::OpenCode, session);
        assert!(question_registration(&fields, &managed, found).is_err());
    }

    #[test]
    fn a_truncated_input_asks_nothing() {
        let mut fields = json!({"tool_input": {"questions": [{"question": "Which?"}]}})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            route_questions(&fields, SessionKind::ClaudeTerminal).len(),
            1
        );
        fields.insert("toolInputTruncated".into(), json!(true));
        assert!(route_questions(&fields, SessionKind::ClaudeTerminal).is_empty());
    }

    #[test]
    fn missing_tool_input_and_cwd_do_not_panic() {
        let empty = Map::new();
        assert!(route_questions(&empty, SessionKind::ClaudeTerminal).is_empty());
        assert_eq!(question_cwd(&empty, Some("/work/repo")), "/work/repo");
        assert_eq!(question_cwd(&empty, None), "");
    }

    #[test]
    fn only_a_known_question_shape_is_read() {
        let plain = json!({"questions": [{"question": "Which?", "options": ["A", "B"]}]});
        assert_eq!(text::hook_questions(&plain)[0].options[1].label, "B");
        let open = json!({"questions": [{"question": "Why?"}]});
        assert!(text::hook_questions(&open)[0].options.is_empty());
        for bad in [
            json!({"questions": [{"question": "Which?", "options": [1, 2]}]}),
            json!({"questions": [{"question": "Which?", "options": "A, B"}]}),
            json!({"questions": [{"question": ""}]}),
            json!({"questions": [{"question": "Which?"}, {"prompt": "Then?"}]}),
            json!({"question": "Which?"}),
        ] {
            assert!(text::hook_questions(&bad).is_empty(), "{bad}");
        }
    }

    #[test]
    fn an_unmapped_session_is_refused() {
        let target = Target::new(SessionKind::ClaudeTerminal, "s-1");
        let error = question_registration(&fields("s-1", "AskUserQuestion"), &target, |_| None)
            .unwrap_err();
        assert_eq!(error.status, 404);
        assert_eq!(error.code, "question_session_unknown");
        // Another session's id, or a session that is not Claude's, is too.
        let found = |target: &Target| {
            Some(crate::relay::question::tests::registration(
                "asker",
                target.clone(),
                "https://cast.test",
            ))
        };
        let other = question_registration(&fields("s-2", "AskUserQuestion"), &target, found);
        assert_eq!(other.unwrap_err().status, 404);
        let codex = Target::new(SessionKind::Codex, "s-1");
        let codex = question_registration(&fields("s-1", "AskUserQuestion"), &codex, found);
        assert_eq!(codex.unwrap_err().status, 404);
        let tool = question_registration(&fields("s-1", "Bash"), &target, found);
        assert_eq!(tool.unwrap_err().status, 400);
        assert!(question_registration(&fields("S-1", "AskUserQuestion"), &target, found).is_ok());
    }

    /// Through the route: a Pi caller whose registration is pinned to
    /// another instance than the live binding gets the unknown-session 404,
    /// and nothing is sent; pinned to it, the question goes out.
    mod route {
        use super::*;
        use crate::relay::{
            daemon::{Config, Core, Plugins},
            delivery::DeliveryTiming,
            outbound::{Outbound, Request},
            paths::CorePaths,
            push::PushTiming,
            sessions::{CallerMiss, DiscoveredSession, SessionDirectory},
            setup::DirectDelivery,
            workspace::{Secret, Workspace},
        };
        use std::{collections::BTreeMap, sync::Arc, time::Duration};

        const SESSION: &str = "12345678-1234-4234-8234-123456789abc";

        struct PiCaller;
        fn listed() -> DiscoveredSession {
            DiscoveredSession {
                target: Target::new(SessionKind::Omp, SESSION),
                title: "Oh My Pi session".into(),
                directory: Some("/work".into()),
                updated_at_ms: None,
                host: None,
                live: true,
                holder: None,
            }
        }
        impl SessionDirectory for PiCaller {
            fn sessions(&self) -> Vec<DiscoveredSession> {
                vec![listed()]
            }
            fn caller(&self, _pid: i32) -> Result<DiscoveredSession, CallerMiss> {
                Ok(DiscoveredSession {
                    target: Target::new(SessionKind::Omp, SESSION),
                    title: "Oh My Pi session".into(),
                    directory: Some("/work".into()),
                    updated_at_ms: None,
                    host: None,
                    live: true,
                    holder: None,
                })
            }
            fn route_binding(&self, _target: &Target) -> Option<String> {
                Some("omp:42:7:live".into())
            }
        }
        struct Direct;
        impl DirectDelivery for Direct {
            fn delivers_directly(&self) -> bool {
                true
            }
            fn managed_value(&self) -> Option<String> {
                None
            }
            fn user_choice(&self) -> Option<String> {
                None
            }
            fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
                Ok(())
            }
        }

        fn outbound(temp: &std::path::Path, base: &str, pinned: &str) -> Outbound {
            let config = Config {
                paths: CorePaths::for_socket(temp.join("core.sock")).unwrap(),
                home: temp.into(),
                app_data_dir: temp.join("data"),
                env: BTreeMap::new(),
                version: "test".into(),
                host_name: "Test Desk".into(),
                rediscover_every: Duration::from_secs(3600),
                push_timing: PushTiming::default(),
                delivery_timing: DeliveryTiming::default(),
            };
            let plugins = Plugins {
                sessions: Arc::new(PiCaller),
                ..Plugins::default()
            };
            let (core, _) = Core::with_plugins(config, plugins);
            *core.workspace.lock().unwrap() = Some(Workspace {
                key: Secret::new("rk_live_test"),
                base_url: base.into(),
                workspace_id: Some("workspace".into()),
                source: crate::relay::workspace::WorkspaceSource::Cloud,
                control_url: None,
                gate_url: None,
            });
            let mut asker = crate::relay::question::tests::registration(
                "asker-omp-route",
                Target::new(SessionKind::Omp, SESSION),
                base,
            );
            asker.route_binding = Some(pinned.into());
            core.store
                .remember(|store| {
                    store
                        .tokens
                        .insert(asker.name.clone(), Secret::new("at_live_asker"));
                    store.registrations.push(asker);
                    store.extras.question_escalation_inbox = Some("triage".into());
                })
                .unwrap();
            Outbound::new(core, Arc::new(Direct))
        }

        fn ask(question: &str) -> Request {
            Request {
                method: "POST".into(),
                path: "/claude/question".into(),
                query: Vec::new(),
                headers: Default::default(),
                body: serde_json::to_vec(&json!({"hook_event_name": "PreToolUse",
                    "session_id": SESSION, "tool_name": "ask", "cwd": "/work",
                    "tool_input": {"questions": [{"id": "q", "question": question,
                        "options": [{"label": "A"}, {"label": "B"}]}]}}))
                .unwrap(),
            }
        }

        #[tokio::test]
        async fn a_pi_caller_not_on_the_live_binding_is_unknown_and_nothing_is_sent() {
            let (base, hits) = crate::relay::question::tests::relaycast(false);
            let dms = || {
                hits.lock()
                    .unwrap()
                    .iter()
                    .filter(|hit| hit.starts_with("POST /v1/dm"))
                    .count()
            };
            let temp = tempfile::tempdir().unwrap();
            let stale = outbound(temp.path(), &base, "omp:42:7:old");
            let error = stale
                .question_route(42, stale.uid, &ask("Which store for the stale route?"))
                .await
                .unwrap_err();
            assert_eq!(
                (error.status, error.code.as_str()),
                (404, "question_session_unknown")
            );
            assert_eq!(dms(), 0);
            let temp = tempfile::tempdir().unwrap();
            let live = outbound(temp.path(), &base, "omp:42:7:live");
            let answer = live
                .question_route(42, live.uid, &ask("Which store for the live route?"))
                .await
                .unwrap();
            assert_eq!(answer["escalated"], true, "{answer}");
            assert_eq!(dms(), 1);
        }
    }
}
