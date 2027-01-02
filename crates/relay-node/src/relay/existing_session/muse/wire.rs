//! Private Unix control-socket wire protocol and client transport.

use super::platform::{FileTypeExt, MetadataExt, UnixStream};
use super::{peer_of, Binding, Failure, Outcome, Request, CONTROL_VERSION, MAX_CONTROL_FRAME};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};

pub trait ControlTransport: Send + Sync {
    fn turn(
        &self,
        request: &Request<'_>,
        command_id: &str,
        request_hash: &str,
        replay: bool,
    ) -> Outcome;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireBinding {
    workspace_id: String,
    session_id: String,
    owner_id: String,
    owner_uid: u32,
    endpoint_id: String,
    auth_id: String,
    protocol_id: String,
    workspace_root: String,
    model_id: String,
    agent_version: String,
    leader_pid: i32,
    leader_start: u64,
    socket_device: u64,
    socket_inode: u64,
}

impl WireBinding {
    pub(super) fn of(binding: &Binding) -> Option<Self> {
        Some(Self {
            workspace_id: binding.workspace_id.clone(),
            session_id: binding.session_id.clone(),
            owner_id: binding.owner_id.clone(),
            owner_uid: binding.owner_uid,
            endpoint_id: binding.endpoint_id.clone(),
            auth_id: binding.auth_id.clone(),
            protocol_id: binding.protocol_id.clone(),
            workspace_root: binding.cwd.to_str()?.to_owned(),
            model_id: binding.model_id.clone(),
            agent_version: binding.agent_version.clone(),
            leader_pid: binding.leader_pid,
            leader_start: binding.leader_start,
            socket_device: binding.socket_device,
            socket_inode: binding.socket_inode,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ControlRequest {
    pub(super) version: u32,
    pub(super) binding: WireBinding,
    pub(super) command_id: String,
    pub(super) request_hash: String,
    pub(super) message_id: String,
    pub(super) text: String,
    pub(super) timeout_ms: u64,
    pub(super) replay: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub(super) enum ControlResponse {
    Delivered {
        command_id: String,
        request_hash: String,
        receipt_id: String,
    },
    Retry {
        failure: WireFailure,
    },
    InDoubt {
        failure: WireFailure,
    },
    Refused {
        failure: WireFailure,
    },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WireFailure {
    IdentityMismatch,
    EndpointUnavailable,
    ProviderRefused,
    TimedOut,
    PriorAttemptUncertain,
    RequestConflict,
}

impl WireFailure {
    fn outcome(self, class: ResponseClass) -> Outcome {
        let failure = match self {
            Self::IdentityMismatch => Failure::IdentityMismatch,
            Self::EndpointUnavailable => Failure::EndpointUnavailable,
            Self::ProviderRefused => Failure::ProviderRefused,
            Self::TimedOut => Failure::TimedOut,
            Self::PriorAttemptUncertain => Failure::PriorAttemptUncertain,
            Self::RequestConflict => Failure::RequestConflict,
        };
        match class {
            ResponseClass::Retry => Outcome::Retry(failure),
            ResponseClass::InDoubt => Outcome::InDoubt(failure),
            ResponseClass::Refused => Outcome::Refused(failure),
        }
    }
}

enum ResponseClass {
    Retry,
    InDoubt,
    Refused,
}

impl From<Outcome> for ControlResponse {
    fn from(outcome: Outcome) -> Self {
        fn wire(failure: Failure) -> WireFailure {
            match failure {
                Failure::IdentityMismatch => WireFailure::IdentityMismatch,
                Failure::EndpointUnavailable => WireFailure::EndpointUnavailable,
                Failure::ProviderRefused => WireFailure::ProviderRefused,
                Failure::TimedOut => WireFailure::TimedOut,
                Failure::PriorAttemptUncertain => WireFailure::PriorAttemptUncertain,
                Failure::RequestConflict => WireFailure::RequestConflict,
                Failure::Disabled
                | Failure::UnsupportedRoute
                | Failure::AuthenticationUnavailable
                | Failure::JournalUnavailable => WireFailure::ProviderRefused,
            }
        }
        match outcome {
            Outcome::Delivered { receipt_id } => Self::Delivered {
                command_id: String::new(),
                request_hash: String::new(),
                receipt_id,
            },
            Outcome::Retry(failure) | Outcome::Waiting(failure) => Self::Retry {
                failure: wire(failure),
            },
            Outcome::InDoubt(failure) => Self::InDoubt {
                failure: wire(failure),
            },
            Outcome::Refused(failure) => Self::Refused {
                failure: wire(failure),
            },
        }
    }
}

pub struct SystemControlTransport;

impl ControlTransport for SystemControlTransport {
    fn turn(
        &self,
        request: &Request<'_>,
        command_id: &str,
        request_hash: &str,
        replay: bool,
    ) -> Outcome {
        let binding = request.binding;
        let Ok(metadata) = fs::symlink_metadata(&binding.socket_path) else {
            return Outcome::Retry(Failure::EndpointUnavailable);
        };
        if !metadata.file_type().is_socket()
            || metadata.uid() != binding.owner_uid
            || metadata.mode() & 0o077 != 0
            || metadata.dev() != binding.socket_device
            || metadata.ino() != binding.socket_inode
        {
            return Outcome::Refused(Failure::IdentityMismatch);
        }
        let Ok(mut socket) = UnixStream::connect(&binding.socket_path) else {
            return Outcome::Retry(Failure::EndpointUnavailable);
        };
        let peer = peer_of(&socket);
        if !peer
            .is_ok_and(|peer| peer.uid == binding.owner_uid && peer.pid == Some(binding.leader_pid))
        {
            return Outcome::Refused(Failure::IdentityMismatch);
        }
        let _ = socket.set_read_timeout(Some(request.timeout));
        let _ = socket.set_write_timeout(Some(request.timeout));
        let Some(wire_binding) = WireBinding::of(binding) else {
            return Outcome::Refused(Failure::IdentityMismatch);
        };
        let frame = ControlRequest {
            version: CONTROL_VERSION,
            binding: wire_binding,
            command_id: command_id.to_owned(),
            request_hash: request_hash.to_owned(),
            message_id: request.message_id.to_owned(),
            text: request.text.to_owned(),
            timeout_ms: request.timeout.as_millis().min(u128::from(u64::MAX)) as u64,
            replay,
        };
        let Ok(encoded) = serde_json::to_vec(&frame) else {
            return Outcome::Refused(Failure::ProviderRefused);
        };
        // The host reads at most MAX_CONTROL_FRAME bytes, including the line
        // delimiter. Refuse before the first side effect when JSON escaping
        // makes an otherwise-valid message too large for that wire contract.
        if encoded.len().saturating_add(1) >= MAX_CONTROL_FRAME as usize {
            return Outcome::Refused(Failure::ProviderRefused);
        }
        if socket.write_all(&encoded).is_err()
            || socket.write_all(b"\n").is_err()
            || socket.flush().is_err()
        {
            // Any write may have reached the host even when the local call
            // reports an error. Keep the journal pinned to this command ID.
            return Outcome::InDoubt(Failure::PriorAttemptUncertain);
        }
        let mut line = String::new();
        let read = BufReader::new(socket)
            .take(MAX_CONTROL_FRAME)
            .read_line(&mut line);
        if read.is_err()
            || read
                .ok()
                .is_some_and(|bytes| bytes as u64 >= MAX_CONTROL_FRAME)
        {
            return Outcome::InDoubt(Failure::PriorAttemptUncertain);
        }
        let Ok(response) = serde_json::from_str::<ControlResponse>(line.trim()) else {
            return Outcome::InDoubt(Failure::PriorAttemptUncertain);
        };
        match response {
            ControlResponse::Delivered {
                command_id: echoed_command,
                request_hash: echoed_hash,
                receipt_id,
            } if echoed_command == command_id && echoed_hash == request_hash => {
                Outcome::Delivered { receipt_id }
            }
            ControlResponse::Delivered { .. } => Outcome::Refused(Failure::IdentityMismatch),
            ControlResponse::Retry { failure } => failure.outcome(ResponseClass::Retry),
            ControlResponse::InDoubt { failure } => failure.outcome(ResponseClass::InDoubt),
            ControlResponse::Refused { failure } => failure.outcome(ResponseClass::Refused),
        }
    }
}
