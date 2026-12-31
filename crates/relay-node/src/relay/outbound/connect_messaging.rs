//! Sending messages in hosted and self-hosted Relay Connect rooms.

use super::connect_send::{self, ConnectSendKey};
use super::error::{connect_gone_error, control_outcome_unknown, relaycast_failure_cause};
use super::{Outbound, OutboundError, Request};
use crate::relay::client;
use crate::relay::connect::{ConnectAvailability, ConnectSession};
use crate::relay::connect_presence::RosterEntry;
use crate::relay::links::Endpoint;
use serde_json::{json, Value};

impl Outbound {
    pub(super) async fn connect_send(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let (to, text) = connect_send::parse_request(request)?;
        let (session, joined) = self.connect_session(pid, uid).await?;
        self.admit(&session.target.key())?;
        if joined.is_control_room() {
            return self
                .connect_send_control(&joined, to, text, request.header("idempotency-key"))
                .await;
        }
        let roster = self.connect_roster(&session, &joined).await?;
        let participant_names = joined.participant_names(roster.as_deref());
        let key = ConnectSendKey::from_header(request.header("idempotency-key"));
        let recipients = self.connect_broadcasts.recipients(
            &joined,
            &key,
            to,
            (self.clock)(),
            connect_send::recipients(to, &joined.agent_name, &participant_names)?,
        );
        let sent = self
            .send_hosted_connect_batch(&joined, roster.as_deref(), recipients, text, &key)
            .await?;
        // A reply can follow only once the message is out: wake the inbox
        // again now, so a pass that ran between the roster read and the
        // send does not leave the reply to the slow cadence.
        if !sent.is_empty() {
            self.core.wake_connect_inbox(&joined);
        }
        let offline: Vec<&str> = sent
            .iter()
            .filter(|receipt| receipt["recipient_online"] == false)
            .filter_map(|receipt| receipt["to"].as_str())
            .collect();
        let mut result = json!({"sent": sent});
        if let Some(warning) = crate::relay::connect_presence::offline_warning(&offline) {
            result["warning"] = json!(warning);
        }
        Ok(result)
    }

    async fn send_hosted_connect_batch(
        &self,
        joined: &ConnectSession,
        roster: Option<&[RosterEntry]>,
        recipients: Vec<String>,
        text: &str,
        key: &ConnectSendKey,
    ) -> Result<Vec<Value>, OutboundError> {
        let mut sent: Vec<Value> = Vec::new();
        for name in recipients {
            let message = match self
                .send_hosted_connect_recipient(joined, &name, text, key)
                .await
            {
                Ok(message) => message,
                Err(error) => return Err(key.after_partial_delivery(error, &sent)),
            };
            let online = crate::relay::connect_presence::recipient_online(roster, &name);
            sent.push(crate::relay::connect_presence::send_receipt(
                &name,
                message.message_id.as_deref(),
                online,
            ));
        }
        Ok(sent)
    }

    async fn send_hosted_connect_recipient(
        &self,
        joined: &ConnectSession,
        name: &str,
        text: &str,
        key: &ConnectSendKey,
    ) -> Result<client::Sent, OutboundError> {
        let idempotency_key = key.for_recipient(name);
        match client::send_dm(
            &joined.base_url,
            &joined.token,
            &Endpoint::Name(name.to_owned()),
            text,
            Some(idempotency_key),
        )
        .await
        {
            Ok(sent) => Ok(sent),
            Err(error) => Err(self
                .handle_hosted_connect_send_error(joined, name, key, error)
                .await),
        }
    }

