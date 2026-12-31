//! Already-open and probe-managed Grok discovery, claims, routing,
//! registration, rebinding, and delivery.

use super::*;

/// Grok 1.0.46 can take this long to initialize an ACP client against a
/// resident leader; the managed route allows the same at launch.
pub(super) const EXISTING_GROK_INSPECT_TIMEOUT: Duration = Duration::from_secs(20);

/// The leader socket registration prefers for a listed Grok client. See
/// [`crate::relay::grok::preferred_leader_socket`]. A Paseo client started
/// with `--no-leader` is not listed, so this is not asked for it.
pub(crate) fn session_leader_socket_of(table: &dyn ProcessTable, tui: i32) -> Option<PathBuf> {
    crate::relay::grok::preferred_leader_socket(table, tui)
}

/// The target a fleet worker would own for `target`. A fleet Grok worker is
/// listed as `grok`, and an already-open registration of that same session
/// must not become its second identity.
/// Which Grok route may carry a delivery to one session. The probe-managed
/// and already-open routes have separate registries and journals; a session
/// both claim is refused rather than resolved by preference.
pub(super) enum GrokRoute {
    Managed(ManagedBinding),
    Existing(crate::relay::existing_session::Binding),
    Ambiguous,
    /// A registry could not be read, so a conflicting claim cannot be ruled
    /// out.
    Unavailable,
    None,
}

pub(super) fn grok_route(
    config: &LocalConfig,
    table: &Arc<dyn ProcessTable>,
    managed: Option<&ManagedSessions>,
    target: &Target,
) -> GrokRoute {
    // The target's kind names its one route; a registration can never be
    // carried by the other route, even after its own binding is gone.
    let managed_binding = || managed.and_then(|managed| managed.binding(target));
    match target.kind {
        SessionKind::Grok if config.existing_grok.is_none() => {
            // The other route is off: exactly main's managed lookup.
            managed_binding().map_or(GrokRoute::None, GrokRoute::Managed)
        }
        SessionKind::Grok => match existing_grok_claim(config, table, managed, &target.id) {
            Err(()) => GrokRoute::Unavailable,
            // The same session also has an already-open binding.
            Ok(ExistingClaim::Free(_) | ExistingClaim::Conflicted) => GrokRoute::Ambiguous,
            Ok(ExistingClaim::Absent) => {
                managed_binding().map_or(GrokRoute::None, GrokRoute::Managed)
            }
        },
        SessionKind::GrokOpen => match existing_grok_claim(config, table, managed, &target.id) {
            Err(()) => GrokRoute::Unavailable,
            Ok(ExistingClaim::Conflicted) => GrokRoute::Ambiguous,
            Ok(ExistingClaim::Free(binding)) => GrokRoute::Existing(binding),
            Ok(ExistingClaim::Absent) => GrokRoute::None,
        },
        _ => GrokRoute::None,
    }
}

/// Every Grok binding in the managed registry, live or not, as claims on a
/// session and on a leader process.
#[derive(Default)]
struct ManagedGrokClaims {
    sessions: HashSet<String>,
    leaders: HashSet<(i32, u64)>,
}

impl ManagedGrokClaims {
    fn read(managed: Option<&ManagedSessions>) -> Result<Self, ()> {
        let Some(managed) = managed else {
            return Ok(Self::default());
        };
        let bindings = managed.grok_claims().map_err(|_| ())?;
        Ok(Self {
            sessions: bindings.iter().map(|b| b.session_id.clone()).collect(),
            leaders: bindings
                .iter()
                .map(|b| (b.leader_pid, b.leader_start))
                .collect(),
        })
    }

    fn covers(&self, binding: &crate::relay::existing_session::Binding) -> bool {
        self.sessions.contains(&binding.session_id)
            || self
                .leaders
                .contains(&(binding.leader_pid, binding.leader_start))
    }
}

pub(super) enum ExistingClaim {
    Free(crate::relay::existing_session::Binding),
    /// Proved, but the managed registry claims its session or its leader.
    Conflicted,
    Absent,
}

/// The already-open binding of one session, judged against the managed
/// registry. `Err` when either registry cannot be read: a conflict cannot
/// then be ruled out. `Absent` while the route is off.
pub(super) fn existing_grok_claim(
    config: &LocalConfig,
    table: &Arc<dyn ProcessTable>,
    managed: Option<&ManagedSessions>,
    session_id: &str,
) -> Result<ExistingClaim, ()> {
    let Some(paths) = &config.existing_grok else {
        return Ok(ExistingClaim::Absent);
    };
    let claims = ManagedGrokClaims::read(managed)?;
    let registry = enablement::Registry::open(&paths.bindings).map_err(|_| ())?;
    let binding = registry
        .proved_binding(session_id, &ExistingLeaderAuthority::new(table.clone()))
        .map_err(|_| ())?;
    Ok(match binding {
        Some(binding) if claims.covers(&binding) => ExistingClaim::Conflicted,
        Some(binding) => ExistingClaim::Free(binding),
        None => ExistingClaim::Absent,
    })
}

