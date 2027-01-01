//! An OpenCode session's surfaces (`SurfaceFacet`). Behaviour verified against
//! OpenCode desktop and CLI 2.2.6 (relay-app `session-navigation`, facts
//! C–F and native N13–N14):
//!
//! - there is no deep link into the desktop app, so OpenCode offers no app
//!   option;
//! - `opencode -s <id>` in the session's folder resumes it in a TUI, a pure
//!   client of the shared server. With a missing id it silently creates that
//!   session, so it is offered only once OpenCode's own database confirms the
//!   session exists, is top-level and is not archived.
//!
//! While the session runs here a second TUI may interrupt a busy session or,
//! at another version, replace the server, so the person goes to it.

use super::{
    executable_argv, in_use, ResumeCommand, Route, SurfaceFacet, SurfacePlan, SurfaceSession,
};
use crate::relay::contract::agents::SessionSurfaceReason;
use crate::relay::harness::opencode::{find_executable, DESCRIPTOR, SYSTEM_OPENCODE};
use crate::relay::harness::HarnessContext;
use crate::relay::opencode::OpenCodeConfig;
use crate::relay::store::{SessionKind, Target};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What OpenCode's database records for one session.
#[derive(Debug, PartialEq, Eq)]
enum Record {
    TopLevel { directory: Option<String> },
    Child,
    Archived,
    Missing,
    Unreadable,
}

/// OpenCode's facet: its executable and its data folder.
pub(crate) struct OpenCodeSurface {
    pub executable: Option<PathBuf>,
    pub opencode: OpenCodeConfig,
    /// The user's home folder, whose `.local/share` is the default data home.
    pub user_home: PathBuf,
}

/// OpenCode's facet on `cx` (`Registration::surface`).
pub(crate) fn facet(cx: &HarnessContext) -> Arc<dyn SurfaceFacet> {
    let env = |key: &str| cx.var(key);
    let system: Vec<PathBuf> = SYSTEM_OPENCODE.iter().map(PathBuf::from).collect();
    Arc::new(OpenCodeSurface {
        executable: find_executable(&env, &cx.home, &system),
        opencode: OpenCodeConfig::from_env(&env, &cx.home),
        user_home: cx.home.clone(),
    })
}

impl OpenCodeSurface {
    /// `XDG_DATA_HOME` when Relay reads OpenCode's database from another data
    /// home than the default, so `opencode -s` reads that same database: on a
    /// different one a missing id would start a new session.
    fn data_home_env(&self) -> BTreeMap<String, String> {
        let default = self.user_home.join(".local").join("share").join("opencode");
        self.opencode
            .data_dir
            .parent()
            .filter(|_| self.opencode.data_dir != default)
            .and_then(Path::to_str)
            .map(|home| BTreeMap::from([("XDG_DATA_HOME".to_string(), home.to_string())]))
            .unwrap_or_default()
    }
}

impl SurfaceFacet for OpenCodeSurface {
    fn handles(&self, target: &Target) -> bool {
        matches!(
            target.kind,
            SessionKind::OpenCode | SessionKind::OpenCodeOpen
        )
    }

    fn plan(&self, session: &SurfaceSession<'_>) -> SurfacePlan {
        let id = &session.target.id;
        // Discovery lists an open TUI's session even before it can take
        // Relay's messages (one started before the plugin): that TUI holds it.
        let open_tui = session.discovered && session.target.kind == SessionKind::OpenCodeOpen;
        if session.running || open_tui {
            return SurfacePlan {
                terminal: Some(in_use(DESCRIPTOR.label)),
                ..SurfacePlan::default()
            };
        }
        let terminal = match record(&self.opencode, id) {
            Record::TopLevel { directory } => {
                match directory
                    .as_deref()
                    .or(session.directory)
                    .filter(|d| Path::new(d).is_absolute())
                {
                    Some(directory) => Route::Available(ResumeCommand {
                        argv: vec![
                            executable_argv(self.executable.as_deref(), "opencode"),
                            "-s".into(),
                            id.clone(),
                        ],
                        directory: Some(PathBuf::from(directory)),
                        env: self.data_home_env(),
                    }),
                    None => Route::refused(
                        SessionSurfaceReason::Unknown,
                        "OpenCode resumes a session in its own folder, which Agent Relay does not know.",
                    ),
                }
            }
            Record::Child => Route::refused(
                SessionSurfaceReason::NoResume,
                "This is a subagent's session; open the session that started it.",
            ),
            Record::Archived => Route::refused(
                SessionSurfaceReason::Ended,
                "This OpenCode session is archived.",
            ),
            Record::Missing => Route::refused(
                SessionSurfaceReason::Ended,
                "OpenCode no longer has this session.",
            ),
            Record::Unreadable => Route::refused(
                SessionSurfaceReason::Unknown,
                "Agent Relay could not confirm this session exists, and opencode -s would create a new one.",
            ),
        };
        SurfacePlan {
            terminal: Some(terminal),
            ..SurfacePlan::default()
        }
    }
}

