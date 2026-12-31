//! A Claude session's surfaces (`SurfaceFacet`). Behaviour verified against
//! Claude.app 5.1231.2 and its bundled CLI 2.1.321 (relay-app
//! `session-navigation`, native N1–N6):
//!
//! - `claude://code/continue?session=<local id>` focuses a non-archived
//!   Claude.app record and is a silent no-op on an archived one, so it is
//!   offered only for a record found unarchived;
//! - `claude://resume?session=<CLI uuid>` revives the record holding that
//!   session in place, or imports its transcript as a new record;
//! - `claude --resume <uuid>`, run in the session's own folder, resumes it
//!   in a terminal.
//!
//! A Claude Code session is held by exactly one process, so neither a link
//! nor a resume is offered while it runs here: the person goes to it. A
//! claude.ai/code session runs in the cloud and only its web page opens it.

use super::{
    encode_component, executable_argv, in_use, ResumeCommand, Route, SurfaceFacet, SurfacePlan,
    SurfaceSession,
};
use crate::relay::claude::ClaudeConfig;
use crate::relay::contract::agents::SessionSurfaceReason;
use crate::relay::harness::claude::DESCRIPTOR;
use crate::relay::harness::HarnessContext;
use crate::relay::process::ProcessTable;
use crate::relay::store::{is_uuid, SessionKind, Target};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Claude's facet: its config folders and the process table its registry
/// is checked against.
pub(crate) struct ClaudeSurface {
    pub claude: ClaudeConfig,
    pub table: Arc<dyn ProcessTable>,
    /// The user's home folder, whose `.claude` is Claude's default login.
    pub user_home: PathBuf,
}

/// Claude's facet on `cx` (`Registration::surface`).
pub(crate) fn facet(cx: &HarnessContext) -> Arc<dyn SurfaceFacet> {
    Arc::new(ClaudeSurface {
        claude: ClaudeConfig::from_env(&|key| cx.var(key), &cx.home),
        table: cx.table.clone(),
        user_home: cx.home.clone(),
    })
}

impl SurfaceFacet for ClaudeSurface {
    /// claude.ai calls one web session `session_<body>` and `cse_<body>`;
    /// only a web-backed row answers to both.
    fn names(&self, target: &Target, host: Option<&str>, id: &str) -> bool {
        use crate::relay::claude_web::{same_session, HOST};
        target.id == id
            || (target.kind == SessionKind::ClaudeCloud
                && host == Some(HOST)
                && same_session(&target.id) == same_session(id))
    }

    fn handles(&self, target: &Target) -> bool {
        matches!(
            target.kind,
            SessionKind::ClaudeTerminal | SessionKind::ClaudeCloud
        )
    }

    fn plan(&self, session: &SurfaceSession<'_>) -> SurfacePlan {
        let target = session.target;
        if target.kind == SessionKind::ClaudeCloud {
            return self.plan_app_chat(session);
        }
        if !is_uuid(&target.id) {
            return SurfacePlan::refused(
                SessionSurfaceReason::Unknown,
                "This Claude Code session has no valid id.",
            );
        }
        let transcript =
            crate::relay::claude::transcript::path(&self.claude, self.table.as_ref(), &target.id);
        // Held by a process now, by discovery or Claude Code's own registry.
        if session.running || transcript.as_ref().is_some_and(|(_, live)| live.is_some()) {
            return SurfacePlan {
                app: Some(in_use(DESCRIPTOR.label)),
                terminal: Some(in_use(DESCRIPTOR.label)),
                web: None,
            };
        }
        let desktop = self.desktop_record(&target.id);
        if desktop.is_none() && transcript.is_none() {
            return SurfacePlan {
                app: Some(Route::refused(
                    SessionSurfaceReason::Ended,
                    "Claude no longer has this session's transcript.",
                )),
                terminal: Some(Route::refused(
                    SessionSurfaceReason::Ended,
                    "Claude no longer has this session's transcript.",
                )),
                web: None,
            };
        }
        let app = match &desktop {
            Some(local) => continue_link(local),
            None => resume_link(&target.id),
        };
        // Discovery's folder, else the one the transcript recorded.
        let recorded = transcript.as_ref().and_then(|(path, _)| recorded_cwd(path));
        let directory = session.directory.or(recorded.as_deref());
        // The login whose `projects` holds the transcript, which may be
        // another shared login than the core's own.
        let login = transcript
            .as_ref()
            .and_then(|(path, _)| config_home(path))
            .unwrap_or_else(|| self.claude.home.clone());
        let terminal = match directory.filter(|d| Path::new(d).is_absolute()) {
            // `claude --resume` loads only a stored transcript; a Claude.app
            // record alone keeps its app link but nothing to resume.
            _ if transcript.is_none() => Route::refused(
                SessionSurfaceReason::Ended,
                "Claude no longer has this session's transcript.",
            ),
            Some(directory) => Route::Available(self.resume_command(&target.id, directory, &login)),
            None => Route::refused(
                SessionSurfaceReason::Unknown,
                "Claude resumes a session only in its own folder, which Agent Relay does not know.",
            ),
        };
        SurfacePlan {
            app: Some(app),
            terminal: Some(terminal),
            web: None,
        }
    }
}

