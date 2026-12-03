//! Actual observation/release/carryover boundaries, with test-owned harnesses.
use super::*;
use crate::relay::store::{Registration, StoreHandle};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct KeptHome(Option<tempfile::TempDir>);
impl Drop for KeptHome {
    fn drop(&mut self) {
        if let Some(home) = self.0.take() {
            eprintln!(
                "retained incomplete observed-spawn fixture: {}",
                home.keep().display()
            );
        }
    }
}
struct OpenObservation(Option<std::sync::mpsc::Sender<()>>);
impl OpenObservation {
    fn release(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}
impl Drop for OpenObservation {
    fn drop(&mut self) {
        self.release();
    }
}
struct HeldObservation {
    pause: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
    old_target: String,
    held: AtomicBool,
    wait_exit: AtomicUsize,
}
impl Observe for HeldObservation {
    fn observe(&self, watched: &[Watched]) -> Vec<Observation> {
        let pause = self.pause.lock().unwrap().take();
        if let Some((entered, release)) = pause {
            self.held.store(true, Ordering::Release);
            let _ = entered.send(());
            let released = release.recv_timeout(Duration::from_secs(10)).is_ok();
            self.wait_exit
                .store(if released { 1 } else { 2 }, Ordering::Release);
            self.held.store(false, Ordering::Release);
            assert!(
                released,
                "fixture safety expiry is failure, not an observation result"
            );
        }
        watched
            .iter()
            .map(|agent| Observation {
                process: if agent.target.id == self.old_target {
                    ProcessLiveness::Exited
                } else {
                    ProcessLiveness::Running
                },
                work: WorkState::Working,
                turn_in_progress: true,
            })
            .collect()
    }
}
fn held_observer(
    core: &Core,
    old: &Registration,
) -> (
    Arc<HeldObservation>,
    tokio::sync::oneshot::Receiver<()>,
    OpenObservation,
) {
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    let observer = Arc::new(HeldObservation {
        pause: Mutex::new(Some((entered, proceed))),
        old_target: old.target.id.clone(),
        held: AtomicBool::new(false),
        wait_exit: AtomicUsize::new(0),
    });
    core.ledger().set_observer(observer.clone());
    (observer, waiting, OpenObservation(Some(release)))
}
fn replacement(old: &Registration, same_actor: bool) -> Registration {
    let mut next = old.clone();
    if !same_actor {
        next.agent_id = "actor-current-generation".into();
    }
    next.target.id = "01a1235e-70e1-7cb1-8619-e2c8bf3bdbff".into();
    next.spawn.as_mut().unwrap().invocation_id = "inv_current_generation".into();
    next
}
fn persist_replacement(core: &Core, next: &Registration) {
    let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
    other
        .update_current(|s| {
            s.remove(&next.name);
            s.add(next.clone(), Secret::new("at_test_current"));
        })
        .unwrap();
    core.store.update_current(|_| ()).unwrap();
}

#[tokio::test]
async fn node_carryover_then_absence_stops_only_the_verified_current_invocation() {
    for competing in [false, true] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        observed(&core);
        spawn(&core, "w1").await;
        core.observe_spawned().await;
        let old = named(&core, "w1");
        core.remember_absent_spawn_cleanup(&old);
        let mut foreign = old.clone();
        foreign.spawn.as_mut().unwrap().invocation_id = "inv_competing".into();
        if competing {
            core.ledger()
                .lock()
                .observed_spawn_scopes
                .get_mut("w1")
                .unwrap()
                .push(SpawnStopScope::of(&foreign).unwrap());
        }
        let next_node = NodeInfo {
            node_id: "node_desktop_2".into(),
            node_name: "renamed-desktop".into(),
        };
        core.carry_over_spawned(&next_node);
        let current = named(&core, "w1");
        let scope = SpawnStopScope::of(&current).unwrap();
        let (scopes, memo) = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.observed_spawn_scopes["w1"].clone(),
                state.absent_cleanups[0].clone(),
            )
        };
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        other.update_current(|s| s.remove("w1")).unwrap();
        let result = core.stop_absent_spawned(&current);
        let stopped = spawner.stopped.lock().unwrap().clone();
        let held_foreign = core
            .ledger()
            .lock()
            .observed_spawn_scopes
            .get("w1")
            .cloned();
        core.stop().await;
        assert_eq!(
            current.spawn.as_ref().unwrap().invocation_id,
            old.spawn.as_ref().unwrap().invocation_id
        );
        assert_eq!(current.spawn.as_ref().unwrap().node_id, next_node.node_id);
        assert!(scopes.contains(&scope));
        assert!(!scopes.contains(&SpawnStopScope::of(&old).unwrap()));
        assert!(
            same_absent_spawn_scope(&memo, &current),
            "carryover preserves exact memo progress with its verified new node"
        );
        if competing {
            assert!(matches!(result, Ok(false)));
            assert!(stopped.is_empty());
            assert!(held_foreign
                .unwrap()
                .contains(&SpawnStopScope::of(&foreign).unwrap()));
        } else {
            assert!(matches!(result, Ok(true)));
            assert_eq!(stopped, vec![current.target.clone()]);
        }
        drop(core);
        drop(home.0.take());
    }
}

