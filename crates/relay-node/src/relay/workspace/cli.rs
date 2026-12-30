//! The workspace the `agent-relay` CLI selects, read and never written.
//!
//! This follows the CLI's precedence ladder
//! (`packages/cloud/src/project-workspace-key.ts` `resolveWorkspaceSelection`)
//! and its transport rule (`packages/cli/src/cli/lib/sdk-client.ts`
//! `resolveWorkspaceTransport`), minus the `--workspace-key` flag the daemon
//! has no equivalent of:
//!
//! 1. **env**: `RELAY_WORKSPACE_KEY` > `AGENT_RELAY_WORKSPACE_KEY` > `RELAY_API_KEY`;
//! 2. **project**: `<project>/.agentworkforce/relay/workspace-key.json`, where
//!    the project is `AGENT_RELAY_PROJECT` (the CLI's explicit project root;
//!    the daemon has no working directory of its own to search from). An
//!    absent or malformed pin falls through, as in the CLI;
//! 3. **store**: the active entry of `$AGENT_RELAY_HOME/workspaces.json`
//!    (`{ active, workspaces: { name: { key } } }`). A file that exists but
//!    cannot be read or parsed is an error, as in the CLI.
//!
//! The destination is then chosen the CLI's way:
//!
//! - a persisted project route (`relaycastRoute` + `relaycastBaseUrl`) must be
//!   one of Agent Relay's own gateways, and a credential bound to another
//!   server is refused rather than sent there;
//! - otherwise a non-blank `RELAY_BASE_URL` is used (a malformed one is an
//!   error, never a fallback);
//! - otherwise the credential's binding in `relaycast-origins.json`;
//! - otherwise `https://cast.agentrelay.com`, where unbound keys belong.
//!
//! A build made for its own site ([`links::is_site_build`]) never sends a
//! key to Agent Relay's public gateways on its own: an unbound key (no
//! recorded server, no `RELAY_BASE_URL`; an `ar_ws_`/`ar_ag_` key is not
//! presumed armadillo's) is an error naming the bindings file and the site,
//! and a persisted route must name the site's own Relaycast origin (what its
//! sign-in recorded) whatever its kind.
//!
//! Whenever a credential is about to be used the bindings file must parse:
//! a malformed one fails closed.

use super::origin_binding::{self, OriginBindings};
use super::{
    key_kind, validated_base_url, KeyKind, Secret, Workspace, WorkspaceSource, ARMADILLO_ORIGIN,
    DEFAULT_BASE_URL, NODE_KEY_PREFIX,
};
use crate::relay::links;
use std::path::Path;

mod store;
use store::{
    project_data_dir, read_active_store_key, read_project_session, trimmed, ProjectSession, Route,
};
#[cfg(test)]
use store::{credential_ref, without_verbatim_prefix, PROJECT_DATA_DIR};
#[cfg(test)]
use std::path::PathBuf;

/// Workspace-key environment variables, highest precedence first.
pub const WORKSPACE_KEY_ENV_VARS: [&str; 3] = super::WORKSPACE_KEY_ENV;
/// The CLI's explicit project root.
pub const PROJECT_ENV: &str = "AGENT_RELAY_PROJECT";
/// The explicit Relaycast base URL the CLI honours.
pub const BASE_URL_ENV: &str = "RELAY_BASE_URL";
pub const WORKSPACE_STORE_FILE: &str = "workspaces.json";
pub const PROJECT_WORKSPACE_KEY_FILE: &str = "workspace-key.json";
pub const RELAYCAST_CREDENTIALS_FILE: &str = "relaycast-credentials.json";

const CANONICAL_RELAYCAST_ORIGIN: &str = "https://cast.agentrelay.com";
const AGENT37_RELAYCAST_ORIGIN: &str = "https://agent37-cast.agentrelay.com";
const DEV_RELAYCAST_ORIGIN: &str = "https://dev-cast.agentrelay.com";
const DEV_CLOUD_API_URL: &str = "https://dev.agentrelay.com/cloud";

/// One selected key, where it came from, and the project route it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Selection {
    key: String,
    source: WorkspaceSource,
    project: Option<ProjectSession>,
    /// The Relaycast origin the store entry records (`base_url`), used only
    /// for a node-scoped key.
    base_url: Option<String>,
    /// The Control origin the store entry or pin records, used only for a
    /// node-scoped key.
    control_url: Option<String>,
}

