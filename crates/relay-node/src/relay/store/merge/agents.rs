//! Agent registration and token three-way merge.

use super::helpers::merge_keyed;
use super::*;

type Agent = (Registration, Option<Secret>);

fn agents_of(store: &Store) -> Vec<Agent> {
    store
        .registrations
        .iter()
        .map(|r| (r.clone(), store.tokens.get(&r.name).cloned()))
        .collect()
}

fn names_of(store: &Store) -> HashSet<String> {
    store.registrations.iter().map(|r| r.name.clone()).collect()
}

fn by_name(agents: &[Agent]) -> HashMap<&str, &Agent> {
    agents.iter().map(|a| (a.0.name.as_str(), a)).collect()
}

fn same_scope(a: &Registration, b: &Registration) -> bool {
    a.agent_id == b.agent_id && a.target == b.target && a.base_url == b.base_url
}

fn scope_retired(
    retired_owner_inputs: Option<&BTreeSet<String>>,
    origin: &str,
    recipient: &str,
    generation: Option<&str>,
) -> bool {
    retired_owner_inputs.is_some_and(|keys| {
        keys.contains(&crate::relay::owner_input::Intent::recipient_key(
            origin, recipient, generation,
        ))
    })
}

fn registration_retired(
    r: &Registration,
    base: &Registration,
    retired_owner_inputs: Option<&BTreeSet<String>>,
) -> bool {
    // Older clients can omit the generation on a metadata edit.
    // The baseline supplies it only for the same enrollment.
    let generation = r.owner_input_generation.as_deref().or_else(|| {
        (same_scope(r, base) && r.registered_at == base.registered_at)
            .then_some(base.owner_input_generation.as_deref())
            .flatten()
    });
    scope_retired(retired_owner_inputs, &r.base_url, &r.agent_id, generation)
}

fn alias_baseline_generation<'a>(
    r: &Registration,
    base: &'a Registration,
    alias: &AgentAlias,
) -> Option<&'a str> {
    if !same_scope(r, base) || r.registered_at != base.registered_at {
        return None;
    }
    base.alias
        .iter()
        .chain(base.retired())
        .find(|old| old.agent_id == alias.agent_id && old.registered_at == alias.registered_at)
        .and_then(|old| old.owner_input_generation.as_deref())
}

fn alias_scope_retired(
    r: &Registration,
    base: &Registration,
    retired_owner_inputs: Option<&BTreeSet<String>>,
) -> bool {
    r.alias.iter().chain(r.retired()).any(|alias| {
        let generation = alias
            .owner_input_generation
            .as_deref()
            .or_else(|| alias_baseline_generation(r, base, alias));
        scope_retired(
            retired_owner_inputs,
            &r.base_url,
            &alias.agent_id,
            generation,
        )
    })
}

fn resolve_agent_conflict(
    mut selected: Agent,
    base: &Agent,
    ours: &Agent,
    theirs: &Agent,
    retired_owner_inputs: Option<&BTreeSet<String>>,
) -> Agent {
    match (
        registration_retired(&ours.0, &base.0, retired_owner_inputs),
        registration_retired(&theirs.0, &base.0, retired_owner_inputs),
    ) {
        (true, false) => return theirs.clone(),
        (false, true) => return ours.clone(),
        _ => {}
    }
    // Credential/metadata refresh cannot resurrect a scope retired by
    // an explicit replacement. Keep replacement registration + token
    // together; unrelated scope conflicts retain the usual ours policy.
    match (
        !same_scope(&base.0, &ours.0),
        !same_scope(&base.0, &theirs.0),
    ) {
        (true, false) => return ours.clone(),
        (false, true) => return theirs.clone(),
        _ => {}
    }
    if !same_scope(&ours.0, &theirs.0) || ours.0.registered_at != theirs.0.registered_at {
        return selected;
    }
    let aliases = match (
        alias_scope_retired(&ours.0, &base.0, retired_owner_inputs),
        alias_scope_retired(&theirs.0, &base.0, retired_owner_inputs),
    ) {
        (true, false) => &theirs.0,
        (false, true) => &ours.0,
        _ => return selected,
    };
    selected.0.alias = aliases.alias.clone();
    selected.0.retired_aliases = aliases.retired_aliases.clone();
    selected
}

fn collect_tokens(merged: &[Agent]) -> BTreeMap<String, Secret> {
    let mut tokens = BTreeMap::new();
    for (registration, token) in merged {
        if let Some(token) = token {
            tokens.insert(registration.name.clone(), token.clone());
        }
    }
    tokens
}

/// Registrations and their tokens, merged per agent name. A removal on
/// either side wins over an edit on the other: the removed agent may already
/// be gone from Relaycast, and its token with it.
pub(super) fn merge_agents(
    base: &Store,
    ours: &Store,
    theirs: &Store,
    retired_owner_inputs: Option<&BTreeSet<String>>,
) -> (Vec<Registration>, BTreeMap<String, Secret>) {
    let (base_names, ours_names, theirs_names) =
        (names_of(base), names_of(ours), names_of(theirs));
    let (base_agents, ours_agents, theirs_agents) =
        (agents_of(base), agents_of(ours), agents_of(theirs));
    let base_by_name = by_name(&base_agents);
    let ours_by_name = by_name(&ours_agents);
    let theirs_by_name = by_name(&theirs_agents);
    let merged: Vec<Agent> = merge_keyed(&base_agents, &ours_agents, &theirs_agents, |a| {
        a.0.name.clone()
    })
    .into_iter()
    .map(|selected| {
        let name = selected.0.name.as_str();
        let (Some(base), Some(ours), Some(theirs)) = (
            base_by_name.get(name),
            ours_by_name.get(name),
            theirs_by_name.get(name),
        ) else {
            return selected;
        };
        resolve_agent_conflict(selected, base, ours, theirs, retired_owner_inputs)
    })
    .filter(|(registration, _)| {
        let name = &registration.name;
        !base_names.contains(name) || (ours_names.contains(name) && theirs_names.contains(name))
    })
    .collect();
    let tokens = collect_tokens(&merged);
    (merged.into_iter().map(|(r, _)| r).collect(), tokens)
}
