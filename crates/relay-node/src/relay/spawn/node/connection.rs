//! The spawn node's connection loop: reconnecting, servicing heartbeats and
//! inventories, replaying owed results, and dispatching incoming frames.

use super::control_retry::Results;
use super::enrollment::{forget, load, node_file, pending_file};
use super::handshake::{
    ensure_enrollment, open_node_socket, register_node, send_retained_results, settle_name,
};
use super::wire::{Invoke, NodeIdentity};
use super::{
    wire, NodeConfig, NodeHost, NodeInfo, NodeLink, BRIDGE_CREDENTIAL_REFUSED, TOKEN_REFUSALS,
};
use crate::relay::contract::plan::PlanLimitExceeded;
use crate::relay::push::{backoff, random_jitter};
use crate::relay::sdk_gaps;
use crate::relay::state::{SpawnState, SpawnStatus};
use crate::relay::store::random_uuid;
use crate::relay::workspace::Secret;
use futures_util::SinkExt;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

/// Relaycast calls a node live within 45 s of its last heartbeat.
const HEARTBEAT: Duration = Duration::from_secs(12);
/// An agent missing from an inventory is marked offline.
const INVENTORY: Duration = Duration::from_secs(60);
/// How often the node's claim is checked (`NodeHost::claim`).
const CLAIM_CHECK: Duration = Duration::from_secs(60);

pub(super) enum Ended {
    Stopped,
    Closed(String),
    /// Trying again cannot help: the node stops and says why.
    GaveUp(String),
    /// Control refused the install's relay-node credential (`401` on its
    /// bridge): the node stops, says why ([`BRIDGE_CREDENTIAL_REFUSED`])
    /// and marks it, so the desktop can mint another.
    CredentialRefused,
    /// Relaycast refused the node's token as proof of it on a rotation
    /// (`node_token_proof_required` with the token sent; never a 401, which
    /// is the workspace key refused and waited out): the enrollment is
    /// tried again after the backoff, unless this is the `TOKEN_REFUSALS`th
    /// time in a row.
    TokenRefused(String),
    /// Agent Relay refused to enroll this computer: the plan's device cap.
    Refused(PlanLimitExceeded),
}

struct LiveSession {
    socket: sdk_gaps::NodeSocket,
    link: NodeLink,
    queued: mpsc::UnboundedReceiver<Value>,
    node: NodeInfo,
    identity: NodeIdentity,
    token: Secret,
}

fn node_status(
    config: &NodeConfig,
    state: SpawnState,
    error: Option<String>,
    plan_limit: Option<PlanLimitExceeded>,
) -> SpawnStatus {
    // The name the node is enrolled under, once it is: an alternate of the
    // configured one when another node holds that.
    SpawnStatus {
        state,
        node_name: Some(load(config).map_or_else(|| config.node_name.clone(), |e| e.node_name)),
        harnesses: config
            .harnesses
            .iter()
            .map(|h| h.name().to_string())
            .collect(),
        error,
        slots: None,
        // The host adds what it knows of every harness.
        harness_descriptors: None,
        claim: None,
        plan_limit,
        credential_refused: None,
        name_note: None,
    }
}

pub(super) async fn run(
    config: NodeConfig,
    host: Arc<dyn NodeHost>,
    mut stopped: watch::Receiver<bool>,
    results: Arc<Mutex<Results>>,
) {
    let mut attempt = 0u32;
    let mut token_refusals = 0u32;
    loop {
        host.state(node_status(&config, SpawnState::Connecting, None, None));
        let ended = match connect_once(
            &config,
            host.as_ref(),
            &mut stopped,
            &mut attempt,
            results.clone(),
        )
        .await
        {
            Ended::TokenRefused(reason) => {
                token_refusals += 1;
                if token_refusals < TOKEN_REFUSALS {
                    Ended::Closed(reason)
                } else {
                    Ended::GaveUp(dead_token(&config))
                }
            }
            ended => {
                token_refusals = 0;
                ended
            }
        };
        let (reason, plan_limit) = match ended {
            Ended::Stopped => break,
            // A refusal is counted above; one short of the last is a close.
            Ended::Closed(reason) | Ended::TokenRefused(reason) => (reason, None),
            Ended::Refused(limit) => (limit.message(), Some(limit)),
            Ended::GaveUp(reason) => {
                host.state(node_status(&config, SpawnState::Off, Some(reason), None));
                let _ = stopped.changed().await;
                break;
            }
            Ended::CredentialRefused => {
                host.state(SpawnStatus {
                    credential_refused: Some(true),
                    ..node_status(
                        &config,
                        SpawnState::Off,
                        Some(BRIDGE_CREDENTIAL_REFUSED.into()),
                        None,
                    )
                });
                let _ = stopped.changed().await;
                break;
            }
        };
        if *stopped.borrow() {
            break;
        }
        attempt += 1;
        let delay = Duration::from_secs_f64(backoff(attempt, random_jitter()));
        host.state(node_status(
            &config,
            SpawnState::Waiting,
            Some(reason),
            plan_limit,
        ));
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = stopped.changed() => break,
        }
    }
    host.state(SpawnStatus::default());
}

