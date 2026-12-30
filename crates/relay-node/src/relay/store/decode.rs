use super::{CloudWorkspace, DesktopIdentityClear, Integration, Registration, Store, Webhook};
use crate::relay::workspace::{Secret, DEFAULT_BASE_URL};
use serde_json::{Map, Value};

/// A decoded store, and whether migration changed it (so it is written back).
#[derive(Debug)]
pub struct Decoded {
    pub store: Store,
    pub migrated: bool,
}

/// The `workspaceKeySource` 2026.09.5 wrote for a key fetched with the
/// sign-in: the account's key, not one pasted into the app.
const SIGN_IN_SOURCE: &str = "your Agent Relay sign-in";

impl Store {
    /// Decodes either platform's store and migrates it to this format.
    /// `machine_prefix` is given to registrations saved before prefixes were
    /// recorded: the address they were reachable at until now.
    pub fn decode(bytes: &[u8], machine_prefix: &str) -> Result<Decoded, serde_json::Error> {
        let value: Value = serde_json::from_slice(bytes)?;
        let Value::Object(mut object) = value else {
            return Err(serde::de::Error::custom("the store is not a JSON object"));
        };
        let legacy = Legacy::take(&mut object);
        let numeric_dates = object
            .get("registrations")
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|r| r["registeredAt"].is_number()));
        let mut store: Store = serde_json::from_value(Value::Object(object))?;
        let before = store.clone();
        store.restore_pending_refusals();
        // The single-slot encoding predates the list: fold it in so an
        // unfinished migration written by an older build still resolves.
        if let Some(legacy) = store.pending_key_migration_legacy.take() {
            store.record_pending_key_migration(legacy);
        }
        let mut migrated = legacy.apply(&mut store) | numeric_dates | store.migrate_archive_keys();
        for registration in &mut store.registrations {
            if registration.machine_prefix.is_none() {
                registration.machine_prefix = Some(machine_prefix.into());
            }
        }
        store.drop_legacy_thread_replies();
        store.ensure_desktop_sync_source_id();
        crate::relay::settings_policy::keep_question_escalation_off(&mut store);
        if let Some(clears) = store.desktop_identity_clears_pending.as_mut() {
            *clears = clears
                .iter()
                .map(DesktopIdentityClear::normalized)
                .collect();
        }
        migrated |= store != before;
        Ok(Decoded { store, migrated })
    }
}

/// Fields only earlier stores have, removed from the object before decoding.
#[derive(Default)]
struct Legacy {
    // A top-level key: the sign-in's moves into `cloud`; a pasted one is dropped.
    workspace_key: Option<String>,
    workspace_key_source: Option<String>,
    workspace_base_url: Option<String>,
    // Linux: the signed-in account's Cloud workspace.
    account_workspace_id: Option<String>,
    account_workspace_name: Option<String>,
    relayfile_workspace_id: Option<String>,
    // Linux: per-session records.
    webhooks: Option<Map<String, Value>>,
    integrations: Option<Map<String, Value>>,
    reply_parents: Option<Map<String, Value>>,
    // Linux: the person identity and conversation hints, re-fetched on use.
    dropped_caches: bool,
}

impl Legacy {
    fn take(object: &mut Map<String, Value>) -> Legacy {
        let mut legacy = Legacy {
            workspace_key: take_string(object, "workspaceKey"),
            workspace_key_source: take_string(object, "workspaceKeySource"),
            workspace_base_url: take_string(object, "workspaceBaseURL"),
            account_workspace_id: take_string(object, "workspaceID"),
            account_workspace_name: take_string(object, "workspaceName"),
            relayfile_workspace_id: take_string(object, "relayfileWorkspaceID"),
            webhooks: None,
            integrations: None,
            reply_parents: None,
            dropped_caches: false,
        };
        // The Linux store keeps integrations by session at the top level;
        // this format keeps them on each registration.
        if object.get("integrations").is_some_and(Value::is_object) {
            legacy.integrations = take_map(object, "integrations");
        }
        legacy.webhooks = take_map(object, "webhooks");
        legacy.reply_parents = take_map(object, "replyParents");
        legacy.dropped_caches =
            object.remove("senders").is_some() | object.remove("conversations").is_some();
        legacy
    }

    /// Moves a top-level key the sign-in fetched into `cloud`; a pasted one
    /// is dropped. True when a top-level key field was there. macOS
    /// 2026.09.5 marked a sign-in key with `workspaceKeySource`; the Linux
    /// app wrote it beside the account's workspace id.
    fn move_sign_in_key(&self, store: &mut Store) -> bool {
        let sign_in = self.workspace_key_source.as_deref() == Some(SIGN_IN_SOURCE)
            || self.account_workspace_id.is_some();
        if let (true, Some(key), None) = (sign_in, &self.workspace_key, &store.cloud) {
            store.cloud = Some(CloudWorkspace {
                key: Secret::new(key.clone()),
                // A site build records no public gateway it was never
                // told about; resolving then says the origin is missing.
                base_url: self.workspace_base_url.clone().unwrap_or_else(|| {
                    if crate::relay::links::is_site_build() {
                        String::new()
                    } else {
                        DEFAULT_BASE_URL.into()
                    }
                }),
                ..CloudWorkspace::default()
            });
        }
        self.workspace_key.is_some()
            || self.workspace_key_source.is_some()
            || self.workspace_base_url.is_some()
    }

