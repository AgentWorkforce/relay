//! Answering the node's release invocations: ending a spawned agent here,
//! with the result Relaycast passes back to Cloud.
//!
//! A release forgets the agent only once its end is confirmed: its process
//! gone, or its Codex thread archived. One that could not be ended keeps its
//! registration, name and place, and the release fails so it can be asked
//! again, rather than leave an agent working that nothing here lists.

use super::wire::{self, ReleaseRequest};
use crate::relay::daemon::Core;
use crate::relay::state::{Level, Listing};
use crate::relay::store::Registration;
use serde_json::Value;
use std::sync::Arc;

impl Core {
    /// Ends a spawned agent Cloud released. Relaycast completes the release
    /// itself from the result, so nothing is deregistered here.
    pub(super) async fn answer_release(self: Arc<Core>, request: ReleaseRequest) -> Value {
        let _agent = self
            .ledger()
            .actions
            .get(format!("agent/{}", request.name))
            .lock_owned()
            .await;
        let found = self.store.read(|store| {
            store
                .registrations
                .iter()
                .find(|r| r.name == request.name && r.spawn.is_some())
                .cloned()
        });
        let Some(registration) = found else {
            // Nothing of it is left here: released already.
            return wire::action_output(&request.invocation_id, wire::released(&request.name));
        };
        if request
            .expected_agent_id
            .as_ref()
            .is_some_and(|expected| *expected != registration.agent_id)
        {
            return wire::action_error(
                &request.invocation_id,
                "release_failed: that agent is not the one on this computer",
            );
        }
        if self.preserve_spawn_completion(&registration).is_err() {
            return wire::action_error(
                &request.invocation_id,
                "release_failed: could not preserve the spawn receipt",
            );
        }
        let lock = self.agent_locks.get(&registration.name);
        let _delivering = lock.lock().await;
        // Listed until the result is sent: an inventory without it first
        // would make Relaycast take it for missing and fail the release.
        self.mark_releasing(&request.invocation_id, &registration);
        if let Err(reason) = self.end_spawned(&registration).await {
            self.unmark_releasing(&request.invocation_id);
            return wire::action_error(
                &request.invocation_id,
                &format!(
                    "release_failed: could not end @{}: {reason}",
                    registration.name
                ),
            );
        }
        if let Err(error) = self.store.update(|store| store.remove(&registration.name)) {
            self.unmark_releasing(&request.invocation_id);
            return wire::action_error(
                &request.invocation_id,
                &format!("release_failed: could not save the release: {error}"),
            );
        }
        self.forget_agent(&registration.name);
        if let Some(spawn) = &registration.spawn {
            self.release_launch_gate(&registration.name, &spawn.invocation_id)
                .await;
        }
        self.forget_releasing(&registration);
        self.hub.update(|status| {
            status.push.remove(&registration.name);
        });
        self.hub.invalidated(Listing::Agents);
        self.hub.activity(
            Level::Info,
            format!("Agent Relay released @{}.", registration.name),
        );
        wire::action_output(&request.invocation_id, wire::released(&request.name))
    }

    /// Ends the agent and waits for its harness to confirm it. A session
    /// taken over runs in the person's own client: left alone.
    pub(crate) async fn end_spawned(&self, registration: &Registration) -> Result<(), String> {
        self.end_spawned_if(registration, None).await.map(drop)
    }

    /// Observation-driven cleanup rechecks its captured generation INSIDE the
    /// actual harness worker, after any blocking-pool queue delay.
    pub(crate) async fn end_spawned_if(
        &self,
        registration: &Registration,
        check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<bool, String> {
        let Some(spawn) = registration.spawn.as_ref() else {
            return Ok(true);
        };
        if spawn.taken_over_at.is_some() {
            return Ok(true);
        }
        let spawner = self.plugins.spawner.clone();
        let (target, process) = (registration.target.clone(), spawn.process);
        #[cfg(test)]
        let probe_path = self.store.path();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            let _worker_completion = final_worker_probe::observe(&probe_path, &target);
            if check.as_ref().is_some_and(|check| !check()) {
                return Ok(false);
            }
            spawner.release(&target, process.as_ref()).map(|()| true)
        })
        .await
        .unwrap_or_else(|_| Err("ending it stopped unexpectedly".into()))
    }
}

// Test-only barrier at the actual final harness dispatch closure, before its
// predicate and release. A separate preflight worker cannot satisfy this seam.
#[cfg(test)]
pub(super) mod final_worker_probe {
    use crate::relay::store::Target;
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    type Waiter = (
        PathBuf,
        Target,
        Arc<()>,
        Box<dyn FnOnce() + Send>,
        Arc<std::sync::atomic::AtomicBool>,
    );
    static WAITERS: Mutex<Vec<Waiter>> = Mutex::new(Vec::new());
    pub(crate) struct Guard(PathBuf, Target, Arc<()>, Arc<std::sync::atomic::AtomicBool>);
    impl Guard {
        pub(crate) fn finished(&self) -> bool {
            self.3.load(std::sync::atomic::Ordering::Acquire)
        }
    }
    pub(super) struct Completion(Option<Arc<std::sync::atomic::AtomicBool>>);
    impl Drop for Completion {
        fn drop(&mut self) {
            if let Some(finished) = &self.0 {
                finished.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }
    pub(crate) fn arm(
        path: &Path,
        target: &Target,
        action: impl FnOnce() + Send + 'static,
    ) -> Guard {
        let mut waiters = WAITERS.lock().unwrap();
        if waiters
            .iter()
            .any(|(p, t, _, _, _)| p == path && t == target)
        {
            drop(waiters);
            panic!("duplicate final release worker probe");
        }
        let identity = Arc::new(());
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        waiters.push((
            path.into(),
            target.clone(),
            identity.clone(),
            Box::new(action),
            finished.clone(),
        ));
        Guard(path.into(), target.clone(), identity, finished)
    }
    pub(super) fn observe(path: &Path, target: &Target) -> Completion {
        let observed = {
            let mut waiters = WAITERS.lock().unwrap();
            waiters
                .iter()
                .position(|(p, t, _, _, _)| p == path && t == target)
                .map(|i| {
                    let (_, _, _, action, finished) = waiters.remove(i);
                    (action, finished)
                })
        };
        if let Some((action, finished)) = observed {
            let completion = Completion(Some(finished));
            action();
            completion
        } else {
            Completion(None)
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let removed = {
                let mut waiters = WAITERS.lock().unwrap();
                waiters
                    .iter()
                    .position(|(p, t, id, _, _)| {
                        p == &self.0 && t == &self.1 && Arc::ptr_eq(id, &self.2)
                    })
                    .map(|i| waiters.remove(i))
            };
            drop(removed);
        }
    }
}