#[tokio::test]
async fn a_late_observation_cannot_apply_old_exit_to_a_same_name_replacement() {
    for same_actor in [false, true] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        observed(&core);
        spawn(&core, "w1").await;
        core.observe_spawned().await;
        let old = named(&core, "w1");
        let (observer, entered, mut release) = held_observer(&core, &old);
        let watching = core.clone();
        let mut pending = tokio::spawn(async move {
            watching.observe_spawned().await;
        });
        let started = tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .is_ok();
        let current = replacement(&old, same_actor);
        persist_replacement(&core, &current);
        core.observe_spawned().await;
        let expected = core.ledger().lock().record_for(&current).cloned();
        let was_held = observer.held.load(Ordering::Acquire);
        release.release();
        let completed = tokio::time::timeout(Duration::from_secs(15), &mut pending).await;
        let actual = core.ledger().lock().record_for(&current).cloned();
        let ended = core.spawned_seen_ended();
        let slots = core.spawn_slots();
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;
        assert!(started && was_held);
        assert_eq!(observer.wait_exit.load(Ordering::Acquire), 1);
        assert!(matches!(completed, Ok(Ok(()))));
        assert!(expected.as_ref().is_some_and(|r| r
            .process
            .is_some_and(|p| p.state == ProcessLiveness::Running)));
        assert_eq!(
            actual, expected,
            "old Exited/unfinished state must not replace current Running record"
        );
        assert!(!ended.contains("w1"));
        assert_eq!(slots.held, 1);
        assert!(stopped.is_empty());
        drop(core);
        drop(home.0.take());
    }
}