/// The node's token is dead: Relaycast refused it as proof `TOKEN_REFUSALS`
/// times in a row, so the enrollment is forgotten (the next start enrolls a
/// new node) and the node stops, saying how to start it again.
fn dead_token(config: &NodeConfig) -> String {
    let again =
        "Turn Accept spawns from Agent Relay off and on, or sign in again, to enroll it again.";
    let _ = forget(&pending_file(config));
    match forget(&node_file(config)) {
        Ok(()) => format!("Agent Relay no longer accepts this computer's node token. {again}"),
        Err(error) => format!(
            "Agent Relay no longer accepts this computer's node token, and the node could not be forgotten: {error}. {again}"
        ),
    }
}

async fn send_inventory(
    socket: &mut sdk_gaps::NodeSocket,
    host: &dyn NodeHost,
    node: &NodeInfo,
) -> bool {
    let frame = wire::inventory_sync(
        &format!("inventory_sync_{}", random_uuid()),
        &host.inventory(node),
    );
    sdk_gaps::send_frame(socket, &frame).await.is_ok()
}

async fn send_heartbeat(
    socket: &mut sdk_gaps::NodeSocket,
    config: &NodeConfig,
    host: &dyn NodeHost,
    identity: &NodeIdentity,
    ping: bool,
) -> bool {
    host.prepare_advertisement();
    let advertisement = host.advertisement(&config.harnesses, &config.repositories);
    let heartbeat = identity.heartbeat(&advertisement);
    if sdk_gaps::send_frame(socket, &heartbeat).await.is_err() {
        return false;
    }
    if ping && socket.send(Message::Ping(Vec::new().into())).await.is_err() {
        return false;
    }
    host.heartbeat_sent();
    true
}

fn handle_incoming_frame(
    host: &dyn NodeHost,
    link: &NodeLink,
    frame: Value,
    recovered: bool,
    held: &mut Vec<Value>,
) {
    if link.answer(&frame) {
        return;
    }
    if link.result_reply(&frame) {
        note_refusals(host, link);
        return;
    }
    if recovered {
        dispatch(host, link, frame);
    } else {
        held.push(frame);
    }
}

fn connection_closed() -> Ended {
    Ended::Closed("Agent Relay closed the spawn node's connection.".into())
}

