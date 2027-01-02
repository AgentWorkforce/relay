//! A session's surfaces in its own harness: the per-harness half of
//! `sessions.surfaces` (`SurfaceFacet`).
//!
//! A facet answers from what discovery already knows and the harness's own
//! records, with plain data only: a deep link into its desktop app, the
//! command that resumes the session in a terminal, a web page for a cloud
//! session, or why none of those can work. It never touches the OS: focusing
//! windows, choosing a terminal and starting the command belong to the
//! native apps (relay-app), which recheck the session before acting.
//!
//! Each harness's facet sits in its own module here (`surface::codex`), built
//! on the computer's `HarnessContext` like its adapter, and its `BUILTINS`
//! line names it (`Registration::surface`); a catalog that keeps nothing to
//! resume names a static `NoResume`. Adding a harness stays its modules plus
//! that one line. Nothing shared names a harness.

pub mod claude;
pub mod codex;
pub mod devin;
pub mod grok;
pub mod opencode;

use super::{Descriptor, HarnessContext, Installed};
use crate::relay::contract::agents::{
    SessionFocus, SessionHolder, SessionNavigation, SessionNavigationAction, SessionResumeCommand,
    SessionSurface, SessionSurfaceKind, SessionSurfaceReason, SessionSurfaces,
};
use crate::relay::store::{SessionKind, Target};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What the core knows of the session it is asked about.
#[derive(Clone, Copy, Debug)]
pub struct SurfaceSession<'a> {
    pub target: &'a Target,
    /// Its working directory, from discovery or its registration.
    pub directory: Option<&'a str>,
    /// Discovery found it running on this computer now.
    pub running: bool,
    /// Discovery lists it now, running or not.
    pub discovered: bool,
    /// What holds its transcript, where its harness says.
    pub holder: Option<SessionHolder>,
    /// The app hosting it when that is not the harness's own
    /// (`DiscoveredSession::host`), such as a cloud host.
    pub host: Option<&'a str>,
}

/// Why a surface of a session cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: SessionSurfaceReason,
    pub detail: Option<String>,
}

impl Refusal {
    pub fn new(reason: SessionSurfaceReason, detail: impl Into<String>) -> Refusal {
        Refusal {
            reason,
            detail: Some(detail.into()),
        }
    }
}

/// One surface of a session, as a harness has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route<T> {
    Available(T),
    Unavailable(Refusal),
}

impl<T> Route<T> {
    pub fn refused(reason: SessionSurfaceReason, detail: impl Into<String>) -> Route<T> {
        Route::Unavailable(Refusal::new(reason, detail))
    }
}

/// The command that resumes a session in a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeCommand {
    /// The executable, then its arguments.
    pub argv: Vec<String>,
    /// The folder to run it in, when the harness needs one.
    pub directory: Option<PathBuf>,
    /// Only the harness's home variables.
    pub env: BTreeMap<String, String>,
}

/// Where a harness can surface one session. `None` for a surface it does not have
/// at all; `Route::Unavailable` for one it has that cannot work now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfacePlan {
    /// A deep link into the harness's desktop app.
    pub app: Option<Route<String>>,
    /// Resuming it in a terminal.
    pub terminal: Option<Route<ResumeCommand>>,
    /// Its page on the web, for a cloud session.
    pub web: Option<Route<String>>,
}

impl SurfacePlan {
    /// The same refusal for every surface: a session nothing can bring back.
    pub fn refused(reason: SessionSurfaceReason, detail: impl Into<String>) -> SurfacePlan {
        SurfacePlan {
            terminal: Some(Route::refused(reason, detail)),
            ..SurfacePlan::default()
        }
    }
}

