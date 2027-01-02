use super::*;
use crate::relay::store::SessionKind;
use crate::relay::{
    codex::{app_server::drive, rollout::RolloutSummary},
    harness::claude::requests,
};
use serde_json::{json, Value};

fn row(kind: SessionKind, id: &str) -> DiscoveredSession {
    DiscoveredSession {
        target: Target::new(kind, id),
        title: "test".into(),
        directory: None,
        updated_at_ms: None,
        host: None,
        live: true,
        holder: None,
    }
}

fn sample(book: &mut WorkBook, r: &DiscoveredSession) -> Batch {
    book.reconcile(std::slice::from_ref(r), SessionPartition::All, true)
        .unwrap()
}

fn apply(book: &mut WorkBook, b: Batch, r: &DiscoveredSession, state: State) {
    book.apply(
        b,
        HashMap::from([(
            r.target.clone(),
            WorkObservation::new(state, Source::ClaudeRegistry),
        )]),
    );
}

fn status(book: &mut WorkBook, r: &DiscoveredSession) -> SessionWorkStatus {
    book.snapshot(&HashMap::new())[&r.target]
}

fn claude_request(id: &str, request: &str, tool: &str) {
    let body = json!({
        "request_id": request,
        "request": {"subtype":"can_use_tool", "tool_name":tool, "input":{}}
    });
    assert!(requests::register(id, &body).is_none());
}

#[test]
fn pending_reasons_are_recomputed_without_leaking_request_data() {
    let id = "session-status-multiple";
    let r = row(SessionKind::ClaudeTerminal, id);
    let mut book = WorkBook::default();
    let batch = sample(&mut book, &r);
    apply(&mut book, batch, &r, State::Working);
    claude_request(id, "question", "AskUserQuestion");
    claude_request(id, "secret-reference", "Bash");
    let a = status(&mut book, &r);
    assert_eq!(a.state, State::WaitingForApproval);
    assert_eq!(a.source, Source::PendingRequest);
    let wire = serde_json::to_string(&a).unwrap();
    assert!(!wire.contains("secret-reference") && !wire.contains("Bash"));
    assert_eq!(status(&mut book, &r).revision, a.revision);
    requests::cancel(id, "secret-reference");
    let b = status(&mut book, &r);
    assert_eq!(b.state, State::NeedsInput);
    assert!(b.revision > a.revision);
    requests::forget(id);
    assert_eq!(status(&mut book, &r).state, State::Working);
}

#[test]
fn codex_turn_is_never_proof_of_active_execution() {
    let id = "session-status-codex";
    let r = row(SessionKind::Codex, id);
    let mut book = WorkBook::default();
    let batch = sample(&mut book, &r);
    let summary = RolloutSummary::parse(
        br#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}"#,
    );
    book.apply(
        batch,
        HashMap::from([(
            r.target.clone(),
            WorkObservation::new(summary.work_state(), Source::CodexRollout),
        )]),
    );
    assert_eq!(status(&mut book, &r).state, State::InProgress);
    let open = |key, method| {
        drive::open_request(
            id,
            json!({"id":key,"method":method,"params":{"threadId":id}}),
        )
    };
    let a = open(371, "item/permissions/requestApproval");
    assert_eq!(status(&mut book, &r).state, State::WaitingForApproval);
    drive::expire(&a.reference);
    assert_eq!(status(&mut book, &r).state, State::InProgress);
    let b = open(372, "item/tool/requestUserInput");
    assert_eq!(status(&mut book, &r).state, State::NeedsInput);
    assert_eq!(
        drive::answer_question(id, &b.reference, json!({})),
        drive::ReplyResult::Answered
    );
    assert_eq!(status(&mut book, &r).state, State::InProgress);
}

