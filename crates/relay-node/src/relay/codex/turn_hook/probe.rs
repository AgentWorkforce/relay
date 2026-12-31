//! Guarded external-probe claim acquisition and durable release receipts.

use super::{write, Claim, ProbeClaim, Route, Taken, TurnInbox};
use std::collections::BTreeMap;

impl TurnInbox {
    pub(crate) fn claim_elsewhere(&self, message_id: &str) -> Result<ProbeClaim, Taken> {
        self.claim_elsewhere_keeping(message_id, false)
    }

    /// As `claim_elsewhere`, but a claim another route already holds is
    /// only observed (a non-`fresh` answer) and left as it is, so its
    /// holder's token still releases it.
    pub(crate) fn claim_new_elsewhere(&self, message_id: &str) -> Result<ProbeClaim, Taken> {
        self.claim_elsewhere_keeping(message_id, true)
    }

    fn claim_elsewhere_keeping(
        &self,
        message_id: &str,
        keep_existing: bool,
    ) -> Result<ProbeClaim, Taken> {
        let left = self.edit(|journal, now| {
            let before = journal.claims.get(message_id).cloned();
            match before.as_ref().map(|claim| claim.route) {
                Some(Route::Hook) => {
                    let at_ms = before.map_or(0, |claim| claim.at_ms);
                    return (Err(Taken::Hook { at_ms }), false);
                }
                Some(Route::Elsewhere) if keep_existing => {
                    let order = before.map_or(0, |claim| claim.order);
                    return (
                        Ok(ProbeClaim {
                            order,
                            releasable: false,
                        }),
                        false,
                    );
                }
                Some(Route::Elsewhere | Route::Offered) | None => {}
            }
            let Some(next) = journal.next.checked_add(1) else {
                return (Err(Taken::Unrecorded), false);
            };
            let order = journal.next;
            journal.next = next;
            let releasable = before
                .as_ref()
                .is_none_or(|claim| claim.route != Route::Elsewhere);
            let claim = Claim {
                thread: before
                    .as_ref()
                    .map(|claim| claim.thread.clone())
                    .unwrap_or_default(),
                route: Route::Elsewhere,
                at_ms: before
                    .as_ref()
                    .filter(|claim| claim.route == Route::Elsewhere)
                    .map_or(now, |claim| claim.at_ms),
                order,
            };
            journal.claims.insert(message_id.to_string(), claim);
            (Ok(ProbeClaim { order, releasable }), true)
        });
        match left {
            Ok(Ok(claim)) => {
                self.offers().remove(message_id);
                Ok(claim)
            }
            Ok(Err(taken)) => Err(taken),
            Err(_) => Err(Taken::Unrecorded),
        }
    }

    /// Return a new probe's claim only when the host definitively did not
    /// take the message. Existing, replaced and uncertain claims stay put.
    pub(crate) fn release_probe(
        &self,
        message_id: &str,
        probe: &ProbeClaim,
    ) -> std::io::Result<bool> {
        if !probe.releasable {
            return Ok(false);
        }
        // Record the definitive no-handoff result before changing the claim.
        // This separate, locked receipt survives a failed journal write and
        // lets a new router finish the exact same guarded release.
        self.edit_releases(|releases| {
            let newer = releases
                .get(message_id)
                .is_some_and(|saved| saved.order >= probe.order);
            if !newer {
                releases.insert(message_id.to_owned(), probe.clone());
            }
            (Ok(()), !newer)
        })?;
        self.retry_probe_release(message_id)
    }

    pub(crate) fn retry_probe_release(&self, message_id: &str) -> std::io::Result<bool> {
        self.edit_releases(|releases| {
            let Some(probe) = releases.get(message_id) else {
                return (Ok(false), false);
            };
            match self.release_probe_claim(message_id, probe) {
                Ok(released) => {
                    releases.remove(message_id);
                    (Ok(released), true)
                }
                Err(error) => (Err(error), false),
            }
        })
    }

    /// The receipt file has its own lock. Always take it before the claim
    /// journal's lock; journal-only operations never acquire this lock.
    fn edit_releases<R>(
        &self,
        change: impl FnOnce(&mut BTreeMap<String, ProbeClaim>) -> (std::io::Result<R>, bool),
    ) -> std::io::Result<R> {
        let record = self
            .path
            .as_ref()
            .ok_or_else(|| std::io::Error::other("no Codex hook record"))?;
        let path = record.with_extension("releases.json");
        let _lock = crate::platform::fs::lock_exclusive_migrating_legacy(
            &record.with_extension("releases.lock"),
        )?;
        let mut releases = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error),
        };
        let (result, changed) = change(&mut releases);
        if changed {
            write(
                &path,
                &serde_json::to_vec(&releases).map_err(std::io::Error::other)?,
            )?;
        }
        result
    }

    fn release_probe_claim(&self, message_id: &str, probe: &ProbeClaim) -> std::io::Result<bool> {
        if !probe.releasable {
            return Ok(false);
        }
        self.edit(|journal, _| {
            let ours = journal
                .claims
                .get(message_id)
                .is_some_and(|claim| claim.route == Route::Elsewhere && claim.order == probe.order);
            if ours {
                journal.claims.remove(message_id);
            }
            (ours, ours)
        })
    }
}
