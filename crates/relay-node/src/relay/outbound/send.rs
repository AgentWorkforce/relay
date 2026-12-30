//! `POST /send`: request validation, reply parent verification, file upload,
//! gate renewal retry, and receipt formatting.

use super::send_files::{requested_files, upload_files, Attached};
use super::{delegation, retry_unkeyed_after, send_trace, Outbound, OutboundError};
use crate::relay::client::{self, Sent};
use crate::relay::links::Endpoint;
use crate::relay::store::{Registration, ReplyRoute};
use crate::relay::workspace::Secret;
use serde_json::{json, Map, Value};
use std::time::Duration;

#[derive(Clone, Copy)]
enum SendDestination<'a> {
    Channel(&'a str),
    Direct(&'a Endpoint),
}

struct ParsedSend<'a> {
    channel: Option<String>,
    endpoint: Option<Endpoint>,
    text: &'a str,
    paths: Vec<String>,
    owner_approval: Option<Map<String, Value>>,
}

struct SendDispatch<'a> {
    destination: SendDestination<'a>,
    registration: &'a Registration,
    text: &'a str,
    reply_to: Option<&'a str>,
    attachments: &'a [String],
    owner_approval: Option<&'a Map<String, Value>>,
}

fn recipient_error() -> OutboundError {
    OutboundError::new(
        400,
        "invalid_recipient",
        "Name exactly one destination: \"to\" (agent name), \"address\" (agent@machine), or \"channel\".",
    )
}

fn parse_send_request<'a>(
    request: &'a Map<String, Value>,
) -> Result<ParsedSend<'a>, OutboundError> {
    if request.contains_key("from") {
        return Err(OutboundError::new(
            400,
            "sender_not_allowed",
            "The sender is the calling session; do not name one.",
        ));
    }
    let by_address = request.contains_key("address");
    let by_name = request.contains_key("to");
    let by_channel = request.contains_key("channel");
    if usize::from(by_address) + usize::from(by_name) + usize::from(by_channel) != 1 {
        return Err(recipient_error());
    }
    let channel = if by_channel {
        Some(parse_send_channel(&request["channel"])?)
    } else {
        None
    };
    let endpoint = if by_channel {
        None
    } else {
        Some(parse_send_endpoint(
            &request[if by_address { "address" } else { "to" }],
            by_address,
        )?)
    };
    let text = request
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| OutboundError::new(400, "invalid_text", "The message has no text."))?;
    record_send_trace_recipient(channel.as_deref(), endpoint.as_ref());
    let paths = requested_files(request)?;
    let owner_approval = delegation::requested_owner_approval(request)?;
    if owner_approval.is_some() && request.contains_key("reply_to") {
        return Err(OutboundError::new(
            400,
            "invalid_owner_approval",
            "An owner approval goes on a direct message or channel post, not a reply.",
        ));
    }
    Ok(ParsedSend {
        channel,
        endpoint,
        text,
        paths,
        owner_approval,
    })
}

fn parse_send_channel(value: &Value) -> Result<String, OutboundError> {
    value
        .as_str()
        .map(str::trim)
        .map(|value| value.strip_prefix('#').unwrap_or(value))
        .filter(|value| {
            !value.is_empty()
                && !value.starts_with('#')
                && value.chars().count() <= 200
                && !value
                    .chars()
                    .any(|character| character.is_whitespace() || character.is_control())
        })
        .map(str::to_owned)
        .ok_or_else(recipient_error)
}

fn parse_send_endpoint(value: &Value, by_address: bool) -> Result<Endpoint, OutboundError> {
    let raw = value
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(recipient_error)?;
    let endpoint = Endpoint::parse(raw).map_err(|error| {
        let code = if by_address {
            "invalid_address"
        } else {
            "invalid_recipient"
        };
        OutboundError::new(400, code, error.to_string())
    })?;
    if by_address && !endpoint.is_address() {
        return Err(OutboundError::new(
            400,
            "invalid_address",
            "An address must be of the form \"agent@machine\".",
        ));
    }
    Ok(endpoint)
}

fn record_send_trace_recipient(channel: Option<&str>, endpoint: Option<&Endpoint>) {
    match (channel, endpoint) {
        (Some(channel), _) => send_trace::recipient(&format!("#{channel}")),
        (None, Some(endpoint)) => send_trace::recipient(endpoint.value()),
        (None, None) => {}
    }
}

