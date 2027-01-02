//! Bounded independent presentation discovery on a fixed cadence. Reads never
//! wait for a provider or start one, and a held provider owns only its own
//! single task.
use super::*;
use crate::relay::harness::reports::{Reports, Samples};
use crate::relay::harness::sessions::display_order as partition_order;
use crate::relay::session_facts::SessionFacts;
use crate::relay::sessions::SessionPartition;
use std::collections::HashMap;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{LockResult, Mutex, MutexGuard};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::Instant as Deadline;

/// How long `discovering` may wait for the slowest provider.
const FIRST_PASS_LIMIT: Duration = Duration::from_secs(15);

/// Completed provider rows, for the core's lifetime. Reads are answered from
/// them; only the watch's own cadence runs discovery.
#[derive(Default)]
pub(crate) struct PresentationSnapshot {
    pub(super) work: Mutex<crate::relay::session_status::WorkBook>,
    rows: Mutex<(u64, Vec<DiscoveredSession>)>,
    /// The rows shown to have no process (`DiscoveryProof::ended`), and when
    /// the pass that showed it began. Written and read under the `rows` lock.
    pub(super) ended: Mutex<std::collections::HashMap<Target, std::time::Instant>>,
    /// What the last background pass read about each row.
    pub(super) facts: Mutex<HashMap<Target, SessionFacts>>,
    /// The first pass over every provider is still running.
    pub(super) discovering: std::sync::atomic::AtomicBool,
}
impl PresentationSnapshot {
    /// The rows shown to have ended, recently enough to still say so: after
    /// failed or stalled reads, nobody knows.
    pub(super) fn ended(&self) -> std::collections::HashSet<Target> {
        self.ended
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|(_, at)| at.elapsed() < crate::relay::session_status::TTL)
            .map(|(target, _)| target.clone())
            .collect()
    }
    /// The rows of `partition` with their directories, and their facts so far.
    #[allow(clippy::type_complexity)]
    fn fact_inputs(
        &self,
        partition: SessionPartition,
    ) -> (Vec<(Target, Option<String>)>, HashMap<Target, SessionFacts>) {
        let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let rows = rows.1.iter().filter(|row| partition.contains(&row.target));
        let rows = rows
            .filter(|row| runs_here(&row.target))
            .map(|row| (row.target.clone(), row.directory.clone()))
            .collect();
        let facts = self.facts.lock().unwrap_or_else(|e| e.into_inner());
        let facts = facts
            .iter()
            .filter(|(target, _)| partition.contains(target));
        (rows, facts.map(|(t, f)| (t.clone(), f.clone())).collect())
    }

    /// Replaces the facts of `partition`'s rows; a failed read changes none.
    fn keep_facts(&self, partition: SessionPartition, read: Option<HashMap<Target, SessionFacts>>) {
        let Some(read) = read else { return };
        let mut facts = self.facts.lock().unwrap_or_else(|e| e.into_inner());
        facts.retain(|target, _| !partition.contains(target));
        facts.extend(read);
    }

    pub(crate) fn lock(&self) -> LockResult<MutexGuard<'_, (u64, Vec<DiscoveredSession>)>> {
        self.rows.lock()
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
    /// When the pass began.
    started: std::time::Instant,
    generation: u64,
    found: Option<Vec<DiscoveredSession>>,
    inline: Option<Samples>,
    proof: crate::relay::sessions::DiscoveryProof,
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
    // Neither may reading facts: a first look reads whole transcripts.
    let mut fact_jobs = JoinSet::new();
    let mut reading = std::collections::HashSet::new();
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
            Some(done) = fact_jobs.join_next(), if !fact_jobs.is_empty() => {
                // `compare` tells clients, as for the rest of a row.
                if let Ok((partition, facts)) = done {
                    reading.remove(&partition);
                    snapshot.keep_facts(partition, facts);
                }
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
                    let partition = slot.partition.filter(|p| *p != SessionPartition::Reports);
                    if let Some(partition) = partition.filter(|p| reading.insert(*p)) {
                        let (rows, previous) = snapshot.fact_inputs(partition);
                        let provider = core.plugins.sessions.clone();
                        fact_jobs.spawn(async move {
                            let read = tokio::task::spawn_blocking(move || {
                                provider.facts(partition, &rows, previous)
                            });
                            (partition, read.await.ok())
                        });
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
        let started = std::time::Instant::now();
        jobs.spawn(async move {
            let (found, inline, proof) = tokio::task::spawn_blocking(move || match partition {
                Some(SessionPartition::Reports) => {
                    let (rows, work) = reports.read();
                    (Some(rows), Some(work), Default::default())
                }
                Some(partition) => {
                    let mut proof = Default::default();
                    (
                        directory.discover_with_proof(partition, &mut proof),
                        None,
                        proof,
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
                started,
                generation,
                found,
                inline,
                proof,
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
            let mut ended = core
                .session_snapshot
                .ended
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let was: std::collections::HashSet<Target> = ended
                .keys()
                .filter(|target| partition.contains(target))
                .cloned()
                .collect();
            let started_or_ended = was != done.proof.ended;
            ended.retain(|target, _| !partition.contains(target));
            ended.extend(
                done.proof
                    .ended
                    .iter()
                    .map(|target| (target.clone(), done.started)),
            );
            drop(ended);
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
            changed |= started_or_ended;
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
        core.hub.invalidated(Listing::Sessions);
    }
    let partition = partition?;
    let mut work = core
        .session_snapshot
        .work
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let batch = work.reconcile_with_owners(&snapshot.1, partition, verified, &done.proof.owners)?;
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
        let codex = crate::relay::codex::CodexConfig::for_state(&env, &config.home);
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
