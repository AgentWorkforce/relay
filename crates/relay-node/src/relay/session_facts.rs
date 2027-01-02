//! What discovery's background pass reads about each listed session for its
//! `sessions.list` row, and what `sessions.details` reads when asked.
//! Adapters answer for their own sessions (`harness::sessions`); git is read
//! here, from the folder, for all of them.

use crate::relay::contract::agents::{
    FileChange, FileChangeKind, SessionDetail, SessionEdits, SessionGit, SessionLink,
    SessionPermissions, SessionTask, SessionTaskStatus, SessionUsage,
};
use crate::relay::store::Target;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// One session's facts. `None` is not known; `links` of `Some(empty)` is
/// none found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionFacts {
    pub git: Option<SessionGit>,
    pub links: Option<Vec<SessionLink>>,
    pub model: Option<String>,
    /// The session that started it.
    pub parent: Option<Target>,
    pub created_at_ms: Option<i64>,
}

/// What an adapter reads of one session on request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdapterDetails {
    pub tasks: Option<Vec<SessionTask>>,
    pub permissions: Option<SessionPermissions>,
}

/// An embedding application's parsed session history, which alone knows what
/// a whole transcript adds up to. The core parses none of that itself. Both
/// may block; `None` is not known.
pub trait SessionHistory: Send + Sync + 'static {
    fn edits(&self, target: &Target) -> Option<SessionEdits>;
    fn usage(&self, target: &Target) -> Option<SessionUsage>;
}

/// Whether the adapter has anything to read for `include`.
pub fn adapter_reads(include: &[SessionDetail]) -> bool {
    include
        .iter()
        .any(|part| matches!(part, SessionDetail::Tasks | SessionDetail::Permissions))
}

/// A to-do list's items, as its agent wrote them.
pub fn tasks(items: &[Value]) -> Vec<SessionTask> {
    items
        .iter()
        .filter_map(|item| {
            let title = ["content", "subject", "step"]
                .iter()
                .find_map(|key| item[*key].as_str())?;
            Some(SessionTask {
                title: title.to_string(),
                status: match item["status"].as_str() {
                    Some("pending") => SessionTaskStatus::Pending,
                    Some("in_progress" | "in-progress") => SessionTaskStatus::InProgress,
                    Some("completed") => SessionTaskStatus::Completed,
                    _ => SessionTaskStatus::Unknown,
                },
            })
        })
        .collect()
}

/// The longest answer read. A longer one is not known rather than cut short.
const GIT_ANSWER: u64 = 2 << 20;

