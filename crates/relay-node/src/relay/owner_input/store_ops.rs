//! Store and registration owner-input retirement and generation reconciliation.

use super::*;

/// A legacy writer can release an alias without knowing its generation.
/// Upgrade newly introduced retirement keys for the same baseline alias.
/// An alias enrolled by a writer that already saw the key keeps its scope.
pub(crate) fn preserve_legacy_alias_retirements(
    keys: &mut BTreeSet<String>,
    base: &crate::relay::store::Store,
    writers: [&crate::relay::store::Store; 2],
) {
    for registration in &base.registrations {
        for alias in registration.alias.iter().chain(registration.retired()) {
            let legacy = Intent::recipient_key(&registration.base_url, &alias.agent_id, None);
            if !keys.contains(&legacy)
                || base
                    .retired_owner_inputs
                    .as_ref()
                    .is_some_and(|base| base.contains(&legacy))
            {
                continue;
            }
            let generations = alias.owner_input_generation.iter().chain(
                writers
                    .into_iter()
                    .filter(|writer| {
                        !writer
                            .retired_owner_inputs
                            .as_ref()
                            .is_some_and(|set| set.contains(&legacy))
                    })
                    .flat_map(|writer| &writer.registrations)
                    .filter(|current| {
                        current.base_url == registration.base_url
                            && current.agent_id == registration.agent_id
                            && current.target == registration.target
                            && current.registered_at == registration.registered_at
                    })
                    .flat_map(|current| current.alias.iter().chain(current.retired()))
                    .filter(|current| {
                        current.agent_id == alias.agent_id
                            && current.registered_at == alias.registered_at
                            && alias.owner_input_generation.is_none()
                    })
                    .filter_map(|current| current.owner_input_generation.as_ref()),
            );
            for generation in generations {
                let scope = Intent::recipient_key(
                    &registration.base_url,
                    &alias.agent_id,
                    Some(generation),
                );
                if keys.contains(&Intent::removed_scope_key(&legacy)) {
                    keys.insert(Intent::removed_scope_key(&scope));
                }
                keys.insert(scope);
            }
        }
    }
}

impl crate::relay::store::Store {
    pub(crate) fn native_input_retired(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        Intent::new(registration, delivery).retired(self.retired_owner_inputs.as_ref())
    }

    pub(crate) fn retire_owner_inputs(&mut self, intents: &[Intent]) {
        if intents.is_empty() {
            return;
        }
        let keys = self.retired_owner_inputs.get_or_insert_with(BTreeSet::new);
        keys.extend(intents.iter().map(Intent::retirement_key));
        if let Some(pins) = self.owner_input_intents.as_mut() {
            pins.retain(|pin| !pin.settled(Some(keys)));
        }
    }

    pub(crate) fn acknowledge_owner_input(
        &mut self,
        base: &str,
        recipient: &str,
        delivery_id: &str,
    ) {
        let pins: Vec<_> = self
            .owner_input_intents
            .iter()
            .flatten()
            .filter(|pin| {
                pin.base_url == base
                    && pin.recipient_id == recipient
                    && pin.delivery_id == delivery_id
            })
            .cloned()
            .collect();
        self.retire_owner_inputs(&pins);
    }

    pub(crate) fn native_input_terminal(&self, id: &str) -> Option<NativeTerminal> {
        self.owner_input_intents
            .iter()
            .flatten()
            .filter(|pin| pin.delivery_id == id)
            .filter_map(|pin| pin.terminal)
            .max()
    }

    pub(crate) fn record_owner_input_terminal(&mut self, id: &str, terminal: NativeTerminal) {
        for pin in self
            .owner_input_intents
            .iter_mut()
            .flatten()
            .filter(|pin| pin.delivery_id == id)
        {
            pin.terminal = Some(pin.terminal.map_or(terminal, |old| old.max(terminal)));
        }
    }

    fn retire_owner_input_scope(
        &mut self,
        base_url: &str,
        recipient: &str,
        generation: Option<&str>,
        removed: bool,
    ) {
        let keys = self.retired_owner_inputs.get_or_insert_with(BTreeSet::new);
        // Identity history is separate from instance retirement: it only
        // forces a fresh nonce on a future enrollment, never retires it.
        keys.insert(format!(
            "identity:{:x}",
            Sha256::digest(format!("{base_url}\0{recipient}"))
        ));
        let scope_key = Intent::recipient_key(base_url, recipient, generation);
        if removed {
            keys.insert(Intent::removed_scope_key(&scope_key));
        }
        keys.insert(scope_key);
    }