#[test]
fn timeouts_failed_scans_and_reappearances_do_not_restore_old_work() {
    let mut book = WorkBook::default();
    let r = row(SessionKind::ClaudeTerminal, "epoch");
    let late = sample(&mut book, &r);
    let mut old = sample(&mut book, &r);
    old.started -= TTL;
    apply(&mut book, old, &r, State::Working);
    let s = status(&mut book, &r);
    assert!(s.stale);
    assert_eq!(s.state, State::Unknown);
    book.reconcile(std::slice::from_ref(&r), SessionPartition::Claude, false);
    assert!(status(&mut book, &r).stale);
    let other = sample(&mut book, &r);
    apply(&mut book, late, &r, State::Working);
    assert_eq!(status(&mut book, &r).state, State::Unknown);
    book.reconcile(&[], SessionPartition::All, true);
    assert!(book.entries.is_empty());
    let new = sample(&mut book, &r);
    apply(&mut book, other, &r, State::Working);
    assert_eq!(status(&mut book, &r).state, State::Unknown);
    apply(&mut book, new, &r, State::Idle);
    assert_eq!(status(&mut book, &r).state, State::Idle);
}

#[test]
fn no_guesses_from_generic_wait_or_unreadable_rollout() {
    assert_eq!(State::harness(WorkState::Waiting), State::Unknown);
    assert_eq!(State::harness(WorkState::Working), State::InProgress);
    assert_eq!(RolloutSummary::parse(b"junk").work_state(), State::Unknown);
}

// Compact projection of cases 0, 1 and 6 from Relay #1975, head 20575e052abc,
// package/fixtures/session-status.v1.json. Replay them as provider snapshots:
// a new episode invalidates old reads, a rejected producer sends an earlier
// sample, and a heartbeat re-verifies the same state. No new write RPC.
#[test]
fn live_cases_from_1975() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("live-cases.json")).unwrap();
    for case in cases {
        let r = row(SessionKind::ClaudeTerminal, case["name"].as_str().unwrap());
        let mut book = WorkBook::default();
        let mut episode = String::new();
        let mut state = State::Unknown;
        let mut seq = 0;
        let mut revision = 0;
        for step in case["steps"].as_array().unwrap() {
            let prior = book.entries.get(&r.target).and_then(|e| e.last);
            let mut b = sample(&mut book, &r);
            let id = step["workEpisodeId"].as_str().unwrap();
            let kind = step["kind"].as_str().unwrap();
            let sequence = step["sequence"].as_u64().unwrap();
            // Translate rejected v1 events into late snapshots, the equivalent
            // input on the read-only sessions.list path. Never consult expected
            // output when constructing provider observations.
            let rejected = sequence <= seq
                || step["expectedRevision"] != revision
                || (kind != "start" && id != episode);
            if rejected {
                b.started -= Duration::from_secs(1);
                apply(&mut book, b, &r, State::Done);
                assert_eq!(status(&mut book, &r).revision, prior.unwrap().revision);
                b = sample(&mut book, &r);
            } else if !(kind == "complete" && Requests::for_target(&r.target).approval) {
                revision += 1;
                seq = sequence;
            }
            match kind {
                "start" => {
                    if !episode.is_empty() {
                        let old = b;
                        book.reconcile(&[], SessionPartition::All, true);
                        b = sample(&mut book, &r);
                        apply(&mut book, old, &r, State::Done);
                        assert_eq!(status(&mut book, &r).state, State::Unknown);
                    }
                    episode = id.to_owned();
                    state = State::Working;
                }
                "wait" => claude_request(&r.target.id, "approval", "Bash"),
                "turn_finished" => state = State::Idle,
                "resolve_dependency" => requests::cancel(&r.target.id, "approval"),
                "complete" if !rejected && !Requests::for_target(&r.target).approval => {
                    state = State::harness(WorkState::Completed)
                }
                "complete" | "activity" | "heartbeat" => (),
                other => panic!("unexpected fixture step {other}"),
            }
            apply(&mut book, b, &r, state);
            let current = status(&mut book, &r);
            let expected = match (
                step["state"].as_str().unwrap(),
                step["expectedReason"].as_str().unwrap(),
            ) {
                ("needs_attention", "approval") => State::WaitingForApproval,
                ("working", _) => State::Working,
                ("idle", _) => State::Idle,
                ("done", _) => State::Done,
                value => panic!("{value:?}"),
            };
            assert_eq!(current.state, expected, "{} {step}", case["name"]);
            if step["kind"] == "heartbeat" {
                assert_eq!(current.revision, prior.unwrap().revision)
            }
        }
    }
}