/// Everything uncommitted in the checkout at `root`; `None` when git is not
/// there, fails or says too much. Dropping this stops git.
pub async fn uncommitted(root: &Path, path: Option<&str>) -> Option<Vec<FileChange>> {
    use tokio::io::AsyncReadExt;
    let mut command = std::process::Command::new("git");
    crate::platform::process::hide_window(&mut command);
    crate::relay::workspace::remove_workspace_key_env(&mut command);
    // Inherited by a core started from a git hook; each would name another
    // repository than `root`.
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env_remove(name);
    }
    if let Some(path) = path {
        command.env("PATH", path);
    }
    command
        // Only looks: never takes the index lock from the agent's own git,
        // and never runs the program a repository names as its file monitor.
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-C"])
        .arg(root)
        .args(["status", "--porcelain=v1", "-z", "--no-renames"])
        .args(["--untracked-files=normal", "--ignore-submodules=dirty"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let out = child.stdout.take()?;
    let mut answer = Vec::new();
    out.take(GIT_ANSWER + 1)
        .read_to_end(&mut answer)
        .await
        .ok()?;
    if answer.len() as u64 > GIT_ANSWER {
        return None;
    }
    let done = child.wait().await.ok()?;
    done.success().then(|| changes(root, &answer))
}

/// `git status --porcelain=v1 -z --no-renames`: `XY path`, each ended by NUL.
fn changes(root: &Path, answer: &[u8]) -> Vec<FileChange> {
    answer
        .split(|byte| *byte == 0)
        .filter(|entry| entry.len() > 3)
        .map(|entry| {
            let (index, work) = (entry[0], entry[1]);
            let change = match (index, work) {
                // Both sides of a merge conflict changed it.
                (b'U', _) | (_, b'U') | (b'A', b'A') => FileChangeKind::Modified,
                (b'D', _) | (_, b'D') => FileChangeKind::Deleted,
                (b'?', _) | (b'A', _) => FileChangeKind::Created,
                (b'M' | b'T', _) | (_, b'M' | b'T') => FileChangeKind::Modified,
                _ => FileChangeKind::Unknown,
            };
            FileChange {
                path: absolute(root, &String::from_utf8_lossy(&entry[3..])),
                change,
            }
        })
        .collect()
}

/// `path`, which git writes with `/` everywhere, under `root`; a trailing
/// `/`, which marks a folder, is kept.
fn absolute(root: &Path, path: &str) -> String {
    let parts: PathBuf = path.split('/').collect();
    root.join(parts).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::process::Command;

    fn git(root: &Path, arguments: &[&str]) {
        let done = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(arguments)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    #[tokio::test]
    async fn uncommitted_lists_what_changed_and_how() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]);
        for name in ["changed", "deleted", "moved", "same"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "first"]);
        assert_eq!(uncommitted(&root, None).await, Some(Vec::new()));

        std::fs::write(root.join("changed"), "now longer").unwrap();
        std::fs::remove_file(root.join("deleted")).unwrap();
        git(&root, &["mv", "moved", "to here"]);
        std::fs::create_dir(root.join("folder")).unwrap();
        std::fs::write(root.join("folder/new"), "x").unwrap();
        let mut found: Vec<_> = uncommitted(&root, None)
            .await
            .unwrap()
            .into_iter()
            .map(|file| {
                let path = Path::new(&file.path).strip_prefix(&root).unwrap();
                (path.to_string_lossy().into_owned(), file.change)
            })
            .collect();
        found.sort_by(|left, right| left.0.cmp(&right.0));
        use FileChangeKind::*;
        assert_eq!(
            found,
            [
                ("changed".to_string(), Modified),
                ("deleted".to_string(), Deleted),
                ("folder".to_string(), Created),
                ("moved".to_string(), Deleted),
                ("to here".to_string(), Created),
            ]
        );
    }

    #[tokio::test]
    async fn a_submodule_moved_to_another_commit_is_a_change() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]);
        let point = |to: char| {
            let commit = to.to_string().repeat(40);
            let entry = format!("160000,{commit},module");
            git(&root, &["update-index", "--add", "--cacheinfo", &entry]);
        };
        point('1');
        git(&root, &["commit", "-qm", "first"]);
        std::fs::create_dir(root.join("module")).unwrap();
        assert_eq!(uncommitted(&root, None).await, Some(Vec::new()));
        point('2');
        let found = uncommitted(&root, None).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].change, FileChangeKind::Modified);
    }

    #[tokio::test]
    async fn a_folder_git_cannot_read_is_not_known_rather_than_clean() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(uncommitted(&home.path().join("gone"), None).await, None);
    }

    #[test]
    fn a_folder_keeps_its_slash_and_a_conflict_is_a_change() {
        let found = changes(Path::new("/r"), b"?? new/\0UU both\0AD gone\0");
        let found: Vec<_> = found.iter().map(|f| (&*f.path, f.change)).collect();
        assert_eq!(found[1].1, FileChangeKind::Modified);
        assert_eq!(found[2].1, FileChangeKind::Deleted);
        assert!(found[0].0.ends_with(['/', '\\']), "{found:?}");
    }

    #[test]
    fn tasks_keep_their_status_and_an_unknown_one_says_so() {
        let found = tasks(&[
            json!({"content": "a", "status": "completed"}),
            json!({"step": "b", "status": "in_progress"}),
            json!({"subject": "c", "status": "later"}),
            json!({"status": "pending"}),
        ]);
        let found: Vec<_> = found.iter().map(|t| (&*t.title, t.status)).collect();
        use SessionTaskStatus::*;
        assert_eq!(found, [("a", Completed), ("b", InProgress), ("c", Unknown)]);
    }
}
