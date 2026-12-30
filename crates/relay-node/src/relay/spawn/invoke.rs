//! Answering the node's invocations: spawning an agent here, or releasing
//! one, with the result Relaycast passes back to Cloud.

use super::actions::CompletedSpawn;
use super::completions::{self, Scope};
use super::node::NodeLink;
use super::wire::{self, HarnessId, SpawnRequest};
use crate::relay::daemon::Core;
use crate::relay::state::Level;
use crate::relay::workspace::Secret;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

mod claimed;
mod error;
mod launching;
use error::refusal;
pub(super) use error::SpawnError;

pub(super) const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);

// A timed-out filesystem call cannot be cancelled. Its permit stays with the
// worker until it finishes, so retries cannot fill Tokio's blocking pool.
static DIRECTORY_CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// Relaycast's refusal of `agent.register`, as Cloud reads it.
pub(super) fn register_error(code: &str, message: &str) -> String {
    match code {
        "agent_already_exists" | "agent_name_in_use" => {
            format!("spawn_agent_name_in_use: {message}")
        }
        "node_capacity_exceeded" => format!("spawn_capacity_exceeded: {message}"),
        _ => format!("spawn_failed: {message}"),
    }
}

impl Core {
    pub(super) async fn answer_spawn(
        self: Arc<Core>,
        link: NodeLink,
        mut request: SpawnRequest,
    ) -> Value {
        // Taken out of the request at once: it is presented to relaygate
        // once, by the launch, and kept nowhere else.
        let mut launch_credential = request.launch_credential.take();
        self.hub.activity(
            Level::Info,
            format!(
                "Agent Relay received spawn {} for @{} ({}) on {}.",
                request.invocation_id, request.name, request.harness, link.node.node_name
            ),
        );
        let result = self
            .spawn_agent(&link, &request, &mut launch_credential)
            .await;
        drop(launch_credential);
        match result {
            Ok(output) => wire::action_output(&request.invocation_id, output),
            Err(error) => {
                if let Some(cleanup) = self.ledger().lock().failed.get_mut(&request.invocation_id) {
                    if cleanup.error.is_none()
                        && cleanup.intent.name == request.name
                        && cleanup.intent.harness == request.harness
                    {
                        cleanup.error = Some(error.clone());
                    }
                }
                let message = format!(
                    "Agent Relay could not spawn @{} here (invocation {}): {}",
                    request.name,
                    request.invocation_id,
                    error.text()
                );
                crate::relay::diagnostics::write(format_args!("{message}"));
                self.hub.activity(Level::Warning, message);
                error.result(&request.invocation_id, &link)
            }
        }
    }

    fn harness_unavailable(
        &self,
        link: &NodeLink,
        harness: HarnessId,
        message: String,
    ) -> SpawnError {
        refusal(
            link,
            harness,
            wire::HARNESS_UNAVAILABLE,
            crate::relay::harness::diagnostics::redact(&message),
        )
    }

