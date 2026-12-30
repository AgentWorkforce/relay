//! Opening a session in its own harness: the per-harness half of
//! `sessions.open_options` (`OpenFacet`).
//!
//! A facet answers from what discovery already knows and the harness's own
//! records, with plain data only: a deep link into its desktop app, the
//! command that resumes the session in a terminal, a web page for a cloud
//! session, or why none of those can work. It never touches the OS: focusing
//! windows, choosing a terminal and starting the command belong to the
//! native apps (relay-app), which recheck the session before acting.
//!
//! Each harness's facet sits in its own module here (`open::codex`), built
//! on the computer's `HarnessContext` like its adapter, and its `BUILTINS`
//! line names it (`Registration::opens`); a catalog that keeps nothing to
//! resume names a static `NoResume`. Adding a harness stays its modules plus
//! that one line. Nothing shared names a harness.

pub mod claude;
pub mod codex;
pub mod devin;
pub mod grok;
pub mod opencode;

use super::{Descriptor, HarnessContext, Installed};
use crate::relay::contract::agents::{
    SessionHolder, SessionOpenKind, SessionOpenOption, SessionOpenOptions, SessionOpenReason,
    SessionResumeCommand,
};
use crate::relay::store::{SessionKind, Target};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// What the core knows of the session it is asked about.
#[derive(Clone, Copy, Debug)]
pub struct OpenSession<'a> {
    pub target: &'a Target,
    /// Its working directory, from discovery or its registration.
    pub directory: Option<&'a str>,
    /// Discovery found it running on this computer now.
    pub running: bool,
    /// What holds its transcript, where its harness says.
    pub holder: Option<SessionHolder>,
    /// The app hosting it when that is not the harness's own
    /// (`DiscoveredSession::host`), such as a cloud host.
    pub host: Option<&'a str>,
}

/// Why a way of opening a session cannot work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: SessionOpenReason,
    pub detail: Option<String>,
}

impl Refusal {
    pub fn new(reason: SessionOpenReason, detail: impl Into<String>) -> Refusal {
        Refusal {
            reason,
            detail: Some(detail.into()),
        }
    }
}

/// One way of opening a session, as a harness has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route<T> {
    Available(T),
    Unavailable(Refusal),
}