/// The session's row in OpenCode's database. Both tables are checked:
/// `session`, as relay reads it elsewhere, and 2.x's `session_v2`, since an
/// upgraded store can hold sessions in either. Missing only when neither
/// has the row.
fn record(config: &OpenCodeConfig, id: &str) -> Record {
    if !Target::new(SessionKind::OpenCode, id).is_valid() {
        return Record::Missing;
    }
    let Some(database) = crate::relay::opencode::open_database(config) else {
        return Record::Unreadable;
    };
    let mut absent = false;
    for table in ["session", "session_v2"] {
        let sql = format!("SELECT parent_id, time_archived, directory FROM {table} WHERE id = ?1");
        let Ok(mut statement) = database.prepare(&sql) else {
            continue;
        };
        let row = statement.query_row([id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        });
        match row {
            Ok((Some(_), _, _)) => return Record::Child,
            Ok((None, Some(_), _)) => return Record::Archived,
            Ok((None, None, directory)) => return Record::TopLevel { directory },
            // An upgraded store keeps `session` beside `session_v2`: a miss
            // in one is not a miss in both.
            Err(rusqlite::Error::QueryReturnedNoRows) => absent = true,
            Err(_) => return Record::Unreadable,
        }
    }
    if absent {
        Record::Missing
    } else {
        Record::Unreadable
    }
}

#[cfg(test)]
// Fixtures use Unix absolute folders.
#[cfg(unix)]
mod tests {
    use super::*;

    const ID: &str = "ses_0123456789abAAAAAAAAAAAAAA";