/// The build resolving a CLI key: the site it was made for and, in a site
/// build, that site's own Relaycast origin when its sign-in recorded one.
#[derive(Clone, Copy, Debug)]
struct Build<'a> {
    site: &'a str,
    site_relaycast: Option<&'a str>,
}

impl Build<'_> {
    fn is_site(&self) -> bool {
        links::is_site_build_for(self.site)
    }
}

/// The CLI's workspace for this machine: `Ok(None)` when the CLI selects
/// none, `Err` with a printable reason (never key material) when its files
/// or settings forbid using the one it selects.
pub fn resolve(
    env: &dyn Fn(&str) -> Option<String>,
    relay_home: &Path,
) -> Result<Option<Workspace>, String> {
    resolve_for_site(env, relay_home, links::built_in_site_url(), None)
}

/// [`resolve`] for a build whose built-in site is `site`. In a site build
/// `site_relaycast` is the site's own Relaycast origin (the one its
/// sign-in recorded), the only one a persisted route may name; the default
/// build ignores it.
pub fn resolve_for_site(
    env: &dyn Fn(&str) -> Option<String>,
    relay_home: &Path,
    site: &str,
    site_relaycast: Option<&str>,
) -> Result<Option<Workspace>, String> {
    let Some(selection) = select(env, relay_home)? else {
        return Ok(None);
    };
    let build = Build {
        site,
        site_relaycast,
    };
    transport(selection, env, relay_home, build).map(Some)
}

fn select(
    env: &dyn Fn(&str) -> Option<String>,
    relay_home: &Path,
) -> Result<Option<Selection>, String> {
    let data_dir = env(PROJECT_ENV)
        .and_then(trimmed)
        .map(|root| project_data_dir(Path::new(&root)));
    let project = data_dir
        .as_deref()
        .and_then(|dir| read_project_session(dir, relay_home));

    for name in WORKSPACE_KEY_ENV_VARS {
        if let Some(key) = env(name).and_then(trimmed) {
            // The pin's route rides along only for the same key, as in the CLI.
            let project = project.filter(|project| project.workspace_key == key);
            return Ok(Some(Selection {
                key,
                source: WorkspaceSource::CliEnv(name.to_string()),
                project,
                base_url: None,
                control_url: None,
            }));
        }
    }
    if let (Some(project), Some(dir)) = (project, data_dir) {
        return Ok(Some(Selection {
            key: project.workspace_key.clone(),
            source: WorkspaceSource::CliProject(dir.join(PROJECT_WORKSPACE_KEY_FILE)),
            control_url: project.control_url.clone(),
            project: Some(project),
            base_url: None,
        }));
    }
    let store = relay_home.join(WORKSPACE_STORE_FILE);
    Ok(read_active_store_key(&store)?.map(|entry| Selection {
        key: entry.key,
        source: WorkspaceSource::CliStore {
            file: store,
            name: entry.name,
        },
        project: None,
        base_url: entry.base_url,
        control_url: entry.control_url,
    }))
}