    pub(super) async fn spawn_agent(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        launch_credential: &mut Option<Secret>,
    ) -> Result<Value, SpawnError> {
        let workspace = self
            .workspace()
            .ok_or("spawn_failed: no Agent Relay workspace")?;
        let scope = Scope::workspace(&workspace);
        let ledger = self.ledger();
        // Always invocation before name: a replay observes the first launch's
        // result, and a release cannot acknowledge it before it is saved.
        let mut invocation = ledger
            .actions
            .get(scope.lock_key(&request.invocation_id))
            .lock_owned()
            .await;
        if let Some(completed) = invocation.as_ref() {
            return completed.replay(request);
        }
        if let Some(cleanup) = ledger
            .lock()
            .failed
            .get(&request.invocation_id)
            .filter(|cleanup| {
                super::recover::of_workspace(cleanup.intent.clone(), &workspace).is_some()
            })
        {
            if cleanup.intent.name != request.name || cleanup.intent.harness != request.harness {
                return Err(
                    "spawn_invalid_input: invocation belongs to another failed launch".into(),
                );
            }
            if let Some(error) = &cleanup.error {
                return Err(error.clone());
            }
        }
        if let Some(completed) = scope
            .load(&self.config.app_data_dir, &request.invocation_id)
            .map_err(|_| SpawnError::from("spawn_failed: could not read the saved spawn receipt"))?
        {
            return completed.replay(request);
        }
        let _agent = ledger
            .actions
            .get(format!("agent/{}", request.name))
            .lock_owned()
            .await;
        // A spawn Relaycast sends again answers as it did the first time,
        // over any connection and after a restart; the same invocation
        // asking for another agent is refused, never rebound.
        if let Some(saved) = self.store.read(|store| {
            store
                .registrations
                .iter()
                .find(|r| {
                    r.spawn.as_ref().is_some_and(|spawn| {
                        spawn.invocation_id == request.invocation_id
                            && scope.matches_registration(r)
                    })
                })
                .cloned()
        }) {
            let harness = saved
                .spawn
                .as_ref()
                .map_or("", |spawn| spawn.harness.as_str());
            if saved.name != request.name || harness != request.harness.name() {
                return Err(format!(
                    "spawn_invalid_input: invocation {} already spawned @{} ({harness})",
                    request.invocation_id, saved.name
                )
                .into());
            }
            let _ = self.preserve_spawn_completion(&saved);
            return Ok(completions::spawned_output(&saved, self.spawner_answers()));
        }
        let result = match self
            .spawn_agent_once(link, request, launch_credential)
            .await
        {
            Ok(output) => match scope.save(&self.config.app_data_dir, request, output.clone()) {
                Ok(completion) => completion.replay(request),
                // The agent runs and its registration is saved, carrying the
                // invocation and its answer: a replay is answered from it, and
                // a release or removal saves the receipt before forgetting it.
                // Reporting a failure here would leave Cloud a worker it
                // believes never started.
                Err(error) => {
                    self.hub.activity(
                        Level::Warning,
                        format!(
                            "Agent Relay spawned @{} but could not save its spawn receipt yet: {error}",
                            request.name
                        ),
                    );
                    Ok(output)
                }
            },
            Err(error) => {
                let error = error.redacted();
                match scope.save_failure(&self.config.app_data_dir, request, error.clone()) {
                    Ok(completion) => completion.replay(request),
                    Err(_) => {
                        let message = format!(
                            "Agent Relay could not save the failed spawn receipt for {}: {}",
                            request.invocation_id,
                            error.text()
                        );
                        crate::relay::diagnostics::write(format_args!("{message}"));
                        self.hub.activity(Level::Warning, message);
                        Err(error)
                    }
                }
            }
        };
        *invocation = Some(CompletedSpawn {
            name: request.name.clone(),
            harness: request.harness,
            result: result.clone(),
        });
        result
    }

    async fn spawn_agent_once(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        launch_credential: &mut Option<Secret>,
    ) -> Result<Value, SpawnError> {
        let settings = self.spawn_settings();
        if !settings.accept {
            return Err("spawn_disabled: spawning is turned off on this computer".into());
        }
        if request.approval_profile == Some(wire::ApprovalProfile::FullAccess)
            && !settings.full_access(request.harness)
        {
            return Err(
                "spawn_full_access_disabled: the machine owner has not enabled full access for this harness"
                    .into(),
            );
        }
        if self.spawns_blocked() {
            let message = super::claim::OWNED_BY_OTHER.to_string();
            return Err(refusal(
                link,
                request.harness,
                wire::TARGET_UNAVAILABLE,
                message,
            ));
        }
        let available = self.plugins.spawner.available().contains(&request.harness);
        let (account, account_label) = self
            .resolve_spawn_account(link, request, available)
            .await?;
        if self
            .store
            .read(|store| store.registrations.iter().any(|r| r.name == request.name))
        {
            return Err(format!(
                "spawn_agent_name_in_use: @{} is already an agent on this computer",
                request.name
            )
            .into());
        }
        let reservation = self.reserve_place(link, request)?;
        self.spawn_places_changed();
        let mut left = None;
        let result = match self.claim_name(&request.name) {
            Ok(()) => {
                let result = self
                    .spawn_claimed(
                        link,
                        request,
                        launch_credential,
                        &settings,
                        (account, account_label),
                        &mut left,
                    )
                    .await;
                self.release_name(&request.name);
                result
            }
            Err(_) => Err(format!(
                "spawn_agent_name_in_use: @{} is being registered here",
                request.name
            )
            .into()),
        };
        drop(reservation);
        self.spawn_places_changed();
        // Once its place is given back, so a retry of the invocation is
        // told apart from it.
        if let Some((intent, how)) = left {
            self.settle_unanswered(link.clone(), intent, how);
        }
        result
    }

