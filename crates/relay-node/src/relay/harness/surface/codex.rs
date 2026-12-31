//! A Codex thread's surfaces (`SurfaceFacet`). Behaviour verified against the
//! Codex desktop app 26.1103.60933 and CLI 0.167.0 (relay-app
//! `session-navigation`, native N8–N12):
//!
//! - `codex://threads/<uuid>` opens the thread in the desktop app;
//! - `codex resume <uuid>` resumes it in a terminal, with `CODEX_HOME` set
//!   to the home whose catalog holds it.
//!
//! The thread must have an unarchived row in a shared home's catalog: what
//! the desktop shows for an archived thread, and what `codex resume` does
//! with one, are unverified, so both refuse (`ended`). While the thread runs
//! here, a desktop link would make the app-server a second writer, so the
//! person goes to it instead.

use super::{
    encode_component, executable_argv, in_use, ResumeCommand, Route, SurfaceFacet, SurfacePlan,
    SurfaceSession,
};
use crate::relay::codex::{threads, CodexConfig};
use crate::relay::codex_dirs::CodexHomes;
use crate::relay::contract::agents::SessionSurfaceReason;
use crate::relay::harness::codex::DESCRIPTOR;
use crate::relay::harness::HarnessContext;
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

/// Codex's facet: the default home and the other homes the core watches.
pub(crate) struct CodexSurface {
    pub codex: CodexConfig,
    pub homes: CodexHomes,
}

/// Codex's facet on `cx` (`Registration::surface`).
pub(crate) fn facet(cx: &HarnessContext) -> Arc<dyn SurfaceFacet> {
    let env = |key: &str| cx.var(key);
    let relay_home = crate::relay::workspace::relay_home(&env, &cx.home);
    Arc::new(CodexSurface {
        codex: CodexConfig::from_env(&env, &cx.home),
        homes: CodexHomes::from_env(&env, &cx.home, &relay_home),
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
        // Both the home and its catalog's folder, so an app that inherits
        // another home's `CODEX_SQLITE_HOME` still reads the catalog checked.
        let mut env = BTreeMap::new();
        for (key, path) in [("CODEX_HOME", &home), ("CODEX_SQLITE_HOME", &sqlite_home)] {
            if let Some(path) = path.to_str() {
                env.insert(key.to_string(), path.to_string());
            }
        }
        SurfacePlan {
            app: Some(Route::Available(format!(
                "codex://threads/{}",
                encode_component(id)
            ))),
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
}
