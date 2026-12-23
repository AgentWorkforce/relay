use super::*;

fn registered() -> Registration {
    serde_json::from_value(json!({"name":"test-caller","agentID":"agent_caller","target":{"kind":"codex","id":"thread-test"},"title":"Test","baseURL":"https://cast.example","registeredAt":"2026-10-15T00:00:00Z","workspaceKey":"test-workspace-secret"})).unwrap()
}
fn selected_workspace() -> Workspace {
    Workspace {
        key: Secret::new("test-workspace-secret"),
        base_url: "https://cast.example".into(),
        workspace_id: None,
        source: Default::default(),
        control_url: None,
        gate_url: None,
    }
}
#[test]
fn only_an_active_exact_workspace_registration_can_act() {
    let mut store = Store::default();
    store.registrations.push(registered());
    let workspace = selected_workspace();
    assert!(caller_token(&store, &workspace, "test-caller").is_err());
    store
        .tokens
        .insert("test-caller".into(), Secret::new("test-agent-secret"));
    assert_eq!(
        caller_token(&store, &workspace, "test-caller").unwrap(),
        Secret::new("test-agent-secret")
    );
    assert!(caller_token(&store, &workspace, "other-caller").is_err());
    let wrong_key = Workspace {
        key: Secret::new("other-secret"),
        ..workspace.clone()
    };
    assert!(caller_token(&store, &wrong_key, "test-caller").is_err());
    let wrong_origin = Workspace {
        base_url: "https://other.example".into(),
        ..workspace.clone()
    };
    assert!(caller_token(&store, &wrong_origin, "test-caller").is_err());
    store.registrations[0].archived_at = Some("2026-10-15T01:00:00Z".into());
    assert!(caller_token(&store, &workspace, "test-caller").is_err());
}
#[test]
fn path_and_idempotency_inputs_refuse_injection_and_weak_keys() {
    for bad in [
        "",
        "../spawn",
        "name?token=secret",
        "grok:other",
        "white space",
        "a\r\nb",
    ] {
        assert!(segment(bad).is_err());
    }
    assert!(key("short").is_err());
    assert!(key("spawn-test-20261015-0001").is_ok());
    assert!(
        serde_json::from_value::<SpawnInvokeParams>(json!({"url":"https://attacker.example"}))
            .is_err()
    );
    assert!(serde_json::from_value::<SpawnInvocationParams>(
        json!({"caller_name":"test-caller","action":"other","invocation_id":"i1"})
    )
    .is_err());
}
#[test]
fn receipt_exposes_only_typed_safe_fields() {
    let data = json!({"id":"invocation_1","status":"completed","dispatched_node_id":"node_1","token":"never-return-token","input":{"task":"private task"},"output":{"name":"test-agent","spawned":true,"ready":true,"token":"nested-secret","config":{"api_key":"nested-key"}},"error":"raw secret string"});
    let result = serde_json::to_value(receipt(&data).unwrap()).unwrap();
    let encoded = result.to_string();
    for secret in [
        "never-return-token",
        "private task",
        "nested-secret",
        "nested-key",
        "raw secret string",
    ] {
        assert!(!encoded.contains(secret));
    }
    assert_eq!(result["name"], "test-agent");
    assert_eq!(result["error_code"], Value::Null);
    assert!(receipt(&json!({"id":"../leak","status":"completed"})).is_err());
    assert!(receipt(&json!({"id":"i1","status":"anything"})).is_err());
}
#[test]
fn target_projection_drops_delivery_credentials_and_fails_closed_on_bad_counts() {
    let data = json!({"id":"node_1","name":"test-desktop","live":true,"handlers_live":true,"active_agents":0,"reserved_agents":"unknown","max_agents":12,"capabilities":["spawn:codex","arbitrary",{"name":"spawn:claude"}],"delivery":{"token":"do-not-return"}});
    let result = target(&data).unwrap();
    assert!(result.stale);
    assert_eq!(result.capabilities, ["spawn:codex", "spawn:claude"]);
    assert!(!serde_json::to_string(&result)
        .unwrap()
        .contains("do-not-return"));
}

