use super::*;
use crate::relay::managed_sessions::{ManagedLaunch, ManagedRuntime};
use crate::relay::process::{FakeProcess, FakeProcesses};
use std::path::Path;
use std::sync::Arc;

struct Runtime;
impl ManagedRuntime for Runtime {
    fn launch(&self, _: &ManagedLaunch, _: &Path) -> Result<ManagedBinding, ()> {
        Err(())
    }
    fn verify(&self, _: &ManagedBinding) -> bool {
        true
    }
}

#[test]
fn managed_reply_needs_exact_process_tag_attestation_and_sealed_session() {
    let home = tempfile::tempdir().unwrap();
    let config = OpenCodeConfig::from_env(&|_| None, home.path());
    crate::relay::paths::socket_directory(&config.runtime).unwrap();
    let executable = home.path().join("opencode");
    std::fs::write(&executable, "").unwrap();
    let table = FakeProcesses::default();
    let marker = "synthetic-owned-marker";
    let process = FakeProcess {
        uid: crate::relay::peer::current_uid(),
        start: 7,
        executable: Some(executable.clone()),
        environment: std::collections::HashMap::from([(
            crate::relay::opencode_serve::MARKER.into(),
            marker.into(),
        )]),
        ..Default::default()
    };
    table.insert(40, process.clone());
    let mut binding = Binding {
        relay_workspace_id: "test-workspace".into(),
        owner_id: "test-owner".into(),
        session_id: "ses_exact".into(),
        endpoint: "http://127.0.0.1:10001".into(),
        server_pid: 40,
        server_start: 7,
        server_uid: crate::relay::peer::current_uid(),
        executable,
        directory: home.path().to_path_buf(),
        project_id: "project-test".into(),
        model_options: Default::default(),
        opencode_workspace_id: None,
        api: Default::default(),
        credential_reference: String::new(),
    };
    binding.credential_reference = opencode_existing::credential_reference(&binding, marker);
    let managed = ManagedSessions::new(
        home.path().join("managed"),
        Default::default(),
        Arc::new(Runtime),
    );
    managed
        .adopt(ManagedBinding::OpenCode(binding.clone()))
        .unwrap();
    let target = Target::new(SessionKind::OpenCode, "ses_exact");
    assert!(!can_reply(&managed, &config, &table, &target));
    let attestation = config.runtime.join("40.managed.json");
    use std::os::unix::fs::PermissionsExt;
    // The installed plugin can change while an older server keeps running.
    for version in [
        6,
        super::super::PLUGIN_VERSION + 1,
        7,
        8,
        super::super::PLUGIN_VERSION,
    ] {
        let record = serde_json::json!({"version":version,"pid":40,"marker_sha256":format!("{:x}",Sha256::digest(marker.as_bytes()))});
        std::fs::write(&attestation, record.to_string()).unwrap();
        std::fs::set_permissions(&attestation, std::fs::Permissions::from_mode(0o600)).unwrap();
        let compatible = matches!(version, 7 | 8) || version == super::super::PLUGIN_VERSION;
        assert_eq!(can_reply(&managed, &config, &table, &target), compatible);
        assert_eq!(
            caller(&managed, &config, &table, 40, Some("ses_exact")),
            compatible.then(|| target.clone())
        );
    }
    assert!(caller(&managed, &config, &table, 40, None).is_none());
    assert!(caller(&managed, &config, &table, 40, Some("ses_other")).is_none());
    assert!(caller(&managed, &config, &table, 41, Some("ses_exact")).is_none());
    table.insert(
        40,
        FakeProcess {
            start: 8,
            ..process.clone()
        },
    );
    assert!(!can_reply(&managed, &config, &table, &target));
    table.insert(40, process);
    std::fs::write(&attestation, "{}").unwrap();
    assert!(caller(&managed, &config, &table, 40, Some("ses_exact")).is_none());

    // The attestation restored, the one live session answers again.
    std::fs::write(&attestation,serde_json::json!({"version":super::super::PLUGIN_VERSION,"pid":40,"marker_sha256":format!("{:x}",Sha256::digest(marker.as_bytes()))}).to_string()).unwrap();
    std::fs::set_permissions(&attestation, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        caller(&managed, &config, &table, 40, Some("ses_exact")),
        Some(target.clone())
    );
    // A record a dead server left under the same pid counts for nothing.
    let mut stale = binding.clone();
    stale.session_id = "ses_stale".into();
    stale.server_start = 6;
    stale.credential_reference = opencode_existing::credential_reference(&stale, marker);
    managed.adopt(ManagedBinding::OpenCode(stale)).unwrap();
    assert_eq!(
        caller(&managed, &config, &table, 40, Some("ses_exact")),
        Some(target.clone())
    );
    assert!(can_reply(&managed, &config, &table, &target));
    // A second live managed session on the same server: a shell's tag could
    // name either, so it names neither, and no reply is offered for either.
    let mut second = binding.clone();
    second.session_id = "ses_second".into();
    second.credential_reference = opencode_existing::credential_reference(&second, marker);
    managed.adopt(ManagedBinding::OpenCode(second)).unwrap();
    assert!(caller(&managed, &config, &table, 40, Some("ses_exact")).is_none());
    assert!(caller(&managed, &config, &table, 40, Some("ses_second")).is_none());
    assert!(!can_reply(&managed, &config, &table, &target));
}