#[test]
fn codex_completion_and_abort_only_apply_to_the_matching_episode() {
    let mut input = String::new();
    for (turn, kind, expected) in [
        ("a", "task_started", State::InProgress),
        ("b", "task_started", State::InProgress),
        ("a", "task_complete", State::InProgress),
        ("b", "turn_aborted", State::Interrupted),
        ("a", "task_complete", State::Interrupted),
        ("c", "task_started", State::InProgress),
        ("c", "task_complete", State::Idle),
    ] {
        input.push_str(
            &json!({"type":"event_msg","payload":{"type":kind,"turn_id":turn}}).to_string(),
        );
        input.push('\n');
        assert_eq!(
            RolloutSummary::parse(input.as_bytes()).work_state(),
            expected
        );
    }
}

#[test]
fn managed_work_never_transfers_to_an_open_runtime_or_survives_lost_discovery() {
    for (managed, open) in [
        (SessionKind::Grok, SessionKind::GrokOpen),
        (SessionKind::OpenCode, SessionKind::OpenCodeOpen),
    ] {
        let rows = [row(managed, "same"), row(open, "same")];
        let owner = &rows[0].target;
        let sibling = &rows[1].target;
        let partition = SessionPartition::for_target(owner);
        assert!(partition.contains(sibling));
        let mut book = WorkBook::default();
        let batch = book.reconcile(&rows, partition, true).unwrap();
        let harness = HashMap::from([(
            owner.clone(),
            (State::harness(WorkState::Working), batch.at_ms),
        )]);
        book.apply(batch, HashMap::new());
        let current = book.snapshot(&harness);
        assert_eq!(current[owner].source, Source::Harness);
        assert_eq!(current[owner].state, State::InProgress);
        assert_eq!(current[sibling].state, State::Unknown);
        assert_eq!(current[sibling].source, Source::Unknown);
        assert_eq!(book.snapshot(&HashMap::new())[owner].state, State::Unknown);
        assert!(book.reconcile(&rows, partition, false).is_none());
        let stale = book.snapshot(&harness);
        assert!(stale[owner].stale);
        assert_eq!(stale[owner].state, State::Unknown);
    }
}

#[test]
fn an_open_hook_question_can_coexist_with_work_and_native_requests_take_precedence() {
    use crate::relay::question::PendingQuestion;
    let mut book = WorkBook::default();
    let r = row(SessionKind::OpenCode, "ses_workQuestion");
    let batch = sample(&mut book, &r);
    apply(&mut book, batch, &r, State::InProgress);
    let first = status(&mut book, &r);
    let mut questions = HashMap::from([(r.target.clone(), PendingQuestion { blocking: false })]);
    let shown = book.snapshot_with_questions(&HashMap::new(), &questions)[&r.target];
    assert_eq!(shown.state, State::InProgress);
    assert_eq!(shown.has_pending_question, Some(true));
    assert!(shown.revision > first.revision);
    questions.get_mut(&r.target).unwrap().blocking = true;
    let blocked = book.snapshot_with_questions(&HashMap::new(), &questions)[&r.target];
    assert_eq!(
        (blocked.state, blocked.source),
        (State::NeedsInput, Source::PendingRequest)
    );
    assert_eq!(status(&mut book, &r).state, State::InProgress);
    book.reconcile(&[r.clone()], SessionPartition::All, false);
    let stale = book.snapshot_with_questions(&HashMap::new(), &questions)[&r.target];
    assert!(stale.stale && stale.has_pending_question.is_none());
}

