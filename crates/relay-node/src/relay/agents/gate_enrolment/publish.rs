//! Self-metadata publication for relaygate-enrolled agents.

use super::*;

impl Core {
    /// Tells relaygate what gate agent `registration` is (`PATCH
    /// /v1/agent` with its own token): the session metadata a workspace-key
    /// install sends with its register, the owner it was registered for
    /// included (never whoever is signed in now), plus `extra` and its
    /// status. Each
    /// of its names patches itself (relaygate lets an agent change itself
    /// only): an alias with its own token, naming the agent it is an alias
    /// of. A name it does not hold answers `Ok` with nothing sent. A token
    /// the gate refused is renewed once, unless a renewal or removal holds
    /// the name, and the patch sent again.
    pub(in crate::relay::agents) async fn publish_at_gate(
        &self,
        registration: &Registration,
        name: &str,
        description: Option<&str>,
        extra: Option<Map<String, Value>>,
        status: &str,
    ) -> relaycast::Result<()> {
        let agent_id = if name == registration.name {
            &registration.agent_id
        } else if let Some(alias) = registration
            .alias
            .iter()
            .chain(registration.retired())
            .find(|alias| alias.name == name)
        {
            &alias.agent_id
        } else {
            return Ok(());
        };
        let held_token = || {
            self.store.read(|s| {
                s.credential_named(name)
                    .filter(|(held, _)| {
                        held.target == registration.target
                            && &held.agent_id == agent_id
                            && held.base_url == registration.base_url
                    })
                    .map(|(_, token)| token)
            })
        };
        let Some(token) = held_token() else {
            return Ok(());
        };
        let base = &registration.base_url;
        let waiting = self
            .gate_renewals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .patch_not_before
            .get(base)
            .is_some_and(|at| *at > Instant::now());
        if waiting {
            // Stays pending: the gate asked to wait.
            return Err(relaycast::RelayError::InvalidResponse(
                "relaygate asked to wait before the next update".into(),
            ));
        }
        let owner = self.registered_owner(registration);
        let mut metadata = self.metadata(
            &registration.target,
            &registration.title,
            description,
            owner.as_ref(),
        );
        if name != registration.name {
            metadata.insert("alias_of".into(), Value::String(registration.name.clone()));
        }
        metadata.extend(extra.unwrap_or_default());
        let patch = GateSelfPatch {
            status: Some(status.to_owned()),
            metadata: Some(metadata),
            ..GateSelfPatch::default()
        };
        let mut result = gate_patch_self(base, &token, &patch).await;
        if matches!(result, Err(GateError::Unauthenticated)) {
            // Never waits on a renewal or removal of the name in progress:
            // the patch stays pending and is sent on a later pass.
            let lock = self.gate_locks.get(name);
            if let Ok(_renewing) = lock.clone().try_lock_owned() {
                // The failed patch may have outlived this registration. A
                // new token is usable only for the same gate agent.
                if held_token().is_none() {
                    return Ok(());
                }
                if self.renew_gate_locked(name, Some(&token)).await == Renewal::Renewed {
                    if let Some(next) = held_token() {
                        result = gate_patch_self(base, &next, &patch).await;
                    }
                }
            }
        }
        if let Err(
            GateError::RateLimited { retry_after } | GateError::Unavailable { retry_after },
        ) = &result
        {
            // Worked out before the lock is taken; an earlier wait still
            // running is never shortened by a later, shorter answer.
            let until = wait_until(retry_after.unwrap_or(RENEW_RETRY));
            let mut renewals = self
                .gate_renewals
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            keep_later(&mut renewals.patch_not_before, base, until);
        }
        result.map(drop).map_err(|error| match error {
            GateError::Other(inner) => *inner,
            other => relaycast::RelayError::InvalidResponse(other.to_string()),
        })
    }

    /// Publishes a new gate agent's session metadata. One that fails is
    /// queued with the name markers, which publish it again.
    pub(in crate::relay::agents) async fn publish_gate_registration(
        &self,
        registration: &Registration,
        description: Option<&str>,
    ) {
        let name = registration.name.clone();
        let status = self.roster_status(registration, &name);
        let published = self
            .publish_at_gate(registration, &name, description, None, status)
            .await;
        if published.is_err() {
            let _ = self.store.remember(|s| {
                let pending = s.pending_name_markers.get_or_insert_with(Vec::new);
                if !pending.contains(&name) {
                    pending.push(name.clone());
                }
            });
        }
    }
}

/// Records `until` for `key` unless a later deadline is kept already.
pub(super) fn keep_later(deadlines: &mut HashMap<String, Instant>, key: &str, until: Instant) {
    let kept = deadlines.entry(key.to_owned()).or_insert(until);
    *kept = (*kept).max(until);
}
