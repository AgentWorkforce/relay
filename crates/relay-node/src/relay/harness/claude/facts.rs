//! What a Claude Code session's transcript says about it beyond its state.
//! The transcript is read once, then only what was appended: a link can be
//! anywhere in it.

use super::runtimes::valid_desktop_key;
use crate::relay::contract::agents::{SessionLink, SessionLinkKind, SessionLinkRole};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// What a transcript said up to `offset`.
#[derive(Clone, Debug, Default)]
pub(super) struct Transcript {
    offset: u64,
    pub(super) created_at_ms: Option<i64>,
    pub(super) model: Option<String>,
    /// Its permission mode, in Claude Code's words.
    pub(super) permission_mode: Option<String>,
    /// Pull requests it linked, in order.
    linked: Vec<String>,
    /// Those its own `gh pr create` printed.
    created: BTreeSet<String>,
    /// `gh pr create` calls whose result was not read yet.
    creating: BTreeSet<String>,
}

/// What was read of each listed session's transcript ([`keep_only`]).
static TRANSCRIPTS: LazyLock<Mutex<HashMap<PathBuf, Transcript>>> = LazyLock::new(Default::default);

impl Transcript {
    /// What the transcript at `path` says now; `None` when it cannot be read.
    pub(super) fn read(path: &Path) -> Option<Transcript> {
        let known = || TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
        // Not held while reading: a first read can be long. Two readers at
        // once both read, and agree.
        let mut transcript = known().get(path).cloned().unwrap_or_default();
        let length = std::fs::metadata(path).ok()?.len();
        if length == transcript.offset && length > 0 {
            return Some(transcript);
        }
        // A shorter file is a new one.
        if length < transcript.offset {
            transcript = Transcript::default();
        }
        transcript.read_on(path)?;
        known().insert(path.to_path_buf(), transcript.clone());
        Some(transcript)
    }

    fn read_on(&mut self, path: &Path) -> Option<()> {
        let mut file = std::fs::File::open(path).ok()?;
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut file = BufReader::with_capacity(1 << 16, file);
        let mut line = Vec::new();
        let mut latest = String::new();
        loop {
            line.clear();
            file.read_until(b'\n', &mut line).ok()?;
            // A line still being written is read once it is complete.
            if line.last() != Some(&b'\n') {
                break;
            }
            self.offset += line.len() as u64;
            if let Ok(text) = std::str::from_utf8(&line) {
                self.line(text, &mut latest);
            }
        }
        let model = serde_json::from_str::<Value>(&latest).ok();
        if let Some(model) = model.as_ref().and_then(|v| v["message"]["model"].as_str()) {
            self.model = Some(model.to_string());
        }
        Some(())
    }

