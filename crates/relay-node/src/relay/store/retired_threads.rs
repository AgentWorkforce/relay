//! Codex threads taken off the relay stay off it until there is new
//! activity in them.
//!
//! An explicit unregister of a Codex registration that was not archived
//! retires its thread ([`Store::retire_codex_thread`]): automatic activation
//! skips it ([`Store::codex_thread_held`]), and a store merge never restores a
//! row registered before its retirement ([`Store::drop_retired_rows`]). The
//! marks are saved in the store, so a restart keeps them.
//!
//! A retired thread is admitted by itself again only on activity well after
//! its retirement: an update its provider records [`RETIRED_SETTLE_MS`] or
//! more later. The last writes of the turn being stopped, or an older
//! update read again, do not count. Registering it explicitly (or an
//! automatic registration that passed the activity check) clears the mark.
//! Marks are forgotten after [`RETIRED_KEEP_MS`].
//!
//! The thread key, the settle time and the keep time match the Desktop's own
//! retired-thread journal, so the two layers agree on what is retired.
//!
//! Known edges, accepted:
//! - `registeredAt` has whole seconds, so a row registered in the same
//!   second as its own unregister is taken for a new one: a stale writer
//!   could restore it, and that clears the mark. This keeps a kit's
//!   immediate re-join working; an automatic join and an unregister inside
//!   one second is not the rotation this guards against.
//! - The union protects the marks only while a writer that holds them takes
//!   part in the merge. A writer that does not know `retiredCodexThreads`
//!   and rewrites the file while no such core runs drops them; the
//!   Desktop's own journal, kept in a separate file, is the backstop then.

use super::*;

/// How long after its retirement a thread's own updates are still taken to
/// be the stopped turn's, not new activity.
pub const RETIRED_SETTLE_MS: i64 = 5 * 60 * 1000;
/// How long a mark is kept: a thread idle for this long is no longer
/// expected to be anyone's rotated-away session.
pub const RETIRED_KEEP_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// The mark key of a Codex target: its thread id, lowercase. Other kinds
/// are never retired.
fn thread_key(target: &Target) -> Option<String> {
    (target.kind == SessionKind::Codex).then(|| target.id.to_ascii_lowercase())
}

fn rfc3339_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// How strongly a registration holds a name: forwarding (a replaced alias)
/// is weaker than current (its own name or its current alias).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Claim {
    Forwarding,
    Current,
}

/// `registration`'s claim on `name`, when it was made, and the Relaycast
/// agent id it was made with (the tiebreak between equal times).
fn claim_on<'a>(
    registration: &'a Registration,
    name: &str,
) -> Option<(Claim, Option<i64>, &'a str)> {
    if registration.alias_name() == Some(name) {
        let alias = registration.alias.as_ref()?;
        return Some((
            Claim::Current,
            rfc3339_ms(&alias.registered_at),
            &alias.agent_id,
        ));
    }
    if registration.name == name {
        return Some((
            Claim::Current,
            rfc3339_ms(&registration.registered_at),
            &registration.agent_id,
        ));
    }
    registration
        .retired()
        .find(|alias| alias.name == name)
        .map(|alias| {
            (
                Claim::Forwarding,
                rfc3339_ms(&alias.registered_at),
                alias.agent_id.as_str(),
            )
        })
}

impl Store {
    /// When `target`'s thread was retired, if it is.
    pub fn codex_thread_retired_at(&self, target: &Target) -> Option<i64> {
        let key = thread_key(target)?;
        self.retired_codex_threads.get(&key).copied()
    }

    /// Retires `target`'s thread at `now_ms`: called for an explicit
    /// unregister of a registration that was not archived. Expired marks
    /// are dropped at the same time.
    pub fn retire_codex_thread(&mut self, target: &Target, now_ms: i64) {
        let Some(key) = thread_key(target) else {
            return;
        };
        self.retired_codex_threads.insert(key, now_ms);
        self.expire_retired_threads(now_ms);
    }

    /// Ends `target`'s mark: it was registered again.
    pub fn clear_retired_thread(&mut self, target: &Target) -> bool {
        thread_key(target).is_some_and(|key| self.retired_codex_threads.remove(&key).is_some())
    }

    /// Drops marks older than [`RETIRED_KEEP_MS`].
    pub fn expire_retired_threads(&mut self, now_ms: i64) {
        self.retired_codex_threads
            .retain(|_, retired| now_ms.saturating_sub(*retired) < RETIRED_KEEP_MS);
    }

    /// Whether automatic activation must leave `target` off the relay at
    /// `now_ms`: its thread is retired, the mark has not expired (it lasts
    /// [`RETIRED_KEEP_MS`], whether or not a store write pruned it since),
    /// and its provider records no update at least [`RETIRED_SETTLE_MS`]
    /// after the retirement (an update exactly that long after counts). An
    /// update missing, older than that, or a replay of the turn that was
    /// stopped keeps it held.
    pub fn codex_thread_held(
        &self,
        target: &Target,
        updated_at_ms: Option<i64>,
        now_ms: i64,
    ) -> bool {
        let Some(retired) = self.codex_thread_retired_at(target) else {
            return false;
        };
        if now_ms.saturating_sub(retired) >= RETIRED_KEEP_MS {
            return false;
        }
        !updated_at_ms.is_some_and(|updated| updated >= retired.saturating_add(RETIRED_SETTLE_MS))
    }

