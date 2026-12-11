//! Cloudflare Access service-token headers for a site behind Access.
//!
//! A self-hosted site can sit behind Cloudflare Access. Browsers sign in
//! through the identity provider, but a headless node cannot, so Access
//! answers it with a login redirect or its own 403 page. Access admits a
//! machine that sends a service token: `CF-Access-Client-Id` and
//! `CF-Access-Client-Secret` on every request, under a Service Auth policy.
//!
//! ```text
//! AGENT_RELAY_CF_ACCESS_CLIENT_ID=<id>.access
//! AGENT_RELAY_CF_ACCESS_CLIENT_SECRET=<secret>        # or
//! AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE=/run/secrets/cf-access-secret
//! AGENT_RELAY_CF_ACCESS_ORIGINS=https://api.example.test,https://cast.example.test
//! ```
//!
//! - Set the id and a secret together, or neither: one alone, or both the
//!   secret and the secret file, is a startup error ([`check`]).
//! - The headers go only to the site's origins: in a build made for its own
//!   site, that site and its `api.`, `cast.` and `history.` hosts (no other
//!   subdomain: a message sender controls attachment addresses) on the same
//!   scheme and port; in every build, the exact origins listed in
//!   `AGENT_RELAY_CF_ACCESS_ORIGINS`. The default build has no site of its
//!   own to send them to, so it needs that list. Every client that carries
//!   them follows no redirect, except an attachment download, which follows
//!   redirects one hop at a time and sends them on a hop only when that
//!   hop's origin is itself one of these ([`hops`]).
//! - Neither value is ever printed: `Debug` redacts both, errors name the
//!   variable rather than the value, and the reqwest header is sensitive.
//! - Access's login redirect and block page become an actionable error
//!   ([`is_access_block`], [`blocked_message`]) instead of a generic failure.

pub mod hops;

use crate::relay::workspace::Secret;
use std::fmt;
use std::path::Path;
use std::sync::OnceLock;
use url::Url;

pub const CLIENT_ID_ENV: &str = "AGENT_RELAY_CF_ACCESS_CLIENT_ID";
pub const CLIENT_SECRET_ENV: &str = "AGENT_RELAY_CF_ACCESS_CLIENT_SECRET";
pub const CLIENT_SECRET_FILE_ENV: &str = "AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE";
pub const ORIGINS_ENV: &str = "AGENT_RELAY_CF_ACCESS_ORIGINS";

pub const CLIENT_ID_HEADER: &str = "CF-Access-Client-Id";
pub const CLIENT_SECRET_HEADER: &str = "CF-Access-Client-Secret";

/// The service token. `Debug` prints neither value.
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceToken {
    client_id: Secret,
    client_secret: Secret,
}

impl fmt::Debug for ServiceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServiceToken { client_id: <redacted>, client_secret: <redacted> }")
    }
}

/// One origin the headers may go to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Allowed {
    scheme: String,
    host: String,
    port: u16,
    /// The site's own entry also admits its service hosts ([`SITE_HOSTS`]).
    subdomains: bool,
}

/// The site's own service hosts, the only subdomains of the site that get
/// the token: Cloud's API, Relaycast and History. Any other subdomain may
/// be a third party's, and a message sender chooses attachment addresses.
const SITE_HOSTS: [&str; 3] = ["api", "cast", "history"];

impl Allowed {
    fn from_origin(url: &Url, subdomains: bool) -> Option<Allowed> {
        Some(Allowed {
            scheme: url.scheme().to_string(),
            host: url.host_str()?.to_ascii_lowercase(),
            port: url.port_or_known_default()?,
            subdomains,
        })
    }

    fn admits(&self, scheme: &str, host: &str, port: u16) -> bool {
        self.scheme == scheme
            && self.port == port
            && (host == self.host
                || (self.subdomains
                    && host
                        .strip_suffix(self.host.as_str())
                        .and_then(|label| label.strip_suffix('.'))
                        .is_some_and(|label| SITE_HOSTS.contains(&label))))
    }
}

/// A configured service token and the origins it is sent to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    token: ServiceToken,
    origins: Vec<Allowed>,
}

