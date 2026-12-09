//! Where a spawned session's permission prompts go. An approvable prompt
//! goes to the agent that spawned the session only, never also to the
//! machine owner. The owner gets one only when the owner asked for it
//! (`interactive`, or approvals from the spawning agent turned off) or when
//! no one else could answer it and it would expire as a silent denial (no
//! known spawning agent, or one that is gone).

use super::leader_approvals::{codex_request, fixture};
use super::*;
use crate::relay::codex::app_server::drive as codex_drive;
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
    let mut registration = f.spawned("codex", THREAD);
    registration.spawn.as_mut().unwrap().requester = None;
    f.core
        .store
        .update(|store| {
            let saved = store
                .registrations
                .iter_mut()
                .find(|r| r.agent_id == registration.agent_id)
                .unwrap();
            saved.spawn.as_mut().unwrap().requester = None;
        })
        .unwrap();
    f.server.set_invocation(
        "inv_c1",
        Some(json!({"id": "inv_c1", "caller_name": f.requester.name, "caller_id": f.requester.id})),
    );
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
    let mut registration = f.spawned("codex", THREAD);
    registration.spawn.as_mut().unwrap().requester = None;
    let notice = codex_request(THREAD, 1006);
    f.core
        .forward_to_owner(&registration, &f.token(), &notice)
        .await;
    assert_eq!(recipients(&f.approval_dms()), vec![f.owner.name.clone()]);
}