    /// Most lines are model output and tool results, often large: only one
    /// that can say something is parsed. `latest` is left at the last line
    /// that names a model, so only that one is.
    fn line(&mut self, text: &str, latest: &mut String) {
        if text.contains(r#""type":"assistant""#)
            && text.contains(r#""model":""#)
            // A subagent's, or Claude Code's own notice.
            && !text.contains(r#""isSidechain":true"#)
            && !text.contains(r#""model":"<synthetic>""#)
        {
            latest.clear();
            latest.push_str(text);
        }
        // A forked session's transcript opens with its original's lines.
        let own = !text.contains(r#""forkedFrom""#);
        let dates = own && self.created_at_ms.is_none() && text.contains(r#""timestamp""#);
        let links = text.contains(r#""pr-link""#);
        let permits = text.contains(r#""permissionMode""#);
        let creates = own && text.contains("gh pr create");
        let created = !self.creating.is_empty() && text.contains(r#""tool_result""#);
        if !(dates || links || permits || creates || created) {
            return;
        }
        let Ok(line) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if dates {
            self.created_at_ms = line["timestamp"]
                .as_str()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.timestamp_millis());
        }
        if let Some(mode) = line["permissionMode"].as_str() {
            self.permission_mode = Some(mode.to_string());
        }
        if line["type"] == "pr-link" {
            if let Some(url) = line["prUrl"].as_str().filter(|url| is_pull_request(url)) {
                if !self.linked.iter().any(|known| known == url) {
                    self.linked.push(url.to_string());
                }
            }
        }
        for block in line["message"]["content"].as_array().into_iter().flatten() {
            if creates
                && block["type"] == "tool_use"
                && block["input"]["command"]
                    .as_str()
                    .is_some_and(creates_pull_request)
            {
                self.creating
                    .extend(block["id"].as_str().map(str::to_string));
            }
            if block["type"] == "tool_result"
                && block["tool_use_id"]
                    .as_str()
                    .is_some_and(|id| self.creating.remove(id))
                && block["is_error"] != true
            {
                self.created.extend(created_url(&block["content"]));
            }
        }
    }

    pub(super) fn links(&self) -> Vec<SessionLink> {
        let unlinked = self.created.iter().filter(|url| !self.linked.contains(url));
        self.linked
            .iter()
            .chain(unlinked)
            .map(|url| SessionLink {
                kind: SessionLinkKind::PullRequest,
                url: url.clone(),
                role: self
                    .created
                    .contains(url)
                    .then_some(SessionLinkRole::Creator),
            })
            .collect()
    }
}

/// Forgets every transcript but those `listed`: reading one again is slow.
pub(super) fn keep_only(listed: &BTreeSet<PathBuf>) {
    let mut known = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
    known.retain(|path, _| listed.contains(path));
}

/// Whether what `command` prints is what its `gh pr create` prints: that runs
/// (it is not text in an argument), and no other `gh pr` can have printed a
/// link instead.
fn creates_pull_request(command: &str) -> bool {
    let mut uses = command.match_indices("gh pr ");
    let (Some((at, _)), None) = (uses.next(), uses.next()) else {
        return false;
    };
    let before = command[..at].trim_end_matches([' ', '\t']);
    command[at..].starts_with("gh pr create")
        && !command.contains("||")
        && (before.is_empty() || before.ends_with(['\n', ';', '&', '(']))
}

/// The pull request a successful `gh pr create` printed: the only one in its
/// output, as a command that did more may have listed others.
fn created_url(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    if text.contains("already exists") {
        return None;
    }
    let found: BTreeSet<&str> = text
        .split_whitespace()
        .filter(|word| is_pull_request(word))
        .collect();
    match Vec::from_iter(found)[..] {
        [url] => Some(url.to_string()),
        _ => None,
    }
}

/// `https://<host>/<owner>/<repository>/pull/<number>`.
fn is_pull_request(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    matches!(parts[..], [host, owner, name, "pull", number]
        if url.len() <= 512
            && ![host, owner, name].contains(&"")
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit()))
}

/// How long the desktop app's records are kept: reading them opens one file
/// per chat.
const PARENTS_FOR: Duration = Duration::from_secs(60);

type Parents = (PathBuf, Instant, HashMap<String, String>);
static PARENTS: LazyLock<Mutex<Option<Parents>>> = LazyLock::new(Default::default);

/// The session that started `id` in Claude's desktop app, whose records are
/// under `root`.
pub(super) fn desktop_parent(root: &Path, id: &str) -> Option<String> {
    let mut known = PARENTS.lock().unwrap_or_else(|e| e.into_inner());
    if !known
        .as_ref()
        .is_some_and(|(of, at, _)| of == root && at.elapsed() < PARENTS_FOR)
    {
        *known = Some((root.to_path_buf(), Instant::now(), desktop_parents(root)));
    }
    known.as_ref()?.2.get(id).cloned()
}

/// Every chat the app started from another, by Claude Code's own ids.
fn desktop_parents(root: &Path) -> HashMap<String, String> {
    let entries = |folder: &Path| {
        let read = std::fs::read_dir(folder).into_iter().flatten().flatten();
        read.map(|entry| entry.path()).collect::<Vec<_>>()
    };
    let files = entries(root)
        .into_iter()
        .flat_map(|organization| entries(&organization))
        .flat_map(|account| entries(&account))
        .filter(|file| file.extension().is_some_and(|kind| kind == "json"));
    let (mut native, mut from) = (HashMap::new(), Vec::new());
    for file in files {
        if !file
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() <= 1 << 20)
        {
            continue;
        }
        let Some(chat) = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            continue;
        };
        let (Some(key), Some(id)) = (chat["sessionId"].as_str(), chat["cliSessionId"].as_str())
        else {
            continue;
        };
        native.insert(key.to_string(), id.to_string());
        if let Some(parent) = chat["spawnedFrom"]["sessionId"]
            .as_str()
            .filter(|key| valid_desktop_key(key))
        {
            from.push((id.to_string(), parent.to_string()));
        }
    }
    from.into_iter()
        .filter_map(|(id, parent)| Some((id, native.get(&parent)?.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    const MINE: &str = "https://github.com/acme/shop/pull/412";
    const OTHER: &str = "https://github.com/acme/shop/pull/398";

    fn append(path: &Path, lines: &[Value]) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    fn create(id: &str) -> Value {
        json!({"type": "assistant", "message": {"model": "claude-a", "content": [
            {"type": "tool_use", "id": id, "name": "Bash",
             "input": {"command": "git push && gh pr create --fill"}}]}})
    }

    fn result(id: &str, text: &str, failed: bool) -> Value {
        json!({"type": "user", "message": {"content": [{"type": "tool_result",
            "tool_use_id": id, "content": text, "is_error": failed}]}})
    }

    fn link(url: &str) -> Value {
        json!({"type": "pr-link", "prUrl": url})
    }

    fn roles(transcript: &Transcript) -> Vec<(String, bool)> {
        let links = transcript.links().into_iter();
        links.map(|l| (l.url, l.role.is_some())).collect()
    }

    #[test]
    fn only_a_pull_request_the_session_opened_has_it_as_creator() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("t.jsonl");
        append(
            &path,
            &[
                json!({"type": "queue-operation", "timestamp": "2027-01-01T00:00:01.500Z"}),
                json!({"type": "permission-mode", "permissionMode": "default"}),
                link(OTHER),
                create("one"),
            ],
        );
        let first = Transcript::read(&path).unwrap();
        assert_eq!(first.created_at_ms, Some(1_798_761_601_500));
        assert_eq!(roles(&first), [(OTHER.to_string(), false)]);

        // Its result comes in a later read.
        append(
            &path,
            &[
                result("one", &format!("Creating\n{MINE}\n"), false),
                link(MINE),
                link(MINE),
                json!({"type": "user", "permissionMode": "auto", "message": {"content": "x"}}),
                json!({"type": "assistant", "message": {"model": "claude-b", "content": []}}),
                json!({"type": "assistant", "isSidechain": true, "message": {"model": "sub"}}),
                json!({"type": "assistant", "message": {"model": "<synthetic>"}}),
            ],
        );
        let second = Transcript::read(&path).unwrap();
        assert_eq!(
            roles(&second),
            [(OTHER.to_string(), false), (MINE.to_string(), true)]
        );
        assert_eq!(second.model.as_deref(), Some("claude-b"));
        assert_eq!(second.permission_mode.as_deref(), Some("auto"));
    }

    #[test]
    fn a_failed_copied_or_ambiguous_create_opens_nothing() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("t.jsonl");
        let mut copied = create("copied");
        copied["forkedFrom"] = json!({"sessionId": "x"});
        append(
            &path,
            &[
                create("failed"),
                result("failed", MINE, true),
                create("exists"),
                result("exists", &format!("already exists:\n{MINE}"), false),
                create("several"),
                result("several", &format!("{MINE}\n{OTHER}"), false),
                copied,
                result("copied", MINE, false),
            ],
        );
        assert_eq!(roles(&Transcript::read(&path).unwrap()), []);
    }

    #[test]
    fn only_a_command_that_runs_gh_pr_create_creates() {
        for command in [
            "gh pr create --fill",
            "git push && gh pr create --title x",
            "git push\n  gh pr create",
            "url=$(gh pr create --fill)",
        ] {
            assert!(creates_pull_request(command), "{command}");
        }
        for command in [
            "gh pr edit 12 --body 'made by gh pr create'",
            "gh pr create 2>/dev/null || echo known",
            "gh pr create; gh pr view --json url",
            "gh pr view 12",
            "echo gh pr create",
        ] {
            assert!(!creates_pull_request(command), "{command}");
        }
    }

    #[test]
    fn a_forked_session_began_when_it_was_forked() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("t.jsonl");
        append(
            &path,
            &[
                json!({"timestamp": "2026-12-01T00:00:00.000Z", "forkedFrom": {"sessionId": "x"}}),
                json!({"timestamp": "2027-01-01T00:00:01.500Z"}),
            ],
        );
        let forked = Transcript::read(&path).unwrap();
        assert_eq!(forked.created_at_ms, Some(1_798_761_601_500));
    }

    #[test]
    fn a_line_being_written_waits_and_a_replaced_file_starts_over() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("t.jsonl");
        let line = link(MINE).to_string();
        std::fs::write(&path, &line[..20]).unwrap();
        assert_eq!(roles(&Transcript::read(&path).unwrap()), []);
        std::fs::write(&path, format!("{line}\n")).unwrap();
        assert_eq!(roles(&Transcript::read(&path).unwrap()).len(), 1);
        std::fs::write(&path, "{}\n").unwrap();
        assert_eq!(roles(&Transcript::read(&path).unwrap()), []);
    }

    #[test]
    fn a_link_that_is_no_pull_request_is_left_out() {
        for url in [
            "http://github.com/a/b/pull/1",
            "https://github.com/a/b/issues/1",
            "https://github.com/a/b/pull/",
            "https://github.com/a/b/pull/1/files",
            "https://github.com//b/pull/1",
        ] {
            assert!(!is_pull_request(url), "{url}");
        }
        assert!(is_pull_request("https://git.example.com/a/b/pull/1"));
    }

    #[test]
    fn a_desktop_chat_names_the_chat_that_started_it() {
        let root = tempfile::tempdir().unwrap();
        let account = root.path().join("org/account");
        std::fs::create_dir_all(&account).unwrap();
        for (file, chat) in [
            ("a", json!({"sessionId": "local_a", "cliSessionId": "A"})),
            (
                "b",
                json!({"sessionId": "local_b", "cliSessionId": "B",
                "spawnedFrom": {"sessionId": "local_a"}}),
            ),
            (
                "c",
                json!({"sessionId": "local_c", "cliSessionId": "C",
                "spawnedFrom": {"sessionId": "local_gone"}}),
            ),
        ] {
            std::fs::write(account.join(format!("{file}.json")), chat.to_string()).unwrap();
        }
        assert_eq!(
            desktop_parents(root.path()),
            HashMap::from([("B".to_string(), "A".to_string())])
        );
    }
}
