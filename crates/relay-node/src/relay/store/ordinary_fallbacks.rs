//! Passive generated-key provenance. This can veto a fresh protected send;
//! it grants no dispatch, receipt, credential, parent or recipient authority.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

// Retain uncertainty evidence without an unsafe age-based eviction policy.
// Refuse a new Start at capacity; reserve bytes for its later NoWrite proof.
// Existing/legacy evidence is never deleted and exact terminals may still close.
const MAX_HISTORY_STARTS: usize = 4096;
const MAX_HISTORY_BYTES: usize = 4 * 1024 * 1024;

fn encoded_len_bounded(value: &impl Serialize) -> Result<usize, ()> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let next = self
                .0
                .checked_add(bytes.len())
                .filter(|n| *n <= MAX_HISTORY_BYTES)
                .ok_or_else(|| std::io::Error::other("ordinary history capacity"))?;
            self.0 = next;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).map_err(|_| ())?;
    Ok(count.0)
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn index(actor: &str, key: &str) -> String {
    format!("{actor}:{key}")
}
fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Scope {
    actor_id: String,
    origin_sha256: String,
    key_sha256: String,
    operation_sha256: String,
}
impl Scope {
    pub(crate) fn for_send(
        actor: &str,
        origin: &str,
        key: &str,
        operation: &Value,
    ) -> Result<Self, ()> {
        if actor.is_empty() || origin.is_empty() || key.is_empty() {
            return Err(());
        }
        Ok(Self {
            actor_id: actor.into(),
            origin_sha256: digest(origin.as_bytes()),
            key_sha256: digest(key.as_bytes()),
            operation_sha256: digest(&serde_json::to_vec(operation).map_err(|_| ())?),
        })
    }
    fn valid(&self) -> bool {
        !self.actor_id.is_empty()
            && valid_digest(&self.origin_sha256)
            && valid_digest(&self.key_sha256)
            && valid_digest(&self.operation_sha256)
    }
}
/// Passive exact-wire retry data, never dispatch/receipt/credential authority.
/// The ordered fingerprints cover read bytes and upload metadata; only remote
/// uploaded IDs are retained. No local path, filename, body or token is stored.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Uploaded {
    pub(crate) fingerprints: Vec<String>,
    pub(crate) file_ids: Vec<String>,
}
impl Uploaded {
    fn valid(&self) -> bool {
        !self.file_ids.is_empty()
            && self.file_ids.len() <= crate::relay::files::MAX_SEND_FILES
            && self.file_ids.len() == self.fingerprints.len()
            && self.fingerprints.iter().all(|value| valid_digest(value))
            && self
                .file_ids
                .iter()
                .all(|id| !id.is_empty() && id.len() <= 1024 && !id.chars().any(char::is_control))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    scope: Scope,
    generation: String,
    not_written: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uploaded: Option<Uploaded>,
}
#[derive(Clone)]
pub(crate) struct Attempt(Event, bool);
impl Attempt {
    /// Captured atomically before this invocation appends its own Start.
    pub(crate) fn prior_possible(&self) -> bool {
        self.1
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Prior {
    Untracked,
    KnownUnsent,
    PossiblySent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BeginError {
    Unavailable,
    // The key's state is captured before any new Start under the same decision.
    // Capacity is not proof that an already-tracked operation never sent.
    Capacity(Prior),
}

/// No raw key, origin, body or token is serialized. Separate live generations
/// prevent one constructor failure from clearing a concurrent possible send.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    #[serde(default)]
    records: BTreeMap<String, Vec<Event>>,
}
impl History {
    fn generations(&self, actor: &str, key: &str) -> Result<Vec<(&Scope, bool)>, ()> {
        let Some(events) = self.records.get(&index(actor, key)) else {
            return Ok(Vec::new());
        };
        let mut groups: BTreeMap<&str, (&Scope, Option<&Uploaded>, bool, bool)> = BTreeMap::new();
        for event in events {
            if !event.scope.valid()
                || event
                    .uploaded
                    .as_ref()
                    .is_some_and(|uploaded| !uploaded.valid())
                || event.scope.actor_id != actor
                || event.scope.key_sha256 != key
                || event.generation.is_empty()
            {
                return Err(());
            }
            let group = groups.entry(&event.generation).or_insert((
                &event.scope,
                event.uploaded.as_ref(),
                false,
                false,
            ));
            if group.0 != &event.scope || group.1 != event.uploaded.as_ref() {
                return Err(());
            }
            if event.not_written {
                group.3 = true;
            } else {
                group.2 = true;
            }
        }
        groups
            .into_values()
            .map(|(scope, _uploaded, started, closed)| {
                if started {
                    Ok((scope, closed))
                } else {
                    Err(())
                }
            })
            .collect()
    }
    pub(crate) fn prior(&self, actor: &str, key: &str) -> Result<Prior, ()> {
        let groups = self.generations(actor, &digest(key.as_bytes()))?;
        if groups.is_empty() {
            Ok(Prior::Untracked)
        } else if groups.iter().all(|(_, closed)| *closed) {
            Ok(Prior::KnownUnsent)
        } else {
            Ok(Prior::PossiblySent)
        }
    }
    fn reserve_start_capacity(&self, next: &Event) -> Result<(), ()> {
        // Count without allocating an unbounded serialized legacy image.
        let mut reserved = encoded_len_bounded(self)?;
        let mut starts = 0usize;
        for events in self.records.values() {
            let terminals: BTreeSet<_> = events.iter().filter(|e| e.not_written).cloned().collect();
            for start in events.iter().filter(|e| !e.not_written) {
                starts = starts.checked_add(1).ok_or(())?;
                if starts >= MAX_HISTORY_STARTS {
                    return Err(());
                }
                let mut terminal = start.clone();
                terminal.not_written = true;
                if !terminals.contains(&terminal) {
                    // true is no longer than false in JSON; one comma covers
                    // the terminal's future array insertion.
                    reserved = reserved
                        .checked_add(encoded_len_bounded(start)?.checked_add(1).ok_or(())?)
                        .filter(|n| *n <= MAX_HISTORY_BYTES)
                        .ok_or(())?;
                }
            }
        }
        let event_bytes = encoded_len_bounded(next)?;
        let key_bytes = encoded_len_bounded(&index(&next.scope.actor_id, &next.scope.key_sha256))?;
        // Conservatively include a new map key, colon/brackets and separators
        // even when that key already exists; both Start and future terminal fit.
        let extra = event_bytes
            .checked_mul(2)
            .and_then(|n| n.checked_add(key_bytes))
            .and_then(|n| n.checked_add(5))
            .ok_or(())?;
        reserved
            .checked_add(extra)
            .filter(|n| *n <= MAX_HISTORY_BYTES)
            .ok_or(())?;
        Ok(())
    }

    /// Later ordinary retries are recorded only for an already-generated key.
    /// Every live request gets a new generation, even if its scope is equal.
    pub(crate) fn begin(
        &mut self,
        scope: Scope,
        only_if_tracked: bool,
    ) -> Result<Option<Attempt>, BeginError> {
        self.begin_with_uploaded(scope, only_if_tracked, None)
    }

    /// Attach original upload IDs only to a real new generated Start, under
    /// the same save as that Start. Existing metadata remains immutable in
    /// Event unions, and its future NoWrite bytes count against capacity.
    pub(crate) fn begin_with_uploaded(
        &mut self,
        scope: Scope,
        only_if_tracked: bool,
        uploaded: Option<Uploaded>,
    ) -> Result<Option<Attempt>, BeginError> {
        if uploaded.as_ref().is_some_and(|value| !value.valid()) {
            return Err(BeginError::Unavailable);
        }
        if !scope.valid() {
            return Err(BeginError::Unavailable);
        }
        let groups = self
            .generations(&scope.actor_id, &scope.key_sha256)
            .map_err(|()| BeginError::Unavailable)?;
        if groups.is_empty() && only_if_tracked {
            return Ok(None);
        }
        if groups
            .iter()
            .any(|(old, closed)| !*closed && *old != &scope)
        {
            return Err(BeginError::Unavailable);
        }
        let prior = if groups.is_empty() {
            Prior::Untracked
        } else if groups.iter().all(|(_, closed)| *closed) {
            Prior::KnownUnsent
        } else {
            Prior::PossiblySent
        };
        let prior_possible = prior == Prior::PossiblySent;
        let event = Event {
            scope,
            generation: super::random_uuid(),
            not_written: false,
            uploaded,
        };
        self.reserve_start_capacity(&event)
            .map_err(|()| BeginError::Capacity(prior))?;
        self.records
            .entry(index(&event.scope.actor_id, &event.scope.key_sha256))
            .or_default()
            .push(event.clone());
        Ok(Some(Attempt(event, prior_possible)))
    }
    /// Recover only an exact uploaded wire identity for an already-tracked
    /// key. This does not establish acceptance or authorize a protected send.
    /// Legacy tracked file operations without metadata, conflicting snapshots,
    /// changed origin/files and historical scope mixtures remain unavailable.
    #[cfg(test)]
    pub(crate) fn uploaded_for(
        &self,
        actor: &str,
        origin: &str,
        key: &str,
        fingerprints: &[String],
    ) -> Result<Option<Vec<String>>, ()> {
        self.uploaded_retry_for(actor, origin, key, fingerprints)
            .map(|value| value.map(|(ids, _)| ids))
    }

    pub(crate) fn uploaded_retry_for(
        &self,
        actor: &str,
        origin: &str,
        key: &str,
        fingerprints: &[String],
    ) -> Result<Option<(Vec<String>, Scope)>, ()> {
        let key_digest = digest(key.as_bytes());
        let groups = self.generations(actor, &key_digest)?;
        if groups.is_empty() {
            return Ok(None);
        }
        let events = self.records.get(&index(actor, &key_digest)).ok_or(())?;
        let mut snapshots = events.iter().filter_map(|event| {
            event
                .uploaded
                .as_ref()
                .map(|uploaded| (&event.scope, uploaded))
        });
        let Some((scope, uploaded)) = snapshots.next() else {
            return if fingerprints.is_empty() {
                Ok(None)
            } else {
                Err(())
            };
        };
        if scope.origin_sha256 != digest(origin.as_bytes())
            || fingerprints != uploaded.fingerprints.as_slice()
            || snapshots.any(|pair| pair != (scope, uploaded))
            || groups.iter().any(|(other, _)| *other != scope)
        {
            return Err(());
        }
        Ok(Some((uploaded.file_ids.clone(), scope.clone())))
    }

    /// The exact immutable Start must still be open in the current file.
    /// This is passive uncertainty evidence, never dispatch/receipt authority.
    pub(super) fn pending_start(&self, attempt: &Attempt) -> bool {
        let expected = &attempt.0;
        if expected.not_written {
            return false;
        }
        let Ok(groups) = self.generations(&expected.scope.actor_id, &expected.scope.key_sha256)
        else {
            return false;
        };
        if groups
            .iter()
            .any(|(scope, closed)| !closed && *scope != &expected.scope)
        {
            return false;
        }
        let Some(events) = self
            .records
            .get(&index(&expected.scope.actor_id, &expected.scope.key_sha256))
        else {
            return false;
        };
        let mut same = events
            .iter()
            .filter(|event| event.generation == expected.generation)
            .peekable();
        same.peek().is_some() && same.all(|event| event == expected)
    }

    /// Append only the exact owner's positively established prewrite outcome.
    pub(crate) fn not_written(&mut self, attempt: &Attempt) -> Result<(), ()> {
        self.generations(&attempt.0.scope.actor_id, &attempt.0.scope.key_sha256)?;
        let events = self
            .records
            .get_mut(&index(
                &attempt.0.scope.actor_id,
                &attempt.0.scope.key_sha256,
            ))
            .ok_or(())?;
        if !events.contains(&attempt.0) {
            return Err(());
        }
        let mut terminal = attempt.0.clone();
        terminal.not_written = true;
        if !events.contains(&terminal) {
            events.push(terminal);
        }
        Ok(())
    }
    /// Keep immutable observations and conflicts through new-Core fast/full
    /// merges, including legacy omissions. This is not a direct-rewrite fence.
    pub(super) fn merged(sources: [Option<&Self>; 3]) -> Option<Self> {
        let first = sources.into_iter().flatten().next()?;
        if sources.into_iter().flatten().all(|source| source == first) {
            return Some(first.clone());
        }
        let mut result = Self::default();
        for source in sources.into_iter().flatten() {
            for (key, events) in &source.records {
                let target = result.records.entry(key.clone()).or_default();
                let mut seen: BTreeSet<_> = target.iter().cloned().collect();
                target.extend(
                    events
                        .iter()
                        .filter(|event| seen.insert((**event).clone()))
                        .cloned(),
                );
            }
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::{Store, StoreHandle};
    use serde_json::json;
    const KEY: &str = "probe-send-v1-private-fixture-key";
    fn scope(actor: &str, origin: &str, text: &str) -> Scope {
        Scope::for_send(
            actor,
            origin,
            KEY,
            &json!({"to":"alice","text":text,"mode":"wait"}),
        )
        .unwrap()
    }
    #[test]
    fn durable_generated_history_survives_reopen_and_stale_omission_without_raw_payload() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("store.json");
        let first = StoreHandle::open(path.clone(), "fixture");
        let stale = StoreHandle::open(path.clone(), "fixture");
        first
            .update_current(|store| {
                store
                    .ordinary_fallback_history
                    .get_or_insert_with(History::default)
                    .begin(
                        scope("actor", "https://one.invalid", "private fixture text"),
                        false,
                    )
                    .unwrap();
            })
            .unwrap();
        stale
            .update(|store| {
                store.auto_activate = Some(false);
                store.ordinary_fallback_history = None;
            })
            .unwrap();
        let fresh = StoreHandle::open(path.clone(), "fixture");
        fresh.read(|store| {
            let history = store.ordinary_fallback_history.as_ref().unwrap();
            assert_eq!(history.prior("actor", KEY), Ok(Prior::PossiblySent));
            assert_eq!(history.prior("other", KEY), Ok(Prior::Untracked));
        });
        let bytes = std::fs::read_to_string(path).unwrap();
        assert!(
            !bytes.contains(KEY)
                && !bytes.contains("private fixture text")
                && !bytes.contains("https://one.invalid")
        );
        let legacy: Store = serde_json::from_str("{}").unwrap();
        assert!(!serde_json::to_value(legacy)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("ordinaryFallbackHistory"));
    }
    #[test]
    fn each_live_attempt_owns_its_no_write_generation_across_actual_handles() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("store.json");
        let first = StoreHandle::open(path.clone(), "fixture");
        let second = StoreHandle::open(path.clone(), "fixture");
        let a = first
            .update_current(|store| {
                store
                    .ordinary_fallback_history
                    .get_or_insert_with(History::default)
                    .begin(scope("actor", "https://one.invalid", "body"), false)
                    .unwrap()
                    .unwrap()
            })
            .unwrap();
        let b = second
            .update_current(|store| {
                store
                    .ordinary_fallback_history
                    .as_mut()
                    .unwrap()
                    .begin(scope("actor", "https://one.invalid", "body"), true)
                    .unwrap()
                    .unwrap()
            })
            .unwrap();
        first
            .update_current(|store| {
                store
                    .ordinary_fallback_history
                    .as_mut()
                    .unwrap()
                    .not_written(&a)
                    .unwrap()
            })
            .unwrap();
        assert_eq!(
            StoreHandle::open(path.clone(), "fixture").read(|store| store
                .ordinary_fallback_history
                .as_ref()
                .unwrap()
                .prior("actor", KEY)),
            Ok(Prior::PossiblySent)
        );
        second
            .update_current(|store| {
                store
                    .ordinary_fallback_history
                    .as_mut()
                    .unwrap()
                    .not_written(&b)
                    .unwrap()
            })
            .unwrap();
        assert_eq!(
            StoreHandle::open(path, "fixture").read(|store| store
                .ordinary_fallback_history
                .as_ref()
                .unwrap()
                .prior("actor", KEY)),
            Ok(Prior::KnownUnsent)
        );
    }
    #[test]
    fn history_unions_fast_full_branches_and_never_elects_a_conflicting_generation() {
        let mut base = Store::default();
        let a = base
            .ordinary_fallback_history
            .get_or_insert_with(History::default)
            .begin(scope("actor", "https://one.invalid", "body"), false)
            .unwrap()
            .unwrap();
        for full in [false, true] {
            for reverse in [false, true] {
                let mut omission = base.clone();
                if full {
                    omission.ordinary_fallback_history = None;
                    omission.auto_activate = Some(false);
                } else {
                    assert!(omission == base, "real fast-clone control");
                }
                let mut completion = base.clone();
                completion
                    .ordinary_fallback_history
                    .as_mut()
                    .unwrap()
                    .not_written(&a)
                    .unwrap();
                let merged = if reverse {
                    Store::merged(&base, &completion, &omission)
                } else {
                    Store::merged(&base, &omission, &completion)
                };
                assert_eq!(
                    merged
                        .ordinary_fallback_history
                        .as_ref()
                        .unwrap()
                        .prior("actor", KEY),
                    Ok(Prior::KnownUnsent)
                );
            }
        }
        let mut conflicting = base.clone();
        conflicting
            .ordinary_fallback_history
            .as_mut()
            .unwrap()
            .records
            .values_mut()
            .next()
            .unwrap()[0]
            .scope
            .origin_sha256 = digest(b"different");
        assert!(Store::merged(&base, &conflicting, &base)
            .ordinary_fallback_history
            .as_ref()
            .unwrap()
            .prior("actor", KEY)
            .is_err());
    }
    #[test]
    fn open_scope_cannot_be_retargeted_and_foreign_terminal_cannot_close_it() {
        let mut history = History::default();
        history
            .begin(scope("actor", "https://one.invalid", "body"), false)
            .unwrap();
        assert!(history
            .begin(scope("actor", "https://two.invalid", "body"), true)
            .is_err());
        assert!(history
            .begin(scope("actor", "https://one.invalid", "different"), true)
            .is_err());
        let foreign = history
            .begin(scope("other", "https://one.invalid", "body"), false)
            .unwrap()
            .unwrap();
        history.not_written(&foreign).unwrap();
        assert_eq!(history.prior("actor", KEY), Ok(Prior::PossiblySent));
        assert_eq!(history.prior("other", KEY), Ok(Prior::KnownUnsent));
        assert!(history
            .begin(
                Scope::for_send(
                    "new",
                    "https://one.invalid",
                    "probe-send-v1-fresh",
                    &json!({})
                )
                .unwrap(),
                true
            )
            .unwrap()
            .is_none());
    }
    #[test]
    fn failed_marker_write_leaves_no_durable_record_or_send_permission() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("store.json");
        let writer = StoreHandle::open(path.clone(), "fixture");
        writer.update_current(|_| ()).unwrap();
        writer.fail_writes(true);
        assert!(writer
            .update_current(|store| store
                .ordinary_fallback_history
                .get_or_insert_with(History::default)
                .begin(scope("actor", "https://one.invalid", "body"), false))
            .is_err());
        assert!(StoreHandle::open(path, "fixture")
            .read(|store| store.ordinary_fallback_history.is_none()));
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use serde_json::json;
    fn scope(actor: &str) -> Scope {
        Scope::for_send(
            actor,
            "https://history.invalid",
            "capacity-fixture-key",
            &json!({"text":"fixture"}),
        )
        .unwrap()
    }
    #[test]
    fn history_start_capacity_preserves_all_evidence_and_allows_exact_terminal() {
        let mut history = History::default();
        let current = scope("capacity-fixture-actor");
        let first = history.begin(current.clone(), false).unwrap().unwrap();
        let key = index(&first.0.scope.actor_id, &first.0.scope.key_sha256);
        let start = first.0.clone();
        // Seed valid independent generations directly, avoiding quadratic
        // fixture setup. The measured refusal uses the real production API.
        for n in 1..4095 {
            let mut event = start.clone();
            event.generation = format!("fixture-generation-{n}");
            history.records.get_mut(&key).unwrap().push(event);
        }
        let last = history.begin(current.clone(), true).unwrap().unwrap();
        assert!(
            last.prior_possible(),
            "the real 4096th Start preserves older unknown generations"
        );
        let baseline = history.clone();
        assert!(history.begin(current, true).is_err());
        assert!(
            history == baseline,
            "capacity never evicts or overwrites evidence"
        );
        history.not_written(&first).unwrap();
        history.not_written(&last).unwrap();
        assert_eq!(
            history.prior("capacity-fixture-actor", "capacity-fixture-key"),
            Ok(Prior::PossiblySent)
        );
        assert_eq!(history.records.get(&key).unwrap().len(), 4098);
        assert!(encoded_len_bounded(&history).is_ok());
        let closed = history.clone();
        assert!(history
            .begin(scope("another-fixture-actor"), false)
            .is_err());
        assert!(
            history == closed,
            "a new key cannot escape the global Start budget"
        );
    }
    #[test]
    fn capacity_refusal_keeps_fresh_tracked_and_unknown_key_states_distinct() {
        let mut history = History::default();
        let current = scope("capacity-fixture-actor");
        let first = history.begin(current.clone(), false).unwrap().unwrap();
        let key = index(&current.actor_id, &current.key_sha256);
        for n in 1..MAX_HISTORY_STARTS {
            let mut event = first.0.clone();
            event.generation = format!("typed-capacity-generation-{n}");
            history.records.get_mut(&key).unwrap().push(event);
        }
        let baseline = history.clone();
        assert!(matches!(
            history.begin(scope("fresh-actor"), false),
            Err(BeginError::Capacity(Prior::Untracked))
        ));
        for tracked in [false, true] {
            assert!(matches!(
                history.begin(current.clone(), tracked),
                Err(BeginError::Capacity(Prior::PossiblySent))
            ));
        }
        assert!(
            matches!(history.begin(scope("caller-untracked"), true), Ok(None)),
            "untracked caller keys do not acquire generated history at capacity"
        );
        let mut conflicting = current.clone();
        conflicting.operation_sha256 = digest(b"different frozen operation");
        assert!(
            matches!(
                history.begin(conflicting, true),
                Err(BeginError::Unavailable)
            ),
            "scope conflict is not relabeled as capacity or definite no-send"
        );
        assert!(
            history == baseline,
            "all refusal decisions preserve exact evidence"
        );

        let mut unknown = baseline.clone();
        unknown.records.get_mut(&key).unwrap()[0]
            .scope
            .origin_sha256 = "invalid".into();
        let unknown_baseline = unknown.clone();
        assert!(matches!(
            unknown.begin(current.clone(), false),
            Err(BeginError::Unavailable)
        ));
        assert!(
            unknown == unknown_baseline,
            "invalid tracked evidence stays unknown"
        );

        let starts = history.records.get(&key).unwrap().clone();
        // Prepare valid closed legacy observations in linear time; exact
        // terminal admission is exercised by the existing capacity controls.
        for mut terminal in starts {
            terminal.not_written = true;
            history.records.get_mut(&key).unwrap().push(terminal);
        }
        let closed = history.clone();
        assert_eq!(
            history.prior("capacity-fixture-actor", "capacity-fixture-key"),
            Ok(Prior::KnownUnsent)
        );
        assert!(matches!(
            history.begin(current, true),
            Err(BeginError::Capacity(Prior::KnownUnsent))
        ));
        assert!(
            history == closed,
            "even closed tracked keys are not fresh untracked keys"
        );
        assert!(
            History::default()
                .begin(scope("healthy-actor"), false)
                .unwrap()
                .is_some(),
            "below-capacity fresh admission still appends a real Start"
        );
    }

    #[test]
    fn history_byte_capacity_reserves_terminal_without_inventing_eviction() {
        let actor = "x".repeat(1024 * 1024);
        let mut history = History::default();
        let current = scope(&actor);
        let first = history.begin(current.clone(), false).unwrap().unwrap();
        let baseline = history.clone();
        assert!(
            history.begin(current, true).is_err(),
            "one large scope consumes byte headroom before the Start count limit"
        );
        assert!(history == baseline);
        history.not_written(&first).unwrap();
        assert_eq!(
            history.prior(&actor, "capacity-fixture-key"),
            Ok(Prior::KnownUnsent)
        );
        assert!(
            encoded_len_bounded(&history).is_ok(),
            "reserved exact terminal still fits the real byte budget"
        );
    }
    #[test]
    fn oversized_history_scope_is_refused_before_any_record_is_added() {
        let mut history = History::default();
        let baseline = history.clone();
        let actor = "x".repeat(4 * 1024 * 1024);
        assert!(history.begin(scope(&actor), false).is_err());
        assert!(history == baseline);
    }
    #[test]
    fn oversized_legacy_history_retains_exact_terminal_without_admitting_growth() {
        let actor = "x".repeat(4 * 1024 * 1024);
        let legacy = Event {
            scope: scope(&actor),
            generation: "legacy-capacity-fixture".into(),
            not_written: false,
            uploaded: None,
        };
        let key = index(&legacy.scope.actor_id, &legacy.scope.key_sha256);
        let mut history = History {
            records: BTreeMap::from([(key.clone(), vec![legacy.clone()])]),
        };
        assert!(
            encoded_len_bounded(&history).is_err(),
            "fixture really exceeds the new byte budget"
        );
        let baseline = history.clone();
        assert!(history.begin(scope(&actor), true).is_err());
        assert!(
            history == baseline,
            "legacy evidence is never silently evicted"
        );
        history.not_written(&Attempt(legacy, false)).unwrap();
        assert_eq!(
            history.prior(&actor, "capacity-fixture-key"),
            Ok(Prior::KnownUnsent)
        );
        assert_eq!(history.records.get(&key).unwrap().len(), 2);
        assert!(
            encoded_len_bounded(&history).is_err(),
            "terminal completion does not claim legacy shrinkage"
        );
    }
}

#[cfg(test)]
mod uploaded_retry_tests {
    use super::*;
    use crate::relay::store::StoreHandle;
    use serde_json::json;
    const KEY: &str = "probe-send-v1-uploaded-wire-fixture";
    const ORIGIN: &str = "http://127.0.0.1:9";
    fn frozen(ids: &[&str]) -> Scope {
        Scope::for_send(
            "actor",
            ORIGIN,
            KEY,
            &json!({"to":"alice","text":"private upload text","attachments":ids}),
        )
        .unwrap()
    }
    fn uploaded() -> Uploaded {
        Uploaded {
            fingerprints: vec![
                digest(b"first bytes and metadata"),
                digest(b"second bytes and metadata"),
            ],
            file_ids: vec!["file-original-first".into(), "file-original-second".into()],
        }
    }
    #[test]
    fn n42_upload_identity_survives_stale_omission_and_preserves_unknown_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        let first = StoreHandle::open(path.clone(), "fixture");
        let stale = StoreHandle::open(path.clone(), "fixture");
        let data = uploaded();
        let scope = frozen(&["file-original-first", "file-original-second"]);
        first
            .update_current(|s| {
                s.ordinary_fallback_history
                    .get_or_insert_with(History::default)
                    .begin_with_uploaded(scope.clone(), false, Some(data.clone()))
                    .unwrap()
            })
            .unwrap();
        stale
            .update(|s| {
                s.auto_activate = Some(false);
                s.ordinary_fallback_history = None;
            })
            .unwrap();
        let reopened = StoreHandle::open(path.clone(), "fixture");
        let history = reopened.read(|s| s.ordinary_fallback_history.clone().unwrap());
        assert_eq!(
            history.uploaded_for("actor", ORIGIN, KEY, &data.fingerprints),
            Ok(Some(data.file_ids.clone()))
        );
        assert_eq!(history.prior("actor", KEY), Ok(Prior::PossiblySent));
        let mut retry = history.clone();
        let attempt = retry.begin(scope.clone(), true).unwrap().unwrap();
        retry.not_written(&attempt).unwrap();
        assert_eq!(
            retry.prior("actor", KEY),
            Ok(Prior::PossiblySent),
            "later NoWrite never clears old possible acceptance"
        );
        assert_eq!(
            retry.uploaded_for("actor", ORIGIN, KEY, &data.fingerprints),
            Ok(Some(data.file_ids.clone()))
        );
        let mut legacy = History::default();
        legacy.begin(scope, true).unwrap();
        assert_eq!(legacy.prior("actor", KEY), Ok(Prior::Untracked));
        let bytes = std::fs::read_to_string(path).unwrap();
        assert!(
            !bytes.contains(KEY)
                && !bytes.contains(ORIGIN)
                && !bytes.contains("private upload text")
        );
    }
    #[test]
    fn n42_upload_identity_refuses_changed_legacy_conflicting_and_overlarge_metadata() {
        let data = uploaded();
        let scope = frozen(&["file-original-first", "file-original-second"]);
        let mut history = History::default();
        history
            .begin_with_uploaded(scope.clone(), false, Some(data.clone()))
            .unwrap();
        let before = history.clone();
        for changed in [
            vec![data.fingerprints[1].clone(), data.fingerprints[0].clone()],
            vec![digest(b"changed bytes"), data.fingerprints[1].clone()],
            Vec::new(),
        ] {
            assert!(history
                .uploaded_for("actor", ORIGIN, KEY, &changed)
                .is_err());
        }
        assert!(history
            .uploaded_for("actor", "https://other.invalid", KEY, &data.fingerprints)
            .is_err());
        assert_eq!(
            history.uploaded_for("other", ORIGIN, KEY, &data.fingerprints),
            Ok(None),
            "foreign actor is untracked, not borrowed authority"
        );
        assert_eq!(
            history.uploaded_for("actor", ORIGIN, "new-key", &data.fingerprints),
            Ok(None)
        );
        let mut legacy = History::default();
        legacy.begin(scope.clone(), false).unwrap();
        assert!(legacy
            .uploaded_for("actor", ORIGIN, KEY, &data.fingerprints)
            .is_err());
        assert_eq!(
            legacy.uploaded_for("actor", ORIGIN, KEY, &[]),
            Ok(None),
            "no-file legacy retry remains available"
        );
        let mut other = History::default();
        let mut changed = data.clone();
        changed.file_ids[0] = "different-upload".into();
        other
            .begin_with_uploaded(scope.clone(), false, Some(changed))
            .unwrap();
        let merged = History::merged([Some(&history), Some(&other), Some(&legacy)]).unwrap();
        assert!(
            merged
                .uploaded_for("actor", ORIGIN, KEY, &data.fingerprints)
                .is_err(),
            "immutable conflict is retained, never last-writer-wins"
        );
        let mut invalid = data.clone();
        invalid.file_ids[0] = "x".repeat(1025);
        assert!(matches!(
            history.begin_with_uploaded(scope, true, Some(invalid)),
            Err(BeginError::Unavailable)
        ));
        assert!(history == before, "refusals retain entire evidence");
        let encoded = encoded_len_bounded(&history).unwrap();
        let mut no_metadata = history.clone();
        for events in no_metadata.records.values_mut() {
            for e in events {
                e.uploaded = None;
            }
        }
        assert!(
            encoded > encoded_len_bounded(&no_metadata).unwrap(),
            "actual upload metadata counts toward bounded serialization"
        );
    }
}

#[cfg(test)]
mod uploaded_capacity_tests {
    use super::*;
    #[test]
    fn n43_uploaded_metadata_hits_real_encoded_cap_without_evicting_closed_history() {
        let actor = "uploaded-capacity-actor";
        let key = "probe-send-v1-upload-capacity";
        let scope = Scope::for_send(
            actor,
            "https://fixture.invalid",
            key,
            &serde_json::json!({"attachments":["original"]}),
        )
        .unwrap();
        let uploaded = Uploaded {
            fingerprints: vec![
                digest(b"file bytes and metadata");
                crate::relay::files::MAX_SEND_FILES
            ],
            file_ids: vec!["f".repeat(1024); crate::relay::files::MAX_SEND_FILES],
        };
        let mut start = Event {
            scope: scope.clone(),
            generation: "00000000".into(),
            not_written: false,
            uploaded: Some(uploaded.clone()),
        };
        let mut terminal = start.clone();
        terminal.not_written = true;
        let index = index(actor, &scope.key_sha256);
        let mut history = History {
            records: BTreeMap::from([(index.clone(), Vec::new())]),
        };
        let overhead = encoded_len_bounded(&history).unwrap();
        let pair_bytes =
            encoded_len_bounded(&start).unwrap() + encoded_len_bounded(&terminal).unwrap() + 2;
        let pairs = (MAX_HISTORY_BYTES - overhead) / pair_bytes;
        for n in 0..pairs {
            start.generation = format!("{n:08}");
            terminal.generation = start.generation.clone();
            history
                .records
                .get_mut(&index)
                .unwrap()
                .extend([start.clone(), terminal.clone()]);
        }
        let baseline = history.clone();
        assert!(
            encoded_len_bounded(&history).is_ok(),
            "actual retained image is within encoded cap"
        );
        assert!(
            pairs > 0 && pairs < MAX_HISTORY_STARTS,
            "byte cap, not Start-count cap"
        );
        assert_eq!(history.prior(actor, key), Ok(Prior::KnownUnsent));
        assert!(
            matches!(
                history.begin_with_uploaded(scope, true, Some(uploaded)),
                Err(BeginError::Capacity(Prior::KnownUnsent))
            ),
            "real metadata plus future NoWrite reservation crosses encoded cap"
        );
        assert!(
            history == baseline,
            "closed immutable observations and upload identities are never evicted to admit growth"
        );
    }
}

#[cfg(test)]
mod exact_terminal_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decoded_no_write_requires_the_whole_immutable_upload_snapshot() {
        const KEY: &str = "exact-terminal-fixture";
        let scope = Scope::for_send(
            "actor",
            "https://history.invalid",
            KEY,
            &json!({"to":"alice","text":"same wire request","attachments":["file-A"]}),
        )
        .unwrap();
        let uploaded = Uploaded {
            fingerprints: vec![digest(b"original bytes and metadata")],
            file_ids: vec!["file-A".into()],
        };
        // Exercise decoded observations, including legacy pairs and both event
        // orders; validation must not elect a matching subset of a generation.
        for legacy in [false, true] {
            let mut history = History::default();
            let attempt = history
                .begin_with_uploaded(scope.clone(), false, (!legacy).then_some(uploaded.clone()))
                .unwrap()
                .unwrap();
            history.not_written(&attempt).unwrap();
            let baseline = serde_json::to_value(&history).unwrap();
            for mutation in 0..5 {
                let mut wire = baseline.clone();
                let records = wire["records"]
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .next()
                    .unwrap()
                    .as_array_mut()
                    .unwrap();
                match mutation {
                    0 => {}
                    1 => {
                        records[1]["uploaded"] = json!({
                        "fingerprints":uploaded.fingerprints,"fileIds":["file-B"]});
                    }
                    2 => {
                        records[1]["uploaded"] = json!({
                        "fingerprints":[digest(b"different bytes")],"fileIds":uploaded.file_ids});
                    }
                    3 => {
                        if legacy {
                            records[1]["uploaded"] = serde_json::to_value(&uploaded).unwrap();
                        } else {
                            records[1].as_object_mut().unwrap().remove("uploaded");
                        }
                    }
                    4 => {
                        let mut conflicting_start = records[0].clone();
                        conflicting_start["uploaded"] = json!({
                            "fingerprints":uploaded.fingerprints,"fileIds":["file-B"]});
                        records.push(conflicting_start);
                    }
                    _ => unreachable!(),
                }
                for reverse in [false, true] {
                    let mut ordered = wire.clone();
                    if reverse {
                        ordered["records"]
                            .as_object_mut()
                            .unwrap()
                            .values_mut()
                            .next()
                            .unwrap()
                            .as_array_mut()
                            .unwrap()
                            .reverse();
                    }
                    let mut decoded: History = serde_json::from_value(ordered).unwrap();
                    let before = decoded.clone();
                    if mutation == 0 {
                        assert_eq!(decoded.prior("actor", KEY), Ok(Prior::KnownUnsent));
                        decoded.not_written(&attempt).unwrap();
                        assert!(decoded == before, "an exact terminal remains idempotent");
                    } else {
                        assert!(decoded.prior("actor", KEY).is_err());
                        assert!(decoded.not_written(&attempt).is_err());
                        assert!(matches!(
                            decoded.begin(scope.clone(), true),
                            Err(BeginError::Unavailable)
                        ));
                        assert!(
                            decoded == before,
                            "conflicting observations remain unknown and unchanged"
                        );
                    }
                }
            }
        }
    }
}
