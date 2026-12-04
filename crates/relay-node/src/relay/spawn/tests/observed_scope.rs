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
    finished: AtomicBool,
}
impl Observe for HeldObservation {
    fn observe(&self, watched: &[Watched]) -> Vec<Observation> {
        let pause = self.pause.lock().unwrap().take();
        let held_call = pause.is_some();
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
        let observed = watched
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
            .collect();
        if held_call {
            self.finished.store(true, Ordering::Release);
        }
        observed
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
        finished: AtomicBool::new(false),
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
        // Preserve a missed deadline, but never detach a still-pending
        // observation supervisor before ledger reads or Core shutdown.
        let timeout_cleanup = if completed.is_err() {
            pending.abort();
            Some(pending.await)
        } else {
            None // Ready consumed the handle; never poll a late-ready result again
        };
        // Aborting the async supervisor cannot cancel its already-running
        // blocking observer. Release it above, and observe its actual return
        // separately before fixture shutdown. KeptHome survives any failure.
        let observer_finished = tokio::time::timeout(Duration::from_secs(5), async {
            while !observer.finished.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let actual = core.ledger().lock().record_for(&current).cloned();
        let ended = core.spawned_seen_ended();
        let slots = core.spawn_slots();
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;
        assert!(started && was_held);
        assert_eq!(observer.wait_exit.load(Ordering::Acquire), 1);
        assert!(
            timeout_cleanup
                .as_ref()
                .is_none_or(|settled| match settled {
                    Ok(()) => true, // completion may win the race immediately before abort
                    Err(error) => error.is_cancelled(),
                }),
            "a timed-out async supervisor is settled before fixture shutdown"
        );
        assert!(
            observer_finished,
            "released blocking observation returned before Core shutdown"
        );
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
    let held_ticket = core
        .ledger()
        .lock()
        .current_observation_for_test(&SpawnStopScope::of(&old).unwrap());
    let ticket_was_current = held_ticket
        .as_ref()
        .is_some_and(|ticket| core.ledger().lock().observation_current(ticket));
    let answer = core
        .clone()
        .answer_release(ReleaseRequest {
            invocation_id: "release_owned".into(),
            name: "w1".into(),
            expected_agent_id: Some(old.agent_id.clone()),
        })
        .await;
    CoreHost(Arc::downgrade(&core)).sent(&answer); // actual release-result handoff retires its inventory hold
                                                   // Observe invalidation BEFORE any B persistence/observation can invalidate
                                                   // A independently and mask a missing retirement edge.
    let ticket_retired_before_b = held_ticket
        .as_ref()
        .is_some_and(|ticket| !core.ledger().lock().observation_current(ticket));
    let current = replacement(&old, false);
    persist_replacement(&core, &current);
    core.observe_spawned().await;
    let before = core.ledger().lock().record_for(&current).cloned();
    let was_held = observer.held.load(Ordering::Acquire);
    release.release();
    let completed = tokio::time::timeout(Duration::from_secs(15), &mut pending).await;
    if completed.is_err() {
        pending.abort();
        let _ = pending.await; // settle only the still-pending async supervisor
    }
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
    assert!(
        ticket_was_current && ticket_retired_before_b,
        "owned release must retire A's real held ticket before B can supersede it"
    );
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
    let worker = Arc::new(Mutex::new(None));
    let eligible = Arc::new(AtomicBool::new(true));
    let expired = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let mut release = OpenObservation(Some(resume_tx));
    let worker_seen = worker.clone();
    let expiry_seen = expired.clone();
    let probe = super::super::release::final_worker_probe::arm(
        &core.store.path(),
        &current.target,
        move || {
            *worker_seen.lock().unwrap() = Some(std::thread::current().id());
            let _ = entered_tx.send(());
            if resume_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                expiry_seen.store(true, Ordering::Release);
            }
        },
    );
    let did_check = checked.clone();
    let check_eligible = eligible.clone();
    let checking_core = core.clone();
    let expected = current.clone();
    let mut pending = tokio::spawn(async move {
        checking_core
            .end_spawned_if(
                &expected,
                Some(Arc::new(move || {
                    *did_check.lock().unwrap() = Some(std::thread::current().id());
                    check_eligible.load(Ordering::Acquire)
                })),
            )
            .await
    });
    let entered = matches!(
        tokio::time::timeout(Duration::from_secs(2), entered_rx).await,
        Ok(Ok(()))
    );
    let unstarted_while_held = checked.lock().unwrap().is_none()
        && spawner.stopped.lock().unwrap().is_empty()
        && eligible.load(Ordering::Acquire);
    // Revoke only after the actual final release worker has entered and is
    // held. An earlier predicate in another worker cannot authorize release.
    eligible.store(false, Ordering::Release);
    release.release();
    let denied = tokio::time::timeout(Duration::from_secs(5), &mut pending).await;
    if denied.is_err() {
        pending.abort();
        let _ = pending.await;
    }
    // Aborting the async supervisor does not stop its plain blocking worker.
    // Observe the guard at the END of that actual closure separately.
    let drain_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !probe.finished() && std::time::Instant::now() < drain_deadline {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let worker_drained = probe.finished();
    let primary_timely = matches!(denied, Ok(Ok(Ok(false))));
    let no_stop = spawner.stopped.lock().unwrap().is_empty();
    let predicate_worker = *checked.lock().unwrap();
    let actual_worker = *worker.lock().unwrap();
    let allowed = if primary_timely && worker_drained {
        core.end_spawned_if(&current, Some(Arc::new(|| true))).await
    } else {
        Err("primary release worker did not settle successfully".to_string())
    };
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;
    assert!(entered && unstarted_while_held && !expired.load(Ordering::Acquire));
    assert!(
        primary_timely && worker_drained && no_stop,
        "actual primary worker must settle before a fresh positive"
    );
    assert!(
        predicate_worker.is_some()
            && predicate_worker == actual_worker
            && predicate_worker != Some(caller),
        "the final predicate and dispatch barrier belong to the actual same harness worker"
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
        // Preserve a missed deadline, but never detach a still-pending
        // observation supervisor before ledger reads or Core shutdown.
        let timeout_cleanup = if completed.is_err() {
            pending.abort();
            Some(pending.await)
        } else {
            None // Ready consumed the handle; never poll a late-ready result again
        };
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
        assert!(
            timeout_cleanup
                .as_ref()
                .is_none_or(|settled| match settled {
                    Ok(()) => true, // completion may win the race immediately before abort
                    Err(error) => error.is_cancelled(),
                }),
            "a timed-out async supervisor is settled before fixture shutdown"
        );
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

#[tokio::test]
async fn n31_absent_observed_projection_keeps_exact_scope_and_rejects_changed_owners() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    observed(&core);
    spawn(&core, "w1").await;
    core.observe_spawned().await;
    let old = named(&core, "w1");
    core.remember_absent_spawn_cleanup(&old);
    let current = replacement(&old, false);
    persist_replacement(&core, &current);
    core.observe_spawned().await;
    let scope = SpawnStopScope::of(&current).unwrap();
    let (record, history) = {
        let ledger = core.ledger();
        let state = ledger.lock();
        (
            state.record_for(&current).cloned().unwrap(),
            state.observed_spawn_scopes["w1"].clone(),
        )
    };
    let expected = core.spawned_work();
    let actual_observation = record.work.is_some() && expected.contains_key("w1");
    let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
    other.update_current(|s| s.remove("w1")).unwrap();
    // The same real maintenance path that refreshes the Store in the failing
    // post-commit read-error journey must not stop A or erase observed B.
    core.retry_absent_spawn_cleanups().await;
    let absent_projection = core.spawned_work();
    let (retained_record, retained_scope) = {
        let ledger = core.ledger();
        let state = ledger.lock();
        (
            state.agents.get("w1").cloned(),
            state.record_spawn_scopes.get("w1").cloned(),
        )
    };
    let disk_absent = other
        .update_current(|s| s.registration_named("w1").is_none())
        .unwrap();

    // A present but not yet observed replacement cannot borrow B's turn.
    let mut newer = replacement(&current, false);
    newer.agent_id = "actor-next-observed-generation".into();
    newer.spawn.as_mut().unwrap().invocation_id = "inv_next_observed_generation".into();
    persist_replacement(&core, &newer);
    let different_scope_hidden = core.spawned_work().is_empty();
    let mut unspawned = newer.clone();
    unspawned.spawn = None;
    persist_replacement(&core, &unspawned);
    let ordinary_row_hidden = core.spawned_work().is_empty();
    let mut archived = current.clone();
    archived.archived_at = Some("2026-12-03T00:00:00Z".into());
    persist_replacement(&core, &archived);
    let archived_row_hidden = core.spawned_work().is_empty();
    other.update_current(|s| s.remove("w1")).unwrap();
    core.store.update_current(|_| ()).unwrap();

    // These negative controls remove one actual proof component at a time.
    // They exercise projection only and never manufacture a stop authority.
    core.ledger().lock().record_spawn_scopes.remove("w1");
    let unbound_hidden = core.spawned_work().is_empty();
    core.ledger()
        .lock()
        .record_spawn_scopes
        .insert("w1".into(), scope.clone());
    core.ledger().lock().observed_spawn_scopes.remove("w1");
    let unobserved_hidden = core.spawned_work().is_empty();
    core.ledger()
        .lock()
        .observed_spawn_scopes
        .insert("w1".into(), history);
    core.ledger().lock().agents.get_mut("w1").unwrap().work = None;
    let missing_turn_hidden = core.spawned_work().is_empty();
    core.ledger()
        .lock()
        .agents
        .insert("w1".into(), record.clone());
    let restored_projection = core.spawned_work();
    core.ledger().lock().retire_observed_scope(&scope);
    let retired_hidden = core.spawned_work().is_empty();
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;

    assert!(actual_observation && disk_absent);
    assert_eq!(retained_record, Some(record));
    assert_eq!(retained_scope, Some(scope));
    assert_eq!(absent_projection, expected);
    assert_eq!(restored_projection, expected);
    assert!(different_scope_hidden && ordinary_row_hidden && archived_row_hidden);
    assert!(unbound_hidden && unobserved_hidden && missing_turn_hidden && retired_hidden);
    assert!(
        stopped.is_empty(),
        "old A has no stop authority over observed B"
    );
    drop(core);
    drop(home.0.take());
}

#[cfg(unix)]
#[tokio::test]
async fn n31_scheduled_exit_keeps_observation_owned_until_real_queue_bookkeeping_finishes() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n31_scheduled_exit_keeps_observation_owned_until_real_queue_bookkeeping_finishes"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    use crate::relay::op_sender::http::tests::fake_engine;
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner);
    let observer = observed(&core);
    spawn(&core, "w1").await;
    observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
    core.observe_spawned().await;
    // Spawn's queued delivery resolves its registration when it runs. Drain
    // it before changing the origin or installing the measured queue gate.
    let setup_drained = crate::relay::daemon::lifecycle_probe::within(
        Duration::from_secs(5),
        core.deliveries_stopped(),
    )
    .await;
    if !matches!(setup_drained, Ok(true)) {
        core.stop().await;
        assert!(
            matches!(setup_drained, Ok(true)),
            "actual setup delivery pump settled before measured origin"
        );
        return;
    }
    let (entered, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut release = OpenObservation(Some(release_tx));
    let gate = Arc::new(Mutex::new(Some((entered, release_rx))));
    let exit = Arc::new(AtomicUsize::new(0));
    let finished = exit.clone();
    let requests = Arc::new(AtomicUsize::new(0));
    let gets = requests.clone();
    let (base, server) = fake_engine(Box::new(move |request| {
        if request.method != "GET" || request.path.split('?').next() != Some("/v1/deliveries") {
            return Some((404, "{\"ok\":false}".into()));
        }
        gets.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, release)) = gate.lock().unwrap().take() {
            let _ = entered.send(());
            let opened = release.recv_timeout(Duration::from_secs(10)).is_ok();
            finished.store(if opened { 1 } else { 2 }, Ordering::Release);
        }
        Some((200, "{\"ok\":true,\"data\":[]}".into()))
    }));
    core.store
        .update_current(|store| {
            store
                .registrations
                .iter_mut()
                .find(|r| r.name == "w1")
                .unwrap()
                .base_url = base;
        })
        .unwrap();
    // Establish the actual current-origin Running observation before exit.
    core.observe_spawned().await;
    observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, true);
    let mut events = core.hub.subscribe();
    core.schedule_spawn_observation(true);
    let entered = matches!(
        tokio::time::timeout(Duration::from_secs(2), entered_rx).await,
        Ok(Ok(()))
    );
    let owned_while_held = core.ledger().lock().observing;
    // Forced scheduling is an even stronger due check than waiting15seconds.
    // It must return without replacing the admitted pass's ticket.
    core.schedule_spawn_observation(true);
    let owned_after_second_request = core.ledger().lock().observing;
    release.release();
    let warning = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match events.recv().await {
                Ok(event)
                    if event.topic == crate::relay::protocol::Topic::Activity
                        && event.data["message"].as_str().is_some_and(|line| {
                            line.contains("Spawned agent @w1 is no longer running")
                                && line.contains("middle of a turn")
                        }) =>
                {
                    break Some(event)
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break None,
            }
        }
    })
    .await;
    let settled = tokio::time::timeout(Duration::from_secs(2), async {
        while core.ledger().lock().observing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let pending = core
        .ledger()
        .lock()
        .agents
        .get("w1")
        .and_then(|record| record.unfinished.as_ref())
        .and_then(|unfinished| unfinished.pending_deliveries);
    let reclaimed_pending = core
        .ledger()
        .lock()
        .reclaimed
        .iter()
        .find(|row| row.name == "w1")
        .and_then(|row| row.unfinished.pending_deliveries);
    core.stop().await;
    drop(server); // joins the exact fake HTTP worker after explicit gate release

    assert!(entered && owned_while_held && owned_after_second_request);
    assert_eq!(
        exit.load(Ordering::Acquire),
        1,
        "safety expiry is never a response witness"
    );
    assert!(matches!(warning, Ok(Some(_))) && settled);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(pending, Some(0));
    assert_eq!(reclaimed_pending, Some(0));
    drop(core);
    drop(home.0.take());
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n31_unobserved_replacement_after_snapshot_refuses_old_publication_then_fresh_pass_progresses(
) {
    for same_actor in [false, true] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        let observer = observed(&core);
        spawn(&core, "w1").await;
        core.observe_spawned().await;
        let old = named(&core, "w1");
        let expected = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.agents.get("w1").cloned(),
                state.record_spawn_scopes.get("w1").cloned(),
                state.reclaimed.iter().cloned().collect::<Vec<_>>(),
            )
        };
        observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, true);
        let (mut release, entered) =
            super::super::reconcile::publication_probe::arm(&core.store.path());
        let watching = core.clone();
        let mut pending = tokio::spawn(async move { watching.observe_spawned().await });
        let snapshot_held = matches!(
            tokio::time::timeout(Duration::from_secs(2), entered).await,
            Ok(Ok(()))
        );
        let current = replacement(&old, same_actor);
        // A distinct StoreHandle replaces the actual saved row. Deliberately
        // do NOT observe B or invalidate A's ledger ticket in this interval.
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        other
            .update_current(|s| {
                s.remove("w1");
                s.add(current.clone(), Secret::new("at_test_current"));
            })
            .unwrap();
        let held_before_release = release.exited.load(Ordering::Acquire) == 0;
        release.release();
        let completed = tokio::time::timeout(Duration::from_secs(15), &mut pending).await;
        let completed_in_time = matches!(&completed, Ok(Ok(())));
        let timeout_cleanup = if completed.is_err() {
            // The harness work completed before publication_probe. Reap only
            // this still-pending observation before any subsequent fixture work.
            pending.abort();
            Some(pending.await)
        } else {
            None // a Ready JoinHandle was already consumed; never poll it again
        };
        let actual = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.agents.get("w1").cloned(),
                state.record_spawn_scopes.get("w1").cloned(),
                state.reclaimed.iter().cloned().collect::<Vec<_>>(),
            )
        };
        let (fresh_input_matches, fresh) = if completed_in_time {
            // The locked publication read deliberately leaves the cached
            // Store unchanged. Start the positive with a genuinely adopted B,
            // not a second A observation that only discovers B afterward.
            let adopted = core.store.update_current(|_| ()).is_ok();
            let input_matches = adopted
                && core.store.read(|store| {
                    store.registration_named("w1").is_some_and(|row| {
                        row.archived_at.is_none() && same_observed_spawn_scope(row, &current)
                    })
                });
            let record = if input_matches {
                observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
                core.observe_spawned().await;
                core.ledger().lock().record_for(&current).cloned()
            } else {
                None
            };
            (input_matches, record)
        } else {
            (false, None) // cleanup never turns a failed timely witness into success
        };
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;

        assert!(snapshot_held && held_before_release);
        assert_eq!(release.exited.load(Ordering::Acquire), 1);
        assert!(
            completed_in_time,
            "observation missed its original bound: {timeout_cleanup:?}"
        );
        assert_eq!(
            actual, expected,
            "a stale same-name ticket alone cannot publish against changed disk"
        );
        assert!(
            fresh_input_matches,
            "the positive observes the actual adopted active B scope"
        );
        assert!(fresh.as_ref().is_some_and(|record| record
            .process
            .is_some_and(|seen| seen.state == ProcessLiveness::Running)
            && record
                .work
                .is_some_and(|seen| seen.state == WorkState::Working)));
        assert!(stopped.is_empty());
        drop(core);
        drop(home.0.take());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n31_publication_defers_under_real_ledger_contention_and_releases_the_store_fence() {
    struct LedgerOwner {
        release: OpenObservation,
        thread: Option<std::thread::JoinHandle<bool>>,
    }
    impl LedgerOwner {
        fn finish(&mut self) -> Option<std::thread::Result<bool>> {
            self.release.release();
            self.thread.take().map(|thread| thread.join())
        }
    }
    impl Drop for LedgerOwner {
        fn drop(&mut self) {
            let _ = self.finish();
        }
    }
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    let observer = observed(&core);
    spawn(&core, "w1").await;
    core.observe_spawned().await;
    let before = core.ledger().lock().agents.get("w1").cloned();
    observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, true);
    let (mut publication, entered) =
        super::super::reconcile::publication_probe::arm(&core.store.path());
    let watching = core.clone();
    let mut pending = tokio::spawn(async move { watching.observe_spawned().await });
    let snapshot_held = matches!(
        tokio::time::timeout(Duration::from_secs(2), entered).await,
        Ok(Ok(()))
    );
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holding = core.clone();
    let mut owner = LedgerOwner {
        release: OpenObservation(Some(release_tx)),
        thread: Some(std::thread::spawn(move || {
            let ledger = holding.ledger();
            let state = ledger.lock();
            let _ = locked_tx.send(());
            let released = release_rx.recv_timeout(Duration::from_secs(5)).is_ok();
            drop(state);
            released
        })),
    };
    let ledger_held = matches!(
        tokio::time::timeout(Duration::from_secs(2), locked_rx).await,
        Ok(Ok(()))
    );
    publication.release();
    let completed = tokio::time::timeout(Duration::from_secs(2), &mut pending).await;
    let deferred_before_release = matches!(&completed, Ok(Ok(())));
    let mut lock_path = core.store.path().into_os_string();
    lock_path.push(".lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(std::path::PathBuf::from(lock_path))
        .unwrap();
    let writer_unblocked = fs2::FileExt::try_lock_exclusive(&file).is_ok();
    let _ = fs2::FileExt::unlock(&file);
    let joined = owner.finish();
    // Reawait only a pending timeout; never repoll a consumed JoinHandle.
    let mut timeout_cleanup = None;
    let drained = if completed.is_err() {
        let drain = tokio::time::timeout(Duration::from_secs(5), &mut pending).await;
        let on_time = matches!(&drain, Ok(Ok(())));
        if drain.is_err() {
            // The real ledger owner is released/joined above. Abort and reap
            // only the still-pending task, retaining this failed drain witness.
            pending.abort();
            timeout_cleanup = Some(pending.await);
        }
        on_time
    } else {
        deferred_before_release
    };
    let after = core.ledger().lock().agents.get("w1").cloned();
    let retried = if deferred_before_release && drained {
        core.observe_spawned().await;
        core.ledger().lock().agents.get("w1").cloned()
    } else {
        None
    };
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;

    assert!(snapshot_held && ledger_held && deferred_before_release && writer_unblocked);
    assert!(
        matches!(joined, Some(Ok(true))) && drained,
        "owned publication drain failed: {timeout_cleanup:?}"
    );
    assert_eq!(
        after, before,
        "a contended ledger admits no partial publication"
    );
    assert!(retried.as_ref().is_some_and(|record| record
        .process
        .is_some_and(|seen| seen.state == ProcessLiveness::Exited)));
    assert!(stopped.is_empty());
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn n7_end_bookkeeping_retries_after_unknown_store_but_discards_revived_or_replaced_scope() {
    for phase in ["same", "revived", "replacement", "archived", "absent"] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner);
        let observer = observed(&core);
        spawn(&core, "w1").await;
        core.observe_spawned().await;
        let old = named(&core, "w1");
        let mut events = core.hub.subscribe();
        observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, true);
        let (mut release, entered) =
            super::super::reconcile::end_bookkeeping_probe::arm(&core.store.path());
        let watching = core.clone();
        let mut pending = tokio::spawn(async move { watching.observe_spawned().await });
        let reached = matches!(
            tokio::time::timeout(Duration::from_secs(5), entered).await,
            Ok(Ok(()))
        );
        let bytes = std::fs::read(core.store.path()).unwrap();
        if reached {
            std::fs::write(core.store.path(), b"{ malformed fixture").unwrap();
        }
        release.release();
        let completed = tokio::time::timeout(Duration::from_secs(15), &mut pending).await;
        let timely = matches!(&completed, Ok(Ok(())));
        if completed.is_err() {
            pending.abort();
            let _ = pending.await;
        }
        std::fs::write(core.store.path(), &bytes).unwrap();
        let held = core.ledger().lock().unfinished_ends.get("w1").cloned();
        let notices_before = n39_ended_notices(&mut events);
        if phase == "replacement" {
            persist_replacement(&core, &replacement(&old, false));
            observer.set("w1", ProcessLiveness::Running, WorkState::Idle, false);
        } else if phase == "revived" {
            observer.set("w1", ProcessLiveness::Running, WorkState::Idle, false);
        } else if phase == "archived" || phase == "absent" {
            let independent = StoreHandle::open(core.store.path(), &core.machine_prefix);
            independent
                .update_current(|s| {
                    if phase == "absent" {
                        s.remove("w1");
                    } else {
                        s.registrations
                            .iter_mut()
                            .find(|r| r.name == "w1")
                            .unwrap()
                            .archived_at = Some("2026-12-04T00:00:00Z".into());
                    }
                })
                .unwrap();
            core.store.update_current(|_| ()).unwrap();
        } else {
            core.store.update_current(|_| ()).unwrap();
        }
        if timely {
            core.observe_spawned().await;
        }
        let unfinished = core.ledger().lock().unfinished_ends.get("w1").cloned();
        let notices_after = n39_ended_notices(&mut events);
        if phase == "same" && timely {
            core.observe_spawned().await;
        }
        let duplicate_notices = n39_ended_notices(&mut events);
        core.stop().await;
        assert!(
            reached && timely,
            "real post-queue-read boundary settled before original bound"
        );
        assert_eq!(release.exited.load(Ordering::Acquire), 1);
        assert_eq!(
            held.as_ref().map(|(scope, turn)| (scope, *turn)),
            Some((&SpawnStopScope::of(&old).unwrap(), true))
        );
        assert_eq!(
            notices_before,
            Some(0),
            "failed fresh read is not a completed end"
        );
        assert!(
            unfinished.is_none(),
            "fresh successful pass settles or retires exact pending work"
        );
        assert_eq!(notices_after, Some(usize::from(phase == "same")), "{phase}");
        assert_eq!(
            duplicate_notices,
            Some(0),
            "settled bookkeeping is not repeated"
        );
        drop(core);
        drop(home.0.take());
    }
}

