//! Target and session registration, managed authority checks, and name retry loops.

use super::*;

fn check_open_session_live(session: &DiscoveredSession) -> Result<(), RpcError> {
    // An already-open Grok agent is pinned to the exact binding it is
    // registered against; delivery refuses any other. A Grok TUI session
    // listed from Grok's own registry has no binding yet: adding it binds
    // its leader first, so a Grok row is added like a Claude one. A row
    // that is not live has no leader to bind, so nothing is bound.
    if session.target.kind == SessionKind::GrokOpen && !session.live {
        return Err(RpcError::new(
            ErrorKind::Refused,
            "No Grok leader is running for this session. Turn on Grok leader mode in Settings, then restart Grok.",
        ));
    }
    if session.target.kind == SessionKind::OpenCodeOpen && !session.live {
        return Err(RpcError::new(
            ErrorKind::Refused,
            "This OpenCode window started before Agent Relay's OpenCode plugin was on. Restart OpenCode, then add the session.",
        ));
    }
    Ok(())
}

async fn lock_registration_routes<'a>(
    target: &Target,
    lock: &'a tokio::sync::Mutex<()>,
    other: Option<(&Target, &'a tokio::sync::Mutex<()>)>,
) -> (
    tokio::sync::MutexGuard<'a, ()>,
    Option<tokio::sync::MutexGuard<'a, ()>>,
) {
    match other {
        Some((other, other_lock)) if other < target => {
            let other = other_lock.lock().await;
            (lock.lock().await, Some(other))
        }
        Some((_, other_lock)) => (lock.lock().await, Some(other_lock.lock().await)),
        None => (lock.lock().await, None),
    }
}

struct RegistrationAttempt<'a> {
    session: &'a DiscoveredSession,
    raw_name: Option<&'a str>,
    description: Option<&'a str>,
    added_by_session: bool,
    auto_activated: bool,
    workspace: &'a workspace::Workspace,
    route_binding: Option<String>,
    candidate: Option<&'a AutomaticCandidate>,
}

