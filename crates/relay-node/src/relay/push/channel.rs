//! Direct node WebSocket channel loop, refusal handling, and presence ack
//! correlation (`super::PushChannel`).

use super::state::{record_overload, shed, Liveness, PresenceAcks, Refusal};
use super::{
    busy_spread, reconnect_backoff, tokens, HostedMint, PushContext, PushSignal, PushState,
    PushTarget,
};
use crate::relay::machine::machine_name;
use crate::relay::sdk_gaps::{self, NodeClose, NodeRead};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

/// How long a socket refused for another reason than a conflict waits for
/// Relaycast's close before closing itself, in backoff units (60 s).
const REFUSED_CLOSE_UNITS: f64 = 60.0;
/// How long `node.register` may go unanswered, in backoff units (15 s).
const REGISTER_REPLY_UNITS: f64 = 15.0;
/// The register refusal code for a node token Relaycast no longer takes.
const NODE_TOKEN_INVALID: &str = "node_token_invalid";
/// How long the upgrade and `node.register` send may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a stopping channel waits to send its close frame.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

enum Ended {
    Stopped,
    /// `stable`: the socket held up long enough to start the backoff over.
    Closed {
        stable: bool,
    },
    /// No reply to `node.register` in time: closed, never live.
    Unregistered,
    /// Relaycast refused `node.register` (an `ok: false` reply, or its 4009
    /// or 4001 close) `at`: the socket never went live. After a reply the
    /// socket is still open, for Relaycast to close.
    Refused {
        refusal: Refusal,
        at: Instant,
        socket: Option<sdk_gaps::NodeSocket>,
    },
}

const FAILED: Ended = Ended::Closed { stable: false };

fn ended_closed(liveness: &Liveness, heartbeat: Duration) -> Ended {
    Ended::Closed {
        stable: liveness.stable(Instant::now(), heartbeat),
    }
}

fn send_signal(context: &PushContext, signal: PushSignal) {
    let _ = context.signals.send(signal);
}

fn send_state(context: &PushContext, target: &PushTarget, state: PushState) {
    send_signal(
        context,
        PushSignal::State {
            agent: target.agent.clone(),
            state,
        },
    );
}

pub(super) async fn run(
    target: PushTarget,
    context: PushContext,
    mint: Option<HostedMint>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut attempt = 0u32;
    loop {
        if *stopped.borrow() {
            break;
        }
        if wait_for_write_gate(&target, &context, &mut stopped).await {
            continue;
        }
        if *stopped.borrow() {
            break;
        }
        send_state(&context, &target, PushState::Connecting);
        let ended = connect_once(&target, &context, mint.as_ref(), &mut stopped).await;
        if matches!(ended, Ended::Stopped) || *stopped.borrow() {
            break;
        }
        // Only a socket that held up starts the backoff over: one the
        // gateway drops soon after registering keeps it growing.
        if matches!(ended, Ended::Closed { stable: true }) {
            attempt = 0;
        }
        attempt = attempt.saturating_add(1);
        let Some(until) = retry_until(ended, &target, &context, attempt, &mut stopped).await else {
            break;
        };
        tokio::select! {
            _ = tokio::time::sleep_until(until.into()) => {}
            _ = stopped.changed() => break,
        }
    }
    send_signal(
        &context,
        PushSignal::Stopped {
            agent: target.agent.clone(),
        },
    );
}

/// Waits out a shared workspace write pause. Returns `true` when the pause
/// elapsed and the caller should re-check the loop; `false` when unpaused
/// or stopped.
async fn wait_for_write_gate(
    target: &PushTarget,
    context: &PushContext,
    stopped: &mut watch::Receiver<bool>,
) -> bool {
    let Some(delay) = context.backoff.remaining_write(&target.workspace) else {
        return false;
    };
    // Every channel in the workspace shares this gate's retry time;
    // spread their wake-ups so they do not mint node tokens together
    // and fill the write lane again.
    let delay = busy_spread(delay, (context.timing.jitter)());
    send_state(
        context,
        target,
        PushState::Waiting {
            retry_in_ms: delay.as_millis() as u64,
        },
    );
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        _ = stopped.changed() => false,
    }
}

async fn retry_until(
    ended: Ended,
    target: &PushTarget,
    context: &PushContext,
    attempt: u32,
    stopped: &mut watch::Receiver<bool>,
) -> Option<Instant> {
    let jitter = (context.timing.jitter)();
    let backoff = reconnect_backoff(attempt, jitter);
    let unit = context.timing.backoff_unit;
    match ended {
        Ended::Refused {
            refusal,
            at,
            socket,
        } => {
            refused_retry_until(
                RefusedWait {
                    refusal,
                    at,
                    socket,
                    backoff,
                    jitter,
                    unit,
                },
                target,
                context,
                stopped,
            )
            .await
        }
        ended => {
            if !matches!(ended, Ended::Unregistered) {
                // Whatever ended the socket, deliveries may be waiting.
                send_signal(
                    context,
                    PushSignal::Wake {
                        agent: target.agent.clone(),
                        frame: None,
                    },
                );
            }
            let delay = unit.mul_f64(backoff);
            send_state(
                context,
                target,
                PushState::Waiting {
                    retry_in_ms: delay.as_millis() as u64,
                },
            );
            Some(Instant::now() + delay)
        }
    }
}

