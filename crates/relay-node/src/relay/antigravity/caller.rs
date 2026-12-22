//! Caller identification for tool commands running under an Antigravity
//! runtime: the desktop app's shared `language_server`, or the `agy` CLI.
//!
//! For desktop tool commands on Unix, the direct child shell's command line
//! is matched against each held conversation's live `transcript_full.jsonl`
//! active-turn `run_command` tool calls (the same transcript-witness pattern
//! Codex's shared stdio app-server uses), so another conversation cannot spoof
//! `ANTIGRAVITY_CONVERSATION_ID` and Apple-signed `/usr/bin/curl` / `/bin/zsh`
//! work on macOS without needing readable process environments.
//!
//! On Windows the tool command runs inside the shell that would be its
//! witness and can rewrite what that shell shows: under `cmd` it can `set` the
//! `_AGY_CMD` variable its command came in, and under PowerShell it can rewrite
//! its own command line in memory. So on Windows a caller is identified only
//! while `language_server` holds a single conversation.
use super::{proof, AntigravityConfig, Host};
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::store::is_uuid;
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const TAIL_BYTES: u64 = 256 * 1024;
const SCAN_CHUNK_BYTES: usize = 64 * 1024;
const MAX_TRANSCRIPT_ROW_BYTES: usize = 16 * 1024 * 1024;
const MAX_CALLER_SCAN_BYTES: u64 = 64 * 1024 * 1024;

/// Identify which held Antigravity conversation started the tool process `pid`
/// under the trusted `language_server` `host` (with `direct_child` being the
/// process directly spawned by `host`, e.g. `zsh -c <command>`).
pub fn identify(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    host: ProcessInfo,
    direct_child: Option<ProcessInfo>,
) -> Option<String> {
    identify_on(proof::PLATFORM, config, table, uid, pid, host, direct_child)
}

/// `identify` with the shell rules of `platform`.
pub(super) fn identify_on(
    platform: proof::Platform,
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    _pid: i32,
    host: ProcessInfo,
    direct_child: Option<ProcessInfo>,
) -> Option<String> {
    let (runtime, kind) = proof::host(table, host.pid, uid)?;
    if runtime != host {
        return None;
    }
    let held = proof::attributable(config, table, host.pid, uid);
    if held.is_empty() {
        return None;
    }
    // A desktop runtime can briefly close one chat's database while that
    // chat's shell still runs. The remaining open database alone must not
    // identify the other chat's command. Unix shells have a transcript
    // witness even when only one database is visible.
    if held.len() == 1 && (platform == proof::Platform::Windows || kind == Host::Cli) {
        return (table.process(host.pid) == Some(host)).then(|| held[0].clone());
    }
    if platform == proof::Platform::Windows {
        return None;
    }
    let child = direct_child?;
    let command = shell_command(table, child.pid)?;
    let mut matches = Vec::new();
    let mut uncertain = false;
    let mut scan_budget = MAX_CALLER_SCAN_BYTES;
    for sid in &held {
        match active_turn_command_matches(config, kind, sid, &command, &mut scan_budget) {
            Some(true) => matches.push(sid.clone()),
            Some(false) => {}
            None => uncertain = true,
        }
    }
    if uncertain || matches.len() != 1 {
        return None;
    }
    let chosen = matches.into_iter().next()?;
    let still_same = table.process(host.pid) == Some(host)
        && table.process(child.pid) == Some(child)
        && proof::attributable(config, table, host.pid, uid)
            .iter()
            .any(|sid| sid == &chosen);
    still_same.then_some(chosen)
}

fn shell_command(table: &dyn ProcessTable, pid: i32) -> Option<String> {
    let args = table.arguments(pid);
    if args.is_empty() {
        return None;
    }
    let base = args[0].rsplit('/').next().unwrap_or("");
    let shell = matches!(
        base.trim_start_matches('-'),
        "sh" | "zsh" | "bash" | "dash" | "fish"
    );
    if shell && args.len() >= 3 && matches!(args[1].as_str(), "-c" | "-lc" | "-ic") {
        let script = args[2].as_str();
        if !script.is_empty() {
            return Some(script.to_owned());
        }
    }
    None
}

