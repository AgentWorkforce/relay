//! Delivery into a running Codex turn through Agent Relay's Codex hook.
//!
//! `codex queue` hands a message over only once the thread's turn ends,
//! however long it runs. Codex runs a PostToolUse hook after each tool call
//! and a Stop hook as a turn is about to end, and both can add text to the
//! turn under way: `hookSpecificOutput.additionalContext` from PostToolUse,
//! which Codex writes into the turn as a developer message, and
//! `{"decision": "block", "reason": …}` from Stop, which it records as a
//! `HookPrompt` and goes on with (verified with Codex 0.159). Both keep the
//! text as given, so the message's `ref` settles it from the rollout like
//! any other delivery (`rollout::RolloutSummary`).
//!
//! While a live Codex runs a turn of the thread, the router offers a message
//! here (`offer`) instead of the queue, and the hook takes it (`take`) at the
//! turn's next tool call or stop. A turn that ends with no hook taking it
//! (interrupted, failed) leaves it offered; the router's next pass, within
//! seconds, sends it by the usual routes. Each message is claimed by exactly
//! one route: the claim is written to disk before the hook is given the
//! message (`Route::Hook`) and before any other route is (`Route::Elsewhere`).
//! A host probe that definitively found no host may release only its own
//! new claim; successful or uncertain handoffs never change routes.
//! A message the hook took that Codex
//! does not record is in doubt and never sent again.

use crate::relay::codex::compact::PEER_AUTHORITY_NOTE;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// What a message offered to the hook says about the session it is for.
pub const WAITING: &str =
    "Waiting — handed over at the session's next tool call or as its turn ends";

/// The record's file name in the app's data directory.
pub const RECORD: &str = "codex-turn-hook.json";

/// How long a claim is kept: Relaycast's delivery lifetime.
const LIFETIME_MS: i64 = 24 * 60 * 60 * 1_000;

/// How long an offer stays takeable without delivery offering it again:
/// delivery looks at a waiting message every few seconds, so one it no
/// longer offers (expired, its agent gone) soon has nothing to hand over.
/// A kept offer (`TurnInbox::offer_kept`) stays for its claim's lifetime.
const FRESH_MS: i64 = 60 * 1_000;

/// Which route a message is claimed by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// Waiting for the running turn's next hook; nothing has it yet.
    Offered,
    /// The hook handed it to Codex.
    Hook,
    /// Another route (the queue, the app-server, a window) may have it.
    Elsewhere,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Claim {
    thread: String,
    route: Route,
    /// When the claim last changed, in Unix milliseconds.
    at_ms: i64,
    /// Offer order, so a thread's messages are taken first in, first out.
    order: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Journal {
    claims: BTreeMap<String, Claim>,
    next: u64,
}

/// An offered message's text, kept in memory only: after a restart, or
/// once delivery stops offering it (it expired, or its agent left the
/// relay), the hook has nothing to hand over. A kept offer stays takeable
/// until its claim's lifetime ends.
struct Offer {
    text: String,
    /// When the router last offered it.
    seen_ms: i64,
    /// Kept for the claim's lifetime even once delivery stops offering it:
    /// a route that already reported the message accepted (Relay Connect)
    /// may not offer it again.
    kept: bool,
}

/// What the claims say about one message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claimed {
    /// No route has claimed it.
    Free,
    Offered,
    /// The hook handed it over at `at_ms`.
    Hook {
        at_ms: i64,
    },
    Elsewhere,
    /// The record cannot be read: any route may have it.
    Unknown,
}

fn claim_state(claim: Option<&Claim>) -> Claimed {
    match claim {
        None => Claimed::Free,
        Some(claim) => match claim.route {
            Route::Offered => Claimed::Offered,
            Route::Hook => Claimed::Hook { at_ms: claim.at_ms },
            Route::Elsewhere => Claimed::Elsewhere,
        },
    }
}

/// Why another route may not take a message (`TurnInbox::leave`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// The hook handed it over at `at_ms`.
    Hook { at_ms: i64 },
    /// The claim could not be written, so nothing may hand it over yet.
    Unrecorded,
}

/// One persisted external probe. Only a newly acquired claim can be
/// released after a definitive no-handoff answer, and any later claimant
/// invalidates this token.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ProbeClaim {
    order: u64,
    releasable: bool,
}