/// The surfaces of one harness's sessions. Reads its own records; never acts.
/// Methods may block briefly (a file or SQLite read).
pub trait SurfaceFacet: Send + Sync {
    /// Whether `target` is one of this harness's sessions.
    fn handles(&self, target: &Target) -> bool;
    /// Where `session` can be reached.
    fn plan(&self, session: &SurfaceSession<'_>) -> SurfacePlan;
    /// Whether `id` names the session discovery lists as `target` (hosted
    /// by `host`): a harness that calls one session by two ids says so.
    fn names(&self, target: &Target, _host: Option<&str>, id: &str) -> bool {
        target.id == id
    }
}

/// How a `BUILTINS` line names its surface facet (`Registration::surface`).
pub enum Surfaces {
    /// One that reads nothing of the computer.
    Static(&'static dyn SurfaceFacet),
    /// One built on the computer's context, reading the harness's records.
    Built(fn(&HarnessContext) -> std::sync::Arc<dyn SurfaceFacet>),
}

impl Surfaces {
    pub(super) fn facet(&self, cx: &HarnessContext) -> std::sync::Arc<dyn SurfaceFacet> {
        match self {
            Surfaces::Static(facet) => std::sync::Arc::new(Shared(*facet)),
            Surfaces::Built(build) => build(cx),
        }
    }
}

/// Every harness's facet, built once for one request (`surface_facets`).
pub struct Facets(Vec<std::sync::Arc<dyn SurfaceFacet>>);

impl Facets {
    pub(super) fn new(facets: Vec<std::sync::Arc<dyn SurfaceFacet>>) -> Facets {
        Facets(facets)
    }