#[tokio::test]
async fn n35_observation_idle_action_defers_without_waiting_or_resetting_its_clock() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    spawn(&core, "w1").await;
    core.observe_spawned().await;
    let owner = named(&core, "w1");
    let clock = chrono::Utc::now() - chrono::Duration::hours(25);
    core.ledger()
        .lock()
        .agents
        .get_mut("w1")
        .unwrap()
        .idle_since = Some(clock);
    let action = core.lock_spawn_action("w1").await;
    let checks = Arc::new(AtomicUsize::new(0));
    let hit = checks.clone();
    let mut attempt = Box::pin(core.try_end_idle_grok_leader_checked(
        &owner,
        None,
        Arc::new(move || {
            hit.fetch_add(1, Ordering::SeqCst);
            false
        }),
    ));
    let early = match futures_util::poll!(&mut attempt) {
        std::task::Poll::Ready(result) => Some(result),
        std::task::Poll::Pending => None,
    };
    let deferred = matches!(&early, Some(Ok(())));
    let checks_while_held = checks.load(Ordering::SeqCst);
    let clock_while_held = core.ledger().lock().agents.get("w1").unwrap().idle_since;
    drop(action);
    // Drain an implementation that incorrectly awaited the action before
    // reporting the latched failure; this predicate always vetoes effects.
    let drained = match early {
        Some(result) => Some(result),
        None => crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), &mut attempt)
            .await
            .ok(),
    };
    drop(attempt);
    let accepted = Arc::new(AtomicUsize::new(0));
    let allowed = accepted.clone();
    let fresh = if drained.is_some() {
        Some(
            core.try_end_idle_grok_leader_checked(
                &owner,
                None,
                Arc::new(move || {
                    allowed.fetch_add(1, Ordering::SeqCst);
                    false
                }),
            )
            .await,
        )
    } else {
        None
    };
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;
    assert!(deferred && checks_while_held == 0 && clock_while_held == Some(clock));
    assert!(matches!(drained, Some(Ok(()))) && matches!(fresh, Some(Ok(()))));
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "uncontended current admission reaches its predicate"
    );
    assert!(stopped.is_empty());
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn n35_advertised_agents_and_slots_use_one_captured_registration_view() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner);
    let observer = observed(&core);
    spawn(&core, "w1").await;
    observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, false);
    core.observe_spawned().await;
    let captured = core.spawned_registrations();
    assert_eq!(captured.len(), 1);
    let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
    other
        .update_current(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.name == "w1")
                .unwrap()
                .spawn
                .as_mut()
                .unwrap()
                .process = Some(super::super::launch::SpawnedProcess {
                pid: 9901,
                start: 881,
            })
        })
        .unwrap();
    core.store.update_current(|_| ()).unwrap();
    // This invokes the actual production snapshot helper after a real
    // independent save, not a claimed scheduler/network interleaving.
    let older = core.spawn_advertisement_from(&[], &[], &captured);
    let newer = core.spawn_advertisement(&[], &[]);
    core.stop().await;
    assert_eq!(older.live.agents.len(), 1);
    assert!(!older.live.agents[0].holds_slot);
    assert_eq!(older.live.slots.held, 0);
    assert_eq!(newer.live.agents.len(), 1);
    assert!(newer.live.agents[0].holds_slot);
    assert_eq!(newer.live.slots.held, 1);
    drop(core);
    drop(home.0.take());
}