struct RefusedWait {
    refusal: Refusal,
    at: Instant,
    socket: Option<sdk_gaps::NodeSocket>,
    backoff: f64,
    jitter: f64,
    unit: Duration,
}

async fn refused_retry_until(
    mut wait: RefusedWait,
    target: &PushTarget,
    context: &PushContext,
    stopped: &mut watch::Receiver<bool>,
) -> Option<Instant> {
    // The socket never went live: no history to read.
    let (refusal, from) = if wait.refusal.conflict {
        (wait.refusal, Some(wait.at))
    } else {
        // Relaycast closes it; that close may still say conflict.
        let patience = wait.at + wait.unit.mul_f64(REFUSED_CLOSE_UNITS);
        let refusal = hold_refused(&mut wait.socket, wait.refusal, patience, stopped).await?;
        let from = refusal.conflict.then_some(wait.at);
        (refusal, from)
    };
    // A conflict's wait counts from the refusal, any other from the close.
    let now = Instant::now();
    let until = from.unwrap_or(now) + wait.unit.mul_f64(refusal.units(wait.backoff, wait.jitter));
    send_state(
        context,
        target,
        PushState::Waiting {
            retry_in_ms: until.saturating_duration_since(now).as_millis() as u64,
        },
    );
    // Left for Relaycast to close, or closed once the wait is over.
    let closed = hold_refused(&mut wait.socket, refusal, until, stopped).await?;
    // The close may ask for a longer wait than the reply did.
    let asked = from.unwrap_or(now) + wait.unit.mul_f64(closed.units(wait.backoff, wait.jitter));
    if asked > until {
        let now = Instant::now();
        send_state(
            context,
            target,
            PushState::Waiting {
                retry_in_ms: asked.saturating_duration_since(now).as_millis() as u64,
            },
        );
    }
    Some(until.max(asked))
}

/// One socket's life: a node token (held or minted), register, heartbeat,
/// and wake on every `deliver`.
async fn connect_once(
    target: &PushTarget,
    context: &PushContext,
    mint: Option<&HostedMint>,
    stopped: &mut watch::Receiver<bool>,
) -> Ended {
    let node = tokio::select! {
        node = context.tokens.get(target, context, mint) => match node {
            Some(node) => node,
            None => return FAILED,
        },
        _ = stopped.changed() => return Ended::Stopped,
    };
    let Some(mut socket) = open_socket(target, context, &node, stopped).await else {
        return if *stopped.borrow() {
            Ended::Stopped
        } else {
            FAILED
        };
    };
    let heartbeat_period = context.timing.heartbeat;
    let mut liveness = Liveness::default();
    liveness.opened(Instant::now());
    let mut heartbeat = sdk_gaps::heartbeat_frame(&node, &context.version);
    let mut presence = PresenceAcks::default();
    let register_deadline =
        tokio::time::sleep(context.timing.backoff_unit.mul_f64(REGISTER_REPLY_UNITS));
    tokio::pin!(register_deadline);
    let mut beats = tokio::time::interval(context.timing.heartbeat);
    beats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let node_id = sdk_gaps::agent_id_of_node(&node.node_id);
    loop {
        tokio::select! {
            _ = stopped.changed() => {
                go_away(&mut socket).await;
                return Ended::Stopped;
            }
            _ = &mut register_deadline, if liveness.live_since.is_none() => {
                go_away(&mut socket).await;
                return Ended::Unregistered;
            }
            _ = beats.tick() => {
                heartbeat["id"] = presence.sent(Instant::now()).into();
                // A peer that stopped reading wedges the write; a stop still wins.
                tokio::select! {
                    sent = sdk_gaps::send_frame(&mut socket, &heartbeat) => {
                        if sent.is_err() {
                            return ended_closed(&liveness, heartbeat_period);
                        }
                    }
                    _ = stopped.changed() => {
                        go_away(&mut socket).await;
                        return Ended::Stopped;
                    }
                }
            }
            read = sdk_gaps::next_read(&mut socket) => {
                let mut state = NodeLoopState {
                    target,
                    context,
                    node_agent_id: node_id,
                    liveness: &mut liveness,
                    presence: &mut presence,
                    heartbeat_period,
                };
                if let Some(ended) = handle_node_read(read, &mut state) {
                    return match ended {
                        ReadEnd::Ended(ended) => ended,
                        ReadEnd::RefusedReply(refusal) => Ended::Refused {
                            refusal,
                            at: Instant::now(),
                            socket: Some(socket),
                        },
                    };
                }
            }
        }
    }
}