    /// Whether `id` names the discovered session `target` (hosted by
    /// `host`), as the facet that handles it says.
    pub fn names(&self, target: &Target, host: Option<&str>, id: &str) -> bool {
        self.0
            .iter()
            .any(|facet| facet.handles(target) && facet.names(target, host, id))
    }
}

/// A static facet behind the same handle as a built one.
struct Shared(&'static dyn SurfaceFacet);

impl SurfaceFacet for Shared {
    fn handles(&self, target: &Target) -> bool {
        self.0.handles(target)
    }

    fn plan(&self, session: &SurfaceSession<'_>) -> SurfacePlan {
        self.0.plan(session)
    }

    fn names(&self, target: &Target, host: Option<&str>, id: &str) -> bool {
        self.0.names(target, host, id)
    }
}

/// A catalog whose sessions nothing can bring back (`no_resume`): Relay
/// reaches them, but the harness keeps no resumable thread.
pub struct NoResume {
    pub kinds: &'static [SessionKind],
    pub detail: &'static str,
}

impl SurfaceFacet for NoResume {
    fn handles(&self, target: &Target) -> bool {
        self.kinds.contains(&target.kind)
    }

    fn plan(&self, _session: &SurfaceSession<'_>) -> SurfacePlan {
        SurfacePlan::refused(SessionSurfaceReason::NoResume, self.detail)
    }
}

/// A harness's answer for one session, with what the registry knows of it.
pub struct Answer {
    /// The harness's descriptor; `None` for a catalog without an adapter.
    pub descriptor: Option<&'static Descriptor>,
    /// Whether it is installed here; `None` when it has no adapter.
    pub installed: Option<Installed>,
    pub plan: SurfacePlan,
}

/// What `sessions.navigation` would do for the session right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Focus {
    /// Not running here: nothing to bring forward.
    NotRunning,
    /// Running, with a verified focus route: its process, and its link for an
    /// app.
    Available {
        url: Option<String>,
        process: Option<SessionFocus>,
    },
    /// Running, but no verified route to its window.
    Unavailable,
}

pub const FOCUS_LABEL: &str = "Go to session";
pub const TERMINAL_LABEL: &str = "Resume in the terminal";
pub const WEB_LABEL: &str = "Resume on the web";

/// `Resume in Codex`: the app option's label, from the harness's descriptor.
pub fn app_label(descriptor: &Descriptor) -> String {
    format!("Resume in {}", descriptor.label)
}

/// The surfaces of a session on this computer, from its harness's answer
/// (`None` when no harness claims it) and its focus plan. Pure.
pub fn surfaces(
    session: &SurfaceSession<'_>,
    answer: Option<Answer>,
    focus: Focus,
) -> SessionSurfaces {
    let mut surfaces = Vec::new();
    match focus {
        Focus::NotRunning => {}
        Focus::Available { url, process } => surfaces.push(SessionSurface {
            url,
            focus: process,
            ..option(SessionSurfaceKind::Focus, FOCUS_LABEL)
        }),
        Focus::Unavailable => surfaces.push(no_focus()),
    }
    let Some(answer) = answer else {
        surfaces.push(refuse(
            option(SessionSurfaceKind::Terminal, TERMINAL_LABEL),
            &Refusal::new(
                SessionSurfaceReason::Unknown,
                "Agent Relay does not know how to reopen this session.",
            ),
        ));
        return result(session, surfaces);
    };
    // Only a harness that is not installed at all refuses a resume:
    // `Installed::Unusable` says why it cannot be spawned headless (a
    // daemon, a platform route), which a person's own terminal does not need.
    let not_installed =
        answer
            .descriptor
            .zip(answer.installed.as_ref())
            .and_then(|(descriptor, installed)| {
                (*installed == Installed::No).then(|| {
                    Refusal::new(
                        SessionSurfaceReason::NotInstalled,
                        format!("{} is not installed on this computer.", descriptor.label),
                    )
                })
            });
    if let (Some(route), Some(descriptor)) = (answer.plan.app, answer.descriptor) {
        let base = option(SessionSurfaceKind::App, &app_label(descriptor));
        surfaces.push(match route {
            Route::Available(url) => SessionSurface {
                url: Some(url),
                ..base
            },
            Route::Unavailable(refusal) => refuse(base, &refusal),
        });
    }
    if let Some(route) = answer.plan.terminal {
        let base = option(SessionSurfaceKind::Terminal, TERMINAL_LABEL);
        // A command is offered only with its executable's absolute path: a
        // bare name would depend on whatever `PATH` the app's terminal has.
        let route = match route {
            Route::Available(command)
                if !command
                    .argv
                    .first()
                    .is_some_and(|exe| Path::new(exe).is_absolute()) =>
            {
                let name = answer.descriptor.map_or("this harness", |d| d.label);
                Route::refused(
                    SessionSurfaceReason::NotInstalled,
                    format!("Agent Relay could not find {name}'s command on this computer."),
                )
            }
            route => route,
        };
        surfaces.push(match (route, &not_installed) {
            (Route::Available(_), Some(refusal)) => refuse(base, refusal),
            (Route::Available(command), None) => SessionSurface {
                command: Some(SessionResumeCommand {
                    argv: command.argv,
                    directory: command
                        .directory
                        .and_then(|d| d.into_os_string().into_string().ok()),
                    env: command.env,
                }),
                ..base
            },
            (Route::Unavailable(refusal), _) => refuse(base, &refusal),
        });
    }
    if let Some(route) = answer.plan.web {
        let base = option(SessionSurfaceKind::Web, WEB_LABEL);
        surfaces.push(match route {
            Route::Available(url) => SessionSurface {
                url: Some(url),
                ..base
            },
            Route::Unavailable(refusal) => refuse(base, &refusal),
        });
    }
    if surfaces.is_empty() {
        surfaces.push(refuse(
            option(SessionSurfaceKind::Terminal, TERMINAL_LABEL),
            &Refusal::new(
                SessionSurfaceReason::Unknown,
                "Agent Relay does not know how to reopen this session.",
            ),
        ));
    }
    result(session, surfaces)
}

/// A running session whose window cannot be brought forward.
fn no_focus() -> SessionSurface {
    refuse(
        option(SessionSurfaceKind::Focus, FOCUS_LABEL),
        &Refusal::new(
            SessionSurfaceReason::Unknown,
            "Agent Relay found no verified way to bring this session's window forward.",
        ),
    )
}

/// The focus surface a `sessions.navigation` answer amounts to
/// (`relay::observe`, for cores that say no more).
pub fn focus_surface(plan: SessionNavigation) -> SessionSurface {
    if plan.action == SessionNavigationAction::Unavailable {
        return no_focus();
    }
    SessionSurface {
        focus: plan.process(),
        url: plan.url,
        ..option(SessionSurfaceKind::Focus, FOCUS_LABEL)
    }
}

/// `surfaces` while discovery's first pass is still running and has not
/// found the session: it may yet turn out to be running here, so nothing
/// that would start it again is offered.
pub fn pending(out: SessionSurfaces) -> SessionSurfaces {
    withhold(
        out,
        &Refusal::new(
            SessionSurfaceReason::Unknown,
            "Agent Relay is still checking whether this session runs. Try again in a moment.",
        ),
    )
}

/// `surfaces` with every available app and terminal surface refused as
/// `refusal`, for a session something else may be running, and `running`
/// unknown. Focus and web surfaces are kept.
pub fn withhold(mut out: SessionSurfaces, refusal: &Refusal) -> SessionSurfaces {
    for surface in &mut out.surfaces {
        let resumes = matches!(
            surface.kind,
            SessionSurfaceKind::App | SessionSurfaceKind::Terminal
        );
        if resumes && surface.available {
            *surface = refuse(option(surface.kind, &surface.label), refusal);
        }
    }
    out.running = None;
    out
}

/// The surfaces of a session this computer does not hold: a cloud
/// session or one on another computer, refused with `reason`.
pub fn elsewhere(
    reason: SessionSurfaceReason,
    detail: String,
    web: Option<String>,
) -> SessionSurfaces {
    let mut surfaces = vec![refuse(
        option(SessionSurfaceKind::Terminal, TERMINAL_LABEL),
        &Refusal {
            reason,
            detail: Some(detail),
        },
    )];
    if let Some(url) = web {
        surfaces.push(SessionSurface {
            url: Some(url),
            ..option(SessionSurfaceKind::Web, WEB_LABEL)
        });
    }
    SessionSurfaces {
        surfaces,
        running: None,
        holder: None,
    }
}

/// Nothing is known of the session: refuse rather than guess.
pub fn unknown(detail: &str) -> SessionSurfaces {
    SessionSurfaces {
        surfaces: vec![refuse(
            option(SessionSurfaceKind::Terminal, TERMINAL_LABEL),
            &Refusal::new(SessionSurfaceReason::Unknown, detail),
        )],
        running: None,
        holder: None,
    }
}

fn result(session: &SurfaceSession<'_>, surfaces: Vec<SessionSurface>) -> SessionSurfaces {
    // A session its harness places elsewhere (Claude web, Devin Cloud) is
    // not this computer's to call running or stopped.
    let remote = surfaces
        .iter()
        .any(|surface| surface.reason == Some(SessionSurfaceReason::Remote));
    let mut surfaces = surfaces;
    if remote {
        // Nor is there a window of it here to bring forward.
        surfaces.retain(|surface| surface.kind != SessionSurfaceKind::Focus);
    }
    // A facet that finds a process holding the session refuses it as
    // `in_use`, though discovery may not have called it running.
    let held = surfaces
        .iter()
        .any(|surface| surface.reason == Some(SessionSurfaceReason::InUse));
    SessionSurfaces {
        surfaces,
        running: (!remote).then_some(session.running || held),
        holder: session.holder.filter(|_| !remote),
    }
}

fn option(kind: SessionSurfaceKind, label: &str) -> SessionSurface {
    SessionSurface {
        kind,
        label: label.to_string(),
        available: true,
        reason: None,
        detail: None,
        url: None,
        command: None,
        focus: None,
    }
}

fn refuse(base: SessionSurface, refusal: &Refusal) -> SessionSurface {
    SessionSurface {
        available: false,
        reason: Some(refusal.reason),
        detail: refusal.detail.clone(),
        ..base
    }
}

/// RFC 3986 unreserved bytes pass; everything else is `%XX`. Ids are
/// validated first; this keeps a link well-formed regardless.
pub(crate) fn encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The executable to name first in a resume command.
pub(crate) fn executable_argv(executable: Option<&std::path::Path>, name: &str) -> String {
    executable
        .and_then(|path| path.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| name.to_string())
}

/// The refusal for a session that runs here now: a second client would
/// compete with the one holding it.
pub(crate) fn in_use<T>(label: &str) -> Route<T> {
    Route::refused(
        SessionSurfaceReason::InUse,
        format!("This session is open in {label} on this computer now. Go to it instead."),
    )
}

#[cfg(test)]
// Fixtures use Unix absolute paths.
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::relay::harness::{codex, grok};

