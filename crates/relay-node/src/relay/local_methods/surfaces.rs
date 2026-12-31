//! `sessions.surfaces`: where a session can be reached in its own harness,
//! or why it cannot. Read-only: this gathers what discovery, the store and
//! the focus plan already know, then asks the harness that claims the
//! session (`harness::surface`). It names no harness itself.

use super::discovered_sessions;
use crate::relay::contract::agents::{
    SessionNavigation, SessionNavigationAction, SessionSurfaceReason, SessionSurfaces,
    SessionSurfacesParams,
};
use crate::relay::daemon::Core;
use crate::relay::harness::surface::{self, Focus, Refusal, SurfaceSession};
use crate::relay::harness::{self, HarnessContext, Installed};
use crate::relay::people::{RosterQuery, RosterWhere};
use crate::relay::protocol::RpcError;
use crate::relay::sessions::{DiscoveredSession, SessionPartition};
use crate::relay::store::{SessionKind, Target};
use std::sync::Arc;
use std::time::Duration;

/// How long a roster read for a session on another computer may take.
const ROSTER_WAIT: Duration = Duration::from_secs(3);

pub(super) async fn surfaces(
    core: &Arc<Core>,
    params: SessionSurfacesParams,
) -> Result<SessionSurfaces, RpcError> {
    crate::relay::session_titles::validate_identity(&params.source, &params.session_id)?;
    let SessionSurfacesParams { source, session_id } = params;
    if crate::relay::people::roster_metadata::REMOTE_SESSION_KINDS.contains(&source.as_str()) {
        return Ok(surface::elsewhere(
            SessionSurfaceReason::Remote,
            "This session runs in the cloud, not on this computer. Open it where it runs.".into(),
            None,
        ));
    }
    let cx = HarnessContext::system(
        &core.config.env,
        &core.config.home,
        &core.config.app_data_dir,
        core.plugins.processes.clone(),
    );
    // Read before the rows: they hold the sessions of every provider not in
    // it. A session missing from one that is may still be running.
    let awaited = core.session_snapshot.awaited();
    let rows: Vec<DiscoveredSession> = discovered_sessions(core)
        .into_iter()
        .filter(|s| s.target.kind.source() == source)
        // A dated report is no evidence of a session here.
        .filter(|s| SessionPartition::for_target(&s.target) != SessionPartition::Reports)
        .collect();
    let exact = rows.iter().position(|s| s.target.id == session_id);
    let discovered = match exact {
        Some(index) => Some(rows[index].clone()),
        // Else another id its harness gives the same session, with the
        // facets built once and off the async thread.
        None if rows.is_empty() => None,
        None => {
            let cx = cx.clone();
            let id = session_id.clone();
            tokio::task::spawn_blocking(move || {
                let facets = harness::surface_facets(&cx);
                rows.into_iter()
                    .find(|s| facets.names(&s.target, s.host.as_deref(), &id))
            })
            .await
            .ok()
            .flatten()
        }
    };
    let registered = || {
        core.store.read(|store| {
            store
                .registrations
                .iter()
                .filter(|r| r.archived_at.is_none())
                .find(|r| r.target.kind.source() == source && r.target.id == session_id)
                .map(|r| r.target.clone())
        })
    };
    let target = match (&discovered, registered()) {
        (Some(row), _) => row.target.clone(),
        (None, Some(target)) => target,
        (None, None) => match elsewhere(core, &source, &session_id).await {
            Some(surfaces) => return Ok(surfaces),
            None => match candidate(&source, &session_id) {
                Some(target) => target,
                None => {
                    return Ok(surface::unknown(
                        "Agent Relay does not know this session on this computer.",
                    ))
                }
            },
        },
    };
    let focus = focus(core, &target, discovered.as_ref()).await;
    let row = discovered.clone();
    let spawner = core.plugins.spawner.clone();
    let sessions = core.plugins.sessions.clone();
    let answer = tokio::task::spawn_blocking(move || {
        let session = session(&target, row.as_ref(), &focus);
        // Installed as spawning reports it: the adapters' own `detect()`.
        let installed = |id| {
            if spawner.is_available(id) {
                Installed::Yes
            } else {
                spawner
                    .unavailable_reason(id)
                    .map_or(Installed::No, Installed::Unusable)
            }
        };
        let answer = harness::surface_answer(&cx, &session, &installed);
        let out = surface::surfaces(&session, answer, focus.clone());
        // A fleet worker may own the session, listed or not (discovery
        // leaves owned sessions out and keeps a stopped row cached), so check
        // fresh before offering to start it again, failing closed as
        // navigation does.
        match sessions.fleet_owned(&target) {
            Ok(false) if row.is_none() && awaited.iter().any(|p| p.contains(&target)) => {
                surface::pending(out)
            }
            Ok(false) => out,
            Ok(true) => surface::withhold(
                out,
                &Refusal::new(
                    SessionSurfaceReason::InUse,
                    "A fleet worker owns this session.",
                ),
            ),
            Err(error) => {
                surface::withhold(out, &Refusal::new(SessionSurfaceReason::Unknown, error))
            }
        }
    })
    .await
    .map_err(|_| {
        RpcError::new(
            crate::relay::protocol::ErrorKind::Internal,
            "Could not check where this session can be reached.",
        )
    })?;
    Ok(answer)
}