#[cfg(unix)]
#[tokio::test]
async fn n35_ended_gate_store_failure_retries_exact_cleanup_without_repeating_end_notice() {
    use crate::relay::daemon::lifecycle_probe::{joined_within, within, SyncProbe};
    use crate::relay::op_sender::http::tests::fake_engine;
    use crate::relay::store::{Destination, GateEnrolment, LaunchGate, Reply};
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n35_ended_gate_store_failure_retries_exact_cleanup_without_repeating_end_notice"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    struct Restore {
        path: std::path::PathBuf,
        old: std::path::PathBuf,
        moved: std::cell::Cell<bool>,
        directory_created: std::cell::Cell<bool>,
    }
    impl Restore {
        fn restore(&self) -> std::io::Result<()> {
            if self.moved.get() {
                if self.directory_created.get() {
                    std::fs::remove_dir(&self.path)?;
                    self.directory_created.set(false);
                }
                std::fs::rename(&self.old, &self.path)?;
                self.moved.set(false);
            }
            Ok(())
        }
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            // In particular, failed create_dir must not remove a directory
            // this fixture never created or panic again during unwinding.
            let _ = self.restore();
        }
    }
    // Actual filesystem setup-failure control: move succeeded, directory
    // creation failed. Restore directly once the injected blocker is removed.
    let restore_home = tempfile::tempdir().unwrap();
    let setup = Restore {
        path: restore_home.path().join("store"),
        old: restore_home.path().join("backup"),
        moved: std::cell::Cell::new(false),
        directory_created: std::cell::Cell::new(false),
    };
    std::fs::write(&setup.path, b"original fixture store").unwrap();
    std::fs::rename(&setup.path, &setup.old).unwrap();
    setup.moved.set(true);
    std::fs::write(&setup.path, b"create-dir blocker").unwrap();
    let directory_failed = std::fs::create_dir(&setup.path).is_err();
    std::fs::remove_file(&setup.path).unwrap();
    let original_path = setup.path.clone();
    drop(setup);
    assert!(directory_failed);
    assert_eq!(
        std::fs::read(original_path).unwrap(),
        b"original fixture store"
    );
    for phase in ["store-failed", "store-failed-unknown", "owed"] {
        let (base, seen) = fake_engine(Box::new(|r| {
            if r.path == "/v1/agent" {
                assert_eq!(r.method, "DELETE");
                assert_eq!(
                    r.header("Authorization"),
                    Some("Bearer rg_end_cleanup_fixture")
                );
                Some((204, String::new()))
            } else {
                assert_eq!(r.method, "GET");
                assert!(r.path == "/v1/deliveries" || r.path.starts_with("/v1/deliveries?"));
                // The exact invocation holds a launch credential; queue reads
                // use it too, rather than the persisted ordinary token.
                assert_eq!(
                    r.header("Authorization"),
                    Some("Bearer rg_end_cleanup_fixture")
                );
                Some((200, "{\"ok\":true,\"data\":[]}".into()))
            }
        }));
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner);
        let observer = observed(&core);
        spawn(&core, "w1").await;
        let setup = within(Duration::from_secs(5), core.deliveries_stopped()).await;
        if !matches!(setup, Ok(true)) {
            core.stop().await;
            assert!(matches!(setup, Ok(true)));
            return;
        }
        core.store
            .update_current(|s| {
                let r = s.registrations.iter_mut().find(|r| r.name == "w1").unwrap();
                r.base_url = base.clone();
                if phase == "owed" {
                    r.reply_with_final_answer = Some(true);
                }
            })
            .unwrap();
        observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
        core.observe_spawned().await;
        let owner = named(&core, "w1");
        let invocation = owner.spawn.as_ref().unwrap().invocation_id.clone();
        let exact_scope = crate::relay::spawn::SpawnStopScope::of(&owner).unwrap();
        let now = chrono::Utc::now();
        core.store.launch_gates(|g| {
            g.0.insert(
                "w1".into(),
                LaunchGate {
                    invocation_id: invocation.clone(),
                    gate_url: base.clone(),
                    agent_id: "gate-ended-owner".into(),
                    token: Secret::new("rg_end_cleanup_fixture"),
                    gate: GateEnrolment::launched(now, now + chrono::Duration::hours(1)),
                },
            );
        });
        if phase == "owed" {
            core.store
                .update_current(|s| {
                    s.replies = Some(vec![Reply {
                        agent_id: owner.agent_id.clone(),
                        message_id: "owed".into(),
                        destination: Destination::thread("owed"),
                        claimed: Some(false),
                        sender_name: Some("alice".into()),
                        sender_address: None,
                        channel_id: Some("dmch_fixture".into()),
                        routing_version: Some(1),
                    }])
                })
                .unwrap();
        }
        let expected = core
            .store
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        let probe = SyncProbe::new(&core.store.path());
        let held = core.gate_locks.get("w1").lock_owned().await;
        let mut events = core.hub.subscribe();
        observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, true);
        let watching = core.clone();
        let mut pending = tokio::spawn(async move {
            watching.observe_spawned().await;
        });
        let entered = within(Duration::from_secs(5), async {
            while probe.ended_gate_waits() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let restore = Restore {
            path: core.store.path(),
            old: core.store.path().with_extension("ended-gate-original"),
            moved: std::cell::Cell::new(false),
            directory_created: std::cell::Cell::new(false),
        };
        if entered && phase.starts_with("store-failed") {
            std::fs::rename(&restore.path, &restore.old).unwrap();
            restore.moved.set(true);
            std::fs::create_dir(&restore.path).unwrap();
            restore.directory_created.set(true);
        }
        drop(held);
        let (on_time, joined) = joined_within(Duration::from_secs(5), &mut pending).await;
        let normal = on_time && matches!(joined, Ok(Ok(())));
        if joined.is_err() {
            pending.abort();
            let _ = pending.await;
        }
        let retained = core
            .ledger()
            .lock()
            .unfinished_ends
            .get("w1")
            .map(|(scope, _)| scope.clone());
        let no_delete = seen.lock().unwrap().iter().all(|r| r.path != "/v1/agent");
        let held_gate = core.store.launch_gates(|g| g.0.get("w1").cloned());
        let first_notices = n39_ended_notices(&mut events);
        restore.restore().unwrap();
        if phase == "store-failed-unknown" {
            observer.set("w1", ProcessLiveness::Unknown, WorkState::Unknown, false);
        }
        if normal {
            core.observe_spawned().await;
            core.observe_spawned().await;
        }
        let repeat_notices = n39_ended_notices(&mut events);
        let waiting_scope = core
            .ledger()
            .lock()
            .unfinished_ends
            .get("w1")
            .map(|(scope, _)| scope.clone());
        let waiting_gate = core.store.launch_gates(|g| g.0.contains_key("w1"));
        let deletes_before_settlement = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/v1/agent")
            .count();
        if phase == "owed" && normal {
            core.store.update_current(|s| s.replies = None).unwrap();
            // The real unchanged Exited reconciliation must perform cleanup;
            // no direct helper invocation may hide a lost retry marker.
            core.observe_spawned().await;
            core.observe_spawned().await;
        }
        let settled_notices = n39_ended_notices(&mut events);
        let final_pending = core.ledger().lock().unfinished_ends.contains_key("w1");
        let calls = seen.lock().unwrap().clone();
        let left = core.store.launch_gates(|g| g.0.contains_key("w1"));
        let saved = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        core.stop().await;
        drop(seen);
        assert!(entered && normal && no_delete && held_gate.is_some());
        assert_eq!(
            retained,
            Some(exact_scope.clone()),
            "both owed and Store-unknown retain the exact captured end"
        );
        assert_eq!(waiting_scope, (phase == "owed").then_some(exact_scope));
        assert_eq!(waiting_gate, phase == "owed");
        assert_eq!(
            deletes_before_settlement,
            usize::from(phase != "owed"),
            "no Gate DELETE while reply is still owed"
        );
        let store_was_unknown = phase.starts_with("store-failed");
        assert_eq!(
            first_notices,
            Some(usize::from(!store_was_unknown)),
            "an unreadable current Store cannot publish the old holder's end notice"
        );
        assert_eq!(
            repeat_notices,
            Some(usize::from(store_was_unknown)),
            "the preserved exact end publishes once after current ownership can be verified again"
        );
        assert_eq!(
            first_notices
                .zip(repeat_notices)
                .map(|(first, repeat)| first + repeat),
            Some(1),
            "owed and Store-unknown paths both converge to exactly one verified notice"
        );
        assert_eq!(
            settled_notices,
            Some(0),
            "later cleanup never repeats the ended notice"
        );
        assert!(!final_pending && !left);
        let deletes: Vec<_> = calls.iter().filter(|r| r.path == "/v1/agent").collect();
        assert_eq!(deletes.len(), 1);
        assert!(deletes[0].header("Authorization") == Some("Bearer rg_end_cleanup_fixture"));
        assert_eq!(
            saved, expected,
            "owner/token rows unchanged by local end bookkeeping"
        );
        drop(core);
        drop(home.0.take());
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n37_absent_teardown_keeps_failed_release_and_retires_only_confirmed_or_taken_over() {
    for phase in ["failed", "panic", "confirmed", "taken-over"] {
        let home = tempfile::tempdir().unwrap();
        let panic_dropped = Arc::new(AtomicUsize::new(0));
        let spawner = Arc::new(FakeSpawner {
            unreleasable: phase != "confirmed",
            release_panic: (phase == "panic").then(|| panic_dropped.clone()),
            ..Default::default()
        });
        let core = core(home.path(), spawner.clone());
        observed(&core);
        spawn(&core, "w1").await;
        if phase == "taken-over" {
            core.store
                .update_current(|s| {
                    s.registrations
                        .iter_mut()
                        .find(|r| r.name == "w1")
                        .unwrap()
                        .spawn
                        .as_mut()
                        .unwrap()
                        .taken_over_at = Some(chrono::Utc::now().to_rfc3339());
                })
                .unwrap();
        }
        core.observe_spawned().await;
        let captured = named(&core, "w1");
        core.remember_absent_spawn_cleanup(&captured);
        StoreHandle::open(core.store.path(), &core.machine_prefix)
            .update_current(|s| s.remove("w1"))
            .unwrap();
        core.retry_absent_spawn_cleanups().await;
        let memo = !core.ledger().lock().absent_cleanups.is_empty();
        let retained = core.ledger().lock().record_spawn_scopes.contains_key("w1");
        let stops = spawner.stopped.lock().unwrap().len();
        core.stop().await;
        assert_eq!(
            memo,
            matches!(phase, "failed" | "panic"),
            "{phase}: release refusal or panic preserves responsibility"
        );
        assert_eq!(
            retained,
            matches!(phase, "failed" | "panic"),
            "{phase}: no premature ledger retirement"
        );
        assert_eq!(
            stops,
            usize::from(phase != "taken-over"),
            "the person's takeover is never stopped"
        );
        assert_eq!(
            panic_dropped.load(Ordering::SeqCst),
            0,
            "unknown worker panic payload is safely retained instead of unwound"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn n37_cancelled_idle_waiter_retains_action_until_release_and_final_bookkeeping() {
    use crate::relay::daemon::lifecycle_probe::{joined_within, within};
    use crate::relay::op_sender::http::tests::fake_engine;
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n37_cancelled_idle_waiter_retains_action_until_release_and_final_bookkeeping"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    let (base, seen) = fake_engine(Box::new(|r| {
        if r.method == "POST" && r.path == "/v1/agents/heartbeat" {
            assert_eq!(r.header("Authorization"), Some("Bearer at_live_w1"));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&r.body).unwrap(),
                serde_json::json!({})
            );
            Some((200, "{\"ok\":true,\"data\":{}}".into()))
        } else if r.method == "DELETE" {
            assert_eq!(r.path, "/v1/agents/w1");
            assert_eq!(r.header("Authorization"), Some("Bearer rk_live_test0000"));
            assert!(r.body.is_empty());
            Some((204, String::new()))
        } else {
            assert_eq!(r.method, "GET", "unexpected idle fixture route: {}", r.path);
            assert!(r.path == "/v1/deliveries" || r.path.starts_with("/v1/deliveries?"));
            assert_eq!(r.header("Authorization"), Some("Bearer at_live_w1"));
            Some((200, "{\"ok\":true,\"data\":[]}".into()))
        }
    }));
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    // Keep the account/node fixture offline; only the captured registration
    // uses this loopback responder. Node provisioning is outside this case.
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    observed(&core);
    spawn(&core, "w1").await;
    // The real spawn may queue initial delivery work. Settle that owner
    // before redirecting the registration to the measured HTTP responder.
    let setup_drained = matches!(
        within(Duration::from_secs(5), core.deliveries_stopped()).await,
        Ok(true)
    );
    if !setup_drained {
        let stopped = within(Duration::from_secs(10), core.stop()).await.is_ok();
        drop(seen); // actual responder worker is joined before hard failure
        assert!(
            setup_drained,
            "initial spawn delivery did not settle; stop completed={stopped}"
        );
        unreachable!();
    }
    core.store
        .update_current(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.name == "w1")
                .unwrap()
                .base_url = base.clone();
        })
        .unwrap();
    core.observe_spawned().await;
    let owner = named(&core, "w1");
    let ledger_owned_before = core.ledger().lock().record_for(&owner).is_some();
    let final_action_held = Arc::new(AtomicBool::new(false));
    let final_observed = final_action_held.clone();
    let final_core = core.clone();
    let _final_ledger = super::super::before_forget_probe::once(
        &core.store.path(),
        "w1",
        Box::new(move || {
            final_observed.store(
                final_core.try_lock_spawn_action("w1").is_none(),
                Ordering::Release,
            );
        }),
    );
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    *spawner.stop_pause.lock().unwrap() = Some((entered, blocked));
    let mut release = OpenObservation(Some(release));
    let owned = core.clone();
    let mut caller = tokio::spawn(async move {
        owned
            .try_end_idle_grok_leader_checked(&owner, None, Arc::new(|| true))
            .await
    });
    let reached = matches!(within(Duration::from_secs(5), waiting).await, Ok(Ok(())));
    caller.abort();
    let (aborted_on_time, aborted) = joined_within(Duration::from_secs(2), &mut caller).await;
    let action_held = core.try_lock_spawn_action("w1").is_none();
    let owned_before = {
        let draining = core.blocking_writes_stopped();
        tokio::pin!(draining);
        futures_util::poll!(&mut draining).is_pending()
    };
    release.release();
    let settled = matches!(
        within(Duration::from_secs(10), core.blocking_writes_stopped()).await,
        Ok(true)
    );
    let action_free = core.try_lock_spawn_action("w1").is_some();
    let removed = core.store.read(|s| s.registration_named("w1").is_none());
    let stops = spawner.stopped.lock().unwrap().len();
    let releases = spawner.releases.load(Ordering::SeqCst);
    let ledger_retired = !core.ledger().lock().record_spawn_scopes.contains_key("w1");
    let final_held = final_action_held.load(Ordering::Acquire);
    core.stop().await;
    drop(seen);
    assert!(reached && aborted_on_time && matches!(aborted, Ok(Err(ref e)) if e.is_cancelled()));
    assert!(
        action_held && owned_before,
        "a dropped caller must not release the actual worker's action or writer ownership"
    );
    assert!(
        settled && action_free && removed && ledger_owned_before && ledger_retired && final_held && releases == 1 && stops >= 1,
        "one confirming release retains its action through the actual final ledger boundary; idempotent stop is allowed"
    );
    drop(core);
    drop(home.0.take());
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[cfg(unix)]
#[tokio::test]
async fn n37_blocked_absent_teardown_does_not_block_healthy_queue_polling() {
    use crate::relay::daemon::lifecycle_probe::within;
    use crate::relay::op_sender::http::tests::fake_engine;
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n37_blocked_absent_teardown_does_not_block_healthy_queue_polling"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    let (base, seen) = fake_engine(Box::new(|r| {
        if r.method == "POST" && r.path == "/v1/agents/heartbeat" {
            assert!(
                matches!(
                    r.header("Authorization"),
                    Some("Bearer at_live_w1") | Some("Bearer at_live_w2")
                ),
                "only the two actually spawned fixture identities"
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&r.body).unwrap(),
                serde_json::json!({})
            );
            Some((200, "{\"ok\":true,\"data\":{}}".into()))
        } else if r.method == "PATCH"
            && matches!(r.path.as_str(), "/v1/agents/w1" | "/v1/agents/w2")
        {
            // The real poll also publishes ordinary roster presence. Serve
            // that documented operation without weakening the queue witness.
            assert_eq!(r.header("Authorization"), Some("Bearer rk_live_test0000"));
            let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            let fields = body.as_object().expect("typed agent update object");
            assert!(fields
                .keys()
                .all(|k| matches!(k.as_str(), "status" | "metadata")));
            let status = body["status"].as_str().expect("explicit roster status");
            assert!(matches!(status, "active" | "idle"));
            if let Some(metadata) = body.get("metadata") {
                assert!(metadata.is_object());
            }
            let name = r.path.strip_prefix("/v1/agents/").unwrap();
            Some((200, serde_json::json!({"ok": true, "data": {
                "id": format!("agent_{name}"), "name": name, "type": "agent", "status": status,
                "metadata": body.get("metadata").cloned().unwrap_or_else(|| serde_json::json!({}))
            }}).to_string()))
        } else {
            assert_eq!(
                r.method, "GET",
                "unexpected healthy-poll fixture route: {}",
                r.path
            );
            assert!(r.path == "/v1/deliveries" || r.path.starts_with("/v1/deliveries?"));
            assert!(
                matches!(
                    r.header("Authorization"),
                    Some("Bearer at_live_w1") | Some("Bearer at_live_w2")
                ),
                "only the two actually spawned fixture identities"
            );
            Some((200, "{\"ok\":true,\"data\":[]}".into()))
        }
    }));
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    // Keep the account/node fixture offline; only the captured registration
    // uses this loopback responder. Node provisioning is outside this case.
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    observed(&core);
    spawn(&core, "w1").await;
    spawn(&core, "w2").await;
    core.store
        .update_current(|s| {
            for registration in &mut s.registrations {
                registration.base_url = base.clone();
            }
        })
        .unwrap();
    core.observe_spawned().await;
    let captured = named(&core, "w1");
    core.remember_absent_spawn_cleanup(&captured);
    StoreHandle::open(core.store.path(), &core.machine_prefix)
        .update_current(|s| s.remove("w1"))
        .unwrap();
    let setup_drained = matches!(
        within(Duration::from_secs(5), core.deliveries_stopped()).await,
        Ok(true)
    );
    seen.lock().unwrap().clear();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    *spawner.stop_pause.lock().unwrap() = Some((entered, blocked));
    let mut release = OpenObservation(Some(release));
    let returned = within(Duration::from_secs(2), core.retry_gate_cleanups())
        .await
        .is_ok();
    let reached = matches!(within(Duration::from_secs(5), waiting).await, Ok(Ok(())));
    let still_held = core.try_lock_spawn_action("w1").is_none();
    let before = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| {
            r.method == "GET"
                && r.path.starts_with("/v1/deliveries")
                && r.header("Authorization") == Some("Bearer at_live_w2")
        })
        .count();
    // A successful setup read satisfies the safety net. Make this one
    // measured poll actually due; the production scheduler must issue it.
    core.make_queue_due_for_lifecycle_fixture("w2");
    let polled = within(Duration::from_secs(3), core.poll_once())
        .await
        .is_ok();
    let healthy_read = within(Duration::from_secs(3), async {
        loop {
            let read = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| {
                    r.method == "GET"
                        && r.path.starts_with("/v1/deliveries")
                        && r.header("Authorization") == Some("Bearer at_live_w2")
                })
                .count()
                > before;
            if read {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let one_pass = core.ledger().lock().cleaning_absent;
    release.release();
    let settled = matches!(
        within(Duration::from_secs(10), core.blocking_writes_stopped()).await,
        Ok(true)
    );
    core.stop().await;
    drop(seen);
    assert!(
        returned && reached && still_held && one_pass,
        "actual blocked release stays separately owned"
    );
    assert!(
        setup_drained && polled && healthy_read,
        "a due healthy queue gets a new read before teardown is released: setup_drained={setup_drained}, polled={polled}, healthy_read={healthy_read}, before={before}"
    );
    assert!(settled && core.ledger().lock().absent_cleanups.is_empty());
    drop(core);
    drop(home.0.take());
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n38_reclaimed_only_predecessor_follows_same_invocation_publication_and_keeps_foreign_scope(
) {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n38_reclaimed_only_predecessor_follows_same_invocation_publication_and_keeps_foreign_scope"
        ),
        Duration::from_secs(40),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    for phase in [
        "same-scope",
        "new-process",
        "taken-over",
        "foreign-invocation",
        "unknown-same-scope",
        "unknown-new-process",
    ] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        let observer = observed(&core);
        spawn(&core, "w1").await;
        let setup_drained = crate::relay::daemon::lifecycle_probe::within(
            Duration::from_secs(5),
            core.deliveries_stopped(),
        )
        .await;
        if !matches!(setup_drained, Ok(true)) {
            core.stop().await;
            assert!(
                matches!(setup_drained, Ok(true)),
                "{phase}: setup pump must settle"
            );
            return;
        }
        let old = named(&core, "w1");
        let old_scope = SpawnStopScope::of(&old).unwrap();
        let token = core.store.read(|s| s.tokens["w1"].clone());
        observer.set("w1", ProcessLiveness::Exited, WorkState::Idle, false);
        core.observe_spawned().await;
        let reclaimed_before = core
            .ledger()
            .lock()
            .reclaimed
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let bound_before = core
            .ledger()
            .lock()
            .reclaimed_spawn_scopes
            .get("w1")
            .cloned();
        // Real durable absence and the normal observer prune only the record.
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        other.update_current(|s| s.remove("w1")).unwrap();
        core.store.update_current(|_| ()).unwrap();
        core.observe_spawned().await;
        let pruned_record = {
            let ledger = core.ledger();
            let state = ledger.lock();
            !state.agents.contains_key("w1")
                && !state.record_spawn_scopes.contains_key("w1")
                && state.reclaimed_spawn_scopes.get("w1") == Some(&old_scope)
                && state.reclaimed.iter().cloned().collect::<Vec<_>>() == reclaimed_before
        };
        let mut current = old.clone();
        match phase {
            "new-process" | "unknown-new-process" => {
                current.spawn.as_mut().unwrap().process = Some(SpawnedProcess {
                    pid: 48201,
                    start: 1,
                })
            }
            "taken-over" => {
                current.spawn.as_mut().unwrap().taken_over_at = Some("2026-12-01T00:00:00Z".into())
            }
            "foreign-invocation" => {
                current.spawn.as_mut().unwrap().invocation_id = "inv_foreign_reattachment".into()
            }
            _ => {}
        }
        let current_scope = SpawnStopScope::of(&current).unwrap();
        other
            .update_current(|s| s.add(current.clone(), token.clone()))
            .unwrap();
        core.store.update_current(|_| ()).unwrap();
        let saved_before = StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
            (
                s.registration_named("w1").cloned(),
                s.tokens.get("w1").cloned(),
            )
        });
        let unknown_preserved = if phase.starts_with("unknown-") {
            observer.set("w1", ProcessLiveness::Unknown, WorkState::Unknown, false);
            core.observe_spawned().await;
            let retained = {
                let ledger = core.ledger();
                let state = ledger.lock();
                !state.agents.contains_key("w1")
                    && !state.record_spawn_scopes.contains_key("w1")
                    && state.reclaimed_spawn_scopes.get("w1") == Some(&old_scope)
                    && state.reclaimed.iter().cloned().collect::<Vec<_>>() == reclaimed_before
            };
            let advertisement = core.spawn_advertisement(&[codex::ID], &[]);
            let exact_exit_projection = if phase == "unknown-same-scope" {
                core.spawn_slots().held == 0
                    && !core.spawned_live().contains(&current.target)
                    && core.spawned_seen_ended().contains("w1")
                    && core.spawned_inventory(&node()).is_empty()
                    && core
                        .spawned_agent_state(&current)
                        .is_some_and(|state| !state.holds_slot)
                    && advertisement
                        .live
                        .agents
                        .iter()
                        .any(|agent| agent.name == "w1" && !agent.holds_slot)
            } else {
                // Unknown on another process never inherits old process exit.
                core.spawn_slots().held == 1
                    && core
                        .spawned_agent_state(&current)
                        .is_some_and(|state| state.holds_slot)
            };
            Some(
                retained
                    && advertisement.live.reclaimed == reclaimed_before
                    && exact_exit_projection,
            )
        } else {
            None
        };
        observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
        core.observe_spawned().await;
        // A repeat observation must not leave the original exit advertised.
        core.observe_spawned().await;
        let (record, binding, reclaimed_binding, reclaimed_after) = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.record_for(&current).cloned(),
                state.record_spawn_scopes.get("w1").cloned(),
                state.reclaimed_spawn_scopes.get("w1").cloned(),
                state.reclaimed.iter().cloned().collect::<Vec<_>>(),
            )
        };
        let advertised = core.spawn_advertisement(&[codex::ID], &[]).live.reclaimed;
        let held = core.spawn_slots().held;
        let saved_after = StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
            (
                s.registration_named("w1").cloned(),
                s.tokens.get("w1").cloned(),
            )
        });
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;
        assert_eq!(
            reclaimed_before.len(),
            1,
            "{phase}: real exit created nonvacuous reclaimed evidence"
        );
        assert_eq!(bound_before, Some(old_scope.clone()), "{phase}");
        assert!(
            pruned_record,
            "{phase}: real absence pruning retained only reclaimed predecessor"
        );
        if phase.starts_with("unknown-") {
            assert_eq!(unknown_preserved, Some(true), "{phase}: Unknown preserves sole exit, no synthetic record/binding, and exact advertised evidence until Running");
        }
        assert_eq!(
            saved_after, saved_before,
            "{phase}: observation preserves full saved owner and credential"
        );
        assert_eq!(
            binding,
            Some(current_scope.clone()),
            "{phase}: only actual current observation publishes"
        );
        assert_eq!(
            record.as_ref().and_then(|r| r.process.map(|p| p.state)),
            Some(ProcessLiveness::Running),
            "{phase}"
        );
        assert_eq!(
            record.as_ref().and_then(|r| r.work.map(|p| p.state)),
            Some(WorkState::Working),
            "{phase}"
        );
        assert_eq!(
            held, 1,
            "{phase}: the observed running owner holds its slot"
        );
        assert!(
            stopped.is_empty(),
            "{phase}: no old or new process is stopped by publication"
        );
        if phase == "foreign-invocation" {
            assert!(!old_scope.same_invocation(&current_scope));
            assert_eq!(
                reclaimed_binding,
                Some(old_scope),
                "foreign predecessor is never erased by name"
            );
            assert_eq!(reclaimed_after, reclaimed_before);
            assert_eq!(advertised, reclaimed_before);
        } else {
            assert!(old_scope.same_invocation(&current_scope));
            assert!(reclaimed_binding.is_none() && reclaimed_after.is_empty() && advertised.is_empty(),
                "{phase}: matching reclaimed-only predecessor must not survive fresh running publication");
        }
        drop(core);
        drop(home.0.take());
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