/// Every proved already-open binding no managed claim covers. Empty while
/// the route is off. `Err` when either registry cannot be read, so no
/// conflict can be ruled out.
#[derive(Default)]
pub(super) struct ExistingGrokBindings {
    pub(super) free: Vec<crate::relay::existing_session::Binding>,
}

pub(super) fn existing_grok_bindings(
    config: &LocalConfig,
    table: &Arc<dyn ProcessTable>,
    managed: Option<&ManagedSessions>,
) -> Result<ExistingGrokBindings, ()> {
    let Some(paths) = &config.existing_grok else {
        return Ok(ExistingGrokBindings::default());
    };
    let claims = ManagedGrokClaims::read(managed)?;
    let registry = enablement::Registry::open(&paths.bindings).map_err(|_| ())?;
    let authority = ExistingLeaderAuthority::new(table.clone());
    let mut found = ExistingGrokBindings::default();
    for binding in registry.proved(&authority).map_err(|_| ())? {
        if !claims.covers(&binding) {
            found.free.push(binding);
        }
    }
    Ok(found)
}

/// Reads back a Grok session's model and version through its leader, as
/// `grok::inspect_session` does; tests supply one that starts no Grok.
pub(super) type GrokInspect = Arc<
    dyn Fn(
            &crate::relay::existing_session::Binding,
            Arc<dyn crate::relay::existing_session::grok::Authority>,
        ) -> Result<(String, String), crate::relay::existing_session::Failure>
        + Send
        + Sync,
>;

impl LocalSessions {
    /// Whether a live `grok-open` row can be reached. Never bound, or bound
    /// and proving, it can. A stored binding that no longer proves can be
    /// reached only once its leader is proven dead: delivery then rebinds the
    /// session to the running leader (`rebind_open_grok`), as after Grok
    /// restarts its leader. While that leader is not proven dead, delivery
    /// waits and does not rebind, so the session is not reachable even when
    /// another leader of this user keeps its row live. Fails closed when
    /// either registry cannot be read.
    pub(super) fn grok_open_reachable(&self, session_id: &str) -> bool {
        let Some(paths) = &self.config.existing_grok else {
            return false;
        };
        let Ok(existing) =
            existing_grok_bindings(&self.config, &self.table, self.managed.as_deref())
        else {
            return false;
        };
        if existing
            .free
            .iter()
            .any(|binding| binding.session_id == session_id)
        {
            return true;
        }
        let stored = match enablement::Registry::open(&paths.bindings)
            .map(|registry| registry.stored(session_id))
        {
            Ok(Ok(stored)) => stored,
            _ => return false,
        };
        match stored {
            None => true,
            Some(binding) => {
                use crate::relay::existing_session::grok::Authority;
                use crate::relay::existing_session::grok::ExistingLeaderAuthority;
                ExistingLeaderAuthority::new(self.table.clone()).dead(&binding)
            }
        }
    }

    /// The Grok sessions this user has open, from Grok's own live-session
    /// registry and from `grok agent stdio` processes Paseo is driving, as
    /// `grok-open` rows that adding binds. A session already listed from its
    /// binding, or claimed by the managed registry, is not listed again; a
    /// managed registry that cannot be read lists none, as a conflict cannot
    /// be ruled out. A TUI row is live only while an already-open leader of
    /// this user is running. A Paseo row is live only while that stdio client
    /// is attached to a leader that is running: a `--no-leader` client is
    /// listed and is not deliverable.
    pub(super) fn open_grok_sessions(
        &self,
        existing: &ExistingGrokBindings,
    ) -> Vec<DiscoveredSession> {
        if self.config.existing_grok.is_none() {
            return Vec::new();
        }
        let Ok(claims) = ManagedGrokClaims::read(self.managed.as_deref()) else {
            return Vec::new();
        };
        let bound: HashSet<&str> = existing
            .free
            .iter()
            .map(|binding| binding.session_id.as_str())
            .collect();
        let leader =
            !crate::relay::existing_session::grok::open_leader_pids(&*self.scans, self.config.uid)
                .is_empty();
        crate::relay::grok::discover(
            &self.config.grok,
            &*self.scans,
            self.config.uid,
            leader,
            &|session| bound.contains(session) || claims.sessions.contains(session),
        )
    }

