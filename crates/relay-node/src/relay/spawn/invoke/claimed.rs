//! Launching a claimed spawn: checking its folder, recording its intent,
//! registering the agent, launching its harness, and saving the result.

use super::super::completions;
use super::super::fork::ForkSource;
use super::super::intents::{self, InFlight, Intent};
use super::super::launch::{Launch, LaunchError, Launched};
use super::super::ledger::Starting;
use super::super::node::NodeLink;
use super::super::orchestrator;
use super::super::report_back::{self, ReportBack, RequestedBy};
use super::super::unanswered::Unanswered;
use super::super::wire::{ApprovalProfile, InventoryAgent, RegisteredAgent, SpawnRequest};
use super::super::{first_text, session_ref, SpawnSettings};
use super::launching::LaunchFailure;
use super::{unsaved_intent, SpawnError, DIRECTORY_CHECKS};
use crate::relay::daemon::Core;
use crate::relay::push::PushState;
use crate::relay::state::{Level, Listing, SpawnState};
use crate::relay::store::{CleanupKind, PendingCleanup, Registration};
use crate::relay::workspace::{Secret, Workspace};
use chrono::Utc;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

impl Core {
    pub(super) async fn spawn_claimed(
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
        let approval_profile = ApprovalProfile::resolve(
            request.approval_profile,
            settings.full_access(request.harness),
        );
        let full_access = approval_profile == ApprovalProfile::FullAccess;
        let workspace = self
            .workspace()
            .ok_or("spawn_failed: this computer has no Agent Relay workspace")?;
        let fork = match &request.fork_from {
            Some(source) => Some(self.fork_source(request, source).await?),
            None => None,
        };
        let directory = resolve_spawn_directory(&fork, request, &self.config.home);
        check_working_directory(directory.clone(), fork.is_some()).await?;
        // Who asked, as Relaycast recorded it, read while the agent registers.
        let requester = self.spawn_requester_lookup(&workspace, &request.invocation_id);
        // The workspace's leaders, read again for the agent about to start.
        self.reread_workspace_leaders(&workspace);
        // On disk before anything starts, so a restart finds what it left.
        let mut in_flight = self.build_spawn_intent(
            link,
            request,
            &workspace,
            &IntentParams {
                approval_profile,
                gate_launch: launch_credential.is_some() && workspace.gate_url.is_some(),
                directory: &directory,
                account_label,
            },
        );
        in_flight
            .begin()
            .map_err(|error| unsaved_intent("spawn", &error))?;
        let general = self
            .store
            .read(crate::relay::store::Store::auto_joins_general);
        let agent = self.register(link, &mut in_flight, left, general).await?;
        self.record_registered_identity(link, &mut in_flight, &agent)?;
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
        let asked = requester
            .await
            .ok()
            .flatten()
            .filter(|asked| asked.requester.name != request.name);
        let launch = self.prepare_spawn_launch(
            link,
            request,
            &mut in_flight,
            LaunchParams {
                asked,
                full_access,
                directory: &directory,
                fork,
                account,
            },
        );
        // On a gate-only install the launch's one-time credential registers
        // the agent at relaygate, here and before the harness starts; the
        // agent's process never sees it. Elsewhere it is dropped unused.
        let at_gate = self
            .register_spawn_gate(
                link,
                request,
                &workspace.gate_url,
                launch_credential.take(),
                &in_flight.intent,
            )
            .await?;
        let launched = self
            .launch_or_cleanup(link, request, launch, &mut in_flight, at_gate)
            .await?;
        let (registration, displaced) = self
            .save_spawned_registration(link, request, &agent, &launched, &mut in_flight, at_gate)
            .await?;
        Ok(self
            .finish_spawned(request, &directory, registration, displaced, &mut in_flight)
            .await)
    }