/// What the core knows of `target`: running when it has a live route or a
/// verified process to focus. Discovery alone is not enough, since some
/// providers list recent sessions that no longer run.
fn session<'a>(
    target: &'a Target,
    row: Option<&'a DiscoveredSession>,
    focus: &Focus,
) -> SurfaceSession<'a> {
    SurfaceSession {
        target,
        directory: row.and_then(|r| r.directory.as_deref()),
        running: row.is_some_and(|r| r.live) || matches!(focus, Focus::Available { .. }),
        discovered: row.is_some(),
        holder: row.and_then(|r| r.holder),
        host: row.and_then(|r| r.host.as_deref()),
    }
}

/// The focus plan `sessions.navigation` would give now, for a session
/// discovery found.
async fn focus(core: &Arc<Core>, target: &Target, row: Option<&DiscoveredSession>) -> Focus {
    let Some(row) = row else {
        return Focus::NotRunning;
    };
    if !target.is_valid() {
        return Focus::NotRunning;
    }
    // The checks `sessions.navigation` makes, before and after its lookup, so
    // the surface agrees with what a click on it will get.
    let visible = || {
        discovered_sessions(core)
            .iter()
            .filter(|s| s.target == *target)
            .count()
            == 1
            && !core.store.read(|store| {
                store
                    .registrations
                    .iter()
                    .any(|r| r.target == *target && r.archived_at.is_some())
            })
    };
    if !visible() {
        return if row.live {
            Focus::Unavailable
        } else {
            Focus::NotRunning
        };
    }
    let directory = core.plugins.sessions.clone();
    let requested = target.clone();
    let plan = tokio::task::spawn_blocking(move || directory.navigation(&requested))
        .await
        .map(|plan| {
            if visible() {
                plan
            } else {
                SessionNavigation::unavailable()
            }
        });
    match plan.map(|plan| (plan.action, plan.url)) {
        Ok((SessionNavigationAction::FocusTerminal, _)) => Focus::Available { url: None },
        Ok((SessionNavigationAction::OpenLink, url)) => Focus::Available { url },
        _ if row.live => Focus::Unavailable,
        _ => Focus::NotRunning,
    }
}

/// A session this computer does not hold, when the workspace roster places
/// it on another computer. `None` when it does not, or cannot be read in
/// time.
async fn elsewhere(core: &Arc<Core>, source: &str, id: &str) -> Option<SessionSurfaces> {
    let query = RosterQuery {
        where_runs: Some(RosterWhere::OtherDesktop),
        include_idle: true,
        q: None,
    };
    let (agents, _) = tokio::time::timeout(ROSTER_WAIT, core.roster(&query))
        .await
        .ok()?
        .ok()?;
    let upload_key = format!("{source}:{id}");
    let agent = agents.into_iter().find(|agent| {
        agent.where_runs == RosterWhere::OtherDesktop
            && agent.provider.as_deref() == Some(source)
            && agent
                .session_id
                .as_deref()
                .is_some_and(|s| s == id || s == upload_key)
    })?;
    let detail = match agent.host.as_deref().filter(|h| !h.trim().is_empty()) {
        Some(host) => format!("This session runs on {host}. Open it there."),
        None => "This session runs on another computer on the relay. Open it there.".into(),
    };
    Some(surface::elsewhere(
        SessionSurfaceReason::OtherComputer,
        detail,
        None,
    ))
}

