//! Enrolling, renaming, opening, and registering a spawn node connection.

use super::connection::Ended;
use super::enroll::{
    enroll, enroll_named, node_scoped, rename, replay_rename, rotate, saved, wanted_name, Refused,
    RENAME_UNAVAILABLE,
};
use super::enrollment::{forget, node_file, save, Enrollment};
use super::wire::NodeIdentity;
use super::{wire, NodeConfig, NodeHost, NodeInfo, NodeLink};
use crate::relay::sdk_gaps;
use crate::relay::store::random_uuid;
use crate::relay::workspace::Secret;
use std::time::Duration;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

const REGISTER_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Where the node's socket is opened, and with what credential: Relaycast's
/// `/v1/node/ws` with the node token, or, for a node bridged through
/// Control on a gate-only install, Control's `/relay-node/v1/ws` with the
/// node's relay-node credential. Either goes in the `Authorization`
/// header, never in the URL.
fn socket_target<'a>(config: &'a NodeConfig, enrollment: &'a Enrollment) -> (String, &'a Secret) {
    match config.control_url.as_deref() {
        Some(control_url) if enrollment.bridged => (
            sdk_gaps::control_node_socket_url(control_url, &config.version),
            &config.workspace_key,
        ),
        _ => (
            sdk_gaps::broker_node_socket_url(&config.base_url, &config.version),
            &enrollment.token,
        ),
    }
}

async fn open(
    config: &NodeConfig,
    enrollment: &Enrollment,
) -> Result<sdk_gaps::NodeSocket, tungstenite::Error> {
    let (url, credential) = socket_target(config, enrollment);
    let mut request = url.into_client_request()?;
    let bearer = format!("Bearer {}", credential.expose())
        .parse()
        .map_err(|_| tungstenite::Error::Url(tungstenite::error::UrlError::NoHostName))?;
    request.headers_mut().insert("Authorization", bearer);
    let connect = crate::relay::websocket_tls::connect(request, None);
    match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
        Ok(connected) => connected.map(|(socket, _)| socket),
        Err(_) => Err(tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "no answer in time",
        ))),
    }
}

fn rejected(error: &tungstenite::Error) -> bool {
    matches!(refusal(error), Some(401 | 403))
}

/// The status of an upgrade Agent Relay refused with a plain HTTP answer.
fn refusal(error: &tungstenite::Error) -> Option<u16> {
    match error {
        tungstenite::Error::Http(response) => Some(response.status().as_u16()),
        _ => None,
    }
}

/// Control refused to bridge a node's socket (`status`, no body). Never a
/// rotation: the bridged node holds no token.
async fn bridge_refused(config: &NodeConfig, enrollment: &Enrollment, status: u16) -> Ended {
    let refused = "Agent Relay's Control bridge refused this computer's spawn node.";
    match status {
        401 => Ended::CredentialRefused,
        403 => match enroll(config, &enrollment.node_id, &enrollment.node_name, None).await {
            Ok(_) => Ended::Closed(refused.into()),
            Err(Refused::PlanLimit(limit)) => Ended::Refused(limit),
            Err(Refused::CredentialRejected) => Ended::CredentialRefused,
            Err(Refused::IdTaken) => {
                let _ = forget(&node_file(config));
                Ended::Closed(refused.into())
            }
            Err(reason) => Ended::Closed(format!("{refused} {}", reason.reason())),
        },
        404 => {
            let _ = forget(&node_file(config));
            Ended::Closed(refused.into())
        }
        429 | 503 => Ended::Closed(
            "Agent Relay's Control bridge is busy or restarting; the spawn node will try again."
                .into(),
        ),
        _ => Ended::Closed(refused.into()),
    }
}

/// What a refused rotation or rename ends the connection with.
fn ended_by(host: &dyn NodeHost, refused: Refused) -> Ended {
    match refused {
        Refused::PlanLimit(limit) => Ended::Refused(limit),
        Refused::NoName(reason) => Ended::GaveUp(reason),
        Refused::NodeMismatch(reason) => {
            host.refused(reason.clone());
            Ended::GaveUp(reason)
        }
        Refused::ProofRefused(reason) => Ended::TokenRefused(reason),
        Refused::CredentialRejected => Ended::CredentialRefused,
        refused => Ended::Closed(refused.reason()),
    }
}

/// Brings the saved node to the name it should go by before it registers,
/// under its own id, and says why when it cannot (`SpawnStatus::name_note`).
pub(super) async fn settle_name(
    config: &NodeConfig,
    host: &dyn NodeHost,
    mut enrollment: Enrollment,
) -> Result<(Enrollment, Option<String>), Ended> {
    if enrollment.renamed_from.is_some() && enrollment.rotation_key.is_some() {
        match replay_rename(config, &enrollment).await {
            Ok(renamed) => enrollment = renamed,
            Err(Refused::NameTaken(reason)) => {
                return Ok((enrollment.before_rename(), Some(reason)));
            }
            Err(refused) => return Err(ended_by(host, refused)),
        }
    }
    // The name chosen is the one the node already has (an alternate it
    // took, say): recorded as chosen, so clearing the setting renames it
    // back.
    if !enrollment.chosen && config.chosen_name.as_deref() == Some(enrollment.node_name.as_str()) {
        enrollment.chosen = true;
        save(&node_file(config), &enrollment).map_err(|error| {
            Ended::Closed(format!(
                "Could not save this computer's spawn node: {error}"
            ))
        })?;
    }
    let Some(name) = wanted_name(config, &enrollment) else {
        return Ok((enrollment, None));
    };
    if enrollment.bridged || node_scoped(config) {
        return Ok((enrollment, Some(RENAME_UNAVAILABLE.into())));
    }
    if enrollment.rotation_key.is_some() {
        enrollment = rotate(config, &enrollment)
            .await
            .map_err(|refused| ended_by(host, refused))?;
    }
    match rename(config, &enrollment, &name).await {
        Ok(renamed) => Ok((renamed, None)),
        Err(Refused::NameTaken(reason) | Refused::NoName(reason)) => Ok((enrollment, Some(reason))),
        Err(refused) => Err(ended_by(host, refused)),
    }
}

