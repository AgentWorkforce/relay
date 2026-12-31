use super::*;
use crate::relay::daemon::{Config, Plugins};
use crate::relay::harness::codex::CodexAdapter;
use crate::relay::harness::{codex, HarnessContext, HarnessId, Registry};
use crate::relay::paths::CorePaths;
use crate::relay::process::FakeProcesses;
use crate::relay::spawn::launch::{
    Launch, LaunchError, Launched, RegistrySpawner, Spawner, Started,
};
use crate::relay::store::Target;
use crate::relay::workspace::{Secret, Workspace};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

fn executable(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "fixture; never executed").unwrap();
    crate::platform::fs::set_mode(path, 0o700).unwrap();
}

struct Available {
    registry: RegistrySpawner,
    other: bool,
}

impl Spawner for Available {
    fn attach(&self, core: &Arc<Core>) {
        self.registry.attach(core);
    }
    fn available(&self) -> Vec<HarnessId> {
        let mut available = self.registry.available();
        if self.other {
            available.push(crate::relay::harness::claude::ID);
        }
        available
    }
    fn launch(&self, _: &Launch, _: Started) -> Result<Launched, LaunchError> {
        panic!("this fixture must never launch an agent")
    }
    fn alive(&self, _: &Target, _: Option<&crate::relay::spawn::launch::SpawnedProcess>) -> bool {
        false
    }
    fn stop(&self, _: &Target, _: Option<&crate::relay::spawn::launch::SpawnedProcess>) {}
}

fn core(home: &Path, probe: Arc<OnceLock<Option<PathBuf>>>, other: bool) -> Arc<Core> {
    let mut codex = CodexConfig::from_env(
        &|key| (key == "RELAY_DESKTOP_CODEX").then(|| home.join("missing").display().to_string()),
        home,
    );
    codex.executable = None;
    codex.startup_executable = Some(probe);
    executable(
        &codex
            .home
            .join("packages/app-server-daemon/current/bin/codex"),
    );
    let cx = HarnessContext {
        codex: Some(codex),
        ..HarnessContext::system(
            &Default::default(),
            home,
            &home.join("app-data"),
            Arc::new(FakeProcesses::default()),
        )
    };
    let registry = Registry::new(vec![Arc::new(CodexAdapter::new(&cx))]);
    let (core, _) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app-data"),
            env: Default::default(),
            version: "fixture".into(),
            host_name: "test.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        },
        Plugins {
            spawner: Arc::new(Available {
                registry: RegistrySpawner(registry),
                other,
            }),
            ..Default::default()
        },
    );
    core.store
        .update(|store| store.accept_spawns = Some(true))
        .unwrap();
    *core.workspace.lock().unwrap() = Some(Workspace {
        key: Secret::new("rk_fixture_only"),
        base_url: "http://127.0.0.1:9".into(),
        workspace_id: None,
        source: Default::default(),
        control_url: None,
        gate_url: None,
    });
    core
}

async fn advertises_codex(core: &Core) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ready = core
                .spawn_node
                .lock()
                .await
                .as_ref()
                .is_some_and(|node| node.config().harnesses.contains(&codex::ID));
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("late discovery must update the real node's stored harness list");
}

#[tokio::test]
async fn late_codex_discovery_starts_or_refreshes_the_normal_workspace_node() {
    for other in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let probe = Arc::new(OnceLock::new());
        let core = core(home.path(), probe.clone(), other);
        core.sync_spawn_node().await;
        assert_eq!(core.spawn_node.lock().await.is_some(), other);
        let cli = home.path().join("codex");
        executable(&cli);
        // No setting, workspace, agent or periodic refresh follows publication.
        probe.set(Some(cli)).unwrap();
        advertises_codex(&core).await;
        core.stop_spawn_node().await;
    }
}

#[tokio::test]
async fn publication_before_attachment_is_visible_to_initial_node_sync() {
    let home = tempfile::tempdir().unwrap();
    let cli = home.path().join("codex");
    executable(&cli);
    let probe = Arc::new(OnceLock::new());
    probe.set(Some(cli)).unwrap();
    let core = core(home.path(), probe, false);
    advertises_codex(&core).await;
    core.stop_spawn_node().await;
}

#[tokio::test]
async fn late_publication_cannot_restart_a_stopped_core() {
    let home = tempfile::tempdir().unwrap();
    let probe = Arc::new(OnceLock::new());
    let core = core(home.path(), probe.clone(), false);
    core.stop().await;
    let cli = home.path().join("codex");
    executable(&cli);
    probe.set(Some(cli)).unwrap();
    core.sync_spawn_node().await;
    assert!(core.spawn_node.lock().await.is_none());
}
