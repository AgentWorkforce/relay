//! Provider events (GitHub, Linear, Slack, Jira) for an agent, through
//! relayfile-cloud, with the signed-in person's own Agent Relay session:
//! nothing is installed or run on this computer.
//!
//! ```text
//! relayfile-cloud ─webhook─▶ Relaycast inbound target ─▶ #agent-events-<agent id> ─▶ session
//! session's thread reply ─▶ Relaycast thread.reply subscription ─▶ relayfile writeback ─▶ provider
//! ```
//!
//! Every step is journaled in the agent's `integrations` before anything
//! external is created, and each external URL carries the attempt's id
//! (`desktopSubscription=<id>`), so a cleanup finds and removes what a lost
//! response or a failed save left behind without touching another
//! subscriber's resources. Cleanup treats "already gone" as done.

use crate::relay::client;
use crate::relay::cloud_session::segment;
use crate::relay::contract::agents::IntegrationChange;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::{relayfile_glob, IntegrationEvent};
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::sdk_gaps;
use crate::relay::state::Listing;
use crate::relay::store::{Integration, Registration};
use crate::relay::workspace::{validated_base_url, Secret};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;
use url::Url;

mod create;
mod event_filters;
mod relayfile_error;
use create::SubscriptionIntent;
pub(crate) use event_filters::normalize_event_types;
pub(crate) use relayfile_error::retry_after_seconds;

// Removal supplies its captured owner, not permission to adopt a fresh row.
// Progress is ONLY a snapshot produced by this helper's successful exact CAS;
// it is reported before remote awaits too, so a rejected-key retry can carry
// the pending marker forward without reading/relabeling an arbitrary current row.
// Store::decode fills ONLY a missing machine prefix from this StoreHandle's
// fixed local prefix. Compare the same known projection on captured and sampled
// snapshots; never adopt a fresh row or rewrite an already-known prefix.
fn decoded_integration_owner(mut registration: Registration, machine_prefix: &str) -> Registration {
    if registration.machine_prefix.is_none() {
        registration.machine_prefix = Some(machine_prefix.into());
    }
    registration
}

pub(crate) struct IntegrationRemovalCheck<'a> {
    pub(crate) expected: &'a Registration,
    pub(crate) progress: &'a mut Option<Registration>,
    // Populated ONLY when an actual Relaycast request reports Unauthorized.
    // It never describes relayfile failures or a post-await current key.
    pub(crate) rejected_request_key: &'a mut Option<Secret>,
    // Captured request key accompanies the row at every remote boundary,
    // including legacy workspace fallback keys not stored on that row.
    pub(crate) before_delete: &'a (dyn Fn(&Registration, &Secret) -> Result<(), RpcError> + Sync),
}

fn removal_relaycast_error(
    check: &mut Option<IntegrationRemovalCheck<'_>>,
    key: &Secret,
    error: &relaycast::RelayError,
    context: &str,
) -> RpcError {
    let mapped = relaycast(error, context);
    if mapped.data.kind == ErrorKind::Unauthorized {
        if let Some(check) = check.as_mut() {
            *check.rejected_request_key = Some(key.clone());
        }
    }
    mapped
}

pub const PROVIDERS: [&str; 4] = ["github", "linear", "slack", "jira"];

/// How long a subscription waits for a person to connect the provider in
/// the browser, and how often it looks. A client waiting on the
/// subscription must wait longer than this.
pub(crate) const CONNECT_WAIT: Duration = Duration::from_secs(300);
const CONNECT_POLL: Duration = Duration::from_secs(3);

/// Integration statuses that mean a provider is connected.
const CONNECTED: [&str; 5] = [
    "connected",
    "oauth_connected",
    "sync_queued",
    "syncing",
    "ready",
];

/// `url` with this attempt's id added, so cleanup can tell its resources
/// from anyone else's. Only https, with a host and no credentials.
pub fn attempt_url(url: &str, id: &str) -> Option<String> {
    let mut url = Url::parse(url).ok()?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    url.query_pairs_mut().append_pair("desktopSubscription", id);
    Some(url.into())
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::new(ErrorKind::CloudFailed, message)
}

fn relaycast(error: &relaycast::RelayError, what: &str) -> RpcError {
    let mut mapped = RpcError::from_relaycast(error);
    mapped.message = format!("{what} {}", mapped.message);
    mapped
}

/// relayfile-cloud for one workspace, with a delegated credential. Requests
/// never follow a redirect, so the credential stays with its origin.
struct Relayfile {
    base_url: String,
    token: Secret,
    workspace: String,
}

impl Relayfile {
    async fn call(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
    ) -> Result<Value, RpcError> {
        let url = format!(
            "{}/v1/workspaces/{}{path}",
            self.base_url,
            segment(&self.workspace)
        );
        let token = self.token.clone();
        tokio::task::spawn_blocking(move || {
            let agent = ureq::AgentBuilder::new()
                .redirects(0)
                .timeout(Duration::from_secs(30))
                .build();
            let request = agent
                .request(method, &url)
                .set("Authorization", &format!("Bearer {}", token.expose()))
                .set(
                    "User-Agent",
                    &format!("AgentRelayDesktop/{}", crate::VERSION),
                );
            let response = match body {
                Some(body) => request.send_json(body),
                None => request.call(),
            };
            match response {
                Ok(response) => {
                    let text = response.into_string().unwrap_or_default();
                    if text.trim().is_empty() {
                        Ok(Value::Null)
                    } else {
                        serde_json::from_str(&text)
                            .map_err(|_| failed("Unreadable response from relayfile."))
                    }
                }
                Err(ureq::Error::Status(404, _)) => Err(RpcError::new(
                    ErrorKind::NotFound,
                    "relayfile has no such resource.",
                )),
                Err(ureq::Error::Status(status, response)) => {
                    let retry_after = response.header("Retry-After").map(str::to_owned);
                    let body = response.into_string().unwrap_or_default();
                    Err(relayfile_error::relayfile_status_error(
                        status,
                        retry_after.as_deref(),
                        &body,
                    ))
                }
                Err(_) => Err(failed("relayfile could not be reached.")),
            }
        })
        .await
        .unwrap_or_else(|_| Err(failed("relayfile could not be reached.")))
    }

    fn inner(value: &Value) -> &Value {
        value.get("data").filter(|d| d.is_object()).unwrap_or(value)
    }

    /// Where Relaycast posts the agent's thread replies so they go back to
    /// the provider, and the secret it signs them with.
    async fn writeback_secret(&self, channel: &str) -> Result<(String, Secret), RpcError> {
        let value = self
            .call(
                "GET",
                format!(
                    "/integrations/relay/writeback-secret?channel={}",
                    segment(channel)
                ),
                None,
            )
            .await?;
        let inner = Relayfile::inner(&value);
        match (inner["url"].as_str(), inner["secret"].as_str()) {
            (Some(url), Some(secret)) => Ok((url.into(), Secret::new(secret))),
            _ => Err(failed("Unreadable writeback details from relayfile.")),
        }
    }