fn transport(
    selection: Selection,
    env: &dyn Fn(&str) -> Option<String>,
    relay_home: &Path,
    build: Build<'_>,
) -> Result<Workspace, String> {
    let project = selection.project.as_ref();
    let credential = project
        .and_then(|project| project.relaycast_api_key.clone())
        .unwrap_or_else(|| selection.key.clone());
    let kind = match key_kind(&credential) {
        Some(kind) => kind,
        None => {
            return Err(format!(
                "The workspace key from {} is not a Relaycast workspace key.",
                selection.source.describe()
            ))
        }
    };
    let control_url = match kind {
        KeyKind::Workspace => None,
        KeyKind::NodeScoped => Some(node_key_control_url(&selection)?),
    };
    if kind == KeyKind::NodeScoped {
        // The active store entry records the Relaycast origin the node
        // credential was issued for; its spawn socket goes there. Without
        // it no other origin is guessed (the public gateway included).
        if matches!(selection.source, WorkspaceSource::CliStore { .. })
            && selection.base_url.is_none()
        {
            return Err(format!(
                "The node credential ({NODE_KEY_PREFIX}…) from {} has no base_url: a node \
                 credential's spawn node connects only to the Relaycast origin recorded \
                 beside it. Record base_url with the agent-relay CLI.",
                selection.source.describe()
            ));
        }
        if let Some(recorded) = selection.base_url.as_deref() {
            let base_url = validated_base_url(recorded).ok_or_else(|| {
                format!(
                    "The node credential's base_url in {} is not a bare https origin.",
                    selection.source.describe()
                )
            })?;
            return Ok(Workspace {
                key: Secret::new(credential),
                base_url,
                workspace_id: None,
                source: selection.source,
                control_url,
                gate_url: None,
            });
        }
    }
    let bindings_path = origin_binding::bindings_path(relay_home);
    let bindings = origin_binding::read_bindings(&bindings_path)?;
    let base_url = match persisted_route_origin(project, build)? {
        Some(persisted) => {
            // A derived destination never moves a binding.
            accept_derived_destination(&bindings, &credential, &persisted, build)?;
            persisted
        }
        None => {
            let requested = match env(BASE_URL_ENV) {
                Some(requested) => origin_binding::configured_base_url(&requested)
                    .map_err(|reason| format!("{BASE_URL_ENV} {reason}."))?,
                None => None,
            };
            let chosen = requested.or_else(|| {
                bindings
                    .bound_for_site(&credential, build.site)
                    .map(str::to_string)
            });
            match chosen {
                Some(base_url) => base_url,
                None if build.is_site() => {
                    return Err(format!(
                        "The workspace key from {} has no recorded server in {} and \
                     {BASE_URL_ENV} is not set. This build is for {}, so it will not \
                     send the key to Agent Relay's public gateways; record the key's \
                     server with the agent-relay CLI or set {BASE_URL_ENV}.",
                        selection.source.describe(),
                        bindings_path.display(),
                        build.site
                    ))
                }
                // A node credential from a project pin is never sent to a
                // guessed origin: its pin's route, `RELAY_BASE_URL` or a
                // binding recorded for it names the Relaycast origin.
                None if kind == KeyKind::NodeScoped => {
                    return Err(format!(
                        "The node credential ({NODE_KEY_PREFIX}…) from {} names no Relaycast \
                         origin: its pin has no relaycastBaseUrl and relaycastRoute, {} \
                         records none for it and {BASE_URL_ENV} is not set. Record the \
                         node's Relaycast origin in the pin or set {BASE_URL_ENV}.",
                        selection.source.describe(),
                        bindings_path.display(),
                    ))
                }
                None => DEFAULT_BASE_URL.to_string(),
            }
        }
    };
    Ok(Workspace {
        key: Secret::new(credential),
        base_url,
        // The pin's `workspaceId` is the Cloud's name for the workspace, not
        // necessarily Relaycast's; verification records Relaycast's own.
        workspace_id: None,
        source: selection.source,
        control_url,
        gate_url: None,
    })
}

/// The Control origin a node-scoped key's workspace calls go to. A
/// node-scoped key is accepted only from the active `workspaces.json` entry
/// or the project pin, and only with a Control origin beside it: an
/// environment variable cannot carry one, so a `sh_wk_…` key there is
/// refused, naming the variable.
fn node_key_control_url(selection: &Selection) -> Result<String, String> {
    if let WorkspaceSource::CliEnv(name) = &selection.source {
        return Err(format!(
            "${name} holds a node credential ({NODE_KEY_PREFIX}…), which is accepted only \
             from the active entry of {WORKSPACE_STORE_FILE} or the project's \
             {PROJECT_WORKSPACE_KEY_FILE}, beside its control_url. Unset ${name}."
        ));
    }
    let (field, recorded) = match &selection.source {
        WorkspaceSource::CliProject(_) => ("controlUrl", selection.control_url.as_deref()),
        _ => ("control_url", selection.control_url.as_deref()),
    };
    let Some(recorded) = recorded else {
        return Err(format!(
            "The node credential ({NODE_KEY_PREFIX}…) from {} has no {field}: a node \
             credential is used only through the Control origin that minted it.",
            selection.source.describe()
        ));
    };
    validated_base_url(recorded).ok_or_else(|| {
        format!(
            "The node credential's {field} in {} is not a bare https origin.",
            selection.source.describe()
        )
    })
}

