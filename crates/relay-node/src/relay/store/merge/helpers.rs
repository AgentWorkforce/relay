//! Field-level and collection-level merge helpers for `Store::merged`.

use super::*;

pub(super) struct MergedJournals {
    pub ingress_records: Option<ingress_records::IngressRecords>,
    pub owner_input_intents: Option<Vec<crate::relay::owner_input::Intent>>,
    pub retired_owner_inputs: Option<BTreeSet<String>>,
    pub native_reads: Option<Vec<crate::relay::native_consumption::NativeRead>>,
    pub retired_native_reads: Option<BTreeSet<String>>,
    pub retired_codex_threads: BTreeMap<String, i64>,
}

/// An empty refusal journal can only be a legacy omission: normal bounded
/// eviction leaves a nonempty suffix. Pending settlements use Option so an
/// explicit empty journal can confirm completion. The activation journal
/// follows the same rule.
pub(super) fn preserves_journals(base: &Store, side: &Store) -> bool {
    (base.refused_delivery_ids.is_empty() || !side.refused_delivery_ids.is_empty())
        && (base.pending_refusal_settlements.is_none()
            || side.pending_refusal_settlements.is_some())
        && (base.pending_native_settlements.is_none() || side.pending_native_settlements.is_some())
        && (base.native_reads.is_none() || side.native_reads.is_some())
        && (base.owner_input_intents.is_none() || side.owner_input_intents.is_some())
        && (base.retired_owner_inputs.is_none() || side.retired_owner_inputs.is_some())
        && (base.retired_native_reads.is_none() || side.retired_native_reads.is_some())
        && (base.auto_activation_failures.is_none() || side.auto_activation_failures.is_some())
}

fn merge_retired_owner_inputs(
    base: &Store,
    ours: &Store,
    theirs: &Store,
) -> Option<BTreeSet<String>> {
    let mut keys: Option<BTreeSet<String>> = if [base, ours, theirs]
        .iter()
        .all(|s| s.retired_owner_inputs.is_none())
    {
        None
    } else {
        Some(
            [base, ours, theirs]
                .into_iter()
                .flat_map(|s| s.retired_owner_inputs.iter().flatten().cloned())
                .collect(),
        )
    };
    if let Some(keys) = keys.as_mut() {
        crate::relay::owner_input::preserve_legacy_alias_retirements(keys, base, [ours, theirs]);
    }
    keys
}

fn merge_owner_input_intents(
    base: &Store,
    ours: &Store,
    theirs: &Store,
    retired_owner_inputs: Option<&BTreeSet<String>>,
) -> Option<Vec<crate::relay::owner_input::Intent>> {
    if [base, ours, theirs]
        .iter()
        .all(|s| s.owner_input_intents.is_none())
    {
        return None;
    }
    let mut pending: Vec<crate::relay::owner_input::Intent> = Vec::new();
    for intent in [base, ours, theirs]
        .into_iter()
        .flat_map(|s| s.owner_input_intents.iter().flatten())
    {
        if intent.settled(retired_owner_inputs) {
            continue;
        }
        if let Some(prior) = pending
            .iter_mut()
            .find(|prior| prior.same_selection(intent))
        {
            prior.terminal = prior.terminal.max(intent.terminal);
        } else {
            pending.push(intent.clone());
        }
    }
    Some(pending)
}

fn merge_retired_native_reads(
    base: &Store,
    ours: &Store,
    theirs: &Store,
) -> Option<BTreeSet<String>> {
    if [base, ours, theirs]
        .iter()
        .all(|s| s.retired_native_reads.is_none())
    {
        return None;
    }
    Some(
        [base, ours, theirs]
            .into_iter()
            .flat_map(|s| s.retired_native_reads.iter().flatten().cloned())
            .collect(),
    )
}

pub(super) fn merge_journals(base: &Store, ours: &Store, theirs: &Store) -> MergedJournals {
    let ingress_records = ingress_records::IngressRecords::merged([
        base.ingress_records.as_ref(),
        ours.ingress_records.as_ref(),
        theirs.ingress_records.as_ref(),
    ]);
    let retired_owner_inputs = merge_retired_owner_inputs(base, ours, theirs);
    let owner_input_intents =
        merge_owner_input_intents(base, ours, theirs, retired_owner_inputs.as_ref());
    let retired_native_reads = merge_retired_native_reads(base, ours, theirs);
    let native_reads = crate::relay::native_consumption::merge_reads(
        [
            base.native_reads.as_deref(),
            ours.native_reads.as_deref(),
            theirs.native_reads.as_deref(),
        ],
        retired_native_reads.as_ref(),
    );
    let retired_codex_threads = Store::merged_retired_threads([base, ours, theirs]);
    MergedJournals {
        ingress_records,
        owner_input_intents,
        retired_owner_inputs,
        native_reads,
        retired_native_reads,
        retired_codex_threads,
    }
}