    fn session(target: &Target, running: bool) -> SurfaceSession<'_> {
        SurfaceSession {
            target,
            directory: Some("/work"),
            running,
            discovered: false,
            holder: None,
            host: None,
        }
    }

    fn command() -> ResumeCommand {
        ResumeCommand {
            argv: vec!["/bin/codex".into(), "resume".into(), "t".into()],
            directory: Some(PathBuf::from("/work")),
            env: BTreeMap::from([("CODEX_HOME".into(), "/h".into())]),
        }
    }

    #[test]
    fn link_components_are_percent_encoded() {
        assert_eq!(encode_component("abc-_.~09"), "abc-_.~09");
        assert_eq!(
            encode_component("a b/c?d&e#é"),
            "a%20b%2Fc%3Fd%26e%23%C3%A9"
        );
    }

    #[test]
    fn pending_refuses_available_app_and_terminal_surfaces() {
        let out = pending(SessionSurfaces {
            surfaces: vec![
                SessionSurface {
                    kind: SessionSurfaceKind::App,
                    label: "Resume in Codex".into(),
                    available: true,
                    reason: None,
                    detail: None,
                    url: Some("codex://threads/x".into()),
                    command: None,
                    focus: None,
                },
                SessionSurface {
                    kind: SessionSurfaceKind::Terminal,
                    label: TERMINAL_LABEL.into(),
                    available: true,
                    reason: None,
                    detail: None,
                    url: None,
                    command: Some(SessionResumeCommand {
                        argv: vec!["/bin/codex".into(), "resume".into(), "x".into()],
                        directory: None,
                        env: Default::default(),
                    }),
                    focus: None,
                },
            ],
            running: Some(false),
            holder: None,
        });
        for surface in &out.surfaces {
            assert!(!surface.available);
            assert_eq!(surface.reason, Some(SessionSurfaceReason::Unknown));
            assert!(surface.url.is_none() && surface.command.is_none());
        }
        assert_eq!(out.running, None);
    }

