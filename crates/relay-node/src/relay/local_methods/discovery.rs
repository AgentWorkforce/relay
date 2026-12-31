//! Bounded independent presentation discovery on a fixed cadence. Reads never
//! wait for a provider or start one, and a held provider owns only its own
//! single task.
use super::*;
use crate::relay::harness::reports::{Reports, Samples};
use crate::relay::harness::sessions::display_order as partition_order;
use crate::relay::sessions::SessionPartition;
use std::collections::HashSet;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{LockResult, Mutex, MutexGuard};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::Instant as Deadline;

/// How long `discovering` may wait for the slowest provider.
pub(super) const FIRST_PASS_LIMIT: Duration = Duration::from_secs(15);

/// Completed provider rows, for the core's lifetime. Reads are answered from
/// them; only the watch's own cadence runs discovery.
#[derive(Default)]
pub(crate) struct PresentationSnapshot {
    pub(super) work: Mutex<crate::relay::session_status::WorkBook>,
    rows: Mutex<(u64, Vec<DiscoveredSession>)>,
    /// The first pass over every provider is still running.
    pub(super) discovering: std::sync::atomic::AtomicBool,
    /// The providers whose sessions are not in `rows` yet. Unlike
    /// `discovering`, no time limit clears one: a missing row says nothing of
    /// a session whose provider is here.
    awaited: Mutex<HashSet<SessionPartition>>,
}
impl PresentationSnapshot {
    pub(crate) fn lock(&self) -> LockResult<MutexGuard<'_, (u64, Vec<DiscoveredSession>)>> {
        self.rows.lock()
    }

    /// Starts the first pass over `partitions`.
    pub(super) fn begin(&self, partitions: Vec<SessionPartition>) {
        *self.awaited.lock().unwrap_or_else(|e| e.into_inner()) = partitions.into_iter().collect();
        self.discovering.store(true, SeqCst);
    }

    /// The providers still to report. Read before the rows: they hold the
    /// sessions of every provider not in it.
    pub(super) fn awaited(&self) -> HashSet<SessionPartition> {
        self.awaited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// One fixed discovery domain, or (`partition` none) the shared fleet
/// authority, refreshed on the same cadence.
struct Slot {
    partition: Option<SessionPartition>,
    due: Deadline,
    busy: bool,
}
struct Completed {
    slot: usize,
    generation: u64,
    found: Option<Vec<DiscoveredSession>>,
    inline: Option<Samples>,
    owners: crate::relay::sessions::SessionOwners,
}

pub(super) async fn watch(core: Arc<Core>) {
    let mut stopping = core.shutdown_requested();
    let reports = Arc::new(Reports::configured(core.config()));
    let mut slots: Vec<_> = core
        .plugins
        .sessions
        .presentation_partitions()
        .into_iter()
        .chain(reports.enabled().then_some(SessionPartition::Reports))
        .map(|partition| Slot {
            partition: Some(partition),
            due: Deadline::now(),
            busy: false,
        })
        .collect();
    // Shared fleet authority is refreshed once per cadence, independently of
    // provider work. Registration still reads every broker fresh/fail closed.
    slots.push(Slot {
        partition: None,
        due: Deadline::now(),
        busy: false,
    });
    let mut jobs = JoinSet::new();
    // A slow provider's status reads must not delay discovery or other providers.
    let mut work_jobs = JoinSet::new();
    let mut sampling = std::collections::HashSet::new();
    let mut authority_ready = false;
    let snapshot = &core.session_snapshot;
    let mut unseen: std::collections::HashSet<usize> = (0..slots.len()).collect();
    // One held provider must not keep every client waiting for the rest.
    let first_pass_ends = Deadline::now() + FIRST_PASS_LIMIT;
    let mut housekeeping = JoinSet::new();
    housekeeping.spawn(maintain(core.clone()));
    loop {
        if core.stopping() {
            break;
        }
        start_due(&core, &mut slots, &mut jobs, authority_ready, &reports);
        let next = slots
            .iter()
            .filter(|slot| !slot.busy && (authority_ready || slot.partition.is_none()))
            .map(|slot| slot.due)
            .min()
            .unwrap_or_else(|| Deadline::now() + Duration::from_secs(3600));
        tokio::select! {
            _ = stopping.wait_for(|stop| *stop) => break,
            _ = tokio::time::sleep_until(next) => {},
            _ = tokio::time::sleep_until(first_pass_ends), if !unseen.is_empty() => {
                unseen.clear();
                snapshot.discovering.store(false, SeqCst);
                core.hub.invalidated(Listing::Sessions);
            },
            Some(Ok((partition, batch, observations))) = work_jobs.join_next(), if !work_jobs.is_empty() => {
                sampling.remove(&partition);
                core.session_snapshot.work.lock().unwrap_or_else(|e| e.into_inner())
                    .apply_samples(batch,observations);
            },
            Some(result) = jobs.join_next(), if !jobs.is_empty() => {
                if let Ok(done) = result {
                    let index = done.slot;
                    let slot = &mut slots[index];
                    slot.busy = false;
                    slot.due = Deadline::now() + WATCH_EVERY;
                    if slot.partition.is_none() { authority_ready = true; }
                    if let Some(batch) = publish(&core, slot.partition, done) {
                        if sampling.insert(slot.partition) {
                            let provider = core.plugins.sessions.clone();
                            let partition = slot.partition;
                            work_jobs.spawn(async move {
                                let targets = batch.targets();
                                let started = batch.started_ms();
                                let values = tokio::task::spawn_blocking(move || {
                                    provider.timed_work_observations(&targets, started)
                                }).await.unwrap_or_default();
                                (partition, batch, values)
                            });
                        }
                    }
                    if unseen.remove(&index) && unseen.is_empty() {
                        snapshot.discovering.store(false, SeqCst);
                        core.hub.invalidated(Listing::Sessions);
                    }
                }
            },
        }
    }
    // Dropping JoinSets cancels async supervisors. A running blocking call
    // cannot be forcibly stopped; at most one per fixed domain remains, and
    // no replacement is started after shutdown.
}

fn start_due(
    core: &Arc<Core>,
    slots: &mut [Slot],
    jobs: &mut JoinSet<Completed>,
    authority_ready: bool,
    reports: &Arc<Reports>,
) {
    for (index, slot) in slots.iter_mut().enumerate() {
        if slot.busy || slot.due > Deadline::now() || (!authority_ready && slot.partition.is_some())
        {
            continue;
        }
        slot.busy = true;
        let directory = core.plugins.sessions.clone();
        let partition = slot.partition;
        let generation = core
            .session_snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .0;
        let reports = reports.clone();
        jobs.spawn(async move {
            let (found, inline, owners) = tokio::task::spawn_blocking(move || match partition {
                Some(SessionPartition::Reports) => {
                    let (rows, work) = reports.read();
                    (Some(rows), Some(work), Default::default())
                }
                Some(partition) => {
                    let mut owners = Default::default();
                    (
                        directory.discover_with_owners(partition, &mut owners),
                        None,
                        owners,
                    )
                }
                None => {
                    directory.refresh_presentation_authority();
                    (None, None, Default::default())
                }
            })
            .await
            .unwrap_or_default();
            Completed {
                slot: index,
                generation,
                found,
                inline,
                owners,
            }
        });
    }
}

fn publish(
    core: &Arc<Core>,
    partition: Option<SessionPartition>,
    done: Completed,
) -> Option<crate::relay::session_status::Batch> {
    let mut snapshot = core
        .session_snapshot
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut changed = false;
    let verified = snapshot.0 == done.generation && done.found.is_some();
    if snapshot.0 == done.generation {
        if let (Some(partition), Some(mut found)) = (partition, done.found) {
            // A partition cannot erase or manufacture another provider's rows.
            found.retain(|row| partition.contains(&row.target));
            let previous = || {
                snapshot
                    .1
                    .iter()
                    .filter(|row| partition.contains(&row.target))
            };
            changed = previous().count() != found.len()
                || !previous()
                    .zip(&found)
                    .all(|(left, right)| same_presentation(left, right));
            if changed {
                snapshot.1.retain(|row| !partition.contains(&row.target));
                snapshot.1.extend(found);
            } else {
                // Timestamp-only progress remains readable without cloning or
                // sorting the whole listing or waking native clients.
                for (row, fresh) in snapshot
                    .1
                    .iter_mut()
                    .filter(|row| partition.contains(&row.target))
                    .zip(found)
                {
                    row.updated_at_ms = fresh.updated_at_ms;
                }
            }
        }
    }
    let before = snapshot.1.len();
    snapshot.1 = core
        .plugins
        .sessions
        .filter_presentation(std::mem::take(&mut snapshot.1));
    changed |= before != snapshot.1.len();
    if changed {
        snapshot
            .1
            .sort_by_key(|row| partition_order(SessionPartition::for_target(&row.target)));
    }
    // Only an answer now in the rows counts. An unavailable provider, or one
    // whose answer a launch outdated, is asked again on the next pass.
    let reported = verified
        && partition.is_some_and(|partition| {
            core.session_snapshot
                .awaited
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&partition)
        });
    if changed || reported {
        core.hub.invalidated(Listing::Sessions);
    }
    let partition = partition?;
    let mut work = core
        .session_snapshot
        .work
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let batch = work.reconcile_with_owners(&snapshot.1, partition, verified, &done.owners)?;
    if let Some(samples) = done.inline {
        // Rows and evidence from one report are committed together.
        work.apply_timed(batch, |target| samples.get(target).copied());
        None
    } else {
        Some(batch)
    }
}