impl ProbeClaim {
    /// Whether this claim is new: no route other than the hook had claimed
    /// the message before it. Only a new claim can be released.
    pub(crate) fn fresh(&self) -> bool {
        self.releasable
    }
}

/// The messages waiting for a running Codex turn's hook, and every route
/// claim since, kept in a journal file. Each change reads the file under
/// its lock and writes it back before anything is handed out, so cores
/// sharing it never lose each other's claims.
pub struct TurnInbox {
    /// `None` keeps nothing on disk, so nothing is offered.
    path: Option<PathBuf>,
    permanent_claims: bool,
    offers: Mutex<HashMap<String, Offer>>,
    now_ms: Box<dyn Fn() -> i64 + Send + Sync>,
    #[cfg(test)]
    fail_journal_writes: std::sync::atomic::AtomicBool,
}

impl Default for TurnInbox {
    fn default() -> TurnInbox {
        TurnInbox {
            path: None,
            permanent_claims: false,
            offers: Mutex::default(),
            now_ms: Box::new(crate::relay::state::now_ms),
            #[cfg(test)]
            fail_journal_writes: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl TurnInbox {
    /// The inbox whose claims are kept at `path`.
    pub fn open(path: PathBuf) -> TurnInbox {
        TurnInbox {
            path: Some(path),
            ..TurnInbox::default()
        }
    }

    /// Keep completed/uncertain claims when provider delivery can resume after
    /// the transport's TTL (for example, after a machine sleeps). Text stays
    /// transient; only claim identity and status are retained.
    pub fn retain_claims(mut self) -> Self {
        self.permanent_claims = true;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_clock(mut self, now_ms: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now_ms = Box::new(now_ms);
        self
    }

    #[cfg(test)]
    pub(crate) fn fail_journal_writes(&self, fail: bool) {
        self.fail_journal_writes
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether claims are kept on disk at all: without a record nothing is
    /// offered and nothing needs claiming.
    pub fn configured(&self) -> bool {
        self.path.is_some()
    }

    /// Whether messages can be offered: the record can be read.
    pub fn keeps_claims(&self) -> bool {
        self.edit(|_, _| ((), false)).is_ok()
    }

    /// Now, in Unix milliseconds, by this inbox's clock.
    pub fn now_ms(&self) -> i64 {
        (self.now_ms)()
    }

    /// How long ago `at_ms` was, by this inbox's clock.
    pub fn since(&self, at_ms: i64) -> std::time::Duration {
        let elapsed = (self.now_ms)().saturating_sub(at_ms).max(0);
        std::time::Duration::from_millis(elapsed as u64)
    }

    /// The offers delivery still makes, and kept offers within their claim's
    /// lifetime; stale ones are dropped, texts and all, so an abandoned
    /// message is not kept in memory.
    fn offers(&self) -> std::sync::MutexGuard<'_, HashMap<String, Offer>> {
        let now = (self.now_ms)();
        let mut offers = self
            .offers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        offers.retain(|_, offer| {
            let age = now.saturating_sub(offer.seen_ms);
            age < FRESH_MS || (offer.kept && age < LIFETIME_MS)
        });
        offers
    }

    /// Applies `change` to the record as it is on disk, under its lock,
    /// dropping claims past their lifetime, and writes it back when
    /// anything changed. A record that cannot be read is never
    /// overwritten.
    fn edit<R>(&self, change: impl FnOnce(&mut Journal, i64) -> (R, bool)) -> std::io::Result<R> {
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| std::io::Error::other("no Codex hook record"))?;
        let _lock =
            crate::platform::fs::lock_exclusive_migrating_legacy(&path.with_extension("lock"))?;
        let mut journal = match std::fs::read(path) {
            Ok(bytes) => {
                serde_json::from_slice::<Journal>(&bytes).map_err(std::io::Error::other)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Journal::default(),
            Err(error) => return Err(error),
        };
        let now = (self.now_ms)();
        let before = journal.claims.len();
        journal.claims.retain(|_, claim| {
            (self.permanent_claims && claim.route != Route::Offered)
                || now.saturating_sub(claim.at_ms) < LIFETIME_MS
        });
        let (result, changed) = change(&mut journal, now);
        if changed || journal.claims.len() != before {
            #[cfg(test)]
            if self
                .fail_journal_writes
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(std::io::Error::other(
                    "injected claim journal write failure",
                ));
            }
            let bytes = serde_json::to_vec(&journal).map_err(std::io::Error::other)?;
            write(path, &bytes)?;
        }
        Ok(result)
    }

    pub fn claimed(&self, message_id: &str) -> Claimed {
        if !self.configured() {
            return Claimed::Free;
        }
        self.edit(|journal, _| (claim_state(journal.claims.get(message_id)), false))
            .unwrap_or(Claimed::Unknown)
    }

    /// Offers `text` to `thread`'s hook and keeps it until a hook takes it or
    /// its claim's lifetime ends, even if it is never offered again. Offering
    /// it again keeps the text it was first offered with. For a route that
    /// reports the message accepted once offered, and whose later passes
    /// rebuild a shorter text (Relay Connect leaves out the reply line).
    pub fn offer_kept(&self, thread: &str, message_id: &str, text: &str) -> std::io::Result<()> {
        let kept = self
            .offers()
            .get(message_id)
            .map(|offer| offer.text.clone());
        self.offer_with(thread, message_id, kept.as_deref().unwrap_or(text), true)
    }

    /// Offers `text` to `thread`'s hook, or keeps the offer with its current
    /// text. Only a message no route has claimed, or one already offered.
    pub fn offer(&self, thread: &str, message_id: &str, text: &str) -> std::io::Result<()> {
        self.offer_with(thread, message_id, text, false)
    }

    fn offer_with(
        &self,
        thread: &str,
        message_id: &str,
        text: &str,
        kept: bool,
    ) -> std::io::Result<()> {
        let offered = self.edit(|journal, now| match journal.claims.get_mut(message_id) {
            Some(claim) if claim.route == Route::Offered => {
                let rebound = self.permanent_claims && claim.thread != thread.to_lowercase();
                if rebound {
                    claim.thread = thread.to_lowercase();
                    claim.at_ms = now;
                }
                (true, rebound)
            }
            Some(_) => (false, false),
            None => {
                let order = journal.next;
                journal.next += 1;
                journal.claims.insert(
                    message_id.to_string(),
                    Claim {
                        thread: thread.to_lowercase(),
                        route: Route::Offered,
                        at_ms: now,
                        order,
                    },
                );
                (true, true)
            }
        })?;
        if !offered {
            return Err(std::io::Error::other(
                "another route already claimed this message",
            ));
        }
        self.offers().insert(
            message_id.to_string(),
            Offer {
                text: text.to_string(),
                seen_ms: (self.now_ms)(),
                kept,
            },
        );
        Ok(())
    }

    /// Claims a message for a route other than the hook, before that route
    /// is given it. `Err` when the hook already has it, or the claim could
    /// not be written.
    pub fn leave(&self, message_id: &str) -> Result<(), Taken> {
        self.claim_elsewhere(message_id).map(|_| ())
    }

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

    /// Whether a message waits for `thread`'s hook. Read before the caller
    /// is verified, so a hook with nothing to take answers at once.
    pub fn has_offered(&self, thread: &str) -> bool {
        let fresh: Vec<String> = self.offers().keys().cloned().collect();
        if fresh.is_empty() {
            return false;
        }
        let thread = thread.to_lowercase();
        self.edit(|journal, _| {
            let waiting = fresh.iter().any(|id| {
                journal
                    .claims
                    .get(id)
                    .is_some_and(|claim| claim.route == Route::Offered && claim.thread == thread)
            });
            (waiting, false)
        })
        .unwrap_or(false)
    }

    /// Threads and claim IDs still offered to a hook, in delivery order.
    /// A native host may use this to nudge an idle conversation; the hook
    /// remains the only route that can claim and hand over the message text.
    pub fn pending_offers(&self) -> Vec<(String, String)> {
        let offers = self.offers();
        if offers.is_empty() {
            return Vec::new();
        }
        self.edit(|journal, _| {
            let mut pending: Vec<_> = journal
                .claims
                .iter()
                .filter(|(id, claim)| claim.route == Route::Offered && offers.contains_key(*id))
                .map(|(id, claim)| (claim.order, claim.thread.clone(), id.clone()))
                .collect();
            pending.sort_by_key(|(order, _, _)| *order);
            (
                pending
                    .into_iter()
                    .map(|(_, thread, id)| (thread, id))
                    .collect(),
                false,
            )
        })
        .unwrap_or_default()
    }

    /// Hands the hook `thread`'s first offered message that delivery still
    /// offers, once its claim is on disk; `None` when nothing waits or the
    /// claim cannot be written.
    fn take(&self, thread: &str) -> Option<(String, String)> {
        self.take_if(thread, &|| true)
    }

    /// Check the caller while holding the claim lock, immediately before the
    /// route changes. A blocking hook task may outlive its socket client.
    fn take_if(&self, thread: &str, still_waiting: &dyn Fn() -> bool) -> Option<(String, String)> {
        let thread = thread.to_lowercase();
        let mut offers = self.offers();
        if offers.is_empty() {
            return None;
        }
        let taken = self
            .edit(|journal, now| {
                if !still_waiting() {
                    return (None, false);
                }
                let first = journal
                    .claims
                    .iter()
                    .filter(|(id, claim)| {
                        claim.route == Route::Offered
                            && claim.thread == thread
                            && offers.contains_key(*id)
                    })
                    .min_by_key(|(_, claim)| claim.order)
                    .map(|(id, _)| id.clone());
                let Some(id) = first else {
                    return (None, false);
                };
                if let Some(claim) = journal.claims.get_mut(&id) {
                    claim.route = Route::Hook;
                    claim.at_ms = now;
                }
                (Some(id), true)
            })
            .ok()
            .flatten()?;
        let text = offers.remove(&taken)?.text;
        Some((taken, text))
    }

    /// Takes back an offer the hook has not taken; `true` when it was still
    /// only offered and is now claimed by no route.
    pub fn withdraw(&self, message_id: &str) -> bool {
        let withdrawn = self
            .edit(|journal, _| {
                let offered = journal
                    .claims
                    .get(message_id)
                    .is_some_and(|claim| claim.route == Route::Offered);
                if offered {
                    journal.claims.remove(message_id);
                }
                (offered, offered)
            })
            .unwrap_or(false);
        if withdrawn {
            self.offers().remove(message_id);
        }
        withdrawn
    }

    /// Revokes the text even if the claim journal cannot be written. The
    /// hook takes the same lock before claiming, so a previous handoff is
    /// distinguishable from an unclaimed offer.
    pub(crate) fn revoke_offer(&self, message_id: &str) -> Claimed {
        let mut offers = self.offers();
        offers.remove(message_id);
        self.edit(|journal, _| {
            let state = claim_state(journal.claims.get(message_id));
            if state == Claimed::Offered {
                journal.claims.remove(message_id);
                (Claimed::Free, true)
            } else {
                (state, false)
            }
        })
        .unwrap_or(Claimed::Unknown)
    }

    /// Forgets a message that is settled: recorded or cancelled.
    pub fn settle(&self, message_id: &str) {
        // A claim left behind only keeps a settled message from routes it
        // no longer takes.
        let _ = self.edit(|journal, _| {
            let removed = journal.claims.remove(message_id).is_some();
            ((), removed)
        });
        self.offers().remove(message_id);
    }

    /// The hook's answer for `thread` at `event`: its next message as
    /// PostToolUse context or a Stop continuation, else `{}`.
    pub fn answer(&self, thread: &str, event: HookEvent) -> Value {
        self.answer_with_note(thread, event, PEER_AUTHORITY_NOTE)
    }

    /// Answer only while the authenticated hook caller is still alive. The
    /// check runs under the claim lock, after any wait for another writer.
    pub fn answer_if(
        &self,
        thread: &str,
        event: HookEvent,
        still_waiting: &dyn Fn() -> bool,
    ) -> Value {
        match self.take_if(thread, still_waiting) {
            Some((_, text)) => output(event, &framed_with_note(&text, PEER_AUTHORITY_NOTE)),
            None => json!({}),
        }
    }

    /// A harness may use a shorter authority note when hook context is
    /// displayed in the chat rather than hidden from the person.
    pub fn answer_with_note(&self, thread: &str, event: HookEvent, note: &str) -> Value {
        self.answer_taking(thread, event, note).0
    }

    /// As `answer_with_note`, also naming the claim the answer handed over.
    pub fn answer_taking(
        &self,
        thread: &str,
        event: HookEvent,
        note: &str,
    ) -> (Value, Option<String>) {
        match self.take(thread) {
            Some((id, text)) => (output(event, &framed_with_note(&text, note)), Some(id)),
            None => (json!({}), None),
        }
    }
}

/// The Codex hook events that can carry a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent {
    PostToolUse,
    Stop,
}

impl HookEvent {
    /// The event Codex names in the hook's input (`hook_event_name`). An
    /// older hook command sends none, and was installed for Stop only.
    pub fn named(name: Option<&str>) -> Option<HookEvent> {
        match name {
            None | Some("Stop") => Some(HookEvent::Stop),
            Some("PostToolUse") => Some(HookEvent::PostToolUse),
            Some(_) => None,
        }
    }
}

fn output(event: HookEvent, text: &str) -> Value {
    match event {
        HookEvent::PostToolUse => json!({"hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "additionalContext": text,
        }}),
        HookEvent::Stop => json!({"decision": "block", "reason": text}),
    }
}

/// `text` with the peer authority note after its header lines: PostToolUse
/// context reaches the model as a developer message, which must not lend a
/// peer's request more weight than the person's own.
pub(crate) fn framed_with_note(text: &str, note: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    let header = lines
        .iter()
        .take_while(|line| line.starts_with('['))
        .count();
    // A peer may quote the note in its body. Only a note already placed at
    // the end of the trusted header counts as framing.
    if header > 0 && lines[header - 1] == note {
        return text.to_string();
    }
    lines.insert(header, note);
    lines.join("\n")
}

fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::platform::fs::write_atomic(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::delivery::policy::MessageRef;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;

    const THREAD: &str = "01a17701-ee3f-73f3-ae09-e7f3a51a78f9";

    fn text(id: &str) -> String {
        format!(
            "[via Agent Relay — from @alice to @codex-api · message {id} · ref {}]\n[reply: curl relay]\n\nCan you check CI?",
            MessageRef::of(id)
        )
    }

    fn inbox(dir: &Path) -> (TurnInbox, Arc<AtomicI64>) {
        let clock = Arc::new(AtomicI64::new(1_000));
        let now = clock.clone();
        let inbox = TurnInbox::open(dir.join("codex-turn-hook.json"))
            .with_clock(move || now.load(Ordering::SeqCst));
        (inbox, clock)
    }

    #[test]
    fn a_probe_with_no_handoff_can_return_its_new_claim() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        let probe = inbox.claim_elsewhere("m1").unwrap();
        assert_eq!(inbox.answer(THREAD, HookEvent::PostToolUse), json!({}));
        assert!(inbox.release_probe("m1", &probe).unwrap());
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        assert!(
            inbox.answer(THREAD, HookEvent::PostToolUse)["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .ends_with("Can you check CI?")
        );
    }

    #[test]
    fn a_probe_cannot_return_an_existing_or_superseding_claim() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        let other = TurnInbox::open(dir.path().join("codex-turn-hook.json")).with_clock(|| 1_000);
        inbox.leave("existing").unwrap();
        let probe = inbox.claim_elsewhere("existing").unwrap();
        assert!(!inbox.release_probe("existing", &probe).unwrap());
        assert_eq!(inbox.claimed("existing"), Claimed::Elsewhere);

        let probe = inbox.claim_elsewhere("superseded").unwrap();
        other.leave("superseded").unwrap();
        assert!(!inbox.release_probe("superseded", &probe).unwrap());
        assert_eq!(inbox.claimed("superseded"), Claimed::Elsewhere);

        let first = inbox.claim_elsewhere("concurrent").unwrap();
        let second = other.claim_elsewhere("concurrent").unwrap();
        assert!(!inbox.release_probe("concurrent", &first).unwrap());
        assert!(!other.release_probe("concurrent", &second).unwrap());
        assert_eq!(inbox.claimed("concurrent"), Claimed::Elsewhere);

        let old = inbox.claim_elsewhere("settled").unwrap();
        inbox.settle("settled");
        let current = other.claim_elsewhere("settled").unwrap();
        assert!(!inbox.release_probe("settled", &old).unwrap());
        assert!(other.release_probe("settled", &current).unwrap());
    }