    async fn resolve_spawn_account(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        available: bool,
    ) -> Result<(Option<std::path::PathBuf>, Option<String>), SpawnError> {
        // Before a place is taken: a login its owner does not share is
        // refused with nothing started. Off the async workers and bounded
        // (`account::Lookups`), as the working folder's check is: a folder
        // on a volume that stalls must not hold the node or pile up threads.
        // The same lookup says whether the harness can host an agent under
        // that login when its default login cannot (`Spawner::available_in`).
        // No login named: the host may pick one of the shared logins
        // (`account::AccountChooser`), checked below as a named one is. A
        // fork keeps its source's login; a named login always wins.
        let host_choice = match (&request.account, &request.fork_from) {
            (None, None) => self.host_account_choice(request.harness).await,
            _ => None,
        };
        // The chosen default login runs as one without `account` does.
        let requested = request.account.clone().or_else(|| {
            host_choice
                .as_ref()
                .filter(|choice| !choice.default)
                .map(|choice| choice.path.clone())
        });
        let resolved = match &requested {
            None => None,
            Some(requested) => self
                .lookup_spawn_account(request, requested, available)
                .await?,
        };
        // A harness whose default login cannot host an agent is admitted
        // only for a spawn naming a shared login that can; one without an
        // account, or naming any other, is refused as before.
        // A host's choice that is refused (unshared since it was listed,
        // say) leaves the spawn on the default login, never refuses it: the
        // caller named none.
        let resolved = match resolved {
            Some((Err(reason), _)) if request.account.is_none() => {
                crate::relay::diagnostics::write(format_args!(
                    "spawn @{}: the host's choice of login was refused, using the default login: {reason}",
                    request.name
                ));
                None
            }
            resolved => resolved,
        };
        if !available && !matches!(&resolved, Some((Ok(_), true))) {
            let reason = self
                .plugins
                .spawner
                .unavailable_reason(request.harness)
                .unwrap_or_else(|| {
                    format!(
                        "{} is not installed on this computer",
                        request.harness.label()
                    )
                });
            return Err(self.harness_unavailable(link, request.harness, reason));
        }
        Ok(match resolved {
            // The default login: its label only when the host chose it.
            None => (
                None,
                host_choice
                    .filter(|choice| choice.default)
                    .map(|choice| choice.label),
            ),
            Some((resolved, _)) => {
                let resolved = resolved?;
                (Some(resolved.path), Some(resolved.label))
            }
        })
    }

    async fn lookup_spawn_account(
        &self,
        request: &SpawnRequest,
        requested: &std::path::Path,
        available: bool,
    ) -> Result<Option<(Result<super::account::SpawnAccount, String>, bool)>, SpawnError> {
        let (spawner, harness, requested) = (
            self.plugins.spawner.clone(),
            request.harness,
            requested.to_path_buf(),
        );
        let key = format!("{}\0{}", harness.label(), requested.to_string_lossy());
        // The caller named no login: a host's choice that cannot
        // be checked leaves the spawn on the default login.
        let chosen_by_host = request.account.is_none();
        let resolved = super::account::Lookups::shared()
            .run(key, super::account::LOOKUP_TIMEOUT, move || {
                let resolved = super::account::resolve(
                    harness.label(),
                    spawner.accounts(harness),
                    &requested,
                    crate::relay::paths::home().ok().as_deref(),
                );
                // Checked only when needed, on the folder as watched.
                let hosts = !available
                    && resolved
                        .as_ref()
                        .is_ok_and(|account| spawner.available_in(harness, &account.path));
                (resolved, hosts)
            })
            .await
            .map_err(|error| match error {
                None => "spawn_failed: checking the chosen account timed out. Check that its folder is available, then retry.",
                Some(_) => "spawn_failed: could not check the chosen account",
            });
        match resolved {
            Ok(resolved) => Ok(Some(resolved)),
            Err(reason) if chosen_by_host => Ok(Some((Err(reason.to_string()), false))),
            Err(reason) => Err(reason.into()),
        }
    }

    /// The login the host picks for a spawn of `harness` that names none
    /// (`Plugins::spawn_account_chooser`), of those the harness offers
    /// (`account::offered`), or `None`: no chooser, fewer than two logins,
    /// no answer, a late one or one naming nothing offered.
    async fn host_account_choice(
        &self,
        harness: HarnessId,
    ) -> Option<super::account::SpawnAccount> {
        let chooser = self.plugins.spawn_account_chooser.clone()?;
        let spawner = self.plugins.spawner.clone();
        let home = self.config.home.clone();
        let listed_home = home.clone();
        let offered = super::account::Lookups::shared()
            .run(
                format!("{}\0offered", harness.label()),
                super::account::LOOKUP_TIMEOUT,
                move || super::account::offered(spawner.as_ref(), harness, Some(&listed_home)),
            )
            .await
            .ok()?;
        if offered.len() < 2 {
            return None;
        }
        let answer = tokio::time::timeout(
            super::account::CHOOSE_TIMEOUT,
            tokio::spawn(chooser.choose(harness, offered.clone())),
        )
        .await
        .ok()?
        .ok()?;
        // Checked by its absolute path under the home it was listed from.
        super::account::chosen(offered, answer).map(|account| super::account::SpawnAccount {
            path: home.join(&account.label),
            ..account
        })
    }
}

pub(super) fn unsaved_intent(what: &str, error: &std::io::Error) -> String {
    format!("spawn_failed: could not save the {what}'s recovery record: {error}")
}