    async fn subscriptions(&self) -> Result<Vec<Value>, RpcError> {
        let value = self.call("GET", "/webhooks".into(), None).await?;
        let rows = match &value {
            Value::Array(rows) => Some(rows),
            Value::Object(_) => value["subscriptions"]
                .as_array()
                .or(value["data"].as_array()),
            _ => None,
        };
        rows.cloned()
            .ok_or_else(|| failed("Unreadable subscription list from relayfile."))
    }

    async fn delete_subscription(&self, id: &str) -> Result<(), RpcError> {
        match self
            .call("DELETE", format!("/webhooks/{}", segment(id)), None)
            .await
        {
            Err(error) if error.data.kind == ErrorKind::NotFound => Ok(()),
            other => other.map(drop),
        }
    }
}

fn row_id(row: &Value) -> Option<String> {
    row["id"]
        .as_str()
        .or(row["subscriptionId"].as_str())
        .map(str::to_string)
}

/// Refuses a subscription the agent cannot take now.
fn can_subscribe(registration: &Registration, provider: &str, glob: &str) -> Result<(), RpcError> {
    let existing = registration.integrations.as_deref().unwrap_or_default();
    let mut pending = existing
        .iter()
        .filter(|i| {
            i.provider == provider && i.path_glob.as_deref() == Some(glob) && i.ready != Some(true)
        })
        .peekable();
    if pending.peek().is_some() {
        return Err(RpcError::new(
            ErrorKind::Refused,
            if pending.all(background_cleanup_allowed) {
                "That subscription is still being cleaned up. Try again shortly."
            } else {
                "That unfinished subscription cannot be cleaned up in the background. Explicitly unsubscribe it before subscribing again."
            },
        ));
    }
    if existing
        .iter()
        .any(|i| i.provider == provider && i.path_glob.as_deref() == Some(glob))
    {
        return Err(RpcError::new(
            ErrorKind::Conflict,
            format!(
                "@{} is already subscribed to that {provider} resource. Unsubscribe before changing event_types.",
                registration.name
            ),
        ));
    }
    Ok(())
}

/// A ready GitHub pull-request subscription ended by this event. GitHub uses
/// `pull_request.closed` for both closed and merged pull requests. The close
/// record itself lives below the titled pull directory, so it can be matched
/// without trusting event text to name a subscription.
pub(crate) fn terminal_integration(
    registration: &Registration,
    text: &str,
    relayfile_path: Option<&str>,
) -> Option<(String, String, String)> {
    let event = IntegrationEvent::parse(text);
    if !event
        .provider
        .as_deref()
        .is_some_and(|provider| provider.eq_ignore_ascii_case("github"))
        || event.kind.as_deref() != Some("pull_request.closed")
    {
        return None;
    }
    let path: Vec<&str> = relayfile_path
        .or(event.path.as_deref())?
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    if path.len() < 6 || path[0] != "github" || path[1] != "repos" || path[4] != "pulls" {
        return None;
    }
    registration
        .integrations
        .iter()
        .flatten()
        .filter(|entry| entry.provider == "github" && entry.ready == Some(true))
        .find_map(|entry| {
            let glob: Vec<&str> = entry
                .path_glob
                .as_deref()?
                .split('/')
                .filter(|p| !p.is_empty())
                .collect();
            let same_pull = glob.len() == 7
                && glob[0] == "github"
                && glob[1] == "repos"
                && glob[2] == path[2]
                && glob[3] == path[3]
                && glob[4] == "pulls"
                && glob[5].chars().all(|c| c.is_ascii_digit())
                && glob[6] == "**"
                && (path[5] == glob[5]
                    || path[5]
                        .strip_prefix(glob[5])
                        .is_some_and(|suffix| suffix.starts_with("__")));
            same_pull.then(|| {
                (
                    entry.id.clone(),
                    entry.provider.clone(),
                    entry.resource.clone(),
                )
            })
        })
}

fn needs_cleanup(entry: &Integration) -> bool {
    entry.ready != Some(true) || entry.terminal == Some(true)
}

// Unknown legacy pending entries are not evidence of an ordinary unsubscribe.
// Explicit calls still work. A terminal provider event retains its existing
// cleanup path unless it was already captured as removal-origin work.
fn background_cleanup_allowed(entry: &Integration) -> bool {
    needs_cleanup(entry)
        && entry.removal_cleanup != Some(true)
        && (entry.removal_cleanup == Some(false) || entry.terminal == Some(true))
}

// A no-effect rollback restores ONLY this cleanup's exact entry. Lifecycle or
// title/policy changes may be concurrent; every identity/credential/route,
// invocation, alias, other integration and token still belongs to the caller.
fn rollback_unstarted_removal(
    store: &mut crate::relay::store::Store,
    expected: &Registration,
    token: Option<&Secret>,
    original: &Integration,
) -> Option<Registration> {
    let latest = store.registration_named(&expected.name)?.clone();
    let mut compared = latest.clone();
    compared.title = expected.title.clone();
    compared.archived_at = expected.archived_at.clone();
    compared.missing_since = expected.missing_since.clone();
    compared.reply_with_final_answer = expected.reply_with_final_answer;
    if compared != *expected || store.tokens.get(&expected.name) != token {
        return None;
    }
    // Restore exact prior provenance. Unknown legacy cleanup is not ordinary
    // background authority; a verified no-effect rollback must not grant it.
    let pending_entry = latest
        .integrations
        .iter()
        .flatten()
        .find(|i| i.id == original.id)?;
    let restored = pending_entry.rolled_back_to(original);
    let mut current = latest;
    let entry = current
        .integrations
        .as_mut()?
        .iter_mut()
        .find(|i| i.id == original.id)?;
    *entry = restored;
    // This snapshot passed the same fresh rollback comparison above. Carry
    // its permitted lifecycle/title/policy fields too, not a stale expected
    // row. Later mode/due/refusal checks still decide every removal effect.
    let progress = current.clone();
    store.update(current);
    Some(progress)
}

impl Core {
    /// Retries recovery records left by interrupted or failed setup/cleanup.
    /// This makes cleanup self-healing; a different unfinished resource never
    /// prevents a new subscription while this retry waits for a cloud service.
    pub(crate) async fn retry_unfinished_integrations(&self) {
        let pending: Vec<(String, String, String)> = self.store.read(|store| {
            store
                .registrations
                .iter()
                .flat_map(|registration| {
                    registration
                        .integrations
                        .iter()
                        .flatten()
                        .filter_map(|entry| {
                            background_cleanup_allowed(entry).then(|| {
                                (
                                    registration.name.clone(),
                                    entry.provider.clone(),
                                    entry.resource.clone(),
                                )
                            })
                        })
                })
                .collect()
        });
        for (name, provider, resource) in pending {
            if let Err(error) = self
                .unsubscribe_integration_kind(&name, &provider, &resource, true)
                .await
            {
                if error.data.kind != ErrorKind::Busy {
                    self.hub.activity(
                        crate::relay::state::Level::Warning,
                        format!(
                            "Will retry cleanup of @{name}'s {provider} subscription: {}",
                            error.message
                        ),
                    );
                }
            }
        }
    }

