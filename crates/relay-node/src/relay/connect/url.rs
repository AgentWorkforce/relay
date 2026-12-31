use sha2::{Digest, Sha256};

#[cfg(debug_assertions)]
const CONNECT_JOIN_OVERRIDE: &str = "AGENT_RELAY_CONNECT_JOIN_BASE_URL";

/// The public Agent Relay site. Its Connect invitations are open to any
/// build, including one made for a self-hosted site: a guest needs no
/// account there, and its participant token is scoped to the one room.
pub(crate) const PUBLIC_CONNECT_SITE: &str = "https://agentrelay.com";

/// Shipped release builds have exactly one destination. Debug builds may
/// point at a loopback join handler for an accountless end-to-end against
/// real Relaycast without waiting for a Cloud deployment.
pub(super) fn debug_join_override() -> Option<String> {
    #[cfg(debug_assertions)]
    {
        std::env::var(CONNECT_JOIN_OVERRIDE).ok()
    }
    #[cfg(not(debug_assertions))]
    {
        None
    }
}

/// The site whose Cloud issued a Connect link: this build's own site for a
/// bare id or one of its links, or [`PUBLIC_CONNECT_SITE`] for a public
/// invitation. Any other origin is refused, so a pasted link cannot point
/// this desktop at an arbitrary host.
pub(crate) fn connect_site(link: &str) -> Option<&'static str> {
    connect_site_for(link, crate::relay::links::built_in_site_url())
}

/// [`connect_site`] for a build made for `built_in`.
pub(super) fn connect_site_for<'a>(link: &str, built_in: &'a str) -> Option<&'a str> {
    if !link.contains("://") {
        return Some(built_in);
    }
    let origin = url::Url::parse(link).ok()?.origin();
    [built_in, PUBLIC_CONNECT_SITE]
        .into_iter()
        .find(|site| url::Url::parse(site).is_ok_and(|site| site.origin() == origin))
}

pub(crate) fn connect_id(link: &str) -> Option<String> {
    let id = if link.contains("://") {
        // An invite link is one this build's site, or the public site, issued.
        connect_site(link)?;
        let url = url::Url::parse(link).ok()?;
        let parts: Vec<_> = url
            .path_segments()?
            .filter(|part| !part.is_empty())
            .collect();
        if parts.last() == Some(&"join") {
            parts.get(parts.len().checked_sub(2)?)?.to_string()
        } else {
            parts.last()?.to_string()
        }
    } else {
        link.trim().to_string()
    };
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(id)
}

pub(super) fn cloud_join_url(site: &str, id: &str, debug_override: Option<&str>) -> String {
    if let Some(base) = debug_override.and_then(|base| {
        let url = url::Url::parse(base).ok()?;
        let loopback = match url.host()? {
            url::Host::Domain(host) => host == "localhost",
            url::Host::Ipv4(host) => host.is_loopback(),
            url::Host::Ipv6(host) => host.is_loopback(),
        };
        (url.scheme() == "http"
            && loopback
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none())
        .then(|| base.trim_end_matches('/'))
    }) {
        return format!("{base}/cloud/connect/{id}/join");
    }
    format!("{}/cloud/connect/{id}/join", site.trim_end_matches('/'))
}

pub(super) fn cloud_roster_url(site: &str, id: &str, debug_override: Option<&str>) -> String {
    let join = cloud_join_url(site, id, debug_override);
    format!("{}/participants", join.trim_end_matches("/join"))
}

pub(super) fn cloud_owner_question_url(
    site: &str,
    id: &str,
    debug_override: Option<&str>,
) -> String {
    let join = cloud_join_url(site, id, debug_override);
    format!("{}/owner-questions", join.trim_end_matches("/join"))
}

pub(super) fn cloud_invite_url(site: &str, id: &str, debug_override: Option<&str>) -> String {
    if let Some(join) = cloud_join_url(site, id, debug_override).strip_suffix("/join") {
        return join.replace("/cloud/connect/", "/connect/");
    }
    format!("{}/connect/{id}", site.trim_end_matches('/'))
}

/// A join on this build's own site.
#[cfg(test)]
pub(crate) fn join_request_hash(
    connect_id: &str,
    name: Option<&str>,
    host_claim: Option<&str>,
) -> String {
    join_request_hash_at(None, connect_id, name, host_claim)
}

/// Stable across a repeat of the same local join, while keeping the session
/// identity and host claim out of the public request header. `cloud_site` is
/// the Connect's site when it is not this build's own. A join on this build's
/// own site (`None`) keeps the original fingerprint, so a pending attempt
/// saved before sites were recorded is still retried with its idempotency key.
pub(crate) fn join_request_hash_at(
    cloud_site: Option<&str>,
    connect_id: &str,
    name: Option<&str>,
    host_claim: Option<&str>,
) -> String {
    let request = match cloud_site {
        None => serde_json::to_vec(&("relay-connect-join:v1", connect_id, name, host_claim)),
        Some(site) => {
            serde_json::to_vec(&("relay-connect-join:v2", site, connect_id, name, host_claim))
        }
    }
    .unwrap_or_default();
    let digest = Sha256::digest(request);
    format!("{digest:x}")
}