#[tokio::test]
async fn owned_release_invalidates_the_actual_held_observation_before_a_new_generation() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    observed(&core);
    spawn(&core, "w1").await;
    core.observe_spawned().await;
    let old = named(&core, "w1");
    let (observer, entered, mut release) = held_observer(&core, &old);
    let watching = core.clone();
    let mut pending = tokio::spawn(async move {
        watching.observe_spawned().await;
    });
    let started = tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .is_ok();
    let answer = core
        .clone()
        .answer_release(ReleaseRequest {
            invocation_id: "release_owned".into(),
            name: "w1".into(),
            expected_agent_id: Some(old.agent_id.clone()),
        })
        .await;
    CoreHost(Arc::downgrade(&core)).sent(&answer); // actual release-result handoff retires its inventory hold
    let current = replacement(&old, false);
    persist_replacement(&core, &current);
    core.observe_spawned().await;
    let before = core.ledger().lock().record_for(&current).cloned();
    let was_held = observer.held.load(Ordering::Acquire);
    release.release();
    let completed = tokio::time::timeout(Duration::from_secs(15), &mut pending).await;
    let (record, scopes) = {
        let ledger = core.ledger();
        let state = ledger.lock();
        (
            state.record_for(&current).cloned(),
            state.observed_spawn_scopes.get("w1").cloned(),
        )
    };
    let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
    other.update_current(|s| s.remove("w1")).unwrap();
    let stopped_current = core.stop_absent_spawned(&current);
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;
    assert!(started && was_held);
    assert_eq!(observer.wait_exit.load(Ordering::Acquire), 1);
    assert!(matches!(completed, Ok(Ok(()))));
    assert_eq!(
        answer,
        wire::action_output("release_owned", wire::released("w1"))
    );
    assert_eq!(record, before);
    assert_eq!(
        scopes,
        Some(vec![SpawnStopScope::of(&current).unwrap()]),
        "retired A cannot be republished after release"
    );
    assert!(
        matches!(stopped_current, Ok(true)),
        "late A must not poison exact B absent cleanup"
    );
    assert_eq!(stopped, vec![old.target, current.target]);
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn owned_old_forget_preserves_a_newer_observed_record_and_reclaimed_entry() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    let observer = observed(&core);
    spawn(&core, "w1").await;
    core.observe_spawned().await;
    let old = named(&core, "w1");
    let current = replacement(&old, false);
    persist_replacement(&core, &current);
    observer.set("w1", ProcessLiveness::Exited, WorkState::Idle, false);
    core.observe_spawned().await;
    let before = {
        let ledger = core.ledger();
        let state = ledger.lock();
        (
            state.record_for(&current).cloned(),
            state.reclaimed.iter().cloned().collect::<Vec<_>>(),
        )
    };
    core.stop_spawned(&old);
    let after = {
        let ledger = core.ledger();
        let state = ledger.lock();
        (
            state.record_for(&current).cloned(),
            state.reclaimed.iter().cloned().collect::<Vec<_>>(),
        )
    };
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;
    assert!(before.0.is_some() && before.1.iter().any(|r| r.agent_id == current.agent_id));
    assert_eq!(
        after, before,
        "retiring A cannot erase B lifecycle or reclaimed evidence by name"
    );
    assert_eq!(stopped, vec![old.target]);
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn observed_end_rechecks_its_predicate_inside_the_actual_harness_worker() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    spawn(&core, "w1").await;
    let current = named(&core, "w1");
    let caller = std::thread::current().id();
    let checked = Arc::new(Mutex::new(None));
    let did_check = checked.clone();
    let denied = core
        .end_spawned_if(
            &current,
            Some(Arc::new(move || {
                *did_check.lock().unwrap() = Some(std::thread::current().id());
                false
            })),
        )
        .await;
    let no_stop = spawner.stopped.lock().unwrap().is_empty();
    let allowed = core.end_spawned_if(&current, Some(Arc::new(|| true))).await;
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;
    assert!(matches!(denied, Ok(false)) && no_stop);
    assert!(
        checked
            .lock()
            .unwrap()
            .is_some_and(|thread| thread != caller),
        "the final check runs in the actual blocking harness closure"
    );
    assert!(matches!(allowed, Ok(true)));
    assert_eq!(stopped, vec![current.target]);
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn observed_idle_admission_rechecks_after_its_actual_action_lock_wait() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    spawn(&core, "w1").await;
    let old = named(&core, "w1");
    let action = core.lock_spawn_action("w1").await;
    let check_core = core.clone();
    let expected = old.clone();
    let checks = Arc::new(AtomicUsize::new(0));
    let checked = checks.clone();
    let check = Arc::new(move || {
        checked.fetch_add(1, Ordering::AcqRel);
        check_core
            .store
            .update_current(|store| {
                store
                    .registration_named("w1")
                    .is_some_and(|current| same_observed_spawn_scope(&expected, current))
            })
            .unwrap_or(false)
    });
    let mut waiting = Box::pin(core.end_idle_grok_leader_checked(&old, None, check));
    let queued = futures_util::poll!(&mut waiting).is_pending();
    let checks_while_locked = checks.load(Ordering::Acquire);
    let current = replacement(&old, true);
    persist_replacement(&core, &current);
    let before = core.store.read(|s| {
        (
            s.registration_named("w1").cloned(),
            s.tokens.get("w1").cloned(),
        )
    });
    drop(action);
    let result = tokio::time::timeout(Duration::from_secs(5), &mut waiting).await;
    drop(waiting);
    let after = core.store.read(|s| {
        (
            s.registration_named("w1").cloned(),
            s.tokens.get("w1").cloned(),
        )
    });
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;
    assert!(
        queued && checks_while_locked == 0,
        "actual held action precedes the observation predicate"
    );
    assert!(matches!(result, Ok(Ok(()))));
    assert_eq!(checks.load(Ordering::Acquire), 1);
    assert_eq!(
        after, before,
        "old same-actor idle observation cannot adopt the replacement invocation"
    );
    assert!(stopped.is_empty());
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn a_post_store_snapshot_observation_cannot_overwrite_a_newer_published_generation() {
    for same_actor in [false, true] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        let observer = observed(&core);
        spawn(&core, "w1").await;
        core.observe_spawned().await;
        let old = named(&core, "w1");
        observer.set("w1", ProcessLiveness::Exited, WorkState::Idle, false);
        let (mut release, entered) =
            super::super::reconcile::publication_probe::arm(&core.store.path());
        let watching = core.clone();
        let mut pending = tokio::spawn(async move {
            watching.observe_spawned().await;
        });
        let captured_old_store = matches!(
            tokio::time::timeout(Duration::from_secs(2), entered).await,
            Ok(Ok(()))
        );
        let current = replacement(&old, same_actor);
        persist_replacement(&core, &current);
        observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
        core.observe_spawned().await;
        let expected = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.record_for(&current).cloned(),
                state.record_spawn_scopes.get("w1").cloned(),
                state.reclaimed.iter().cloned().collect::<Vec<_>>(),
            )
        };
        let held_after_new_publication = release.exited.load(Ordering::Acquire) == 0;
        release.release();
        let completed = tokio::time::timeout(Duration::from_secs(15), &mut pending).await;
        let actual = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.record_for(&current).cloned(),
                state.record_spawn_scopes.get("w1").cloned(),
                state.reclaimed.iter().cloned().collect::<Vec<_>>(),
            )
        };
        let ended = core.spawned_seen_ended();
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;
        assert!(captured_old_store && held_after_new_publication);
        assert_eq!(release.exited.load(Ordering::Acquire), 1);
        assert!(matches!(completed, Ok(Ok(()))));
        assert!(expected.0.as_ref().is_some_and(|record| record
            .process
            .is_some_and(|p| p.state == ProcessLiveness::Running)));
        assert_eq!(
            actual, expected,
            "A's actual pre-B Store snapshot cannot reset the newer B record or reclaimed state"
        );
        assert!(!ended.contains("w1") && stopped.is_empty());
        drop(core);
        drop(home.0.take());
    }
}