fn same_presentation(left: &DiscoveredSession, right: &DiscoveredSession) -> bool {
    left.target == right.target
        && left.title == right.title
        && left.directory == right.directory
        && left.host == right.host
        && left.live == right.live
        && left.holder == right.holder
}

async fn maintain(core: Arc<Core>) {
    let mut sessions = None;
    let mut fleet = None;
    loop {
        // Keep the old registration/project/fleet shape comparison cadence;
        // it reads the snapshot and never starts a provider pass.
        compare(&core, &mut sessions, &mut fleet).await;
        // Codex's queue belongs to the core that delivers into it.
        if core.observer.load(SeqCst) {
            tokio::time::sleep(WATCH_EVERY).await;
            continue;
        }
        let config = core.config();
        let env = |key: &str| config.env.get(key).cloned();
        let codex = crate::relay::codex::CodexConfig::from_env(&env, &config.home);
        // Every shared Codex home's queue, as relay messages are handed to
        // other homes' threads too (`local::codex_homes`).
        let homes = crate::relay::codex_dirs::CodexHomes::from_env(
            &env,
            &config.home,
            &crate::relay::workspace::relay_home(&env, &config.home),
        );
        let _ = tokio::task::spawn_blocking(move || {
            let now = crate::relay::state::now_ms();
            crate::relay::codex::cleanup_expired_queue(&codex, now);
            for (home, other) in homes.shared_configs(&codex) {
                if home != codex.home {
                    crate::relay::codex::cleanup_expired_queue(&other, now);
                }
            }
        })
        .await;
        tokio::time::sleep(WATCH_EVERY).await;
    }
}
async fn compare(core: &Arc<Core>, sessions: &mut Option<Value>, fleet: &mut Option<Value>) {
    let listed =
        sessions_shape(&serde_json::to_value(cached_sessions_list(core).await).unwrap_or_default());
    if sessions.as_ref().is_none_or(|previous| *previous != listed) {
        core.hub.invalidated(Listing::Sessions);
    }
    *sessions = Some(listed);
    let listed =
        fleet_shape(&serde_json::to_value(this_fleet(core).list().await).unwrap_or_default());
    if fleet.as_ref().is_some_and(|previous| *previous != listed) {
        core.hub.invalidated(Listing::Fleet);
    }
    *fleet = Some(listed);
}

#[cfg(test)]
mod tests;
