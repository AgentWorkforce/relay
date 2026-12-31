use super::control;
use super::session::ConnectSession;
use super::types::{connect_internal_error, ConnectAvailability};
use crate::relay::daemon::Core;
use crate::relay::delivery::policy;
use crate::relay::delivery::{preview, DeliveryActivity, DeliveryOutcome, DeliverySettlement};
use crate::relay::outbound::OutboundError;
use crate::relay::store::Target;
use chrono::{DateTime, Utc};
use serde_json::Value;

/// How long past its saved expiry a joined Connect stays open while Cloud
/// cannot confirm whether the host extended it.
pub(crate) const CONNECT_EXPIRY_GRACE_MS: i64 = 15 * 60 * 1000;

/// How long a credential whose expiry Cloud could not confirm waits before
/// it is asked again.
pub(crate) const CONNECT_EXPIRY_RETRY_MS: i64 = 60 * 1000;

/// Cloud's answer that a Connect is over, or (self-hosted Control) that
/// the host removed this seat from it.
pub(super) fn terminal_connect_error(error: &OutboundError) -> bool {
    control::terminal(error)
}

/// What [`Core::confirm_connect_expiry`] found.
#[derive(Debug)]
pub(crate) enum ExpiryCheck {
    /// Still open; the session carries any later expiry Cloud reported.
    Open(Box<ConnectSession>),
    /// Over, with the code to close it under.
    Gone(String),
}

pub(super) fn connect_notice(session: &ConnectSession, code: &str) -> (String, &'static str) {
    if code == "connect_removed" {
        return (
            format!("connect-removed-{}", session.connect_id),
            "[Relay Connect] The host removed this session from the Connect. Its local credential was removed.",
        );
    }
    let ended = code != "connect_expired";
    (
        format!(
            "connect-{}-{}",
            if ended { "ended" } else { "expired" },
            session.connect_id
        ),
        if ended {
            "[Relay Connect] This Connect ended. Its local credential was removed."
        } else {
            "[Relay Connect] This Connect expired. Its local credential was removed."
        },
    )
}

impl Core {
    /// Whether `target` asks its owner through the Relay Connect room it
    /// joined: a hosted room has an owner inbox route; a self-hosted Control
    /// room has none, so its session asks through its workspace instead.
    pub(crate) fn owner_questions_via_connect(&self, target: &Target) -> bool {
        self.connect_for(target)
            .is_some_and(|room| !room.is_control_room())
    }

    pub(crate) fn connect_for(&self, target: &Target) -> Option<ConnectSession> {
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .get(&target.key())
            .cloned()
    }

