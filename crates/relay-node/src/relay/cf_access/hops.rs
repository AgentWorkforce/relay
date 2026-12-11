//! Blocking (ureq) requests that choose the service-token headers again for
//! every hop, so a redirect to another origin never carries them.

use super::Config;
use std::io::Read;
use url::Url;

/// The most redirects a download follows (ureq's own default).
pub const MAX_REDIRECTS: usize = 5;

/// Why a request got no usable answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HopError {
    /// The host answered with this status.
    Refused(u16),
    /// Cloudflare Access refused the client; the message says what to set.
    Blocked(String),
    /// No answer.
    Unreachable,
}

impl std::fmt::Display for HopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HopError::Refused(status) => write!(f, "refused (HTTP {status})"),
            HopError::Blocked(message) => f.write_str(message),
            HopError::Unreachable => f.write_str("unreachable"),
        }
    }
}

impl std::error::Error for HopError {}

/// `request` to `url`, with the service-token headers when `url` is one of
/// the site's origins.
pub fn with_headers(
    mut request: ureq::Request,
    access: Option<&Config>,
    url: &str,
) -> ureq::Request {
    for (name, value) in access.map(|a| a.headers_for(url)).unwrap_or_default() {
        request = request.set(name, value);
    }
    request
}

/// Classifies a failed answer: Access's block page, or a plain refusal.
pub fn failure(url: &str, error: ureq::Error) -> HopError {
    match error {
        ureq::Error::Status(status, response) => {
            let server = response.header("server").map(str::to_string);
            let mut page = Vec::new();
            let _ = response
                .into_reader()
                .take(64 * 1024)
                .read_to_end(&mut page);
            if super::is_access_block(url, status, None, server.as_deref(), &page) {
                HopError::Blocked(super::blocked_message(url))
            } else {
                HopError::Refused(status)
            }
        }
        ureq::Error::Transport(_) => HopError::Unreachable,
    }
}

/// The next hop of a redirect `response` from `from`, or why there is none.
fn next_hop(from: &Url, response: &ureq::Response) -> Result<Url, HopError> {
    let status = response.status();
    let location = response.header("location");
    if super::is_access_block(from.as_str(), status, location, None, b"") {
        return Err(HopError::Blocked(super::blocked_message(from.as_str())));
    }
    location
        .and_then(|location| from.join(location).ok())
        .filter(|next| matches!(next.scheme(), "https" | "http"))
        .filter(|next| !(from.scheme() == "https" && next.scheme() == "http"))
        .ok_or(HopError::Refused(status))
}

/// `GET url` on `agent` (built with `redirects(0)`), following up to
/// [`MAX_REDIRECTS`] redirects by hand.
pub fn get(
    agent: &ureq::Agent,
    access: Option<&Config>,
    url: Url,
) -> Result<ureq::Response, HopError> {
    let mut target = url;
    let mut redirects = 0;
    loop {
        let response = with_headers(agent.get(target.as_str()), access, target.as_str())
            .call()
            .map_err(|error| failure(target.as_str(), error))?;
        if !(300..400).contains(&response.status()) {
            return Ok(response);
        }
        let next = next_hop(&target, &response)?;
        redirects += 1;
        if redirects > MAX_REDIRECTS {
            return Err(HopError::Refused(response.status()));
        }
        target = next;
    }
}