    /// The relayfile workspace an agent's integrations live in. Agent
    /// Relay's unified registry gives a workspace one id across Relaycast
    /// and relayfile, so it is the agent's Relaycast workspace.
    async fn relayfile_workspace(
        &self,
        registration: &Registration,
        key: &Secret,
    ) -> Result<String, RpcError> {
        match self
            .relaycast_workspace_id(&registration.base_url, key)
            .await
        {
            Ok(id) => Ok(id),
            Err(error) => {
                // Offline or refused: the account's own workspace, when this
                // agent was registered in it.
                let account = self.store.read(|s| {
                    s.cloud
                        .as_ref()
                        .filter(|cloud| &cloud.key == key)
                        .and_then(|cloud| {
                            cloud
                                .relayfile_workspace_id
                                .clone()
                                .or(cloud.workspace_id.clone())
                        })
                });
                account
                    .ok_or_else(|| relaycast(&error, "Could not look up this agent's workspace."))
            }
        }
    }

    /// A short-lived relayfile credential for `workspace`, minted by Cloud.
    async fn relayfile(&self, workspace: &str) -> Result<Relayfile, RpcError> {
        let body = self
            .plugins
            .cloud
            .request(
                "POST",
                format!("/workspaces/{}/relayfile/delegated-token", segment(workspace)),
                Some(json!({"agentName": "relay-desktop", "scopes": ["fs:read", "fs:write"]})),
            )
            .await
            .map_err(|error| match error {
                crate::relay::cloud_session::CloudError::Status {
                    status: 403 | 404, ..
                } => RpcError::new(
                    ErrorKind::CloudRefused,
                    "This agent's workspace isn't your current Agent Relay workspace. Switch to it in Agent Relay, or register the agent in your current workspace.",
                ),
                error => RpcError::cloud(&error),
            })?;
        let token = body["relayfileToken"].as_str().filter(|t| !t.is_empty());
        let base = body["relayfileUrl"].as_str().and_then(validated_base_url);
        let (Some(token), Some(base_url)) = (token, base) else {
            return Err(failed("Agent Relay did not return relayfile credentials."));
        };
        let issued = body["relayfileWorkspaceId"].as_str().unwrap_or(workspace);
        if issued != workspace {
            return Err(failed(
                "Agent Relay issued credentials for a different workspace than this agent's.",
            ));
        }
        Ok(Relayfile {
            base_url,
            token: Secret::new(token),
            workspace: workspace.into(),
        })
    }

    /// Waits for `provider` to be connected to the workspace, asking the UI
    /// once to open Agent Relay's connect page. Gives up after five minutes.
    async fn ensure_connected(&self, provider: &str, workspace: &str) -> Result<(), RpcError> {
        let connected = || async {
            let value = self
                .plugins
                .cloud
                .request(
                    "GET",
                    format!("/workspaces/{}/integrations", segment(workspace)),
                    None,
                )
                .await
                .map_err(|e| RpcError::cloud(&e))?;
            let rows = match &value {
                Value::Array(rows) => rows.clone(),
                _ => value["integrations"]
                    .as_array()
                    .or(value["data"].as_array())
                    .cloned()
                    .ok_or_else(|| failed("Unreadable integration list from Agent Relay."))?,
            };
            Ok::<bool, RpcError>(rows.iter().any(|row| {
                row["provider"].as_str().map(str::to_lowercase).as_deref() == Some(provider)
                    && CONNECTED.contains(
                        &row["status"]
                            .as_str()
                            .unwrap_or_default()
                            .to_lowercase()
                            .as_str(),
                    )
            }))
        };
        if connected().await? {
            return Ok(());
        }
        let body = self
            .plugins
            .cloud
            .request(
                "POST",
                format!(
                    "/workspaces/{}/integrations/connect-session",
                    segment(workspace)
                ),
                Some(json!({"allowedIntegrations": [provider]})),
            )
            .await
            .map_err(|e| RpcError::cloud(&e))?;
        let inner = body.get("data").filter(|d| d.is_object()).unwrap_or(&body);
        let link = inner["connectLink"]
            .as_str()
            .or(inner["url"].as_str())
            .filter(|link| link.starts_with("https://"))
            .ok_or_else(|| {
                failed(format!(
                    "Agent Relay did not return a link to connect {provider}."
                ))
            })?;
        self.hub.notify(
            &format!("Connect {provider}"),
            &format!("Finish connecting {provider} to Agent Relay in your browser."),
            Some(link),
        );
        for _ in 0..CONNECT_WAIT.as_secs() / CONNECT_POLL.as_secs() {
            tokio::time::sleep(CONNECT_POLL).await;
            if connected().await? {
                return Ok(());
            }
        }
        Err(RpcError::new(
            ErrorKind::Refused,
            format!("{provider} wasn't connected in time. Finish connecting it in the browser, then subscribe again."),
        ))
    }

    fn save_integration(&self, agent_id: &str, entry: &Integration) -> Result<(), RpcError> {
        self.store
            .update(|store| {
                let Some(registration) = store
                    .registrations
                    .iter()
                    .find(|r| r.agent_id == agent_id)
                    .cloned()
                else {
                    return false;
                };
                let mut updated = registration;
                let list = updated.integrations.get_or_insert_with(Vec::new);
                list.retain(|existing| existing.id != entry.id);
                list.push(entry.clone());
                store.update(updated);
                true
            })
            .map_err(|e| RpcError::store(&e))?
            .then_some(())
            .ok_or_else(|| {
                RpcError::new(
                    ErrorKind::NotFound,
                    "The agent was removed during integration setup.",
                )
            })
    }

    fn integration_target(&self, name: &str) -> Result<(Registration, Secret), RpcError> {
        let registration = self
            .store
            .read(|s| s.registration_named(name).cloned())
            .ok_or_else(|| {
                RpcError::new(
                    ErrorKind::NotFound,
                    format!("No agent named @{name} is on the relay from this computer."),
                )
            })?;
        let key = self.key_for(&registration).ok_or_else(|| {
            RpcError::new(
                ErrorKind::Refused,
                "This agent's Agent Relay workspace key is missing.",
            )
        })?;
        Ok((registration, key))
    }

