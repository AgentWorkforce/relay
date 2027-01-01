//! Exact completed input events, independent of inferred rollout turn matches.
use super::*;
use std::sync::{LazyLock, Mutex};
use std::time::{Instant, SystemTime};

const LIMIT: u64 = 32 * 1024 * 1024;
const CACHED_FILES: usize = 32;
const MAX_INPUTS: usize = 10_000;
#[derive(Clone, PartialEq, Eq)]
struct Fingerprint {
    identity: (u64, u64),
    len: u64,
    modified: Option<SystemTime>,
}
struct Cached {
    fingerprint: Fingerprint,
    index: InputIndex,
    used: Instant,
}
static INPUTS: LazyLock<Mutex<HashMap<PathBuf, Cached>>> = LazyLock::new(Default::default);

/// Only a completed full input item in the pinned session proves consumption.
/// Cache by file incarnation/size/modification so many pending messages in one
/// session do not repeatedly read and parse the same unchanged rollout.
pub(crate) fn consumed_input(
    config: &CodexConfig,
    session: &str,
    message_id: &str,
    injected: &str,
) -> Option<String> {
    use std::io::Read;
    let path = rollout_path(config, session)?;
    let file = std::fs::File::open(&path).ok()?;
    let metadata = file.metadata().ok()?;
    let fingerprint = Fingerprint {
        identity: file_identity(&metadata),
        len: metadata.len(),
        modified: metadata.modified().ok(),
    };
    if fingerprint.len > LIMIT {
        return None;
    }
    let mut cache = INPUTS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(entry) = cache
        .get_mut(&path)
        .filter(|entry| entry.fingerprint == fingerprint)
    {
        entry.used = Instant::now();
        return entry.index.turn_for(session, message_id, injected);
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    let index = InputIndex::parse(&bytes);
    let result = index.turn_for(session, message_id, injected);
    cache_input(
        &mut cache,
        path,
        Cached {
            fingerprint,
            index,
            used: Instant::now(),
        },
    );
    result
}

fn cache_input(cache: &mut HashMap<PathBuf, Cached>, path: PathBuf, entry: Cached) {
    if cache.len() >= CACHED_FILES && !cache.contains_key(&path) {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, row)| row.used)
            .map(|(path, _)| path.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(path, entry);
}

#[derive(Default)]
struct InputIndex {
    session: Option<String>,
    invalid: bool,
    // Kind plus full-text digest; None permanently disables an ambiguous input.
    turns: HashMap<(bool, String), Option<String>>,
}
impl InputIndex {
    fn parse(bytes: &[u8]) -> Self {
        let mut index = Self::default();
        for line in bytes
            .split_inclusive(|b| *b == b'\n')
            .filter(|line| line.ends_with(b"\n"))
        {
            let Ok(row) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if row["type"] == "session_meta" {
                let Some(session) = row["payload"]["id"].as_str() else {
                    index.invalid = true;
                    break;
                };
                if index.session.as_deref().is_some_and(|old| old != session) {
                    index.invalid = true;
                    break;
                }
                index.session = Some(session.into());
            }
            if index.session.is_none()
                || row["type"] != "event_msg"
                || row["payload"]["type"] != "item_completed"
            {
                continue;
            }
            let payload = &row["payload"];
            if payload
                .get("thread_id")
                .is_some_and(|id| id.as_str() != index.session.as_deref())
            {
                index.invalid = true;
                break;
            }
            let item = &payload["item"];
            let (hook, parts) = match item["type"].as_str() {
                Some("UserMessage") => (false, item["content"].as_array()),
                Some("HookPrompt") => (true, item["fragments"].as_array()),
                _ => continue,
            };
            let Some(parts) = parts.filter(|parts| parts.len() == 1) else {
                continue;
            };
            let Some(text) = parts[0]["text"].as_str().map(super::without_t3_tool_notice) else {
                continue;
            };
            let key = (hook, crate::relay::native_consumption::text_digest(text));
            let turn = payload["turn_id"]
                .as_str()
                .filter(|turn| !turn.trim().is_empty())
                .map(str::to_string);
            index
                .turns
                .entry(key)
                .and_modify(|old| {
                    if *old != turn {
                        *old = None;
                    }
                })
                .or_insert(turn);
            if index.turns.len() > MAX_INPUTS {
                index.invalid = true;
                index.turns.clear();
                break;
            }
        }
        index
    }
    fn turn_for(&self, session: &str, message: &str, injected: &str) -> Option<String> {
        if self.invalid
            || self.session.as_deref() != Some(session)
            || MessageRef::in_text(injected).as_deref() != Some(&MessageRef::of(message))
        {
            return None;
        }
        let framed = crate::relay::codex::turn_hook::framed_with_note(
            injected,
            crate::relay::codex::compact::PEER_AUTHORITY_NOTE,
        );
        // A hook prompt a core framed before the note's last change, then
        // read after an upgrade, still proves its turn.
        let framed_before = crate::relay::codex::turn_hook::framed_with_note(
            injected,
            crate::relay::codex::compact::PREVIOUS_PEER_AUTHORITY_NOTE,
        );
        let mut found: Option<String> = None;
        for (hook, text) in [
            (false, injected),
            (true, framed.as_str()),
            (true, framed_before.as_str()),
        ] {
            let Some(turn) = self
                .turns
                .get(&(hook, crate::relay::native_consumption::text_digest(text)))
            else {
                continue;
            };
            let turn = turn.as_ref()?;
            if found.as_ref().is_some_and(|old| old != turn) {
                return None;
            }
            found = Some(turn.clone());
        }
        found
    }
}

#[cfg(test)]
fn input_turn(bytes: &[u8], session: &str, message_id: &str, injected: &str) -> Option<String> {
    InputIndex::parse(bytes).turn_for(session, message_id, injected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn overflow_keeps_hot_indexes_and_replaces_only_one_cold_file() {
        let mut cache = HashMap::new();
        let now = Instant::now();
        let entry = |used| Cached {
            fingerprint: Fingerprint {
                identity: (0, 0),
                len: 0,
                modified: None,
            },
            index: InputIndex::default(),
            used,
        };
        for n in 0..CACHED_FILES {
            cache_input(&mut cache, PathBuf::from(n.to_string()), entry(now));
        }
        cache.get_mut(&PathBuf::from("0")).unwrap().used = now - std::time::Duration::from_secs(1);
        cache_input(&mut cache, PathBuf::from("overflow"), entry(now));
        assert_eq!(cache.len(), CACHED_FILES);
        assert!(!cache.contains_key(&PathBuf::from("0")));
        assert!(cache.contains_key(&PathBuf::from("1")));
        cache_input(&mut cache, PathBuf::from("1"), entry(now));
        assert_eq!(
            cache.len(),
            CACHED_FILES,
            "refreshing a file evicts nothing"
        );
    }
    fn fixture(kind: &str, session: &str, turn: &str, text: &str) -> Vec<u8> {
        let field = if kind == "HookPrompt" {
            "fragments"
        } else {
            "content"
        };
        let mut item = json!({"type":kind});
        let text = if kind == "HookPrompt" {
            crate::relay::codex::turn_hook::framed_with_note(
                text,
                crate::relay::codex::compact::PEER_AUTHORITY_NOTE,
            )
        } else {
            text.to_string()
        };
        item[field] = json!([{"type":"text","text":text}]);
        format!("{}\n{}\n", json!({"type":"session_meta","payload":{"id":session}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":turn,"item":item}})).into_bytes()
    }
    #[test]
    fn a_hook_prompt_framed_with_the_previous_peer_note_still_proves_its_turn() {
        use crate::relay::codex::compact::PREVIOUS_PEER_AUTHORITY_NOTE;
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nexact body",
            MessageRef::of("message")
        );
        let framed =
            crate::relay::codex::turn_hook::framed_with_note(&text, PREVIOUS_PEER_AUTHORITY_NOTE);
        let mut item = json!({"type": "HookPrompt"});
        item["fragments"] = json!([{"type": "text", "text": framed}]);
        let bytes = format!(
            "{}\n{}\n",
            json!({"type":"session_meta","payload":{"id":"session"}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"turn","item":item}})
        )
        .into_bytes();
        assert_eq!(
            input_turn(&bytes, "session", "message", &text).as_deref(),
            Some("turn")
        );
        assert_ne!(
            PREVIOUS_PEER_AUTHORITY_NOTE,
            crate::relay::codex::compact::PEER_AUTHORITY_NOTE
        );
    }

    #[test]
    fn completed_full_input_is_bound_to_session_message_and_turn() {
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nexact body",
            MessageRef::of("message")
        );
        for kind in ["UserMessage", "HookPrompt"] {
            let bytes = fixture(kind, "session", "turn", &text);
            assert_eq!(
                input_turn(&bytes, "session", "message", &text).as_deref(),
                Some("turn")
            );
            assert!(input_turn(&bytes, "foreign", "message", &text).is_none());
            assert!(input_turn(&bytes, "session", "other-message", &text).is_none());
            assert!(
                input_turn(&bytes, "session", "message", &(text.clone() + " altered")).is_none()
            );
            assert!(input_turn(&bytes[..bytes.len() - 1], "session", "message", &text).is_none());
            let mut ambiguous = bytes.clone();
            ambiguous.extend(fixture(kind, "session", "other-turn", &text));
            assert!(input_turn(&ambiguous, "session", "message", &text).is_none());
            assert!(input_turn(
                &fixture(kind, "session", "", &text),
                "session",
                "message",
                &text
            )
            .is_none());
        }
    }
    #[test]
    fn t3_full_input_accepts_only_the_known_leading_tool_notice() {
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nbody",
            MessageRef::of("message")
        );
        let wrapped = format!("[T3 Code: this message came through T3 Code's tools, not from the user typing in this chat.]\n\n{text}");
        assert_eq!(
            input_turn(
                &fixture("UserMessage", "session", "turn", &wrapped),
                "session",
                "message",
                &text
            )
            .as_deref(),
            Some("turn")
        );
        assert!(input_turn(
            &fixture(
                "UserMessage",
                "session",
                "turn",
                &format!("unknown notice\n{text}")
            ),
            "session",
            "message",
            &text
        )
        .is_none());
    }

    #[test]
    fn file_cache_observes_late_appends_and_replaced_rollouts() {
        use std::io::Write;
        let home = tempfile::tempdir().unwrap();
        let config = CodexConfig {
            home: home.path().into(),
            sqlite_home: home.path().into(),
            startup_executable: None,
            executable: None,
            ipc_socket: home.path().join("unused.sock"),
        };
        let session = "01a0e91e-da81-7632-8367-789d27af58bd";
        let directory = home.path().join("sessions/2026/12/16");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("rollout-2026-12-16T08-00-00-{session}.jsonl"));
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nbody",
            MessageRef::of("message")
        );
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({"type":"session_meta","payload":{"id":session}})
            ),
        )
        .unwrap();
        assert!(consumed_input(&config, session, "message", &text).is_none());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&fixture("UserMessage", session, "turn", &text))
            .unwrap();
        assert_eq!(
            consumed_input(&config, session, "message", &text).as_deref(),
            Some("turn")
        );
        assert_eq!(
            consumed_input(&config, session, "message", &text).as_deref(),
            Some("turn")
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&fixture("UserMessage", session, "different-turn", &text))
            .unwrap();
        assert!(consumed_input(&config, session, "message", &text).is_none());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, fixture("UserMessage", session, "fresh-turn", &text)).unwrap();
        assert_eq!(
            consumed_input(&config, session, "message", &text).as_deref(),
            Some("fresh-turn")
        );
    }

    #[test]
    fn completed_input_rejects_partial_items_and_foreign_event_sessions() {
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nbody",
            MessageRef::of("message")
        );
        let bytes = fixture("UserMessage", "session", "turn", &text);
        let rows: Vec<Value> = bytes
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        let mut wrong = rows.clone();
        wrong[1]["payload"]["thread_id"] = json!("foreign");
        let encode = |rows: Vec<Value>| {
            rows.into_iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>()
        };
        assert!(input_turn(encode(wrong).as_bytes(), "session", "message", &text).is_none());
        let mut multipart = rows.clone();
        multipart[1]["payload"]["item"]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"text","text":"extra input"}));
        assert!(input_turn(encode(multipart).as_bytes(), "session", "message", &text).is_none());
        let mut foreign_meta = rows;
        foreign_meta.push(json!({"type":"session_meta","payload":{"id":"foreign"}}));
        assert!(input_turn(encode(foreign_meta).as_bytes(), "session", "message", &text).is_none());
    }

    #[test]
    fn separate_worker_home_is_unknown_to_the_configured_local_store() {
        let local = tempfile::tempdir().unwrap();
        let worker = tempfile::tempdir().unwrap();
        let config = |home: &std::path::Path| CodexConfig {
            home: home.into(),
            sqlite_home: home.into(),
            startup_executable: None,
            executable: None,
            ipc_socket: home.join("unused.sock"),
        };
        let session = "01a0e91e-da81-7632-8367-789d27af58bd";
        let directory = worker.path().join("sessions/2026/12/16");
        std::fs::create_dir_all(&directory).unwrap();
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nbody",
            MessageRef::of("message")
        );
        std::fs::write(
            directory.join(format!("rollout-2026-12-16T08-00-00-{session}.jsonl")),
            fixture("UserMessage", session, "worker-turn", &text),
        )
        .unwrap();
        assert!(
            consumed_input(&config(local.path()), session, "message", &text).is_none(),
            "a later or foreign worker home must never be guessed for an original local binding"
        );
        assert_eq!(
            consumed_input(&config(worker.path()), session, "message", &text).as_deref(),
            Some("worker-turn")
        );
    }

    #[test]
    fn acceptance_history_output_and_queue_activity_are_not_reads() {
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nbody",
            MessageRef::of("message")
        );
        let mut bytes = fixture("AgentMessage", "session", "turn", &text);
        for row in [
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"text":text}]}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
            json!({"type":"queue-operation","operation":"dequeue","sessionId":"session"}),
        ] {
            bytes.extend(format!("{row}\n").bytes());
        }
        assert!(input_turn(&bytes, "session", "message", &text).is_none());
    }
}
