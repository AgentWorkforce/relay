//! Channel routes on the session socket: creating a channel, subscribing to
//! one (joining it as the calling session's agent, so its posts are
//! delivered) and replying in a channel post's thread; and the hosted-MCP
//! word a session may add when it registers itself.
//!
//! ```text
//! POST   /channels {"channel":"swarm","topic":"…"}      create #swarm and join it
//! POST   /channels/subscribe {"channel":"swarm"}        join #swarm
//! DELETE /channels/subscribe {"channel":"swarm"}        leave it
//! POST   /send {"channel":"swarm","thread_id":"<id>","text":"…"}
//! POST   /register {"name":"api","mcp":"agent-relay-sessions"}
//! ```
//!
//! A thread reply is allowed only beneath a post this session was shown,
//! as a direct-message `reply_to` is.

use super::{
    curl_hint, payload, probe_socket_command, query_encode, Outbound, OutboundError, Purpose,
    Request,
};
use crate::relay::client;
use crate::relay::hosted_mcp::valid_declaration;
use crate::relay::session_cli::{Recipient, SessionCommand};
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::Registration;
use crate::relay::store::SessionKind;
use crate::relay::workspace::Secret;
use futures_util::future::BoxFuture;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct ChannelPrewrite(Arc<AtomicBool>);
impl Drop for ChannelPrewrite {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
fn channel_admission_stopped(keyed: bool) -> OutboundError {
    if keyed {
        super::ordinary_uncertain_error(true)
    } else {
        OutboundError::new(
            500,
            "send_failed",
            "The channel reply stopped before dispatch.",
        )
    }
}
fn channel_admit(waiting: &AtomicBool, deadline: &super::send_trace::AdmissionDeadline) -> bool {
    // The CAS first wins cancellation ownership; the final clock read is the
    // admission decision. Expired work cannot be admitted by an unpolled caller.
    waiting
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
        && deadline.live()
}
fn channel_cancelled() -> OutboundError {
    OutboundError::new(
        409,
        "send_cancelled",
        "Request ended before channel send admission.",
    )
}
fn channel_route_refused(keyed: bool) -> OutboundError {
    let error = OutboundError::new(
        403,
        "reply_target_not_allowed",
        "No post in this thread of this channel was delivered to the calling session.",
    );
    if keyed {
        super::keyed_destination_refusal(error)
    } else {
        error
    }
}

// A physical read may stop waiting for either Store lock. It grants no remote
// authority and does not hold a Store lock across HTTP. Saved forwarding names
// remain usable; a replaced actor, bearer or route never supplies admission.
async fn channel_route_current(
    core: &Arc<crate::relay::daemon::Core>,
    registration: &Registration,
    token: &Secret,
    route: &str,
    waiting: &Arc<AtomicBool>,
    keyed: bool,
    deadline: &super::send_trace::AdmissionDeadline,
) -> Result<bool, OutboundError> {
    let reader = core.clone();
    let registration = registration.clone();
    let token = token.clone();
    let route = route.to_owned();
    let waiting = waiting.clone();
    let deadline = deadline.clone();
    let read_deadline = deadline.clone();
    let read = core
        .spawn_blocking_write(move || {
            reader.store.read_current_while(
                || waiting.load(Ordering::Acquire) && read_deadline.live(),
                |store| {
                    let Some((current, credential)) = store.credential_named(&registration.name)
                    else {
                        return false;
                    };
                    current.agent_id == registration.agent_id
                        && current.registered_at == registration.registered_at
                        && current.target == registration.target
                        && current.base_url == registration.base_url
                        && current.control_url == registration.control_url
                        && current.route_binding == registration.route_binding
                        && credential == token
                        && store
                            .reply_routes_for(&store.reply_owner(&current).agent_id)
                            .contains(&route)
                },
            )
        })
        .await;
    match read {
        Ok(Ok(Some(allowed))) => Ok(allowed),
        Ok(Ok(None)) => Err(if !deadline.live() {
            deadline.expired_error(keyed)
        } else {
            channel_cancelled()
        }),
        Err(error) => {
            if error.is_panic() {
                crate::relay::server::discard_panic_payload(error.into_panic());
            }
            Err(if keyed {
                super::ordinary_uncertain_error(true)
            } else {
                OutboundError::new(
                    500,
                    "save_failed",
                    "Channel reply state could not be read. This attempt did not start a send.",
                )
            })
        }
        Ok(Err(_)) => Err(if keyed {
            super::ordinary_uncertain_error(true)
        } else {
            OutboundError::new(
                500,
                "save_failed",
                "Channel reply state could not be read. This attempt did not start a send.",
            )
        }),
    }
}

/// The longest channel name accepted.
const MAX_FIELD: usize = 200;

/// The longest channel topic accepted, in characters.
const MAX_TOPIC: usize = 500;

/// A channel name as a session may write it (`#swarm` or `swarm`): one
/// token without whitespace or control characters.
pub(crate) fn channel_field(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?.trim();
    let name = raw.strip_prefix('#').unwrap_or(raw);
    let plain = !name.is_empty()
        && name.chars().count() <= MAX_FIELD
        && !name.chars().any(|c| c.is_whitespace() || c.is_control());
    plain.then(|| name.to_string())
}

fn invalid(code: &str, message: &str) -> OutboundError {
    OutboundError::new(400, code, message)
}

/// The channel and optional topic of `POST /channels`. A blank topic is no
/// topic.
fn create_fields(
    channel: Option<&Value>,
    topic: Option<&Value>,
) -> Result<(String, Option<String>), OutboundError> {
    let channel = channel_field(channel).ok_or_else(|| {
        invalid(
            "invalid_channel",
            "Name the channel: {\"channel\":\"name\"}.",
        )
    })?;
    let topic = match topic {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.chars().count() > MAX_TOPIC || text.chars().any(char::is_control) {
                return Err(invalid(
                    "invalid_topic",
                    "The topic takes at most 500 characters, without control characters.",
                ));
            }
            (!text.is_empty()).then(|| text.to_string())
        }
        Some(_) => {
            return Err(invalid("invalid_topic", "The topic is text."));
        }
    };
    Ok((channel, topic))
}