    #[test]
    fn a_session_its_facet_finds_in_use_is_running() {
        let target = Target::new(SessionKind::Codex, "t");
        let answer = Answer {
            descriptor: Some(&codex::DESCRIPTOR),
            installed: Some(Installed::Yes),
            plan: SurfacePlan {
                app: Some(in_use("Codex")),
                terminal: Some(in_use("Codex")),
                web: None,
            },
        };
        let out = surfaces(&session(&target, false), Some(answer), Focus::NotRunning);
        assert_eq!(out.running, Some(true));
        assert!(out.surfaces.iter().all(|s| !s.available));
    }

    #[test]
    fn labels_come_from_the_descriptor_and_the_command_is_plain_data() {
        let target = Target::new(SessionKind::Codex, "t");
        let answer = Answer {
            descriptor: Some(&codex::DESCRIPTOR),
            installed: Some(Installed::Yes),
            plan: SurfacePlan {
                app: Some(Route::Available("codex://threads/t".into())),
                terminal: Some(Route::Available(command())),
                web: None,
            },
        };
        let out = surfaces(&session(&target, false), Some(answer), Focus::NotRunning);
        assert_eq!(out.running, Some(false));
        assert_eq!(
            serde_json::to_value(&out.surfaces).unwrap(),
            serde_json::json!([
                {"kind": "app", "label": "Resume in Codex", "available": true,
                 "url": "codex://threads/t"},
                {"kind": "terminal", "label": "Resume in the terminal", "available": true,
                 "command": {"argv": ["/bin/codex", "resume", "t"], "directory": "/work",
                             "env": {"CODEX_HOME": "/h"}}},
            ])
        );
    }

    fn out_plan() -> SurfacePlan {
        SurfacePlan {
            app: Some(Route::Available("codex://threads/t".into())),
            terminal: Some(Route::Available(command())),
            web: None,
        }
    }

    #[test]
    fn a_harness_not_installed_refuses_its_terminal_but_keeps_its_app_link() {
        let target = Target::new(SessionKind::Codex, "t");
        let answer = Answer {
            descriptor: Some(&codex::DESCRIPTOR),
            installed: Some(Installed::No),
            plan: SurfacePlan {
                app: Some(Route::Available("codex://threads/t".into())),
                terminal: Some(Route::Available(command())),
                web: None,
            },
        };
        let unusable = Answer {
            installed: Some(Installed::Unusable("No daemon for spawning.".into())),
            plan: answer.plan.clone(),
            ..answer
        };
        let out = surfaces(&session(&target, false), Some(unusable), Focus::NotRunning);
        assert!(
            out.surfaces[1].available,
            "spawn limits do not refuse a resume"
        );
        let answer = Answer {
            descriptor: Some(&codex::DESCRIPTOR),
            installed: Some(Installed::No),
            plan: out_plan(),
        };
        let out = surfaces(&session(&target, false), Some(answer), Focus::NotRunning);
        assert!(out.surfaces[0].available);
        assert!(!out.surfaces[1].available);
        assert_eq!(
            out.surfaces[1].reason,
            Some(SessionSurfaceReason::NotInstalled)
        );
        assert_eq!(out.surfaces[1].command, None);
        assert_eq!(
            out.surfaces[1].detail.as_deref(),
            Some("Codex is not installed on this computer.")
        );
    }