    fn reconcile_retired_owner_input_pins(&mut self) {
        let Some(keys) = self.retired_owner_inputs.as_mut() else {
            return;
        };
        if let Some(pins) = self.owner_input_intents.as_mut() {
            pins.retain(|pin| {
                if keys.contains(&Intent::removed_scope_key(&pin.scope_key())) {
                    keys.insert(pin.retirement_key());
                } else if pin.retired(Some(keys)) && pin.terminal.is_none() {
                    // Keep the receipt slot for an in-flight provider while
                    // blocking this delivery on any replacement generation.
                    keys.insert(pin.selection_retirement_key());
                }
                !pin.settled(Some(keys))
            });
        }
    }

    fn owner_input_registrations(&self) -> Vec<Registration> {
        // A missing/rotating credential is not permanent registration removal.
        self.registrations
            .iter()
            .flat_map(|r| {
                std::iter::once(r.clone())
                    .chain(r.alias_credential().map(|(r, _)| r))
                    .chain(r.retired_credentials().map(|(r, _)| r))
            })
            .collect()
    }

    pub(crate) fn retire_owner_input_recipient(&mut self, base_url: &str, recipient: &str) {
        let scopes: BTreeSet<_> = self
            .owner_input_registrations()
            .into_iter()
            .filter(|r| r.base_url == base_url && r.agent_id == recipient)
            .map(|r| r.owner_input_generation)
            .chain(
                self.owner_input_intents
                    .iter()
                    .flatten()
                    .filter(|pin| pin.base_url == base_url && pin.recipient_id == recipient)
                    .map(|pin| pin.owner_input_generation.clone()),
            )
            .collect();
        for generation in scopes {
            self.retire_owner_input_scope(base_url, recipient, generation.as_deref(), true);
        }
        self.reconcile_retired_owner_input_pins();
    }

    pub(crate) fn retire_displaced_owner_input_registrations(&mut self, old: &[Registration]) {
        let kept: BTreeSet<_> = self
            .owner_input_registrations()
            .into_iter()
            .map(|r| (r.base_url, r.agent_id, r.owner_input_generation))
            .collect();
        let kept_recipients: BTreeSet<_> = kept
            .iter()
            .map(|(base, id, _)| (base.as_str(), id.as_str()))
            .collect();
        for r in old {
            let mut prior = vec![r.clone()];
            prior.extend(r.alias_credential().map(|(r, _)| r));
            prior.extend(r.retired_credentials().map(|(r, _)| r));
            for r in prior {
                if !kept.contains(&(
                    r.base_url.clone(),
                    r.agent_id.clone(),
                    r.owner_input_generation.clone(),
                )) {
                    self.retire_owner_input_scope(
                        &r.base_url,
                        &r.agent_id,
                        r.owner_input_generation.as_deref(),
                        !kept_recipients.contains(&(r.base_url.as_str(), r.agent_id.as_str())),
                    );
                }
            }
        }
        // Older stores can already contain retired pins whose registrations
        // disappeared before permanent removal was recorded.
        let orphaned: Vec<_> = self
            .owner_input_intents
            .iter()
            .flatten()
            .filter(|pin| {
                pin.retired(self.retired_owner_inputs.as_ref())
                    && !kept_recipients
                        .contains(&(pin.base_url.as_str(), pin.recipient_id.as_str()))
            })
            .cloned()
            .collect();
        self.retire_owner_inputs(&orphaned);
        self.reconcile_retired_owner_input_pins();
    }

    pub(crate) fn preserve_owner_input_generations(&mut self, sources: &[&Self]) {
        for r in &mut self.registrations {
            if r.owner_input_generation.is_none() {
                r.owner_input_generation = sources
                    .iter()
                    .rev()
                    .flat_map(|s| &s.registrations)
                    .find(|old| {
                        old.agent_id == r.agent_id
                            && old.base_url == r.base_url
                            && old.target == r.target
                            && old.registered_at == r.registered_at
                            && old.owner_input_generation.is_some()
                    })
                    .and_then(|old| old.owner_input_generation.clone());
            }
            for alias in r
                .alias
                .iter_mut()
                .chain(r.retired_aliases.iter_mut().flatten().map(|a| &mut a.alias))
            {
                if alias.owner_input_generation.is_none() {
                    alias.owner_input_generation = sources
                        .iter()
                        .rev()
                        .flat_map(|s| &s.registrations)
                        .filter(|old| {
                            old.base_url == r.base_url
                                && old.target == r.target
                                && old.registered_at == r.registered_at
                        })
                        .flat_map(|old| old.alias.iter().chain(old.retired()))
                        .find(|old| {
                            old.agent_id == alias.agent_id
                                && old.registered_at == alias.registered_at
                                && old.owner_input_generation.is_some()
                        })
                        .and_then(|old| old.owner_input_generation.clone());
                }
            }
        }
    }