    /// `register_existing` with the provider readback supplied, so tests need
    /// no Grok CLI. A session or leader the managed registry claims is
    /// refused, and so is any session while that registry is unreadable.
    pub(super) fn register_existing_with(
        &self,
        request: enablement::OpenLeaderRequest,
        inspect: &dyn Fn(
            &crate::relay::existing_session::Binding,
            Arc<dyn crate::relay::existing_session::grok::Authority>,
        )
            -> Result<(String, String), crate::relay::existing_session::Failure>,
    ) -> Result<DiscoveredSession, String> {
        let Some(paths) = &self.config.existing_grok else {
            return Err("Already-open Grok registration is turned off.".into());
        };
        let claims = ManagedGrokClaims::read(self.managed.as_deref())
            .map_err(|_| "Managed session registry is unavailable.".to_string())?;
        if claims.sessions.contains(&request.session_id) {
            return Err("This Grok session already has a probe-managed binding.".into());
        }
        let registry = enablement::Registry::open(&paths.bindings)
            .map_err(|_| "The registered Grok binding store is unavailable.".to_string())?;
        if let Some(reason) = crate::relay::grok::paseo_unbindable(
            &self.config.grok,
            &*self.table,
            self.config.uid,
            &request.session_id,
        ) {
            return Err(reason);
        }
        let preferred = self.session_leader_socket(&request.session_id)?;
        let binding = enablement::register_open_leader_preferring(
            &registry,
            self.table.clone(),
            &request,
            &claims.leaders,
            &|binding, authority| {
                let identity = inspect(binding, authority)?;
                verify_grok_attachment(&self.config, self.table.clone(), binding)?;
                Ok(identity)
            },
            preferred.as_deref(),
        )?;
        let mut session = enablement::session(&binding);
        if let Some(title) = crate::relay::grok::binding_title(&binding, &*self.table) {
            session.title = title;
        }
        Ok(session)
    }

    /// The leader socket the client of `session_id` is attached to, from the
    /// process Grok lists for it (the TUI, or a Paseo stdio client that
    /// shares a running leader) and that process's own argv and environment.
    /// `None` when Grok does not list the session as deliverable, including
    /// a Paseo client started with `--no-leader`.
    fn session_leader_socket(&self, session_id: &str) -> Result<Option<PathBuf>, String> {
        session_leader_socket(&self.config, &*self.table, session_id)
    }
}

impl LocalInjector {
    /// Whether the checked snapshot lists this session in its bound directory.
    /// A listed Paseo client may be waiting to reconnect; rebinding separately
    /// requires a verified leader socket before storing a replacement.
    fn grok_session_open(
        &self,
        sessions: &[crate::relay::grok::ActiveSession],
        session_id: &str,
        directory: Option<&Path>,
    ) -> bool {
        sessions.iter().any(|session| {
            session.session_id == session_id
                    // Explicitly detached unified chats cannot regain a shared
                    // leader without a restart, so queued delivery must settle.
                    && !(crate::relay::grok::is_unified_client(&*self.table, session.pid)
                        && self.table.arguments(session.pid).iter().any(|arg| arg == "--no-leader"))
                    && directory.is_none_or(|wanted| {
                        session.cwd.as_deref().is_some_and(|cwd| {
                            let recorded = Path::new(cwd);
                            recorded == wanted
                                || std::fs::canonicalize(recorded).ok()
                                    == std::fs::canonicalize(wanted).ok()
                        })
                    })
        })
    }

    /// Rebinds an already-open Grok session whose leader Grok replaced (as it
    /// does on update) to the leader now running, under the stored
    /// workspace, owner and uid. `Ok(None)` when there is nothing to rebind.
    fn rebind_open_grok(
        &self,
        target: &Target,
        sessions: &[crate::relay::grok::ActiveSession],
    ) -> Result<Option<crate::relay::existing_session::Binding>, String> {
        let Some(paths) = &self.config.existing_grok else {
            return Ok(None);
        };
        let claims = ManagedGrokClaims::read(self.managed.as_deref())
            .map_err(|_| "Managed session registry is unavailable.".to_string())?;
        let registry = enablement::Registry::open(&paths.bindings)
            .map_err(|_| "The registered Grok binding store is unavailable.".to_string())?;
        let inspect = self.grok_inspect.clone();
        let preferred = session_leader_socket_from_rows(sessions, &*self.table, &target.id)?;
        enablement::rebind_replaced_leader(
            &registry,
            self.table.clone(),
            &target.id,
            &|stored| self.grok_session_open(sessions, &stored.session_id, Some(&stored.cwd)),
            &claims.leaders,
            &move |binding, authority| {
                let identity = inspect(binding, authority)?;
                verify_grok_attachment(&self.config, self.table.clone(), binding)?;
                Ok(identity)
            },
            preferred.as_deref(),
        )
    }