fn build_send_answer(
    registration: &Registration,
    destination: SendDestination<'_>,
    sent: Sent,
    reply_to: Option<&str>,
    reply_binding: Option<&(ReplyRoute, bool)>,
    attached: &[Attached],
) -> Value {
    let mut answer = match destination {
        SendDestination::Channel(channel) => json!({
            "from": registration.name,
            "channel": channel,
            "message_id": sent.message_id,
        }),
        SendDestination::Direct(endpoint) => {
            let mut answer = json!({
                "from": registration.name,
                // The caller's requested recipient. For a reply this is
                // not a resolved route; see "reply" below.
                "to": endpoint.value(),
                "message_id": sent.message_id,
                "conversation_id": sent.conversation_id,
                "recipients": sent.recipients,
                "delivery": sent.delivery,
            });
            if let (Some(parent), Some((route, verified_direct))) = (reply_to, reply_binding) {
                answer["reply"] = json!({
                    "parent": parent,
                    "requested_to": endpoint.value(),
                    // Only a conversation Relaycast confirmed private to
                    // the recipient is direct; otherwise the parent's own.
                    "destination": if *verified_direct { "direct" } else { route.destination() },
                    "parent_kind": route.kind,
                    "channel_id": route.channel_id,
                    "recipient_checked": verified_direct,
                });
            }
            answer
        }
    };
    if !attached.is_empty() {
        answer["attachments"] = attached
            .iter()
            .map(|a| {
                json!({
                    "file_id": a.file_id,
                    "filename": a.filename,
                    "content_type": a.content_type,
                    "size_bytes": a.size_bytes,
                })
            })
            .collect();
    }
    answer
}

impl Outbound {
    pub async fn send(
        &self,
        pid: i32,
        uid: u32,
        request: &Map<String, Value>,
        idempotency_key: Option<String>,
    ) -> Result<Value, OutboundError> {
        let parsed = parse_send_request(request)?;
        let (session, registration, initial_token) = self.authorize_sender(pid, uid).await?;
        let reply_to = self.resolve_reply_to(
            request,
            &registration,
            parsed.channel.is_some(),
            !parsed.paths.is_empty(),
        )?;
        self.admit(&session.target.key())?;
        // A gate agent's token is read again under its renewal lock, held
        // through the uploads and the send: a renewal revokes the token it
        // replaces, and a send refused with that one would leave a claimed
        // automatic answer unsent. A workspace-key agent takes no lock.
        let _renewals = match &registration.gate {
            Some(_) => Some(
                self.core
                    .gate_locks
                    .get(&registration.name)
                    .lock_owned()
                    .await,
            ),
            None => None,
        };
        let mut token = match &registration.gate {
            Some(_) => self.current_gate_token(&registration)?,
            None => initial_token,
        };
        // Checked under the renewal lock with the current token, after the
        // session's rate limit and before anything is uploaded, claimed or
        // sent (relay#2331).
        let reply_binding = self
            .verify_reply_binding(
                &registration,
                &mut token,
                reply_to.as_ref(),
                parsed.endpoint.as_ref(),
            )
            .await?;
        let reply_to = reply_to.map(|(parent, _)| parent);
        // Every file is uploaded before anything is claimed or sent: a file
        // that cannot be sent leaves no half-sent message and no lost
        // automatic answer behind.
        let confine = (session.directory.clone(), &self.core.config);
        send_trace::mark(send_trace::Stage::Uploading);
        let attached = upload_files(&registration.base_url, &token, parsed.paths, confine).await?;
        let attachments: Vec<String> = attached.iter().map(|a| a.file_id.clone()).collect();
        if let Some(endpoint) = &parsed.endpoint {
            self.core
                .claim_socket_reply(&registration.name, endpoint, reply_to.as_deref())
                .map_err(|error| OutboundError::from_rpc(&error, "save_failed"))?;
        }
        let destination = match (&parsed.channel, &parsed.endpoint) {
            (Some(channel), None) => SendDestination::Channel(channel.as_str()),
            (None, Some(endpoint)) => SendDestination::Direct(endpoint),
            _ => return Err(recipient_error()),
        };
        let dispatch = SendDispatch {
            destination,
            registration: &registration,
            text: parsed.text,
            reply_to: reply_to.as_deref(),
            attachments: &attachments,
            owner_approval: parsed.owner_approval.as_ref(),
        };
        let sent = self
            .send_with_retries(&dispatch, idempotency_key, &mut token)
            .await?;
        send_trace::mark(send_trace::Stage::Receipt);
        let sent = self.settle(sent, &registration, &parsed.endpoint).await?;
        Ok(build_send_answer(
            &registration,
            destination,
            sent,
            reply_to.as_deref(),
            reply_binding.as_ref(),
            &attached,
        ))
    }