pub(super) fn apply_fast_path(
    chosen: &Store,
    other: &Store,
    base: &Store,
    ours: &Store,
    theirs: &Store,
    journals: MergedJournals,
) -> Store {
    let mut result = chosen.clone();
    result.ingress_records = journals.ingress_records;
    result.owner_input_intents = journals.owner_input_intents;
    result.retired_owner_inputs = journals.retired_owner_inputs;
    result.native_reads = journals.native_reads;
    result.retired_native_reads = journals.retired_native_reads;
    result.retired_codex_threads = journals.retired_codex_threads;
    result.archived_session_keys = Store::merged_archive_keys(ours, theirs);
    result.spawn_recent_folders = spawn::merge_recent_folders(base, ours, theirs);
    preserve_spawn_origins(&mut result, &[other, base]);
    super::super::integration::preserve_filters(&mut result, &[other, base]);
    result.retire_unregistered_refusals(&[base, ours, theirs]);
    result.retire_displaced_native_reads(ours, &[base, ours, theirs]);
    result.preserve_owner_input_generations(&[base, ours, theirs]);
    result.retire_displaced_owner_inputs(&[base, ours, theirs]);
    result.enforce_retired_threads();
    result
}

pub(super) fn merge_desktop_sync_source_id(
    base: &Option<String>,
    ours: &Option<String>,
    theirs: &Option<String>,
) -> Option<String> {
    if base.is_none() {
        theirs.clone().or_else(|| ours.clone())
    } else {
        pick(base, ours, theirs)
    }
}

pub(super) fn merge_desktop_identity_clears(
    base: Option<&Vec<DesktopIdentityClear>>,
    ours: Option<&Vec<DesktopIdentityClear>>,
    theirs: Option<&Vec<DesktopIdentityClear>>,
) -> Option<Vec<DesktopIdentityClear>> {
    let normalized = |list: Option<&Vec<DesktopIdentityClear>>| {
        list.into_iter()
            .flatten()
            .map(DesktopIdentityClear::normalized)
            .collect::<Vec<_>>()
    };
    non_empty(merge_keyed(
        &normalized(base),
        &normalized(ours),
        &normalized(theirs),
        |clear| clear.request_id.clone(),
    ))
}

pub(super) fn merge_archived_sessions(
    base: &Store,
    ours: &Store,
    theirs: &Store,
) -> Option<Vec<ArchivedSession>> {
    let mut merged = merge_keyed(
        base.archived_sessions.as_deref().unwrap_or_default(),
        ours.archived_sessions.as_deref().unwrap_or_default(),
        theirs.archived_sessions.as_deref().unwrap_or_default(),
        |a| (a.name.clone(), a.archived_at.clone()),
    );
    merged.sort_by(|a, b| b.archived_at.cmp(&a.archived_at));
    merged.truncate(ARCHIVED_SESSIONS_KEPT);
    non_empty(merged)
}

pub(super) fn merge_test_senders(
    base: Option<&BTreeMap<String, crate::relay::store::TestSender>>,
    ours: Option<&BTreeMap<String, crate::relay::store::TestSender>>,
    theirs: Option<&BTreeMap<String, crate::relay::store::TestSender>>,
) -> Option<BTreeMap<String, crate::relay::store::TestSender>> {
    let empty = BTreeMap::new();
    let merged = merge_maps(
        base.unwrap_or(&empty),
        ours.unwrap_or(&empty),
        theirs.unwrap_or(&empty),
    );
    (!merged.is_empty()).then_some(merged)
}

pub(super) fn merge_refused_delivery_ids(
    base: &Store,
    ours: &Store,
    theirs: &Store,
) -> Vec<String> {
    let ours_list = if ours.refused_delivery_ids.is_empty() {
        &base.refused_delivery_ids
    } else {
        &ours.refused_delivery_ids
    };
    let theirs_list = if theirs.refused_delivery_ids.is_empty() {
        &base.refused_delivery_ids
    } else {
        &theirs.refused_delivery_ids
    };
    merge_keyed(&base.refused_delivery_ids, ours_list, theirs_list, |id| {
        id.clone()
    })
}

pub(super) fn merge_pending_refusal_settlements(
    base: &Store,
    ours: &Store,
    theirs: &Store,
) -> Option<Vec<PendingRefusal>> {
    if base.pending_refusal_settlements.is_none()
        && ours.pending_refusal_settlements.is_none()
        && theirs.pending_refusal_settlements.is_none()
    {
        return None;
    }
    Some(merge_keyed(
        base.pending_refusal_settlements
            .as_deref()
            .unwrap_or_default(),
        ours.pending_refusal_settlements
            .as_deref()
            .or(base.pending_refusal_settlements.as_deref())
            .unwrap_or_default(),
        theirs
            .pending_refusal_settlements
            .as_deref()
            .or(base.pending_refusal_settlements.as_deref())
            .unwrap_or_default(),
        |pending| pending.delivery_id.clone(),
    ))
}