    #[test]
    fn a_running_session_offers_focus_first() {
        let target = Target::new(SessionKind::Grok, "t");
        let answer = Answer {
            descriptor: Some(&grok::DESCRIPTOR),
            installed: Some(Installed::Yes),
            plan: SurfacePlan {
                terminal: Some(in_use("Grok")),
                ..SurfacePlan::default()
            },
        };
        let out = surfaces(
            &session(&target, true),
            Some(answer),
            Focus::Available {
                url: None,
                process: Some(SessionFocus {
                    runtime: Some("grok".into()),
                    pid: 501,
                    process_start: 42,
                    tty: Some("/dev/ttys007".into()),
                }),
            },
        );
        assert_eq!(out.surfaces[0].kind, SessionSurfaceKind::Focus);
        assert!(out.surfaces[0].available);
        assert_eq!(
            serde_json::to_value(&out.surfaces[0].focus).unwrap(),
            serde_json::json!({"runtime": "grok", "pid": 501, "process_start": 42,
                               "tty": "/dev/ttys007"})
        );
        assert_eq!(out.surfaces[1].reason, Some(SessionSurfaceReason::InUse));
        let blind = surfaces(&session(&target, true), None, Focus::Unavailable);
        assert_eq!(
            blind.surfaces[0].reason,
            Some(SessionSurfaceReason::Unknown)
        );
        assert_eq!(
            blind.surfaces[1].reason,
            Some(SessionSurfaceReason::Unknown)
        );
    }

    #[test]
    fn no_resume_catalogs_refuse_every_session_of_their_kinds() {
        let facet = NoResume {
            kinds: &[SessionKind::Hermes],
            detail: "Nothing to resume.",
        };
        let hermes = Target::new(SessionKind::Hermes, "default");
        assert!(facet.handles(&hermes));
        assert!(!facet.handles(&Target::new(SessionKind::Codex, "t")));
        let out = surfaces(
            &session(&hermes, false),
            Some(Answer {
                descriptor: None,
                installed: None,
                plan: facet.plan(&session(&hermes, false)),
            }),
            Focus::NotRunning,
        );
        assert_eq!(out.surfaces.len(), 1);
        assert_eq!(out.surfaces[0].reason, Some(SessionSurfaceReason::NoResume));
    }

    #[test]
    fn elsewhere_offers_the_web_page_when_there_is_one() {
        let out = elsewhere(
            SessionSurfaceReason::Remote,
            "In the cloud.".into(),
            Some("https://claude.ai/code/session_1".into()),
        );
        assert_eq!(out.running, None);
        assert_eq!(out.surfaces[0].reason, Some(SessionSurfaceReason::Remote));
        assert_eq!(out.surfaces[1].kind, SessionSurfaceKind::Web);
        assert!(out.surfaces[1].available);
    }

    #[test]
    fn a_session_its_harness_places_elsewhere_is_not_called_running_here() {
        let target = Target::new(SessionKind::ClaudeCloud, "session_01AbCdEfGhIjKlMn");
        let remote = Refusal::new(SessionSurfaceReason::Remote, "Runs on claude.ai.");
        let answer = Answer {
            descriptor: None,
            installed: None,
            plan: SurfacePlan {
                app: Some(Route::Unavailable(remote.clone())),
                terminal: Some(Route::Unavailable(remote)),
                web: Some(Route::Available("https://claude.ai/code/x".into())),
            },
        };
        let out = surfaces(&session(&target, true), Some(answer), Focus::Unavailable);
        assert!(out
            .surfaces
            .iter()
            .all(|s| s.kind != SessionSurfaceKind::Focus));
        assert_eq!(out.running, None);
        assert_eq!(out.holder, None);
        assert!(out
            .surfaces
            .iter()
            .any(|s| s.kind == SessionSurfaceKind::Web && s.available));
        let local = surfaces(&session(&target, true), None, Focus::NotRunning);
        assert_eq!(local.running, Some(true));
    }

    #[test]
    fn a_command_without_an_absolute_executable_is_not_offered() {
        let target = Target::new(SessionKind::Codex, "t");
        let mut bare = command();
        bare.argv[0] = "codex".into();
        let answer = Answer {
            descriptor: Some(&crate::relay::harness::codex::DESCRIPTOR),
            installed: Some(Installed::Unusable("headless".into())),
            plan: SurfacePlan {
                terminal: Some(Route::Available(bare)),
                ..SurfacePlan::default()
            },
        };
        let out = surfaces(&session(&target, false), Some(answer), Focus::NotRunning);
        assert!(!out.surfaces[0].available);
        assert_eq!(
            out.surfaces[0].reason,
            Some(SessionSurfaceReason::NotInstalled)
        );
        assert_eq!(out.surfaces[0].command, None);
    }
}
