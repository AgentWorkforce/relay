use super::*;
use crate::relay::{
    daemon::{Config, Plugins},
    delivery::DeliveryTiming,
    paths::CorePaths,
    push::PushTiming,
    store::SessionKind,
};

fn core(home: &std::path::Path) -> Arc<Core> {
    with_plugins(home, Plugins::default())
}
fn with_plugins(home: &std::path::Path, plugins: Plugins) -> Arc<Core> {
    Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app"),
            env: Default::default(),
            version: "test".into(),
            host_name: "test".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        plugins,
    )
    .0
}
fn row(kind: SessionKind, id: &str) -> DiscoveredSession {
    DiscoveredSession {
        target: Target::new(kind, id),
        title: id.into(),
        directory: None,
        updated_at_ms: None,
        host: None,
        live: true,
        holder: None,
    }
}
fn complete(core: &Arc<Core>, generation: u64, found: Option<Vec<DiscoveredSession>>) {
    publish(
        core,
        Some(SessionPartition::Claude),
        Completed {
            slot: 0,
            generation,
            found,
            inline: None,
        },
    );
}

#[test]
fn unavailable_retains_rows_but_authoritative_empty_removes_only_its_domain() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let codex = row(SessionKind::Codex, "other");
    let claude = row(SessionKind::ClaudeTerminal, "retained");
    core.session_snapshot.lock().unwrap().1 = vec![codex.clone(), claude.clone()];
    complete(&core, 0, None);
    assert_eq!(
        core.session_snapshot.lock().unwrap().1,
        vec![codex.clone(), claude]
    );
    complete(&core, 0, Some(vec![]));
    assert_eq!(core.session_snapshot.lock().unwrap().1, vec![codex]);
}

#[test]
fn a_launch_or_registration_generation_rejects_an_older_partition_result() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let launched = row(SessionKind::ClaudeTerminal, "just-launched");
    *core.session_snapshot.lock().unwrap() = (1, vec![launched.clone()]);
    complete(&core, 0, Some(vec![]));
    assert_eq!(core.session_snapshot.lock().unwrap().1, vec![launched]);
    complete(&core, 1, Some(vec![]));
    assert!(core.session_snapshot.lock().unwrap().1.is_empty());
}

#[test]
fn a_partition_cannot_publish_or_erase_another_providers_target() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let codex = row(SessionKind::Codex, "other");
    core.session_snapshot.lock().unwrap().1 = vec![codex.clone()];
    let claude = row(SessionKind::ClaudeTerminal, "new");
    complete(
        &core,
        0,
        Some(vec![row(SessionKind::Codex, "foreign"), claude.clone()]),
    );
    assert_eq!(core.session_snapshot.lock().unwrap().1, vec![codex, claude]);
}

#[test]
fn timestamp_only_updates_keep_the_current_presentation_and_order() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let codex = row(SessionKind::Codex, "other");
    let mut claude = row(SessionKind::ClaudeTerminal, "same");
    core.session_snapshot.lock().unwrap().1 = vec![claude.clone(), codex.clone()];
    claude.updated_at_ms = Some(42);
    complete(&core, 0, Some(vec![claude.clone()]));
    assert_eq!(core.session_snapshot.lock().unwrap().1, vec![claude, codex]);
}

#[tokio::test]
async fn session_status_reaches_the_existing_wire_without_registration_or_provider_io_on_read() {
    use crate::relay::{
        session_status::{SessionWorkSource, SessionWorkState, WorkObservation},
        sessions::SessionDirectory,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Provider(AtomicUsize);
    impl SessionDirectory for Provider {
        fn sessions(&self) -> Vec<DiscoveredSession> {
            vec![row(SessionKind::ClaudeTerminal, "unregistered")]
        }
        fn work_observations(
            &self,
            targets: &[Target],
        ) -> std::collections::HashMap<Target, WorkObservation> {
            self.0.fetch_add(1, Ordering::Relaxed);
            targets
                .iter()
                .map(|target| {
                    (
                        target.clone(),
                        WorkObservation {
                            state: SessionWorkState::Working,
                            source: SessionWorkSource::ClaudeRegistry,
                        },
                    )
                })
                .collect()
        }
    }
    let home = tempfile::tempdir().unwrap();
    let provider = Arc::new(Provider(AtomicUsize::new(0)));
    let core = with_plugins(
        home.path(),
        Plugins {
            sessions: provider.clone(),
            ..Default::default()
        },
    );
    let watch = tokio::spawn(watch(core.clone()));
    let rpc = || super::super::call(&core, "sessions.list", json!({}));
    let mut first = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let result = rpc().await.unwrap().unwrap();
            if result["sessions"][0]["work_status"]["state"] == "working" {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let previous = first["sessions"][0]["work_status"].clone();
    assert_eq!(previous["source"], "claude_registry");
    assert_eq!(previous["stale"], false);
    assert!(first["sessions"][0]["registration"].is_null());
    assert_eq!(first["sessions"][0]["running"], true);
    assert_eq!(
        rpc().await.unwrap().unwrap()["sessions"][0]["work_status"],
        previous
    );
    assert_eq!(provider.0.load(Ordering::Relaxed), 1);
    let shape = sessions_shape(&first);
    first["sessions"][0]["work_status"]["observed_at_ms"] = json!(42);
    assert_eq!(shape, sessions_shape(&first));
    first["sessions"][0]["work_status"]["state"] = json!("idle");
    assert_ne!(shape, sessions_shape(&first));
    first["sessions"][0]
        .as_object_mut()
        .unwrap()
        .remove("work_status");
    let legacy: LocalSessions = serde_json::from_value(first).unwrap();
    assert!(legacy.sessions[0].work_status.is_none());
    core.request_shutdown();
    watch.await.unwrap();
}