#[test]
fn a_target_lists_the_logins_each_spawn_capability_advertises_by_name() {
    let data = json!({"id":"node_1","name":"test-desktop","live":true,"handlers_live":true,
    "active_agents":0,"reserved_agents":0,"max_agents":4,
    "capabilities":[
        {"name":"spawn:claude","metadata":{"configured":{"accounts":[
            {"path":".claude","label":".claude","default":true},
            {"path":".claude-work","label":".claude-work","default":false},
            {"path":"relative/.claude-x","label":"relative"},
            {"path":"/Users/me/.claude-abs","label":".claude-abs"},
            {"path":"..","label":"up"},
            {"path":".claude-nolabel"},
            "not-an-object"
        ]}}},
        {"name":"spawn:codex","metadata":{"configured":{"accounts":[
            {"path":".codex-2","label":".codex-2"}
        ]}}},
        {"name":"relay:spawn-account:v1","kind":"capacity"},
        {"name":"release","metadata":{"configured":{"accounts":[
            {"path":".never","label":"never"}
        ]}}},
        "spawn:grok"
    ]});
    let listed = target(&data).unwrap();
    let account = |harness: &str, path: &str, default: bool| SpawnControlAccount {
        harness: harness.into(),
        path: path.into(),
        label: path.into(),
        default,
    };
    // The account marker is kept, so a caller can check for it.
    assert_eq!(
        listed.capabilities,
        [
            "spawn:claude",
            "spawn:codex",
            "relay:spawn-account:v1",
            "spawn:grok"
        ]
    );
    // Only bare names: a path, which would carry a home folder, is not read.
    assert_eq!(
        listed.accounts,
        [
            account("claude", ".claude", true),
            account("claude", ".claude-work", false),
            account("codex", ".codex-2", false),
        ]
    );
    // An older node lists none, and its target still reads.
    let older = json!({"id":"node_2","name":"older","live":true,"handlers_live":true,
        "active_agents":0,"max_agents":4,"capabilities":["spawn:claude"]});
    assert!(target(&older).unwrap().accounts.is_empty());
}

#[test]
fn an_account_refusal_crosses_the_bridge_as_its_code() {
    let data = json!({"id":"i1","status":"failed",
        "error":"spawn_account_refused: .claude-x is not a Claude login folder Agent Relay watches on this computer"});
    assert_eq!(
        receipt(&data).unwrap().error_code.as_deref(),
        Some("spawn_account_refused")
    );
}

#[test]
fn spawn_invoke_params_take_an_optional_account() {
    let base = json!({"node_id":"n","node_name":"desk","name":"w1","harness":"claude",
        "task":"go","directory":"/tmp","idempotency_key":"spawn-test-20261015-0001"});
    let plain: SpawnInvokeParams = serde_json::from_value(base.clone()).unwrap();
    assert_eq!(plain.account, None);
    assert!(serde_json::to_value(&plain)
        .unwrap()
        .get("account")
        .is_none());
    for name in [".claude-work", "/Users/me/.claude-work"] {
        let mut chosen = base.clone();
        chosen["account"] = json!(name);
        let chosen: SpawnInvokeParams = serde_json::from_value(chosen).unwrap();
        assert_eq!(chosen.account.as_deref(), Some(name));
    }
}

