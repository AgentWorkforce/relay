//! Private, exact-session transport to an external supervised Claude.
//! A descriptor proves only a local transport, never sender authority.

mod model;
mod transport;

#[cfg(test)]
use crate::platform::fs;
#[cfg(test)]
use model::hash;
pub(crate) use model::Observation;
use model::{
    canonical_uuid, eligible, refused, uncertain, waiting, Descriptor, Input, Offer, Paths, Record,
    FRAME_LIMIT,
};
#[cfg(test)]
use std::io;
#[cfg(test)]
use std::path::Path;
pub(crate) use transport::MobileRoute;
use transport::{
    check_initial_offer, descriptor, live, lock_mobile_route, lock_route, mobile_claim,
    observe_record, other_route, prior_record, private, receipt, resolve_locked_descriptor, save,
    settled_record, wait_for_receipt,
};
#[cfg(test)]
use transport::{durable_dirs, durable_dirs_with, read_json};

#[cfg(test)]
use crate::relay::delivery::policy::MessageRef;
use crate::relay::{
    daemon::Core,
    delivery::policy::Delivery,
    harness::claude::channel::{self, SendError},
    inject::{CheckedAdmission, InjectOutcome, NativeAdmission},
    process::{ProcessInfo, ProcessTable, SystemProcesses},
    store::{Registration, SessionKind},
};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(test)]
use std::time::Instant;
use std::{path::PathBuf, time::Duration};
#[cfg(test)]
use transport::LOCK_WAIT;

const RECEIPT_WAIT: Duration = Duration::from_secs(5);

#[cfg(test)]
fn offer(
    paths: &Paths,
    input: &Input,
    table: &dyn ProcessTable,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
    timeout: Duration,
) -> Offer {
    offer_route(paths, input, table, admit, timeout, || false)
}

struct PreparedSend {
    descriptor: Descriptor,
    processes: (ProcessInfo, ProcessInfo),
    fifo: PathBuf,
    fifo_id: (u64, u64),
    frame: String,
}

fn prepare_send(
    _paths: &Paths,
    input: &Input,
    table: &dyn ProcessTable,
    current: Option<Descriptor>,
    held: &Descriptor,
) -> Result<PreparedSend, InjectOutcome> {
    let Some(d) = current else {
        return Err(waiting());
    };
    // A rotating runtime cannot change receipt directories while this route
    // is preparing input under a different session lock.
    if d.receipts != held.receipts {
        return Err(refused());
    }
    match receipt(&d, input, &input.digest) {
        Ok(Some(o)) => return Err(o),
        Err(_) => return Err(refused()),
        Ok(None) => {}
    }
    let Some(processes) = live(&d, table) else {
        return Err(waiting());
    };
    let fifo = channel::input_path(&d.directory, &d.session_id);
    let meta = private(&fifo, false).map_err(|_| refused())?;
    let frame = format!(
        "\n{}",
        channel::user_turn(&input.text, &input.binding.message_id)
    );
    if input.text.trim().is_empty() || frame.len() + 1 > FRAME_LIMIT {
        return Err(refused());
    }
    Ok(PreparedSend {
        descriptor: d,
        processes,
        fifo,
        fifo_id: (meta.dev(), meta.ino()),
        frame,
    })
}

fn persist_and_send(
    paths: &Paths,
    input: &Input,
    prepared: &PreparedSend,
    guard: &CheckedAdmission<impl Fn() -> Result<(), InjectOutcome> + Send + Sync>,
) -> Result<Record, InjectOutcome> {
    let record_path = paths.record(input);
    let shared_path = paths.shared(input).join(format!("{}.json", input.uuid));
    let mut record = Record {
        version: 1,
        binding: input.binding.clone(),
        uuid: input.uuid.clone(),
        digest: input.digest.clone(),
        descriptor: prepared.descriptor.clone(),
        attempted: true,
    };
    if save(paths, &record_path, &record)
        .and_then(|_| save(paths, &shared_path, &record))
        .is_err()
    {
        // No writer was called. Correct every persisted marker while holding
        // the shared lock; otherwise conservatively preserve uncertainty.
        record.attempted = false;
        let local = save(paths, &record_path, &record);
        let shared = save(paths, &shared_path, &record);
        return Err(if local.is_ok() && shared.is_ok() {
            waiting()
        } else {
            uncertain()
        });
    }
    match channel::send_checked_bound(&prepared.fifo, &prepared.frame, guard, prepared.fifo_id) {
        Ok(()) => Ok(record),
        Err(SendError::Partial(_)) => Err(uncertain()),
        Err(error) => {
            record.attempted = false;
            if save(paths, &shared_path, &record)
                .and_then(|_| save(paths, &record_path, &record))
                .is_err()
            {
                return Err(uncertain());
            }
            Err(match error {
                SendError::Admission(o) => o,
                _ => waiting(),
            })
        }
    }
}

