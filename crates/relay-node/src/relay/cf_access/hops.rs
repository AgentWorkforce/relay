//! Blocking (ureq) requests that choose the service-token headers again for
//! every hop, so a redirect to another origin never carries them.

use super::Config;
use std::io::Read;
use std::time::Instant;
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
/// Only a 403 from Cloudflare can be Access's page, so no other answer's
/// body is read.
pub fn failure(url: &str, error: ureq::Error) -> HopError {
    match error {
        ureq::Error::Status(status, response) => {
            let server = response.header("server").map(str::to_string);
            let from_cloudflare = server
                .as_deref()
                .is_some_and(|server| server.trim().eq_ignore_ascii_case("cloudflare"));
            if status != 403 || !from_cloudflare {
                return HopError::Refused(status);
            }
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

/// Whether `status` is a redirect a download follows: 301, 302, 303, 307
/// or 308, as ureq's own redirect handling does.
fn is_followed_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// The next hop of a redirect `response` from `from`, or why there is none.
/// With a service token configured, an https request never follows a
/// redirect to plain http; without one, ureq's old behaviour is kept.
fn next_hop(from: &Url, response: &ureq::Response, strict: bool) -> Result<Url, HopError> {
    let status = response.status();
    let location = response.header("location");
    if super::is_access_block(from.as_str(), status, location, None, b"") {
        return Err(HopError::Blocked(super::blocked_message(from.as_str())));
    }
    location
        .and_then(|location| from.join(location).ok())
        .filter(|next| matches!(next.scheme(), "https" | "http"))
        .filter(|next| !(strict && from.scheme() == "https" && next.scheme() == "http"))
        .ok_or(HopError::Refused(status))
}

/// `GET url` on `agent` (built with `redirects(0)`), following up to
/// [`MAX_REDIRECTS`] redirects by hand. Every hop, and the final answer's
/// body read, shares the one `deadline`: a redirect never restarts the
/// budget, so the download cannot outlive the caller's wait for it.
pub fn get(
    agent: &ureq::Agent,
    access: Option<&Config>,
    url: Url,
    deadline: Instant,
) -> Result<ureq::Response, HopError> {
    let mut target = url;
    let mut redirects = 0;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(HopError::Unreachable);
        }
        // ureq applies a request's timeout to its connect, its answer and
        // the reading of its body.
        let request = agent.get(target.as_str()).timeout(remaining);
        let response = with_headers(request, access, target.as_str())
            .call()
            .map_err(|error| failure(target.as_str(), error))?;
        // Only the statuses ureq itself follows; any other answer, other
        // 3xx included, is the response. Without a token, a redirect with
        // no `Location` is the response too, as ureq returned it.
        if !is_followed_redirect(response.status())
            || (access.is_none() && response.header("location").is_none())
        {
            return Ok(response);
        }
        let next = next_hop(&target, &response, access.is_some())?;
        redirects += 1;
        if redirects > MAX_REDIRECTS {
            return Err(HopError::Refused(response.status()));
        }
        target = next;
    }
}
