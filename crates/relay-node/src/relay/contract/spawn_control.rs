//! Narrow native spawn controls; credentials and arbitrary HTTP are never part of this contract.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

// No caller credential is part of these parameters: a service caller is
// the one its bridge connection authenticated as (`SpawnCallers::connection`),
// and a params object carrying `caller_secret` is refused before it is read.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnInvokeParams {
    /// The session registration that calls, on a connection that has not
    /// authenticated as a service caller: the session path, unchanged. A
    /// connection bound to a service caller acts as that caller and must
    /// not send it (`legacy_credential_refused`); a call without it on an
    /// unbound connection is refused `caller_unbound`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_name: Option<String>,
    pub node_id: String,
    pub node_name: String,
    pub name: String,
    pub harness: String,
    pub task: String,
    pub directory: String,
    pub idempotency_key: String,
    /// The login the agent runs under: one of the target's `accounts` for
    /// this harness, by its `path` (a bare folder name under the node's
    /// home, such as `.claude-work`), or an absolute folder path. The node
    /// cannot tell where a spawn came from, so it takes an absolute path from
    /// any caller, but only for a folder it watches and its owner shares,
    /// like a name. Anything else is refused. Omitted, the harness's default
    /// login, as before. The node refuses a folder its owner has not shared
    /// (`spawn_account_refused`); the target must list it, so an older node
    /// that would ignore it is never asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The Relay task the agent works on (`relay_tasks.id`): up to 128
    /// letters, digits, `.`, `_`, `:` or `-`. Sent on with the spawn, kept
    /// with the agent and echoed in its answer, for the task tree. A
    /// session caller's own identity is sent as the spawn's `owner` with
    /// it; neither is ever read from these parameters. Omitted, no task.
    /// Service callers' strict spawns cannot carry it yet and are refused
    /// (`invalid_params`) when it is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnInvocationParams {
    /// The session registration that calls, on a connection that has not
    /// authenticated as a service caller: the session path, unchanged. A
    /// connection bound to a service caller acts as that caller and must
    /// not send it (`legacy_credential_refused`); a call without it on an
    /// unbound connection is refused `caller_unbound`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_name: Option<String>,
    pub action: SpawnControlAction,
    pub invocation_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SpawnControlAction {
    Spawn,
    Release,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnReleaseParams {
    /// The session registration that calls, on a connection that has not
    /// authenticated as a service caller: the session path, unchanged. A
    /// connection bound to a service caller acts as that caller and must
    /// not send it (`legacy_credential_refused`); a call without it on an
    /// unbound connection is refused `caller_unbound`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_name: Option<String>,
    pub node_id: String,
    pub node_name: String,
    pub name: String,
    pub expected_agent_id: String,
    pub idempotency_key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct SpawnTargets {
    pub targets: Vec<SpawnControlTarget>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct SpawnControlTarget {
    pub id: String,
    pub name: String,
    pub live: bool,
    pub handlers_live: bool,
    pub stale: bool,
    /// The target's `spawn:<harness>` capabilities, and
    /// `relay:spawn-account:v1` when it reads a spawn's `account`.
    pub capabilities: Vec<String>,
    pub active_agents: u64,
    pub reserved_agents: u64,
    pub max_agents: u64,
    /// The logins a spawn on this target may choose (`SpawnInvokeParams::account`):
    /// the config folders its owner shares, per harness, the default
    /// first. Empty for a node that offers no choice, an older node
    /// included.
    #[serde(default)]
    pub accounts: Vec<SpawnControlAccount>,
}

/// One login a spawn may run under: a Claude config folder
/// (`CLAUDE_CONFIG_DIR`) or a Codex home (`CODEX_HOME`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
pub struct SpawnControlAccount {
    /// The harness it is a login of (`claude`, `codex`).
    pub harness: String,
    /// The folder's bare name under the node's home (`.claude-work`,
    /// `.claude` for the default), never a path with the home in it: the
    /// value of `SpawnInvokeParams::account`.
    pub path: String,
    /// What a picker shows: the same bare name.
    pub label: String,
    /// The harness's default login, which a spawn without `account` uses.
    pub default: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
pub struct SpawnControlInvocation {
    pub id: String,
    /// Set only from this core's same-workspace registration for this exact spawn invocation.
    pub agent_id: Option<String>,
    pub status: String,
    pub node_id: Option<String>,
    pub name: Option<String>,
    pub spawned: bool,
    pub ready: bool,
    /// True only when the provider reported the agent released: its output's
    /// `released` is exactly the JSON boolean `true`; it is never inferred
    /// from `status`. Added within bridge version 2, so older cores did not
    /// send it: a missing, `null` or non-boolean value reads as false. It is
    /// always written.
    #[serde(default, deserialize_with = "only_true")]
    #[schemars(extend("x-fallback" = false))]
    pub released: bool,
    pub task_unconfirmed: bool,
    /// A bounded machine code, never provider error text or arbitrary output.
    pub error_code: Option<String>,
}

/// Reads a proof flag: only a literal `true` is `true`; anything else,
/// `null` or a value of another type included, is `false`.
fn only_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(serde_json::Value::deserialize(deserializer)? == serde_json::Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parameters carry no credential: `caller_secret` is an unknown
    /// field, and `caller_name` is optional (a bound connection omits it).
    #[test]
    fn no_spawn_params_accept_a_caller_secret() {
        use serde_json::json;
        let status: SpawnInvocationParams =
            serde_json::from_value(json!({"action": "spawn", "invocation_id": "i"})).unwrap();
        assert_eq!(status.caller_name, None);
        assert!(serde_json::to_value(&status)
            .unwrap()
            .get("caller_name")
            .is_none());
        let session: SpawnInvocationParams = serde_json::from_value(
            json!({"caller_name": "lead", "action": "spawn", "invocation_id": "i"}),
        )
        .unwrap();
        assert_eq!(session.caller_name.as_deref(), Some("lead"));
        for value in [
            json!({"caller_secret": "s", "action": "spawn", "invocation_id": "i"}),
            json!({"caller_name": "lead", "caller_secret": "s", "action": "spawn", "invocation_id": "i"}),
        ] {
            assert!(serde_json::from_value::<SpawnInvocationParams>(value).is_err());
        }
    }

    fn invocation(released: Option<serde_json::Value>) -> SpawnControlInvocation {
        let mut value = serde_json::json!({
            "id": "inv_1", "agent_id": null, "status": "completed", "node_id": "n",
            "name": "worker_1", "spawned": false, "ready": false,
            "task_unconfirmed": false, "error_code": null
        });
        if let Some(released) = released {
            value["released"] = released;
        }
        serde_json::from_value(value).unwrap()
    }

    /// `released` is additive within bridge version 2: a reply from an older
    /// core omits it, and only a literal `true` is proof of a release.
    #[test]
    fn released_reads_as_false_unless_it_is_literally_true() {
        use serde_json::json;
        for (released, expected) in [
            (None, false),
            (Some(json!(null)), false),
            (Some(json!(false)), false),
            (Some(json!(true)), true),
            (Some(json!("true")), false),
            (Some(json!(1)), false),
            (Some(json!({"ok": true})), false),
        ] {
            let read = invocation(released.clone());
            assert_eq!(read.released, expected, "{released:?}");
            let written = serde_json::to_value(&read).unwrap();
            assert_eq!(written["released"], json!(expected), "{released:?}");
            let text = serde_json::to_string(&read).unwrap();
            assert!(text.contains(&format!("\"released\":{expected}")), "{text}");
        }
    }

    /// A client reads each spawn method's reply the same way: an older
    /// core's reply without `released` still reads.
    #[test]
    fn every_spawn_reply_reads_released_from_an_older_or_newer_core() {
        use crate::relay::contract::{method, reader};
        use serde_json::json;
        let replies = [
            // spawn.invoke: dispatched, not yet ready.
            json!({"id": "inv_1", "status": "dispatched", "node_id": "n", "name": "worker_1",
                   "spawned": true, "ready": false, "task_unconfirmed": false}),
            // spawn.status: the spawned agent is ready.
            json!({"id": "inv_1", "agent_id": "a_1", "status": "completed", "node_id": "n",
                   "name": "worker_1", "spawned": true, "ready": true,
                   "task_unconfirmed": false, "error_code": null}),
            // spawn.release: completed.
            json!({"id": "inv_2", "status": "completed", "node_id": "n", "name": "worker_1",
                   "spawned": false, "ready": false, "task_unconfirmed": false}),
        ];
        for reply in replies {
            for (released, expected) in [
                (None, false),
                (Some(json!(null)), false),
                (Some(json!(false)), false),
                (Some(json!(true)), true),
                (Some(json!("true")), false),
                (Some(json!(1)), false),
            ] {
                let mut reply = reply.clone();
                if let Some(released) = released.clone() {
                    reply["released"] = released;
                }
                let invoke = reader::result::<method::SpawnInvoke>(reply.clone()).unwrap();
                let status = reader::result::<method::SpawnInvocation>(reply.clone()).unwrap();
                let release = reader::result::<method::SpawnRelease>(reply.clone()).unwrap();
                for read in [invoke, status, release] {
                    assert_eq!(read.released, expected, "{reply}");
                    assert_eq!(
                        serde_json::to_value(&read).unwrap()["released"],
                        json!(expected)
                    );
                }
            }
        }
    }
}