/// Why the configuration cannot be used. Names variables, never values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    IdWithoutSecret,
    SecretWithoutId,
    SecretAndSecretFile,
    SecretFileUnreadable,
    InvalidValue(&'static str),
    /// The 1-based position of the bad entry in the origins list. The entry
    /// itself is never kept: it may carry a credential (`https://user:pw@…`).
    InvalidOrigin(usize),
    NoOrigins,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::IdWithoutSecret => write!(
                f,
                "{CLIENT_ID_ENV} is set without a secret: set {CLIENT_SECRET_ENV} (or {CLIENT_SECRET_FILE_ENV}) too, or unset both"
            ),
            ConfigError::SecretWithoutId => write!(
                f,
                "a Cloudflare Access client secret is set without {CLIENT_ID_ENV}: set both, or unset both"
            ),
            ConfigError::SecretAndSecretFile => write!(
                f,
                "set only one of {CLIENT_SECRET_ENV} and {CLIENT_SECRET_FILE_ENV}"
            ),
            ConfigError::SecretFileUnreadable => write!(
                f,
                "the file named by {CLIENT_SECRET_FILE_ENV} could not be read, or is empty"
            ),
            ConfigError::InvalidValue(name) => write!(
                f,
                "{name} must be printable ASCII with no spaces (the value is not shown)"
            ),
            ConfigError::InvalidOrigin(position) => write!(
                f,
                "{ORIGINS_ENV} entry {position} is not an origin (the value is not shown): use https://host[:port] (http only for localhost or 127.0.0.1), with no credentials or path"
            ),
            ConfigError::NoOrigins => write!(
                f,
                "a Cloudflare Access service token is set, but this build has no site of its own: list the site's origins in {ORIGINS_ENV} (for example https://api.<domain>,https://cast.<domain>)"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

fn header_safe(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// The https (or loopback http) origin of `url`, with `ws`/`wss` read as
/// `http`/`https`.
fn origin_parts(url: &Url) -> Option<(&'static str, String, u16)> {
    let scheme = match url.scheme() {
        "https" | "wss" => "https",
        "http" | "ws" => "http",
        _ => return None,
    };
    let host = url.host_str()?.to_ascii_lowercase();
    if scheme == "http" && !loopback(&host) {
        return None;
    }
    let port = url
        .port()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme, host, port))
}

fn parse_origin(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let bare = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && matches!(url.path(), "" | "/");
    let (scheme, host, _) = origin_parts(&url)?;
    (bare && matches!(url.scheme(), "https" | "http") && (scheme == "https" || loopback(&host)))
        .then_some(url)
}

impl Config {
    /// Reads the configuration. `get` reads a variable (an empty value counts
    /// as unset); `read_file` reads the secret file; `site` is the build's
    /// own site when it has one ([`crate::relay::links::is_site_build`]).
    pub fn load(
        get: impl Fn(&str) -> Option<String>,
        read_file: impl Fn(&Path) -> std::io::Result<String>,
        site: Option<&str>,
    ) -> Result<Option<Config>, ConfigError> {
        let get = |name: &str| get(name).filter(|value| !value.trim().is_empty());
        let id = get(CLIENT_ID_ENV);
        let secret = get(CLIENT_SECRET_ENV);
        let secret_file = get(CLIENT_SECRET_FILE_ENV);
        let secret = match (secret, secret_file) {
            (Some(_), Some(_)) => return Err(ConfigError::SecretAndSecretFile),
            (Some(secret), None) => Some(secret.trim().to_string()),
            (None, Some(path)) => {
                let read = read_file(Path::new(path.trim()))
                    .map_err(|_| ConfigError::SecretFileUnreadable)?;
                let read = read.trim().to_string();
                if read.is_empty() {
                    return Err(ConfigError::SecretFileUnreadable);
                }
                Some(read)
            }
            (None, None) => None,
        };
        let (id, secret) = match (id, secret) {
            (None, None) => return Ok(None),
            (Some(_), None) => return Err(ConfigError::IdWithoutSecret),
            (None, Some(_)) => return Err(ConfigError::SecretWithoutId),
            (Some(id), Some(secret)) => (id.trim().to_string(), secret),
        };
        if !header_safe(&id) {
            return Err(ConfigError::InvalidValue(CLIENT_ID_ENV));
        }
        if !header_safe(&secret) {
            return Err(ConfigError::InvalidValue(CLIENT_SECRET_ENV));
        }
        let mut origins = Vec::new();
        if let Some(site) = site.and_then(parse_origin) {
            // A loopback site's subdomains are not the site's.
            let subdomains = site.host_str().is_some_and(|host| !loopback(host));
            origins.extend(Allowed::from_origin(&site, subdomains));
        }
        // Positions count every comma-separated item, empty ones too, so
        // they match the operator's list.
        for (index, entry) in get(ORIGINS_ENV)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .enumerate()
            .filter(|(_, entry)| !entry.is_empty())
        {
            let url = parse_origin(entry).ok_or(ConfigError::InvalidOrigin(index + 1))?;
            origins.extend(Allowed::from_origin(&url, false));
        }
        if origins.is_empty() {
            return Err(ConfigError::NoOrigins);
        }
        Ok(Some(Config {
            token: ServiceToken {
                client_id: Secret::new(id),
                client_secret: Secret::new(secret),
            },
            origins,
        }))
    }

    /// `text` with both token values replaced, for anything logged.
    pub fn redact(&self, text: &str) -> String {
        text.replace(self.token.client_secret.expose(), "[redacted]")
            .replace(self.token.client_id.expose(), "[redacted]")
    }

    /// Whether `url` (http, https, ws or wss) is one of the site's origins.
    pub fn admits(&self, url: &str) -> bool {
        let Ok(url) = Url::parse(url) else {
            return false;
        };
        let Some((scheme, host, port)) = origin_parts(&url) else {
            return false;
        };
        self.origins
            .iter()
            .any(|allowed| allowed.admits(scheme, &host, port))
    }

    /// The two headers for a request to `url`, or none when `url` is not one
    /// of the site's origins.
    pub fn headers_for(&self, url: &str) -> Vec<(&'static str, &str)> {
        if !self.admits(url) {
            return Vec::new();
        }
        vec![
            (CLIENT_ID_HEADER, self.token.client_id.expose()),
            (CLIENT_SECRET_HEADER, self.token.client_secret.expose()),
        ]
    }
}

/// A variable's value for [`Config::load`]. A value that is not Unicode is
/// set, not absent: it becomes a value no check accepts, so startup fails
/// naming the variable instead of running without the token.
fn env_value(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => Some(NOT_UNICODE.to_string()),
    }
}