async fn open_socket(
    target: &PushTarget,
    context: &PushContext,
    node: &relaycast::types::DirectNodeToken,
    stopped: &mut watch::Receiver<bool>,
) -> Option<sdk_gaps::NodeSocket> {
    let machine_id = target.machine_address.clone().unwrap_or_else(|| {
        machine_name(
            &context.machine_prefix,
            sdk_gaps::agent_id_of_node(&node.node_id),
        )
    });
    let instance_id = format!("{machine_id}-{}", context.install_id);
    let open = sdk_gaps::open_node_socket(
        &target.base_url,
        node,
        &context.version,
        &machine_id,
        &instance_id,
    );
    tokio::select! {
        socket = tokio::time::timeout(CONNECT_TIMEOUT, open) => match socket {
            Ok(Ok(socket)) => Some(socket),
            Ok(Err(error)) => {
                if tokens::refused(&error) {
                    context.tokens.forget(target);
                }
                record_overload(context, target, &error);
                None
            }
            Err(_) => None,
        },
        _ = stopped.changed() => None,
    }
}

enum ReadEnd {
    Ended(Ended),
    RefusedReply(Refusal),
}

struct NodeLoopState<'a> {
    target: &'a PushTarget,
    context: &'a PushContext,
    node_agent_id: &'a str,
    liveness: &'a mut Liveness,
    presence: &'a mut PresenceAcks,
    heartbeat_period: Duration,
}

fn handle_node_read(read: NodeRead, state: &mut NodeLoopState<'_>) -> Option<ReadEnd> {
    match read {
        NodeRead::Frame(frame) if sdk_gaps::is_register_refusal(&frame) => {
            // A token Relaycast no longer takes is minted again on
            // the next connection, as one the upgrade refused is.
            if sdk_gaps::refusal_code(&frame) == Some(NODE_TOKEN_INVALID) {
                state.context.tokens.forget(state.target);
            }
            Some(ReadEnd::RefusedReply(Refusal::of_reply(&frame)))
        }
        NodeRead::Frame(frame) if sdk_gaps::is_register_reply(&frame) => {
            state.liveness.live(Instant::now());
            // The gateway took the socket: a recheck after a
            // workspace pause succeeded.
            state
                .context
                .backoff
                .record_write_success(&state.target.workspace);
            send_state(state.context, state.target, PushState::Live);
            // Anything queued while the socket was down.
            send_signal(
                state.context,
                PushSignal::Wake {
                    agent: state.target.agent.clone(),
                    frame: None,
                },
            );
            None
        }
        NodeRead::Frame(frame) if frame["type"] == "deliver" => {
            send_signal(
                state.context,
                PushSignal::Wake {
                    agent: state.target.agent.clone(),
                    frame: Some(frame),
                },
            );
            None
        }
        NodeRead::Frame(frame) => {
            if let Some(sent_at) = state.presence.confirm(
                &frame,
                state.node_agent_id,
                Instant::now(),
                state.context.timing.heartbeat,
            ) {
                state.liveness.confirmed();
                send_signal(
                    state.context,
                    PushSignal::Presence {
                        target: state.target.clone(),
                        sent_at,
                    },
                );
            }
            None
        }
        NodeRead::Closed(close) => {
            if let Some(close) = close.as_ref().filter(|close| close.is_register_refusal()) {
                return Some(ReadEnd::Ended(Ended::Refused {
                    refusal: Refusal::default().closed(close),
                    at: Instant::now(),
                    socket: None,
                }));
            }
            if shed(close.as_ref(), state.liveness, state.heartbeat_period) {
                let retry_after = close.as_ref().and_then(NodeClose::retry_after);
                state
                    .context
                    .backoff
                    .record_write_pause(&state.target.workspace, retry_after);
            }
            Some(ReadEnd::Ended(ended_closed(
                state.liveness,
                state.heartbeat_period,
            )))
        }
        NodeRead::Failed(_) => Some(ReadEnd::Ended(ended_closed(
            state.liveness,
            state.heartbeat_period,
        ))),
    }
}

/// Holds a socket whose `node.register` was refused, sending nothing, until
/// Relaycast closes it or `until`, when it closes it itself. Its close may
/// add a conflict or a `retry_after` the reply left out. `None`: stopped.
async fn hold_refused(
    socket: &mut Option<sdk_gaps::NodeSocket>,
    refusal: Refusal,
    until: Instant,
    stopped: &mut watch::Receiver<bool>,
) -> Option<Refusal> {
    let Some(mut held) = socket.take() else {
        return Some(refusal);
    };
    let deadline = tokio::time::sleep_until(until.into());
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = stopped.changed() => {
                go_away(&mut held).await;
                return None;
            }
            _ = &mut deadline => {
                go_away(&mut held).await;
                return Some(refusal);
            }
            read = sdk_gaps::next_read(&mut held) => match read {
                NodeRead::Frame(_) => {}
                NodeRead::Closed(Some(close)) => return Some(refusal.closed(&close)),
                NodeRead::Closed(None) | NodeRead::Failed(_) => return Some(refusal),
            },
        }
    }
}

/// Sends a going-away close, giving up after [`CLOSE_GRACE`] so a peer that
/// stopped reading cannot hold up a stop.
async fn go_away(socket: &mut sdk_gaps::NodeSocket) {
    let close = socket.close(Some(CloseFrame {
        code: CloseCode::Away,
        reason: "".into(),
    }));
    let _ = tokio::time::timeout(CLOSE_GRACE, close).await;
}