    fn apply_cloud_metadata(&self, store: &mut Store) -> bool {
        let has_metadata = self.account_workspace_id.is_some()
            || self.account_workspace_name.is_some()
            || self.relayfile_workspace_id.is_some();
        if !has_metadata {
            return false;
        }
        if let Some(cloud) = store.cloud.as_mut() {
            cloud.account_workspace_id = cloud
                .account_workspace_id
                .take()
                .or(self.account_workspace_id.clone());
            cloud.name = cloud.name.take().or(self.account_workspace_name.clone());
            cloud.relayfile_workspace_id = cloud
                .relayfile_workspace_id
                .take()
                .or(self.relayfile_workspace_id.clone());
        }
        true
    }

    /// Folds the legacy fields into `store`. True when anything was there.
    fn apply(self, store: &mut Store) -> bool {
        let mut changed = self.dropped_caches;
        changed |= self.move_sign_in_key(store);
        changed |= self.apply_cloud_metadata(store);
        if let Some(webhooks) = self.webhooks {
            changed = true;
            apply_legacy_webhooks(store, webhooks);
        }
        if let Some(integrations) = self.integrations {
            changed = true;
            let workspace = self.relayfile_workspace_id.unwrap_or_default();
            apply_legacy_integrations(store, integrations, &workspace);
        }
        if let Some(parents) = self.reply_parents {
            changed = true;
            apply_legacy_reply_parents(store, parents);
        }
        changed
    }
}

fn take_string(object: &mut Map<String, Value>, key: &str) -> Option<String> {
    object
        .remove(key)
        .and_then(|value| value.as_str().map(str::to_string))
}

fn take_map(object: &mut Map<String, Value>, key: &str) -> Option<Map<String, Value>> {
    match object.remove(key) {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn registration_index(store: &Store, session: &str) -> Option<usize> {
    store
        .registrations
        .iter()
        .position(|r| r.target.id == session)
}

fn value_string(record: &Value, key: &str) -> Option<String> {
    record[key].as_str().map(str::to_string)
}

fn apply_legacy_webhooks(store: &mut Store, webhooks: Map<String, Value>) {
    for (session, record) in webhooks {
        let Some(index) = registration_index(store, &session) else {
            continue;
        };
        apply_legacy_webhook(&mut store.registrations[index], &record);
    }
}

fn apply_legacy_webhook(registration: &mut Registration, record: &Value) {
    // Kept from an agent this session had before: not this one's.
    if value_string(record, "agent_id").is_some_and(|id| id != registration.agent_id) {
        return;
    }
    let (Some(id), Some(url), Some(token), Some(channel), Some(channel_id)) = (
        value_string(record, "id"),
        value_string(record, "url"),
        value_string(record, "secret"),
        value_string(record, "channel"),
        value_string(record, "channel_id"),
    ) else {
        return;
    };
    if registration.webhook.is_none() {
        registration.webhook = Some(Webhook {
            id,
            url,
            token: Secret::new(token),
            channel_name: channel,
            channel_id,
        });
    }
}

fn apply_legacy_integrations(
    store: &mut Store,
    integrations: Map<String, Value>,
    workspace: &str,
) {
    for (session, records) in integrations {
        let Some(index) = registration_index(store, &session) else {
            continue;
        };
        let registration = &mut store.registrations[index];
        let own_channel = format!("agent-events-{}", registration.agent_id);
        for record in records.as_array().into_iter().flatten() {
            apply_legacy_integration(registration, record, workspace, &own_channel);
        }
    }
}

fn apply_legacy_integration(
    registration: &mut Registration,
    record: &Value,
    workspace: &str,
    own_channel: &str,
) {
    let (Some(provider), Some(resource)) = (record["provider"].as_str(), record["resource"].as_str())
    else {
        return;
    };
    if let (Some(id), Some(name)) = (
        record["channel_id"].as_str(),
        record["channel"]
            .as_str()
            .filter(|name| *name == own_channel),
    ) {
        registration.integration_channel_id = Some(id.into());
        registration.integration_channel_name = Some(name.into());
    }
    let mut entry = Integration::new(provider, resource, workspace);
    entry.path_glob = Some(resource.into());
    entry.ready = Some(true);
    registration
        .integrations
        .get_or_insert_with(Vec::new)
        .push(entry);
}

fn apply_legacy_reply_parents(store: &mut Store, parents: Map<String, Value>) {
    for (session, messages) in parents {
        let Some(index) = registration_index(store, &session) else {
            continue;
        };
        let agent_id = store.registrations[index].agent_id.clone();
        record_legacy_parents(store, &agent_id, &messages);
    }
}

fn record_legacy_parents(store: &mut Store, agent_id: &str, messages: &Value) {
    for message in messages.as_array().into_iter().flatten() {
        if let Some(message) = message.as_str() {
            store.record_reply_route(agent_id, message);
        }
    }
}
