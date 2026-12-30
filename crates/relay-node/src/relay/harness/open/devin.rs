//! Opening a Devin session (`OpenFacet`): refused either way. A Devin Cloud
//! session runs in the cloud (`remote`); Agent Relay knows no address for
//! its page. A local Devin CLI session records nothing Agent Relay can
//! resume it from (`no_resume`).

use super::{OpenFacet, OpenPlan, OpenSession};
use crate::relay::contract::agents::SessionOpenReason;
use crate::relay::store::{SessionKind, Target};

/// Devin's facet; it reads nothing (`Registration::opens`).
pub(crate) static FACET: Devin = Devin;

pub(crate) struct Devin;

impl OpenFacet for Devin {
    fn handles(&self, target: &Target) -> bool {
        target.kind == SessionKind::Devin
    }

    fn plan(&self, session: &OpenSession<'_>) -> OpenPlan {
        if session.host == Some(crate::relay::devin_cloud::CLOUD_HOST) {
            return OpenPlan::refused(
                SessionOpenReason::Remote,
                "This session runs in Devin Cloud. Open it in Devin.",
            );
        }
        OpenPlan::refused(
            SessionOpenReason::NoResume,
            "Devin's CLI keeps nothing Agent Relay can reopen this session from.",
        )
    }
}