/// The last value of `key` in the request's query.
fn query_value(request: &Request, key: &str) -> Option<Value> {
    request
        .query
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| Value::String(value.clone()))
}

/// The channel, thread and text of a channel thread reply.
fn thread_reply_fields(
    fields: &Map<String, Value>,
) -> Result<(String, String, String), OutboundError> {
    if fields.contains_key("from") {
        return Err(invalid(
            "sender_not_allowed",
            "The sender is the calling session; do not name one.",
        ));
    }
    if fields.contains_key("to") || fields.contains_key("address") {
        return Err(invalid(
            "invalid_recipient",
            "Name only the channel for a thread reply.",
        ));
    }
    if fields.contains_key("files") || fields.contains_key("reply_to") {
        return Err(invalid(
            "invalid_reply_target",
            "A channel thread reply takes \"channel\", \"thread_id\" and \"text\" only.",
        ));
    }
    let channel = channel_field(fields.get("channel"))
        .ok_or_else(|| invalid("invalid_recipient", "The channel name is invalid."))?;
    let thread = fields
        .get("thread_id")
        .and_then(Value::as_str)
        .filter(|id| crate::relay::delivery::policy::is_plain_id(id))
        .ok_or_else(|| invalid("invalid_reply_target", "The thread id is invalid."))?;
    let text = fields
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| invalid("invalid_text", "The message has no text."))?;
    Ok((channel, thread.to_string(), text.to_string()))
}

/// `POST /register`'s optional `mcp`: the hosted MCP's name, or `none`.
fn declared_mcp(value: Option<Value>) -> Result<Option<String>, OutboundError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(word)) if valid_declaration(word.trim()) => Ok(Some(word.trim().into())),
        Some(_) => Err(invalid(
            "invalid_mcp",
            "mcp must be \"agent-relay-sessions\" when you have those tools, or \"none\".",
        )),
    }
}

impl Outbound {
    /// `POST /register`, keeping the session's `mcp` word on its
    /// registration, also when it was already registered.
    pub(super) async fn register_route(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let mut fields = payload(request, Purpose::Register)?;
        let mcp = declared_mcp(fields.remove("mcp"))?;
        let mut answer = self.register(pid, uid, &fields).await?;
        let Some(mcp) = mcp else {
            return Ok(answer);
        };
        let name = answer["name"].as_str().unwrap_or_default().to_string();
        self.core
            .store
            .update(|store| {
                let found = store.registrations.iter_mut().find(|r| r.answers_to(&name));
                found.into_iter().for_each(|r| r.mcp = Some(mcp.clone()));
            })
            .map_err(|error| {
                OutboundError::new(500, "save_failed", format!("Could not save mcp. {error}"))
            })?;
        answer["mcp"] = json!(mcp);
        Ok(answer)
    }

