//! A spawn records who spawned it (`owner`, checked against Relaycast's
//! record of the invocation) and the Relay task it works on (`task_id`),
//! keeps both with the agent and answers with them, for the task tree.

use super::report_back::relaycast_rest;
use super::*;
use crate::relay::store::{AgentRef, SessionRef, SpawnOrchestrator};

fn claimed_lead() -> SpawnOrchestrator {
    SpawnOrchestrator {
        name: Some("lead".into()),
        agent_id: Some("agent_lead".into()),
        agent_ref: Some(AgentRef {
            session: Some(SessionRef {
                source: "codex".into(),
                session_id: "019b-lead-thread".into(),
            }),
            registration_ref: Some("agent_lead".into()),
            relay_address: Some("lead@desk-agent_lead".into()),
        }),
        verified: false,
    }
}

fn origin(core: &Core, name: &str) -> crate::relay::store::SpawnOrigin {
    core.store
        .read(|store| {
            store
                .registrations
                .iter()
                .find(|registration| registration.name == name)
                .and_then(|registration| registration.spawn.clone())
        })
        .unwrap()
}

/// Spawns `request` with Relaycast recording `caller` (name, id) as the
/// invoker, or none; returns the core and the action's answer.
async fn spawn_as(
    home: &std::path::Path,
    caller: Option<(&str, &str)>,
    request: SpawnRequest,
) -> (Arc<Core>, Value) {
    let spawner = Arc::new(FakeSpawner::default());
    let (name, id) = caller.unzip();
    let (rest, _seen) = relaycast_rest(json!({
        "invocation_id": "inv_w1", "action_name": "spawn",
        "caller_id": id, "caller_name": name,
        "input": {"name": "w1", "cli": "codex", "task": "Fix CI"},
        "status": "dispatched",
    }));
    let core = core_at(home, spawner, &rest);
    let (link, sent) = NodeLink::detached(node());
    let _frames = relaycast(link.clone(), sent);
    let answer = core.clone().answer_spawn(link, request).await;
    (core, answer)
}

#[tokio::test]
async fn a_claimed_owner_relaycast_vouches_for_is_stamped_verified_with_its_task() {
    let home = tempfile::tempdir().unwrap();
    let mut asked = request("w1");
    asked.owner = Some(claimed_lead());
    asked.task_id = Some("00000000-0000-4000-8000-000000000001".into());
    let (core, answer) = spawn_as(home.path(), Some(("lead", "agent_lead")), asked).await;

    let spawn = origin(&core, "w1");
    let stamped = spawn.orchestrator.clone().unwrap();
    assert!(stamped.verified, "Relaycast recorded lead as the invoker");
    assert_eq!(stamped.agent_id.as_deref(), Some("agent_lead"));
    assert_eq!(stamped.agent_ref, claimed_lead().agent_ref);
    assert_eq!(
        spawn.task_id.as_deref(),
        Some("00000000-0000-4000-8000-000000000001")
    );
    // The orchestrator is provenance only: the requester is unchanged.
    assert_eq!(spawn.requester.unwrap().agent_id, "agent_lead");

    // The answer carries both, for Cloud's and Control's spawn records.
    let output = &answer["output"];
    assert_eq!(output["owner"]["agent_id"], "agent_lead");
    assert_eq!(output["owner"]["verified"], true);
    assert_eq!(
        output["owner"]["agent_ref"]["session"],
        json!({"source": "codex", "sessionId": "019b-lead-thread"})
    );
    assert_eq!(
        output["owner"]["agent_ref"]["relayAddress"],
        "lead@desk-agent_lead"
    );
    assert_eq!(output["task_id"], "00000000-0000-4000-8000-000000000001");

    // A replay of the same invocation answers the same, from its record.
    let saved = core.store.read(|store| {
        store
            .registrations
            .iter()
            .find(|registration| registration.name == "w1")
            .cloned()
            .unwrap()
    });
    let replayed = completions::spawned_output(&saved, core.spawner_answers());
    assert_eq!(replayed["owner"], output["owner"]);
    assert_eq!(replayed["task_id"], output["task_id"]);
}

#[tokio::test]
async fn a_claim_naming_another_agent_is_replaced_by_the_recorded_invoker() {
    let home = tempfile::tempdir().unwrap();
    let mut asked = request("w1");
    asked.owner = Some(claimed_lead());
    let (core, answer) = spawn_as(home.path(), Some(("grokbot", "agent_grokbot")), asked).await;

    let stamped = origin(&core, "w1").orchestrator.unwrap();
    assert_eq!(
        stamped,
        SpawnOrchestrator {
            name: Some("grokbot".into()),
            agent_id: Some("agent_grokbot".into()),
            agent_ref: None,
            verified: true,
        }
    );
    assert_eq!(answer["output"]["owner"]["agent_id"], "agent_grokbot");
    assert!(answer["output"].get("task_id").is_none());
}

#[tokio::test]
async fn an_older_caller_s_spawn_gets_its_invoker_as_owner_and_no_task() {
    let home = tempfile::tempdir().unwrap();
    let (core, answer) = spawn_as(
        home.path(),
        Some(("grokbot", "agent_grokbot")),
        request("w1"),
    )
    .await;
    let spawn = origin(&core, "w1");
    assert_eq!(
        spawn.orchestrator.unwrap().agent_id.as_deref(),
        Some("agent_grokbot")
    );
    assert_eq!(spawn.task_id, None);
    assert_eq!(answer["output"]["owner"]["name"], "grokbot");
    assert!(answer["output"].get("task_id").is_none());
}

#[tokio::test]
async fn without_owner_task_or_recorded_invoker_the_answer_is_as_before() {
    let home = tempfile::tempdir().unwrap();
    let (core, answer) = spawn_as(home.path(), None, request("w1")).await;
    let spawn = origin(&core, "w1");
    assert_eq!(spawn.orchestrator, None);
    assert_eq!(spawn.task_id, None);
    assert_eq!(
        answer,
        wire::action_output(
            "inv_w1",
            by_default(wire::spawned("w1", Some(&core.config.home)))
        )
    );
}

#[tokio::test]
async fn a_claim_relaycast_names_no_one_for_is_kept_unverified() {
    let home = tempfile::tempdir().unwrap();
    let mut asked = request("w1");
    asked.owner = Some(claimed_lead());
    asked.task_id = Some("task-7".into());
    let (core, answer) = spawn_as(home.path(), None, asked).await;
    let stamped = origin(&core, "w1").orchestrator.unwrap();
    assert!(!stamped.verified);
    assert_eq!(stamped.agent_id.as_deref(), Some("agent_lead"));
    assert!(answer["output"]["owner"].get("verified").is_none());
    assert_eq!(answer["output"]["task_id"], "task-7");
}
