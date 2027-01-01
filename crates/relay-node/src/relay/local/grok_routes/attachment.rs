//! Rebinding must preserve known detachment and retry unknown attachment.
use super::InjectOutcome;
use crate::relay::existing_session::Binding;
use crate::relay::grok::{delivery_attachment, ClientAttachment, GrokConfig};
use crate::relay::process::ProcessTable;

pub(super) fn rebind_failure(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    binding: &Binding,
) -> Option<InjectOutcome> {
    match delivery_attachment(config, table, binding) {
        ClientAttachment::Attached => None,
        ClientAttachment::Unknown => Some(InjectOutcome::Waiting(
            "The Grok client attachment cannot yet be verified.".into(),
        )),
        ClientAttachment::Detached => Some(InjectOutcome::Refused(
            "The Grok client is no longer attached to its registered route.".into(),
        )),
    }
}