    /// `POST /send`: a channel thread reply when both `channel` and
    /// `thread_id` are named, otherwise [`Outbound::send`]. Each one is
    /// logged and has a deadline (`send_trace`, #2289).
    pub(super) async fn send_route(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let key = request.header("idempotency-key");
        super::send_trace::Trace::start(key)
            .run(
                super::send_trace::deadline_for(key),
                self.traced_send(pid, uid, request),
            )
            .await
    }

    async fn traced_send(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let mut fields = payload(request, Purpose::Send)?;
        let key = request.header("idempotency-key").map(str::to_string);
        // A send token (`relay::session_tokens`) is the request's, never a
        // message field: in a header or the query.
        let from_query = fields
            .remove(crate::relay::session_tokens::QUERY)
            .and_then(|value| value.as_str().map(str::to_string));
        let token = request
            .header(crate::relay::session_tokens::HEADER)
            .map(str::to_string)
            .or(from_query);
        super::with_send_token(token, async {
            if fields.contains_key("channel") && fields.contains_key("thread_id") {
                if fields.contains_key("owner_approval") {
                    return Err(OutboundError::new(
                        400,
                        "invalid_owner_approval",
                        "An owner approval goes on a direct message or channel post, not a reply.",
                    ));
                }
                return self.send_thread_reply(pid, uid, &fields, key).await;
            }
            self.send(pid, uid, &fields, key).await
        })
        .await
    }