/// The session `source` and `id` name, when neither discovery nor the
/// store holds it: the first of the source's kinds the id is valid for.
fn candidate(source: &str, id: &str) -> Option<Target> {
    SessionKind::ALL
        .iter()
        .filter(|kind| **kind != SessionKind::External && kind.source() == source)
        .map(|kind| Target::new(*kind, id))
        .find(Target::is_valid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalog_identity_names_the_kind_its_id_fits() {
        let uuid = "0b5a3c1e-1111-4222-8333-444455556666";
        assert_eq!(
            candidate("claude", uuid),
            Some(Target::new(SessionKind::ClaudeTerminal, uuid))
        );
        assert_eq!(
            candidate("claude", "session_01AbCdEfGhIjKlMn"),
            Some(Target::new(
                SessionKind::ClaudeCloud,
                "session_01AbCdEfGhIjKlMn"
            ))
        );
        assert_eq!(
            candidate("codex", uuid),
            Some(Target::new(SessionKind::Codex, uuid))
        );
        assert_eq!(
            candidate("opencode", "ses_0123456789abAAAAAAAAAAAAAA").map(|t| t.kind.source()),
            Some("opencode")
        );
        assert_eq!(
            candidate("grok", uuid).map(|t| t.kind.source()),
            Some("grok")
        );
        assert_eq!(candidate("codex", "not-a-uuid"), None);
        assert_eq!(candidate("aider", uuid), None);
    }

    #[test]
    fn running_needs_a_live_route_or_a_focus_plan_not_just_a_listing() {
        let target = Target::new(SessionKind::Codex, "0b5a3c1e-1111-4222-8333-444455556666");
        let row = DiscoveredSession {
            target: target.clone(),
            title: "t".into(),
            directory: Some("/work".into()),
            updated_at_ms: None,
            host: None,
            live: false,
            holder: None,
        };
        assert!(!session(&target, Some(&row), &Focus::NotRunning).running);
        assert!(session(&target, Some(&row), &Focus::Available { url: None }).running);
        let live = DiscoveredSession { live: true, ..row };
        let found = session(&target, Some(&live), &Focus::Unavailable);
        assert!(found.running);
        assert_eq!(found.directory, Some("/work"));
    }

    mod bridge {
        use super::*;
        use crate::relay::{
            daemon::{Config, Plugins},
            delivery::DeliveryTiming,
            harness::{HarnessContext, Registry},
            paths::CorePaths,
            push::PushTiming,
            spawn::launch::RegistrySpawner,
        };
        use serde_json::{json, Value};
        use std::collections::BTreeMap;

        const THREAD: &str = "01900000-0000-7000-8000-000000000004";

        /// A core whose harnesses are the built-ins on `home`, with no
        /// executable on `PATH`.
        fn core(home: &std::path::Path) -> Arc<Core> {
            core_with(home, Arc::new(crate::relay::sessions::NoSessions))
        }

        /// A fleet whose brokers say a worker owns every session.
        struct FleetOwnsAll;

        impl crate::relay::sessions::SessionDirectory for FleetOwnsAll {
            fn sessions(&self) -> Vec<DiscoveredSession> {
                Vec::new()
            }

            fn fleet_owned(&self, _target: &Target) -> Result<bool, String> {
                Ok(true)
            }
        }

        fn core_with(
            home: &std::path::Path,
            sessions: Arc<dyn crate::relay::sessions::SessionDirectory>,
        ) -> Arc<Core> {
            let env = BTreeMap::from([("PATH".to_string(), String::new())]);
            let cx = HarnessContext::system(
                &env,
                home,
                &home.join("app"),
                Arc::new(crate::relay::process::FakeProcesses::default()),
            );
            Core::with_plugins(
                Config {
                    paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
                    home: home.into(),
                    app_data_dir: home.join("app"),
                    env: env.clone(),
                    version: "test".into(),
                    host_name: "test".into(),
                    rediscover_every: Duration::from_secs(3600),
                    push_timing: PushTiming::default(),
                    delivery_timing: DeliveryTiming::default(),
                },
                Plugins {
                    spawner: Arc::new(RegistrySpawner(Registry::builtin(&cx))),
                    sessions,
                    ..Plugins::default()
                },
            )
            .0
        }

        /// Codex and Claude, one of them stalled until the test answers.
        struct Stalled {
            provider: SessionPartition,
            answer: std::sync::Mutex<std::sync::mpsc::Receiver<Vec<DiscoveredSession>>>,
        }

        impl crate::relay::sessions::SessionDirectory for Stalled {
            fn sessions(&self) -> Vec<DiscoveredSession> {
                Vec::new()
            }

            fn presentation_partitions(&self) -> Vec<SessionPartition> {
                vec![SessionPartition::Codex, SessionPartition::Claude]
            }

            fn discover_partition(
                &self,
                partition: SessionPartition,
            ) -> Option<Vec<DiscoveredSession>> {
                if partition != self.provider {
                    return Some(Vec::new());
                }
                self.answer.lock().unwrap().recv().ok()
            }
        }

        fn stalled(
            home: &std::path::Path,
            provider: SessionPartition,
        ) -> (Arc<Core>, std::sync::mpsc::Sender<Vec<DiscoveredSession>>) {
            let (answer, waiting) = std::sync::mpsc::channel();
            let directory = Stalled {
                provider,
                answer: std::sync::Mutex::new(waiting),
            };
            (core_with(home, Arc::new(directory)), answer)
        }

        /// Without the clock, which the tests have stopped.
        async fn until(what: &str, mut done: impl FnMut() -> bool) {
            let started = std::time::Instant::now();
            while !done() {
                assert!(started.elapsed() < Duration::from_secs(20), "{what}");
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn assert_not_resumed(out: &Value) {
            for surface in out["surfaces"].as_array().unwrap() {
                assert_eq!(surface["available"], false, "{surface}");
                assert!(surface.get("command").is_none() && surface.get("url").is_none());
            }
            assert_eq!(out["surfaces"][0]["reason"], "unknown");
            assert_eq!(out["running"], Value::Null);
        }

        async fn ask(core: &Arc<Core>, source: &str, id: &str) -> Value {
            super::super::super::call(
                core,
                "sessions.surfaces",
                json!({"source": source, "session_id": id}),
            )
            .await
            .unwrap()
            .unwrap()
        }

        /// The default Codex home's catalog, shaped like the fixture
        /// `state_5-threads-row.json`.
        fn codex_thread(home: &std::path::Path, archived: i64) {
            let codex = home.join(".codex");
            std::fs::create_dir_all(&codex).unwrap();
            let db = rusqlite::Connection::open(codex.join("state_5.sqlite")).unwrap();
            db.execute_batch(
                "create table threads (id text primary key, rollout_path text, source text, \
                 cwd text, title text, updated_at integer, archived integer not null default 0)",
            )
            .unwrap();
            db.execute(
                "insert into threads (id, source, cwd, archived) values (?1, 'cli', '/work', ?2)",
                rusqlite::params![THREAD, archived],
            )
            .unwrap();
        }

        #[tokio::test]
        async fn a_stopped_codex_thread_opens_in_codex_and_names_the_missing_cli() {
            let home = tempfile::tempdir().unwrap();
            codex_thread(home.path(), 0);
            let core = core(home.path());
            core.session_snapshot.lock().unwrap().1 = vec![DiscoveredSession {
                target: Target::new(SessionKind::Codex, THREAD),
                title: "t".into(),
                directory: Some("/work".into()),
                updated_at_ms: None,
                host: None,
                live: false,
                holder: None,
            }];
            let out = ask(&core, "codex", THREAD).await;
            assert_eq!(out["running"], false);
            assert_eq!(
                out["surfaces"][0],
                json!({"kind": "app", "label": "Resume in Codex", "available": true,
                       "url": format!("codex://threads/{THREAD}")})
            );
            // Whether this computer has a `codex` decides the terminal's
            // availability, not its shape.
            let terminal = &out["surfaces"][1];
            assert_eq!(terminal["label"], "Resume in the terminal");
            if terminal["available"] == true {
                let argv = terminal["command"]["argv"].as_array().unwrap();
                assert_eq!(argv[1..], [json!("resume"), json!(THREAD)]);
                assert_eq!(terminal["command"]["directory"], "/work");
                assert_eq!(
                    terminal["command"]["env"]["CODEX_HOME"],
                    home.path().join(".codex").display().to_string()
                );
            } else {
                assert_eq!(terminal["reason"], "not_installed");
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_provider_stalled_past_the_time_limit_is_not_resumed_until_it_reports() {
            let home = tempfile::tempdir().unwrap();
            codex_thread(home.path(), 0);
            let (core, answer) = stalled(home.path(), SessionPartition::Codex);
            let watching = tokio::spawn(super::super::super::watch(core.clone()));
            assert_not_resumed(&ask(&core, "codex", THREAD).await);
            until("Claude reports", || {
                core.session_snapshot.awaited() == [SessionPartition::Codex].into()
            })
            .await;
            assert_not_resumed(&ask(&core, "codex", THREAD).await);

            let limit = super::super::super::discovery::FIRST_PASS_LIMIT;
            tokio::time::advance(limit + Duration::from_secs(1)).await;
            until("the list stops waiting", || {
                !core
                    .session_snapshot
                    .discovering
                    .load(std::sync::atomic::Ordering::SeqCst)
            })
            .await;
            assert_not_resumed(&ask(&core, "codex", THREAD).await);

            answer
                .send(vec![DiscoveredSession {
                    target: Target::new(SessionKind::Codex, THREAD),
                    title: "t".into(),
                    directory: Some("/work".into()),
                    updated_at_ms: None,
                    host: None,
                    live: true,
                    holder: None,
                }])
                .unwrap();
            until("Codex reports", || {
                core.session_snapshot.awaited().is_empty()
            })
            .await;
            let out = ask(&core, "codex", THREAD).await;
            assert_eq!(out["running"], true);
            for surface in out["surfaces"].as_array().unwrap() {
                assert!(surface.get("command").is_none(), "{surface}");
            }
            drop(answer);
            watching.abort();
        }

        #[tokio::test(start_paused = true)]
        async fn a_stalled_provider_holds_back_only_its_own_sessions() {
            let home = tempfile::tempdir().unwrap();
            codex_thread(home.path(), 0);
            let (core, answer) = stalled(home.path(), SessionPartition::Claude);
            let watching = tokio::spawn(super::super::super::watch(core.clone()));
            until("Codex reports", || {
                core.session_snapshot.awaited() == [SessionPartition::Claude].into()
            })
            .await;
            let out = ask(&core, "codex", THREAD).await;
            assert_eq!(out["surfaces"][0]["available"], true);
            assert_eq!(out["running"], false);
            drop(answer);
            watching.abort();
        }

        #[tokio::test]
        async fn a_session_a_fleet_worker_owns_is_not_resumed() {
            let home = tempfile::tempdir().unwrap();
            codex_thread(home.path(), 0);
            let core = core_with(home.path(), Arc::new(FleetOwnsAll));
            // Unlisted, and listed as a stopped row discovery kept.
            let unlisted = ask(&core, "codex", THREAD).await;
            core.session_snapshot.lock().unwrap().1 = vec![DiscoveredSession {
                target: Target::new(SessionKind::Codex, THREAD),
                title: "t".into(),
                directory: Some("/work".into()),
                updated_at_ms: None,
                host: None,
                live: false,
                holder: None,
            }];
            let listed = ask(&core, "codex", THREAD).await;
            for out in [unlisted, listed] {
                for surface in out["surfaces"].as_array().unwrap() {
                    assert_eq!(surface["available"], false, "{surface}");
                    assert!(surface.get("command").is_none() && surface.get("url").is_none());
                }
                assert_eq!(out["surfaces"][0]["reason"], "in_use");
                assert_eq!(out["running"], Value::Null);
            }
        }

        #[tokio::test]
        async fn an_archived_codex_thread_is_ended_without_discovery() {
            let home = tempfile::tempdir().unwrap();
            codex_thread(home.path(), 1);
            let core = core(home.path());
            let out = ask(&core, "codex", THREAD).await;
            assert_eq!(out["surfaces"][0]["kind"], "app");
            assert_eq!(out["surfaces"][0]["reason"], "ended");
        }

        #[tokio::test]
        async fn cloud_hermes_and_unknown_sessions_say_why() {
            let home = tempfile::tempdir().unwrap();
            let core = core(home.path());
            let capy = ask(&core, "capy", "jam_01ABC").await;
            assert_eq!(capy["running"], Value::Null);
            assert_eq!(capy["surfaces"][0]["reason"], "remote");
            let hermes = ask(&core, "hermes", "default").await;
            assert_eq!(hermes["surfaces"][0]["reason"], "no_resume");
            let aider = ask(&core, "aider", THREAD).await;
            assert_eq!(aider["surfaces"][0]["reason"], "unknown");
            let refused = super::super::super::call(
                &core,
                "sessions.surfaces",
                json!({"source": "codex", "session_id": THREAD, "path": "/tmp"}),
            )
            .await
            .unwrap();
            assert!(refused.is_err(), "unknown fields are refused");
        }
    }
}