enum TranscriptFile {
    Absent,
    Readable(PathBuf),
    Unreadable,
}

fn transcript_file(config: &AntigravityConfig, host: Host, sid: &str) -> TranscriptFile {
    if !is_uuid(sid) {
        return TranscriptFile::Unreadable;
    }
    let logs = config
        .brain_of(host)
        .join(sid)
        .join(".system_generated/logs");
    for name in ["transcript_full.jsonl", "transcript.jsonl"] {
        let path = logs.join(name);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => return TranscriptFile::Readable(path),
            Ok(_) => return TranscriptFile::Unreadable,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return TranscriptFile::Unreadable,
        }
    }
    TranscriptFile::Absent
}

/// The transcript of `sid`, in the folder of the host whose conversation it
/// is (`AntigravityConfig::host_of_conversation`).
pub(super) fn transcript_path(config: &AntigravityConfig, sid: &str) -> Option<PathBuf> {
    let host = config.host_of_conversation(sid)?;
    match transcript_file(config, host, sid) {
        TranscriptFile::Readable(path) => Some(path),
        TranscriptFile::Absent | TranscriptFile::Unreadable => None,
    }
}

/// Scan backward through the last explicit user turn without a fixed tail window. A
/// sibling may produce much more than 256 KiB of tool output before the next call; a
/// missing turn boundary in a short tail is not evidence that its command did
/// not match. Keep only one bounded row in memory and a shared byte budget
/// across all candidate chats. An incomplete scan is unknown, never a miss.
fn active_turn_command_matches(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    command: &str,
    scan_budget: &mut u64,
) -> Option<bool> {
    let path = match transcript_file(config, host, sid) {
        TranscriptFile::Absent => return Some(false),
        TranscriptFile::Unreadable => return None,
        TranscriptFile::Readable(path) => path,
    };
    let mut file = std::fs::File::open(path).ok()?;
    let mut position = file.metadata().ok()?.len();
    // Pieces of one row, encountered from right to left. They are joined
    // once, when its leading newline arrives, rather than copied on each
    // preceding chunk.
    let mut fragments: Vec<Vec<u8>> = Vec::new();
    let mut fragment_bytes = 0usize;
    let mut matched = false;
    while position > 0 {
        let count = position.min(SCAN_CHUNK_BYTES as u64).min(*scan_budget) as usize;
        if count == 0 {
            return None;
        }
        *scan_budget -= count as u64;
        position -= count as u64;
        file.seek(SeekFrom::Start(position)).ok()?;
        let mut bytes = vec![0; count];
        file.read_exact(&mut bytes).ok()?;
        let mut end = bytes.len();
        while let Some(newline) = bytes[..end].iter().rposition(|byte| *byte == b'\n') {
            let prefix = &bytes[newline + 1..end];
            let complete = complete_row(prefix, &mut fragments, &mut fragment_bytes)?;
            if witness_line(complete.as_ref(), command, &mut matched)? {
                return Some(matched);
            }
            end = newline;
        }
        fragment_bytes = fragment_bytes.checked_add(end)?;
        if fragment_bytes > MAX_TRANSCRIPT_ROW_BYTES {
            return None;
        }
        fragments.push(bytes[..end].to_vec());
    }
    let complete = complete_row(&[], &mut fragments, &mut fragment_bytes)?;
    witness_line(complete.as_ref(), command, &mut matched)?;
    Some(matched)
}