    async fn send_thread_reply(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
        key: Option<String>,
    ) -> Result<Value, OutboundError> {
        let (channel, thread, text) = thread_reply_fields(fields)?;
        super::send_trace::recipient(&format!("#{channel}"));
        let (session, registration, token) = self.authorize_sender(pid, uid).await?;
        // The session's send budget first, before any blocking OP admission
        // or disk work, as on the main /send path.
        self.admit(&session.target.key())?;
        // A Gate agent's token may be renewed (and the old one revoked)
        // while admission runs: as on the main /send path, the renewal lock
        // is held through admission and the reply, and the token is read
        // again under it, only while the name is still this agent's.
        let _renewal = match &registration.gate {
            Some(_) => {
                #[cfg(test)]
                RENEWAL_WAITS.lock().unwrap().push(self.core.store.path());
                Some(
                    self.core
                        .gate_locks
                        .get(&registration.name)
                        .lock_owned()
                        .await,
                )
            }
            None => None,
        };
        let token = match &registration.gate {
            Some(_) => self
                .core
                .store
                .read(|s| s.credential_named(&registration.name))
                .filter(|(current, _)| {
                    current.agent_id == registration.agent_id
                        && current.target == registration.target
                })
                .map(|(_, token)| token)
                .ok_or_else(OutboundError::not_registered)?,
            None => token,
        };
        // OP#106: a channel-thread reply is never a protected operation, so
        // an actor in protected mode is refused here; an ordinary one holds
        // its shared admission until the reply is written.
        // Admission settles and reads files: off the async runtime, as on
        // the main /send path. A keyed request may be a retry, so a failure
        // promises nothing about an earlier attempt.
        let _admission = match self.core.store.path().parent().map(Path::to_path_buf) {
            Some(dir) => {
                use crate::relay::op_sender::hook;
                let (agent, request_key) = (registration.agent_id.clone(), key.clone());
                let admission = self
                    .core
                    .spawn_blocking_write(move || {
                        #[cfg(test)]
                        let _completed =
                            crate::relay::daemon::lifecycle_probe::channel_admission(&dir);
                        hook::admit(&dir, &agent, request_key.as_deref())
                    })
                    .await
                    .map_err(|error| {
                        if error.is_panic() {
                            crate::relay::server::discard_panic_payload(error.into_panic());
                        }
                        channel_admission_stopped(key.is_some())
                    })?
                    .map_err(|error| {
                        super::op_admission_error(error, key.as_deref(), key.is_some())
                    })?;
                if admission.mode == hook::Mode::Protected {
                    return Err(OutboundError::new(
                        409,
                        "sender_proof_unsupported",
                        "This agent sends only protected direct messages and replies: no channel posts or channel-thread replies.",
                    ));
                }
                // Ordinary admission says nothing about earlier ordinary
                // delivery under this key. Keep the caller's trace uncertainty.
                Some(admission)
            }
            None => None,
        };
        let keyed = key.is_some();
        let trace = super::send_trace::Trace::capture();
        let deadline = super::send_trace::admission_deadline();
        let waiting = Arc::new(AtomicBool::new(true));
        let _request = ChannelPrewrite(waiting.clone());
        let core = self.core.clone();
        let current = registration.clone();
        let route = thread_route(&channel, &thread);
        let sent_thread = thread.clone();
        let operation =
            json!({"channel_thread_reply":{"channel":channel,"thread":thread,"text":text}});
        // Acquire the owned permit BEFORE the history await/result handoff.
        // Cancellation stops prewrite Store acquisition; if a Start did save,
        // the retained owner closes only that generation before releasing its
        // admission/renewal guards. Admitted HTTP still owns both to settlement.
        let sent = self
            .core
            .spawn_owned_write(async move {
                let _renewal = _renewal;
                let _admission = _admission;
                if !waiting.load(Ordering::Acquire) || !deadline.live() {
                    return Err(if !deadline.live() {
                        deadline.expired_error(keyed)
                    } else {
                        channel_cancelled()
                    });
                }
                if !channel_route_current(
                    &core, &current, &token, &route, &waiting, keyed, &deadline,
                )
                .await?
                {
                    return Err(channel_route_refused(keyed));
                }
                let history = if let Some(key) = key.as_deref() {
                    super::begin_ordinary_fallback_history_waiting(
                        &core,
                        &current.agent_id,
                        &current.base_url,
                        key,
                        &operation,
                        waiting.clone(),
                        deadline.clone(),
                    )
                    .await?
                } else {
                    None
                };
                #[cfg(test)]
                prewrite_test_hold::wait(&core.store.path()).await;
                let allowed = channel_route_current(
                    &core, &current, &token, &route, &waiting, keyed, &deadline,
                )
                .await;
                if !matches!(allowed, Ok(true)) {
                    if let Some(attempt) = history {
                        super::finish_unwritten_fallback_history(&core, attempt).await;
                    }
                    return Err(match allowed {
                        Err(error) => error,
                        _ => channel_route_refused(keyed),
                    });
                }
                // No await separates this cancellation/admission order from the
                // owned initial reply. Dropping the caller cannot restart it.
                if !channel_admit(&waiting, &deadline) {
                    if let Some(attempt) = history {
                        super::finish_unwritten_fallback_history(&core, attempt).await;
                    }
                    return Err(if !deadline.live() {
                        deadline.expired_error(keyed)
                    } else {
                        channel_cancelled()
                    });
                }
                if let Some(trace) = &trace {
                    trace.admit_retained();
                    trace.writing();
                }
                let prior_possible = history
                    .as_ref()
                    .is_some_and(|attempt| attempt.prior_possible());
                let result =
                    client::reply(&current.base_url, &token, &sent_thread, &text, key).await;
                if result
                    .as_ref()
                    .is_err_and(|error| !super::ordinary_send_uncertain(error, keyed, true))
                {
                    if let Some(attempt) = history {
                        super::finish_unwritten_fallback_history(&core, attempt).await;
                    }
                }
                Ok((result, prior_possible))
            })
            .await
            .map_err(|error| {
                if error.is_panic() {
                    crate::relay::server::discard_panic_payload(error.into_panic());
                }
                super::ordinary_uncertain_error(keyed)
            })??;
        let (sent, prior_possible) = sent;
        super::send_trace::mark(super::send_trace::Stage::Receipt);
        if sent.as_ref().is_err_and(|error| {
            prior_possible || super::ordinary_send_uncertain(error, keyed, true)
        }) {
            return Err(super::ordinary_uncertain_error(keyed));
        }
        let sent = sent.map_err(|error| OutboundError::relaycast(&error))?;
        Ok(json!({
            "from": registration.name,
            "channel": channel,
            "thread_id": thread,
            "message_id": sent.message_id,
        }))
    }