fn n39_ended_notices(
    events: &mut tokio::sync::broadcast::Receiver<crate::relay::protocol::Event>,
) -> Option<usize> {
    let mut notices = 0;
    loop {
        match events.try_recv() {
            Ok(event) => {
                if event.topic == crate::relay::protocol::Topic::Activity
                    && event.data["message"]
                        .as_str()
                        .is_some_and(|line| line.contains("Spawned agent @w1 is no longer running"))
                {
                    notices += 1;
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => return Some(notices),
            Err(_) => return None,
        }
    }
}

#[tokio::test]
async fn n39_absence_pruning_retires_only_its_actual_ticket_and_keeps_cleanup_history_and_newer_publication(
) {
    use crate::relay::daemon::lifecycle_probe::{joined_within, within};
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(module_path!(), "::", "n39_absence_pruning_retires_only_its_actual_ticket_and_keeps_cleanup_history_and_newer_publication"),
        Duration::from_secs(70),
    ) else { return; };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    for newer in [false, true] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        let observer = observed(&core);
        spawn(&core, "w1").await;
        core.observe_spawned().await;
        let old = named(&core, "w1");
        let old_scope = SpawnStopScope::of(&old).unwrap();
        let token = core.store.read(|s| s.tokens["w1"].clone());
        let mut events = core.hub.subscribe();
        observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, true);
        let (mut release, entered) =
            super::super::reconcile::publication_probe::arm(&core.store.path());
        let watching = core.clone();
        let mut pending = tokio::spawn(async move {
            watching.observe_spawned().await;
        });
        let reached = matches!(within(Duration::from_secs(5), entered).await, Ok(Ok(())));
        // The publication probe is after the actual harness spawn_blocking join.
        // Any timeout below can safely abort just this async publication waiter.
        let old_ticket = core
            .ledger()
            .lock()
            .current_observation_for_test(&old_scope);
        let mut current = old.clone();
        let mut newer_ticket = None;
        let mut expected_record = None;
        let mut history = None;
        let mut pruning_witness = false;
        let mut absent_before_release = false;
        if reached {
            let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
            if newer {
                current = replacement(&old, false);
                other
                    .update_current(|s| {
                        s.remove("w1");
                        s.add(current.clone(), token.clone());
                    })
                    .unwrap();
                core.store.update_current(|_| ()).unwrap();
                observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
                core.observe_spawned().await;
                let ledger = core.ledger();
                let state = ledger.lock();
                newer_ticket =
                    state.current_observation_for_test(&SpawnStopScope::of(&current).unwrap());
                expected_record = state.record_for(&current).cloned();
                history = state.observed_spawn_scopes.get("w1").cloned();
            }
            other.update_current(|s| s.remove("w1")).unwrap();
            core.store.update_current(|_| ()).unwrap();
            if !newer {
                core.observe_spawned().await; // actual empty-registration prune
                let ledger = core.ledger();
                let state = ledger.lock();
                pruning_witness = !state.agents.contains_key("w1")
                    && !state.record_spawn_scopes.contains_key("w1")
                    && old_ticket
                        .as_ref()
                        .is_some_and(|ticket| !state.observation_current(ticket));
                history = state.observed_spawn_scopes.get("w1").cloned();
            }
            absent_before_release = other
                .try_read_current(|s| s.registrations.iter().all(|r| r.name != "w1"))
                .unwrap();
            // The newer ticket/binding must fence pruning while B really is
            // absent. The exact old scope is restored before its stale sample
            // resumes, to discriminate retirement of that ticket instead.
            if !newer {
                other
                    .update_current(|s| s.add(current.clone(), token.clone()))
                    .unwrap();
                core.store.update_current(|_| ()).unwrap();
            }
        }
        release.release();
        let (on_time, joined) = joined_within(Duration::from_secs(5), &mut pending).await;
        let normal = on_time && matches!(joined, Ok(Ok(())));
        if joined.is_err() {
            pending.abort();
            let _ = pending.await;
        }
        let (record_after_old, history_after_old, newer_still_current) = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.record_for(&current).cloned(),
                state.observed_spawn_scopes.get("w1").cloned(),
                newer_ticket
                    .as_ref()
                    .is_some_and(|ticket| state.observation_current(ticket)),
            )
        };
        let old_notices = n39_ended_notices(&mut events);
        if reached && normal {
            if newer {
                StoreHandle::open(core.store.path(), &core.machine_prefix)
                    .update_current(|s| s.add(current.clone(), token.clone()))
                    .unwrap();
                core.store.update_current(|_| ()).unwrap();
            }
            observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
            core.observe_spawned().await;
        }
        let fresh = core.ledger().lock().record_for(&current).cloned();
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;
        assert!(reached && normal && old_ticket.is_some() && absent_before_release);
        assert_eq!(release.exited.load(Ordering::Acquire), 1);
        assert!(
            history
                .as_ref()
                .is_some_and(|scopes| scopes.contains(&old_scope)),
            "ticket retirement never erases historical cleanup evidence"
        );
        assert_eq!(history_after_old, history);
        assert_eq!(
            old_notices,
            Some(0),
            "retired old sample cannot announce a restored or replaced owner"
        );
        if newer {
            assert!(newer_ticket.is_some() && newer_still_current);
            assert_eq!(
                record_after_old, expected_record,
                "newer ticket/binding block old pruning"
            );
        } else {
            assert!(
                pruning_witness && record_after_old.is_none(),
                "exact-scope restoration cannot revive the pruned old publication ticket"
            );
        }
        assert!(fresh.as_ref().is_some_and(|r| r
            .process
            .is_some_and(|p| p.state == ProcessLiveness::Running)));
        assert!(stopped.is_empty());
        drop(core);
        drop(home.0.take());
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[cfg(unix)]
#[tokio::test]
async fn n39_ended_bookkeeping_rechecks_actual_store_after_gate_wait_before_queue_result_or_notice()
{
    use crate::relay::daemon::lifecycle_probe::{joined_within, within, SyncProbe};
    use crate::relay::op_sender::http::tests::fake_engine;
    use crate::relay::store::{GateEnrolment, LaunchGate};
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(module_path!(), "::", "n39_ended_bookkeeping_rechecks_actual_store_after_gate_wait_before_queue_result_or_notice"),
        Duration::from_secs(120),
    ) else { return; };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    struct RestoreFile(std::path::PathBuf, Option<Vec<u8>>);
    impl RestoreFile {
        fn restore(&mut self) -> std::io::Result<()> {
            if let Some(bytes) = &self.1 {
                std::fs::write(&self.0, bytes)?;
                self.1 = None;
            }
            Ok(())
        }
    }
    impl Drop for RestoreFile {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }
    for phase in [
        "same",
        "replacement",
        "new-process",
        "taken-over",
        "archived",
        "absent",
        "unreadable",
    ] {
        let (base, seen) = fake_engine(Box::new(|request| {
            assert_eq!(
                request.header("Authorization"),
                Some("Bearer rg_ended_fresh_fixture")
            );
            if request.method == "GET" {
                assert!(
                    request.path == "/v1/deliveries" || request.path.starts_with("/v1/deliveries?")
                );
                Some((200, "{\"ok\":true,\"data\":[]}".into()))
            } else {
                assert_eq!((&*request.method, &*request.path), ("DELETE", "/v1/agent"));
                Some((204, String::new()))
            }
        }));
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        let observer = observed(&core);
        spawn(&core, "w1").await;
        let setup = within(Duration::from_secs(5), core.deliveries_stopped()).await;
        if !matches!(setup, Ok(true)) {
            core.stop().await;
            drop(seen);
            assert!(matches!(setup, Ok(true)));
            return;
        }
        core.store
            .update_current(|s| {
                s.registrations
                    .iter_mut()
                    .find(|r| r.name == "w1")
                    .unwrap()
                    .base_url = base.clone()
            })
            .unwrap();
        observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
        core.observe_spawned().await;
        let owner = named(&core, "w1");
        let scope = SpawnStopScope::of(&owner).unwrap();
        let invocation = owner.spawn.as_ref().unwrap().invocation_id.clone();
        let now = chrono::Utc::now();
        core.store.launch_gates(|gates| {
            gates.0.insert(
                "w1".into(),
                LaunchGate {
                    invocation_id: invocation,
                    gate_url: base.clone(),
                    agent_id: "gate-ended-fresh".into(),
                    token: Secret::new("rg_ended_fresh_fixture"),
                    gate: GateEnrolment::launched(now, now + chrono::Duration::hours(1)),
                },
            );
        });
        let held_launch_before = core.store.read(|s| s.launch_gates.0.clone());
        let probe = SyncProbe::new(&core.store.path());
        let held = core.gate_locks.get("w1").lock_owned().await;
        let mut events = core.hub.subscribe();
        observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, true);
        let watching = core.clone();
        let mut pending = tokio::spawn(async move {
            watching.observe_spawned().await;
        });
        let entered = within(Duration::from_secs(5), async {
            while probe.ended_gate_waits() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let mut restore = RestoreFile(core.store.path(), None);
        let original_rows = other
            .try_read_current(|s| (s.registrations.clone(), s.tokens.clone()))
            .unwrap();
        if entered {
            match phase {
                "replacement" => {
                    let next = replacement(&owner, false);
                    other
                        .update_current(|s| {
                            s.remove("w1");
                            s.add(next, Secret::new("at_new_ended_owner_fixture"));
                        })
                        .unwrap();
                }
                "new-process" | "taken-over" => {
                    other
                        .update_current(|s| {
                            let spawn = s
                                .registrations
                                .iter_mut()
                                .find(|r| r.name == "w1")
                                .unwrap()
                                .spawn
                                .as_mut()
                                .unwrap();
                            if phase == "new-process" {
                                spawn.process = Some(SpawnedProcess {
                                    pid: 49001,
                                    start: 2,
                                });
                            } else {
                                spawn.taken_over_at = Some("2026-12-04T01:00:00Z".into());
                            }
                        })
                        .unwrap();
                }
                "archived" => {
                    other
                        .update_current(|s| {
                            s.registrations
                                .iter_mut()
                                .find(|r| r.name == "w1")
                                .unwrap()
                                .archived_at = Some("2026-12-04T00:00:00Z".into())
                        })
                        .unwrap();
                }
                "absent" => {
                    other.update_current(|s| s.remove("w1")).unwrap();
                }
                "unreadable" => {
                    restore.1 = Some(std::fs::read(core.store.path()).unwrap());
                    std::fs::write(core.store.path(), b"[").unwrap();
                }
                _ => {}
            }
        }
        // Capture current disk truth without observing/publishing B: the old
        // ticket and raw lifecycle record stay current in the ledger on purpose.
        let expected = if phase == "unreadable" {
            Some(original_rows)
        } else {
            Some(
                other
                    .try_read_current(|s| (s.registrations.clone(), s.tokens.clone()))
                    .unwrap(),
            )
        };
        drop(held);
        let (on_time, joined) = joined_within(Duration::from_secs(5), &mut pending).await;
        let normal = on_time && matches!(joined, Ok(Ok(())));
        if joined.is_err() {
            pending.abort();
            let _ = pending.await;
        }
        let (first_record, first_pending, first_bound) = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.agents.get("w1").cloned(),
                state
                    .unfinished_ends
                    .get("w1")
                    .map(|(scope, _)| scope.clone()),
                state.record_spawn_scopes.get("w1").cloned(),
            )
        };
        let first_notices = n39_ended_notices(&mut events);
        let first_calls = seen.lock().unwrap().clone();
        let first_launch = core.store.read(|s| s.launch_gates.0.clone());
        let restored = restore.restore().is_ok();
        if normal && restored && matches!(phase, "same" | "unreadable") {
            core.observe_spawned().await;
            core.observe_spawned().await;
        }
        let later_notices = n39_ended_notices(&mut events);
        let final_record = core.ledger().lock().agents.get("w1").cloned();
        let saved = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .try_read_current(|s| (s.registrations.clone(), s.tokens.clone()));
        let calls = seen.lock().unwrap().clone();
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;
        drop(seen); // owned fake thread settles before changed hard assertions
        assert!(
            entered && normal && restored,
            "actual Gate wait and owned observation must settle"
        );
        assert_eq!(first_bound, Some(scope.clone()));
        assert!(
            !held_launch_before.is_empty(),
            "actual launch credential makes this a nonvacuous release boundary"
        );
        let first_deletes = first_calls.iter().filter(|r| r.method == "DELETE").count();
        if phase == "same" {
            assert_eq!(first_deletes, 1);
            assert!(first_launch.is_empty());
        } else {
            assert_eq!(
                first_deletes, 0,
                "post-wait changed/unknown owner cannot delete the old Gate credential"
            );
            assert_eq!(
                first_launch, held_launch_before,
                "retain the exact complete volatile credential map"
            );
        }
        assert!(first_record.as_ref().is_some_and(|record| record
            .process
            .is_some_and(|p| p.state == ProcessLiveness::Exited)));
        if phase == "same" {
            assert_eq!(first_notices, Some(1));
            assert_eq!(later_notices, Some(0), "unchanged end reports only once");
            assert!(first_record.as_ref().is_some_and(|r| r.ended_notice_sent
                && r.unfinished
                    .as_ref()
                    .is_some_and(|u| u.pending_deliveries == Some(0))));
            assert!(first_pending.is_none());
        } else {
            assert_eq!(
                first_notices,
                Some(0),
                "changed/unknown Store scope cannot publish the old end"
            );
            assert!(first_record.as_ref().is_some_and(|r| !r.ended_notice_sent
                && r.unfinished
                    .as_ref()
                    .is_some_and(|u| u.pending_deliveries.is_none())));
            assert_eq!(first_pending, Some(scope));
            if phase == "unreadable" {
                assert_eq!(
                    later_notices,
                    Some(1),
                    "restored exact scope retries the unfinished end once"
                );
                assert!(final_record.as_ref().is_some_and(|r| r.ended_notice_sent
                    && r.unfinished
                        .as_ref()
                        .is_some_and(|u| u.pending_deliveries == Some(0))));
            }
        }
        if let Some(expected) = expected {
            assert_eq!(saved.unwrap(), expected);
        }
        assert_eq!(calls.iter().filter(|request| request.method == "DELETE").count(),
            usize::from(matches!(phase, "same" | "unreadable")),
            "exact same scope deletes once; restored unreadable scope retries once; changed scopes never delete");
        assert!(calls.iter().any(|request| request.method == "GET"));
        assert!(calls.iter().all(|request| request.method != "POST"));
        assert!(stopped.is_empty());
        drop(core);
        drop(home.0.take());
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n39_scope_reset_updates_status_slots_even_when_actual_apply_is_unchanged() {
    use crate::relay::daemon::lifecycle_probe::within;
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n39_scope_reset_updates_status_slots_even_when_actual_apply_is_unchanged"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    for phase in [
        "replacement-running",
        "process-running",
        "replacement-unknown",
        "same-running",
        "same-unknown",
    ] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        let observer = observed(&core);
        spawn(&core, "w1").await;
        observer.set("w1", ProcessLiveness::Exited, WorkState::Unknown, false);
        core.observe_spawned().await;
        let old = named(&core, "w1");
        let old_scope = SpawnStopScope::of(&old).unwrap();
        // Use the actual node-host status publication, not a fabricated status
        // or direct show_spawn_places call that could mask a missing signal.
        CoreHost(Arc::downgrade(&core)).state(SpawnStatus {
            state: SpawnState::Live,
            ..SpawnStatus::default()
        });
        let settled = within(Duration::from_secs(5), core.deliveries_stopped()).await;
        let initial_live = core.spawn_slots();
        let initial_shown = core.status().spawn.and_then(|s| s.slots);
        let token = core.store.read(|s| s.tokens["w1"].clone());
        let mut current = old.clone();
        if phase.starts_with("replacement") {
            current = replacement(&old, false);
        }
        if phase == "process-running" {
            current.spawn.as_mut().unwrap().process = Some(super::super::launch::SpawnedProcess {
                pid: 9909,
                start: 772,
            });
        }
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        other
            .update_current(|s| {
                s.remove("w1");
                s.add(current.clone(), token.clone());
            })
            .unwrap();
        core.store.update_current(|_| ()).unwrap();
        let expected = other
            .try_read_current(|s| (s.registrations.clone(), s.tokens.clone()))
            .unwrap();
        let prior_record = core.ledger().lock().agents.get("w1").cloned();
        let prior_binding = core.ledger().lock().record_spawn_scopes.get("w1").cloned();
        let actual_sample = if phase.ends_with("unknown") {
            ProcessLiveness::Unknown
        } else {
            ProcessLiveness::Running
        };
        observer.set("w1", actual_sample, WorkState::Working, false);
        core.observe_spawned().await;
        let live = core.spawn_slots();
        let shown = core.status().spawn.and_then(|s| s.slots);
        let (record, binding, reclaimed) = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.record_for(&current).cloned(),
                state.record_spawn_scopes.get("w1").cloned(),
                state.reclaimed_spawn_scopes.get("w1").cloned(),
            )
        };
        let saved = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .try_read_current(|s| (s.registrations.clone(), s.tokens.clone()));
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;
        assert!(matches!(settled, Ok(true)));
        assert_eq!(initial_live.held, 0);
        assert_eq!(initial_shown, Some(initial_live));
        assert!(prior_record
            .as_ref()
            .is_some_and(|record| !record.holds_slot()));
        assert_eq!(prior_binding, Some(old_scope.clone()));
        assert_eq!(live.held, if phase == "same-unknown" { 0 } else { 1 });
        assert_eq!(
            shown,
            Some(live),
            "actual status must follow scope-reset occupancy even without Revived"
        );
        assert_eq!(binding, SpawnStopScope::of(&current));
        assert!(record
            .as_ref()
            .is_some_and(|record| record.holds_slot() == (phase != "same-unknown")));
        if phase == "same-unknown" {
            assert_eq!(
                reclaimed,
                Some(old_scope),
                "unknown never undoes the unchanged scope's known exit"
            );
            assert!(record.as_ref().is_some_and(|record| record
                .process
                .is_some_and(|p| p.state == ProcessLiveness::Exited)));
        }
        assert_eq!(saved.unwrap(), expected);
        assert!(stopped.is_empty());
        drop(core);
        drop(home.0.take());
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n46_advertisement_captures_the_saved_spawn_after_its_real_reservation_drops() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    let observer = observed(&core);
    spawn(&core, "w1").await;
    observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
    core.observe_spawned().await;
    let drained = crate::relay::daemon::lifecycle_probe::within(
        Duration::from_secs(5),
        core.deliveries_stopped(),
    )
    .await;
    if !matches!(drained, Ok(true)) {
        core.stop().await;
        assert!(
            matches!(drained, Ok(true)),
            "actual setup delivery work must settle"
        );
        return;
    }
    let saved = named(&core, "w1");
    let token = core.store.read(|s| s.tokens["w1"].clone());
    core.store
        .update_current(|s| {
            s.remove("w1");
            s.spawn_max_agents = Some(1);
        })
        .unwrap();
    let (link, _) = NodeLink::detached(node());
    let reservation = core.reserve_place(&link, &request("w1")).unwrap();
    let reserved_before = core.spawn_slots();
    let published = Arc::new(AtomicBool::new(false));
    let witness = published.clone();
    let publishing = core.clone();
    let frame = core.spawn_advertisement_after_for_test(move || {
        // Actual Store save plus actual Reservation::drop at the production
        // snapshot/ledger handoff. No fabricated slot or reservation mutation.
        let added = publishing
            .store
            .update_current(|s| s.add(saved, token))
            .unwrap();
        drop(reservation);
        witness.store(added, Ordering::SeqCst);
    });
    let inventory = core.spawned_inventory(&node());
    let saved_after = StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
        (
            s.registration_named("w1").cloned(),
            s.tokens.get("w1").cloned(),
        )
    });
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;
    assert_eq!((reserved_before.held, reserved_before.reserved), (0, 1));
    assert!(
        published.load(Ordering::SeqCst),
        "the real saved row replaced a real reserved place"
    );
    assert_eq!((frame.live.slots.held, frame.live.slots.reserved), (1, 0));
    assert_eq!(frame.live.slots.free(), Some(0));
    assert_eq!(frame.live.agents.len(), 1);
    assert!(frame.live.agents[0].holds_slot && frame.live.agents[0].name == "w1");
    assert_eq!(inventory.len(), 1);
    assert!(saved_after.0.is_some() && saved_after.1.is_some());
    assert!(
        stopped.is_empty(),
        "advertisement never stops or reactivates the observed spawn"
    );
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn n46_pruned_exact_exit_keeps_notice_progress_and_unknown_projections_until_real_revival() {
    use crate::relay::daemon::lifecycle_probe::{joined_within, within};
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(module_path!(), "::", "n46_pruned_exact_exit_keeps_notice_progress_and_unknown_projections_until_real_revival"),
        Duration::from_secs(90),
    ) else { return; };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    for deferred in [false, true] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let spawner = Arc::new(FakeSpawner::default());
        let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
        let observer = observed(&core);
        spawn(&core, "w1").await;
        let drained = within(Duration::from_secs(5), core.deliveries_stopped()).await;
        if !matches!(drained, Ok(true)) {
            core.stop().await;
            assert!(matches!(drained, Ok(true)));
            return;
        }
        let saved = named(&core, "w1");
        let token = core.store.read(|s| s.tokens["w1"].clone());
        let scope = SpawnStopScope::of(&saved).unwrap();
        let mut events = core.hub.subscribe();
        observer.set("w1", ProcessLiveness::Exited, WorkState::Working, true);
        let mut boundary_ok = true;
        if deferred {
            // Pause actual end bookkeeping after the harness observation; a
            // physical unreadable Store prevents final owner proof and notice.
            let path = core.store.path();
            let backup = path.with_extension("n46-before-end");
            struct Restore {
                path: std::path::PathBuf,
                backup: std::path::PathBuf,
                moved: bool,
                created: bool,
            }
            impl Drop for Restore {
                fn drop(&mut self) {
                    if self.created {
                        let _ = std::fs::remove_dir(&self.path);
                    }
                    if self.moved {
                        let _ = std::fs::rename(&self.backup, &self.path);
                    }
                }
            }
            let (mut release, entered) = super::super::reconcile::end_bookkeeping_probe::arm(&path);
            let watching = core.clone();
            let mut pending = tokio::spawn(async move {
                watching.observe_spawned().await;
            });
            let reached = within(Duration::from_secs(5), entered)
                .await
                .is_ok_and(|r| r.is_ok());
            let mut restore = Restore {
                path: path.clone(),
                backup,
                moved: false,
                created: false,
            };
            if reached {
                restore.moved = std::fs::rename(&restore.path, &restore.backup).is_ok();
                if restore.moved {
                    restore.created = std::fs::create_dir(&restore.path).is_ok();
                }
            }
            release.release();
            let (on_time, outcome) = joined_within(Duration::from_secs(5), &mut pending).await;
            let normal = on_time && matches!(&outcome, Ok(Ok(())));
            if outcome.is_err() {
                pending.abort();
                let _ = pending.await;
            }
            boundary_ok = reached && restore.moved && restore.created && normal;
            drop(restore);
        } else {
            core.observe_spawned().await;
        }
        let first = n39_ended_notices(&mut events);
        let initial_record = core.ledger().lock().record_for(&saved).cloned();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        other.update_current(|s| s.remove("w1")).unwrap();
        core.store.update_current(|_| ()).unwrap();
        core.observe_spawned().await; // real absent-row prune
        let pruned = {
            let ledger = core.ledger();
            let state = ledger.lock();
            !state.agents.contains_key("w1")
                && !state.record_spawn_scopes.contains_key("w1")
                && state.reclaimed_spawn_scopes.get("w1") == Some(&scope)
        };
        other
            .update_current(|s| s.add(saved.clone(), token.clone()))
            .unwrap();
        core.store.update_current(|_| ()).unwrap();
        observer.set("w1", ProcessLiveness::Unknown, WorkState::Unknown, false);
        core.observe_spawned().await;
        let unknown_record = core.ledger().lock().record_for(&saved).cloned();
        let unknown_ad = core.spawn_advertisement(&[codex::ID], &[]);
        let unknown_projection = core.spawn_slots().held == 0
            && !core.spawned_live().contains(&saved.target)
            && core.spawned_seen_ended().contains("w1")
            && core.spawned_inventory(&node()).is_empty()
            && unknown_ad
                .live
                .agents
                .iter()
                .any(|r| r.name == "w1" && !r.holds_slot);
        let unknown_notices = n39_ended_notices(&mut events);
        observer.set("w1", ProcessLiveness::Exited, WorkState::Working, true);
        core.observe_spawned().await;
        core.observe_spawned().await;
        let resumed = core.ledger().lock().record_for(&saved).cloned();
        let resumed_notices = n39_ended_notices(&mut events);
        observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
        core.observe_spawned().await;
        let revived = core.ledger().lock().record_for(&saved).cloned();
        observer.set("w1", ProcessLiveness::Exited, WorkState::Working, true);
        core.observe_spawned().await;
        core.observe_spawned().await;
        let later_notices = n39_ended_notices(&mut events);
        let current = StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
            (
                s.registration_named("w1").cloned(),
                s.tokens.get("w1").cloned(),
            )
        });
        let stopped = spawner.stopped.lock().unwrap().clone();
        core.stop().await;
        assert!(boundary_ok && pruned);
        assert!(initial_record.as_ref().is_some_and(|r| !r.holds_slot()));
        assert_eq!(first, Some(if deferred { 0 } else { 1 }));
        assert_eq!(
            unknown_record, initial_record,
            "unknown uses the actual retained end episode"
        );
        assert!(unknown_projection);
        assert_eq!(unknown_notices, Some(0));
        assert_eq!(resumed_notices, Some(if deferred { 1 } else { 0 }));
        assert!(resumed
            .as_ref()
            .is_some_and(|r| !r.holds_slot() && r.ended_notice_sent));
        assert!(revived
            .as_ref()
            .is_some_and(|r| r.holds_slot() && !r.ended_notice_sent));
        assert_eq!(
            later_notices,
            Some(1),
            "a real revival permits one new end episode"
        );
        assert_eq!(current, (Some(saved), Some(token)));
        assert!(stopped.is_empty());
        drop(core);
        drop(home.0.take());
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n46_absent_competing_observed_scopes_keep_their_cleanup_veto_without_exit_evidence() {
    let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
    let spawner = Arc::new(FakeSpawner::default());
    let core = core(home.0.as_ref().unwrap().path(), spawner.clone());
    let observer = observed(&core);
    spawn(&core, "w1").await;
    let drained = crate::relay::daemon::lifecycle_probe::within(
        Duration::from_secs(5),
        core.deliveries_stopped(),
    )
    .await;
    if !matches!(drained, Ok(true)) {
        core.stop().await;
        assert!(matches!(drained, Ok(true)));
        return;
    }
    observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
    core.observe_spawned().await;
    let first = named(&core, "w1");
    let token = core.store.read(|s| s.tokens["w1"].clone());
    let mut second = first.clone();
    second.spawn.as_mut().unwrap().invocation_id = "inv_competing_unknown_owner".into();
    let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
    other
        .update_current(|s| {
            s.remove("w1");
            s.add(second.clone(), token);
        })
        .unwrap();
    core.store.update_current(|_| ()).unwrap();
    core.observe_spawned().await;
    other.update_current(|s| s.remove("w1")).unwrap();
    core.store.update_current(|_| ()).unwrap();
    core.observe_spawned().await;
    let absent = other
        .try_read_current(|s| s.registrations.iter().all(|r| r.name != "w1"))
        .unwrap();
    let (veto_a, veto_b, history, pruned) = {
        let ledger = core.ledger();
        let state = ledger.lock();
        (
            !state.captured_absent_spawn_matches(&first),
            !state.captured_absent_spawn_matches(&second),
            state
                .observed_spawn_scopes
                .get("w1")
                .cloned()
                .unwrap_or_default(),
            !state.agents.contains_key("w1") && !state.record_spawn_scopes.contains_key("w1"),
        )
    };
    let stopped = spawner.stopped.lock().unwrap().clone();
    core.stop().await;
    assert!(absent && pruned && veto_a && veto_b);
    assert!(
        history.contains(&SpawnStopScope::of(&first).unwrap())
            && history.contains(&SpawnStopScope::of(&second).unwrap())
    );
    assert!(
        stopped.is_empty(),
        "registry absence never proves a competing process ended"
    );
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn n47_followed_process_retains_old_observed_work_until_exact_new_publication() {
    use crate::relay::daemon::lifecycle_probe::{core as fixture_core, within};
    use crate::relay::daemon::Plugins;
    use crate::relay::harness::RunningSession;
    const OLD: SpawnedProcess = SpawnedProcess {
        pid: 479001,
        start: 1,
    };
    const NEXT: SpawnedProcess = SpawnedProcess {
        pid: 479002,
        start: 2,
    };
    const COMPETING: SpawnedProcess = SpawnedProcess {
        pid: 479003,
        start: 3,
    };
    struct Following {
        inner: Arc<FakeSpawner>,
        follow: AtomicBool,
    }
    impl Spawner for Following {
        fn available(&self) -> Vec<HarnessId> {
            self.inner.available()
        }
        fn launch(
            &self,
            launch: &Launch,
            started: super::super::launch::Started,
        ) -> Result<Launched, LaunchError> {
            self.inner.launch(launch, started)
        }
        fn alive(&self, _: &Target, process: Option<&SpawnedProcess>) -> bool {
            !self.follow.load(Ordering::SeqCst) || process == Some(&NEXT)
        }
        fn session(&self, _: &Target) -> Option<RunningSession> {
            self.follow
                .load(Ordering::SeqCst)
                .then_some(RunningSession {
                    process: NEXT,
                    directory: None,
                })
        }
        fn stop(&self, target: &Target, process: Option<&SpawnedProcess>) {
            self.inner.stop(target, process);
        }
    }
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n47_followed_process_retains_old_observed_work_until_exact_new_publication"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    for with_competing in [false, true] {
        let mut home = KeptHome(Some(tempfile::tempdir().unwrap()));
        let inner = Arc::new(FakeSpawner::default());
        let following = Arc::new(Following {
            inner: inner.clone(),
            follow: AtomicBool::new(false),
        });
        let (core, _signals) = fixture_core(
            home.0.as_ref().unwrap().path(),
            Plugins {
                spawner: following.clone(),
                ..Plugins::default()
            },
        );
        core.store
            .update_current(|store| {
                store.cloud = Some(crate::relay::store::CloudWorkspace {
                    key: Secret::new("rk_live_test0000"),
                    base_url: "http://localhost:9".into(),
                    ..Default::default()
                });
                store.accept_spawns = Some(true);
            })
            .unwrap();
        core.rediscover_workspace();
        let observer = observed(&core);
        spawn(&core, "w1").await;
        let setup_drained = matches!(
            within(Duration::from_secs(5), core.deliveries_stopped()).await,
            Ok(true)
        );
        if !setup_drained {
            core.stop().await;
            assert!(setup_drained);
            return;
        }
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let set_process = |process| {
            other
                .update_current(|store| {
                    let spawn = store
                        .registrations
                        .iter_mut()
                        .find(|r| r.name == "w1")
                        .unwrap()
                        .spawn
                        .as_mut()
                        .unwrap();
                    spawn.process = Some(process);
                    spawn.taken_over_at = Some("2026-12-01T00:00:00Z".into());
                })
                .unwrap();
            core.store.update_current(|_| ()).unwrap();
        };
        observer.set("w1", ProcessLiveness::Running, WorkState::Working, true);
        if with_competing {
            set_process(COMPETING);
            core.observe_spawned().await;
        }
        set_process(OLD);
        core.observe_spawned().await;
        let old = named(&core, "w1");
        let old_scope = SpawnStopScope::of(&old).unwrap();
        let token = core.store.read(|store| store.tokens["w1"].clone());
        let history_before = core.ledger().lock().observed_spawn_scopes["w1"].clone();
        let record_before = core.ledger().lock().agents["w1"].clone();
        observer.set("w1", ProcessLiveness::Running, WorkState::Idle, false);
        following.follow.store(true, Ordering::SeqCst);
        let (mut publication, entered) =
            super::super::reconcile::publication_probe::arm(&core.store.path());
        let observing = core.clone();
        let mut pending = tokio::spawn(async move { observing.observe_spawned().await });
        let reached = matches!(within(Duration::from_secs(5), entered).await, Ok(Ok(())));
        let followed = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .try_read_current(|store| store.registration_named("w1").cloned())
            .ok()
            .flatten();
        let history_deferred = core
            .ledger()
            .lock()
            .observed_spawn_scopes
            .get("w1")
            .cloned();
        let record_deferred = core.ledger().lock().agents.get("w1").cloned();
        let removed = reached && other.update_current(|store| store.remove("w1")).is_ok();
        let absent = removed
            && core.store.update_current(|_| ()).is_ok()
            && StoreHandle::open(core.store.path(), &core.machine_prefix)
                .try_read_current(|store| store.registration_named("w1").is_none())
                .unwrap_or(false);
        let work_while_absent = core.spawned_work().get("w1").copied();
        publication.release();
        let (joined_on_time, joined) = crate::relay::daemon::lifecycle_probe::joined_within(
            Duration::from_secs(5),
            &mut pending,
        )
        .await;
        let settled = joined_on_time && matches!(&joined, Ok(Ok(())));
        let cleanup = if joined.is_err() {
            pending.abort();
            Some(
                crate::relay::daemon::lifecycle_probe::joined_within(
                    Duration::from_secs(5),
                    &mut pending,
                )
                .await,
            )
        } else {
            None
        };
        let work_after_denial = core.spawned_work().get("w1").copied();
        let fresh = if reached && settled && absent {
            followed
                .as_ref()
                .filter(|row| row.spawn.as_ref().and_then(|spawn| spawn.process) == Some(NEXT))
                .and_then(|row| {
                    other
                        .update_current(|store| store.add(row.clone(), token.clone()))
                        .ok()
                        .map(|_| row.clone())
                })
        } else {
            None
        };
        if fresh.is_some() {
            core.store.update_current(|_| ()).unwrap();
            core.observe_spawned().await;
        }
        let history_after = core
            .ledger()
            .lock()
            .observed_spawn_scopes
            .get("w1")
            .cloned();
        let fresh_binding = core.ledger().lock().record_spawn_scopes.get("w1").cloned();
        let fresh_work = core.spawned_work().get("w1").copied();
        let stops = inner.stopped.lock().unwrap().clone();
        core.stop().await;
        assert!(
            reached && settled && absent,
            "actual saved-follow/publication/absence boundaries: cleanup={cleanup:?}"
        );
        assert!(history_before.contains(&old_scope));
        assert_eq!(
            history_deferred,
            Some(history_before.clone()),
            "advancing a saved follow is not sample publication"
        );
        assert_eq!(record_deferred, Some(record_before));
        assert_eq!(work_while_absent, Some(WorkState::Working));
        assert_eq!(
            work_after_denial,
            Some(WorkState::Working),
            "denied publication cannot erase known old work"
        );
        let fresh = fresh.expect("exact saved followed scope restored for fresh positive");
        let next_scope = SpawnStopScope::of(&fresh).unwrap();
        let mut expected_history = history_before;
        expected_history.retain(|scope| scope != &old_scope);
        if !expected_history.contains(&next_scope) {
            expected_history.push(next_scope.clone());
        }
        assert_eq!(
            history_after,
            Some(expected_history),
            "only verified predecessor retires; actual competing observed scope remains"
        );
        assert_eq!(fresh_binding, Some(next_scope));
        assert_eq!(fresh_work, Some(WorkState::Idle));
        assert!(
            stops.is_empty(),
            "following/publication never stop a session"
        );
        drop(core);
        drop(home.0.take());
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}