    async fn handle_hosted_connect_send_error(
        &self,
        joined: &ConnectSession,
        name: &str,
        key: &ConnectSendKey,
        error: relaycast::RelayError,
    ) -> OutboundError {
        if connect_send::retry_history_is_ambiguous(&error) {
            // A final rejection describes only the last SDK attempt.
            // An earlier retryable 5xx may have followed a persisted
            // message, so auth/not-found/admission final states cannot
            // erase that ambiguous history.
            crate::relay::connect::log_connect_failure(
                "send",
                &joined.connect_id,
                "connect_upstream_error",
                &relaycast_failure_cause(&error),
            );
            return key.exhausted_retry_error(&error, name);
        }
        if matches!(
            &error,
            relaycast::RelayError::Api { status: 404, .. }
                if matches!(error.code(), Some("agent_not_found" | "address_not_found"))
        ) {
            return OutboundError::relaycast(&error);
        }
        if matches!(
            error,
            relaycast::RelayError::Api {
                status: 404 | 410,
                ..
            }
        ) {
            self.close_connect_serialized(joined, "connect_ended").await;
            return OutboundError::new(410, "connect_ended", "This Connect expired or ended.");
        }
        if error.is_auth_rejection() {
            return self
                .handle_hosted_connect_auth_rejection(joined, &error)
                .await;
        }
        if error.status().is_none() {
            crate::relay::connect::log_connect_failure(
                "send",
                &joined.connect_id,
                "connect_unreachable",
                &relaycast_failure_cause(&error),
            );
            return OutboundError::new(
                503,
                "connect_unreachable",
                format!(
                    "Relay Connect could not be reached; the delivery outcome for the message to {name} is unknown. {}",
                    key.retry_instruction()
                ),
            );
        }
        if error.status().is_some_and(|status| status >= 500) {
            crate::relay::connect::log_connect_failure(
                "send",
                &joined.connect_id,
                "connect_upstream_error",
                &relaycast_failure_cause(&error),
            );
            let retry = key.retry_instruction();
            return OutboundError::new(
                502,
                "connect_upstream_error",
                format!(
                    "Relay Connect's server failed (HTTP {}, {}); the delivery outcome for the message to {name} is unknown. {retry}",
                    error.status().unwrap_or_default(),
                    error.code().unwrap_or("unknown_error")
                ),
            );
        }
        OutboundError::relaycast(&error)
    }

    async fn handle_hosted_connect_auth_rejection(
        &self,
        joined: &ConnectSession,
        error: &relaycast::RelayError,
    ) -> OutboundError {
        match self.core.connect_availability(joined).await {
            Ok(ConnectAvailability::Gone { code, message }) => {
                self.close_connect_serialized(joined, &code).await;
                connect_gone_error(&code, message)
            }
            Ok(ConnectAvailability::Active) => {
                crate::relay::connect::log_connect_failure(
                    "send",
                    &joined.connect_id,
                    "connect_auth_rejected",
                    &relaycast_failure_cause(error),
                );
                OutboundError::new(
                    503,
                    "connect_auth_rejected",
                    "Relay Connect refused this session's credential although the Connect is still open. This can happen briefly after the host changes; retry once.",
                )
            }
            Err(error) => error,
        }
    }

    /// Sends in a self-hosted room: one message to `to`, or one to everyone
    /// else when `to` is absent. Control has no send idempotency, so an
    /// answer lost in transit is reported as unknown rather than retried.
    async fn connect_send_control(
        &self,
        joined: &ConnectSession,
        to: Option<&str>,
        text: &str,
        key: Option<&str>,
    ) -> Result<Value, OutboundError> {
        use crate::relay::connect::{control_send_hash, control_send_slot, ControlSendStart};
        if to == Some(joined.agent_name.as_str()) {
            return Err(OutboundError::new(
                400,
                "invalid_recipient",
                "Cannot send to this session itself.",
            ));
        }
        // Control's send takes no idempotency key: a caller's key is kept
        // here instead, so repeating it within the record's 24 hours never
        // sends the message twice.
        let slot = key.map(|key| control_send_slot(joined, key));
        if let Some(slot) = &slot {
            let start = self
                .core
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .begin_control_send(slot, &control_send_hash(to, text));
            match start {
                Ok(ControlSendStart::Send) => {}
                Ok(ControlSendStart::Replay(answer)) => return Ok(answer),
                Ok(ControlSendStart::Unresolved) => return Err(control_outcome_unknown(503)),
                Ok(ControlSendStart::Conflict) => {
                    return Err(OutboundError::new(
                        409,
                        "idempotency_key_reused",
                        "This Idempotency-Key was already used for a different message.",
                    ))
                }
                Err(_) => {
                    return Err(OutboundError::new(
                        503,
                        "connect_state_unavailable",
                        "The send could not be recorded, so it was not sent. Retry it.",
                    ))
                }
            }
        }
        let result = self.connect_send_control_once(joined, to, text).await;
        if let Some(slot) = &slot {
            let settled = match &result {
                Ok(answer) => Some(Some(answer.clone())),
                // Unknown: stays unresolved, and a repeat reports that.
                Err(error) if error.code == "connect_outcome_unknown" => None,
                // Refused before anything was stored: the key is free again.
                Err(_) => Some(None),
            };
            if let Some(answer) = settled {
                self.core
                    .connect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .finish_control_send(slot, answer);
            }
        }
        result
    }