/// What [`env_value`] reads a non-Unicode value as: a NUL, which is not
/// header-safe, not an origin, and not a path any file can have (opening it
/// always fails), so a malformed secret-file variable can never load a file.
const NOT_UNICODE: &str = "\0";

/// The process's configuration, read once from the environment.
fn configured() -> &'static Result<Option<Config>, ConfigError> {
    static CONFIG: OnceLock<Result<Option<Config>, ConfigError>> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let site = crate::relay::links::built_in_site_url();
        Config::load(
            env_value,
            |path| std::fs::read_to_string(path),
            crate::relay::links::is_site_build().then_some(site),
        )
    })
}

/// Fails when the environment's service token cannot be used: call before
/// anything connects, so a half-set token is a startup error.
pub fn check() -> Result<(), ConfigError> {
    let config = configured().as_ref().map_err(Clone::clone)?;
    if config.is_none()
        && std::env::var(ORIGINS_ENV).is_ok_and(|origins| !origins.trim().is_empty())
    {
        crate::relay::diagnostics::write(format_args!(
            "relay: {ORIGINS_ENV} is set but no Cloudflare Access service token is: set {CLIENT_ID_ENV} and {CLIENT_SECRET_ENV} too, or unset {ORIGINS_ENV}"
        ));
    }
    Ok(())
}

/// The configured token, when it is valid. An unusable configuration sends
/// nothing (and is reported once; [`check`] makes it fatal at startup).
pub fn config() -> Option<&'static Config> {
    match configured() {
        Ok(config) => config.as_ref(),
        Err(error) => {
            static REPORTED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                crate::relay::diagnostics::write(format_args!("relay: {error}"));
            }
            None
        }
    }
}