    pub(crate) fn retire_displaced_owner_inputs(&mut self, sources: &[&Self]) {
        // Concurrent writers may each remove a different alias. Even if
        // both versions still carry a stale alias, neither may revive it.
        if let Some(keys) = self.retired_owner_inputs.as_ref() {
            for r in &mut self.registrations {
                let retired = |alias: &crate::relay::store::AgentAlias| {
                    keys.contains(&Intent::recipient_key(
                        &r.base_url,
                        &alias.agent_id,
                        alias.owner_input_generation.as_deref(),
                    ))
                };
                if r.alias.as_ref().is_some_and(retired) {
                    r.alias = None;
                }
                if let Some(aliases) = r.retired_aliases.as_mut() {
                    aliases.retain(|alias| !retired(&alias.alias));
                    if aliases.is_empty() {
                        r.retired_aliases = None;
                    }
                }
            }
        }
        let old: Vec<_> = sources
            .iter()
            .flat_map(|s| s.registrations.iter().cloned())
            .collect();
        self.retire_displaced_owner_input_registrations(&old);
    }
}

fn identity_reused(base_url: &str, id: &str, retired: Option<&BTreeSet<String>>) -> bool {
    retired.is_some_and(|keys| {
        keys.contains(&Intent::recipient_key(base_url, id, None))
            || keys.contains(&format!(
                "identity:{:x}",
                Sha256::digest(format!("{base_url}\0{id}"))
            ))
            // A pre-history-marker versioned tombstone is opaque. A fresh
            // nonce is safe even for an unrelated new recipient.
            || keys.iter().any(|key| key.starts_with("recipient-v2:"))
    })
}

fn generation_retired(
    base_url: &str,
    id: &str,
    generation: Option<&str>,
    retired: Option<&BTreeSet<String>>,
) -> bool {
    retired.is_some_and(|keys| keys.contains(&Intent::recipient_key(base_url, id, generation)))
}

fn reconcile_primary_generation(
    reg: &mut Registration,
    old: Option<&Registration>,
    retired: Option<&BTreeSet<String>>,
) {
    let same = old.filter(|r| {
        r.agent_id == reg.agent_id
            && r.base_url == reg.base_url
            && r.target == reg.target
            && r.registered_at == reg.registered_at
    });
    if same.is_none()
        && (old.is_some()
            || generation_retired(
                &reg.base_url,
                &reg.agent_id,
                reg.owner_input_generation.as_deref(),
                retired,
            ))
    {
        reg.owner_input_generation = Some(crate::relay::store::random_uuid());
    } else if reg.owner_input_generation.is_none() {
        reg.owner_input_generation = same
            .map(|r| r.owner_input_generation.clone())
            .unwrap_or_else(|| {
                identity_reused(&reg.base_url, &reg.agent_id, retired)
                    .then(crate::relay::store::random_uuid)
            });
    }
}

fn reconcile_alias_generation(
    base_url: &str,
    target: &Target,
    alias: &mut crate::relay::store::AgentAlias,
    old: Option<&Registration>,
    retired: Option<&BTreeSet<String>>,
) {
    if old.is_some_and(|r| &r.target != target)
        || (old.is_none()
            && generation_retired(
                base_url,
                &alias.agent_id,
                alias.owner_input_generation.as_deref(),
                retired,
            ))
    {
        alias.owner_input_generation = Some(crate::relay::store::random_uuid());
    } else if alias.owner_input_generation.is_none() {
        alias.owner_input_generation = old
            .and_then(|r| {
                r.alias
                    .iter()
                    .chain(r.retired())
                    .find(|a| a.agent_id == alias.agent_id && a.registered_at == alias.registered_at)
            })
            .map(|a| a.owner_input_generation.clone())
            .unwrap_or_else(|| {
                identity_reused(base_url, &alias.agent_id, retired)
                    .then(crate::relay::store::random_uuid)
            });
    }
}

impl Registration {
    pub(crate) fn reconcile_owner_input_generations(
        &mut self,
        old: Option<&Self>,
        retired: Option<&BTreeSet<String>>,
    ) {
        // Existing/legacy instances keep their scope. An identity being
        // enrolled again after permanent retirement gets a new local nonce;
        // clearing a tombstone would let a stale writer revive old pins.
        reconcile_primary_generation(self, old, retired);
        let base_url = self.base_url.clone();
        let target = self.target.clone();
        for alias in self.alias.iter_mut().chain(
            self.retired_aliases
                .iter_mut()
                .flatten()
                .map(|r| &mut r.alias),
        ) {
            reconcile_alias_generation(&base_url, &target, alias, old, retired);
        }
    }
}