    /// `POST /channels/subscribe` joins the channel as the calling session's
    /// agent; `DELETE` leaves it. The channel is named in the query or a
    /// JSON body.
    pub(super) async fn channel_subscription(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let from_query = request
            .query
            .iter()
            .rev()
            .find(|(key, _)| key == "channel")
            .map(|(_, value)| Value::String(value.clone()));
        let fields = match from_query {
            Some(_) => Map::new(),
            None => payload(request, Purpose::Json)?,
        };
        let channel =
            channel_field(from_query.as_ref().or(fields.get("channel"))).ok_or_else(|| {
                invalid(
                    "invalid_channel",
                    "Name the channel: {\"channel\":\"name\"}.",
                )
            })?;
        let (session, registration, token) = self.authorize_sender(pid, uid).await?;
        self.admit(&session.target.key())?;
        let base = &registration.base_url;
        let subscribe = request.method != "DELETE";
        let result = if subscribe {
            client::join_channel(base, &token, &channel).await.map(drop)
        } else {
            client::leave_channel(base, &token, &channel).await
        };
        // The name it had before leaves once the current one is in (or on
        // leaving), never before: a failed join keeps it subscribed.
        if !subscribe || result.is_ok() {
            self.leave_as_forwarder(&registration, &channel).await;
        }
        result.map_err(|error| {
            let mut refused = OutboundError::relaycast(&error);
            if subscribe && refused.status == 404 && refused.code == "channel_not_found" {
                refused.message = format!(
                    "{} To create it and join, use subscribe-channel {channel} --create \
                     (POST /channels).",
                    refused.message.trim_end()
                );
            }
            refused
        })?;
        Ok(json!({"from": registration.name, "channel": channel, "subscribed": subscribe}))
    }

    /// `POST /channels` creates the channel as the calling session's agent
    /// and joins it. A channel that already exists is joined instead
    /// (`created` false), so asking again is harmless. The channel and its
    /// optional topic are named in the query or a JSON body.
    ///
    /// Boxed here, outside [`Outbound::handle`]: an unoptimised build lays
    /// every route's future out in `handle`'s own stack frame, and this one
    /// tipped a long-polling session request over a 2 MiB test stack.
    pub(super) fn create_channel_route<'a>(
        &'a self,
        pid: i32,
        uid: u32,
        request: &'a Request,
    ) -> BoxFuture<'a, Result<Value, OutboundError>> {
        Box::pin(self.create_and_join_channel(pid, uid, request))
    }

    async fn create_and_join_channel(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let (channel, topic) = match query_value(request, "channel") {
            Some(channel) => create_fields(Some(&channel), query_value(request, "topic").as_ref())?,
            None => {
                let fields = payload(request, Purpose::Json)?;
                create_fields(fields.get("channel"), fields.get("topic"))?
            }
        };
        let (session, registration, token) = self.authorize_sender(pid, uid).await?;
        self.admit(&session.target.key())?;
        let created =
            client::create_channel(&registration.base_url, &token, &channel, topic.as_deref())
                .await
                .map_err(|error| OutboundError::relaycast(&error))?;
        self.leave_as_forwarder(&registration, &channel).await;
        Ok(json!({
            "from": registration.name,
            "channel": channel,
            "created": created,
            "subscribed": true,
        }))
    }
}

// One name per session: once renamed, everything a session sends goes out
// under its current name (the alias); the name it had before only forwards
// what was sent to it, and is never the sender.
impl Outbound {
    /// `GET /whoami`: the calling session under its one current name.
    pub async fn whoami(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        let registration = self
            .core
            .store
            .read(|store| store.registration_for(&session.target).cloned());
        Ok(json!({
            "name": registration.as_ref().map(|r| r.display_name()),
            "address": registration.as_ref().map(|r| r.current_address(&self.core.machine_prefix)),
            "session_id": session.target.id,
            "registered": registration.is_some(),
            "mcp": registration.as_ref().and_then(|r| r.mcp.clone()),
        }))
    }