fn complete_row<'a>(
    prefix: &'a [u8],
    fragments: &mut Vec<Vec<u8>>,
    fragment_bytes: &mut usize,
) -> Option<std::borrow::Cow<'a, [u8]>> {
    let size = prefix.len().checked_add(*fragment_bytes)?;
    if size > MAX_TRANSCRIPT_ROW_BYTES {
        return None;
    }
    if fragments.is_empty() {
        return Some(std::borrow::Cow::Borrowed(prefix));
    }
    let mut row = Vec::with_capacity(size);
    row.extend_from_slice(prefix);
    for fragment in fragments.drain(..).rev() {
        row.extend_from_slice(&fragment);
    }
    *fragment_bytes = 0;
    Some(std::borrow::Cow::Owned(row))
}

/// Returns true at the current turn's boundary.
fn witness_line(line: &[u8], command: &str, matched: &mut bool) -> Option<bool> {
    if line.iter().all(u8::is_ascii_whitespace) {
        return Some(false);
    }
    let row: Value = serde_json::from_slice(line).ok()?;
    if row["source"].as_str() == Some("USER_EXPLICIT") && row["type"].as_str() == Some("USER_INPUT")
    {
        return Some(true);
    }
    if row["type"].as_str() == Some("PLANNER_RESPONSE") {
        if let Some(calls) = row["tool_calls"].as_array() {
            *matched |= calls.iter().any(|call| {
                call["name"].as_str() == Some("run_command")
                    && call["args"]["CommandLine"].as_str() == Some(command)
            });
        }
    }
    Some(false)
}

/// Parse the tail rows of `sid`'s transcript for the in-flight hook check.
/// Returns `Some(rows)` (empty when no transcript file exists yet), or `None`
/// when an existing transcript cannot be read or contains invalid JSON.
fn recent_turn_rows(config: &AntigravityConfig, host: Host, sid: &str) -> Option<Vec<Value>> {
    let path = match transcript_file(config, host, sid) {
        TranscriptFile::Absent => return Some(Vec::new()),
        TranscriptFile::Unreadable => return None,
        TranscriptFile::Readable(path) => path,
    };
    let (tail, _truncated) = read_tail_checked(&path, TAIL_BYTES)?;
    let mut rows = Vec::new();
    for line in tail.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return None;
        };
        rows.push(row);
    }
    let user_idx = rows.iter().rposition(|row| {
        row["source"].as_str() == Some("USER_EXPLICIT")
            && row["type"].as_str() == Some("USER_INPUT")
    });
    let turn_start = user_idx.map_or(0, |idx| idx + 1);
    Some(rows.split_off(turn_start))
}

/// Whether `sid` currently has an in-flight `run_command` tool call that could
/// invoke the managed hook helper directly under `language_server` (either by
/// invoking the helper for `antigravity-hook`, or by replacing its shell via
/// `exec`), or has an unreadable/corrupt transcript (fail closed). Harmless
/// commands like `rg antigravity-hook` and completed commands return `false`.
pub(super) fn inflight_hook_invocation(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    helper: &Path,
    event: &str,
) -> bool {
    let Some(rows) = recent_turn_rows(config, host, sid) else {
        return true;
    };
    let Some(last_planner_idx) = rows
        .iter()
        .rposition(|row| row["type"].as_str() == Some("PLANNER_RESPONSE"))
    else {
        return false;
    };
    let Some(calls) = rows[last_planner_idx]["tool_calls"].as_array() else {
        return false;
    };
    let run_commands: Vec<&str> = calls
        .iter()
        .filter(|call| call["name"].as_str() == Some("run_command"))
        .filter_map(|call| call["args"]["CommandLine"].as_str())
        .collect();
    if run_commands.is_empty() {
        return false;
    }
    let done_after = rows[last_planner_idx + 1..]
        .iter()
        .filter(|row| {
            matches!(row["type"].as_str(), Some("RUN_COMMAND" | "TOOL_RESULT"))
                && row["status"].as_str() == Some("DONE")
        })
        .count();
    if done_after >= run_commands.len() {
        return false;
    }
    let helper_name = helper
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    run_commands
        .into_iter()
        .any(|cmd| command_invokes_hook_helper(cmd, helper_name, event))
}