async fn serve_connection(
    config: &NodeConfig,
    host: &dyn NodeHost,
    mut session: LiveSession,
    stopped: &mut watch::Receiver<bool>,
) -> Ended {
    // Recovery can take a minute (a Muse or Devin launch it waits for), past
    // the node's liveness window: the connection is serviced meanwhile
    // (heartbeats, replies to its requests), while actions and deliveries
    // wait for it, as they did unread before, and the first inventory
    // follows it, complete.
    let mut recovery = host.connected(session.link.clone());
    let mut recovered = false;
    let mut held: Vec<Value> = Vec::new();
    let mut beats = tokio::time::interval(HEARTBEAT);
    beats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut inventories = tokio::time::interval(INVENTORY);
    inventories.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    inventories.tick().await;
    let mut claims = tokio::time::interval(CLAIM_CHECK);
    claims.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    claims.tick().await;
    let changed = host.changed();
    let mut result_retries = tokio::time::interval(Duration::from_millis(100));
    result_retries.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let claim_now = host.claim_now();
    loop {
        tokio::select! {
            _ = stopped.changed() => {
                let _ = tokio::time::timeout(Duration::from_secs(1), session.socket.close(None)).await;
                return Ended::Stopped;
            }
            _ = beats.tick() => {
                if !send_heartbeat(&mut session.socket, config, host, &session.identity, true).await {
                    return connection_closed();
                }
            }
            _ = &mut recovery, if !recovered => {
                recovered = true;
                if !send_inventory(&mut session.socket, host, &session.node).await {
                    return connection_closed();
                }
                for frame in held.drain(..) {
                    dispatch(host, &session.link, frame);
                }
            }
            _ = changed.notified() => {
                // Places changed: Relaycast learns at once, not at the next
                // tick (once recovery has sent the first inventory).
                if (recovered && !send_inventory(&mut session.socket, host, &session.node).await)
                    || !send_heartbeat(&mut session.socket, config, host, &session.identity, false).await
                {
                    return connection_closed();
                }
            }
            _ = claims.tick() => host.claim(&session.node, &session.token),
            _ = claim_now.notified() => host.claim(&session.node, &session.token),
            _ = inventories.tick(), if recovered => {
                if !send_inventory(&mut session.socket, host, &session.node).await {
                    return connection_closed();
                }
            }
            _ = result_retries.tick() => {
                for frame in session.link.due_results() {
                    if sdk_gaps::send_frame(&mut session.socket, &frame).await.is_err() {
                        return connection_closed();
                    }
                    session.link.result_resent(&frame);
                    host.sent(&frame);
                }
            }
            Some(frame) = session.queued.recv() => {
                if sdk_gaps::send_frame(&mut session.socket, &frame).await.is_err() {
                    return connection_closed();
                }
                host.sent(&frame);
            }
            frame = sdk_gaps::next_frame(&mut session.socket) => {
                let Some(Ok(frame)) = frame else {
                    return connection_closed();
                };
                handle_incoming_frame(host, &session.link, frame, recovered, &mut held);
            }
        }
    }
}

async fn connect_once(
    config: &NodeConfig,
    host: &dyn NodeHost,
    stopped: &mut watch::Receiver<bool>,
    attempt: &mut u32,
    results: Arc<Mutex<Results>>,
) -> Ended {
    let enrollment = match ensure_enrollment(config, host).await {
        Ok(enrollment) => enrollment,
        Err(ended) => return ended,
    };
    let (enrollment, name_note) = match settle_name(config, host, enrollment).await {
        Ok(settled) => settled,
        Err(ended) => return ended,
    };
    let mut socket = match open_node_socket(config, host, &enrollment).await {
        Ok(socket) => socket,
        Err(ended) => return ended,
    };
    let (node, identity, error_details) =
        match register_node(config, host, &mut socket, &enrollment, stopped).await {
            Ok(registered) => registered,
            Err(ended) => return ended,
        };
    *attempt = 0;
    host.state(SpawnStatus {
        name_note,
        ..node_status(config, SpawnState::Live, None, None)
    });
    let (link, queued) = NodeLink::channel(node.clone(), error_details, results);
    let _ends_waits = link.ends_waits();
    if let Err(ended) = send_retained_results(&mut socket, host, &link).await {
        return ended;
    }
    serve_connection(
        config,
        host,
        LiveSession {
            socket,
            link,
            queued,
            node,
            identity,
            token: enrollment.token,
        },
        stopped,
    )
    .await
}

/// Notes in the activity log what Relaycast refused.
pub(super) fn note_refusals(host: &dyn NodeHost, link: &NodeLink) {
    for note in link.result_notes() {
        host.refused(note);
    }
}

/// Hands one frame Relaycast sent to the core: a delivery to its agent, an
/// action to answer on the link.
fn dispatch(host: &dyn NodeHost, link: &NodeLink, frame: Value) {
    if let Some(agent) = wire::delivery_agent(&frame) {
        host.deliver(agent, frame.clone());
        return;
    }
    match wire::invoke(&frame) {
        Some(Ok(Invoke::Other { invocation_id })) => {
            link.send(wire::action_error(&invocation_id, "handler_unavailable"));
        }
        Some(Ok(invoke)) => {
            let answer = host.invoke(link.clone(), invoke);
            let link = link.clone();
            tokio::spawn(async move {
                link.send(answer.await);
            });
        }
        Some(Err((invocation_id, error))) => {
            link.send(wire::action_error(&invocation_id, &error));
        }
        None => {}
    }
}
