//! Event forwarding, JSON-RPC line decoding, session dispatch, and response
//! serialization for the bridge server.

use super::{all_method_names, call_from, is_extension_method, no_such_method, Session};
use crate::relay::contract::connection::{HelloResult, Stopping, Subscribed, Unsubscribed};
use crate::relay::contract::{self, answer, method};
use crate::relay::daemon::Core;
use crate::relay::protocol::{
    ErrorKind, Event, Request, Response, RpcError, Topic, BRIDGE_VERSION,
};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, watch};

/// Sends subscribed events, a fresh snapshot after lagging, and the shutdown
/// event to every greeted client. Sending waits for room in the client's
/// queue, so a client that stops reading lags instead of buffering events.
pub(super) async fn forward_events(
    core: Arc<Core>,
    mut events: broadcast::Receiver<Event>,
    topics: Arc<Mutex<HashSet<Topic>>>,
    greeted: watch::Receiver<bool>,
    lines: mpsc::Sender<String>,
) {
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                // Skip the stale backlog: the snapshot replaces all of it,
                // and the new receiver resumes right after it.
                let (resumed, snapshot) = core.hub().resync();
                events = resumed;
                if !topics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains(&Topic::Status)
                {
                    continue;
                }
                snapshot
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let shutdown = event.topic == Topic::Shutdown;
        let wanted = if shutdown {
            *greeted.borrow()
        } else {
            topics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&event.topic)
        };
        if wanted && lines.send(event.notification().to_string()).await.is_err() {
            return;
        }
        if shutdown {
            return;
        }
    }
}

pub(super) async fn handle_line(
    core: &Arc<Core>,
    session: &mut Session,
    line: &[u8],
) -> Option<Response> {
    let value: Value = match serde_json::from_slice(line) {
        Ok(value) => value,
        Err(_) => {
            return Some(Response::err(
                Value::Null,
                RpcError::new(ErrorKind::ParseError, "The request is not JSON."),
            ))
        }
    };
    let id_of = |value: &Value| value.get("id").cloned().unwrap_or(Value::Null);
    // A present `id`, `null` included, asks for a response; only an absent
    // one makes a notification.
    let id = value.get("id").cloned();
    let request: Request = match serde_json::from_value(value.clone()) {
        Ok(request) => request,
        Err(_) => {
            return Some(Response::err(
                id_of(&value),
                RpcError::new(
                    ErrorKind::InvalidRequest,
                    "The request is not a JSON-RPC 2.0 request.",
                ),
            ))
        }
    };
    if request.jsonrpc != "2.0" {
        return Some(Response::err(
            id_of(&value),
            RpcError::new(
                ErrorKind::InvalidRequest,
                "Only JSON-RPC 2.0 is spoken here.",
            ),
        ));
    }
    let result = dispatch(core, session, &request.method, request.params).await;
    // A request without an id is a notification: executed, never answered.
    let id = id?;
    Some(match result {
        Ok(result) => Response::ok(id, result),
        Err(error) => Response::err(id, error),
    })
}

async fn dispatch(
    core: &Arc<Core>,
    session: &mut Session,
    name: &str,
    raw: Value,
) -> Result<Value, RpcError> {
    if name == method::Hello::NAME {
        return answer::<method::Hello, _>(raw, |hello| async move {
            if hello.bridge_version != BRIDGE_VERSION {
                return Err(RpcError::new(
                    ErrorKind::BridgeVersionMismatch,
                    format!(
                        "This Agent Relay core speaks bridge version {BRIDGE_VERSION}; update the app or the core so they match."
                    ),
                ));
            }
            core.connect_lifetime.adopt();
            session.greeted = true;
            let status = core.status();
            Ok(HelloResult {
                bridge_version: BRIDGE_VERSION,
                daemon_version: status.daemon.version,
                pid: status.daemon.pid,
                methods: all_method_names(core)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                topics: contract::topics(),
            })
        })
        .await;
    }
    // A client that cannot speak this daemon's bridge version may still
    // retire it, so an upgraded app can replace a daemon left running.
    if name == method::DaemonShutdown::NAME {
        return answer::<method::DaemonShutdown, _>(raw, |_| async {
            core.request_shutdown();
            Ok(Stopping { stopping: true })
        })
        .await;
    }
    if !session.greeted {
        return Err(RpcError::new(
            ErrorKind::HandshakeRequired,
            "Send hello before any other request.",
        ));
    }
    if *core.shutdown_requested().borrow() {
        return Err(RpcError::new(
            ErrorKind::ShuttingDown,
            "Agent Relay core is stopping.",
        ));
    }
    if !crate::relay::observer::admits(core, name) {
        return Err(no_such_method());
    }
    if session.closed && is_extension_method(core, name) {
        return Err(RpcError::new(
            ErrorKind::InvalidRequest,
            "The connection is closing; this request was not run.",
        ));
    }
    match name {
        method::Subscribe::NAME => {
            answer::<method::Subscribe, _>(raw, |request| async move {
                let mut topics = session
                    .topics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                topics.extend(request.topics);
                Ok(Subscribed {
                    topics: sorted(&topics),
                    status: core.status(),
                })
            })
            .await
        }
        method::Unsubscribe::NAME => {
            answer::<method::Unsubscribe, _>(raw, |request| async move {
                let mut topics = session
                    .topics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for topic in request.topics {
                    topics.remove(&topic);
                }
                Ok(Unsubscribed {
                    topics: sorted(&topics),
                })
            })
            .await
        }
        _ => call_from(core, &session.context, name, raw).await,
    }
}

fn sorted(topics: &HashSet<Topic>) -> Vec<Topic> {
    let mut subscribed: Vec<Topic> = topics.iter().copied().collect();
    subscribed.sort_by_key(|topic| format!("{topic:?}"));
    subscribed
}

pub(super) fn to_line(response: &Response) -> String {
    serde_json::to_string(response).unwrap_or_else(|_| {
        let error = RpcError::new(ErrorKind::Internal, "Response could not be encoded.");
        let fallback = Response::err(response.id.clone(), error);
        serde_json::to_string(&fallback).unwrap_or_else(|_| {
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Response could not be encoded.","data":{"kind":"internal","retryable":false}}}"#.to_string()
        })
    })
}