fn verify_send_preconditions(
    paths: &Paths,
    d: &Descriptor,
    table: &dyn ProcessTable,
    processes: (ProcessInfo, ProcessInfo),
    admit: &(dyn NativeAdmission + Send + Sync),
) -> Result<(), InjectOutcome> {
    if descriptor(paths, &d.session_id).ok().flatten().as_ref() != Some(d)
        || live(d, table) != Some(processes)
    {
        return Err(refused());
    }
    // Proof expiry is checked after filesystem/process preparation,
    // including on the last check immediately before the first byte.
    admit.check()
}

fn check_locked_prior(
    paths: &Paths,
    input: &Input,
    prefer_existing: bool,
) -> Result<Option<Record>, Offer> {
    let prior = prior_record(paths, input).map_err(Offer::Outcome)?;
    if let Some(record) = prior.as_ref().filter(|record| record.attempted) {
        return Err(settled_record(record, input));
    }
    if prior.is_none() {
        if let Some(other) = other_route(paths, input, prefer_existing) {
            return Err(other);
        }
    }
    Ok(prior)
}

fn check_managed_admission(
    core: &Core,
    authority: &crate::relay::owner_input::Authority,
    r: &Registration,
    d: &Delivery,
) -> Result<(), InjectOutcome> {
    core.store.reload().map_err(|_| waiting())?;
    authority.check(core, r).map_err(|e| e.outcome())?;
    if core.native_input_retired(r, d) {
        return Err(refused());
    }
    if core.store.read(|s| s.was_handled(&d.id)) {
        return Err(waiting());
    }
    if let Some(o) = core.hand_over_held(r, d) {
        return Err(o);
    }
    Ok(())
}

/// New submissions serialize in per-user Core state, independently of the
/// receiver registry and the Core instance's app-data directory.
/// Prior receipt observation tries that lock read-only only for a known
/// attempted message, without waiting or gating unrelated peer deliveries.
fn offer_route(
    paths: &Paths,
    input: &Input,
    table: &dyn ProcessTable,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
    timeout: Duration,
    prefer_existing: impl Fn() -> bool,
) -> Offer {
    if let Some(early) = check_initial_offer(paths, input, admit.is_some(), prefer_existing()) {
        return early;
    }
    // This location and lock survive descriptor removal and are common to
    // every app-data directory. Observe them before considering another route.
    let _lock = match lock_route(paths, input) {
        Ok(lock) => lock,
        Err(outcome) => return Offer::Outcome(outcome),
    };
    let prior = match check_locked_prior(paths, input, prefer_existing()) {
        Ok(prior) => prior,
        Err(offer) => return offer,
    };
    let (current, held) =
        match resolve_locked_descriptor(paths, input, prior.as_ref(), admit.is_some()) {
            Ok(pair) => pair,
            Err(offer) => return offer,
        };
    let Some(admit) = admit else {
        return Offer::Ready;
    };
    let prepared = match prepare_send(paths, input, table, current, &held) {
        Ok(prepared) => prepared,
        Err(outcome) => return Offer::Outcome(outcome),
    };
    let guard = CheckedAdmission(|| {
        verify_send_preconditions(
            paths,
            &prepared.descriptor,
            table,
            prepared.processes,
            admit,
        )
    });
    if let Err(o) = guard.check() {
        return Offer::Outcome(o);
    }
    let record = match persist_and_send(paths, input, &prepared, &guard) {
        Ok(record) => record,
        Err(outcome) => return Offer::Outcome(outcome),
    };
    wait_for_receipt(&record, input, table, prepared.processes, timeout)
}

fn observe_blocking(paths: &Paths, input: &Input, hold_unattempted: bool) -> Observation {
    match prior_record(paths, input) {
        Ok(Some(record)) => match observe_record(paths, &record, input) {
            Offer::Outcome(outcome) => Observation::Outcome(outcome),
            Offer::Ready if hold_unattempted => Observation::Outcome(waiting()),
            _ => Observation::Absent,
        },
        Ok(None) => match mobile_claim(paths, input) {
            Ok(Some(claim)) if claim.journal == paths.journal => Observation::MobileClaimed,
            Ok(Some(_)) => Observation::Outcome(waiting()),
            Ok(None) => Observation::Absent,
            Err(outcome) => Observation::Outcome(outcome),
        },
        Err(outcome) => Observation::Outcome(outcome),
    }
}

fn pin_failure_outcome(core: &Core) -> InjectOutcome {
    if core.store.read(|s| {
        s.owner_input_intents
            .as_ref()
            .is_some_and(|pins| pins.len() >= crate::relay::store::REMEMBERED_DELIVERIES)
    }) {
        InjectOutcome::Refused(
            "The unresolved native input journal is full; no peer fallback is permitted.".into(),
        )
    } else {
        waiting()
    }
}

fn eligible_managed_target(r: &Registration) -> bool {
    r.target.kind == SessionKind::ClaudeTerminal && canonical_uuid(&r.target.id)
}

impl Core {
    /// Whether an external managed headless channel may exist for this
    /// session: any entry at its descriptor path, valid or not, or one that
    /// cannot be checked. Its owner route must decide, never the inbox.
    pub(crate) fn managed_headless_declared(&self, r: &Registration) -> bool {
        eligible(r)
            && !matches!(
                std::fs::symlink_metadata(
                    Paths::from_config(&self.config).descriptor(&r.target.id)
                )
                .err()
                .map(|error| error.kind()),
                Some(std::io::ErrorKind::NotFound)
            )
    }

