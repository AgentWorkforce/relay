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

mod cleanup;
mod create;
mod event_filters;
mod relayfile;
mod relayfile_error;
#[cfg(test)]
use cleanup::needs_cleanup;
use create::SubscriptionIntent;
pub(crate) use event_filters::normalize_event_types;
use relayfile::{row_id, Relayfile};
pub(crate) use relayfile_error::retry_after_seconds;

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

/// Refuses a subscription the agent cannot take now.
fn can_subscribe(registration: &Registration, provider: &str, glob: &str) -> Result<(), RpcError> {
    let existing = registration.integrations.as_deref().unwrap_or_default();
    if existing.iter().any(|i| {
        i.provider == provider && i.path_glob.as_deref() == Some(glob) && i.ready != Some(true)
    }) {
        return Err(RpcError::new(
            ErrorKind::Refused,
            "That subscription is still being cleaned up. Try again shortly.",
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

fn matches_pull_glob(path: &[&str], entry: &Integration) -> bool {
    let Some(raw) = entry.path_glob.as_deref() else {
        return false;
    };
    let glob: Vec<&str> = raw.split('/').filter(|p| !p.is_empty()).collect();
    glob.len() == 7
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
                .is_some_and(|suffix| suffix.starts_with("__")))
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
            matches_pull_glob(&path, entry).then(|| {
                (
                    entry.id.clone(),
                    entry.provider.clone(),
                    entry.resource.clone(),
                )
            })
        })
}

impl Core {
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

    /// Answers one request with `reply`.
    fn answer_once(reply: String) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            stream.write_all(reply.as_bytes()).unwrap();
        });
        (base, server)
    }

    fn relayfile(base_url: String) -> Relayfile {
        Relayfile {
            base_url,
            token: Secret::new("synthetic-token"),
            workspace: "ws_1".into(),
        }
    }

    /// An Access login redirect or block page stops a subscription delete
    /// with a retryable error naming Access, so cleanup keeps it.
    #[tokio::test]
    async fn an_access_block_keeps_the_relayfile_subscription_for_retry() {
        let page = include_str!("../../tests/fixtures/cloudflare-access/403-head.html");
        for reply in [
            "HTTP/1.1 302 Found\r\nLocation: /cdn-cgi/access/login/site\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            format!(
                "HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                page.len()
            ),
            // The page's start, then the connection closes before its
            // declared length: the block is still recognized.
            format!(
                "HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                page.len() + 4096
            ),
        ] {
            let (base, server) = answer_once(reply);
            let error = relayfile(base).delete_subscription("sub_1").await.unwrap_err();
            server.join().unwrap();
            assert_eq!(error.data.kind, ErrorKind::CloudFailed);
            assert!(error.data.retryable);
            assert!(
                error.message.starts_with("blocked by Cloudflare Access"),
                "{}",
                error.message
            );
        }
    }

    /// A redirect that is not Access's is read as an answer, as before.
    #[tokio::test]
    async fn another_redirect_is_read_as_an_answer_as_before() {
        let (base, server) = answer_once(
            "HTTP/1.1 302 Found\r\nLocation: https://elsewhere.example.test/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        );
        let result = relayfile(base)
            .call("DELETE", "/webhooks/sub_1".into(), None)
            .await;
        server.join().unwrap();
        assert_eq!(result.unwrap(), Value::Null);
    }
}
