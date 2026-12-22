//! Answering the node's invocations: spawning an agent here, or releasing
//! one, with the result Relaycast passes back to Cloud.

use super::actions::CompletedSpawn;
use super::completions::{self, Scope};
use super::intents::{self, InFlight, Intent};
use super::launch::{Launch, LaunchError};
use super::ledger::Starting;
use super::node::NodeLink;
use super::orchestrator;
use super::report_back::{self, ReportBack};
use super::unanswered::Unanswered;
use super::wire::{self, HarnessId, InventoryAgent, SpawnFailure, SpawnRequest};
use super::{first_text, lifecycle, session_ref, SpawnSettings};
use crate::relay::daemon::Core;
use crate::relay::push::PushState;
use crate::relay::state::{Level, Listing, SpawnState};
use crate::relay::store::{CleanupKind, PendingCleanup};
use crate::relay::workspace::Secret;
use chrono::Utc;
use launching::LaunchFailure;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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
            Some(requested) => {
                let (spawner, harness, requested) = (
                    self.plugins.spawner.clone(),
                    request.harness,
                    requested.clone(),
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
                    Ok(resolved) => Some(resolved),
                    Err(reason) if chosen_by_host => Some((Err(reason.to_string()), false)),
                    Err(reason) => return Err(reason.into()),
                }
            }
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
        let (account, account_label) = match resolved {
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
        };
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

    async fn spawn_claimed(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        launch_credential: &mut Option<Secret>,
        settings: &SpawnSettings,
        (account, account_label): (Option<PathBuf>, Option<String>),
        left: &mut Option<(Intent, Unanswered)>,
    ) -> Result<Value, SpawnError> {
        // An omitted profile resolves here, once, and is saved with the
        // spawn: full access where the machine owner has it on for this
        // harness, else the spawning agent answers the prompts. Never the
        // machine owner by default.
        let approval_profile = wire::ApprovalProfile::resolve(
            request.approval_profile,
            settings.full_access(request.harness),
        );
        let full_access = approval_profile == wire::ApprovalProfile::FullAccess;
        let workspace = self
            .workspace()
            .ok_or("spawn_failed: this computer has no Agent Relay workspace")?;
        let fork = match &request.fork_from {
            Some(source) => Some(self.fork_source(request, source).await?),
            None => None,
        };
        let directory = match &fork {
            Some(fork) => fork.directory.clone(),
            None => request
                .directory
                .clone()
                .unwrap_or_else(|| self.config.home.clone()),
        };
        // TCC approval and unavailable volumes can stall filesystem calls.
        // Check before registering an agent, without blocking node heartbeats
        // or the desktop socket. A timed-out check has no launch side effects.
        let (checked_directory, forking) = (directory.clone(), fork.is_some());
        tokio::time::timeout(
            Duration::from_secs(10),
            async move {
                let permit = DIRECTORY_CHECKS.acquire().await
                    .map_err(|_| "spawn_failed: could not check access to the working folder".to_string())?;
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    super::launch::check_directory(&checked_directory)
                })
                .await
                .map_err(|_| "spawn_failed: could not check access to the working folder".to_string())?
                .map_err(|error| super::fork::directory_refusal(&error, forking))
            },
        )
        .await
        .map_err(|_| "spawn_failed: checking access to the working folder timed out. Check that the drive is available and Agent Relay can access it, then retry.")??;
        // Who asked, as Relaycast recorded it, read while the agent registers.
        let requester = tokio::spawn({
            let workspace = workspace.clone();
            let invocation_id = request.invocation_id.clone();
            let app_data_dir = self.config.app_data_dir.clone();
            async move { report_back::requester(&workspace, &app_data_dir, &invocation_id).await }
        });
        // The workspace's leaders, read again for the agent about to start.
        self.reread_workspace_leaders(&workspace);
        // On disk before anything starts, so a restart finds what it left.
        let mut in_flight = InFlight {
            app_data_dir: self.config.app_data_dir.clone(),
            intent: Intent {
                invocation_id: request.invocation_id.clone(),
                // Decided before anything is sent, so a restart mid-launch
                // finds the agent's relaygate registration was in memory.
                gate_launch: launch_credential.is_some() && workspace.gate_url.is_some(),
                name: request.name.clone(),
                harness: request.harness,
                approval_profile: Some(approval_profile),
                approval_profile_defaulted: request.approval_profile.is_none(),
                codex_full_access: request.harness == crate::relay::harness::codex::ID
                    && full_access,
                node_id: link.node.node_id.clone(),
                node_name: link.node.node_name.clone(),
                title: intents::title(&request.task, &request.name),
                base_url: workspace.base_url.clone(),
                workspace_key: workspace.key.clone(),
                // The verified id, also for keys from the environment or the
                // app store: recovery matches by it after a key rotation.
                workspace_id: self.verified_workspace_id(),
                machine_prefix: self.machine_prefix.clone(),
                message_id: report_back::first_message_id(&request.invocation_id),
                session_id: crate::relay::store::random_uuid(),
                created_ms: Utc::now().timestamp_millis(),
                worker_cwd: Some(directory.to_string_lossy().into_owned()),
                ended: false,
                launch_failed: false,
                register_sent: false,
                agent_id: None,
                token: None,
                requester: None,
                launcher: None,
                target: None,
                process: None,
                control_url: workspace.control_url.clone(),
                // The input's claim, unverified, until Relaycast names who
                // asked (below); the task as the input named it.
                orchestrator: orchestrator::stamp(request.owner.as_ref(), None),
                task_id: request.task_id.clone(),
                account: account_label,
            },
        };
        in_flight
            .begin()
            .map_err(|error| unsaved_intent("spawn", &error))?;
        let agent = self
            .register(
                link,
                &mut in_flight,
                left,
                self.store
                    .read(crate::relay::store::Store::auto_joins_general),
            )
            .await?;
        let deregister = |intent: &Intent| {
            self.defer_failed_cleanup(link, intent);
        };
        // Nothing starts on an identity a restart could not find again. The
        // identity stays in memory either way, so its record outlives an
        // unanswered deregistration.
        if let Err(error) = in_flight.update(|intent| {
            intent.agent_id = Some(agent.agent_id.clone());
            intent.token = Some(Secret::new(agent.token.clone()));
        }) {
            // Taken off in the background like every deregistration (never
            // taken over while it may still land); the record, ended, goes
            // once Relaycast confirms, and recovery finds it otherwise.
            in_flight.leave_for_recovery();
            super::recover::deregister(
                link.clone(),
                self.ledger(),
                self.config.app_data_dir.clone(),
                agent.agent_id.clone(),
                in_flight.intent.clone(),
            );
            return Err(unsaved_intent("registered agent", &error).into());
        }
        let ledger = self.ledger();
        ledger.lock().starting.insert(
            request.invocation_id.clone(),
            (
                link.node.node_id.clone(),
                InventoryAgent {
                    agent_id: agent.agent_id.clone(),
                    name: request.name.clone(),
                    invocation_id: request.invocation_id.clone(),
                    session_ref: session_ref(&request.invocation_id),
                },
            ),
        );
        let _starting = Starting {
            ledger,
            invocation_id: request.invocation_id.clone(),
        };
        let address = format!("{}@{}", request.name, link.node.node_name);
        let asked = requester
            .await
            .ok()
            .flatten()
            .filter(|asked| asked.requester.name != request.name);
        // Kept with the intent, so an agent saved after a restart is still
        // owed its final answer. Without it only that answer is lost.
        if let Some(asked) = &asked {
            let _ = in_flight.update(|intent| {
                intent.requester = Some(asked.requester.clone());
                intent.launcher = asked.launcher.clone();
                intent.orchestrator = orchestrator::stamp(request.owner.as_ref(), Some(asked));
            });
        }
        let requester = asked.map(|asked| asked.requester);
        let report = ReportBack::new(
            request.harness,
            &in_flight.intent.message_id,
            requester.as_ref().map(|requester| requester.name.clone()),
            self.plugins
                .relay_send
                .as_ref()
                .and_then(|relay_send| relay_send.serving.get()),
            full_access,
        );
        let task = match &request.fork_from {
            Some(source) => super::fork::first_task(source, &request.task),
            None => request.task.clone(),
        };
        let launch = Launch {
            model_options: request.model_options.clone(),
            harness: request.harness,
            name: request.name.clone(),
            text: first_text(&request.name, &address, &task, &report),
            directory: directory.clone(),
            full_access,
            message_id: in_flight.intent.message_id.clone(),
            session_id: in_flight.intent.session_id.clone(),
            fork: fork.map(|fork| fork.session_id),
            account,
        };
        // On a gate-only install the launch's one-time credential registers
        // the agent at relaygate, here and before the harness starts; the
        // agent's process never sees it. Elsewhere it is dropped unused.
        let gate_url = workspace.gate_url.clone();
        let at_gate = match (launch_credential.take(), &gate_url) {
            (Some(credential), Some(gate_url)) => {
                if let Err(reason) = self
                    .register_launch_at_gate(
                        gate_url,
                        &request.name,
                        &request.invocation_id,
                        credential,
                    )
                    .await
                {
                    deregister(&in_flight.intent);
                    return Err(reason.into());
                }
                true
            }
            _ => false,
        };
        // A launch that does not start leaves no relaygate registration.
        let released = |name: &str| {
            let name = name.to_owned();
            let invocation = request.invocation_id.clone();
            async move {
                if at_gate {
                    self.release_launch_gate(&name, &invocation).await;
                }
            }
        };
        let launched = match self.launch_registered(launch, &mut in_flight).await {
            Ok(launched) => launched,
            // Only a harness this computer cannot run is refused as
            // unavailable; one that is here but did not start (no session
            // record before its readiness deadline, say) is `spawn_failed`,
            // with its reason: a new spawn may succeed.
            Err(LaunchFailure::Launch(LaunchError::Unavailable(reason))) => {
                released(&request.name).await;
                deregister(&in_flight.intent);
                return Err(self.harness_unavailable(
                    link,
                    request.harness,
                    crate::relay::harness::diagnostics::redact(&reason),
                ));
            }
            Err(LaunchFailure::Launch(error @ LaunchError::Failed(_))) => {
                released(&request.name).await;
                deregister(&in_flight.intent);
                return Err(SpawnError::from(error.code()).redacted());
            }
            // What it started may still run: it stays registered, its intent
            // left for recovery to stop it and take it off the node.
            Err(LaunchFailure::Running(code)) => {
                released(&request.name).await;
                return Err(code.into());
            }
            Err(failure) => {
                released(&request.name).await;
                deregister(&in_flight.intent);
                return Err(failure.code().into());
            }
        };
        let registration = intents::with_task(
            in_flight.intent.registration(
                &agent.agent_id,
                launched.target.clone(),
                launched.process,
                (&link.node.node_id, &link.node.node_name),
            ),
            launched.task,
        );
        // The requester gets the first turn's final answer unless the agent
        // sends them something itself (`report_back::owed`).
        // An identity the session was given of its own before this save
        // (one registered in the moment before its spawn recorded it) is
        // replaced here, and taken off Relaycast below: the session is the
        // spawned agent alone. Its removal is recorded in the same update
        // that lets go of its token, so a stop before the deletion below
        // leaves it to the cleanup retries rather than unreachable.
        let mut displaced = None;
        let saved = self.store.update(|store| {
            let earlier = store
                .registration_for(&registration.target)
                .filter(|earlier| {
                    earlier.spawn.is_none()
                        && earlier.agent_id != registration.agent_id
                        && earlier.name != registration.name
                })
                .cloned();
            let added = report_back::add_spawned(
                store,
                registration.clone(),
                Secret::new(agent.token.clone()),
            );
            if added {
                displaced = earlier.and_then(|earlier| {
                    let cleanup = PendingCleanup {
                        agent_id: None,
                        kind: CleanupKind::Agent,
                        name: earlier.name,
                        base_url: earlier.base_url,
                        workspace_key: earlier.workspace_key?,
                    };
                    store.add_pending_cleanup(cleanup.clone());
                    Some(cleanup)
                });
            }
            added
        });
        if saved != Ok(true) {
            released(&request.name).await;
            if self.abandon(&launched, &mut in_flight).await {
                deregister(&in_flight.intent);
            }
            return Err(match saved {
                Ok(_) => format!(
                    "spawn_agent_name_in_use: @{} is already an agent on this computer",
                    request.name
                ),
                Err(error) => format!("spawn_failed: could not save the agent: {error}"),
            }
            .into());
        }
        if let Some(cleanup) = displaced {
            self.delete_recorded_cleanup(cleanup).await;
        }
        self.watch_spawned(&registration);
        // Named as the node owner's on the roster, as sessions are.
        self.credit_spawned_soon(&registration);
        in_flight.settled();
        self.hub.update(|status| {
            if status.spawn.as_ref().map(|spawn| spawn.state) == Some(SpawnState::Live) {
                status.push.insert(request.name.clone(), PushState::Live);
            }
        });
        self.hub.invalidated(Listing::Agents);
        self.hub.activity(
            Level::Info,
            format!(
                "Agent Relay spawned @{} ({}) in {}.",
                request.name,
                request.harness.label(),
                directory.display()
            ),
        );
        self.request_drain(&request.name);
        Ok(completions::spawned_output(
            &registration,
            self.spawner_answers(),
        ))
    }
}

pub(super) fn unsaved_intent(what: &str, error: &std::io::Error) -> String {
    format!("spawn_failed: could not save the {what}'s recovery record: {error}")
}