/// Default headers for a reqwest client whose every request goes to
/// `base_url` (and follows no redirect). Marked sensitive, so reqwest never
/// prints them.
pub fn reqwest_headers(config: Option<&Config>, base_url: &str) -> reqwest::header::HeaderMap {
    let mut map = reqwest::header::HeaderMap::new();
    for (name, value) in config.map(|c| c.headers_for(base_url)).unwrap_or_default() {
        if let Ok(mut value) = reqwest::header::HeaderValue::from_str(value) {
            value.set_sensitive(true);
            map.insert(name, value);
        }
    }
    map
}

/// Adds the headers to a WebSocket upgrade request bound for the site.
pub fn apply_to_websocket(
    config: Option<&Config>,
    request: &mut tokio_tungstenite::tungstenite::handshake::client::Request,
) {
    let uri = request.uri().to_string();
    for (name, value) in config.map(|c| c.headers_for(&uri)).unwrap_or_default() {
        if let Ok(mut value) = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(value) {
            value.set_sensitive(true);
            request.headers_mut().insert(name, value);
        }
    }
}

/// Whether a redirect target is Access's login: a `*.cloudflareaccess.com`
/// host, or a `/cdn-cgi/access/login` path on any host. `/cdn-cgi/` is
/// reserved by Cloudflare on every host it serves, so the host is not
/// checked: a redirect there is reported as an Access block, never followed.
pub fn is_access_login(target: &Url) -> bool {
    let host = target.host_str().unwrap_or_default().to_ascii_lowercase();
    host == "cloudflareaccess.com"
        || host.ends_with(".cloudflareaccess.com")
        || target.path().starts_with("/cdn-cgi/access/login")
}

/// Whether `html` has a `<title>` naming Cloudflare Access.
pub fn has_access_title(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let Some(start) = lower.find("<title") else {
        return false;
    };
    let rest = &lower[start..];
    let end = rest.find("</title").unwrap_or(rest.len());
    rest[..end].contains("cloudflare access")
}

/// Whether an answer is Access refusing the client: a redirect to its login
/// (`location` resolved against `url`), or its 403 page (`Server:
/// cloudflare` and a title naming Cloudflare Access).
pub fn is_access_block(
    url: &str,
    status: u16,
    location: Option<&str>,
    server: Option<&str>,
    body: &[u8],
) -> bool {
    if (300..400).contains(&status) {
        let base = Url::parse(url).ok();
        return location
            .and_then(|location| match &base {
                Some(base) => base.join(location).ok(),
                None => Url::parse(location).ok(),
            })
            .is_some_and(|target| is_access_login(&target));
    }
    status == 403
        && server.is_some_and(|server| server.trim().eq_ignore_ascii_case("cloudflare"))
        && has_access_title(&String::from_utf8_lossy(&body[..body.len().min(64 * 1024)]))
}

/// The error for a request to `url` that Access refused. Names the origin
/// only, never a path or query (a socket URL can carry a credential).
pub fn blocked_message(url: &str) -> String {
    blocked_message_with(config(), url)
}

/// [`blocked_message`] for the configuration given.
pub(crate) fn blocked_message_with(config: Option<&Config>, url: &str) -> String {
    let origin = Url::parse(url)
        .ok()
        .and_then(|url| origin_parts(&url))
        .map(|(scheme, host, port)| format!("{scheme}://{host}:{port}"));
    let Some(origin) = origin else {
        return match config {
            None => format!(
                "blocked by Cloudflare Access: set {CLIENT_ID_ENV} and {CLIENT_SECRET_ENV} to a service token the site's Access policy admits"
            ),
            Some(_) => format!(
                "blocked by Cloudflare Access: the site refused the service token in {CLIENT_ID_ENV}, or the origin is not listed in {ORIGINS_ENV}"
            ),
        };
    };
    match config {
        None => format!(
            "blocked by Cloudflare Access at {origin}: set {CLIENT_ID_ENV} and {CLIENT_SECRET_ENV} to a service token the site's Access policy admits"
        ),
        Some(config) if !config.admits(url) => format!(
            "blocked by Cloudflare Access at {origin}: the service token is not sent there; add the origin to {ORIGINS_ENV}"
        ),
        Some(_) => format!(
            "blocked by Cloudflare Access at {origin}: the site refused the service token in {CLIENT_ID_ENV}; check that its Access application has a Service Auth policy for that token"
        ),
    }
}