    /// The caller as it sends: its current name and that name's token.
    pub(super) async fn authorize_sender(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<(DiscoveredSession, Registration, Secret), OutboundError> {
        let (session, registration, token) = self.authorize(pid, uid).await?;
        Ok(match registration.alias_credential() {
            Some((current, alias_token)) => (session, current, alias_token),
            None => (session, registration, token),
        })
    }

    /// The tokens of every name a renamed session had before, which only
    /// forward: the registered one and each replaced alias still held.
    fn forwarder_tokens(&self, current: &Registration) -> Vec<Secret> {
        self.core.store.read(|s| {
            let Some(registered) = s.registration_answering(&current.name) else {
                return Vec::new();
            };
            let own = s
                .tokens
                .get(&registered.name)
                .filter(|_| registered.name != current.name);
            let retired = registered
                .retired_credentials()
                .filter(|(r, _)| r.name != current.name);
            own.cloned()
                .into_iter()
                .chain(retired.map(|(_, token)| token))
                .collect()
        })
    }

    /// Takes every forwarding name out of `channel` once the current one is
    /// in it (or on leaving), so each post reaches the session once.
    pub(super) async fn leave_as_forwarder(&self, current: &Registration, channel: &str) {
        for token in self.forwarder_tokens(current) {
            let _ = client::leave_channel(&current.base_url, &token, channel).await;
        }
    }

    /// Posts to `channel` as `current`. A renamed session's current name may
    /// not be in a channel its earlier name joined: it joins (and the earlier
    /// name leaves), then posts once more.
    pub(super) async fn post(
        &self,
        current: &Registration,
        token: &Secret,
        channel: &str,
        text: &str,
        attachments: &[String],
        key: Option<String>,
    ) -> relaycast::Result<client::Sent> {
        let base = &current.base_url;
        match client::send_channel(base, token, channel, text, attachments, key.clone()).await {
            Err(error) if not_a_member(&error) => {
                client::join_channel(base, token, channel).await?;
                self.leave_as_forwarder(current, channel).await;
                client::send_channel(base, token, channel, text, attachments, key).await
            }
            result => result,
        }
    }
}

pub(super) fn not_a_member(error: &relaycast::RelayError) -> bool {
    matches!(error, relaycast::RelayError::Api { status: 403, code, .. } if code == "not_channel_member")
}

/// One socket request as a command the session can run: the probe on macOS
/// where Apple's curl hides the session's environment and on Windows (see
/// [`super::reply_hint`]), curl elsewhere. `body` is sent as the request body.
///
/// The probe form is `session` (`session_cli`) when one serves the route,
/// which the sandbox and permission rules allow, else `socket-request`,
/// which asks.
pub fn socket_command(
    socket: &Path,
    method: &str,
    request_path: &str,
    body: Option<&str>,
    kind: SessionKind,
    needs_probe: bool,
    session: Option<&SessionCommand>,
) -> Option<String> {
    let path = socket.to_str()?;
    // Windows: curl cannot reach the named pipe, so every kind uses the probe.
    let required = cfg!(windows)
        || (cfg!(target_os = "macos")
            && matches!(
                kind,
                SessionKind::Codex
                    | SessionKind::OpenCodeOpen
                    | SessionKind::GrokOpen
                    | SessionKind::CursorCli
            )
            && needs_probe);
    // Claude Code's permission rules from Agent Relay allow the probe's
    // client (`super::prefers_probe_client`); curl only when it is unknown.
    if required || super::prefers_probe_client(kind) {
        let probe = match (session, body) {
            (Some(session), body) => super::probe_session_command(socket, session, body),
            (None, Some(body)) => {
                super::probe_socket_command_with_body(socket, method, request_path, body)
            }
            (None, None) => probe_socket_command(socket, method, request_path),
        };
        if probe.is_some() || required {
            return probe;
        }
    }
    let url = format!("http://relay{request_path}");
    let mut parts = vec!["curl", "-s", "-X", method, "--unix-socket", path, &url];
    if let Some(body) = body {
        parts.extend(["--data-binary", body]);
    }
    Some(curl_hint(&parts, kind))
}

/// The reply route a channel post opens: its thread, in its channel. A
/// direct message's route is its bare message id; this form cannot be one,
/// so a parent shown in a DM or another channel never authorises a reply
/// here. A thread id is a plain token, so the form is unambiguous.
pub fn thread_route(channel: &str, thread_id: &str) -> String {
    format!("channel/{channel}/{thread_id}")
}

/// The command that replies beneath `thread_id` in `channel`.
pub fn channel_reply_command(
    socket: &Path,
    channel: &str,
    thread_id: &str,
    kind: SessionKind,
    needs_probe: bool,
) -> Option<String> {
    channel_reply_command_with_token(socket, channel, thread_id, kind, needs_probe, None)
}

/// [`channel_reply_command`] carrying the session's send token, when one is
/// given (`relay::session_tokens`).
pub fn channel_reply_command_with_token(
    socket: &Path,
    channel: &str,
    thread_id: &str,
    kind: SessionKind,
    needs_probe: bool,
    session_token: Option<&str>,
) -> Option<String> {
    let session_token =
        session_token.filter(|token| crate::relay::session_tokens::well_formed(token));
    let mut request_path = format!(
        "/send?channel={}&thread_id={}",
        query_encode(channel),
        query_encode(thread_id)
    );
    if let Some(token) = session_token {
        request_path.push_str(&format!("&{}={token}", crate::relay::session_tokens::QUERY));
    }
    let reply = SessionCommand::Send {
        recipient: Recipient::Channel(channel.to_string()),
        reply_to: None,
        thread: Some(thread_id.to_string()),
        owner_approval: None,
        session_token: session_token.map(str::to_string),
    };
    socket_command(
        socket,
        "POST",
        &request_path,
        Some("your reply"),
        kind,
        needs_probe,
        Some(&reply),
    )
}

/// The command that subscribes to `channel`, or with `subscribe` false
/// unsubscribes from it.
pub fn channel_subscription_command(
    socket: &Path,
    channel: &str,
    subscribe: bool,
    kind: SessionKind,
    needs_probe: bool,
) -> Option<String> {
    let method = if subscribe { "POST" } else { "DELETE" };
    let request_path = format!("/channels/subscribe?channel={}", query_encode(channel));
    let session = SessionCommand::SubscribeChannel {
        channel: channel.to_string(),
        remove: !subscribe,
    };
    socket_command(
        socket,
        method,
        &request_path,
        None,
        kind,
        needs_probe,
        Some(&session),
    )
}

/// Tests only: the stores whose channel-thread reply has read its first
/// credential and reached the renewal-lock wait.
#[cfg(test)]
pub(crate) static RENEWAL_WAITS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_mcp_word_is_the_hosted_server_or_none() {
        assert_eq!(declared_mcp(None).unwrap(), None);
        assert_eq!(declared_mcp(Some(Value::Null)).unwrap(), None);
        assert_eq!(
            declared_mcp(Some(json!(" agent-relay-sessions ")))
                .unwrap()
                .as_deref(),
            Some("agent-relay-sessions")
        );
        assert_eq!(
            declared_mcp(Some(json!("none"))).unwrap().as_deref(),
            Some("none")
        );
        assert_eq!(
            declared_mcp(Some(json!("relay"))).unwrap_err().code,
            "invalid_mcp"
        );
        assert_eq!(
            declared_mcp(Some(json!(true))).unwrap_err().code,
            "invalid_mcp"
        );
    }