    fn spawn_requester_lookup(
        &self,
        workspace: &Workspace,
        invocation_id: &str,
    ) -> tokio::task::JoinHandle<Option<RequestedBy>> {
        let workspace = workspace.clone();
        let invocation_id = invocation_id.to_string();
        let app_data_dir = self.config.app_data_dir.clone();
        tokio::spawn(async move {
            report_back::requester(&workspace, &app_data_dir, &invocation_id).await
        })
    }

    fn build_spawn_intent(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        workspace: &Workspace,
        params: &IntentParams<'_>,
    ) -> InFlight {
        let full_access = params.approval_profile == ApprovalProfile::FullAccess;
        InFlight {
            app_data_dir: self.config.app_data_dir.clone(),
            intent: Intent {
                invocation_id: request.invocation_id.clone(),
                // Decided before anything is sent, so a restart mid-launch
                // finds the agent's relaygate registration was in memory.
                gate_launch: params.gate_launch,
                name: request.name.clone(),
                harness: request.harness,
                approval_profile: Some(params.approval_profile),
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
                worker_cwd: Some(params.directory.to_string_lossy().into_owned()),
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
                account: params.account_label.clone(),
            },
        }
    }

    fn record_registered_identity(
        &self,
        link: &NodeLink,
        in_flight: &mut InFlight,
        agent: &RegisteredAgent,
    ) -> Result<(), SpawnError> {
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
            super::super::recover::deregister(
                link.clone(),
                self.ledger(),
                self.config.app_data_dir.clone(),
                agent.agent_id.clone(),
                in_flight.intent.clone(),
            );
            return Err(unsaved_intent("registered agent", &error).into());
        }
        Ok(())
    }

    fn prepare_spawn_launch(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        in_flight: &mut InFlight,
        params: LaunchParams<'_>,
    ) -> Launch {
        // Kept with the intent, so an agent saved after a restart is still
        // owed its final answer. Without it only that answer is lost.
        if let Some(asked) = &params.asked {
            let _ = in_flight.update(|intent| {
                intent.requester = Some(asked.requester.clone());
                intent.launcher = asked.launcher.clone();
                intent.orchestrator = orchestrator::stamp(request.owner.as_ref(), Some(asked));
            });
        }
        let requester = params.asked.map(|asked| asked.requester);
        let report = ReportBack::new(
            request.harness,
            &in_flight.intent.message_id,
            requester.as_ref().map(|requester| requester.name.clone()),
            self.plugins
                .relay_send
                .as_ref()
                .and_then(|relay_send| relay_send.serving.get()),
            params.full_access,
        );
        let task = match &request.fork_from {
            Some(source) => super::super::fork::first_task(source, &request.task),
            None => request.task.clone(),
        };
        let address = format!("{}@{}", request.name, link.node.node_name);
        Launch {
            model_options: request.model_options.clone(),
            harness: request.harness,
            name: request.name.clone(),
            text: first_text(&request.name, &address, &task, &report),
            directory: params.directory.to_path_buf(),
            full_access: params.full_access,
            message_id: in_flight.intent.message_id.clone(),
            session_id: in_flight.intent.session_id.clone(),
            fork: params.fork.map(|fork| fork.session_id),
            account: params.account,
        }
    }

    async fn register_spawn_gate(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        gate_url: &Option<String>,
        credential: Option<Secret>,
        intent: &Intent,
    ) -> Result<bool, SpawnError> {
        let (Some(credential), Some(gate_url)) = (credential, gate_url) else {
            return Ok(false);
        };
        if let Err(reason) = self
            .register_launch_at_gate(gate_url, &request.name, &request.invocation_id, credential)
            .await
        {
            self.defer_failed_cleanup(link, intent);
            return Err(reason.into());
        }
        Ok(true)
    }

    async fn maybe_release_launch_gate(&self, at_gate: bool, name: &str, invocation_id: &str) {
        if at_gate {
            self.release_launch_gate(name, invocation_id).await;
        }
    }

    async fn launch_or_cleanup(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        launch: Launch,
        in_flight: &mut InFlight,
        at_gate: bool,
    ) -> Result<Launched, SpawnError> {
        match self.launch_registered(launch, in_flight).await {
            Ok(launched) => Ok(launched),
            // Only a harness this computer cannot run is refused as
            // unavailable; one that is here but did not start (no session
            // record before its readiness deadline, say) is `spawn_failed`,
            // with its reason: a new spawn may succeed.
            Err(LaunchFailure::Launch(LaunchError::Unavailable(reason))) => {
                self.maybe_release_launch_gate(at_gate, &request.name, &request.invocation_id)
                    .await;
                self.defer_failed_cleanup(link, &in_flight.intent);
                Err(self.harness_unavailable(
                    link,
                    request.harness,
                    crate::relay::harness::diagnostics::redact(&reason),
                ))
            }
            Err(LaunchFailure::Launch(error @ LaunchError::Failed(_))) => {
                self.maybe_release_launch_gate(at_gate, &request.name, &request.invocation_id)
                    .await;
                self.defer_failed_cleanup(link, &in_flight.intent);
                Err(SpawnError::from(error.code()).redacted())
            }
            // What it started may still run: it stays registered, its intent
            // left for recovery to stop it and take it off the node.
            Err(LaunchFailure::Running(code)) => {
                self.maybe_release_launch_gate(at_gate, &request.name, &request.invocation_id)
                    .await;
                Err(code.into())
            }
            Err(failure) => {
                self.maybe_release_launch_gate(at_gate, &request.name, &request.invocation_id)
                    .await;
                self.defer_failed_cleanup(link, &in_flight.intent);
                Err(failure.code().into())
            }
        }
    }

    async fn save_spawned_registration(
        &self,
        link: &NodeLink,
        request: &SpawnRequest,
        agent: &RegisteredAgent,
        launched: &Launched,
        in_flight: &mut InFlight,
        at_gate: bool,
    ) -> Result<(Registration, Option<PendingCleanup>), SpawnError> {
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
            self.maybe_release_launch_gate(at_gate, &request.name, &request.invocation_id)
                .await;
            if self.abandon(launched, in_flight).await {
                self.defer_failed_cleanup(link, &in_flight.intent);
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
        Ok((registration, displaced))
    }

    async fn finish_spawned(
        &self,
        request: &SpawnRequest,
        directory: &Path,
        registration: Registration,
        displaced: Option<PendingCleanup>,
        in_flight: &mut InFlight,
    ) -> Value {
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
        completions::spawned_output(&registration, self.spawner_answers())
    }
}

