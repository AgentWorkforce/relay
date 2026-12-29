//! Where a spawned session's permission prompts go. An approvable prompt
//! goes to the agent that spawned the session only, never also to the
//! machine owner. The owner gets one only when the owner asked for it
//! (`interactive`, or approvals from the spawning agent turned off) or when
//! no one else could answer it and it would expire as a silent denial (no
//! known spawning agent, or one that is gone).

use super::leader_approvals::{claude_request, codex_request, fixture};
use super::*;
use crate::relay::codex::app_server::drive as codex_drive;
use crate::relay::harness::claude::requests;
use crate::relay::spawn::wire::ApprovalProfile;

fn recipients(dms: &[(String, String, String)]) -> Vec<String> {
    dms.iter().map(|(to, _, _)| to.clone()).collect()
}

#[tokio::test]
async fn a_spawned_agents_command_prompt_goes_to_its_spawner_and_never_the_owner() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be701";
    let registration = f.spawned("codex", THREAD);
    let notice = codex_request(THREAD, 1001);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(
        recipients(&f.approval_dms()),
        vec![f.requester.name.clone()]
    );
    assert!(codex_drive::unforwarded(THREAD).is_empty());
}

// The machine owner opts in by turning approvals from the spawning agent
// off: the prompt is the owner's then, not left to expire unanswered.
#[tokio::test]
async fn with_approvals_from_the_spawner_off_the_owner_is_asked_instead_of_a_silent_denial() {
    let f = fixture().await;
    f.set(None, Some(false), None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be702";
    let registration = f.spawned("codex", THREAD);
    let notice = codex_request(THREAD, 1002);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(recipients(&f.approval_dms()), vec![f.owner.name.clone()]);
    assert!(f.approval_dms()[0]
        .1
        .contains("Only the signed-in machine owner may answer."));
    assert!(codex_drive::unforwarded(THREAD).is_empty());
}

#[tokio::test]
async fn an_interactive_spawns_prompt_goes_to_the_owner() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be703";
    let mut registration = f.spawned("codex", THREAD);
    registration.spawn.as_mut().unwrap().approval_profile = Some(ApprovalProfile::Interactive);
    let notice = codex_request(THREAD, 1003);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(recipients(&f.approval_dms()), vec![f.owner.name.clone()]);
}

// A spawner that is gone (Relaycast no longer gives its name its id) can
// never answer: the owner is asked rather than the request expiring.
#[tokio::test]
async fn a_prompt_whose_spawner_is_gone_goes_to_the_owner() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be704";
    let registration = f.spawned("codex", THREAD);
    f.server.forget_agent(&f.requester.name);
    let notice = codex_request(THREAD, 1004);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(recipients(&f.approval_dms()), vec![f.owner.name.clone()]);
    assert!(codex_drive::unforwarded(THREAD).is_empty());
}

// The launch's lookup of who asked waits three seconds at most. A spawn it
// missed has its spawning agent looked up again at its first prompt, and
// kept, so the prompt still goes to the spawner and not to the owner.
#[tokio::test]
async fn a_spawner_the_launch_missed_is_looked_up_again_and_kept() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be705";
    let registration = missed(&f, "codex", THREAD);
    let notice = codex_request(THREAD, 1005);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(
        recipients(&f.approval_dms()),
        vec![f.requester.name.clone()]
    );
    assert!(f.approval_dms()[0].1.contains(&format!(
        "@{}, the agent that spawned this session",
        f.requester.name
    )));
    let kept = f.core.store.read(|store| {
        store
            .registrations
            .iter()
            .find(|r| r.agent_id == registration.agent_id)
            .and_then(|r| r.spawn.as_ref())
            .and_then(|spawn| spawn.requester.clone())
    });
    assert_eq!(kept.map(|r| r.agent_id), Some(f.requester.id.clone()));
}

// With no spawning agent to be found at all, no one else could answer: the
// owner is asked rather than the request expiring as a silent denial.
#[tokio::test]
async fn a_prompt_with_no_spawner_to_be_found_goes_to_the_owner() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be706";
    let registration = missed(&f, "codex", THREAD);
    // Relaycast records no invocation by that id.
    f.server.set_invocation("inv_c1", None);
    let notice = codex_request(THREAD, 1006);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(recipients(&f.approval_dms()), vec![f.owner.name.clone()]);
}

/// `c1` as the watcher holds it after a launch whose lookup missed its
/// spawning agent: saved with none, and Relaycast now able to say who.
fn missed(f: &super::leader_approvals::Fixture, harness: &str, session: &str) -> Registration {
    let mut registration = f.spawned(harness, session);
    // Saved by this core with the profile it resolved.
    registration.spawn.as_mut().unwrap().requester = None;
    registration.spawn.as_mut().unwrap().approval_profile = Some(ApprovalProfile::Requester);
    f.core
        .store
        .update(|store| {
            let saved = store
                .registrations
                .iter_mut()
                .find(|r| r.agent_id == registration.agent_id)
                .unwrap();
            saved.spawn.as_mut().unwrap().requester = None;
            saved.spawn.as_mut().unwrap().approval_profile = Some(ApprovalProfile::Requester);
        })
        .unwrap();
    f.server.set_invocation(
        "inv_c1",
        Some(json!({"id": "inv_c1", "caller_name": f.requester.name, "caller_id": f.requester.id})),
    );
    registration
}