    #[test]
    fn channel_names_drop_the_hash_and_refuse_whitespace() {
        assert_eq!(channel_field(Some(&json!("#swarm"))), Some("swarm".into()));
        assert_eq!(channel_field(Some(&json!(" swarm "))), Some("swarm".into()));
        assert_eq!(channel_field(Some(&json!("two words"))), None);
        assert_eq!(channel_field(Some(&json!("#"))), None);
        assert_eq!(channel_field(Some(&json!(7))), None);
        assert_eq!(channel_field(None), None);
    }

    #[test]
    fn a_new_channel_takes_a_name_and_an_optional_plain_topic() {
        let (channel, topic) = create_fields(Some(&json!("#swarm")), None).unwrap();
        assert_eq!((channel.as_str(), topic), ("swarm", None));
        let (_, topic) =
            create_fields(Some(&json!("swarm")), Some(&json!(" Release work "))).unwrap();
        assert_eq!(topic.as_deref(), Some("Release work"));
        let (_, topic) = create_fields(Some(&json!("swarm")), Some(&json!("  "))).unwrap();
        assert_eq!(topic, None);
        let (_, topic) = create_fields(Some(&json!("swarm")), Some(&Value::Null)).unwrap();
        assert_eq!(topic, None);
        let longest = "t".repeat(MAX_TOPIC);
        assert!(create_fields(Some(&json!("swarm")), Some(&json!(longest))).is_ok());
        for channel in [json!("two words"), json!("#"), json!(7)] {
            assert_eq!(
                create_fields(Some(&channel), None).unwrap_err().code,
                "invalid_channel"
            );
        }
        assert_eq!(
            create_fields(None, None).unwrap_err().code,
            "invalid_channel"
        );
        for topic in [
            json!("t".repeat(MAX_TOPIC + 1)),
            json!("line\nbreak"),
            json!("bell\u{7}"),
            json!(5),
            json!(["a"]),
        ] {
            let error = create_fields(Some(&json!("swarm")), Some(&topic)).unwrap_err();
            assert_eq!((error.status, error.code.as_str()), (400, "invalid_topic"));
        }
    }