struct IntentParams<'a> {
    approval_profile: ApprovalProfile,
    gate_launch: bool,
    directory: &'a Path,
    account_label: Option<String>,
}

struct LaunchParams<'a> {
    asked: Option<RequestedBy>,
    full_access: bool,
    directory: &'a Path,
    fork: Option<ForkSource>,
    account: Option<PathBuf>,
}

fn resolve_spawn_directory(
    fork: &Option<ForkSource>,
    request: &SpawnRequest,
    home: &Path,
) -> PathBuf {
    match fork {
        Some(fork) => fork.directory.clone(),
        None => request
            .directory
            .clone()
            .unwrap_or_else(|| home.to_path_buf()),
    }
}

/// TCC approval and unavailable volumes can stall filesystem calls.
/// Check before registering an agent, without blocking node heartbeats
/// or the desktop socket. A timed-out check has no launch side effects.
async fn check_working_directory(directory: PathBuf, forking: bool) -> Result<(), SpawnError> {
    tokio::time::timeout(Duration::from_secs(10), async move {
        let permit = DIRECTORY_CHECKS.acquire().await.map_err(|_| {
            "spawn_failed: could not check access to the working folder".to_string()
        })?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            super::super::launch::check_directory(&directory)
        })
        .await
        .map_err(|_| "spawn_failed: could not check access to the working folder".to_string())?
        .map_err(|error| super::super::fork::directory_refusal(&error, forking))
    })
    .await
    .map_err(|_| {
        "spawn_failed: checking access to the working folder timed out. Check that the drive is available and Agent Relay can access it, then retry."
    })??;
    Ok(())
}