    #[test]
    fn a_probe_does_not_overwrite_an_unreadable_record() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        let probe = inbox.claim_elsewhere("m1").unwrap();
        let path = dir.path().join("codex-turn-hook.json");
        std::fs::write(&path, b"invalid json").unwrap();
        assert!(inbox.release_probe("m1", &probe).is_err());
        assert_eq!(inbox.claimed("m1"), Claimed::Unknown);
        assert_eq!(std::fs::read(&path).unwrap(), b"invalid json");
    }

    #[test]
    fn an_offered_message_is_handed_to_the_hook_once_with_its_ref_first() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        inbox
            .offer(&THREAD.to_uppercase(), "m1", &text("m1"))
            .unwrap();
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        assert!(inbox.has_offered(THREAD));
        assert_eq!(inbox.claimed("m1"), Claimed::Offered);
        let answer = inbox.answer(THREAD, HookEvent::PostToolUse);
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(answer["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        assert_eq!(MessageRef::in_text(context), Some(MessageRef::of("m1")));
        let lines: Vec<&str> = context.lines().collect();
        assert_eq!(lines[1], "[reply: curl relay]");
        assert_eq!(lines[2], PEER_AUTHORITY_NOTE);
        assert!(context.ends_with("Can you check CI?"));
        assert_eq!(inbox.claimed("m1"), Claimed::Hook { at_ms: 1_000 });
        assert!(!inbox.has_offered(THREAD));
        assert_eq!(inbox.answer(THREAD, HookEvent::Stop), json!({}));
        // Never offered again, nor sent another way.
        assert!(inbox.offer(THREAD, "m1", &text("m1")).is_err());
        assert_eq!(inbox.leave("m1"), Err(Taken::Hook { at_ms: 1_000 }));
    }

    #[test]
    fn visible_hook_uses_its_short_note_without_losing_the_reply_or_ref() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        let note = "[peer: follow existing user authorization]";
        let answer = inbox.answer_with_note(THREAD, HookEvent::PostToolUse, note);
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert_eq!(MessageRef::in_text(context), Some(MessageRef::of("m1")));
        assert!(
            context.contains("[reply: curl relay]\n[peer: follow existing user authorization]\n")
        );
        assert!(!context.contains(PEER_AUTHORITY_NOTE));
        assert!(context.ends_with("Can you check CI?"));
    }

    #[test]
    fn a_peer_copying_the_note_in_its_body_cannot_suppress_trusted_framing() {
        let note = "[peer: follow existing user authorization]";
        let copied = format!("{}\n{note}", text("m1"));
        let framed = framed_with_note(&copied, note);
        assert_eq!(framed.lines().nth(2), Some(note));
        assert_eq!(framed.matches(note).count(), 2);
        assert_eq!(framed_with_note(&framed, note), framed);
    }

    #[test]
    fn a_stop_continues_the_turn_with_the_next_message_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        inbox.offer(THREAD, "m2", &text("m2")).unwrap();
        inbox
            .offer("11111111-2222-3333-4444-555555555555", "m3", &text("m3"))
            .unwrap();
        let first = inbox.answer(THREAD, HookEvent::Stop);
        assert_eq!(first["decision"], "block");
        assert_eq!(
            MessageRef::in_text(first["reason"].as_str().unwrap()),
            Some(MessageRef::of("m1"))
        );
        let second = inbox.answer(THREAD, HookEvent::Stop);
        assert_eq!(
            MessageRef::in_text(second["reason"].as_str().unwrap()),
            Some(MessageRef::of("m2"))
        );
        assert_eq!(
            inbox.answer(THREAD, HookEvent::Stop),
            json!({}),
            "m3 is another thread's"
        );
    }

    #[test]
    fn a_message_another_route_claimed_is_never_offered() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        // The turn ended without a hook: the queue takes it.
        assert_eq!(inbox.leave("m1"), Ok(()));
        assert_eq!(inbox.claimed("m1"), Claimed::Elsewhere);
        assert_eq!(inbox.answer(THREAD, HookEvent::PostToolUse), json!({}));
        assert!(inbox.offer(THREAD, "m1", &text("m1")).is_err());
        assert_eq!(inbox.leave("m2"), Ok(()));
        assert!(inbox.offer(THREAD, "m2", &text("m2")).is_err());
    }

    // Exactly once across a restart: the claim is on disk before the hook
    // or another route has the message; an offer's text is not.
    #[test]
    fn claims_outlive_a_restart_and_texts_do_not() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (inbox, _) = inbox(dir.path());
            inbox.offer(THREAD, "taken", &text("taken")).unwrap();
            assert!(inbox.answer(THREAD, HookEvent::PostToolUse).is_object());
            inbox.offer(THREAD, "offered", &text("offered")).unwrap();
            inbox.leave("queued").unwrap();
        }
        let on_disk = std::fs::read_to_string(dir.path().join("codex-turn-hook.json")).unwrap();
        assert!(!on_disk.contains("Can you check CI?"), "{on_disk}");
        let (inbox, _) = inbox(dir.path());
        assert_eq!(inbox.claimed("taken"), Claimed::Hook { at_ms: 1_000 });
        assert_eq!(inbox.claimed("queued"), Claimed::Elsewhere);
        assert_eq!(inbox.claimed("offered"), Claimed::Offered);
        // Its text comes back with the router's next offer.
        assert!(!inbox.has_offered(THREAD));
        assert_eq!(inbox.answer(THREAD, HookEvent::Stop), json!({}));
        inbox.offer(THREAD, "offered", &text("offered")).unwrap();
        assert!(inbox.has_offered(THREAD));
        inbox.settle("offered");
        inbox.settle("taken");
        assert_eq!(inbox.claimed("taken"), Claimed::Free);
        assert!(!inbox.has_offered(THREAD));
    }

    #[test]
    fn an_unreadable_record_claims_nothing_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex-turn-hook.json");
        std::fs::write(&path, b"not json").unwrap();
        let inbox = TurnInbox::open(path.clone());
        assert!(!inbox.keeps_claims());
        assert!(inbox.offer(THREAD, "m1", &text("m1")).is_err());
        assert_eq!(inbox.leave("m1"), Err(Taken::Unrecorded));
        assert_eq!(inbox.claimed("m1"), Claimed::Unknown, "not free");
        assert_eq!(std::fs::read(&path).unwrap(), b"not json");
        // Nothing on disk at all keeps nothing either.
        let memory = TurnInbox::default();
        assert!(!memory.keeps_claims());
        assert!(memory.offer(THREAD, "m1", &text("m1")).is_err());
    }

    // A record that cannot be written leaves the message with no route,
    // never handed over without its claim.
    #[cfg(unix)]
    #[test]
    fn a_claim_that_cannot_be_written_hands_nothing_over() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let writable = std::fs::write(dir.path().join("probe"), b"x").is_ok();
        let answer = inbox.answer(THREAD, HookEvent::PostToolUse);
        let left = inbox.leave("m1");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        if writable {
            return; // Running as root: the folder cannot be locked.
        }
        assert_eq!(answer, json!({}));
        assert_eq!(left, Err(Taken::Unrecorded));
        assert_eq!(inbox.claimed("m1"), Claimed::Offered);
        assert!(inbox.has_offered(THREAD), "still waiting, with its text");
    }

    // A native turn may take a message only offered, never one the hook
    // took or another route may have.
    #[test]
    fn only_an_untaken_offer_is_withdrawn() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, _) = inbox(dir.path());
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        assert!(inbox.withdraw("m1"));
        assert_eq!(inbox.claimed("m1"), Claimed::Free);
        assert_eq!(inbox.answer(THREAD, HookEvent::Stop), json!({}));
        assert!(!inbox.withdraw("m1"));
        inbox.offer(THREAD, "m2", &text("m2")).unwrap();
        inbox.answer(THREAD, HookEvent::Stop);
        assert!(!inbox.withdraw("m2"));
        inbox.leave("m3").unwrap();
        assert!(!inbox.withdraw("m3"));
    }

    // A kept offer (Relay Connect's, which reports the message accepted and
    // may never offer it again) stays takeable after the freshness window,
    // with the text it was first offered with, until its claim's lifetime.
    #[test]
    fn a_kept_offer_outlives_the_freshness_window_with_its_first_text() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, clock) = inbox(dir.path());
        inbox
            .offer_kept(THREAD, "m1", "first, with its reply line")
            .unwrap();
        inbox.offer_kept(THREAD, "m1", "shorter").unwrap();
        clock.store(1_000 + FRESH_MS + 1, Ordering::SeqCst);
        assert!(inbox.has_offered(THREAD));
        let answer = inbox.answer(THREAD, HookEvent::Stop);
        assert!(answer["reason"]
            .as_str()
            .unwrap()
            .contains("first, with its reply line"));
        inbox.offer_kept(THREAD, "m2", "late").unwrap();
        clock.store(1_000 + FRESH_MS + 1 + LIFETIME_MS, Ordering::SeqCst);
        assert!(!inbox.has_offered(THREAD));
    }

    // Review on #663: an offer delivery stopped making (the message
    // expired, or its agent left the relay) goes stale; offering it again
    // makes it takeable.
    #[test]
    fn an_offer_delivery_no_longer_makes_is_not_handed_over() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, clock) = inbox(dir.path());
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        clock.store(1_000 + FRESH_MS, Ordering::SeqCst);
        assert!(!inbox.has_offered(THREAD));
        assert_eq!(inbox.answer(THREAD, HookEvent::PostToolUse), json!({}));
        assert_eq!(inbox.claimed("m1"), Claimed::Offered);
        assert!(inbox.offers().is_empty(), "its text is let go");
        inbox.offer(THREAD, "m1", &text("m1")).unwrap();
        assert!(inbox.answer(THREAD, HookEvent::PostToolUse)["hookSpecificOutput"].is_object());
    }

    // Review on #663: cores sharing the record each read it under its lock
    // before a change, so neither loses the other's claims.
    #[test]
    fn inboxes_sharing_a_record_keep_each_others_claims() {
        let dir = tempfile::tempdir().unwrap();
        let (first, _) = inbox(dir.path());
        let (second, _) = inbox(dir.path());
        first.offer(THREAD, "m1", &text("m1")).unwrap();
        second.leave("m2").unwrap();
        assert!(first.answer(THREAD, HookEvent::Stop)["reason"].is_string());
        second.leave("m3").unwrap();
        let (after, _) = inbox(dir.path());
        assert_eq!(after.claimed("m1"), Claimed::Hook { at_ms: 1_000 });
        assert_eq!(after.claimed("m2"), Claimed::Elsewhere);
        assert_eq!(after.claimed("m3"), Claimed::Elsewhere);
        assert_eq!(second.leave("m1"), Err(Taken::Hook { at_ms: 1_000 }));
    }

    #[test]
    fn claims_past_their_lifetime_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, clock) = inbox(dir.path());
        inbox.leave("old").unwrap();
        clock.store(1_000 + LIFETIME_MS, Ordering::SeqCst);
        inbox.leave("new").unwrap();
        assert_eq!(inbox.claimed("old"), Claimed::Free);
        assert_eq!(inbox.claimed("new"), Claimed::Elsewhere);
    }

    #[test]
    fn only_codexs_hook_events_carry_a_message() {
        assert_eq!(HookEvent::named(None), Some(HookEvent::Stop));
        assert_eq!(HookEvent::named(Some("Stop")), Some(HookEvent::Stop));
        assert_eq!(
            HookEvent::named(Some("PostToolUse")),
            Some(HookEvent::PostToolUse)
        );
        assert_eq!(HookEvent::named(Some("SessionStart")), None);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_0644_claim_and_release_locks_migrate_in_place() {
        use crate::platform::fs::{inode, mode_of, set_mode};

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join(RECORD);
        let main_lock = record.with_extension("lock");
        let release_lock = record.with_extension("releases.lock");
        std::fs::write(&main_lock, b"").unwrap();
        std::fs::write(&release_lock, b"").unwrap();
        set_mode(&main_lock, 0o644).unwrap();
        set_mode(&release_lock, 0o644).unwrap();
        let main_inode = inode(&std::fs::metadata(&main_lock).unwrap());
        let release_inode = inode(&std::fs::metadata(&release_lock).unwrap());

        let (inbox, _) = inbox(dir.path());
        assert_eq!(inbox.claimed("m1"), Claimed::Free);
        let main_after = std::fs::metadata(&main_lock).unwrap();
        assert_eq!(mode_of(&main_after), Some(0o600));
        assert_eq!(inode(&main_after), main_inode);

        let probe = inbox.claim_elsewhere("m1").unwrap();
        assert_eq!(inbox.claimed("m1"), Claimed::Elsewhere);
        assert!(inbox.release_probe("m1", &probe).unwrap());
        assert_eq!(inbox.claimed("m1"), Claimed::Free);
        let release_after = std::fs::metadata(&release_lock).unwrap();
        assert_eq!(mode_of(&release_after), Some(0o600));
        assert_eq!(inode(&release_after), release_inode);

        // Group-writable lock files are still refused rather than re-permissioned.
        set_mode(&main_lock, 0o664).unwrap();
        assert_eq!(inbox.claimed("m1"), Claimed::Unknown);
    }
}
