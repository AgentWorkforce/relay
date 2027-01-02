//! Rebinding must preserve known detachment and retry unknown attachment.
use super::InjectOutcome;
use crate::relay::existing_session::{
    grok::{Authority, ExistingLeaderAuthority},
    Binding,
};
use crate::relay::grok::{rebind_attachment, ClientAttachment, GrokConfig};
use crate::relay::process::ProcessTable;
use std::sync::Arc;

pub(super) fn rebind_failure(
    config: &GrokConfig,
    table: &Arc<dyn ProcessTable>,
    binding: &Binding,
) -> Option<InjectOutcome> {
    match rebind_attachment(
        config,
        &**table,
        binding,
        ExistingLeaderAuthority::new(table.clone()).dead(binding),
    ) {
        ClientAttachment::Attached => None,
        ClientAttachment::Unknown => Some(InjectOutcome::Waiting(
            "The Grok client attachment cannot yet be verified.".into(),
        )),
        ClientAttachment::Detached => Some(InjectOutcome::Refused(
            "The Grok client is no longer attached to its registered route.".into(),
        )),
    }
}