#[test]
fn release_replay_keeps_immutable_identity_after_the_local_agent_is_removed() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = selected_workspace();
    let params = SpawnReleaseParams {
        caller_name: Some("test-caller".into()),
        node_id: "node_1".into(),
        node_name: "test-desktop".into(),
        name: "test-agent".into(),
        expected_agent_id: "agent_1".into(),
        idempotency_key: "release-test-20261015-0001".into(),
    };
    assert!(claims::release(
        folder.path(),
        &workspace,
        "caller_id",
        &params,
        false,
        claims::Ownership::Unrestricted,
    )
    .is_err());
    claims::release(
        folder.path(),
        &workspace,
        "caller_id",
        &params,
        true,
        claims::Ownership::Unrestricted,
    )
    .unwrap();
    let legacy_path = std::fs::read_dir(folder.path().join("spawn-control-releases"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(
        legacy_path,
        serde_json::to_vec(&json!([
            params.node_id,
            params.node_name,
            params.name,
            params.expected_agent_id
        ]))
        .unwrap(),
    )
    .unwrap();
    // A claim created without ownership verification cannot become an
    // owns-only release merely because the caller's policy changed later.
    // This also preserves the on-disk shape written before ownership proof.
    assert!(claims::release(
        folder.path(),
        &workspace,
        "caller_id",
        &params,
        false,
        claims::Ownership::ClaimOnly,
    )
    .is_err());
    let owned = tempfile::tempdir().unwrap();
    claims::release(
        owned.path(),
        &workspace,
        "caller_id",
        &params,
        true,
        claims::Ownership::Verified,
    )
    .unwrap();
    claims::release(
        owned.path(),
        &workspace,
        "caller_id",
        &params,
        false,
        claims::Ownership::ClaimOnly,
    )
    .unwrap();
    claims::release(
        folder.path(),
        &workspace,
        "caller_id",
        &params,
        false,
        claims::Ownership::Unrestricted,
    )
    .unwrap();
    let replacement = SpawnReleaseParams {
        expected_agent_id: "agent_2".into(),
        ..params.clone()
    };
    assert!(claims::release(
        folder.path(),
        &workspace,
        "caller_id",
        &replacement,
        true,
        claims::Ownership::Unrestricted,
    )
    .is_err());
    assert!(claims::release(
        folder.path(),
        &workspace,
        "other_caller",
        &params,
        false,
        claims::Ownership::Unrestricted,
    )
    .is_err());
    let other_workspace = Workspace {
        key: Secret::new("other-secret"),
        ..workspace
    };
    assert!(claims::release(
        folder.path(),
        &other_workspace,
        "caller_id",
        &params,
        false,
        claims::Ownership::Unrestricted,
    )
    .is_err());
    for entry in std::fs::read_dir(folder.path().join("spawn-control-releases")).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        assert!(!text.contains("test-workspace-secret"));
        assert!(!text.contains("test-agent-secret"));
    }
}

#[tokio::test]
async fn targets_uses_only_the_fixed_sdk_route_and_projects_away_credentials() {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        let mut request = [0; 4096];
        let count = stream.read(&mut request).unwrap();
        let request = String::from_utf8_lossy(&request[..count]);
        assert!(request.starts_with("GET /v1/nodes?status=online&limit=100 "));
        let body = json!({"ok":true,"data":[{"id":"node_1","name":"test-desktop","live":true,"handlers_live":true,"active_agents":0,"max_agents":12,"capabilities":["spawn:codex"],"token":"remote-secret"}]}).to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let http = sdk_gaps::http(&base, &Secret::new("local-test-credential")).unwrap();
    let result = targets(KeyKind::Workspace, &http).await.unwrap();
    assert_eq!(result.targets.len(), 1);
    assert!(!serde_json::to_string(&result)
        .unwrap()
        .contains("remote-secret"));
    worker.join().unwrap();
}

#[test]
fn immutable_agent_identity_comes_only_from_one_exact_local_spawn_invocation() {
    let workspace = selected_workspace();
    let mut registration = registered();
    registration.spawn = Some(serde_json::from_value(json!({"nodeID":"node_local","nodeName":"test-desktop","invocationID":"invocation_1","harness":"claude"})).unwrap());
    let mut store = Store::default();
    store.registrations.push(registration.clone());
    // An upstream field that looks like an ID is never trusted or returned.
    let data = json!({"id":"invocation_1","status":"running","agent_id":"untrusted_remote_id","output":{"agent_id":"nested_untrusted_id"}});
    let projected = receipt(&data).unwrap();
    assert!(projected.agent_id.is_none());
    let bound = local_spawn_identity(projected, &store, &workspace).unwrap();
    assert_eq!(bound.agent_id.as_deref(), Some("agent_caller"));
    assert_eq!(bound.name.as_deref(), Some("test-caller"));
    assert_eq!(bound.node_id.as_deref(), Some("node_local"));
    let other_invocation = receipt(&json!({"id":"invocation_other","status":"running"})).unwrap();
    assert!(local_spawn_identity(other_invocation, &store, &workspace)
        .unwrap()
        .agent_id
        .is_none());
    let other_workspace = Workspace {
        key: Secret::new("another-workspace"),
        ..workspace.clone()
    };
    assert!(
        local_spawn_identity(receipt(&data).unwrap(), &store, &other_workspace)
            .unwrap()
            .agent_id
            .is_none()
    );
    // A worker that crashed or ended keeps its exact identity until it is
    // released: release needs the agent id status reports.
    store.registrations[0].archived_at = Some("2026-10-15T01:00:00Z".into());
    store.registrations[0].missing_since = Some("2026-10-15T01:00:00Z".into());
    assert_eq!(
        local_spawn_identity(receipt(&data).unwrap(), &store, &workspace)
            .unwrap()
            .agent_id
            .as_deref(),
        Some("agent_caller")
    );
    store.registrations[0].archived_at = None;
    store.registrations[0].missing_since = None;
    store.registrations.push(registration);
    assert!(local_spawn_identity(receipt(&data).unwrap(), &store, &workspace).is_err());
}

