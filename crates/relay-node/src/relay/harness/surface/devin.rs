//! A Devin session's surfaces (`SurfaceFacet`): refused either way. A Devin Cloud
//! session runs in the cloud (`remote`); Agent Relay knows no address for
//! its page. A local Devin CLI session records nothing Agent Relay can
//! resume it from (`no_resume`).

use super::{SurfaceFacet, SurfacePlan, SurfaceSession};
use crate::relay::contract::agents::SessionSurfaceReason;
use crate::relay::store::{SessionKind, Target};

/// Devin's facet; it reads nothing (`Registration::surface`).
pub(crate) static FACET: Devin = Devin;

pub(crate) struct Devin;

impl SurfaceFacet for Devin {
    fn handles(&self, target: &Target) -> bool {
        target.kind == SessionKind::Devin
    }

    fn plan(&self, session: &SurfaceSession<'_>) -> SurfacePlan {
        if session.host == Some(crate::relay::devin_cloud::CLOUD_HOST) {
            return SurfacePlan::refused(
                SessionSurfaceReason::Remote,
                "This session runs in Devin Cloud. Open it in Devin.",
            );
        }
        SurfacePlan::refused(
            SessionSurfaceReason::NoResume,
            "Devin's CLI keeps nothing Agent Relay can reopen this session from.",
        )
    }
}