    /// The stored binding, whether its current leader can be proved or not.
    fn stored_grok_binding(
        &self,
        target: &Target,
    ) -> Option<crate::relay::existing_session::Binding> {
        let paths = self.config.existing_grok.as_ref()?;
        let registry = enablement::Registry::open(&paths.bindings).ok()?;
        registry.stored(&target.id).ok().flatten()
    }

    /// Whether `pinned` names `binding` or a binding it replaced after its
    /// leader was proven gone. `Err` when the registry cannot be read.
    fn existing_pin_accepts(
        &self,
        binding: &crate::relay::existing_session::Binding,
        pinned: &str,
    ) -> Result<bool, ()> {
        let paths = self.config.existing_grok.as_ref().ok_or(())?;
        let registry = enablement::Registry::open(&paths.bindings).map_err(|_| ())?;
        registry.pin_accepts(binding, pinned).map_err(|_| ())
    }

    /// One delivery to a Grok session through the single route that claims
    /// it. A session both routes claim is refused before either is asked.
    pub(super) fn inject_grok(
        &self,
        target: &Target,
        delivery_id: &str,
        message_id: &str,
        text: &str,
        pinned: Option<&str>,
    ) -> InjectOutcome {
        match grok_route(&self.config, &self.table, self.managed.as_deref(), target) {
            GrokRoute::Managed(binding) => match &self.managed {
                Some(manager) => {
                    self.deliver_managed(manager, target, binding, delivery_id, message_id, text)
                }
                None => InjectOutcome::Refused(
                    "No verified probe-managed route for this session.".into(),
                ),
            },
            GrokRoute::Existing(binding) => {
                self.inject_existing_grok(target, &binding, delivery_id, message_id, text, pinned)
            }
            GrokRoute::Ambiguous => InjectOutcome::Refused(
                "Both Grok routes claim this session; neither binding is used.".into(),
            ),
            GrokRoute::Unavailable => {
                InjectOutcome::Retry("A Grok binding store is unavailable.".into())
            }
            // With the already-open route off, main's managed refusal.
            GrokRoute::None
                if target.kind == SessionKind::Grok && self.config.existing_grok.is_none() =>
            {
                InjectOutcome::Refused("No verified probe-managed route for this session.".into())
            }
            // Grok replaces its own leader on update; a pinned session it
            // still runs is rebound to the new leader and delivered, or waits
            // while the new leader comes up.
            GrokRoute::None if target.kind == SessionKind::GrokOpen && pinned.is_some() => {
                self.rebind_and_deliver_grok(target, delivery_id, message_id, text, pinned)
            }
            GrokRoute::None => {
                InjectOutcome::Refused("No verified Grok route for this session.".into())
            }
        }
    }

    fn inject_existing_grok(
        &self,
        target: &Target,
        binding: &crate::relay::existing_session::Binding,
        delivery_id: &str,
        message_id: &str,
        text: &str,
        pinned: Option<&str>,
    ) -> InjectOutcome {
        // An agent is pinned to the binding it registered against,
        // or to one that binding replaced after its leader was
        // proven gone under the same workspace, owner and uid.
        let accepted = match pinned {
            Some(pinned) => self.existing_pin_accepts(binding, pinned),
            None => Ok(false),
        };
        match accepted {
            Ok(true) => self.deliver_existing_grok(target, delivery_id, message_id, text, pinned),
            Ok(false) => InjectOutcome::Refused(
                "This agent's Grok binding changed; turn this agent off, then add the session again.".into(),
            ),
            Err(()) => InjectOutcome::Retry("A Grok binding store is unavailable.".into()),
        }
    }

