//! Who spawned an agent, and for which Relay task: the parent edge of the
//! Managers task tree (Cloud's `relay_tasks` / `relay_spawns`).
//!
//! A spawn may name its caller in its input (`owner`) and the task it works
//! on (`task_id`). Both are optional, so spawns from older callers read as
//! before. Relaycast passes the input through without vouching for it, so the
//! named owner is only a claim, and one the node cannot read is ignored
//! (never a refusal: any caller may already send an `owner` of its own). The node keeps it as the spawn's
//! orchestrator, marked `verified`, only when Relaycast's own record of the
//! invocation (`report_back::requester_of`) names the same agent as its
//! requester or launcher. A claim that names another agent is replaced by
//! that vouched requester. Without any claim the requester is the
//! orchestrator, so callers that predate `owner` still get a parent edge.
//! A claim stays unverified only while Relaycast has not named anyone.
//!
//! The orchestrator is provenance for the task tree only. It never grants
//! owner input, approvals or release: those keep using `SpawnOrigin::owner`
//! and the vouched `requester`/`launcher`.
//!
//! On the wire (spawn input and answer) the owner is snake_case at the top,
//! like the rest of the spawn's fields, and its `agent_ref` keeps the
//! work-groups shape: `{ "session": { "source", "sessionId" },
//! "registrationRef", "relayAddress" }`.

use super::report_back::RequestedBy;
use crate::relay::store::{
    AgentRef, Registration, SessionRef, SpawnOrchestrator, SpawnOrigin, SpawnRequester,
};
use serde_json::{json, Map, Value};

/// This node reads a spawn's `owner` and `task_id`, keeps them with the
/// agent and answers with them. An older node ignores both, so a caller that
/// needs them echoed must find this marker. It grants nothing.
pub const OWNER_CAPABILITY: &str = "relay:spawn-owner:v1";

fn plain(value: &str, max: usize, extra: &[u8]) -> bool {
    (1..=max).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

fn valid_name(name: &str) -> bool {
    plain(name, 128, b"._-") && name.as_bytes()[0].is_ascii_alphanumeric()
}

fn valid_agent_id(id: &str) -> bool {
    plain(id, 128, b"_-")
}

/// A string field: absent, `null` or empty is `None`; anything else must
/// be a string that `valid` accepts.
fn text(value: &Value, valid: impl Fn(&str) -> bool) -> Result<Option<String>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text.is_empty() => Ok(None),
        Value::String(text) if valid(text) => Ok(Some(text.clone())),
        _ => Err(()),
    }
}

/// The first of `keys` present (and not `null`) in `object`.
fn either<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> &'a Value {
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find(|value| !value.is_null())
        .unwrap_or(&Value::Null)
}

fn agent_ref(value: &Value) -> Result<Option<AgentRef>, ()> {
    let object = match value {
        Value::Null => return Ok(None),
        Value::Object(object) => object,
        _ => return Err(()),
    };
    let session = match either(object, &["session"]) {
        Value::Null => None,
        Value::Object(session) => {
            let source = text(either(session, &["source"]), |s| plain(s, 64, b"._-"))?;
            let id = text(either(session, &["sessionId", "session_id"]), |s| {
                plain(s, 256, b"._-:")
            })?;
            match (source, id) {
                (Some(source), Some(session_id)) => Some(SessionRef { source, session_id }),
                (None, None) => None,
                _ => return Err(()),
            }
        }
        _ => return Err(()),
    };
    let reference = AgentRef {
        session,
        registration_ref: text(
            either(object, &["registrationRef", "registration_ref"]),
            |s| plain(s, 256, b"._-:/@"),
        )?,
        relay_address: text(either(object, &["relayAddress", "relay_address"]), |s| {
            plain(s, 256, b"._-@")
        })?,
    };
    Ok((reference != AgentRef::default()).then_some(reference))
}