impl ClaudeSurface {
    /// A Claude.app chat or a claude.ai/code session (`claude-cloud`).
    fn plan_app_chat(&self, session: &SurfaceSession<'_>) -> SurfacePlan {
        let id = &session.target.id;
        if session.host == Some(crate::relay::claude_web::HOST) {
            let remote = "This session runs on claude.ai, not on this computer.";
            return SurfacePlan {
                app: Some(Route::refused(SessionSurfaceReason::Remote, remote)),
                terminal: Some(Route::refused(SessionSurfaceReason::Remote, remote)),
                web: Some(Route::Available(format!(
                    "https://claude.ai/code/{}",
                    encode_component(id)
                ))),
            };
        }
        SurfacePlan {
            // No verified link reopens a Claude.app chat by this id: the
            // focus plan reaches one that runs.
            app: Some(Route::refused(
                SessionSurfaceReason::Unknown,
                "Claude has no verified link that reopens this chat. Open it from Claude's sidebar.",
            )),
            terminal: Some(Route::refused(
                SessionSurfaceReason::NoResume,
                "Claude app chats have no command that resumes them in a terminal.",
            )),
            web: None,
        }
    }

    /// The local id of the unarchived Claude.app record holding this CLI
    /// session, when there is one.
    fn desktop_record(&self, cli_id: &str) -> Option<String> {
        let root = self
            .claude
            .app_sessions
            .as_deref()
            .and_then(Path::parent)?
            .join("claude-code-sessions");
        crate::relay::harness::claude::runtimes::desktop_id(&root, cli_id)
    }

    fn resume_command(&self, id: &str, directory: &str, login: &Path) -> ResumeCommand {
        let mut env = BTreeMap::new();
        // `~/.claude` is the default; any other login folder is named, as
        // Claude keeps a named folder's sign-in apart from the default's.
        if login != self.user_home.join(".claude") {
            if let Some(home) = login.to_str() {
                env.insert("CLAUDE_CONFIG_DIR".to_string(), home.to_string());
            }
        }
        ResumeCommand {
            argv: vec![
                executable_argv(self.claude.executable.as_deref(), "claude"),
                "--resume".into(),
                id.into(),
            ],
            directory: Some(PathBuf::from(directory)),
            env,
        }
    }
}

/// The login folder a transcript at `<login>/projects/<slug>/<id>.jsonl`
/// belongs to.
fn config_home(transcript: &Path) -> Option<PathBuf> {
    let projects = transcript.parent()?.parent()?;
    (projects.file_name()? == "projects").then(|| projects.parent().map(Path::to_path_buf))?
}

/// How much of a transcript's head is read for its folder.
const HEAD: u64 = 64 * 1024;

