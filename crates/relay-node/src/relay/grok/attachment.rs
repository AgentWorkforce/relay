//! Delivery distinguishes proved detachment from temporarily unreadable state.
use super::{attached_leader_socket, decode_active_sessions, ActiveSession, GrokConfig};
use crate::relay::existing_session::{grok::explicit_socket, Binding};
use crate::relay::process::{is_grok_executable, unified_grok_version, ProcessTable};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientAttachment {
    Attached,
    Detached,
    Unknown,
}

pub(super) fn read_registry(config: &GrokConfig) -> Result<Option<Vec<ActiveSession>>, ()> {
    let bytes = match std::fs::read(config.active_sessions()) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(serde_json::Value::Array(_)) => Ok(Some(decode_active_sessions(&bytes))),
        _ => Err(()),
    }
}

pub(crate) fn delivery_attachment(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    binding: &Binding,
) -> ClientAttachment {
    attachment(config, table, binding, false)
}

/// Rebinding may follow an implicit shared-daemon route only after the old
/// leader is proven dead. Explicit socket changes and detachment still refuse.
pub(crate) fn rebind_attachment(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    binding: &Binding,
    old_leader_dead: bool,
) -> ClientAttachment {
    attachment(config, table, binding, old_leader_dead)
}

fn attachment(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    binding: &Binding,
    allow_replacement: bool,
) -> ClientAttachment {
    let unavailable = if unified_grok_version(&binding.executable).is_some() {
        ClientAttachment::Unknown
    } else {
        ClientAttachment::Attached
    };
    let records = match read_registry(config) {
        Ok(records) => records,
        Err(()) if unavailable == ClientAttachment::Unknown => return unavailable,
        // Legacy Paseo still needs its own check when the TUI registry cannot
        // be read, as it did before unified attachment discovery.
        Err(()) => None,
    };
    let mut states: Vec<_> = records
        .iter()
        .flatten()
        .filter(|client| client.session_id == binding.session_id)
        .filter_map(|client| {
            client_attachment(
                table,
                binding,
                client.pid,
                unavailable,
                false,
                allow_replacement,
            )
        })
        .collect();
    // Only eligible registry clients take precedence over Paseo discovery.
    // Paseo-only sessions need not have a TUI registry in Desktop's Grok home.
    if states.is_empty() {
        states.extend(
            super::paseo_sessions(table, binding.owner_uid)
                .into_iter()
                .filter(|client| client.session_id == binding.session_id)
                .filter_map(|client| {
                    client_attachment(
                        table,
                        binding,
                        client.pid,
                        unavailable,
                        true,
                        allow_replacement,
                    )
                }),
        );
    }
    if states.contains(&ClientAttachment::Detached) {
        ClientAttachment::Detached
    } else if states.contains(&ClientAttachment::Unknown) {
        ClientAttachment::Unknown
    } else if states.is_empty() && unavailable == ClientAttachment::Unknown {
        if records.is_none() {
            ClientAttachment::Unknown
        } else {
            ClientAttachment::Detached
        }
    } else {
        ClientAttachment::Attached
    }
}

fn client_attachment(
    table: &dyn ProcessTable,
    binding: &Binding,
    pid: i32,
    unavailable: ClientAttachment,
    paseo: bool,
    allow_replacement: bool,
) -> Option<ClientAttachment> {
    let Some(process) = table.process(pid) else {
        return (!table.process_gone(pid)).then_some(unavailable);
    };
    if process.uid != binding.owner_uid {
        return None;
    }
    let Some(executable) = table.executable(pid) else {
        return Some(unavailable);
    };
    if !is_grok_executable(&executable) {
        return None;
    }
    let unified = unified_grok_version(&executable).is_some();
    if !unified && unified_grok_version(&binding.executable).is_some() {
        return None;
    }
    if !unified && !paseo {
        return Some(ClientAttachment::Attached);
    }
    let arguments = table.arguments(pid);
    if arguments.iter().any(|arg| arg == "--no-leader") {
        return Some(ClientAttachment::Detached);
    }
    // An explicit different route rules out this binding even when its new
    // leader is absent or the kernel cannot report the client's socket.
    if matches!(explicit_socket(&arguments), Ok(Some(socket)) if socket != binding.socket_path) {
        return Some(ClientAttachment::Detached);
    }
    Some(match attached_leader_socket(table, pid) {
        Some(socket) if socket != binding.socket_path && !(unified && allow_replacement) => {
            ClientAttachment::Detached
        }
        Some(_) => ClientAttachment::Attached,
        None if unified => ClientAttachment::Unknown,
        None => ClientAttachment::Detached,
    })
}