    /// Every mark any of `sides` holds, each at its latest retirement. An
    /// older writer omits the marks it does not know, so a mark is never
    /// lost in a merge; it ends only by [`Self::enforce_retired_threads`]
    /// finding its thread registered again.
    pub(super) fn merged_retired_threads(sides: [&Store; 3]) -> BTreeMap<String, i64> {
        let mut marks = BTreeMap::new();
        for (thread, retired) in sides.iter().flat_map(|s| &s.retired_codex_threads) {
            let mark = marks.entry(thread.clone()).or_insert(*retired);
            *mark = (*mark).max(*retired);
        }
        marks
    }

    /// Whether `registration` was made before its thread's retirement at
    /// `retired` (ms). `registeredAt` has whole seconds, so a row from the
    /// second of the retirement counts as new: an explicit join right after
    /// an unregister is never taken for the old row.
    fn registered_before(registration: &Registration, retired: i64) -> bool {
        let second = retired - retired.rem_euclid(1000);
        // A row whose time cannot be read is taken to be the old one.
        rfc3339_ms(&registration.registered_at).is_none_or(|registered| registered < second)
    }

    /// A merged store's marks and rows, made consistent: a thread
    /// registered after its retirement is no longer retired; a store merge
    /// can bring back a row another writer still held in memory after this
    /// one unregistered it, and a Codex row registered before its thread's
    /// retirement is that row, so it is dropped with its token. Its
    /// Relaycast identity was already removed by the unregister, so nothing
    /// is queued for it.
    pub(super) fn drop_retired_rows(&mut self) {
        let mut cleared = Vec::new();
        let mut dropped = Vec::new();
        for registration in &self.registrations {
            let Some(retired) = self.codex_thread_retired_at(&registration.target) else {
                continue;
            };
            if registration.archived_at.is_some() {
                continue;
            }
            if Self::registered_before(registration, retired) {
                dropped.push(registration.name.clone());
            } else {
                cleared.push(registration.target.clone());
            }
        }
        for target in &cleared {
            self.clear_retired_thread(target);
        }
        if dropped.is_empty() {
            return;
        }
        self.registrations.retain(|r| !dropped.contains(&r.name));
        for name in dropped {
            self.tokens.remove(&name);
        }
    }

    /// An automatic registration never speaks under a name another
    /// registration holds. Its current alias is dropped when another session
    /// answers to that name with a stronger claim: the current name or
    /// alias of a registration made by hand or by the session itself, or an
    /// automatic registration's current name or alias made later (on a tie,
    /// the one with the larger Relaycast agent id). A forwarding alias never
    /// takes the name from a current one. Nothing is deleted on
    /// Relaycast here: the name stays with the session that holds it.
    pub fn yield_contested_automatic_aliases(&mut self) -> Vec<String> {
        let contested: Vec<usize> = self
            .registrations
            .iter()
            .enumerate()
            .filter(|(_, r)| r.auto_activated == Some(true) && r.spawn.is_none())
            .filter_map(|(index, r)| {
                let alias = r.alias.as_ref()?;
                let own = rfc3339_ms(&alias.registered_at);
                let loses = self.registrations.iter().any(|other| {
                    if other.target == r.target || other.base_url != r.base_url {
                        return false;
                    }
                    let Some((claim, at, other_id)) = claim_on(other, &alias.name) else {
                        return false;
                    };
                    // A forwarding alias never takes the name from a
                    // current one, whoever registered it.
                    if claim != Claim::Current {
                        return false;
                    }
                    if other.auto_activated != Some(true) {
                        return true;
                    }
                    // Between two automatic current claims the later one
                    // wins; equal (whole-second) or both unreadable times
                    // go to the larger agent id, so exactly one keeps it.
                    let tie = other_id > alias.agent_id.as_str();
                    match (at, own) {
                        (Some(at), Some(own)) => at > own || (at == own && tie),
                        // An unreadable time on our side never wins.
                        (Some(_), None) => true,
                        (None, Some(_)) => false,
                        (None, None) => tie,
                    }
                });
                loses.then_some(index)
            })
            .collect();
        let mut yielded = Vec::new();
        for index in contested {
            let registration = &mut self.registrations[index];
            if let Some(alias) = registration.alias.take() {
                yielded.push(alias.name);
            }
        }
        yielded
    }

    /// Both rules a merged store is held to.
    pub(super) fn enforce_retired_threads(&mut self) {
        self.expire_retired_threads(crate::relay::state::now_ms());
        self.drop_retired_rows();
        self.yield_contested_automatic_aliases();
    }
}

#[cfg(test)]
#[path = "retired_threads_tests.rs"]
mod tests;