    /// Saves a seat just joined or adopted for its session, then polls it
    /// at once. `held`, a seat delivery lock its caller took for a bearer
    /// rotation, is released once the seat is saved.
    pub(crate) fn save_connect_seat(
        &self,
        adopted: ConnectSession,
        held: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<(), OutboundError> {
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(adopted)
            .map_err(|_| {
                OutboundError::new(
                    500,
                    "connect_save_failed",
                    "This Connect could not be saved locally.",
                )
            })?;
        drop(held);
        if let Some(core) = self.arc() {
            tokio::spawn(async move {
                core.poll_connects().await;
            });
        }
        Ok(())
    }

    pub(crate) fn connect_delivery_public(&self, session: &ConnectSession) -> Option<Value> {
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .delivery_public(&session.agent_id)
    }

    pub(crate) fn remove_connect(&self, target: &Target, agent_id: &str) -> bool {
        let (removed, pending) = {
            let mut state = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pending = state.cancellable_pending_for(agent_id);
            let removed = state
                .remove(target, Some(agent_id), false)
                .ok()
                .flatten()
                .is_some();
            (removed, pending)
        };
        if removed {
            for message_id in pending {
                self.plugins.injector.cancel_connect(target, &message_id);
            }
        }
        removed
    }

    pub(crate) fn leave_connect(
        &self,
        target: &Target,
        agent_id: &str,
    ) -> std::io::Result<Option<ConnectSession>> {
        let (removed, pending) = {
            let mut state = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pending = state.cancellable_pending_for(agent_id);
            let removed = state.remove(target, Some(agent_id), true)?;
            (removed, pending)
        };
        if removed.is_some() {
            for message_id in pending {
                self.plugins.injector.cancel_connect(target, &message_id);
            }
        }
        Ok(removed)
    }

    pub(crate) fn connect_notice(&self, session: &ConnectSession, code: &str) {
        let injector = self.plugins.injector.clone();
        let target = session.target.clone();
        let (id, text) = connect_notice(session, code);
        tokio::task::spawn_blocking(move || injector.inject_connect(&target, &id, text));
    }

    /// Checks the public invite without an account credential. Relaycast
    /// deletes a Connect workspace by invalidating its participant tokens,
    /// so its 401 alone cannot distinguish an ended Connect from a bad token.
    /// A self-hosted room's invitation is its JSON one, the only one Control
    /// serves.
    pub(crate) async fn connect_availability(
        &self,
        session: &ConnectSession,
    ) -> Result<ConnectAvailability, OutboundError> {
        let client = self.plugins.connect_cloud.clone();
        let connect_id = session.connect_id.clone();
        let id = connect_id.clone();
        let site = session.site().to_owned();
        let control_room = session.is_control_room();
        tokio::task::spawn_blocking(move || {
            if control_room {
                client.control_availability(&site, &id)
            } else {
                client.availability(&site, &id)
            }
        })
        .await
        .unwrap_or_else(|_| Err(connect_internal_error("availability", &connect_id)))
    }

    /// Whether a joined Connect whose saved expiry has passed is really over.
    /// A host can extend a room after its participants joined, and only
    /// Cloud's clock decides when it ends, so the saved expiry is confirmed
    /// with Cloud's roster before the credential is closed. A later expiry is
    /// saved and the session stays open. When Cloud cannot be reached the
    /// session stays open for [`CONNECT_EXPIRY_GRACE_MS`] past its saved
    /// expiry and is then closed, as before.
    pub(crate) async fn confirm_connect_expiry(&self, session: &ConnectSession) -> ExpiryCheck {
        // Callers hold the credential's `connect:<agent_id>` lock, so checks
        // of one credential never overlap. Their snapshot may still predate a
        // check that extended it, so decide on the saved session.
        let saved = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .get(&session.target.key())
            .filter(|saved| saved.agent_id == session.agent_id)
            .cloned();
        let Some(session) = saved else {
            // Left or replaced meanwhile: nothing of this credential remains.
            return ExpiryCheck::Gone("connect_ended".into());
        };
        if !session.expired() {
            return ExpiryCheck::Open(Box::new(session));
        }
        let now = Utc::now();
        let past_grace = DateTime::parse_from_rfc3339(&session.expires_at)
            .map(|at| now.timestamp_millis() - at.timestamp_millis() > CONNECT_EXPIRY_GRACE_MS)
            .unwrap_or(true);
        // While Cloud is unreachable, ask again only after a pause, so a
        // locally expired credential cannot hold up every poll for the whole
        // grace period with a lookup that times out. A self-hosted seat
        // whose bearer was refused while its room is open (below) waits out
        // the pause past the grace period too, instead of asking every pass
        // until its new bearer arrives.
        if (!past_grace || session.is_control_room())
            && self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .expiry_retry_pending(&session.agent_id, now.timestamp_millis())
        {
            return ExpiryCheck::Open(Box::new(session));
        }
        let answer = if session.is_control_room() {
            match self.fetch_control_expiry(&session).await {
                Ok(answer) => answer,
                Err(check) => return check,
            }
        } else {
            let client = self.plugins.connect_cloud.clone();
            let connect_id = session.connect_id.clone();
            let token = session.token.clone();
            let site = session.site().to_owned();
            tokio::task::spawn_blocking(move || client.expiry(&site, &connect_id, &token))
                .await
                .unwrap_or_else(|_| Err(connect_internal_error("expiry", &session.connect_id)))
        };
        self.apply_expiry_answer(session, answer, past_grace)
    }

    async fn fetch_control_expiry(
        &self,
        session: &ConnectSession,
    ) -> Result<Result<Option<String>, OutboundError>, ExpiryCheck> {
        // A self-hosted room reports its current expiry in its status.
        let answer = self
            .control_call(
                session,
                "GET",
                "status",
                None,
                control::CONTROL_POLL_TIMEOUT,
            )
            .await
            .map(|status| status["expires_at"].as_str().map(str::to_string));
        // A refused bearer says nothing about the room: a host's create
        // retry rotates it, and the seat waits for the new bearer
        // (`connect_join` with a `seat_token`) to confirm or refuse the
        // room. Only the public invitation can say the room is over.
        if matches!(&answer, Err(error) if error.code == "connect_unauthorized") {
            match self.connect_availability(session).await {
                Ok(ConnectAvailability::Gone { code, .. }) => {
                    return Err(ExpiryCheck::Gone(code));
                }
                Ok(ConnectAvailability::Active) => {
                    self.connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .record_expiry_check(
                            &session.agent_id,
                            Some(Utc::now().timestamp_millis() + CONNECT_EXPIRY_RETRY_MS),
                        );
                    return Err(ExpiryCheck::Open(Box::new(session.clone())));
                }
                // Unknown: as for an unreachable room, below.
                Err(_) => {}
            }
        }
        Ok(answer)
    }

    fn apply_expiry_answer(
        &self,
        session: ConnectSession,
        answer: Result<Option<String>, OutboundError>,
        past_grace: bool,
    ) -> ExpiryCheck {
        let now = Utc::now();
        let unreachable = matches!(&answer, Err(error) if !terminal_connect_error(error));
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_expiry_check(
                &session.agent_id,
                unreachable.then(|| now.timestamp_millis() + CONNECT_EXPIRY_RETRY_MS),
            );
        match answer {
            Ok(Some(at))
                if DateTime::parse_from_rfc3339(&at)
                    .is_ok_and(|at| at.with_timezone(&Utc) > now) =>
            {
                let updated = self
                    .connect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_expiry(&session.target, &session.agent_id, &at);
                match updated {
                    Ok(Some(updated)) => ExpiryCheck::Open(Box::new(updated)),
                    Ok(None) => ExpiryCheck::Gone("connect_ended".into()),
                    Err(_) => {
                        let mut extended = session;
                        extended.expires_at = at;
                        ExpiryCheck::Open(Box::new(extended))
                    }
                }
            }
            Ok(_) => ExpiryCheck::Gone("connect_expired".into()),
            Err(error) if terminal_connect_error(&error) => ExpiryCheck::Gone(error.code),
            Err(_) if past_grace => ExpiryCheck::Gone("connect_expired".into()),
            Err(_) => ExpiryCheck::Open(Box::new(session)),
        }
    }

    pub(crate) fn close_connect(&self, session: &ConnectSession, code: &str) -> bool {
        let removed = self.remove_connect(&session.target, &session.agent_id);
        if removed {
            self.connect_notice(session, code);
        }
        removed
    }

    /// Puts a Connect delivery's settlement on the activity list, beside
    /// the deliveries of this computer's registered agents.
    pub(super) fn record_connect_activity(
        &self,
        session: &ConnectSession,
        delivery: &policy::Delivery,
        outcome: DeliveryOutcome,
        detail: Option<String>,
        settlement: Option<DeliverySettlement>,
    ) {
        self.record_activity(DeliveryActivity {
            at_ms: Utc::now().timestamp_millis(),
            agent: session.agent_name.clone(),
            sender: delivery.sender.clone(),
            preview: preview(delivery),
            outcome,
            detail,
            settlement,
        });
    }
}