pub(super) fn merge_pending_native_settlements(
    base: &Store,
    ours: &Store,
    theirs: &Store,
) -> Option<Vec<PendingNativeSettlement>> {
    if base.pending_native_settlements.is_none()
        && ours.pending_native_settlements.is_none()
        && theirs.pending_native_settlements.is_none()
    {
        return None;
    }
    Some(merge_keyed(
        base.pending_native_settlements
            .as_deref()
            .unwrap_or_default(),
        ours.pending_native_settlements
            .as_deref()
            .or(base.pending_native_settlements.as_deref())
            .unwrap_or_default(),
        theirs
            .pending_native_settlements
            .as_deref()
            .or(base.pending_native_settlements.as_deref())
            .unwrap_or_default(),
        |pending| {
            (
                pending.base_url.clone(),
                pending.recipient_id.clone(),
                pending.delivery_id.clone(),
            )
        },
    ))
}

/// Both sides' entries, once each: a default applied on either side stays
/// applied, so it is never applied twice.
pub(super) fn union(
    ours: &Option<Vec<String>>,
    theirs: &Option<Vec<String>>,
) -> Option<Vec<String>> {
    if ours.is_none() && theirs.is_none() {
        return None;
    }
    let mut all: Vec<String> = theirs.clone().unwrap_or_default();
    for entry in ours.iter().flatten() {
        if !all.contains(entry) {
            all.push(entry.clone());
        }
    }
    Some(all)
}

/// `ours` if this process changed it (a removal included), else `theirs`.
pub(super) fn pick<T: Clone + PartialEq>(base: &T, ours: &T, theirs: &T) -> T {
    if ours == base {
        theirs.clone()
    } else {
        ours.clone()
    }
}

/// A list merged entry by entry: `theirs`' order, then entries only `ours`
/// has. An entry removed on either side stays removed.
pub(super) fn merge_keyed<T: Clone + PartialEq, K: std::hash::Hash + Eq>(
    base: &[T],
    ours: &[T],
    theirs: &[T],
    key: impl Fn(&T) -> K,
) -> Vec<T> {
    let mut base_by_key: HashMap<K, &T> = HashMap::new();
    for entry in base {
        base_by_key.entry(key(entry)).or_insert(entry);
    }
    let mut ours_by_key: HashMap<K, &T> = HashMap::new();
    for entry in ours {
        ours_by_key.entry(key(entry)).or_insert(entry);
    }
    let mut seen: HashSet<K> = HashSet::new();
    let mut result = Vec::new();
    for entry in theirs {
        let k = key(entry);
        let base = base_by_key.get(&k).copied().cloned();
        let ours = ours_by_key.get(&k).copied().cloned();
        if !seen.insert(k) {
            continue;
        }
        if let Some(value) = pick(&base, &ours, &Some(entry.clone())) {
            result.push(value);
        }
    }
    for entry in ours {
        let k = key(entry);
        let base = base_by_key.get(&k).copied().cloned();
        if !seen.insert(k) {
            continue;
        }
        if let Some(value) = pick(&base, &Some(entry.clone()), &None) {
            result.push(value);
        }
    }
    result
}

pub(super) fn merge_maps<V: Clone + PartialEq>(
    base: &BTreeMap<String, V>,
    ours: &BTreeMap<String, V>,
    theirs: &BTreeMap<String, V>,
) -> BTreeMap<String, V> {
    let keys: HashSet<&String> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();
    keys.into_iter()
        .filter_map(|k| {
            pick(
                &base.get(k).cloned(),
                &ours.get(k).cloned(),
                &theirs.get(k).cloned(),
            )
            .map(|v| (k.clone(), v))
        })
        .collect()
}

pub(super) fn non_empty<T>(list: Vec<T>) -> Option<Vec<T>> {
    (!list.is_empty()).then_some(list)
}

/// An older writer may omit fields it does not understand. Spawn origin
/// cannot be cleared on the same registration: removal deletes the row,
/// and taking over updates the origin. Never transfer it to a replacement.
pub(super) fn preserve_spawn_origins(result: &mut Store, sources: &[&Store]) {
    for row in result
        .registrations
        .iter_mut()
        .filter(|r| r.spawn.is_none())
    {
        if let Some(old) = sources.iter().flat_map(|s| &s.registrations).find(|old| {
            old.spawn.is_some()
                && old.name == row.name
                && old.agent_id == row.agent_id
                && old.target == row.target
                && old.base_url == row.base_url
                && old.workspace_key == row.workspace_key
        }) {
            row.spawn = old.spawn.clone();
            // A writer that cannot recognize a spawn cannot determine its
            // presence either. Keep the spawn-aware writer's observation,
            // including a genuine missing mark, until lifecycle reconciles it.
            row.missing_since = old.missing_since.clone();
        }
    }
}