    fn rebind_and_deliver_grok(
        &self,
        target: &Target,
        delivery_id: &str,
        message_id: &str,
        text: &str,
        pinned: Option<&str>,
    ) -> InjectOutcome {
        // Waiting is right only while a rebind can still happen: Grok
        // lists the session in the directory the binding was made in.
        let Some(stored) = self.stored_grok_binding(target) else {
            return InjectOutcome::Refused("No verified Grok route for this session.".into());
        };
        let attachment_unknown = || {
            crate::relay::grok::delivery_attachment(&self.config.grok, &*self.table, &stored)
                == crate::relay::grok::ClientAttachment::Unknown
        };
        if attachment_unknown() {
            return InjectOutcome::Waiting(
                "The Grok client attachment cannot yet be verified.".into(),
            );
        }
        // Every rebind decision uses the same successfully read registry.
        // Do not reread an unknown listing into apparent absence or recovery.
        let sessions = match crate::relay::grok::checked_open_sessions(
            &self.config.grok,
            &*self.table,
            &stored,
        ) {
            Ok(sessions) => sessions,
            Err(()) => {
                return InjectOutcome::Waiting(
                    "The Grok session listing cannot yet be read.".into(),
                )
            }
        };
        let still_open = self.grok_session_open(&sessions, &target.id, Some(&stored.cwd));
        match self.rebind_open_grok(target, &sessions) {
            Ok(Some(_binding)) => {
                self.deliver_existing_grok(target, delivery_id, message_id, text, pinned)
            }
            // An unavailable attachment after the snapshot remains retryable.
            _ if attachment_unknown() => {
                InjectOutcome::Waiting("The Grok client attachment cannot yet be verified.".into())
            }
            Ok(None) if still_open => InjectOutcome::Waiting(
                "Grok's leader was replaced; waiting to rebind this session.".into(),
            ),
            Ok(None) => InjectOutcome::Refused("No verified Grok route for this session.".into()),
            Err(message) if still_open => InjectOutcome::Waiting(message),
            Err(message) => InjectOutcome::Refused(message),
        }
    }

    /// One Agent Relay message into an already-open Grok session through the
    /// proved ACP adapter. The binding is proved again from the registry, so
    /// a missing or stale one never reaches the transport.
    fn deliver_existing_grok(
        &self,
        target: &Target,
        delivery_id: &str,
        message_id: &str,
        text: &str,
        pinned: Option<&str>,
    ) -> InjectOutcome {
        use crate::relay::existing_session::{grok, Outcome};
        let Some(paths) = &self.config.existing_grok else {
            return InjectOutcome::Refused("No verified Grok route for this session.".into());
        };
        let Ok(registry) = enablement::Registry::open(&paths.bindings) else {
            return InjectOutcome::Retry(
                "The registered Grok binding store is unavailable.".into(),
            );
        };
        let authority = Arc::new(grok::AttachedClientAuthority::new(
            self.table.clone(),
            self.config.grok.clone(),
        ));
        let outcome = enablement::deliver(
            &registry,
            &paths.journal,
            Arc::new(ExistingLeaderAuthority::new(self.table.clone())),
            Arc::new(grok::SystemAcpTransport::new(authority)),
            &target.id,
            delivery_id,
            message_id,
            text,
            Duration::from_secs(30),
            pinned,
        );
        match outcome {
            Outcome::Delivered { .. } => InjectOutcome::Delivered,
            Outcome::Retry(_) => {
                InjectOutcome::Retry("The registered Grok endpoint is unavailable.".into())
            }
            Outcome::Waiting(_) => {
                InjectOutcome::Waiting("The registered Grok session is not ready.".into())
            }
            Outcome::InDoubt(_) => InjectOutcome::InDoubt(
                "Grok may have accepted this message; operator reconciliation is required.".into(),
            ),
            Outcome::Refused(_) => {
                InjectOutcome::Refused("The registered Grok binding was refused.".into())
            }
        }
    }
}

fn session_leader_socket(
    config: &LocalConfig,
    table: &dyn ProcessTable,
    session_id: &str,
) -> Result<Option<PathBuf>, String> {
    session_leader_socket_from_rows(
        &crate::relay::grok::open_sessions(&config.grok, table, config.uid),
        table,
        session_id,
    )
}

fn session_leader_socket_from_rows(
    sessions: &[crate::relay::grok::ActiveSession],
    table: &dyn ProcessTable,
    session_id: &str,
) -> Result<Option<PathBuf>, String> {
    let session = sessions
        .iter()
        .find(|session| session.session_id == session_id);
    let Some(session) = session else {
        return Ok(None);
    };
    let socket = session_leader_socket_of(table, session.pid);
    if socket.is_none() && crate::relay::grok::is_unified_client(table, session.pid) {
        return Err(
            "This Grok session has no verified shared leader. Restart it with grok --leader."
                .into(),
        );
    }
    Ok(socket)
}

fn verify_grok_attachment(
    config: &LocalConfig,
    table: Arc<dyn ProcessTable>,
    binding: &crate::relay::existing_session::Binding,
) -> Result<(), crate::relay::existing_session::Failure> {
    use crate::relay::existing_session::grok::{AttachedClientAuthority, Authority};
    AttachedClientAuthority::new(table, config.grok.clone())
        .verify(binding)
        .then_some(())
        .ok_or(crate::relay::existing_session::Failure::IdentityMismatch)
}