/// The `owner` a spawn's input claims, never `verified`. Absent, `null`, or
/// a value that does not read as an agent (another shape, a malformed field)
/// is no claim: the spawn goes on as before, never refused for it, as any
/// caller may already put an `owner` of its own in the input. The spawn's
/// answer echoes the owner that was kept.
pub fn claimed_owner(input: &Value) -> Option<SpawnOrchestrator> {
    let Value::Object(object) = &input["owner"] else {
        return None;
    };
    let read = || -> Result<SpawnOrchestrator, ()> {
        Ok(SpawnOrchestrator {
            name: text(either(object, &["name", "agent_name"]), valid_name)?,
            agent_id: text(
                either(object, &["agent_id", "agentID", "agentId"]),
                valid_agent_id,
            )?,
            agent_ref: agent_ref(either(object, &["agent_ref", "agentRef"]))?,
            // What the caller says of itself is never taken as vouched for.
            verified: false,
        })
    };
    read()
        .ok()
        .filter(|owner| *owner != SpawnOrchestrator::default())
}

/// The `task_id` a spawn's input names. Absent, `null`, empty or anything
/// `valid_task_id` refuses is none, never a refusal of the spawn; the
/// answer echoes the task that was kept.
pub fn task_id(input: &Value) -> Option<String> {
    text(&input["task_id"], valid_task_id).ok().flatten()
}

/// Whether `id` is a task id a spawn keeps: up to 128 letters, digits, `.`,
/// `_`, `:` or `-`.
pub fn valid_task_id(id: &str) -> bool {
    plain(id, 128, b"._-:")
}

/// Whether `claim` names `vouched`: by immutable id when it gives one
/// (a name can be taken again), else by name.
fn names(claim: &SpawnOrchestrator, vouched: &SpawnRequester) -> bool {
    match &claim.agent_id {
        Some(id) => *id == vouched.agent_id,
        None => claim.name.as_deref() == Some(vouched.name.as_str()),
    }
}

fn vouched(identity: &SpawnRequester, agent_ref: Option<AgentRef>) -> SpawnOrchestrator {
    SpawnOrchestrator {
        name: Some(identity.name.clone()),
        agent_id: Some(identity.agent_id.clone()),
        agent_ref,
        verified: true,
    }
}

/// The orchestrator a spawn records, from its claimed `owner` and who
/// Relaycast recorded asking for it (see the module notes).
pub fn stamp(
    claim: Option<&SpawnOrchestrator>,
    asked: Option<&RequestedBy>,
) -> Option<SpawnOrchestrator> {
    let Some(asked) = asked else {
        return claim.cloned().map(|claim| SpawnOrchestrator {
            verified: false,
            ..claim
        });
    };
    let matched = claim.and_then(|claim| {
        std::iter::once(&asked.requester)
            .chain(asked.launcher.iter())
            .find(|identity| names(claim, identity))
            .map(|identity| vouched(identity, claim.agent_ref.clone()))
    });
    Some(matched.unwrap_or_else(|| vouched(&asked.requester, None)))
}

/// The orchestrator a local session is, when it spawns through this
/// computer's native spawn controls: its registration, which this core
/// authenticated, with its harness session and direct address.
pub fn of_session(registration: &Registration, machine_prefix: &str) -> SpawnOrchestrator {
    SpawnOrchestrator {
        name: Some(registration.name.clone()),
        agent_id: Some(registration.agent_id.clone()),
        agent_ref: Some(AgentRef {
            session: Some(SessionRef {
                source: registration.target.kind.as_str().to_string(),
                session_id: registration.target.id.clone(),
            }),
            registration_ref: Some(registration.agent_id.clone()),
            relay_address: Some(registration.direct_address(machine_prefix)),
        }),
        verified: false,
    }
}

/// `orchestrator` as a spawn's input or answer carries it.
pub fn wire(orchestrator: &SpawnOrchestrator) -> Value {
    let mut owner = json!({});
    if let Some(name) = &orchestrator.name {
        owner["name"] = json!(name);
    }
    if let Some(agent_id) = &orchestrator.agent_id {
        owner["agent_id"] = json!(agent_id);
    }
    if let Some(agent_ref) = &orchestrator.agent_ref {
        owner["agent_ref"] = serde_json::to_value(agent_ref).unwrap_or(Value::Null);
    }
    if orchestrator.verified {
        owner["verified"] = json!(true);
    }
    owner
}