    /// The sender may be an alias, with a token of its own. Read after the
    /// lock wait: only while the name is still this session's agent, never
    /// another session that took the name up meanwhile.
    pub(super) fn current_gate_token(
        &self,
        registration: &Registration,
    ) -> Result<Secret, OutboundError> {
        self.core
            .store
            .read(|s| s.credential_named(&registration.name))
            .filter(|(current, _)| {
                current.agent_id == registration.agent_id && current.target == registration.target
            })
            .map(|(_, token)| token)
            .ok_or_else(OutboundError::not_registered)
    }

    async fn send_with_retries(
        &self,
        dispatch: &SendDispatch<'_>,
        idempotency_key: Option<String>,
        token: &mut Secret,
    ) -> Result<Result<Sent, relaycast::RelayError>, OutboundError> {
        send_trace::mark(send_trace::Stage::Writing);
        let mut first = self
            .dispatch_send(dispatch, idempotency_key.clone(), token.clone())
            .await;
        // relaygate refused the gate agent's token (it expired): nothing was
        // sent, so it registers again, once, under the lock held above, and
        // the send is repeated with the new token. A second refusal stands.
        if dispatch.registration.gate.is_some()
            && first
                .as_ref()
                .is_err_and(crate::relay::sdk_gaps::is_gate_unauthenticated)
            && self
                .core
                .renew_gate_locked(&dispatch.registration.name, Some(token))
                .await
                == crate::relay::agents::Renewal::Renewed
        {
            *token = self.current_gate_token(dispatch.registration)?;
            first = self
                .dispatch_send(dispatch, idempotency_key.clone(), token.clone())
                .await;
        }
        match first {
            // An unkeyed first attempt stays on Relaycast's fast path. A
            // refused TCP connection cannot have reached the server, so only
            // that unambiguous transport failure is retried with a generated
            // key. Timeouts and mid-response failures may have committed and
            // are returned to the caller instead of risking a second message.
            Err(error) if idempotency_key.is_none() && retry_unkeyed_after(&error) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let key = format!("probe-send-v1-{}", crate::relay::store::random_uuid());
                send_trace::retry_key(&key);
                Ok(self.dispatch_send(dispatch, Some(key), token.clone()).await)
            }
            result => Ok(result),
        }
    }

    async fn dispatch_send(
        &self,
        dispatch: &SendDispatch<'_>,
        key: Option<String>,
        token: Secret,
    ) -> Result<Sent, relaycast::RelayError> {
        // A delegate's owner approval goes to Relaycast beside the text,
        // exactly as the session gave it (`relay::delegation`).
        if let Some(approval) = dispatch.owner_approval {
            return self
                .dispatch_owner_approval(dispatch, approval, key, token)
                .await;
        }
        let base = &dispatch.registration.base_url;
        match dispatch.destination {
            SendDestination::Channel(channel) => {
                self.post(
                    dispatch.registration,
                    &token,
                    channel,
                    dispatch.text,
                    dispatch.attachments,
                    key,
                )
                .await
            }
            SendDestination::Direct(endpoint) => {
                match (dispatch.reply_to, dispatch.attachments.is_empty()) {
                    (Some(parent), _) => {
                        client::reply(base, &token, parent, dispatch.text, key).await
                    }
                    (None, true) => {
                        client::send_dm(base, &token, endpoint, dispatch.text, key).await
                    }
                    (None, false) => {
                        client::send_dm_with_attachments(
                            base,
                            &token,
                            endpoint,
                            dispatch.text,
                            dispatch.attachments,
                            key,
                        )
                        .await
                    }
                }
            }
        }
    }

    async fn dispatch_owner_approval(
        &self,
        dispatch: &SendDispatch<'_>,
        approval: &Map<String, Value>,
        key: Option<String>,
        token: Secret,
    ) -> Result<Sent, relaycast::RelayError> {
        use client::ApprovalDestination;
        let base = &dispatch.registration.base_url;
        let (approval_dest, channel_name) = match dispatch.destination {
            SendDestination::Channel(channel) => {
                (ApprovalDestination::Channel(channel), Some(channel))
            }
            SendDestination::Direct(endpoint) => (ApprovalDestination::Direct(endpoint), None),
        };
        let sent = client::send_with_owner_approval(
            base,
            &token,
            approval_dest,
            dispatch.text,
            dispatch.attachments,
            approval,
            key.clone(),
        )
        .await;
        match (sent, channel_name) {
            (Err(error), Some(channel)) if super::channels::not_a_member(&error) => {
                client::join_channel(base, &token, channel).await?;
                self.leave_as_forwarder(dispatch.registration, channel)
                    .await;
                client::send_with_owner_approval(
                    base,
                    &token,
                    ApprovalDestination::Channel(channel),
                    dispatch.text,
                    dispatch.attachments,
                    approval,
                    key,
                )
                .await
            }
            (sent, _) => sent,
        }
    }
}