fn is_redirection_prefix(word: &str) -> bool {
    let trimmed = word.trim_start_matches(|c: char| c.is_ascii_digit());
    trimmed.starts_with('<') || trimmed.starts_with('>')
}

/// Split a shell command line on unquoted `;`, `|`, `&`, or `\n` separators so
/// quoted text such as `echo 'antigravity-hook;test'` stays intact.
fn split_shell_segments(cmd: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in cmd.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ';' | '|' | '&' | '\n' if !in_single && !in_double => {
                segments.push(&cmd[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    segments.push(&cmd[start..]);
    segments
}

fn command_invokes_hook_helper(cmd: &str, helper_name: &str, event: &str) -> bool {
    if helper_name.is_empty() {
        return false;
    }
    for segment in split_shell_segments(cmd) {
        let Ok(words) = shell_words::split(segment) else {
            // Unparseable shell syntax mentioning exec/eval or the hook subcommand fails closed.
            if segment.contains("antigravity-hook")
                || segment.contains("exec")
                || segment.contains("eval")
            {
                return true;
            }
            continue;
        };
        let mut idx = 0;
        while idx < words.len() {
            let word = words[idx].as_str();
            if is_redirection_prefix(word) {
                // Skip `<file` or `< file` leading redirections before the command word.
                let op = word.trim_start_matches(|c: char| c.is_ascii_digit());
                if matches!(op, "<" | ">" | ">>" | "<<<" | "<>" | "<&" | ">&") {
                    idx += 2;
                } else {
                    idx += 1;
                }
                continue;
            }
            if word == "exec" || word == "eval" {
                // Any in-flight `exec`/`eval` in a sibling shell can replace the
                // shell so the spawned helper's direct parent is language_server.
                return true;
            }
            if word == "command" || word == "env" {
                idx += 1;
                if word == "env" {
                    while idx < words.len() {
                        let w = words[idx].as_str();
                        if w == "-u" && idx + 1 < words.len() {
                            idx += 2;
                        } else if w.starts_with('-') || w.contains('=') {
                            idx += 1;
                        } else {
                            break;
                        }
                    }
                }
                continue;
            }
            if word.contains('=') && !word.starts_with('/') {
                idx += 1;
                continue;
            }
            break;
        }
        let Some(prog) = words.get(idx) else {
            continue;
        };
        let prog_name = Path::new(prog)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let rest = &words[idx + 1..];
        let invokes_subcommand = rest.first().map(String::as_str) == Some("antigravity-hook")
            && rest.windows(2).any(|w| w[0] == "--event" && w[1] == event);
        if invokes_subcommand && (prog_name == helper_name || prog.starts_with('$')) {
            return true;
        }
    }
    false
}

fn read_tail_checked(path: &Path, limit: u64) -> Option<(String, bool)> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let offset = len.saturating_sub(limit);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).ok()?;
    }
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf).ok()?;
    let slice = if offset > 0 {
        match buf.iter().position(|b| *b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => return None,
        }
    } else {
        &buf[..]
    };
    Some((String::from_utf8_lossy(slice).into_owned(), offset > 0))
}

pub(super) fn read_tail(path: &Path, limit: u64) -> Option<String> {
    read_tail_checked(path, limit).map(|(text, _)| text)
}

#[cfg(test)]
mod scan_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn incomplete_budget_stays_unknown() {
        let home = tempfile::tempdir().unwrap();
        let config = AntigravityConfig::from_env(&|_| None, home.path());
        let sid = "7f657d11-b145-477f-a76b-28408ec8cbb1";
        let logs = config
            .brain_of(Host::Desktop)
            .join(sid)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("transcript_full.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"source":"USER_EXPLICIT","type":"USER_INPUT"}),
                json!({"type":"TOOL_RESULT","content":"x".repeat(1024 * 1024)}),
            ),
        )
        .unwrap();
        let mut budget = 512 * 1024;
        assert!(
            active_turn_command_matches(&config, Host::Desktop, sid, "whoami", &mut budget)
                .is_none()
        );
    }
}