impl<T> Route<T> {
    pub fn refused(reason: SessionOpenReason, detail: impl Into<String>) -> Route<T> {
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

/// How a harness can open one session. `None` for a way it does not have
/// at all; `Route::Unavailable` for one it has that cannot work now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenPlan {
    /// A deep link into the harness's desktop app.
    pub app: Option<Route<String>>,
    /// Resuming it in a terminal.
    pub terminal: Option<Route<ResumeCommand>>,
    /// Its page on the web, for a cloud session.
    pub web: Option<Route<String>>,
}

impl OpenPlan {
    /// The same refusal for every way: a session nothing can open.
    pub fn refused(reason: SessionOpenReason, detail: impl Into<String>) -> OpenPlan {
        OpenPlan {
            terminal: Some(Route::refused(reason, detail)),
            ..OpenPlan::default()
        }
    }
}

/// Opening sessions of one harness. Reads its own records; never acts.
/// Methods may block briefly (a file or SQLite read).
pub trait OpenFacet: Send + Sync {
    /// Whether `target` is one of this harness's sessions.
    fn handles(&self, target: &Target) -> bool;
    /// How `session` can be opened.
    fn plan(&self, session: &OpenSession<'_>) -> OpenPlan;
}

/// How a `BUILTINS` line names its open facet (`Registration::opens`).
pub enum Opens {
    /// One that reads nothing of the computer.
    Static(&'static dyn OpenFacet),
    /// One built on the computer's context, reading the harness's records.
    Built(fn(&HarnessContext) -> std::sync::Arc<dyn OpenFacet>),
}

impl Opens {
    pub(super) fn facet(&self, cx: &HarnessContext) -> std::sync::Arc<dyn OpenFacet> {
        match self {
            Opens::Static(facet) => std::sync::Arc::new(Shared(*facet)),
            Opens::Built(build) => build(cx),
        }
    }
}

/// A static facet behind the same handle as a built one.
struct Shared(&'static dyn OpenFacet);

impl OpenFacet for Shared {
    fn handles(&self, target: &Target) -> bool {
        self.0.handles(target)
    }

    fn plan(&self, session: &OpenSession<'_>) -> OpenPlan {
        self.0.plan(session)
    }
}

/// A catalog whose sessions nothing can bring back (`no_resume`): Relay
/// reaches them, but the harness keeps no resumable thread.
pub struct NoResume {
    pub kinds: &'static [SessionKind],
    pub detail: &'static str,
}

impl OpenFacet for NoResume {
    fn handles(&self, target: &Target) -> bool {
        self.kinds.contains(&target.kind)
    }

    fn plan(&self, _session: &OpenSession<'_>) -> OpenPlan {
        OpenPlan::refused(SessionOpenReason::NoResume, self.detail)
    }
}

/// A harness's answer for one session, with what the registry knows of it.
pub struct Answer {
    /// The harness's descriptor; `None` for a catalog without an adapter.
    pub descriptor: Option<&'static Descriptor>,
    /// Whether it is installed here; `None` when it has no adapter.
    pub installed: Option<Installed>,
    pub plan: OpenPlan,
}

/// What `sessions.navigation` would do for the session right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Focus {
    /// Not running here: nothing to bring forward.
    NotRunning,
    /// Running, with a verified focus route (and its link, for an app).
    Available { url: Option<String> },
    /// Running, but no verified route to its window.
    Unavailable,
}

pub const FOCUS_LABEL: &str = "Go to session";
pub const TERMINAL_LABEL: &str = "Open in the terminal";
pub const WEB_LABEL: &str = "Open on the web";

/// `Open in Codex`: the app option's label, from the harness's descriptor.
pub fn app_label(descriptor: &Descriptor) -> String {
    format!("Open in {}", descriptor.label)
}

/// The options for a session on this computer, from its harness's answer
/// (`None` when no harness claims it) and its focus plan. Pure.
pub fn options(
    session: &OpenSession<'_>,
    answer: Option<Answer>,
    focus: Focus,
) -> SessionOpenOptions {
    let mut options = Vec::new();
    match focus {
        Focus::NotRunning => {}
        Focus::Available { url } => options.push(SessionOpenOption {
            url,
            ..option(SessionOpenKind::Focus, FOCUS_LABEL)
        }),
        Focus::Unavailable => options.push(refuse(
            option(SessionOpenKind::Focus, FOCUS_LABEL),
            &Refusal::new(
                SessionOpenReason::Unknown,
                "Agent Relay found no verified way to bring this session's window forward.",
            ),
        )),
    }
    let Some(answer) = answer else {
        options.push(refuse(
            option(SessionOpenKind::Terminal, TERMINAL_LABEL),
            &Refusal::new(
                SessionOpenReason::Unknown,
                "Agent Relay does not know how to reopen this session.",
            ),
        ));
        return result(session, options);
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
                        SessionOpenReason::NotInstalled,
                        format!("{} is not installed on this computer.", descriptor.label),
                    )
                })
            });
    if let (Some(route), Some(descriptor)) = (answer.plan.app, answer.descriptor) {
        let base = option(SessionOpenKind::App, &app_label(descriptor));
        options.push(match route {
            Route::Available(url) => SessionOpenOption {
                url: Some(url),
                ..base
            },
            Route::Unavailable(refusal) => refuse(base, &refusal),
        });
    }
    if let Some(route) = answer.plan.terminal {
        let base = option(SessionOpenKind::Terminal, TERMINAL_LABEL);
        options.push(match (route, &not_installed) {
            (Route::Available(_), Some(refusal)) => refuse(base, refusal),
            (Route::Available(command), None) => SessionOpenOption {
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
        let base = option(SessionOpenKind::Web, WEB_LABEL);
        options.push(match route {
            Route::Available(url) => SessionOpenOption {
                url: Some(url),
                ..base
            },
            Route::Unavailable(refusal) => refuse(base, &refusal),
        });
    }
    if options.is_empty() {
        options.push(refuse(
            option(SessionOpenKind::Terminal, TERMINAL_LABEL),
            &Refusal::new(
                SessionOpenReason::Unknown,
                "Agent Relay does not know how to reopen this session.",
            ),
        ));
    }
    result(session, options)
}

/// The options for a session this computer does not hold: a cloud
/// session or one on another computer, refused with `reason`.
pub fn elsewhere(
    reason: SessionOpenReason,
    detail: String,
    web: Option<String>,
) -> SessionOpenOptions {
    let mut options = vec![refuse(
        option(SessionOpenKind::Terminal, TERMINAL_LABEL),
        &Refusal {
            reason,
            detail: Some(detail),
        },
    )];
    if let Some(url) = web {
        options.push(SessionOpenOption {
            url: Some(url),
            ..option(SessionOpenKind::Web, WEB_LABEL)
        });
    }
    SessionOpenOptions {
        options,
        running: None,
        holder: None,
    }
}

/// Nothing is known of the session: refuse rather than guess.
pub fn unknown(detail: &str) -> SessionOpenOptions {
    SessionOpenOptions {
        options: vec![refuse(
            option(SessionOpenKind::Terminal, TERMINAL_LABEL),
            &Refusal::new(SessionOpenReason::Unknown, detail),
        )],
        running: None,
        holder: None,
    }
}

fn result(session: &OpenSession<'_>, options: Vec<SessionOpenOption>) -> SessionOpenOptions {
    SessionOpenOptions {
        options,
        running: Some(session.running),
        holder: session.holder,
    }
}

fn option(kind: SessionOpenKind, label: &str) -> SessionOpenOption {
    SessionOpenOption {
        kind,
        label: label.to_string(),
        available: true,
        reason: None,
        detail: None,
        url: None,
        command: None,
    }
}

fn refuse(base: SessionOpenOption, refusal: &Refusal) -> SessionOpenOption {
    SessionOpenOption {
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
        SessionOpenReason::InUse,
        format!("This session is open in {label} on this computer now. Go to it instead."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::harness::{codex, grok};

    fn session(target: &Target, running: bool) -> OpenSession<'_> {
        OpenSession {
            target,
            directory: Some("/work"),
            running,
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
    fn labels_come_from_the_descriptor_and_the_command_is_plain_data() {
        let target = Target::new(SessionKind::Codex, "t");
        let answer = Answer {
            descriptor: Some(&codex::DESCRIPTOR),
            installed: Some(Installed::Yes),
            plan: OpenPlan {
                app: Some(Route::Available("codex://threads/t".into())),
                terminal: Some(Route::Available(command())),
                web: None,
            },
        };
        let out = options(&session(&target, false), Some(answer), Focus::NotRunning);
        assert_eq!(out.running, Some(false));
        assert_eq!(
            serde_json::to_value(&out.options).unwrap(),
            serde_json::json!([
                {"kind": "app", "label": "Open in Codex", "available": true,
                 "url": "codex://threads/t"},
                {"kind": "terminal", "label": "Open in the terminal", "available": true,
                 "command": {"argv": ["/bin/codex", "resume", "t"], "directory": "/work",
                             "env": {"CODEX_HOME": "/h"}}},
            ])
        );
    }

    fn out_plan() -> OpenPlan {
        OpenPlan {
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
            plan: OpenPlan {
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
        let out = options(&session(&target, false), Some(unusable), Focus::NotRunning);
        assert!(
            out.options[1].available,
            "spawn limits do not refuse a resume"
        );
        let answer = Answer {
            descriptor: Some(&codex::DESCRIPTOR),
            installed: Some(Installed::No),
            plan: out_plan(),
        };
        let out = options(&session(&target, false), Some(answer), Focus::NotRunning);
        assert!(out.options[0].available);
        assert!(!out.options[1].available);
        assert_eq!(out.options[1].reason, Some(SessionOpenReason::NotInstalled));
        assert_eq!(out.options[1].command, None);
        assert_eq!(
            out.options[1].detail.as_deref(),
            Some("Codex is not installed on this computer.")
        );
    }

    #[test]
    fn a_running_session_offers_focus_first() {
        let target = Target::new(SessionKind::Grok, "t");
        let answer = Answer {
            descriptor: Some(&grok::DESCRIPTOR),
            installed: Some(Installed::Yes),
            plan: OpenPlan {
                terminal: Some(in_use("Grok")),
                ..OpenPlan::default()
            },
        };
        let out = options(
            &session(&target, true),
            Some(answer),
            Focus::Available { url: None },
        );
        assert_eq!(out.options[0].kind, SessionOpenKind::Focus);
        assert!(out.options[0].available);
        assert_eq!(out.options[1].reason, Some(SessionOpenReason::InUse));
        let blind = options(&session(&target, true), None, Focus::Unavailable);
        assert_eq!(blind.options[0].reason, Some(SessionOpenReason::Unknown));
        assert_eq!(blind.options[1].reason, Some(SessionOpenReason::Unknown));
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
        let out = options(
            &session(&hermes, false),
            Some(Answer {
                descriptor: None,
                installed: None,
                plan: facet.plan(&session(&hermes, false)),
            }),
            Focus::NotRunning,
        );
        assert_eq!(out.options.len(), 1);
        assert_eq!(out.options[0].reason, Some(SessionOpenReason::NoResume));
    }

    #[test]
    fn elsewhere_offers_the_web_page_when_there_is_one() {
        let out = elsewhere(
            SessionOpenReason::Remote,
            "In the cloud.".into(),
            Some("https://claude.ai/code/session_1".into()),
        );
        assert_eq!(out.running, None);
        assert_eq!(out.options[0].reason, Some(SessionOpenReason::Remote));
        assert_eq!(out.options[1].kind, SessionOpenKind::Web);
        assert!(out.options[1].available);
    }
}