    async fn connect_send_control_once(
        &self,
        joined: &ConnectSession,
        to: Option<&str>,
        text: &str,
    ) -> Result<Value, OutboundError> {
        let mut body = json!({"text": text});
        if let Some(to) = to {
            body["to"] = json!(to);
        }
        let answer = self
            .core
            .control_call(
                joined,
                "POST",
                "send",
                Some(body),
                crate::relay::connect::control::CONTROL_TIMEOUT,
            )
            .await;
        let sent = match answer {
            Ok(sent) => sent,
            Err(error) => return Err(self.map_control_send_error(joined, error).await),
        };
        // A success must carry a readable receipt: an empty or broken body
        // says nothing of whether the message was stored, so it is not
        // reported as sent to nobody. An empty `deliveries` list is valid.
        let message_id = sent["message_id"].as_str().filter(|id| !id.is_empty());
        let names: Option<Vec<&str>> = sent["deliveries"].as_array().and_then(|deliveries| {
            deliveries
                .iter()
                .map(|delivery| delivery["to"].as_str())
                .collect()
        });
        let (Some(message_id), Some(names)) = (message_id, names) else {
            crate::relay::connect::log_connect_failure(
                "send",
                &joined.connect_id,
                "connect_outcome_unknown",
                "unreadable_receipt",
            );
            return Err(control_outcome_unknown(502));
        };
        let receipts: Vec<Value> = names
            .into_iter()
            .map(|name| crate::relay::connect_presence::send_receipt(name, Some(message_id), None))
            .collect();
        self.core.wake_connect_inbox(joined);
        let mut result = json!({"sent": receipts});
        if receipts.is_empty() {
            result["warning"] =
                json!("Nobody else is in this Connect yet, so nobody received the message.");
        }
        Ok(result)
    }

    async fn map_control_send_error(
        &self,
        joined: &ConnectSession,
        error: OutboundError,
    ) -> OutboundError {
        if crate::relay::connect::control::terminal(&error) {
            self.close_connect_serialized(joined, &error.code).await;
            return connect_gone_error(&error.code, error.message);
        }
        if error.code == "connect_recipient_not_found" {
            return OutboundError::new(
                404,
                "participant_not_found",
                "That participant is not in this Connect.",
            );
        }
        if error.code == "connect_unauthorized" {
            return match self.core.connect_availability(joined).await {
                Ok(ConnectAvailability::Gone { code, message }) => {
                    self.close_connect_serialized(joined, &code).await;
                    connect_gone_error(&code, message)
                }
                _ => OutboundError::new(
                    503,
                    "connect_auth_rejected",
                    "Relay Connect refused this session's room credential although the Connect is still open.",
                ),
            };
        }
        // Refused before anything was stored: safe to send again.
        if error.code == "connect_busy" {
            return error;
        }
        if error.status >= 500 {
            return control_outcome_unknown(error.status);
        }
        error
    }
}