/// The `cwd` the first record of a transcript that has one names (fixture
/// `transcript-first-message-line.json`); queue records before it have none.
fn recorded_cwd(transcript: &Path) -> Option<String> {
    use std::io::{BufRead, Read};
    let file = std::fs::File::open(transcript).ok()?;
    std::io::BufReader::new(file.take(HEAD))
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(&line).ok())
        .find_map(|record| record["cwd"].as_str().map(str::to_string))
        .filter(|cwd| !cwd.chars().any(char::is_control))
}

fn continue_link(local_id: &str) -> Route<String> {
    Route::Available(format!(
        "claude://code/continue?session={}",
        encode_component(local_id)
    ))
}

fn resume_link(cli_id: &str) -> Route<String> {
    Route::Available(format!(
        "claude://resume?session={}",
        encode_component(cli_id)
    ))
}

#[cfg(test)]
// Fixtures use Unix absolute folders.
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::relay::claude::ClaudeConfig;
    use crate::relay::contract::agents::SessionSurfaceReason as R;
    use crate::relay::process::FakeProcesses;

    const ID: &str = "0b5a3c1e-1111-4222-8333-444455556666";

    struct World {
        _home: tempfile::TempDir,
        adapter: ClaudeSurface,
        claude_home: PathBuf,
        app_root: PathBuf,
    }

    fn world() -> World {
        let home = tempfile::tempdir().unwrap();
        let claude_home = home.path().join(".claude");
        let app = home.path().join("Claude");
        std::fs::create_dir_all(claude_home.join("projects")).unwrap();
        let mut claude = ClaudeConfig::resolve(
            &|key| (key == "RELAY_DESKTOP_CLAUDE").then(|| "/nonexistent/claude".to_string()),
            home.path(),
            &[],
        );
        claude.home = claude_home.clone();
        claude.executable = Some(PathBuf::from("/opt/bin/claude"));
        claude.app_sessions = Some(app.join("local-agent-mode-sessions"));
        let adapter = ClaudeSurface {
            claude,
            table: Arc::new(FakeProcesses::default()),
            user_home: home.path().to_path_buf(),
        };
        World {
            app_root: app.join("claude-code-sessions"),
            claude_home,
            adapter,
            _home: home,
        }
    }

    fn transcript(world: &World) {
        let folder = world.claude_home.join("projects").join("-work");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{ID}.jsonl")), "{}\n").unwrap();
    }

    /// Shaped like the fixture `desktop-session-local.json`.
    fn desktop_record(world: &World, archived: bool) {
        let account = world.app_root.join("org").join("account");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(
            account.join("local_abc-123.json"),
            serde_json::json!({
                "sessionId": "local_abc-123",
                "cliSessionId": ID,
                "isArchived": archived,
                "cwd": "/work"
            })
            .to_string(),
        )
        .unwrap();
    }

    fn plan(world: &World, target: &Target, running: bool, host: Option<&str>) -> SurfacePlan {
        world.adapter.plan(&SurfaceSession {
            target,
            directory: Some("/work"),
            running,
            discovered: false,
            holder: None,
            host,
        })
    }

    fn reason<T>(route: &Option<Route<T>>) -> Option<R> {
        match route {
            Some(Route::Unavailable(refusal)) => Some(refusal.reason),
            _ => None,
        }
    }

    #[test]
    fn a_stopped_terminal_session_resumes_in_its_folder_or_imports_into_the_app() {
        let world = world();
        transcript(&world);
        let target = Target::new(SessionKind::ClaudeTerminal, ID);
        let plan = plan(&world, &target, false, None);
        assert_eq!(
            plan.app,
            Some(Route::Available(format!("claude://resume?session={ID}")))
        );
        assert_eq!(
            plan.terminal,
            Some(Route::Available(ResumeCommand {
                argv: vec!["/opt/bin/claude".into(), "--resume".into(), ID.into()],
                directory: Some(PathBuf::from("/work")),
                env: BTreeMap::new(),
            }))
        );
    }

    #[test]
    fn an_unarchived_desktop_record_is_focused_by_its_local_id() {
        let world = world();
        desktop_record(&world, false);
        let target = Target::new(SessionKind::ClaudeTerminal, ID);
        assert_eq!(
            plan(&world, &target, false, None).app,
            Some(Route::Available(
                "claude://code/continue?session=local_abc-123".into()
            ))
        );
        // Without a transcript there is nothing for `claude --resume`.
        assert_eq!(
            reason(&plan(&world, &target, false, None).terminal),
            Some(R::Ended)
        );
    }

    #[test]
    fn an_archived_record_is_revived_by_resume_not_continue() {
        let world = world();
        desktop_record(&world, true);
        transcript(&world);
        let target = Target::new(SessionKind::ClaudeTerminal, ID);
        assert_eq!(
            plan(&world, &target, false, None).app,
            Some(Route::Available(format!("claude://resume?session={ID}")))
        );
    }

    #[test]
    fn a_running_session_is_in_use_and_a_vanished_one_ended() {
        let world = world();
        transcript(&world);
        let target = Target::new(SessionKind::ClaudeTerminal, ID);
        let running = plan(&world, &target, true, None);
        assert_eq!(reason(&running.app), Some(R::InUse));
        assert_eq!(reason(&running.terminal), Some(R::InUse));
        let other = Target::new(
            SessionKind::ClaudeTerminal,
            "9b5a3c1e-1111-4222-8333-444455556666",
        );
        let gone = plan(&world, &other, false, None);
        assert_eq!(reason(&gone.app), Some(R::Ended));
        assert_eq!(reason(&gone.terminal), Some(R::Ended));
    }

    #[test]
    fn a_session_without_a_known_folder_does_not_guess_one() {
        let world = world();
        transcript(&world);
        let target = Target::new(SessionKind::ClaudeTerminal, ID);
        let plan = world.adapter.plan(&SurfaceSession {
            target: &target,
            directory: None,
            running: false,
            discovered: false,
            holder: None,
            host: None,
        });
        assert_eq!(reason(&plan.terminal), Some(R::Unknown));
    }

    #[test]
    fn a_session_discovery_lost_resumes_in_the_folder_its_transcript_recorded() {
        let world = world();
        let folder = world.claude_home.join("projects").join("-work");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join(format!("{ID}.jsonl")),
            format!(
                "{}\n{}\n",
                serde_json::json!({"type": "queue-operation", "sessionId": ID}),
                serde_json::json!({"type": "user", "sessionId": ID,
                                   "cwd": "/Users/example/code/project"})
            ),
        )
        .unwrap();
        let target = Target::new(SessionKind::ClaudeTerminal, ID);
        let plan = world.adapter.plan(&SurfaceSession {
            target: &target,
            directory: None,
            running: false,
            discovered: false,
            holder: None,
            host: None,
        });
        match plan.terminal {
            Some(Route::Available(command)) => assert_eq!(
                command.directory,
                Some(PathBuf::from("/Users/example/code/project"))
            ),
            other => panic!("expected a resume, got {other:?}"),
        }
    }

    #[test]
    fn a_claude_web_session_is_remote_with_its_page() {
        let world = world();
        let target = Target::new(SessionKind::ClaudeCloud, "session_01AbCdEfGhIjKlMn");
        let plan = plan(&world, &target, false, Some(crate::relay::claude_web::HOST));
        assert_eq!(reason(&plan.app), Some(R::Remote));
        assert_eq!(reason(&plan.terminal), Some(R::Remote));
        assert_eq!(
            plan.web,
            Some(Route::Available(
                "https://claude.ai/code/session_01AbCdEfGhIjKlMn".into()
            ))
        );
        let app_chat = self::plan(&world, &target, false, None);
        assert_eq!(reason(&app_chat.terminal), Some(R::NoResume));
        assert_eq!(app_chat.web, None);
    }

    #[test]
    fn a_web_session_answers_to_both_of_its_ids() {
        let world = world();
        let web = Target::new(SessionKind::ClaudeCloud, "session_01AbCdEfGhIjKlMn");
        let host = Some(crate::relay::claude_web::HOST);
        assert!(world.adapter.names(&web, host, "cse_01AbCdEfGhIjKlMn"));
        assert!(world.adapter.names(&web, host, "session_01AbCdEfGhIjKlMn"));
        // An app chat that is not web-backed answers to its own id only.
        assert!(!world.adapter.names(&web, None, "cse_01AbCdEfGhIjKlMn"));
        assert!(!world.adapter.names(&web, host, "cse_01Other"));
    }

    #[test]
    fn the_login_holding_the_transcript_is_named_to_the_resumed_process() {
        let world = world();
        // A second login's transcript names that login, even one whose
        // folder is also called `.claude`.
        for login in ["/accounts/work-claude", "/accounts/work/.claude"] {
            let path = Path::new(login)
                .join("projects")
                .join("-work")
                .join(format!("{ID}.jsonl"));
            let login = config_home(&path).unwrap();
            let command = world.adapter.resume_command(ID, "/work", &login);
            assert_eq!(
                command.env.get("CLAUDE_CONFIG_DIR").map(PathBuf::from),
                Some(login)
            );
        }
        // The default login is left to Claude's own default.
        let command = world
            .adapter
            .resume_command(ID, "/work", &world.claude_home);
        assert_eq!(command.env.get("CLAUDE_CONFIG_DIR"), None);
        assert_eq!(config_home(Path::new("/elsewhere/-work/x.jsonl")), None);
    }

    /// `lines` as the transcript of `ID` in `login`'s `projects/-work`.
    fn transcript_in(login: &Path, lines: &str) {
        let folder = login.join("projects").join("-work");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{ID}.jsonl")), lines).unwrap();
    }

    fn plan_in(world: &World, directory: Option<&str>) -> SurfacePlan {
        let target = Target::new(SessionKind::ClaudeTerminal, ID);
        world.adapter.plan(&SurfaceSession {
            target: &target,
            directory,
            running: false,
            discovered: false,
            holder: None,
            host: None,
        })
    }

    #[test]
    fn plan_names_the_login_whose_projects_hold_the_transcript() {
        let world = world();
        // A second login beside the default, as Claude's own folders sit.
        let work = world.claude_home.with_file_name(".claude-work");
        std::fs::create_dir_all(work.join("sessions")).unwrap();
        transcript_in(&work, "{}\n");
        match plan_in(&world, Some("/work")).terminal {
            Some(Route::Available(command)) => assert_eq!(
                command.env.get("CLAUDE_CONFIG_DIR").map(PathBuf::from),
                Some(work)
            ),
            other => panic!("expected a resume command, got {other:?}"),
        }
    }

    #[test]
    fn a_transcript_a_live_process_holds_is_in_use() {
        use crate::relay::process::FakeProcess;
        let mut world = world();
        transcript(&world);
        let registry = world.claude_home.join("sessions");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            registry.join("42.json"),
            serde_json::json!({"pid": 42, "sessionId": ID, "cwd": "/work", "messagingSocketPath": "/tmp/42.sock"}).to_string(),
        )
        .unwrap();
        let table = FakeProcesses::default();
        table.insert(
            42,
            FakeProcess {
                parent: 1,
                uid: 501,
                ..Default::default()
            },
        );
        world.adapter.table = Arc::new(table);
        let plan = plan_in(&world, Some("/work"));
        assert_eq!(reason(&plan.app), Some(R::InUse));
        assert_eq!(reason(&plan.terminal), Some(R::InUse));
    }

    #[test]
    fn a_relative_or_control_character_folder_is_not_resumed_in() {
        let world = world();
        transcript(&world);
        // Discovery's folder must be absolute.
        assert_eq!(
            reason(&plan_in(&world, Some("work")).terminal),
            Some(R::Unknown)
        );
        // A recorded folder with a control character is dropped.
        transcript_in(&world.claude_home, "{\"cwd\":\"/wo\\u0007rk\"}\n");
        assert_eq!(reason(&plan_in(&world, None).terminal), Some(R::Unknown));
        // While a clean one is used.
        transcript_in(&world.claude_home, "{\"cwd\":\"/work\"}\n");
        assert!(matches!(
            plan_in(&world, None).terminal,
            Some(Route::Available(_))
        ));
    }
}