/// Logs a block once per process, so a reconnect loop does not repeat it.
pub fn report_block(url: &str) {
    static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        crate::relay::diagnostics::write(format_args!("relay: {}", blocked_message(url)));
    }
}

/// The error a reqwest redirect policy returns for Access's login redirect,
/// so an SDK call reports it instead of a bare 3xx.
#[derive(Debug)]
pub struct AccessBlocked(pub String);

impl fmt::Display for AccessBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AccessBlocked {}

/// Never follows a redirect (the headers and bearer stay with their
/// origin), but turns Access's login redirect into [`AccessBlocked`].
pub fn reqwest_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if is_access_login(attempt.url()) {
            let from = attempt
                .previous()
                .last()
                .map(Url::to_string)
                .unwrap_or_default();
            report_block(&from);
            let message = blocked_message(&from);
            attempt.error(AccessBlocked(message))
        } else {
            attempt.stop()
        }
    })
}

/// The actionable message when an SDK failure is Access refusing the
/// client: the redirect policy's error, or Access's 403 page (whose title
/// the SDK keeps in its non-JSON body summary).
pub fn relay_error_block(error: &relaycast::RelayError) -> Option<String> {
    match error {
        relaycast::RelayError::Http(error) => {
            let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
            while let Some(candidate) = current {
                if let Some(blocked) = candidate.downcast_ref::<AccessBlocked>() {
                    return Some(blocked.0.clone());
                }
                current = candidate.source();
            }
            None
        }
        relaycast::RelayError::Api {
            status: 403,
            code,
            message,
            ..
        } if code == "invalid_response_body" && has_access_title(message) => {
            Some(blocked_message_with(config(), ""))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const ID: &str = "synthetic-id.access";
    const SECRET: &str = "synthetic-secret-value";

    fn load(vars: &[(&str, &str)], site: Option<&str>) -> Result<Option<Config>, ConfigError> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::load(
            |name| vars.get(name).cloned(),
            |path| {
                if path == Path::new("/synthetic/secret") {
                    Ok(format!("{SECRET}\n"))
                } else if path == Path::new("/synthetic/empty") {
                    Ok("\n".into())
                } else {
                    Err(std::io::Error::from(std::io::ErrorKind::NotFound))
                }
            },
            site,
        )
    }

    fn site_config() -> Config {
        load(
            &[(CLIENT_ID_ENV, ID), (CLIENT_SECRET_ENV, SECRET)],
            Some("https://relay.example.test"),
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn neither_is_no_token() {
        assert_eq!(load(&[], Some("https://relay.example.test")), Ok(None));
        assert_eq!(
            load(&[(CLIENT_ID_ENV, ""), (CLIENT_SECRET_ENV, " ")], None),
            Ok(None)
        );
    }

    #[test]
    fn both_or_neither() {
        let site = Some("https://relay.example.test");
        assert_eq!(
            load(&[(CLIENT_ID_ENV, ID)], site),
            Err(ConfigError::IdWithoutSecret)
        );
        assert_eq!(
            load(&[(CLIENT_SECRET_ENV, SECRET)], site),
            Err(ConfigError::SecretWithoutId)
        );
        assert_eq!(
            load(&[(CLIENT_SECRET_FILE_ENV, "/synthetic/secret")], site),
            Err(ConfigError::SecretWithoutId)
        );
        assert_eq!(
            load(
                &[
                    (CLIENT_ID_ENV, ID),
                    (CLIENT_SECRET_ENV, SECRET),
                    (CLIENT_SECRET_FILE_ENV, "/synthetic/secret")
                ],
                site
            ),
            Err(ConfigError::SecretAndSecretFile)
        );
        assert!(
            load(&[(CLIENT_ID_ENV, ID), (CLIENT_SECRET_ENV, SECRET)], site)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn the_secret_may_come_from_a_file() {
        let site = Some("https://relay.example.test");
        let from_file = load(
            &[
                (CLIENT_ID_ENV, ID),
                (CLIENT_SECRET_FILE_ENV, "/synthetic/secret"),
            ],
            site,
        )
        .unwrap()
        .unwrap();
        assert_eq!(from_file, site_config());
        for path in ["/synthetic/missing", "/synthetic/empty"] {
            assert_eq!(
                load(&[(CLIENT_ID_ENV, ID), (CLIENT_SECRET_FILE_ENV, path)], site),
                Err(ConfigError::SecretFileUnreadable)
            );
        }
    }

    #[test]
    fn values_must_be_header_safe() {
        let site = Some("https://relay.example.test");
        assert_eq!(
            load(&[(CLIENT_ID_ENV, "a b"), (CLIENT_SECRET_ENV, SECRET)], site),
            Err(ConfigError::InvalidValue(CLIENT_ID_ENV))
        );
        assert_eq!(
            load(
                &[(CLIENT_ID_ENV, ID), (CLIENT_SECRET_ENV, "x\u{7f}y")],
                site
            ),
            Err(ConfigError::InvalidValue(CLIENT_SECRET_ENV))
        );
    }

    #[test]
    fn the_default_build_needs_explicit_origins() {
        assert_eq!(
            load(&[(CLIENT_ID_ENV, ID), (CLIENT_SECRET_ENV, SECRET)], None),
            Err(ConfigError::NoOrigins)
        );
        let config = load(
            &[
                (CLIENT_ID_ENV, ID),
                (CLIENT_SECRET_ENV, SECRET),
                (
                    ORIGINS_ENV,
                    "https://api.example.test, https://cast.example.test:8443",
                ),
            ],
            None,
        )
        .unwrap()
        .unwrap();
        assert!(config.admits("https://api.example.test/cloud/api/v1/auth/whoami"));
        assert!(config.admits("wss://cast.example.test:8443/v1/node/ws?token=x"));
        assert!(!config.admits("https://cast.example.test/v1/agents"));
        assert!(!config.admits("https://x.api.example.test/"));
        assert!(!config.admits("https://example.test/"));
        for bad in [
            "http://api.example.test",
            "https://api.example.test/path",
            "https://user@api.example.test",
            "api.example.test",
        ] {
            assert_eq!(
                load(
                    &[
                        (CLIENT_ID_ENV, ID),
                        (CLIENT_SECRET_ENV, SECRET),
                        (ORIGINS_ENV, bad)
                    ],
                    None
                ),
                Err(ConfigError::InvalidOrigin(1))
            );
        }
    }

    /// A rejected entry is named by position; its value, which may carry
    /// a credential, is never printed.
    #[test]
    fn a_bad_origin_is_never_printed() {
        let error = load(
            &[
                (CLIENT_ID_ENV, ID),
                (CLIENT_SECRET_ENV, SECRET),
                (
                    ORIGINS_ENV,
                    "https://api.example.test,, https://user:synthetic-pw@cast.example.test",
                ),
            ],
            None,
        )
        .unwrap_err();
        // The empty item counts, so the position matches the list as written.
        assert_eq!(error, ConfigError::InvalidOrigin(3));
        for shown in [error.to_string(), format!("{error:?}")] {
            assert!(!shown.contains("synthetic-pw"), "{shown}");
            assert!(!shown.contains("user"), "{shown}");
        }
    }

    /// A non-Unicode value is invalid configuration, not an unset variable.
    #[test]
    fn a_non_unicode_value_is_an_error_not_unset() {
        assert_eq!(
            load(&[(CLIENT_ID_ENV, NOT_UNICODE)], None),
            Err(ConfigError::IdWithoutSecret)
        );
        assert_eq!(
            load(
                &[(CLIENT_ID_ENV, NOT_UNICODE), (CLIENT_SECRET_ENV, SECRET)],
                None
            ),
            Err(ConfigError::InvalidValue(CLIENT_ID_ENV))
        );
        assert_eq!(
            load(
                &[(CLIENT_ID_ENV, ID), (CLIENT_SECRET_FILE_ENV, NOT_UNICODE)],
                None
            ),
            Err(ConfigError::SecretFileUnreadable)
        );
        // Not even a real file of that name can be read.
        assert!(std::fs::read_to_string(Path::new(NOT_UNICODE)).is_err());
    }

    #[test]
    fn redact_hides_both_values() {
        let redacted = site_config().redact(&format!("echo {ID} and {SECRET}"));
        assert!(
            !redacted.contains(ID) && !redacted.contains(SECRET),
            "{redacted}"
        );
    }

    #[test]
    fn headers_go_only_to_the_site_and_its_service_hosts() {
        let config = site_config();
        for same in [
            "https://relay.example.test/cloud/api/v1/auth/whoami",
            "https://api.relay.example.test/cloud/api/v1/x",
            "https://cast.relay.example.test/v1/agents",
            "https://history.relay.example.test/v1/ingest",
            "wss://cast.relay.example.test/v1/node/ws",
            "https://RELAY.example.test:443/",
        ] {
            assert_eq!(
                config.headers_for(same),
                vec![(CLIENT_ID_HEADER, ID), (CLIENT_SECRET_HEADER, SECRET)],
                "{same}"
            );
        }
        for other in [
            "https://example.test/",
            "https://files.relay.example.test/upload/one",
            "https://customer-blog.relay.example.test/",
            "https://x.api.relay.example.test/",
            "https://apicast.relay.example.test/",
            "https://evilrelay.example.test/",
            "https://relay.example.test.evil.test/",
            "https://relay.example.test:8443/",
            "http://relay.example.test/",
            "ws://cast.relay.example.test/",
            "https://storage.provider.test/bucket/object?sig=x",
            "https://team.cloudflareaccess.com/cdn-cgi/access/login",
            "not a url",
        ] {
            assert!(config.headers_for(other).is_empty(), "{other}");
        }
    }

    #[test]
    fn a_loopback_site_admits_only_itself() {
        let config = load(
            &[(CLIENT_ID_ENV, ID), (CLIENT_SECRET_ENV, SECRET)],
            Some("http://localhost:8787"),
        )
        .unwrap()
        .unwrap();
        assert!(config.admits("http://localhost:8787/cloud/api/v1/x"));
        assert!(config.admits("ws://localhost:8787/v1/node/ws"));
        assert!(!config.admits("http://localhost:9999/"));
        assert!(!config.admits("http://a.localhost:8787/"));
    }

    #[test]
    fn neither_value_is_ever_printed() {
        let config = site_config();
        let debug = format!("{config:?} {:?}", config.token);
        assert!(!debug.contains(ID) && !debug.contains(SECRET), "{debug}");
        assert!(debug.contains("<redacted>"));
        let headers = reqwest_headers(Some(&config), "https://api.relay.example.test");
        assert_eq!(headers.len(), 2);
        assert!(headers.values().all(|value| value.is_sensitive()));
        let debug = format!("{headers:?}");
        assert!(!debug.contains(ID) && !debug.contains(SECRET), "{debug}");
        let errors = [
            ConfigError::IdWithoutSecret,
            ConfigError::SecretWithoutId,
            ConfigError::SecretAndSecretFile,
            ConfigError::SecretFileUnreadable,
            ConfigError::InvalidValue(CLIENT_SECRET_ENV),
            ConfigError::NoOrigins,
        ];
        for error in errors {
            let text = format!("{error} {error:?}");
            assert!(!text.contains(SECRET) && !text.contains(ID));
        }
        for message in [
            blocked_message_with(Some(&config), "https://api.relay.example.test/x?token=t"),
            blocked_message_with(None, "wss://cast.relay.example.test/v1/node/ws?token=t"),
        ] {
            assert!(!message.contains(SECRET) && !message.contains(ID));
            assert!(!message.contains("token=t"), "{message}");
        }
    }

    #[test]
    fn websocket_upgrade_carries_headers_only_for_the_site() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let config = site_config();
        let mut site = "wss://cast.relay.example.test/v1/node/ws"
            .into_client_request()
            .unwrap();
        apply_to_websocket(Some(&config), &mut site);
        assert_eq!(site.headers()[CLIENT_ID_HEADER], ID);
        assert_eq!(site.headers()[CLIENT_SECRET_HEADER], SECRET);
        assert!(site.headers()[CLIENT_SECRET_HEADER].is_sensitive());
        let mut other = "wss://elsewhere.test/v1/node/ws"
            .into_client_request()
            .unwrap();
        apply_to_websocket(Some(&config), &mut other);
        assert!(other.headers().get(CLIENT_ID_HEADER).is_none());
        assert!(other.headers().get(CLIENT_SECRET_HEADER).is_none());
    }

    #[test]
    fn access_blocks_are_recognized() {
        let url = "https://api.relay.example.test/cloud/api/v1/auth/whoami";
        let page = b"<!DOCTYPE html><html><head><title>Forbidden | Cloudflare Access</title></head></html>";
        assert!(is_access_block(
            url,
            302,
            Some("https://team.cloudflareaccess.com/cdn-cgi/access/login/api.relay.example.test?kid=x"),
            None,
            b""
        ));
        assert!(is_access_block(
            url,
            302,
            Some("/cdn-cgi/access/login/api.relay.example.test"),
            None,
            b""
        ));
        assert!(is_access_block(url, 403, None, Some("cloudflare"), page));
        assert!(is_access_block(url, 403, None, Some("Cloudflare"), page));
        // Not Access: another redirect, another server, another page.
        assert!(!is_access_block(
            url,
            302,
            Some("https://relay.example.test/login"),
            None,
            b""
        ));
        assert!(!is_access_block(url, 302, None, None, b""));
        assert!(!is_access_block(url, 403, None, Some("nginx"), page));
        assert!(!is_access_block(
            url,
            403,
            None,
            Some("cloudflare"),
            b"<html><title>Attention Required! | Cloudflare</title></html>"
        ));
        assert!(!is_access_block(url, 200, None, Some("cloudflare"), page));
        assert!(!is_access_block(url, 401, None, Some("cloudflare"), page));
    }

    /// The head of a real Access 403 page, captured live (identifiers
    /// removed by keeping only the head up to its title).
    const REAL_PAGE_HEAD: &str =
        include_str!("../../tests/fixtures/cloudflare-access/403-head.html");

    #[test]
    fn a_real_access_page_is_recognized() {
        let page = format!("{REAL_PAGE_HEAD}<style>{}</style>", "a".repeat(60_000));
        let url = "https://api.relay.example.test/x";
        assert!(is_access_block(
            url,
            403,
            None,
            Some("cloudflare"),
            page.as_bytes()
        ));
        assert!(!is_access_block(
            url,
            403,
            None,
            Some("nginx"),
            page.as_bytes()
        ));
        assert!(!is_access_block(
            url,
            200,
            None,
            Some("cloudflare"),
            page.as_bytes()
        ));
    }

    #[test]
    fn block_messages_are_actionable() {
        let config = site_config();
        let none = blocked_message_with(None, "https://api.relay.example.test/x");
        assert!(none.starts_with("blocked by Cloudflare Access"));
        assert!(none.contains(CLIENT_ID_ENV) && none.contains(CLIENT_SECRET_ENV));
        let refused = blocked_message_with(Some(&config), "https://api.relay.example.test/x");
        assert!(refused.contains("refused the service token"), "{refused}");
        let unlisted = blocked_message_with(Some(&config), "https://other.test/x");
        assert!(unlisted.contains(ORIGINS_ENV), "{unlisted}");
    }

    #[test]
    fn sdk_errors_from_an_access_page_are_recognized() {
        let error = relaycast::RelayError::Api {
            code: "invalid_response_body".into(),
            message: "Server returned a non-JSON 403 response: expected value; body: <!DOCTYPE html><html><head><title>Forbidden | Cloudflare Access</title>".into(),
            status: 403,
            request_id: None,
            attempts: 1,
            retry_after_ms: None,
            details: None,
        };
        assert!(relay_error_block(&error)
            .unwrap()
            .starts_with("blocked by Cloudflare Access"));
        let other = relaycast::RelayError::Api {
            code: "forbidden".into(),
            message: "no".into(),
            status: 403,
            request_id: None,
            attempts: 1,
            retry_after_ms: None,
            details: None,
        };
        assert!(relay_error_block(&other).is_none());
    }
}