pub(super) async fn ensure_enrollment(
    config: &NodeConfig,
    host: &dyn NodeHost,
) -> Result<Enrollment, Ended> {
    match saved(config).await {
        Ok(Some(enrollment)) => Ok(enrollment),
        Ok(None) => enroll_named(config, None)
            .await
            .map_err(|refused| ended_by(host, refused)),
        // The saved node's credential is bound to another name: stopped,
        // as for a new enrollment.
        Err(refused) => match refused {
            Refused::NodeMismatch(_) | Refused::CredentialRejected => Err(ended_by(host, refused)),
            other => Err(Ended::Closed(other.reason())),
        },
    }
}

pub(super) async fn open_node_socket(
    config: &NodeConfig,
    host: &dyn NodeHost,
    enrollment: &Enrollment,
) -> Result<sdk_gaps::NodeSocket, Ended> {
    match open(config, enrollment).await {
        Ok(socket) => Ok(socket),
        Err(error) if enrollment.bridged && refusal(&error).is_some() => {
            let status = refusal(&error).unwrap_or_default();
            Err(bridge_refused(config, enrollment, status).await)
        }
        Err(error) if rejected(&error) => {
            let refused = "Agent Relay refused this computer's spawn node.";
            Err(match rotate(config, enrollment).await {
                Ok(_) => Ended::Closed(refused.into()),
                Err(Refused::NoName(reason)) => Ended::GaveUp(format!("{refused} {reason}")),
                Err(Refused::ProofRefused(reason)) => {
                    Ended::TokenRefused(format!("{refused} {reason}"))
                }
                Err(reason) => ended_by(host, reason),
            })
        }
        Err(error) => Err(Ended::Closed(format!(
            "Could not reach Agent Relay: {error}"
        ))),
    }
}

pub(super) async fn register_node(
    config: &NodeConfig,
    host: &dyn NodeHost,
    socket: &mut sdk_gaps::NodeSocket,
    enrollment: &Enrollment,
    stopped: &mut watch::Receiver<bool>,
) -> Result<(NodeInfo, NodeIdentity, bool), Ended> {
    let node = NodeInfo {
        node_id: enrollment.node_id.clone(),
        node_name: enrollment.node_name.clone(),
    };
    // Before the registration's capabilities: a node another account owns
    // never advertises spawns, even for a moment after a restart.
    host.claim(&node, &enrollment.token);
    let identity = NodeIdentity {
        node_id: enrollment.node_id.clone(),
        name: enrollment.node_name.clone(),
        instance_id: format!("broker_{}", random_uuid()),
        version: config.version.clone(),
    };
    host.prepare_advertisement();
    let advertisement = host.advertisement(&config.harnesses, &config.repositories);
    let register_id = format!("node_register_{}", random_uuid());
    if sdk_gaps::send_frame(socket, &identity.register(&register_id, &advertisement))
        .await
        .is_err()
    {
        return Err(Ended::Closed(
            "Agent Relay closed the spawn node's connection.".into(),
        ));
    }
    let registered = tokio::time::timeout(REGISTER_TIMEOUT, async {
        loop {
            match sdk_gaps::next_frame(socket).await {
                Some(Ok(frame)) => {
                    if let Some(answer) = wire::reply_to(&frame, &register_id) {
                        return answer
                            .map(wire::error_details_agreed)
                            .map_err(|refusal| refusal.message);
                    }
                }
                _ => return Err("Agent Relay closed the spawn node's connection.".to_string()),
            }
        }
    });
    let error_details = tokio::select! {
        result = registered => match result {
            Ok(Ok(error_details)) => error_details,
            Ok(Err(reason)) => return Err(Ended::Closed(reason)),
            Err(_) => return Err(Ended::Closed("Agent Relay did not accept the spawn node in time.".into())),
        },
        _ = stopped.changed() => return Err(Ended::Stopped),
    };
    Ok((node, identity, error_details))
}

pub(super) async fn send_retained_results(
    socket: &mut sdk_gaps::NodeSocket,
    host: &dyn NodeHost,
    link: &NodeLink,
) -> Result<(), Ended> {
    // What the last connection did not see Relaycast take.
    let retained = link.retained_results();
    super::connection::note_refusals(host, link);
    for frame in retained {
        if sdk_gaps::send_frame(socket, &frame).await.is_err() {
            return Err(Ended::Closed(
                "Agent Relay closed the spawn node while settling results.".into(),
            ));
        }
        link.result_resent(&frame);
        host.sent(&frame);
    }
    Ok(())
}