    /// Subscribes the agent to a provider resource: `owner/repo` or
    /// `owner/repo#123` on GitHub, or an explicit `/<provider>/…` relayfile
    /// path.
    pub async fn subscribe_integration(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
    ) -> Result<IntegrationChange, RpcError> {
        self.subscribe_integration_events(name, provider, resource, &[])
            .await
    }

    /// Subscribe to exact normalized provider event names; empty keeps all events.
    pub async fn subscribe_integration_events(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
        event_types: &[String],
    ) -> Result<IntegrationChange, RpcError> {
        let event_types = normalize_event_types(provider, event_types)?;
        let resource = resource.trim();
        if !PROVIDERS.contains(&provider) || resource.is_empty() {
            return Err(RpcError::invalid_params(
                "Choose a provider and a resource.",
            ));
        }
        let glob = relayfile_glob(provider, resource).ok_or_else(|| {
            RpcError::invalid_params(if provider == "github" {
                "Enter a repository as owner/repo or owner/repo#123, e.g. acme/api#42.".to_string()
            } else {
                format!("For {provider}, enter a path such as /{provider}/…/**.")
            })
        })?;
        let (registration, key) = self.integration_target(name)?;
        event_filters::require_terminal_event(provider, &glob, &event_types)?;
        can_subscribe(&registration, provider, &glob)?;
        let workspace = self.relayfile_workspace(&registration, &key).await?;
        // Connecting the provider waits for the person in the browser (up to
        // minutes), so it runs before the agent is held: removing or
        // changing the agent meanwhile is not blocked behind it.
        self.ensure_connected(provider, &workspace).await?;
        let lock = self.target_locks.get(&registration.target.key());
        let (Ok(_changing), Ok(_integrating)) = (lock.try_lock(), self.integration_lock.try_lock())
        else {
            return Err(RpcError::new(
                ErrorKind::Busy,
                "Another integration or agent change is running.",
            ));
        };
        let held = registration;
        let (registration, key) = self.integration_target(name)?;
        if registration.agent_id != held.agent_id || registration.target != held.target {
            return Err(RpcError::new(
                ErrorKind::Busy,
                format!("@{name} changed while connecting {provider}. Subscribe again."),
            ));
        }
        can_subscribe(&registration, provider, &glob)?;
        self.finish_subscription(
            &registration,
            &key,
            SubscriptionIntent {
                provider: provider.into(),
                resource: resource.into(),
                workspace,
                glob,
                event_types,
            },
        )
        .await
    }

    /// Undoes every step of a subscription (or of an unfinished one),
    /// including steps whose answer was lost. On failure the recovery
    /// record is kept, so cleaning up again continues where this stopped.
    pub async fn unsubscribe_integration(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
    ) -> Result<IntegrationChange, RpcError> {
        self.unsubscribe_integration_kind(name, provider, resource, false)
            .await
    }

    pub(crate) async fn unsubscribe_terminal_integration(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
    ) -> Result<IntegrationChange, RpcError> {
        self.unsubscribe_integration_kind(name, provider, resource, true)
            .await
    }

    async fn unsubscribe_integration_kind(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
        background: bool,
    ) -> Result<IntegrationChange, RpcError> {
        let resource = resource.trim();
        let (registration, _) = self.integration_target(name)?;
        let lock = self.target_locks.get(&registration.target.key());
        let (Ok(_changing), Ok(_integrating)) = (lock.try_lock(), self.integration_lock.try_lock())
        else {
            return Err(RpcError::new(
                ErrorKind::Busy,
                "Another integration or agent change is running.",
            ));
        };
        // Read again under the lock: a change that finished meanwhile is
        // what this undoes.
        let held = registration;
        let (registration, _) = self.integration_target(name)?;
        if registration.target != held.target {
            return Err(RpcError::new(
                ErrorKind::Busy,
                format!("@{name} changed meanwhile. Try again."),
            ));
        }
        // Boxed: the cleanup's state lives on the heap, so every caller up to
        // the outbound router (one future per request) stays small.
        Box::pin(
            self.unsubscribe_integration_held_origin(
                name, provider, resource, false, None, background,
            ),
        )
        .await
    }

    /// [`Core::unsubscribe_integration`] for a caller that already holds the
    /// agent's target lock and the integration lock (agent removal).
    ///
    /// `agent_leaving`: the agent itself is deleted from Relaycast next,
    /// which ends its channel memberships, so its integration channel is
    /// not left with the agent's own token. That token may already be
    /// revoked while the workspace key still works; leaving with it would
    /// fail on every pass and the agent could never be removed.
    pub(crate) async fn unsubscribe_integration_held(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
        agent_leaving: bool,
    ) -> Result<IntegrationChange, RpcError> {
        self.unsubscribe_integration_held_checked(name, provider, resource, agent_leaving, None)
            .await
    }

    // A removal caller carries its mode-specific eligibility decision through
    // discovery. The synchronous preflight is re-run immediately before EVERY
    // destructive request; it is not held across the remote await.
    pub(crate) async fn unsubscribe_integration_held_checked(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
        agent_leaving: bool,
        removal_check: Option<IntegrationRemovalCheck<'_>>,
    ) -> Result<IntegrationChange, RpcError> {
        self.unsubscribe_integration_held_origin(
            name,
            provider,
            resource,
            agent_leaving,
            removal_check,
            false,
        )
        .await
    }