#[tokio::test]
async fn old_forget_keeps_new_process_or_takeover_binding_of_the_same_invocation() {
    for (process_changed, takeover_changed) in [(true, false), (false, true), (true, true)] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner);
        let observer = observed(&core);
        spawn(&core, "w1").await;
        core.observe_spawned().await;
        let old = named(&core, "w1");
        let mut current = old.clone();
        if process_changed {
            current.spawn.as_mut().unwrap().process = Some(SpawnedProcess {
                pid: 98765,
                start: 1234,
            });
        }
        if takeover_changed {
            current.spawn.as_mut().unwrap().taken_over_at = Some("2026-12-03T18:00:00Z".into());
        }
        persist_replacement(&core, &current);
        observer.set("w1", ProcessLiveness::Exited, WorkState::Idle, false);
        core.observe_spawned().await;
        let before = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.record_for(&current).cloned(),
                state.record_spawn_scopes.get("w1").cloned(),
                state.reclaimed.iter().cloned().collect::<Vec<_>>(),
                state.reclaimed_spawn_scopes.get("w1").cloned(),
            )
        };
        // The actual conditional retirement stage of a teardown captured
        // before the same invocation acquired a new process/takeover binding.
        core.forget_spawned(&old);
        let after = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.record_for(&current).cloned(),
                state.record_spawn_scopes.get("w1").cloned(),
                state.reclaimed.iter().cloned().collect::<Vec<_>>(),
                state.reclaimed_spawn_scopes.get("w1").cloned(),
            )
        };
        let current_scope = SpawnStopScope::of(&current).unwrap();
        let preserved_scope = core
            .ledger()
            .lock()
            .observed_spawn_scopes
            .get("w1")
            .is_some_and(|scopes| scopes.contains(&current_scope));
        core.stop().await;
        assert!(SpawnStopScope::of(&old)
            .unwrap()
            .same_invocation(&current_scope));
        assert_ne!(SpawnStopScope::of(&old), Some(current_scope.clone()));
        assert!(before.0.is_some() && before.3 == Some(current_scope));
        assert_eq!(
            after, before,
            "same invocation is insufficient to erase a newer full process/takeover binding"
        );
        assert!(preserved_scope);
        drop(core);
        drop(home.0.take());
    }
}