impl Core {
    /// Puts the session `target` names on the relay, if discovery finds it.
    pub async fn register_target(
        &self,
        target: &Target,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<Registered, RpcError> {
        if is_managed(target.kind) {
            // A managed registration is answered only after the same live
            // authority check a new one gets, under the target lock.
            let lock = self.target_locks.get(&target.key());
            let _changing = lock.lock().await;
            if self.store.read(|s| s.registration_for(target).is_some()) {
                self.verify_managed_registration_authority(target).await?;
            }
            if let Some(registration) = self.store.read(|s| s.registration_for(target).cloned()) {
                return Ok(already_registered(&registration, &self.machine_prefix));
            }
        } else if let Some(registration) = self.store.read(|s| s.registration_for(target).cloned())
        {
            self.recover_desktop_owner_soon(&registration);
            return Ok(already_registered(&registration, &self.machine_prefix));
        }
        let sessions = self.plugins.sessions.clone();
        let wanted = target.clone();
        let session = tokio::task::spawn_blocking(move || sessions.find_session(&wanted))
            .await
            .ok()
            .flatten();
        let session = match session {
            Some(session) => session,
            None if is_managed(target.kind) => {
                return Err(RpcError::new(
                    ErrorKind::Refused,
                    "This managed session has no live probe-owned binding.",
                ))
            }
            None => {
                return Err(RpcError::new(
                    ErrorKind::Refused,
                    "This session is not running.",
                ))
            }
        };
        self.register_session(&session, name, description, false)
            .await
    }

    /// Registers `session` under `raw_name` (or its suggested name) and
    /// starts delivering to it. A session already on the relay is reported
    /// as it is.
    pub async fn register_session(
        &self,
        session: &DiscoveredSession,
        raw_name: Option<&str>,
        description: Option<&str>,
        added_by_session: bool,
    ) -> Result<Registered, RpcError> {
        self.register_session_with_origin(session, raw_name, description, added_by_session, false)
            .await
    }

    async fn register_session_with_origin(
        &self,
        session: &DiscoveredSession,
        raw_name: Option<&str>,
        description: Option<&str>,
        added_by_session: bool,
        auto_activated: bool,
    ) -> Result<Registered, RpcError> {
        self.register_session_authorized(
            session,
            raw_name,
            description,
            added_by_session,
            auto_activated,
            None,
        )
        .await
    }

    fn automatic_activation_enabled(&self, session: &DiscoveredSession) -> bool {
        !self.store.read(|store| {
            store.codex_thread_held(
                &session.target,
                session.updated_at_ms,
                crate::relay::state::now_ms(),
            )
        }) && (auto_activation::activation_applies(
            &self.store.read(auto_activation::ActivationSettings::of),
            session.target.kind,
        ) || crate::relay::repositories::matched(
            &self.forced_repositories(),
            session.directory.as_deref(),
        )
        .is_some())
    }

    async fn is_automatic_candidate_current(&self, candidate: Option<&AutomaticCandidate>) -> bool {
        let Some(candidate) = candidate else {
            return false;
        };
        let directory = self.plugins.sessions.clone();
        let candidate = candidate.clone();
        tokio::task::spawn_blocking(move || directory.automatic_candidate_current(&candidate))
            .await
            .unwrap_or(false)
    }

    async fn check_automatic_admission_current(
        &self,
        session: &DiscoveredSession,
        candidate: Option<&AutomaticCandidate>,
    ) -> Result<(), RpcError> {
        let Some(candidate) = candidate else {
            return Ok(());
        };
        if self.store.read(|s| {
            s.codex_thread_held(
                &session.target,
                session.updated_at_ms,
                crate::relay::state::now_ms(),
            )
        }) {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "This session was taken off the relay and has no new activity since.",
            ));
        }
        let still_admitted = self.is_automatic_candidate_current(Some(candidate)).await;
        if !still_admitted || !self.automatic_activation_enabled(session) {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "Automatic admission is disabled or its runtime proof expired.",
            ));
        }
        Ok(())
    }

    async fn try_register_candidate_name(
        &self,
        attempt: &RegistrationAttempt<'_>,
        candidate_name: &str,
    ) -> Result<Registration, RpcError> {
        if let Some(holder) = self.store.read(|s| {
            s.name_holder(candidate_name, &attempt.session.target)
                .cloned()
        }) {
            let location = if holder.base_url == attempt.workspace.base_url {
                String::new()
            } else {
                format!(" in {}", holder.base_url)
            };
            return Err(RpcError::new(
                ErrorKind::Conflict,
                format!("@{candidate_name} is already used by another session here{location}. Turn that one off first, or choose another name."),
            ));
        }
        self.claim_name(candidate_name)?;
        let result = self
            .create_registration(NewRegistration {
                session: attempt.session,
                name: candidate_name,
                description: attempt.description,
                added_by_session: attempt.added_by_session,
                auto_activated: attempt.auto_activated,
                workspace: attempt.workspace,
                route_binding: attempt.route_binding.clone(),
                relink: None,
            })
            .await;
        self.release_name(candidate_name);
        result
    }

    async fn register_with_name_retries(
        &self,
        attempt: &RegistrationAttempt<'_>,
        initial_name: String,
    ) -> Result<Result<Registration, Registration>, RpcError> {
        let mut candidate_name = initial_name;
        let mut number = 1;
        loop {
            if number > 1 && attempt.candidate.is_some() {
                let current = self.is_automatic_candidate_current(attempt.candidate).await;
                if !current || !self.automatic_activation_enabled(attempt.session) {
                    return Err(RpcError::new(
                        ErrorKind::Refused,
                        "Automatic admission is disabled or its runtime proof expired.",
                    ));
                }
            }
            match self
                .try_register_candidate_name(attempt, &candidate_name)
                .await
            {
                Ok(registration) => return Ok(Ok(registration)),
                Err(error)
                    if attempt.raw_name.is_none()
                        && error.data.kind == ErrorKind::Conflict
                        && number < NAME_ATTEMPTS =>
                {
                    number += 1;
                    candidate_name = suggested_name_numbered(attempt.session, number);
                }
                Err(error) => {
                    // A spawn saved this session's registration meanwhile:
                    // it is answered as that agent.
                    if let Some(existing) =
                        self.saved_spawn_registration_now(&attempt.session.target)
                    {
                        return Ok(Err(existing));
                    }
                    return Err(error);
                }
            }
        }
    }

    async fn session_registration_alias(&self, target: &Target) -> Result<Option<Target>, String> {
        if self.spawning_targets().contains(target) {
            return Ok(None);
        }
        if matches!(target.kind, SessionKind::T3 | SessionKind::ClaudeTerminal) {
            let directory = self.plugins.sessions.clone();
            let wanted = target.clone();
            tokio::task::spawn_blocking(move || directory.registration_alias(&wanted))
                .await
                .unwrap_or_else(|_| {
                    Err("Could not check the session's other registration routes.".into())
                })
        } else {
            Ok(None)
        }
    }

    async fn recheck_session_alias(
        &self,
        target: &Target,
        alias: &Result<Option<Target>, String>,
    ) -> Result<(), RpcError> {
        let expected = alias
            .as_ref()
            .map_err(|reason| RpcError::new(ErrorKind::Busy, reason))?;
        let current = self
            .session_registration_alias(target)
            .await
            .map_err(|reason| RpcError::new(ErrorKind::Busy, reason))?;
        if &current == expected {
            Ok(())
        } else {
            Err(RpcError::new(
                ErrorKind::Busy,
                "The session's registration route changed; try again.",
            ))
        }
    }

    pub(super) async fn register_session_authorized(
        &self,
        session: &DiscoveredSession,
        raw_name: Option<&str>,
        description: Option<&str>,
        added_by_session: bool,
        auto_activated: bool,
        candidate: Option<&AutomaticCandidate>,
    ) -> Result<Registered, RpcError> {
        let target = &session.target;
        let alias = self.session_registration_alias(target).await;
        let other_target = alias
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .filter(|other| *other != target);
        // An already-open T3 chat can also have a Claude target. Take
        // both target locks in a stable order so neither route can claim
        // an address while the other is registering the same chat.
        let lock = self.target_locks.get(&target.key());
        let other_lock = other_target.map(|target| self.target_locks.get(&target.key()));
        let (_changing, mut alias_changing) =
            lock_registration_routes(target, &lock, other_target.zip(other_lock.as_deref())).await;
        // An existing managed registration is answered only after the live
        // authority check; a new one is checked once its binding exists.
        if let Some(existing) = self.store.read(|s| s.registration_for(target).cloned()) {
            if is_managed(target.kind) {
                self.verify_managed_registration_authority(target).await?;
            }
            self.recover_desktop_owner_soon(&existing);
            drop(alias_changing);
            return self.answer_registered(existing, raw_name, _changing).await;
        }
        // A runtime replacement may change the alias while these locks
        // are being acquired. Retry under the new pair instead of using
        // stale evidence or acquiring a third lock out of order.
        self.recheck_session_alias(target, &alias).await?;
        let existing_alias = other_target.and_then(|other| {
            self.store.read(|store| {
                store
                    .registration_for(other)
                    .filter(|row| row.archived_at.is_none())
                    .cloned()
            })
        });
        if let Some((existing, changing)) = existing_alias
            .and_then(|existing| alias_changing.take().map(|changing| (existing, changing)))
        {
            self.recover_desktop_owner_soon(&existing);
            drop(_changing);
            return self.answer_registered(existing, raw_name, changing).await;
        }
        // A session a spawn here has started is that spawn's agent: its own
        // connection (its SessionStart hook, an activation pass, its own
        // registration request) binds to the spawn's registration once the
        // spawn saves it, and never gets a second identity.
        if self.spawning_targets().contains(target) {
            drop(alias_changing);
            return match self.saved_spawn_registration(target).await {
                Some(existing) => self.answer_registered(existing, raw_name, _changing).await,
                None => Err(spawned_session()),
            };
        }
        check_open_session_live(session)?;
        let route_binding = self.registration_route_binding(session).await?;
        if is_managed(target.kind) {
            self.verify_managed_registration_authority(target).await?;
        }
        let runtime_admission = self.is_automatic_candidate_current(candidate).await;
        if !session.live && !runtime_admission {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "This session is not running.",
            ));
        }
        // A fleet worker answers to its fleet name; ownership is read fresh,
        // and unknown ownership gives no second identity.
        self.verify_not_fleet_owned(target).await?;
        let name = match raw_name {
            Some(raw) => normalize_name(raw).ok_or_else(name_rules)?,
            None => suggested_name(session),
        };
        if !target.is_valid() {
            return Err(RpcError::invalid_params(
                "This session's id is not one Agent Relay can deliver to.",
            ));
        }
        self.refresh_workspace().await;
        let workspace = self.workspace().ok_or_else(|| {
            RpcError::new(
                ErrorKind::NotSignedIn,
                "No Agent Relay workspace key on this computer.",
            )
        })?;
        self.check_automatic_admission_current(session, candidate)
            .await?;
        let attempt = RegistrationAttempt {
            session,
            raw_name,
            description,
            added_by_session,
            auto_activated,
            workspace: &workspace,
            route_binding,
            candidate,
        };
        let registration = match self.register_with_name_retries(&attempt, name).await? {
            Ok(registration) => registration,
            Err(existing) => return Ok(already_registered(&existing, &self.machine_prefix)),
        };
        self.sync_agents().await;
        self.hub.invalidated(Listing::Agents);
        self.hub.activity(
            Level::Info,
            format!("@{} is on the relay.", registration.name),
        );
        Ok(Registered {
            address: registration.direct_address(&self.machine_prefix),
            name: registration.name,
            already_registered: false,
        })
    }

    /// The live immutable route reference of an existing provider session.
    pub(super) async fn live_route_binding(&self, target: &Target) -> Option<String> {
        let directory = self.plugins.sessions.clone();
        let wanted = target.clone();
        tokio::task::spawn_blocking(move || directory.route_binding(&wanted))
            .await
            .ok()
            .flatten()
    }

    /// Binds an already-open Grok session to its leader for the signed-in
    /// workspace and owner, as `sessions.existing.register` does. The probe
    /// finds and proves the leader itself; the row supplies only the session
    /// id and the working directory Grok recorded for it.
    pub(super) async fn bind_open_grok(&self, session: &DiscoveredSession) -> Result<(), RpcError> {
        let directory = session.directory.clone().ok_or_else(|| {
            RpcError::new(
                ErrorKind::Refused,
                "This Grok session's working directory is unknown, so it cannot be bound.",
            )
        })?;
        let authority = self.open_grok_authority().await?;
        let request = crate::relay::existing_session::enablement::OpenLeaderRequest {
            session_id: session.target.id.clone(),
            directory: std::path::PathBuf::from(directory),
            workspace_id: authority.workspace_id,
            owner_id: authority.owner_id,
            owner_uid: authority.owner_uid,
        };
        let sessions = self.plugins.sessions.clone();
        tokio::task::spawn_blocking(move || sessions.register_existing(request))
            .await
            .map_err(|_| {
                RpcError::new(
                    ErrorKind::Internal,
                    "Binding this Grok session did not complete.",
                )
            })?
            .map_err(|message| RpcError::new(ErrorKind::Refused, message))?;
        self.hub.invalidated(Listing::Sessions);
        Ok(())
    }

    /// The signed-in workspace and owner a probe-owned binding is minted for
    /// and checked against.
    pub(super) async fn registration_authority(&self) -> Result<ManagedAuthority, RpcError> {
        self.refresh_workspace().await;
        let workspace_id = self.verified_workspace_id().ok_or_else(|| {
            RpcError::new(
                ErrorKind::NotSignedIn,
                "A verified Agent Relay workspace is required for managed sessions.",
            )
        })?;
        let owner_id = self
            .agent_owner()
            .map(|owner| owner.user_id)
            .ok_or_else(|| {
                RpcError::new(
                    ErrorKind::NotSignedIn,
                    "A signed-in owner is required for managed sessions.",
                )
            })?;
        Ok(ManagedAuthority {
            workspace_id,
            owner_id,
            owner_uid: crate::relay::peer::current_uid(),
        })
    }

    /// Managed providers can be registered only while the same live record
    /// proves the current Relaycast workspace, signed-in owner and OS uid.
    /// This is deliberately independent of a caller-provided session row.
    pub(super) async fn verify_managed_registration_authority(
        &self,
        target: &Target,
    ) -> Result<(), RpcError> {
        let expected = if target.kind == SessionKind::GrokOpen {
            self.open_grok_authority().await?
        } else {
            self.registration_authority().await?
        };
        let directory = self.plugins.sessions.clone();
        let wanted = target.clone();
        let actual = tokio::task::spawn_blocking(move || directory.managed_authority(&wanted))
            .await
            .ok()
            .flatten();
        if actual.as_ref() != Some(&expected) {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "This managed session is not bound to the current workspace and owner.",
            ));
        }
        Ok(())
    }
}
