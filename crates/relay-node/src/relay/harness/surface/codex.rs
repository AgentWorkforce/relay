//! A Codex thread's surfaces (`SurfaceFacet`). Behaviour verified against the
//! Codex desktop app 26.1103.60933 and CLI 0.167.0 (relay-app
//! `session-navigation`, native N8–N12):
//!
//! - `codex://threads/<uuid>` opens the thread in the desktop app, which
//!   reads only the default home, so it is offered only for that home;
//! - `codex resume <uuid>` resumes it in a terminal, with `CODEX_HOME` set
//!   to the home whose catalog holds it.
//!
//! The thread must have an unarchived row in a shared home's catalog: what
//! the desktop shows for an archived thread, and what `codex resume` does
//! with one, are unverified, so both refuse (`ended`). While the thread runs
//! here, or a Codex process in its home holds it (a writer lock, or
//! `resume <thread>`) even if discovery cannot message it, a resume would
//! make a second writer, so the person goes to it instead.

use super::{
    encode_component, executable_argv, in_use, ResumeCommand, Route, SurfaceFacet, SurfacePlan,
    SurfaceSession,
};
use crate::relay::codex::{threads, CodexConfig};
use crate::relay::codex_dirs::CodexHomes;
use crate::relay::contract::agents::SessionSurfaceReason;
use crate::relay::harness::codex::DESCRIPTOR;
use crate::relay::harness::HarnessContext;
use crate::relay::process::ProcessTable;
use crate::relay::store::{is_uuid, SessionKind, Target};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where a thread's catalog row is.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    Unarchived(PathBuf, PathBuf),
    Archived,
    Missing,
    Unreadable,
    Ambiguous,
}

/// Codex's facet: the default home, the other homes the core watches, and
/// the process table that shows which threads a Codex process holds.
pub(crate) struct CodexSurface {
    pub codex: CodexConfig,
    pub homes: CodexHomes,
    pub table: Arc<dyn ProcessTable>,
    pub uid: u32,
}

/// Codex's facet on `cx` (`Registration::surface`).
pub(crate) fn facet(cx: &HarnessContext) -> Arc<dyn SurfaceFacet> {
    let env = |key: &str| cx.var(key);
    let relay_home = crate::relay::workspace::relay_home(&env, &cx.home);
    Arc::new(CodexSurface {
        codex: CodexConfig::from_env(&env, &cx.home),
        homes: CodexHomes::from_env(&env, &cx.home, &relay_home),
        table: cx.table.clone(),
        uid: cx.uid,
    })
}

impl SurfaceFacet for CodexSurface {
    fn handles(&self, target: &Target) -> bool {
        target.kind == SessionKind::Codex
    }

    fn plan(&self, session: &SurfaceSession<'_>) -> SurfacePlan {
        let id = &session.target.id;
        if !is_uuid(id) {
            return SurfacePlan::refused(
                SessionSurfaceReason::Unknown,
                "This Codex thread has no valid id.",
            );
        }
        if session.running {
            return SurfacePlan {
                app: Some(in_use(DESCRIPTOR.label)),
                terminal: Some(in_use(DESCRIPTOR.label)),
                web: None,
            };
        }
        let configs = self.homes.shared_configs(&self.codex);
        let (home, sqlite_home) = match find(&configs, id) {
            Found::Unarchived(home, sqlite_home) => (home, sqlite_home),
            Found::Archived => {
                return both(
                    SessionSurfaceReason::Ended,
                    "This Codex thread is archived. Unarchive it in Codex first.",
                )
            }
            Found::Missing => {
                return both(
                    SessionSurfaceReason::Ended,
                    "Codex no longer has this thread.",
                )
            }
            Found::Unreadable => {
                return both(
                    SessionSurfaceReason::Unknown,
                    "Agent Relay could not read Codex's thread catalog.",
                )
            }
            // As Codex discovery does: the id no longer names one thread.
            Found::Ambiguous => {
                return both(
                    SessionSurfaceReason::Unknown,
                    "This thread is in more than one Codex home, so Agent Relay cannot tell which one to resume.",
                )
            }
        };
        if self.held(id, &configs, &home) {
            return SurfacePlan {
                app: Some(in_use(DESCRIPTOR.label)),
                terminal: Some(in_use(DESCRIPTOR.label)),
                web: None,
            };
        }
        // Both the home and its catalog's folder, so an app that inherits
        // another home's `CODEX_SQLITE_HOME` still reads the catalog checked.
        let mut env = BTreeMap::new();
        for (key, path) in [("CODEX_HOME", &home), ("CODEX_SQLITE_HOME", &sqlite_home)] {
            if let Some(path) = path.to_str() {
                env.insert(key.to_string(), path.to_string());
            }
        }
        // The desktop app opens threads from its own home only; `codex://`
        // carries no home, so another home's thread is for the terminal.
        let app = if self.is_default(&home) {
            Route::Available(format!("codex://threads/{}", encode_component(id)))
        } else {
            Route::refused(
                SessionSurfaceReason::NoResume,
                "This thread is in another Codex home, which the Codex app does not open. Resume it in the terminal.",
            )
        };
        SurfacePlan {
            app: Some(app),
            terminal: Some(Route::Available(ResumeCommand {
                argv: vec![
                    executable_argv(self.codex.executable.as_deref(), "codex"),
                    "resume".into(),
                    id.clone(),
                ],
                directory: session
                    .directory
                    .filter(|d| Path::new(d).is_absolute())
                    .map(PathBuf::from),
                env,
            })),
            web: None,
        }
    }
}