// Two prompts in one tick share the watcher's stale copy of the agent: the
// second still finds the spawning agent the first one looked up.
#[tokio::test]
async fn a_second_prompt_in_the_same_tick_also_goes_to_the_spawner() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be707";
    let stale = missed(&f, "codex", THREAD);
    let first = codex_request(THREAD, 1007);
    let second = codex_request(THREAD, 1008);
    f.core.forward_to_owner(&stale, &f.token(), &first).await;
    f.core.forward_to_owner(&stale, &f.token(), &second).await;
    assert_eq!(
        recipients(&f.approval_dms()),
        vec![f.requester.name.clone(), f.requester.name.clone()]
    );
    assert!(codex_drive::unforwarded(THREAD).is_empty());
}

// A lookup that fails may succeed later: each prompt waits instead of going
// to the owner, and goes to the owner only after its own grace period. Two
// prompts held together both get there; a later one gets a grace of its own.
#[tokio::test]
async fn a_failed_lookup_waits_and_only_then_falls_back_to_the_owner() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be708";
    let registration = missed(&f, "codex", THREAD);
    let lookup = "GET /v1/actions/spawn/invocations/inv_c1";
    f.server.set_api_error(lookup, Some((503, "unavailable")));
    let first = codex_request(THREAD, 1009);
    let second = codex_request(THREAD, 1013);
    for notice in [&first, &second] {
        f.core
            .forward_to_owner(&registration, &f.token(), notice)
            .await;
    }
    assert_eq!(recipients(&f.approval_dms()), Vec::<String>::new());
    assert_eq!(codex_drive::unforwarded(THREAD).len(), 2);
    tokio::time::sleep(crate::relay::spawn::drive::REQUESTER_LOOKUP_GRACE).await;
    for notice in [&first, &second] {
        f.core
            .forward_to_owner(&registration, &f.token(), notice)
            .await;
    }
    assert_eq!(
        recipients(&f.approval_dms()),
        vec![f.owner.name.clone(), f.owner.name.clone()]
    );
    assert!(codex_drive::unforwarded(THREAD).is_empty());
    let later = codex_request(THREAD, 1012);
    f.core
        .forward_to_owner(&registration, &f.token(), &later)
        .await;
    assert_eq!(f.approval_dms().len(), 2);
    assert_eq!(codex_drive::unforwarded(THREAD).len(), 1);
}

// A failed lookup that recovers within the grace period still reaches the
// spawning agent.
#[tokio::test]
async fn a_lookup_that_recovers_reaches_the_spawner() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be709";
    let registration = missed(&f, "codex", THREAD);
    let lookup = "GET /v1/actions/spawn/invocations/inv_c1";
    f.server.set_api_error(lookup, Some((503, "unavailable")));
    let notice = codex_request(THREAD, 1010);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert!(f.approval_dms().is_empty());
    f.server.set_api_error(lookup, None);
    tokio::time::sleep(crate::relay::spawn::drive::REQUESTER_LOOKUP_EVERY).await;
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(
        recipients(&f.approval_dms()),
        vec![f.requester.name.clone()]
    );
}

// A Claude's prompts recover a missed spawning agent the same way.
#[tokio::test]
async fn a_claudes_prompt_recovers_a_missed_spawner() {
    let f = fixture().await;
    f.set(None, None, None);
    const SESSION: &str = "a1d0c2e4-0000-4000-8000-0000000be710";
    let registration = missed(&f, "claude", SESSION);
    let notice = claude_request(SESSION, "r10");
    f.core
        .forward_request(&registration, &f.token(), &notice)
        .await;
    assert_eq!(
        recipients(&f.approval_dms()),
        vec![f.requester.name.clone()]
    );
    requests::forget(SESSION);
}

// With approvals from the spawning agent off, nothing is looked up: the
// owner asked for the prompts.
#[tokio::test]
async fn no_lookup_is_made_where_the_spawner_could_not_answer() {
    let f = fixture().await;
    f.set(None, Some(false), None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be711";
    let registration = missed(&f, "codex", THREAD);
    let notice = codex_request(THREAD, 1011);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(recipients(&f.approval_dms()), vec![f.owner.name.clone()]);
    assert!(f
        .server
        .calls("GET", "/v1/actions/spawn/invocations/inv_c1")
        .is_empty());
}

// A spawn saved without a profile (by an older core, or restored from an
// older receipt, which may have been `interactive`) never has its spawning
// agent looked up: its prompts stay the machine owner's, as before.
#[tokio::test]
async fn a_spawn_saved_without_a_profile_never_gets_a_spawner_recovered() {
    let f = fixture().await;
    f.set(None, None, None);
    const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3be712";
    let mut registration = missed(&f, "codex", THREAD);
    registration.spawn.as_mut().unwrap().approval_profile = None;
    f.core
        .store
        .update(|store| {
            store
                .registrations
                .iter_mut()
                .find(|r| r.agent_id == registration.agent_id)
                .unwrap()
                .spawn
                .as_mut()
                .unwrap()
                .approval_profile = None;
        })
        .unwrap();
    let notice = codex_request(THREAD, 1014);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(recipients(&f.approval_dms()), vec![f.owner.name.clone()]);
    assert!(f
        .server
        .calls("GET", "/v1/actions/spawn/invocations/inv_c1")
        .is_empty());
}
