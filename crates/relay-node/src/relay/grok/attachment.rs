//! Delivery distinguishes proved detachment from temporarily unreadable state.
use super::{
    attached_leader_socket, decode_active_sessions, is_grok_process, is_unified_client, GrokConfig,
};
use crate::relay::existing_session::Binding;
use crate::relay::process::ProcessTable;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientAttachment {
    Attached,
    Detached,
    Unknown,
}

pub(crate) fn delivery_attachment(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    binding: &Binding,
) -> ClientAttachment {
    let records = std::fs::read(config.active_sessions())
        .ok()
        .and_then(|bytes| {
            serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .filter(|value| value.is_array())
                .map(|_| decode_active_sessions(&bytes))
        });
    let Some(mut records) = records else {
        return if crate::relay::process::unified_grok_version(&binding.executable).is_some() {
            ClientAttachment::Unknown
        } else {
            ClientAttachment::Attached
        };
    };
    // As in open_sessions, a registry row takes precedence over a Paseo row.
    if !records
        .iter()
        .any(|client| client.session_id == binding.session_id)
    {
        records.extend(
            super::paseo_sessions(table, binding.owner_uid)
                .into_iter()
                .filter(|client| client.session_id == binding.session_id),
        );
    }
    let mut result = ClientAttachment::Attached;
    for client in records.into_iter().filter(|client| {
        client.session_id == binding.session_id
            && table
                .process(client.pid)
                .is_some_and(|process| process.uid == binding.owner_uid)
            && is_grok_process(table, client.pid)
            && is_unified_client(table, client.pid)
    }) {
        if table
            .arguments(client.pid)
            .iter()
            .any(|arg| arg == "--no-leader")
        {
            return ClientAttachment::Detached;
        }
        match attached_leader_socket(table, client.pid) {
            Some(socket) if socket != binding.socket_path => return ClientAttachment::Detached,
            Some(_) => {}
            None => result = ClientAttachment::Unknown,
        }
    }
    result
}