    /// A database shaped like the fixture `db-session_v2-row.json`.
    fn database(
        table: &str,
        rows: &[(&str, Option<&str>, Option<i64>)],
    ) -> (tempfile::TempDir, OpenCodeConfig) {
        let home = tempfile::tempdir().unwrap();
        let config = OpenCodeConfig {
            config_dir: home.path().join("config"),
            data_dir: home.path().join("data"),
            runtime: home.path().join("runtime"),
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let db = rusqlite::Connection::open(config.data_dir.join("opencode.db")).unwrap();
        db.execute_batch(&format!(
            "create table {table} (id text primary key, parent_id text, directory text, \
             title text, time_updated integer, time_archived integer)"
        ))
        .unwrap();
        for (id, parent, archived) in rows {
            db.execute(
                &format!(
                    "insert into {table} (id, parent_id, directory, time_archived) \
                     values (?1, ?2, '/Users/example/project', ?3)"
                ),
                rusqlite::params![id, parent, archived],
            )
            .unwrap();
        }
        (home, config)
    }

    fn facet(home: &Path, opencode: OpenCodeConfig) -> OpenCodeSurface {
        OpenCodeSurface {
            executable: Some(PathBuf::from("/opt/bin/opencode")),
            opencode,
            user_home: home.to_path_buf(),
        }
    }

    fn plan(surface: &OpenCodeSurface, kind: SessionKind, discovered: bool) -> SurfacePlan {
        let target = Target::new(kind, ID);
        surface.plan(&SurfaceSession {
            target: &target,
            directory: None,
            running: false,
            discovered,
            holder: None,
            host: None,
        })
    }

    #[test]
    fn a_tui_discovery_lists_holds_its_session_until_it_closes() {
        let (home, config) = database("session", &[(ID, None, None)]);
        let surface = facet(home.path(), config);
        // Listed open but not yet reachable (started before the plugin).
        let open = plan(&surface, SessionKind::OpenCodeOpen, true);
        assert!(matches!(
            open.terminal,
            Some(Route::Unavailable(ref refusal)) if refusal.reason == SessionSurfaceReason::InUse
        ));
        let closed = plan(&surface, SessionKind::OpenCodeOpen, false);
        assert!(matches!(closed.terminal, Some(Route::Available(_))));
    }

    #[test]
    fn a_data_home_elsewhere_is_named_so_the_same_database_is_read() {
        let (home, config) = database("session", &[(ID, None, None)]);
        // The fixture's data folder is not `~/.local/share/opencode`.
        let expected = config.data_dir.parent().unwrap().display().to_string();
        let surface = facet(home.path(), config);
        match plan(&surface, SessionKind::OpenCode, false).terminal {
            Some(Route::Available(command)) => {
                assert_eq!(command.env.get("XDG_DATA_HOME"), Some(&expected))
            }
            other => panic!("expected a resume, got {other:?}"),
        }
        let default = OpenCodeConfig::from_env(&|_| None, home.path());
        assert_eq!(facet(home.path(), default).data_home_env(), BTreeMap::new());
    }

    #[test]
    fn an_upgraded_store_finds_a_session_only_session_v2_holds() {
        let (_home, config) = database("session", &[("ses_older00000000000000000000", None, None)]);
        let db = rusqlite::Connection::open(config.data_dir.join("opencode.db")).unwrap();
        db.execute_batch(
            "create table session_v2 (id text primary key, parent_id text, directory text, \
             title text, time_updated integer, time_archived integer)",
        )
        .unwrap();
        db.execute(
            "insert into session_v2 (id, directory) values (?1, '/Users/example/v2')",
            [ID],
        )
        .unwrap();
        assert_eq!(
            record(&config, ID),
            Record::TopLevel {
                directory: Some("/Users/example/v2".into())
            }
        );
        assert_eq!(
            record(&config, "ses_gone000000000000000000000"),
            Record::Missing
        );
    }

    #[test]
    fn only_a_confirmed_top_level_session_resumes() {
        let (_home, config) = database(
            "session",
            &[
                (ID, None, None),
                ("ses_child0000000000000000000", Some(ID), None),
                (
                    "ses_archived00000000000000000",
                    None,
                    Some(1_794_200_000_000),
                ),
            ],
        );
        assert_eq!(
            record(&config, ID),
            Record::TopLevel {
                directory: Some("/Users/example/project".into())
            }
        );
        assert_eq!(
            record(&config, "ses_child0000000000000000000"),
            Record::Child
        );
        assert_eq!(
            record(&config, "ses_archived00000000000000000"),
            Record::Archived
        );
        assert_eq!(
            record(&config, "ses_gone000000000000000000000"),
            Record::Missing
        );
        assert_eq!(record(&config, "not-a-session"), Record::Missing);
    }

    #[test]
    fn the_2x_table_is_read_when_the_old_one_is_absent() {
        let (_home, config) = database("session_v2", &[(ID, None, None)]);
        assert!(matches!(record(&config, ID), Record::TopLevel { .. }));
    }

    #[test]
    fn no_database_is_unknown_never_missing() {
        let home = tempfile::tempdir().unwrap();
        let config = OpenCodeConfig {
            config_dir: home.path().join("config"),
            data_dir: home.path().join("data"),
            runtime: home.path().join("runtime"),
        };
        assert_eq!(record(&config, ID), Record::Unreadable);
    }

    #[test]
    fn a_subagents_session_is_not_resumed() {
        const CHILD: &str = "ses_child0000000000000000000";
        let (home, config) = database("session", &[(ID, None, None), (CHILD, Some(ID), None)]);
        let surface = facet(home.path(), config);
        let target = Target::new(SessionKind::OpenCode, CHILD);
        let plan = surface.plan(&SurfaceSession {
            target: &target,
            directory: Some("/work"),
            running: false,
            discovered: false,
            holder: None,
            host: None,
        });
        assert!(matches!(
            plan.terminal,
            Some(Route::Unavailable(ref refusal)) if refusal.reason == SessionSurfaceReason::NoResume
        ));
    }
}