/// `output` with the spawn's `owner` and `task_id`, when it has them, so
/// Cloud and Control can record the spawn's parent and task.
pub fn with_provenance(mut output: Value, spawn: &SpawnOrigin) -> Value {
    if let Some(orchestrator) = &spawn.orchestrator {
        output["owner"] = wire(orchestrator);
    }
    if let Some(task_id) = &spawn.task_id {
        output["task_id"] = json!(task_id);
    }
    output
}

/// The `owner` and `task_id` a saved answer reported (`with_provenance`),
/// kept with an origin restored from it. Read back as this node wrote them,
/// `verified` included; an unreadable value is dropped.
pub fn of_output(output: &Value) -> (Option<SpawnOrchestrator>, Option<String>) {
    let orchestrator = claimed_owner(output).map(|owner| SpawnOrchestrator {
        verified: output["owner"]["verified"] == true,
        ..owner
    });
    (orchestrator, task_id(output))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requester(name: &str, id: &str) -> SpawnRequester {
        SpawnRequester {
            name: name.into(),
            agent_id: id.into(),
        }
    }

    fn asked(requester_: SpawnRequester, launcher: Option<SpawnRequester>) -> RequestedBy {
        RequestedBy {
            requester: requester_,
            launcher,
        }
    }

    fn full_input() -> Value {
        json!({"owner": {
            "name": "lead",
            "agent_id": "agent_lead",
            "agent_ref": {
                "session": {"source": "codex", "sessionId": "019b-thread"},
                "registrationRef": "agent_lead",
                "relayAddress": "lead@desk-agent_lead"
            },
            "verified": true
        }, "task_id": "00000000-0000-4000-8000-000000000001"})
    }

    #[test]
    fn an_omitted_owner_and_task_read_as_none() {
        for input in [
            json!({}),
            json!({"owner": null, "task_id": null}),
            json!({"task_id": ""}),
        ] {
            assert_eq!(claimed_owner(&input), None);
            assert_eq!(task_id(&input), None);
        }
    }

    #[test]
    fn a_claimed_owner_reads_every_field_but_is_never_verified_by_its_own_word() {
        let owner = claimed_owner(&full_input()).unwrap();
        assert_eq!(owner.name.as_deref(), Some("lead"));
        assert_eq!(owner.agent_id.as_deref(), Some("agent_lead"));
        assert!(!owner.verified, "the input's verified flag is ignored");
        let reference = owner.agent_ref.unwrap();
        assert_eq!(
            reference.session,
            Some(SessionRef {
                source: "codex".into(),
                session_id: "019b-thread".into()
            })
        );
        assert_eq!(reference.registration_ref.as_deref(), Some("agent_lead"));
        assert_eq!(
            reference.relay_address.as_deref(),
            Some("lead@desk-agent_lead")
        );
        assert_eq!(
            task_id(&full_input()).as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
    }

    #[test]
    fn camel_and_snake_case_agent_refs_and_cloud_s_agent_name_read_alike() {
        let snake = json!({"owner": {"agent_name": "lead", "agent_ref": {
            "session": {"source": "claude-terminal", "session_id": "s1"},
            "registration_ref": "r1", "relay_address": "lead@desk"}}});
        let camel = json!({"owner": {"name": "lead", "agentRef": {
            "session": {"source": "claude-terminal", "sessionId": "s1"},
            "registrationRef": "r1", "relayAddress": "lead@desk"}}});
        assert_eq!(claimed_owner(&snake), claimed_owner(&camel));
        assert!(claimed_owner(&snake).is_some());
    }

    #[test]
    fn malformed_or_other_shaped_owners_and_task_ids_are_ignored_not_refused() {
        for owner in [
            json!("lead"),
            json!({}),
            // A person's owner, as Cloud names one: not an agent claim.
            json!({"userID": "user_1", "workspaceID": "ws_1"}),
            json!({"name": "lead with spaces"}),
            json!({"name": "lead", "agent_id": 7}),
            json!({"agent_ref": {"session": {"source": "codex"}}}),
            json!({"agent_ref": "lead@desk"}),
            json!({"agent_ref": {"relayAddress": "lead desk"}}),
        ] {
            assert_eq!(claimed_owner(&json!({"owner": owner})), None, "{owner}");
        }
        for id in [
            json!(7),
            json!("has space"),
            json!("x".repeat(129)),
            json!({"id": "t"}),
        ] {
            assert_eq!(task_id(&json!({"task_id": id})), None, "{id}");
        }
    }

    #[test]
    fn a_claim_matching_the_vouched_requester_or_launcher_is_verified_with_its_ref() {
        let claim = claimed_owner(&full_input()).unwrap();
        let by_requester = asked(requester("lead", "agent_lead"), None);
        let stamped = stamp(Some(&claim), Some(&by_requester)).unwrap();
        assert!(stamped.verified);
        assert_eq!(stamped.agent_ref, claim.agent_ref);
        // Cloud's launcher invoked it for a person's chat: the launcher is
        // still a vouched identity the caller may name itself as.
        let by_launcher = asked(
            requester("person-chat", "agent_person"),
            Some(requester("lead", "agent_lead")),
        );
        let stamped = stamp(Some(&claim), Some(&by_launcher)).unwrap();
        assert!(stamped.verified);
        assert_eq!(stamped.agent_id.as_deref(), Some("agent_lead"));
    }

    #[test]
    fn a_claim_by_name_alone_takes_the_vouched_id() {
        let claim = SpawnOrchestrator {
            name: Some("lead".into()),
            ..SpawnOrchestrator::default()
        };
        let stamped = stamp(
            Some(&claim),
            Some(&asked(requester("lead", "agent_lead"), None)),
        );
        assert_eq!(
            stamped,
            Some(SpawnOrchestrator {
                name: Some("lead".into()),
                agent_id: Some("agent_lead".into()),
                agent_ref: None,
                verified: true,
            })
        );
    }

    #[test]
    fn a_claim_naming_someone_else_is_replaced_by_the_vouched_requester() {
        // Same name, other immutable id: a name taken again is not the agent.
        let mut claim = claimed_owner(&full_input()).unwrap();
        claim.agent_id = Some("agent_impostor".into());
        let stamped = stamp(
            Some(&claim),
            Some(&asked(requester("lead", "agent_lead"), None)),
        )
        .unwrap();
        assert_eq!(stamped.agent_id.as_deref(), Some("agent_lead"));
        assert!(stamped.verified);
        assert_eq!(stamped.agent_ref, None, "the impostor's ref is not kept");
    }

    #[test]
    fn without_a_claim_the_requester_is_the_orchestrator_and_without_either_none() {
        let stamped = stamp(None, Some(&asked(requester("lead", "agent_lead"), None))).unwrap();
        assert_eq!(stamped.name.as_deref(), Some("lead"));
        assert!(stamped.verified);
        assert_eq!(stamp(None, None), None);
    }

    #[test]
    fn a_claim_relaycast_has_not_vouched_for_stays_unverified() {
        let claim = claimed_owner(&full_input()).unwrap();
        let stamped = stamp(Some(&claim), None).unwrap();
        assert!(!stamped.verified);
        assert_eq!(stamped.agent_id.as_deref(), Some("agent_lead"));
    }

    #[test]
    fn the_wire_form_round_trips_through_an_answer() {
        let claim = claimed_owner(&full_input()).unwrap();
        let stamped = stamp(
            Some(&claim),
            Some(&asked(requester("lead", "agent_lead"), None)),
        )
        .unwrap();
        let output = json!({"owner": wire(&stamped), "task_id": "task-1"});
        assert_eq!(output["owner"]["verified"], true);
        assert_eq!(
            output["owner"]["agent_ref"]["session"]["sessionId"],
            "019b-thread"
        );
        assert_eq!(of_output(&output), (Some(stamped), Some("task-1".into())));
        assert_eq!(of_output(&json!({"spawned": true})), (None, None));
    }
}
