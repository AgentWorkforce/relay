//! A Grok session's surfaces (`SurfaceFacet`). Grok is a CLI only: no desktop
//! app, URL scheme or deep link is known, so it offers no app option.
//!
//! `grok --resume <id>` resumes a session in a terminal. No Grok version
//! was exercised natively (relay-app `session-navigation`, facts-grok), so
//! the resume is offered only on positive evidence: the session's own
//! directory in Grok's store (`sessions/<encoded cwd>/<id>/summary.json`),
//! run in that folder, and never for a subagent's session.

use super::{
    executable_argv, in_use, ResumeCommand, Route, SurfaceFacet, SurfacePlan, SurfaceSession,
};
use crate::relay::contract::agents::SessionSurfaceReason;
use crate::relay::grok::GrokConfig;
use crate::relay::harness::grok::{find_executable, DESCRIPTOR};
use crate::relay::harness::HarnessContext;
use crate::relay::process::ProcessTable;
use crate::relay::store::{is_uuid, SessionKind, Target};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The most of `summary.json` read.
const SUMMARY_LIMIT: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Record {
    Session,
    Subagent,
    Missing,
    Unreadable,
}

/// Grok's facet: its executable, its home, and the processes its
/// `active_sessions.json` records are checked against.
pub(crate) struct GrokSurface {
    pub executable: Option<PathBuf>,
    pub grok: GrokConfig,
    pub table: Arc<dyn ProcessTable>,
    pub uid: u32,
    /// The user's home folder, whose `.grok` is Grok's default home.
    pub user_home: PathBuf,
}

/// Grok's facet on `cx` (`Registration::surface`).
pub(crate) fn facet(cx: &HarnessContext) -> Arc<dyn SurfaceFacet> {
    let grok = GrokConfig::from_env(&|key| cx.var(key), &cx.home);
    Arc::new(GrokSurface {
        executable: find_executable(cx.var("PATH").as_deref(), &grok.home),
        grok,
        table: cx.table.clone(),
        uid: cx.uid,
        user_home: cx.home.clone(),
    })
}

impl SurfaceFacet for GrokSurface {
    fn handles(&self, target: &Target) -> bool {
        matches!(target.kind, SessionKind::Grok | SessionKind::GrokOpen)
    }

    fn plan(&self, session: &SurfaceSession<'_>) -> SurfacePlan {
        let id = &session.target.id;
        let active = crate::relay::grok::active_sessions(&self.grok, self.table.as_ref(), self.uid)
            .iter()
            .any(|active| active.session_id.eq_ignore_ascii_case(id));
        if session.running || active {
            return SurfacePlan {
                terminal: Some(in_use(DESCRIPTOR.label)),
                ..SurfacePlan::default()
            };
        }
        // Discovery's folder, else the one Grok's saved summary names: a
        // closed session leaves discovery but keeps its summary.
        let saved = || {
            crate::relay::harness::grok::fork::saved_directory(&self.grok.home, id)
                .and_then(|path| path.to_str().map(str::to_string))
        };
        let Some(cwd) = session
            .directory
            .filter(|d| Path::new(d).is_absolute())
            .map(str::to_string)
            .or_else(saved)
        else {
            return SurfacePlan::refused(
                SessionSurfaceReason::Unknown,
                "Grok keeps sessions by folder, and Agent Relay does not know this one's.",
            );
        };
        let cwd = cwd.as_str();
        let terminal = match record(&self.grok, cwd, id) {
            Record::Session => Route::Available(ResumeCommand {
                argv: vec![
                    executable_argv(self.executable.as_deref(), "grok"),
                    "--resume".into(),
                    id.clone(),
                ],
                directory: Some(PathBuf::from(cwd)),
                env: self.home_env(),
            }),
            Record::Subagent => Route::refused(
                SessionSurfaceReason::NoResume,
                "This is a subagent's session; open the session that started it.",
            ),
            Record::Missing => Route::refused(
                SessionSurfaceReason::Ended,
                "Grok no longer has this session.",
            ),
            Record::Unreadable => Route::refused(
                SessionSurfaceReason::Unknown,
                "Agent Relay could not read this session's record in Grok.",
            ),
        };
        SurfacePlan {
            terminal: Some(terminal),
            ..SurfacePlan::default()
        }
    }
}

impl GrokSurface {
    /// `GROK_HOME`, when Grok's home is not the default `~/.grok` (another
    /// folder named `.grok` included).
    fn home_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if self.grok.home != self.user_home.join(".grok") {
            if let Some(home) = self.grok.home.to_str() {
                env.insert("GROK_HOME".to_string(), home.to_string());
            }
        }
        env
    }
}