    #[cfg(test)]
    pub(crate) fn managed_headless_descriptor_path(&self, r: &Registration) -> PathBuf {
        Paths::from_config(&self.config).descriptor(&r.target.id)
    }

    pub(crate) async fn lock_managed_mobile(
        &self,
        r: &Registration,
        d: &Delivery,
    ) -> Result<Option<MobileRoute>, InjectOutcome> {
        if !eligible_managed_target(r) {
            return Ok(None);
        }
        let config = self.config.clone();
        let input = Input::new(r, d, "");
        tokio::task::spawn_blocking(move || lock_mobile_route(Paths::from_config(&config), input))
            .await
            .map_err(|_| waiting())?
            .map(Some)
    }

    /// Prior provider acceptance is an observation, even if fresh authority
    /// was revoked. This path never selects or submits a new managed turn.
    pub(crate) async fn observe_managed_headless(
        &self,
        r: &Registration,
        d: &Delivery,
        text: &str,
        hold_unattempted: bool,
    ) -> Observation {
        if !eligible_managed_target(r) {
            return Observation::Absent;
        }
        let config = self.config.clone();
        let input = Input::new(r, d, text);
        tokio::task::spawn_blocking(move || {
            observe_blocking(&Paths::from_config(&config), &input, hold_unattempted)
        })
        .await
        .unwrap_or_else(|_| Observation::Outcome(waiting()))
    }

    /// None preserves all existing routes when no managed transport exists.
    /// A selected managed route never falls back after disappearance.
    pub(crate) async fn deliver_managed_headless(
        &self,
        r: &Registration,
        d: &Delivery,
        text: &str,
    ) -> Option<InjectOutcome> {
        if !eligible_managed_target(r) {
            return None;
        }
        let config = self.config.clone();
        let paths = match tokio::task::spawn_blocking(move || Paths::from_config(&config)).await {
            Ok(paths) => paths,
            Err(_) => return Some(waiting()),
        };
        let input = Input::new(r, d, text);
        let Some(core) = self.arc() else {
            return Some(waiting());
        };
        match self.probe_managed_route(&core, &paths, &input, r).await {
            Offer::Absent => return None,
            Offer::Outcome(o) => return Some(o),
            Offer::Ready => {}
        }
        let authority = match self.authorize_and_pin_managed(r, d).await {
            Ok(a) => a,
            Err(outcome) => return Some(outcome),
        };
        let result = self
            .submit_managed_route(core, paths, input, r, d, authority)
            .await;
        match result {
            Ok(Offer::Outcome(o)) => Some(o),
            Ok(Offer::Absent) => None,
            Ok(Offer::Ready) => Some(waiting()),
            Err(_) => Some(uncertain()),
        }
    }

    async fn submit_managed_route(
        &self,
        core: std::sync::Arc<Core>,
        paths: Paths,
        input: Input,
        r: &Registration,
        d: &Delivery,
        authority: crate::relay::owner_input::Authority,
    ) -> Result<Offer, tokio::task::JoinError> {
        let r = r.clone();
        let d = d.clone();
        tokio::task::spawn_blocking(move || {
            let guard = CheckedAdmission(|| check_managed_admission(&core, &authority, &r, &d));
            offer_route(
                &paths,
                &input,
                &SystemProcesses::default(),
                Some(&guard),
                RECEIPT_WAIT,
                || !eligible(&r) || core.mobile_handoff_enabled(&r),
            )
        })
        .await
    }

    async fn probe_managed_route(
        &self,
        core: &std::sync::Arc<Core>,
        paths: &Paths,
        input: &Input,
        r: &Registration,
    ) -> Offer {
        let check_paths = paths.clone();
        let check_input = input.clone();
        let check_core = core.clone();
        let check_registration = r.clone();
        tokio::task::spawn_blocking(move || {
            offer_route(
                &check_paths,
                &check_input,
                &SystemProcesses::default(),
                None,
                RECEIPT_WAIT,
                || {
                    !eligible(&check_registration)
                        || check_core.mobile_handoff_enabled(&check_registration)
                },
            )
        })
        .await
        .unwrap_or_else(|_| Offer::Outcome(waiting()))
    }

    async fn authorize_and_pin_managed(
        &self,
        r: &Registration,
        d: &Delivery,
    ) -> Result<crate::relay::owner_input::Authority, InjectOutcome> {
        if self.native_input_retired(r, d) {
            return Err(refused());
        }
        if let Some(o) = self.native_fence_outcome(r, d) {
            return Err(o);
        }
        let authority = self
            .native_input_authority_checked(r, d)
            .await
            .map_err(|e| e.outcome())?;
        if !self.pin_native_input(r, d) {
            return Err(pin_failure_outcome(self));
        }
        Ok(authority)
    }
}

#[cfg(test)]
pub(crate) mod tests;