#[test]
fn legacy_reason_suffixes_and_structured_errors_return_only_allowlisted_codes() {
    let first = json!({"id":"inv_failed","status":"failed","error":"spawn_failed: provider detail carrying secret-do-not-return"});
    let result = receipt(&first).unwrap();
    assert_eq!(result.error_code.as_deref(), Some("spawn_failed"));
    assert!(!serde_json::to_string(&result)
        .unwrap()
        .contains("secret-do-not-return"));
    let structured = json!({"id":"inv_failed","status":"failed","error":"unrecognized provider reason","error_details":{"code":"spawn_harness_unavailable","message":"provider-token-must-not-return"}});
    let result = receipt(&structured).unwrap();
    assert_eq!(
        result.error_code.as_deref(),
        Some("spawn_harness_unavailable")
    );
    assert!(!serde_json::to_string(&result)
        .unwrap()
        .contains("provider-token-must-not-return"));
    assert_eq!(
        error_code(&json!({"error":"provider-secret","error_details":{"code":"secret_in_code"}})),
        None
    );
    assert_eq!(
        error_code(&json!({"error":"spawn_failed_secret: hidden"})),
        None
    );
    assert_eq!(
        error_code(&json!({"error":"release_failed: stopped"})).as_deref(),
        Some("release_failed")
    );
}

#[test]
fn receipt_projects_only_explicit_release_success() {
    let released = receipt(&json!({
        "id": "release_1",
        "status": "completed",
        "output": { "released": true, "name": "worker_1" }
    }))
    .unwrap();
    assert!(released.released);

    for (id, output) in [
        ("release_missing", json!({ "name": "worker_1" })),
        (
            "release_false",
            json!({ "released": false, "name": "worker_1" }),
        ),
        (
            "release_string",
            json!({ "released": "true", "name": "worker_1" }),
        ),
        (
            "release_number",
            json!({ "released": 1, "name": "worker_1" }),
        ),
    ] {
        let completed_without_proof = receipt(&json!({
            "id": id,
            "status": "completed",
            "output": output
        }))
        .unwrap();
        assert!(!completed_without_proof.released, "{id}");
    }
}

#[test]
fn a_crashed_worker_is_releasable_by_its_exact_saved_identity() {
    let workspace = selected_workspace();
    let mut worker = registered();
    worker.name = "test-worker".into();
    worker.agent_id = "agent_worker".into();
    worker.spawn = Some(serde_json::from_value(json!({"nodeID":"node_local","nodeName":"test-desktop","invocationID":"invocation_1","harness":"claude"})).unwrap());
    // The session check marked it missing after its process exited.
    worker.missing_since = Some("2026-10-15T01:00:00Z".into());
    let mut store = Store::default();
    store.registrations.push(worker);
    let params = |name: &str, agent: &str, node: &str| SpawnReleaseParams {
        caller_name: Some("test-caller".into()),
        node_id: node.into(),
        node_name: "test-desktop".into(),
        name: name.into(),
        expected_agent_id: agent.into(),
        idempotency_key: "release-test-20261015-0001".into(),
    };
    assert!(release_target(
        &store,
        &workspace,
        &params("test-worker", "agent_worker", "node_local")
    ));
    for wrong in [
        params("test-worker", "agent_other", "node_local"),
        params("test-other", "agent_worker", "node_local"),
        params("test-worker", "agent_worker", "node_remote"),
    ] {
        assert!(!release_target(&store, &workspace, &wrong));
    }
    let other_workspace = Workspace {
        key: Secret::new("another-workspace"),
        ..workspace
    };
    assert!(!release_target(
        &store,
        &other_workspace,
        &params("test-worker", "agent_worker", "node_local")
    ));
}