fn expected_route_origins(project: &ProjectSession, route: Route) -> &'static [&'static str] {
    match route {
        Route::Canonical
            if project.relaycast_cloud_api_url.as_deref() == Some(DEV_CLOUD_API_URL) =>
        {
            &[DEV_RELAYCAST_ORIGIN]
        }
        Route::Canonical => &[CANONICAL_RELAYCAST_ORIGIN, ARMADILLO_ORIGIN],
        Route::Agent37Isolated => &[AGENT37_RELAYCAST_ORIGIN],
    }
}

fn untrusted_route_message(build: Build<'_>) -> String {
    if !build.is_site() {
        return "The persisted Relaycast workspace route is not trusted.".to_string();
    }
    let own = match build.site_relaycast {
        Some(origin) => format!("only its own Relaycast origin {origin} counts"),
        None => {
            "only its own Relaycast origin counts, and its sign-in has named none".to_string()
        }
    };
    format!(
        "The persisted Relaycast workspace route is not trusted: this build is for {}, \
         and {own}.",
        build.site
    )
}

fn is_bare_trusted_origin(parsed: &url::Url, expected: &[&str]) -> bool {
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && (parsed.path().is_empty() || parsed.path() == "/")
        && expected.contains(&parsed.origin().ascii_serialization().as_str())
}

/// `validatePersistedRelaycastBaseUrl`: no route is `None`; a route must be
/// complete and name the gateway its kind belongs to, bare https. In a site
/// build the hosted gateways never count: every kind must name the site's
/// own Relaycast origin, as a bare origin by the rules its sign-in used
/// ([`validated_base_url`]), so a loopback origin with a port counts there.
fn persisted_route_origin(
    project: Option<&ProjectSession>,
    build: Build<'_>,
) -> Result<Option<String>, String> {
    let Some(project) = project else {
        return Ok(None);
    };
    if project.relaycast_base_url.is_none()
        && project.route.is_none()
        && project.relaycast_api_key.is_none()
    {
        return Ok(None);
    }
    let (Some(base_url), Some(route)) = (&project.relaycast_base_url, project.route) else {
        return Err("The persisted Relaycast workspace route is incomplete.".into());
    };
    let expected = expected_route_origins(project, route);
    let parsed = url::Url::parse(base_url)
        .map_err(|_| "The persisted Relaycast workspace route is invalid.".to_string())?;
    let origin = if build.is_site() {
        // The site's origin came through `validated_base_url` at sign-in;
        // normalize both sides the same way so the comparison is like for
        // like (lowercase, default port dropped, loopback http and ports
        // allowed only where the sign-in allowed them).
        let origin = validated_base_url(base_url).ok_or_else(|| untrusted_route_message(build))?;
        let own = build.site_relaycast.and_then(validated_base_url);
        if own.as_deref() != Some(origin.as_str()) {
            return Err(untrusted_route_message(build));
        }
        origin
    } else {
        if !is_bare_trusted_origin(&parsed, expected) {
            return Err(untrusted_route_message(build));
        }
        parsed.origin().ascii_serialization()
    };
    if route == Route::Agent37Isolated && project.relaycast_api_key.is_none() {
        return Err(
            "The persisted isolated Relaycast credential is unavailable or mismatched.".into(),
        );
    }
    Ok(Some(origin))
}

/// `acceptDerivedDestination`, without the write: a bound credential may go
/// only to its own server.
fn accept_derived_destination(
    bindings: &OriginBindings,
    credential: &str,
    destination: &str,
    build: Build<'_>,
) -> Result<(), String> {
    let Some(bound) = bindings.bound_for_site(credential, build.site) else {
        return Ok(());
    };
    let bound_origin = origin_binding::origin_of(bound).unwrap_or_else(|| bound.to_string());
    let destination = origin_binding::origin_of(destination).unwrap_or_default();
    if bound_origin == destination {
        return Ok(());
    }
    Err(format!(
        "This Relaycast credential belongs to {bound_origin}, so it will not be sent to {destination}."
    ))
}

#[cfg(test)]
mod tests;