impl CodexSurface {
    /// Whether a Codex process of this user holds `id` in `home`, the home
    /// whose catalog has it.
    fn held(&self, id: &str, configs: &[(PathBuf, CodexConfig)], home: &Path) -> bool {
        let Some((_, config)) = configs.iter().find(|(path, _)| path == home) else {
            return false;
        };
        let homes = [(id.to_lowercase(), config.clone())].into();
        !crate::relay::codex::processes::sessions_in_homes(self.table.as_ref(), self.uid, &homes)
            .is_empty()
    }

    /// Whether `home` is the default Codex home, the one the desktop app uses.
    fn is_default(&self, home: &Path) -> bool {
        home == self.codex.home
            || crate::relay::config_dirs::real(home)
                == crate::relay::config_dirs::real(&self.codex.home)
    }
}

fn both(reason: SessionSurfaceReason, detail: &str) -> SurfacePlan {
    SurfacePlan {
        app: Some(Route::refused(reason, detail)),
        terminal: Some(Route::refused(reason, detail)),
        web: None,
    }
}

/// The one shared home whose catalog holds `id` unarchived. Two such homes
/// are ambiguous; an unreadable catalog leaves the answer unknown rather
/// than missing.
fn find(configs: &[(PathBuf, CodexConfig)], id: &str) -> Found {
    let mut archived = false;
    let mut unreadable = false;
    let mut unarchived = Vec::new();
    for (home, config) in configs {
        match threads::contains_unarchived(config, id) {
            Some(true) => {
                unarchived.push((home.clone(), config.sqlite_home.clone()));
                continue;
            }
            Some(false) => {}
            None => {
                unreadable = true;
                continue;
            }
        }
        match threads::contains_archived(config, id) {
            Some(true) => archived = true,
            Some(false) => {}
            None => unreadable = true,
        }
    }
    match unarchived.len() {
        0 => {}
        1 => {
            let (home, sqlite_home) = unarchived.remove(0);
            return Found::Unarchived(home, sqlite_home);
        }
        _ => return Found::Ambiguous,
    }
    if archived {
        Found::Archived
    } else if unreadable || configs.is_empty() {
        Found::Unreadable
    } else {
        Found::Missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01900000-0000-7000-8000-000000000004";

    /// A catalog shaped like the fixtures `state_5-threads-row*.json`.
    fn catalog(rows: &[(&str, i64)]) -> (tempfile::TempDir, CodexConfig) {
        let home = tempfile::tempdir().unwrap();
        let config = CodexConfig::from_env(
            &|key| (key == "CODEX_HOME").then(|| home.path().display().to_string()),
            home.path(),
        );
        let db = rusqlite::Connection::open(config.sqlite_home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "create table threads (id text primary key, rollout_path text, source text, \
             cwd text, title text, updated_at integer, archived integer not null default 0)",
        )
        .unwrap();
        for (id, archived) in rows {
            db.execute(
                "insert into threads (id, source, cwd, archived) values (?1, 'vscode', '/work', ?2)",
                rusqlite::params![id, archived],
            )
            .unwrap();
        }
        (home, config)
    }

    #[test]
    fn an_unarchived_thread_is_found_in_its_home() {
        let (home, config) = catalog(&[(ID, 0)]);
        let path = home.path().to_path_buf();
        let sqlite = config.sqlite_home.clone();
        assert_eq!(
            find(&[(path.clone(), config)], ID),
            Found::Unarchived(path, sqlite)
        );
    }

    #[test]
    fn an_archived_thread_is_told_from_a_deleted_one() {
        let (home, config) = catalog(&[(ID, 1)]);
        let configs = [(home.path().to_path_buf(), config)];
        assert_eq!(find(&configs, ID), Found::Archived);
        assert_eq!(
            find(&configs, "01900000-0000-7000-8000-000000000005"),
            Found::Missing
        );
    }

    #[test]
    fn a_thread_in_a_second_home_wins_over_an_archived_row_in_the_first() {
        let (one, first) = catalog(&[(ID, 1)]);
        let (two, second) = catalog(&[(ID, 0)]);
        let sqlite = second.sqlite_home.clone();
        let configs = [
            (one.path().to_path_buf(), first),
            (two.path().to_path_buf(), second),
        ];
        assert_eq!(
            find(&configs, ID),
            Found::Unarchived(two.path().to_path_buf(), sqlite)
        );
    }

    #[test]
    fn a_thread_unarchived_in_two_homes_is_ambiguous() {
        let (one, first) = catalog(&[(ID, 0)]);
        let (two, second) = catalog(&[(ID, 0)]);
        let configs = [
            (one.path().to_path_buf(), first),
            (two.path().to_path_buf(), second),
        ];
        assert_eq!(find(&configs, ID), Found::Ambiguous);
    }

    #[test]
    fn no_readable_catalog_is_unknown_not_missing() {
        let home = tempfile::tempdir().unwrap();
        let config = CodexConfig::from_env(
            &|key| (key == "CODEX_HOME").then(|| home.path().display().to_string()),
            home.path(),
        );
        assert_eq!(
            find(&[(home.path().to_path_buf(), config)], ID),
            Found::Unreadable
        );
        assert_eq!(find(&[], ID), Found::Unreadable);
    }

    fn surface(default: &CodexConfig, others: Vec<PathBuf>) -> CodexSurface {
        let mut codex = default.clone();
        codex.executable = Some(PathBuf::from("/opt/bin/codex"));
        CodexSurface {
            codex,
            homes: CodexHomes::at(None, others),
            table: Arc::new(crate::relay::process::FakeProcesses::default()),
            uid: 501,
        }
    }

    fn plan(surface: &CodexSurface, running: bool) -> SurfacePlan {
        let target = Target::new(SessionKind::Codex, ID);
        surface.plan(&SurfaceSession {
            target: &target,
            directory: Some("/work"),
            running,
            discovered: running,
            holder: None,
            host: None,
        })
    }

    fn reason<T>(route: &Option<Route<T>>) -> Option<SessionSurfaceReason> {
        match route {
            Some(Route::Unavailable(refusal)) => Some(refusal.reason),
            _ => None,
        }
    }

    #[test]
    fn a_running_thread_is_in_use_in_the_app_and_the_terminal() {
        let (_home, config) = catalog(&[(ID, 0)]);
        let running = plan(&surface(&config, Vec::new()), true);
        assert_eq!(reason(&running.app), Some(SessionSurfaceReason::InUse));
        assert_eq!(reason(&running.terminal), Some(SessionSurfaceReason::InUse));
    }

    // The lock is matched by its canonical Unix path.
    #[cfg(unix)]
    #[test]
    fn a_thread_a_codex_process_holds_is_in_use_though_discovery_cannot_message_it() {
        use crate::relay::process::{FakeProcess, FakeProcesses};
        let (home, config) = catalog(&[(ID, 0)]);
        // A shared app-server holding the thread's writer lock in its home.
        let locks = home
            .path()
            .canonicalize()
            .unwrap()
            .join("thread-writer-locks");
        std::fs::create_dir_all(&locks).unwrap();
        let lock = locks.join(format!("{ID}.lock"));
        std::fs::write(&lock, "").unwrap();
        let table = FakeProcesses::default();
        table.trust("/opt/bin/codex");
        table.insert(
            42,
            FakeProcess {
                uid: 501,
                start: 1,
                executable: Some(PathBuf::from("/opt/bin/codex")),
                arguments: vec!["/opt/bin/codex".into(), "app-server".into()],
                open_files: vec![lock],
                ..FakeProcess::default()
            },
        );
        let mut held = surface(&config, Vec::new());
        held.table = Arc::new(table);
        let out = plan(&held, false);
        assert_eq!(reason(&out.app), Some(SessionSurfaceReason::InUse));
        assert_eq!(reason(&out.terminal), Some(SessionSurfaceReason::InUse));
        // Nobody holds it: both are offered again.
        let free = plan(&surface(&config, Vec::new()), false);
        assert!(matches!(free.terminal, Some(Route::Available(_))));
    }

    #[test]
    fn the_app_link_is_offered_only_for_the_default_home() {
        let (_home, config) = catalog(&[(ID, 0)]);
        let own = plan(&surface(&config, Vec::new()), false);
        assert_eq!(
            own.app,
            Some(Route::Available(format!("codex://threads/{ID}")))
        );
        assert!(matches!(own.terminal, Some(Route::Available(_))));

        // The thread lives only in another shared home: the terminal names
        // that home, the app (which reads only its own) is not offered.
        let (_empty, default) = catalog(&[]);
        let (other, _) = catalog(&[(ID, 0)]);
        let elsewhere = plan(&surface(&default, vec![other.path().to_path_buf()]), false);
        assert_eq!(reason(&elsewhere.app), Some(SessionSurfaceReason::NoResume));
        let home = match &elsewhere.terminal {
            Some(Route::Available(command)) => command.env.get("CODEX_HOME").map(PathBuf::from),
            _ => None,
        };
        assert_eq!(home, Some(other.path().to_path_buf()));
    }
}
