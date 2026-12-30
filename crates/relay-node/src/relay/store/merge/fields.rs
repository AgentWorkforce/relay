//! The field-level primitives of the store's three-way merge: one value,
//! a keyed list, a map and a set-like list.

use std::collections::{BTreeMap, HashMap, HashSet};

/// `ours` if this process changed it (a removal included), else `theirs`.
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