    async fn unsubscribe_integration_held_origin(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
        agent_leaving: bool,
        mut removal_check: Option<IntegrationRemovalCheck<'_>>,
        background: bool,
    ) -> Result<IntegrationChange, RpcError> {
        let resource = resource.trim();
        let (registration, key) = self.integration_target(name)?;
        let registration = decoded_integration_owner(registration, &self.machine_prefix);
        if let Some(check) = removal_check.as_ref() {
            let expected = decoded_integration_owner(check.expected.clone(), &self.machine_prefix);
            if registration != expected {
                return Err(RpcError::new(ErrorKind::Busy,
                    "The captured integration removal owner changed before cleanup; its current metadata was kept."));
            }
            // Revalidate mode/due/refusal after waiting for integration_lock,
            // before any pending-entry metadata save or delegated credential.
            (check.before_delete)(&registration, &key)?;
        }
        // The same subscription may be named another way than it was made:
        // `owner/repo#123` and that pull request's address are one resource.
        let glob = relayfile_glob(provider, resource);
        let Some(entry) = registration
            .integrations
            .iter()
            .flatten()
            .find(|i| {
                i.provider == provider
                    && (i.resource == resource
                        || i.path_glob.as_deref() == Some(resource)
                        || (glob.is_some() && i.path_glob == glob))
            })
            .cloned()
        else {
            return Ok(IntegrationChange {
                subscribed: false,
                event_types: Vec::new(),
                provider: provider.into(),
                resource: resource.into(),
                path_glob: None,
                already_unsubscribed: true,
            });
        };
        // Capture the owner BEFORE any remote await. Mark only the exact
        // sampled entry pending in the same fresh decision, so a cached save
        // cannot overwrite a concurrently replaced/edited registration.
        let removal_origin = removal_check.is_some();
        let (expected_current, leave_token) = self.store.update_current(|store| {
            let token = store.tokens.get(name).cloned();
            let mut rows = store.registrations.iter_mut().filter(|r| r.name == registration.name);
            let latest = rows.next()?;
            if rows.next().is_some() || *latest != registration {
                return None;
            }
            let list = latest.integrations.as_mut()?;
            let current_entry = list.iter_mut().find(|i| i.id == entry.id)?;
            if *current_entry != entry || (background && !background_cleanup_allowed(current_entry)) {
                return None;
            }
            if removal_origin {
                current_entry.hold_for_removal();
            } else {
                // Keep rollback lineage independently of later explicit
                // unsubscribe readiness, including stale pre-hold handles.
                current_entry.begin_unsubscribe();
            }
            Some((latest.clone(), token))
        }).map_err(|e| RpcError::store(&e))?.ok_or_else(|| RpcError::new(
            ErrorKind::Busy, "The integration's registration changed before cleanup. Inspect its current identity and retry."))?;
        if let Some(check) = removal_check.as_mut() {
            *check.progress = Some(expected_current.clone());
        }
        let mut may_have_effect = false;
        let result = async {
        let files = self.relayfile(&entry.workspace_id).await?;
        let base = &registration.base_url;
        let agent_id = &registration.agent_id;
        let channel_name = registration
            .integration_channel_name
            .clone()
            .unwrap_or_else(|| format!("agent-events-{agent_id}"));
        // Lists recover creates whose answer or local save was lost.
        if let Some(check) = removal_check.as_ref() {
            (check.before_delete)(&expected_current, &key)?;
        }
        let cloud_rows = files.subscriptions().await?;
        if let Some(check) = removal_check.as_ref() {
            (check.before_delete)(&expected_current, &key)?;
        }
        let http = sdk_gaps::http(base, &key)
            .map_err(|e| relaycast(&e, "Cleanup could not reach Agent Relay."))?;
        let hooks = sdk_gaps::list_webhooks(&http)
            .await
            .map_err(|e| removal_relaycast_error(&mut removal_check, &key, &e, "Cleanup could not read the workspace's webhooks."))?;
        if let Some(check) = removal_check.as_ref() {
            (check.before_delete)(&expected_current, &key)?;
        }
        let outbound = client::list_subscriptions(base, &key)
            .await
            .map_err(|e| removal_relaycast_error(&mut removal_check, &key, &e, "Cleanup could not read the workspace's subscriptions."))?;
        let mut cloud_ids: HashSet<String> = cloud_rows
            .iter()
            .filter(|row| {
                entry.inbound_url.is_some() && row["url"].as_str() == entry.inbound_url.as_deref()
            })
            .filter_map(row_id)
            .collect();
        cloud_ids.extend(entry.cloud_subscription_id.clone());
        for id in &cloud_ids {
            if let Some(check) = removal_check.as_ref() {
                (check.before_delete)(&expected_current, &key)?;
            }
            may_have_effect = true; // BEFORE transport, including lost/failed responses
            files.delete_subscription(id).await?;
        }
        let mut outbound_ids: HashSet<String> = outbound
            .iter()
            .filter(|s| {
                entry.writeback_url.is_some()
                    && Some(s.url.as_str()) == entry.writeback_url.as_deref()
            })
            .map(|s| s.id.clone())
            .collect();
        outbound_ids.extend(entry.subscription_id.clone());
        for id in &outbound_ids {
            if let Some(check) = removal_check.as_ref() {
                (check.before_delete)(&expected_current, &key)?;
            }
            may_have_effect = true; // BEFORE transport, including lost/failed responses
            let removed = if removal_check.is_some() {
                client::delete_once(
                    base,
                    &key,
                    &format!("/v1/subscriptions/{}", sdk_gaps::segment(id)),
                )
                .await
            } else {
                client::delete_subscription(base, &key, id).await
            };
            removed.map_err(|e| removal_relaycast_error(&mut removal_check, &key, &e, "Could not remove the reply subscription."))?;
        }
        // Subscriptions made by earlier versions also created a Relaycast
        // webhook per subscription.
        let mut hook_ids: HashSet<String> = hooks
            .iter()
            .filter(|hook| hook.name == entry.webhook_name())
            .map(|hook| hook.id.clone())
            .collect();
        hook_ids.extend(entry.webhook_id.clone());
        for id in &hook_ids {
            if let Some(check) = removal_check.as_ref() {
                (check.before_delete)(&expected_current, &key)?;
            }
            may_have_effect = true; // BEFORE transport, including lost/failed responses
            let removed = if removal_check.is_some() {
                client::delete_once(
                    base,
                    &key,
                    &format!("/v1/webhooks/{}", sdk_gaps::segment(id)),
                )
                .await
            } else {
                client::delete_webhook(base, &key, id).await
            };
            removed.map_err(|e| removal_relaycast_error(&mut removal_check, &key, &e, "Could not remove the integration webhook."))?;
        }
        // Results are progress for the pre-effect owner, not permission to
        // adopt whichever row a concurrent refresh happens to expose now.
        let mut current = expected_current.clone();
        if let Some(list) = current.integrations.as_mut() {
            list.retain(|i| i.id != entry.id);
        }
        // Store merges canonicalize an empty integration list to None.
        // Carry that same OWN cleanup progress into the next exact fence.
        if !current.has_integrations() {
            current.integrations = None;
        }
        // The shared channel stays while anything else still posts into it.
        let others_use_channel =
            current
                .integration_channel_id
                .as_ref()
                .is_some_and(|channel_id| {
                    let marker = format!("/inbound/{}/{channel_id}", entry.workspace_id);
                    cloud_rows.iter().any(|row| {
                        let (Some(url), Some(id)) = (row["url"].as_str(), row_id(row)) else {
                            return false;
                        };
                        Some(url) != entry.inbound_url.as_deref()
                            && !cloud_ids.contains(&id)
                            && url.contains(&marker)
                    })
                });
        if !current.has_integrations() && !others_use_channel && !agent_leaving {
            // Never borrow a replacement owner's freshly observed token.
            // Revalidate the original row/token before this additional remote
            // effect; this is a local preflight, not a server-side CAS.
            let unchanged = self
                .store
                .update_current(|store| {
                    let mut rows = store
                        .registrations
                        .iter()
                        .filter(|r| r.name == expected_current.name);
                    rows.next() == Some(&expected_current)
                        && rows.next().is_none()
                        && store.tokens.get(name) == leave_token.as_ref()
                })
                .map_err(|e| RpcError::store(&e))?;
            if !unchanged {
                return Err(RpcError::new(ErrorKind::Busy,
                    "Integration cleanup reached a changed registration; remote resources may already be removed. Inspect the current identity before retrying."));
            }
            let token = leave_token.as_ref().ok_or_else(|| {
                RpcError::new(
                    ErrorKind::Refused,
                    "The agent's token is missing; could not leave its integration channel.",
                )
            })?;
            may_have_effect = true; // BEFORE transport, including lost/failed responses
            client::leave_channel(base, token, &channel_name)
                .await
                .map_err(|e| relaycast(&e, "Could not leave the integration channel."))?;
            // Keep the reserved channel identity as a routing tombstone: queue
            // reads already in flight (and later leftover pages) must still
            // take integration admission rather than ordinary post batching.
            // A new subscription always calls subscription_channel again to
            // verify/rejoin membership before marking its filter ready.
            current.integration_channel_name = Some(channel_name);
            current.integrations = None;
        }
        let saved = self
            .store
            .update_current(|store| {
                // There is no metadata left to change for an already-absent agent.
                // Only a leaving caller may complete this no-op; any related
                // current identity remains a refusal, never a recreated old row.
                // Later removal/teardown still performs its own fresh decision.
                let confirmed_absence = agent_leaving
                    && !store.registrations.iter().any(|r| {
                        r.name == expected_current.name
                            || r.agent_id == expected_current.agent_id
                            || r.target == expected_current.target
                    });
                let mut rows = store
                    .registrations
                    .iter_mut()
                    .filter(|r| r.name == expected_current.name);
                let Some(latest) = rows.next() else {
                    return confirmed_absence;
                };
                if rows.next().is_some()
                    || *latest != expected_current
                    || store.tokens.get(name) != leave_token.as_ref()
                {
                    return false;
                }
                // Only this cleanup's metadata progress, never a stale full row.
                latest.integrations = current.integrations.clone();
                latest.integration_channel_name = current.integration_channel_name.clone();
                true
            })
            .map_err(|e| RpcError::store(&e))?;
        if !saved {
            return Err(RpcError::new(ErrorKind::Busy,
                "Integration cleanup reached a changed registration; its current state was kept. Remote resources may already be removed; inspect the current identity before retrying."));
        }
        if let Some(check) = removal_check.as_mut() {
            *check.progress = Some(current.clone());
        }
        self.hub.invalidated(Listing::Agents);
        Ok(IntegrationChange {
            subscribed: false,
            event_types: entry.effective_event_types().to_vec(),
            provider: provider.into(),
            resource: resource.into(),
            path_glob: None,
            already_unsubscribed: false,
        })
        }.await;
        if removal_origin && result.is_err() && !may_have_effect {
            // This is a local no-transport observation, not inferred from
            // HTTP failure. A saved marker survives any ambiguous effect.
            let restored = self
                .store
                .update_current(|store| {
                    rollback_unstarted_removal(
                        store,
                        &expected_current,
                        leave_token.as_ref(),
                        &entry,
                    )
                })
                .map_err(|error| RpcError::store(&error))?;
            // A compare miss preserves the original cleanup error; a failed
            // Store transaction above must stop teardown rather than masquerade
            // as a refused subscription whose cleanup may be skipped.
            if let (Some(progress), Some(check)) = (restored, removal_check.as_mut()) {
                *check.progress = Some(progress);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // InjectableIntegrationTests.testRecoveryURLsPreserveRouteAndRejectUnsafeOrigins.
    #[test]
    fn attempt_urls_keep_the_route_and_refuse_unsafe_origins() {
        let one = attempt_url(
            "https://example.com/inbound?path_glob=%2Fgithub%2F**",
            "one",
        )
        .unwrap();
        let two = attempt_url(
            "https://example.com/inbound?path_glob=%2Fgithub%2F**",
            "two",
        )
        .unwrap();
        assert_ne!(one, two);
        let parsed = Url::parse(&one).unwrap();
        let pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        assert!(pairs.contains(&("path_glob".into(), "/github/**".into())));
        assert!(pairs.contains(&("desktopSubscription".into(), "one".into())));
        assert_eq!(attempt_url("http://example.com", "one"), None);
        assert_eq!(
            attempt_url("https://user:password@example.com", "one"),
            None
        );
    }

    #[test]
    fn a_closed_or_merged_pull_expires_only_its_numeric_subscription() {
        let mut registration: Registration = serde_json::from_value(json!({
            "name": "reviewer",
            "agentID": "agent_1",
            "target": {"kind": "codex", "id": "s1"},
            "title": "reviewer",
            "baseURL": "https://relay.example",
            "registeredAt": "2026-10-01T00:00:00Z",
            "integrations": []
        }))
        .unwrap();
        let mut pull = Integration::new("github", "acme/api#42", "rw_1");
        pull.path_glob = Some("/github/repos/acme/api/pulls/42/**".into());
        pull.ready = Some(true);
        let pull_id = pull.id.clone();
        let mut repository = Integration::new("github", "acme/api", "rw_1");
        repository.path_glob = Some("/github/repos/acme/api/**".into());
        repository.ready = Some(true);
        registration.integrations = Some(vec![pull, repository]);

        assert_eq!(
            terminal_integration(
                &registration,
                "Github pull_request.closed\nRelayfile path: /github/repos/acme/api/pulls/42__done/meta.json",
                None
            ),
            Some((pull_id.clone(), "github".into(), "acme/api#42".into()))
        );
        assert_eq!(
            terminal_integration(
                &registration,
                "Github pull_request_review.submitted\nRelayfile path: /github/repos/acme/api/reviews/1.json",
                None
            ),
            None
        );
        assert_eq!(
            terminal_integration(
                &registration,
                "Github pull_request.closed\nMerged",
                Some("/github/repos/acme/api/pulls/42__done/meta.json")
            ),
            Some((pull_id, "github".into(), "acme/api#42".into()))
        );

        registration.integrations.as_mut().unwrap()[0].ready = Some(false);
        assert!(can_subscribe(
            &registration,
            "github",
            "/github/repos/acme/api/pulls/43/**"
        )
        .is_ok());
        assert_eq!(
            can_subscribe(
                &registration,
                "github",
                "/github/repos/acme/api/pulls/42/**"
            )
            .unwrap_err()
            .data
            .kind,
            ErrorKind::Refused
        );
        registration.integrations.as_mut().unwrap()[0].ready = Some(true);
        registration.integrations.as_mut().unwrap()[0].terminal = Some(true);
        assert!(needs_cleanup(
            &registration.integrations.as_ref().unwrap()[0]
        ));
    }
}

#[cfg(test)]
mod removal_marker_tests {
    use super::*;
    #[test]
    fn n6_background_cleanup_never_adopts_removal_or_unknown_legacy_work() {
        for marker in [None, Some(false), Some(true)] {
            for terminal in [false, true] {
                let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
                entry.ready = Some(false);
                entry.removal_cleanup = marker;
                entry.terminal = terminal.then_some(true);
                assert_eq!(
                    background_cleanup_allowed(&entry),
                    marker != Some(true) && (marker == Some(false) || terminal)
                );
                entry.ready = Some(true);
                entry.terminal = None;
                assert!(!background_cleanup_allowed(&entry));
            }
        }
    }
    #[test]
    fn n6_zero_effect_rollback_is_entry_exact_and_never_relabels_owner_or_credentials() {
        use crate::relay::store::StoreHandle;
        for changed in [
            "archival",
            "missing",
            "policy",
            "title",
            "none",
            "agent",
            "key",
            "control",
            "target",
            "entry",
            "invocation",
            "token",
        ] {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("store.json");
            let handle = StoreHandle::open(path.clone(), "fixture");
            let mut original = Integration::new("github", "owner/repo", "rw_fixture");
            original.ready = Some(true);
            let mut owner:Registration=serde_json::from_value(json!({"name":"worker","agentID":"owner","baseURL":"https://relay.test","workspaceKey":"rk_fixture","target":{"kind":"codex","id":"session"},"registeredAt":"2026-12-03T00:00:00Z","machinePrefix":"fixture","archivedAt":"2026-12-03T00:00:00Z"})).unwrap();
            owner.integrations = Some(vec![original.clone()]);
            let token = Secret::new("at_fixture");
            handle
                .update_current(|s| s.add(owner.clone(), token.clone()))
                .unwrap();
            let pending = handle
                .update_current(|s| {
                    let r = s
                        .registrations
                        .iter_mut()
                        .find(|r| r.name == "worker")
                        .unwrap();
                    let e = &mut r.integrations.as_mut().unwrap()[0];
                    e.ready = Some(false);
                    e.removal_cleanup = Some(true);
                    r.clone()
                })
                .unwrap();
            let other = StoreHandle::open(path.clone(), "fixture");
            other
                .update_current(|s| {
                    let r = &mut s.registrations[0];
                    match changed {
                        "archival" => r.archived_at = None,
                        "missing" => r.missing_since = Some("2026-12-03T00:00:00Z".into()),
                        "invocation" => r.spawn = Some(serde_json::from_value(json!({"nodeID":"n","nodeName":"fixture","invocationID":"new-invocation","harness":"codex"})).unwrap()),
                        "policy" => r.reply_with_final_answer = Some(false),
                        "title" => r.title = "new title".into(),
                        "agent" => r.agent_id = "replacement".into(),
                        "key" => r.workspace_key = Some(Secret::new("rk_other")),
                        "control" => r.control_url = Some("https://other.test".into()),
                        "target" => r.target.id = "other-session".into(),
                        "entry" => {
                            r.integrations.as_mut().unwrap()[0].subscription_id =
                                Some("other-resource".into())
                        }
                        "token" => {
                            s.tokens.insert("worker".into(), Secret::new("at_other"));
                        }
                        _ => {}
                    }
                })
                .unwrap();
            let before = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
            let restored = handle
                .update_current(|s| {
                    rollback_unstarted_removal(s, &pending, Some(&token), &original)
                })
                .unwrap();
            let allowed = matches!(
                changed,
                "archival" | "missing" | "policy" | "title" | "none"
            );
            assert_eq!(restored.is_some(), allowed, "{changed}");
            let after = StoreHandle::open(path, "fixture").read(Clone::clone);
            if allowed {
                let mut expected = before;
                let restored_entry = &after.registrations[0].integrations.as_ref().unwrap()[0];
                assert!(
                    restored_entry.removal_cleanup_revision.is_some(),
                    "successful rollback keeps merge lineage"
                );
                let mut expected_entry = original.clone();
                expected_entry.removal_cleanup_revision =
                    restored_entry.removal_cleanup_revision.clone();
                expected.registrations[0].integrations = Some(vec![expected_entry]);
                assert_eq!(after.registrations, expected.registrations);
                assert_eq!(after.tokens, expected.tokens);
                assert_eq!(
                    restored.as_ref(),
                    after.registrations.first(),
                    "{changed}: returned rollback progress is the actual restored current row"
                );
            } else {
                assert_eq!(after.registrations, before.registrations);
                assert_eq!(after.tokens, before.tokens);
            }
        }
    }
}

#[cfg(test)]
mod n10_rollback_unknown_tests {
    use super::*;
    #[test]
    fn n10_zero_effect_rollback_never_grants_background_authority_to_unknown_provenance() {
        use crate::relay::store::{Store, StoreHandle};
        for marker in [None, Some(false)] {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("store.json");
            let h = StoreHandle::open(path.clone(), "fixture");
            let mut entry = Integration::new("github", "owner/repo", "rw_fixture");
            entry.ready = Some(false);
            entry.removal_cleanup = marker;
            let mut owner:Registration=serde_json::from_value(json!({"name":"worker","agentID":"owner","baseURL":"https://relay.test","target":{"kind":"codex","id":"session"},"registeredAt":"2026-12-03T00:00:00Z","machinePrefix":"fixture"})).unwrap();
            owner.integrations = Some(vec![entry.clone()]);
            let token = Secret::new("at_fixture");
            h.update_current(|s| s.add(owner.clone(), token.clone()))
                .unwrap();
            let pending = h
                .update_current(|s| {
                    let r = &mut s.registrations[0];
                    r.integrations.as_mut().unwrap()[0].removal_cleanup = Some(true);
                    r.clone()
                })
                .unwrap();
            let during = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
            let progress = h
                .update_current(|s| rollback_unstarted_removal(s, &pending, Some(&token), &entry))
                .unwrap()
                .unwrap();
            let after = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
            assert_eq!(after.registrations[0], progress);
            let mut restored_entry =
                after.registrations[0].integrations.as_ref().unwrap()[0].clone();
            assert!(restored_entry.removal_cleanup_revision.take().is_some());
            assert_eq!(restored_entry, entry);
            assert_eq!(background_cleanup_allowed(&entry), marker == Some(false));
            // A stale row cannot resurrect the successfully rolled-back
            // hold, or turn unknown provenance into ordinary background work.
            let mut stale = during.clone();
            stale.registrations[0].title = "late edit".into();
            for reverse in [false, true] {
                let merged = if reverse {
                    Store::merged(&during, &after, &stale)
                } else {
                    Store::merged(&during, &stale, &after)
                };
                let actual = &merged.registrations[0].integrations.as_ref().unwrap()[0];
                assert_eq!(actual.removal_cleanup, marker);
                assert_eq!(actual.ready, entry.ready);
                if marker.is_none() {
                    assert!(!background_cleanup_allowed(actual));
                } else {
                    assert!(background_cleanup_allowed(actual));
                }
            }
        }
    }
}

#[cfg(test)]
mod n10_pending_cleanup_guidance_tests {
    use super::*;
    #[test]
    fn n10_subscribe_guidance_distinguishes_deferred_cleanup_from_real_background_retry() {
        for marker in [None, Some(false), Some(true)] {
            for terminal in [false, true] {
                let mut row:Registration=serde_json::from_value(json!({"name":"worker","agentID":"owner","baseURL":"https://relay.test","target":{"kind":"codex","id":"session"},"registeredAt":"2026-12-03T00:00:00Z"})).unwrap();
                let mut e = Integration::new("github", "owner/repo", "rw_fixture");
                e.path_glob = Some("/github/repos/owner/repo/**".into());
                e.ready = Some(false);
                e.removal_cleanup = marker;
                e.terminal = terminal.then_some(true);
                row.integrations = Some(vec![e]);
                let error =
                    can_subscribe(&row, "github", "/github/repos/owner/repo/**").unwrap_err();
                assert_eq!(error.data.kind, ErrorKind::Refused);
                if marker == Some(false) || (terminal && marker != Some(true)) {
                    assert!(error.message.contains("Try again shortly"));
                } else {
                    assert!(error.message.contains("Explicitly unsubscribe"));
                    assert!(!error.message.contains("Try again shortly"));
                }
            }
        }
    }
}

#[cfg(test)]
mod n7_rollback_lineage_tests {
    use super::*;
    use crate::relay::store::{Store, StoreHandle};

    #[test]
    fn n7_legacy_rollback_survives_stale_save_but_never_clears_a_later_removal() {
        for ready in [false, true] {
            for marker in [None, Some(false)] {
                let home = tempfile::tempdir().unwrap();
                let path = home.path().join("store.json");
                let first = StoreHandle::open(path.clone(), "fixture");
                let mut original = Integration::new("github", "owner/repo", "rw_fixture");
                original.ready = Some(ready);
                original.removal_cleanup = marker;
                let mut row: Registration = serde_json::from_value(json!({"name":"worker","agentID":"owner","baseURL":"https://relay.test","target":{"kind":"codex","id":"session"},"registeredAt":"2026-12-04T00:00:00Z","machinePrefix":"fixture"})).unwrap();
                row.integrations = Some(vec![original.clone()]);
                let token = Secret::new("at_fixture");
                first.update_current(|s| s.add(row, token.clone())).unwrap();
                let pending = first
                    .update_current(|s| {
                        s.registrations[0].integrations.as_mut().unwrap()[0].hold_for_removal();
                        s.registrations[0].clone()
                    })
                    .unwrap();
                let stale = StoreHandle::open(path.clone(), "fixture");
                let during = stale.read(Clone::clone);
                first
                    .update_current(|s| {
                        rollback_unstarted_removal(s, &pending, Some(&token), &original)
                    })
                    .unwrap()
                    .unwrap();
                let rolled_back = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
                stale
                    .update(|s| s.registrations[0].title = "stale held metadata".into())
                    .unwrap();
                let restored = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
                let e = &restored.registrations[0].integrations.as_ref().unwrap()[0];
                assert_eq!((e.removal_cleanup, e.ready), (marker, Some(ready)));
                assert_eq!(
                    background_cleanup_allowed(e),
                    !ready && marker == Some(false)
                );
                assert_ne!(e.removal_cleanup, Some(true), "same hold cannot resurrect");
                // A genuinely later hold gets a new lineage. Even a writer
                // replaying the prior successful rollback cannot erase it.
                first
                    .update_current(|s| {
                        s.registrations[0].integrations.as_mut().unwrap()[0].hold_for_removal()
                    })
                    .unwrap();
                let held_again = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
                assert_ne!(
                    held_again.registrations[0].integrations.as_ref().unwrap()[0]
                        .removal_cleanup_revision,
                    rolled_back.registrations[0].integrations.as_ref().unwrap()[0]
                        .removal_cleanup_revision
                );
                stale
                    .update(|s| {
                        s.registrations[0].integrations =
                            rolled_back.registrations[0].integrations.clone();
                        s.registrations[0].title = "stale rollback metadata".into();
                    })
                    .unwrap();
                let reopened = StoreHandle::open(path.clone(), "fixture").read(Clone::clone);
                assert_eq!(
                    reopened.registrations[0].integrations,
                    held_again.registrations[0].integrations
                );
                for reverse in [false, true] {
                    let merged = if reverse {
                        Store::merged(&during, &held_again, &rolled_back)
                    } else {
                        Store::merged(&during, &rolled_back, &held_again)
                    };
                    assert_eq!(
                        merged.registrations[0].integrations,
                        held_again.registrations[0].integrations
                    );
                    let mut retired = rolled_back.clone();
                    retired.registrations[0].integrations = None;
                    let retired_merge = if reverse {
                        Store::merged(&during, &held_again, &retired)
                    } else {
                        Store::merged(&during, &retired, &held_again)
                    };
                    assert!(retired_merge.registrations[0].integrations.is_none());
                }
                // Coexisting foreign owner carries a real rollback of the
                // same entry ID, but cannot donate it to the positively kept
                // owner's current hold. Both sides edit metadata (full merge).
                let mut with_foreign = held_again.clone();
                let mut foreign = rolled_back.registrations[0].clone();
                foreign.name = "foreign-worker".into();
                foreign.agent_id = "foreign-actor".into();
                foreign.target.id = "foreign-session".into();
                foreign.integrations = during.registrations[0].integrations.clone();
                with_foreign.registrations.push(foreign);
                let mut donor = with_foreign.clone();
                donor.registrations[1].integrations =
                    rolled_back.registrations[0].integrations.clone();
                donor.registrations[0].title = "donor-side metadata".into();
                let mut omitted = with_foreign.clone();
                let omission = &mut omitted.registrations[0].integrations.as_mut().unwrap()[0];
                omission.removal_cleanup = None;
                omission.removal_cleanup_revision = None;
                omitted.registrations[1].title = "omission-side metadata".into();
                for reverse in [false, true] {
                    let merged = if reverse {
                        Store::merged(&with_foreign, &omitted, &donor)
                    } else {
                        Store::merged(&with_foreign, &donor, &omitted)
                    };
                    let owner = merged
                        .registration_named("worker")
                        .expect("live original owner retained");
                    assert_eq!(owner.agent_id, "owner");
                    assert_eq!(owner.integrations, held_again.registrations[0].integrations);
                    let donor = merged
                        .registration_named("foreign-worker")
                        .expect("coexisting donor retained");
                    assert_eq!(donor.agent_id, "foreign-actor");
                    assert_eq!(
                        donor.integrations,
                        rolled_back.registrations[0].integrations
                    );
                }
            }
        }
    }
}