#[test]
fn a_question_that_ended_a_turn_is_shown_while_its_evidence_is_fresh() {
    let mut book = WorkBook::default();
    let r = row(
        SessionKind::ClaudeTerminal,
        "10000000-0000-4000-8000-000000000009",
    );
    let mut observe = |state, asked| {
        let batch = sample(&mut book, &r);
        let observation = WorkObservation::new(state, Source::ClaudeRegistry).asking(asked);
        book.apply(batch, HashMap::from([(r.target.clone(), observation)]));
        status(&mut book, &r)
    };
    let quiet = observe(State::Idle, false);
    assert_eq!(quiet.has_pending_question, None);
    let asking = observe(State::Idle, true);
    assert_eq!(
        (asking.state, asking.has_pending_question),
        (State::Idle, Some(true))
    );
    assert!(asking.revision > quiet.revision);
    // Another agent's message started the next turn: still open.
    let working = observe(State::Working, true);
    assert_eq!(working.has_pending_question, Some(true));
    // Two processes claim the session, so its transcript proves nothing.
    assert_eq!(observe(State::Unknown, true).has_pending_question, None);
    assert_eq!(observe(State::Idle, false).has_pending_question, None);
    observe(State::Idle, true);
    book.reconcile(std::slice::from_ref(&r), SessionPartition::All, false);
    assert_eq!(status(&mut book, &r).has_pending_question, None);
}

#[test]
fn an_expired_sample_shows_no_question_beside_fresher_evidence() {
    let mut book = WorkBook::default();
    let r = row(SessionKind::OpenCodeOpen, "expired");
    let now = crate::relay::state::now_ms();
    let harness = HashMap::from([(r.target.clone(), (State::Idle, now))]);
    for (at, shown) in [(now, Some(true)), (now - 60000, None)] {
        let batch = sample(&mut book, &r);
        let asks = WorkObservation::new(State::Idle, Source::Harness).asking(true);
        book.apply_samples(batch, HashMap::from([(r.target.clone(), (at, asks))]));
        let status = book.snapshot(&harness)[&r.target];
        assert!(!status.stale);
        assert_eq!(status.has_pending_question, shown);
    }
}

#[test]
fn rediscovery_does_not_extend_the_lifetime_of_event_or_heartbeat_evidence() {
    for kind in [
        SessionKind::GrokOpen,
        SessionKind::OpenCodeOpen,
        SessionKind::Pi,
        SessionKind::Omp,
    ] {
        let mut book = WorkBook::default();
        let r = row(kind, "expired");
        let at = crate::relay::state::now_ms() - 60000;
        for _ in 0..2 {
            let batch = sample(&mut book, &r);
            book.apply_samples(
                batch,
                HashMap::from([(
                    r.target.clone(),
                    (at, WorkObservation::new(State::InProgress, Source::Harness)),
                )]),
            );
            let stale = status(&mut book, &r);
            assert_eq!(stale.state, State::Unknown);
            assert_eq!(stale.observed_at_ms, Some(at));
            assert!(stale.stale);
        }
    }
}

#[test]
fn changed_holder_or_process_revokes_cached_and_outstanding_work() {
    use crate::relay::contract::agents::SessionHolder::{Background, Interactive};
    let mut r = row(SessionKind::ClaudeTerminal, "changed-owner");
    let mut book = WorkBook::default();
    for (holder, pid, token) in [
        (Interactive, 1, "a"),
        (Background, 1, "a"),
        (Background, 2, "b"),
        (Background, 2, "c"),
    ] {
        r.holder = Some(holder);
        let owners = HashMap::from([(r.target.clone(), (pid, Some(token.to_owned())))]);
        let next = |book: &mut WorkBook| {
            book.reconcile_with_owners(
                std::slice::from_ref(&r),
                SessionPartition::All,
                true,
                &owners,
            )
            .unwrap()
        };
        let b = next(&mut book);
        assert_eq!(status(&mut book, &r).state, State::Unknown);
        apply(&mut book, b, &r, State::InProgress);
        let old = next(&mut book);
        assert_eq!(status(&mut book, &r).state, State::InProgress);
        if token == "c" {
            sample(&mut book, &r);
            apply(&mut book, old, &r, State::Idle);
            assert_eq!(status(&mut book, &r).state, State::Unknown);
        }
    }
}
