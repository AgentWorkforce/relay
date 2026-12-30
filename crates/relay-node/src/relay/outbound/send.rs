//! `POST /send`: request validation, reply parent verification, file upload,
//! gate renewal retry, and receipt formatting.

use super::input::SendInput;
use super::native_dispatch::Caller;
use super::send_files::{requested_files, upload_files, Attached};
use super::{delegation, retry_unkeyed_after, send_trace, Outbound, OutboundError};
use crate::relay::client::{self, Sent};
use crate::relay::links::Endpoint;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{OwnSocketClaim, Registration, ReplyRoute};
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
    single_attempt: bool,
}

struct RetryContext<'a> {
    caller: &'a Caller,
    request: &'a Map<String, Value>,
    idempotency_key: Option<String>,
    session: &'a DiscoveredSession,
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
    let SendInput {
        channel,
        endpoint,
        text,
    } = SendInput::parse(request)?;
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
        self.send_with_caller(Caller::Process { pid, uid }, request, idempotency_key)
            .await
    }

    pub(super) async fn send_with_caller(
        &self,
        caller: Caller,
        request: &Map<String, Value>,
        idempotency_key: Option<String>,
    ) -> Result<Value, OutboundError> {
        caller.validate_request(request, idempotency_key.as_deref())?;
        let parsed = parse_send_request(request)?;
        let (session, registration, initial_token) = caller
            .authorize(self, request, idempotency_key.as_deref())
            .await?;
        let reply_to = self
            .resolve_reply_to(
                &session,
                request,
                &registration,
                parsed.channel.is_some(),
                !parsed.paths.is_empty(),
            )
            .await?;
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
        let reply_check = super::send_reply::ReplyCheck {
            caller: &caller,
            request,
            idempotency_key: idempotency_key.as_deref(),
            session: &session,
        };
        let reply_binding = self
            .verify_reply_binding(
                &registration,
                &mut token,
                reply_to.as_ref(),
                parsed.endpoint.as_ref(),
                &reply_check,
            )
            .await?;
        let reply_to = reply_to.map(|(parent, _)| parent);
        // Every file is uploaded before anything is claimed or sent: a file
        // that cannot be sent leaves no half-sent message and no lost
        // automatic answer behind.
        caller.recheck(
            self,
            request,
            idempotency_key.as_deref(),
            &session,
            &registration,
        )?;
        let confine = (session.directory.clone(), &self.core.config);
        send_trace::mark(send_trace::Stage::Uploading);
        let attached = upload_files(&registration.base_url, &token, parsed.paths, confine).await?;
        let attachments: Vec<String> = attached.iter().map(|a| a.file_id.clone()).collect();
        caller.recheck(
            self,
            request,
            idempotency_key.as_deref(),
            &session,
            &registration,
        )?;
        let mut claim =
            self.claim_for_send(&registration, parsed.endpoint.as_ref(), reply_to.as_deref())?;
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
            single_attempt: caller.direct_only(),
        };
        let retry = RetryContext {
            caller: &caller,
            request,
            idempotency_key,
            session: &session,
        };
        let sent = self
            .send_with_retries(&dispatch, &retry, &mut claim, &mut token)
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
        retry: &RetryContext<'_>,
        claim: &mut Option<OwnSocketClaim<'_>>,
        token: &mut Secret,
    ) -> Result<Result<Sent, relaycast::RelayError>, OutboundError> {
        let key_ref = retry.idempotency_key.as_deref();
        let owner = (retry.session, dispatch.registration);
        send_trace::mark(send_trace::Stage::Writing);
        retry
            .caller
            .recheck_before_send(self, retry.request, key_ref, owner, claim)?;
        let mut first = self
            .dispatch_send(dispatch, retry.idempotency_key.clone(), token.clone())
            .await;
        // relaygate refused the gate agent's token (it expired): nothing was
        // sent, so it registers again, once, under the lock held above, and
        // the send is repeated with the new token. A second refusal stands.
        if dispatch.registration.gate.is_some()
            && first
                .as_ref()
                .is_err_and(crate::relay::sdk_gaps::is_gate_unauthenticated)
        {
            retry
                .caller
                .recheck_before_send(self, retry.request, key_ref, owner, claim)?;
            if self
                .core
                .renew_gate_locked(&dispatch.registration.name, Some(token))
                .await
                == crate::relay::agents::Renewal::Renewed
            {
                *token = self.current_gate_token(dispatch.registration)?;
                retry
                    .caller
                    .recheck_before_send(self, retry.request, key_ref, owner, claim)?;
                first = self
                    .dispatch_send(dispatch, retry.idempotency_key.clone(), token.clone())
                    .await;
            }
        }
        match first {
            // An unkeyed first attempt stays on Relaycast's fast path. A
            // refused TCP connection cannot have reached the server, so only
            // that unambiguous transport failure is retried with a generated
            // key. Timeouts and mid-response failures may have committed and
            // are returned to the caller instead of risking a second message.
            Err(error) if key_ref.is_none() && retry_unkeyed_after(&error) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let key = format!("probe-send-v1-{}", crate::relay::store::random_uuid());
                send_trace::retry_key(&key);
                retry
                    .caller
                    .recheck_before_send(self, retry.request, key_ref, owner, claim)?;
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
                // Authority is rechecked before every attempt, so the SDK
                // may not repeat a verified native send by itself.
                if dispatch.single_attempt {
                    return client::send_direct_once(
                        base,
                        &token,
                        endpoint,
                        dispatch.reply_to,
                        dispatch.text,
                        key,
                    )
                    .await;
                }
                client::send_direct(
                    base,
                    &token,
                    endpoint,
                    dispatch.reply_to,
                    dispatch.text,
                    dispatch.attachments,
                    key,
                )
                .await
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
            (Err(error), Some(channel)) if super::channels::may_join(&error) => {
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