    #[test]
    fn a_thread_reply_names_only_channel_thread_and_text() {
        let fields = |value: Value| value.as_object().unwrap().clone();
        let ok = thread_reply_fields(&fields(
            json!({"channel": "#swarm", "thread_id": "123", "text": "on it"}),
        ))
        .unwrap();
        assert_eq!(ok, ("swarm".into(), "123".into(), "on it".into()));
        for (body, code) in [
            (
                json!({"channel": "s", "thread_id": "1", "text": "x", "to": "a"}),
                "invalid_recipient",
            ),
            (
                json!({"channel": "s", "thread_id": "1", "text": "x", "files": []}),
                "invalid_reply_target",
            ),
            (
                json!({"channel": "s", "thread_id": "", "text": "x"}),
                "invalid_reply_target",
            ),
            (
                json!({"channel": "s", "thread_id": " 12", "text": "x"}),
                "invalid_reply_target",
            ),
            (
                json!({"channel": "s", "thread_id": "1 2", "text": "x"}),
                "invalid_reply_target",
            ),
            (
                json!({"channel": "s", "thread_id": "12\n", "text": "x"}),
                "invalid_reply_target",
            ),
            (
                json!({"channel": "s", "thread_id": "../x", "text": "x"}),
                "invalid_reply_target",
            ),
            (
                json!({"channel": "s", "thread_id": "1", "text": " "}),
                "invalid_text",
            ),
            (
                json!({"channel": "s", "thread_id": "1", "text": "x", "from": "me"}),
                "sender_not_allowed",
            ),
        ] {
            assert_eq!(thread_reply_fields(&fields(body)).unwrap_err().code, code);
        }
    }

    // The curl form; Windows hands sessions the probe client instead.
    #[cfg(not(windows))]
    #[test]
    fn commands_quote_and_encode_the_channel_and_thread() {
        let socket = PathBuf::from("/run/user/1000/agent-relay/relay.sock");
        let reply =
            channel_reply_command(&socket, "swarm", "123", SessionKind::Codex, false).unwrap();
        let command = |line: &str| {
            if cfg!(target_os = "linux") {
                format!("eval {}", super::super::shell_quote(line))
            } else {
                line.to_string()
            }
        };
        assert_eq!(
            reply,
            command(
                "curl -s -X POST --unix-socket /run/user/1000/agent-relay/relay.sock \
                     'http://relay/send?channel=swarm&thread_id=123' --data-binary 'your reply'"
            )
        );
        let leave =
            channel_subscription_command(&socket, "a b", false, SessionKind::Codex, false).unwrap();
        assert_eq!(
            leave,
            command(
                "curl -s -X DELETE --unix-socket /run/user/1000/agent-relay/relay.sock \
                     'http://relay/channels/subscribe?channel=a%20b'"
            )
        );
    }

    // A Cursor editor conversation's tools are named by
    // `CURSOR_CONVERSATION_ID`, which Apple's curl hides; a Cursor CLI
    // session's by the `cursor-agent` holding it, which curl reaches too.
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_cursor_editor_channel_commands_use_the_probe_client() {
        let socket = PathBuf::from("/tmp/relay.sock");
        let reply =
            channel_reply_command(&socket, "swarm", "123", SessionKind::CursorCli, true).unwrap();
        assert!(reply.contains(" send --socket /tmp/relay.sock "), "{reply}");
        assert!(reply.contains("swarm") && reply.contains("123"), "{reply}");
        assert!(!reply.contains("curl"), "{reply}");
        for join in [true, false] {
            let command =
                channel_subscription_command(&socket, "swarm", join, SessionKind::CursorCli, true)
                    .unwrap();
            assert!(command.contains(" subscribe-channel "), "{command}");
            assert!(!command.contains("curl"), "{command}");
        }
        let cli =
            channel_reply_command(&socket, "swarm", "123", SessionKind::CursorCli, false).unwrap();
        assert!(cli.starts_with("curl "), "{cli}");
    }
}

#[cfg(test)]
pub(crate) mod prewrite_test_hold;

#[cfg(test)]
mod admission_stop_tests {
    use super::*;
    #[test]
    fn n45_channel_admission_stop_keeps_caller_key_uncertainty_and_unkeyed_refusal() {
        let keyed = channel_admission_stopped(true);
        let unkeyed = channel_admission_stopped(false);
        assert_eq!((keyed.status, keyed.code.as_str()), (504, "send_in_doubt"));
        assert!(
            keyed.message.contains("same Idempotency-Key")
                && keyed.message.contains("recipient, parent and text")
        );
        assert!(!keyed.message.contains("nothing was sent"));
        assert_eq!(
            (unkeyed.status, unkeyed.code.as_str()),
            (500, "send_failed")
        );
        assert!(
            unkeyed.message.contains("before dispatch")
                && !unkeyed.message.contains("Idempotency-Key")
        );
    }
}
