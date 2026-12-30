//! Conversation summary database reading, subagent classification, and URI decoding.

use super::super::{proof, AntigravityConfig, Host};
use crate::relay::store::is_uuid;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io;
use std::time::Duration;

#[derive(Default)]
pub(super) struct Summary {
    pub(super) title: Option<String>,
    pub(super) directory: Option<String>,
    pub(super) updated_at_ms: Option<i64>,
    pub(super) is_subagent: bool,
}

fn has_last_modified_time_column(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM pragma_table_info('conversation_summaries') WHERE name = 'last_modified_time'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn parse_summary_timestamp_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.len() > 10 && trimmed.as_bytes()[10] == b' ' {
        format!("{}T{}", &trimmed[..10], &trimmed[11..])
    } else {
        trimmed.to_owned()
    };
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn summary_from_row(
    title: &str,
    workspace_uris: &str,
    parent: &str,
    last_modified_time: &str,
) -> Summary {
    Summary {
        title: non_blank(title),
        directory: first_workspace_dir(workspace_uris),
        updated_at_ms: parse_summary_timestamp_ms(last_modified_time),
        is_subagent: !parent.trim().is_empty(),
    }
}

/// Opens `conversation_summaries.db` read-only. Returns `Ok(None)` when absent,
/// `Err(())` when present/uninspectable and unreadable.
fn open_summaries_db(config: &AntigravityConfig, host: Host) -> Result<Option<Connection>, ()> {
    let db = config.summaries_db_of(host);
    match std::fs::metadata(&db) {
        Ok(meta) if meta.is_file() => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(_) | Err(_) => return Err(()),
    }
    let conn =
        Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|_| ())?;
    let _ = conn.busy_timeout(Duration::from_millis(500));
    Ok(Some(conn))
}

pub(super) fn read_summaries(
    config: &AntigravityConfig,
    host: Host,
) -> Option<HashMap<String, Summary>> {
    let Some(conn) = open_summaries_db(config, host).ok()? else {
        return Some(HashMap::new());
    };
    let query = if has_last_modified_time_column(&conn) {
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, COALESCE(CAST(last_modified_time AS TEXT), '') FROM conversation_summaries"
    } else {
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, '' FROM conversation_summaries"
    };
    let mut stmt = conn.prepare(query).ok()?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .ok()?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, title, workspace_uris, parent, last_modified_time) = row.ok()?;
        out.insert(
            id,
            summary_from_row(&title, &workspace_uris, &parent, &last_modified_time),
        );
    }
    Some(out)
}

/// Returns `None` if `conversation_summaries.db` exists on disk (or its
/// metadata cannot be inspected) and cannot be read (fail closed so subagents
/// are not exposed), `Some(None)` if the DB is absent or no row exists for
/// `sid`, or `Some(Some(summary))` if found.
pub(super) fn read_summary(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
) -> Option<Option<Summary>> {
    let Some(conn) = open_summaries_db(config, host).ok()? else {
        return Some(None);
    };
    let query = if has_last_modified_time_column(&conn) {
        "SELECT title, workspace_uris, parent_conversation_id, COALESCE(CAST(last_modified_time AS TEXT), '') FROM conversation_summaries WHERE conversation_id = ?1"
    } else {
        "SELECT title, workspace_uris, parent_conversation_id, '' FROM conversation_summaries WHERE conversation_id = ?1"
    };
    let row: Option<(String, String, String, String)> = conn
        .query_row(query, [sid], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()
        .ok()?;
    Some(
        row.map(|(title, workspace_uris, parent, last_modified_time)| {
            summary_from_row(&title, &workspace_uris, &parent, &last_modified_time)
        }),
    )
}

/// Collect child subagent conversation IDs recorded under any of `host`'s
/// live parents' `<brain>/<sid>/.system_generated/subagents/*.json`
/// directories, in that host's brain folder. A subagent runs in its parent's
/// host, so the IDs classify only that host's conversations.
/// Returns `None` if an existing subagents directory or entry cannot be read,
/// so that host's discovery fails closed rather than exposing an
/// unclassified subagent.
pub(super) fn subagent_ids<'a>(
    config: &AntigravityConfig,
    host: Host,
    parents: impl IntoIterator<Item = &'a str>,
) -> Option<HashSet<String>> {
    let mut children = HashSet::new();
    for sid in parents {
        collect_parent_subagents(config, host, sid, &mut children)?;
    }
    Some(children)
}

fn collect_parent_subagents(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    children: &mut HashSet<String>,
) -> Option<()> {
    if !is_uuid(sid) {
        return Some(());
    }
    let dir = config
        .brain_of(host)
        .join(sid)
        .join(".system_generated/subagents");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Some(()),
        Err(_) => return None,
    };
    for entry in entries {
        let entry = entry.ok()?;
        if let Some(child_id) = read_subagent_child_id(&entry)? {
            children.insert(child_id);
        }
    }
    Some(())
}

fn read_subagent_child_id(entry: &std::fs::DirEntry) -> Option<Option<String>> {
    let path: std::path::PathBuf = entry.path();
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        return Some(None);
    }
    let meta = entry.metadata().ok()?;
    if meta.len() > 64 * 1024 {
        return Some(None);
    }
    let bytes = std::fs::read(&path).ok()?;
    let val = serde_json::from_slice::<Value>(&bytes).ok()?;
    Some(
        val["conversationId"]
            .as_str()
            .filter(|s| is_uuid(s))
            .map(str::to_owned),
    )
}

pub(super) fn non_blank(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn first_workspace_dir(workspace_uris: &str) -> Option<String> {
    let parsed: Vec<String> = serde_json::from_str(workspace_uris).ok()?;
    parsed.into_iter().find_map(|uri| decode_file_uri(&uri))
}

fn decode_file_uri(uri: &str) -> Option<String> {
    decode_file_uri_on(proof::PLATFORM, uri)
}

/// A `file://` workspace URI as a local path. On Windows a drive URI
/// (`file:///C:/work/repo`) becomes `C:\work\repo` and a host URI
/// (`file://server/share`) a UNC path (`\\server\share`).
pub(in crate::relay::antigravity) fn decode_file_uri_on(
    platform: proof::Platform,
    uri: &str,
) -> Option<String> {
    let path = uri.strip_prefix("file://")?;
    let decoded = percent_decode(path)?;
    if decoded.is_empty() {
        return None;
    }
    if platform != proof::Platform::Windows {
        return Some(decoded);
    }
    to_windows_path(&decoded)
}

fn percent_decode(path: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(path.len());
    let raw = path.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if let Some(byte) = decode_hex_escape(raw, i) {
            bytes.push(byte);
            i += 3;
            continue;
        }
        bytes.push(raw[i]);
        i += 1;
    }
    String::from_utf8(bytes).ok()
}

fn decode_hex_escape(raw: &[u8], i: usize) -> Option<u8> {
    if raw[i] != b'%' || i + 2 >= raw.len() {
        return None;
    }
    let hex = std::str::from_utf8(&raw[i + 1..i + 3]).ok()?;
    u8::from_str_radix(hex, 16).ok()
}

fn to_windows_path(decoded: &str) -> Option<String> {
    let local = decoded.strip_prefix("localhost").unwrap_or(decoded);
    let drive = local.as_bytes();
    let windows = if drive.len() >= 3
        && drive[0] == b'/'
        && drive[1].is_ascii_alphabetic()
        && drive[2] == b':'
    {
        local[1..].to_owned()
    } else if decoded.starts_with('/') || local.len() != decoded.len() {
        return None;
    } else {
        format!("//{decoded}")
    };
    Some(windows.replace('/', "\\"))
}