#[test]
fn capacity_refusals_keep_their_retry_codes() {
    for code in ["capacity_changed", "spawn_target_offline"] {
        assert_eq!(
            error_code(&json!({"error": format!("{code}: taken since the last heartbeat")}))
                .as_deref(),
            Some(code)
        );
        assert_eq!(
            error_code(&json!({"error":"refused","error_details":{"code": code}})).as_deref(),
            Some(code)
        );
    }
}

/// The cross-language release receipt vectors: what the core answers (and a
/// spawn caller plugin records) for each Relaycast `release-exact` reply.
/// The core-bridge reads the same file (`spawn.test.ts`).
#[test]
fn release_receipts_match_the_shared_vectors() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/spawn-release-receipts.json"
    ))
    .unwrap();
    assert_eq!(vectors["version"], 1);
    let cases = vectors["cases"].as_array().unwrap();
    assert!(cases.len() >= 4);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let answer = serde_json::to_value(receipt(&case["relaycast"]).unwrap()).unwrap();
        assert_eq!(answer, case["receipt"], "{name}");
        assert_eq!(
            answer["released"] == true,
            case["confirmed"] == true,
            "{name}"
        );
    }
}

mod callers;

#[test]
fn a_session_caller_sends_its_own_identity_as_owner_with_an_optional_task() {
    // A Claude or Codex session spawning through native spawn controls is
    // named by the registration this core authenticated, never by params.
    let caller_registration = registered();
    let orchestrator =
        crate::relay::spawn::orchestrator::of_session(&caller_registration, "test-desk");
    let caller = Caller::Session {
        agent_id: caller_registration.agent_id.clone(),
        token: Secret::new("test-agent-secret"),
        recheck: None,
        orchestrator,
    };
    let mut params: SpawnInvokeParams = serde_json::from_value(json!({"node_id":"n",
        "node_name":"desk","name":"w1","harness":"claude","task":"go","directory":"/tmp",
        "idempotency_key":"spawn-test-20261015-0001"}))
    .unwrap();
    let input = session_provenance(&caller, &params).unwrap();
    assert_eq!(
        Value::Object(input.clone()),
        json!({"owner": {"name": "test-caller", "agent_id": "agent_caller", "agent_ref": {
            "session": {"source": "codex", "sessionId": "thread-test"},
            "registrationRef": "agent_caller",
            "relayAddress": "test-caller@test-desk-agent_caller"}}})
    );
    // What the receiving node reads back is the same agent, still a claim.
    let claimed = crate::relay::spawn::orchestrator::claimed_owner(&Value::Object(input)).unwrap();
    assert_eq!(claimed.agent_id.as_deref(), Some("agent_caller"));
    assert!(!claimed.verified);

    params.task_id = Some("task-1".into());
    let input = session_provenance(&caller, &params).unwrap();
    assert_eq!(input["task_id"], "task-1");
}

#[test]
fn spawn_invoke_params_take_an_optional_task_id_and_never_an_owner() {
    let base = json!({"node_id":"n","node_name":"desk","name":"w1","harness":"claude",
        "task":"go","directory":"/tmp","idempotency_key":"spawn-test-20261015-0001"});
    let plain: SpawnInvokeParams = serde_json::from_value(base.clone()).unwrap();
    assert_eq!(plain.task_id, None);
    assert!(serde_json::to_value(&plain)
        .unwrap()
        .get("task_id")
        .is_none());
    let mut with_task = base.clone();
    with_task["task_id"] = json!("task-1");
    let with_task: SpawnInvokeParams = serde_json::from_value(with_task).unwrap();
    assert_eq!(with_task.task_id.as_deref(), Some("task-1"));
    // The owner is the authenticated caller; a caller cannot claim another.
    let mut claimed = base;
    claimed["owner"] = json!({"name": "someone-else"});
    assert!(serde_json::from_value::<SpawnInvokeParams>(claimed).is_err());
}