/// What Grok's store records for `id` in `cwd`.
fn record(config: &GrokConfig, cwd: &str, id: &str) -> Record {
    if !is_uuid(id) {
        return Record::Missing;
    }
    let summary = config.session_dir(cwd, id).join("summary.json");
    let metadata = match summary.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Record::Missing,
        // Not readable is not gone: a folder Relay may not open.
        Err(_) => return Record::Unreadable,
    };
    if !metadata.is_file() || metadata.len() > SUMMARY_LIMIT {
        return Record::Unreadable;
    }
    let Some(value) = std::fs::read(&summary)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        return Record::Unreadable;
    };
    // A summary naming another session or folder is not this one's.
    let info = &value["info"];
    if info["id"]
        .as_str()
        .is_some_and(|other| !other.eq_ignore_ascii_case(id))
        || info["cwd"].as_str().is_some_and(|other| other != cwd)
    {
        return Record::Unreadable;
    }
    if value["session_kind"] == "subagent" {
        Record::Subagent
    } else {
        Record::Session
    }
}

#[cfg(test)]
// Fixtures use Unix absolute folders.
#[cfg(unix)]
mod tests {
    use super::*;

    const ID: &str = "0b5a3c1e-1111-4222-8333-444455556666";
    const CWD: &str = "/Users/example/code/project";

    fn store(summary: Option<serde_json::Value>) -> (tempfile::TempDir, GrokConfig) {
        let home = tempfile::tempdir().unwrap();
        let config = GrokConfig {
            home: home.path().join(".grok"),
        };
        if let Some(summary) = summary {
            let dir = config.session_dir(CWD, ID);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("summary.json"), summary.to_string()).unwrap();
        }
        (home, config)
    }

    /// The fixture `summary.json`.
    fn summary(kind: Option<&str>) -> serde_json::Value {
        let mut value = serde_json::json!({
            "info": {"id": ID, "cwd": CWD},
            "created_at": "2026-11-10T07:50:00Z",
            "updated_at": "2026-11-10T07:52:00Z",
            "current_model_id": "grok-code-fast-1"
        });
        if let Some(kind) = kind {
            value["session_kind"] = kind.into();
        }
        value
    }

    #[test]
    fn a_recorded_session_resumes_and_a_subagent_does_not() {
        let (_home, config) = store(Some(summary(None)));
        assert_eq!(record(&config, CWD, ID), Record::Session);
        let (_home, config) = store(Some(summary(Some("subagent"))));
        assert_eq!(record(&config, CWD, ID), Record::Subagent);
    }

    #[test]
    fn a_missing_or_foreign_record_never_resumes() {
        let (_home, config) = store(None);
        assert_eq!(record(&config, CWD, ID), Record::Missing);
        assert_eq!(record(&config, CWD, "../escape"), Record::Missing);
        let mut other = summary(None);
        other["info"]["cwd"] = "/elsewhere".into();
        let (_home, config) = store(Some(other));
        assert_eq!(record(&config, CWD, ID), Record::Unreadable);
    }

    fn facet(user_home: &Path, grok: GrokConfig) -> GrokSurface {
        GrokSurface {
            executable: Some(PathBuf::from("/opt/bin/grok")),
            grok,
            table: Arc::new(crate::relay::process::FakeProcesses::default()),
            uid: 501,
            user_home: user_home.to_path_buf(),
        }
    }

    #[test]
    fn a_home_other_than_the_default_is_named_to_the_resumed_process() {
        let user = Path::new("/Users/example");
        let named = |home: &str| {
            facet(
                user,
                GrokConfig {
                    home: PathBuf::from(home),
                },
            )
            .home_env()
            .get("GROK_HOME")
            .cloned()
        };
        assert_eq!(named("/Users/example/.grok"), None);
        assert_eq!(
            named("/accounts/grok-work").as_deref(),
            Some("/accounts/grok-work")
        );
        // Another folder named `.grok` is still not the default.
        assert_eq!(
            named("/accounts/work/.grok").as_deref(),
            Some("/accounts/work/.grok")
        );
    }

    #[test]
    fn a_closed_session_resumes_in_the_folder_its_summary_saved() {
        let (home, config) = store(Some(summary(None)));
        let target = Target::new(SessionKind::Grok, ID);
        let plan = facet(home.path(), config).plan(&SurfaceSession {
            target: &target,
            directory: None,
            running: false,
            discovered: false,
            holder: None,
            host: None,
        });
        match plan.terminal {
            Some(Route::Available(command)) => {
                assert_eq!(command.directory, Some(PathBuf::from(CWD)));
                assert_eq!(command.env, BTreeMap::new());
            }
            other => panic!("expected a resume, got {other:?}"),
        }
    }
}
