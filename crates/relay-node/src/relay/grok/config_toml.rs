//! Reading and rewriting `[cli] use_leader` in Grok's `config.toml` while
//! preserving every other byte, comment, and line ending.

/// `config.toml` could not be read as text, or names `use_leader` in more
/// than one place, so one line cannot be rewritten with confidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ambiguous;

impl std::fmt::Display for Ambiguous {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Your Grok config.toml could not be updated safely; set `use_leader` under `[cli]` yourself.")
    }
}

impl std::error::Error for Ambiguous {}

/// Where `use_leader` is set in a `config.toml`: the line index and the
/// spelling (`use_leader` under `[cli]`, or a top-level `cli.use_leader`).
#[derive(Clone, Debug, PartialEq, Eq)]
enum UseLeaderLine {
    InTable(usize),
    Dotted(usize),
    /// A top-level inline table, `cli = { ... }`, on one line.
    Inline(usize),
}

/// Reads `use_leader` from `config.toml`'s text: `Some(true)` or
/// `Some(false)` when set, `None` when absent. `Err` when it is set more than
/// once or the `[cli]` table appears twice.
pub fn use_leader(text: &str) -> Result<Option<bool>, Ambiguous> {
    let lines: Vec<&str> = text.lines().collect();
    Ok(find_use_leader(&lines)?.and_then(|found| match found {
        UseLeaderLine::InTable(index) | UseLeaderLine::Dotted(index) => {
            Some(value_is_true(lines[index]))
        }
        UseLeaderLine::Inline(index) => inline_use_leader(lines[index]),
    }))
}

fn find_use_leader(lines: &[&str]) -> Result<Option<UseLeaderLine>, Ambiguous> {
    let mut found = Vec::new();
    let mut cli_headers = 0;
    let mut table: Option<String> = None;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some(header) = table_header(trimmed) {
            if header == "cli" {
                cli_headers += 1;
            }
            table = Some(header);
            continue;
        }
        match table.as_deref() {
            None if key_of(trimmed) == Some("cli.use_leader") => {
                found.push(UseLeaderLine::Dotted(index))
            }
            // `cli = { ... }`: an inline table cannot be extended later by a
            // `[cli]` table, so it is edited in place, or refused when it
            // spans lines.
            None if key_of(trimmed) == Some("cli") => {
                if !inline_table_braces(trimmed) {
                    return Err(Ambiguous);
                }
                found.push(UseLeaderLine::Inline(index))
            }
            Some("cli") if key_of(trimmed) == Some("use_leader") => {
                found.push(UseLeaderLine::InTable(index))
            }
            _ => {}
        }
    }
    // An inline `cli` table beside a `[cli]` table defines `cli` twice.
    let inline = found
        .iter()
        .any(|line| matches!(line, UseLeaderLine::Inline(_)));
    if cli_headers > 1 || found.len() > 1 || (inline && cli_headers > 0) {
        return Err(Ambiguous);
    }
    Ok(found.pop())
}

/// `[name]` or `[[name]]` as `name`, for a line that opens a table.
fn table_header(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix('[')?;
    let (array, rest) = match rest.strip_prefix('[') {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    let end = rest.find(']')?;
    let name = rest[..end].trim();
    let after = &rest[end + 1..];
    let after = if array {
        after.strip_prefix(']')?
    } else {
        after
    };
    let after = after.trim_start();
    (after.is_empty() || after.starts_with('#')).then(|| name.to_string())
}

/// The bare key of a `key = value` line; `None` for anything else.
fn key_of(trimmed: &str) -> Option<&str> {
    let (key, _) = trimmed.split_once('=')?;
    let key = key.trim();
    // A quoted key names the same setting: `"use_leader" = true`.
    let key = key
        .strip_prefix('"')
        .and_then(|k| k.strip_suffix('"'))
        .or_else(|| key.strip_prefix('\'').and_then(|k| k.strip_suffix('\'')))
        .unwrap_or(key);
    (!key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
    .then_some(key)
}

/// Whether a `cli = {...}` line holds its whole inline table: one `{` and
/// one `}` after the `=`, with nothing but whitespace or a comment after.
fn inline_table_braces(trimmed: &str) -> bool {
    let Some((_, value)) = trimmed.split_once('=') else {
        return false;
    };
    let value = value.trim_start();
    let Some(inner) = value.strip_prefix('{') else {
        return false;
    };
    let Some(end) = inner.find('}') else {
        return false;
    };
    let after = inner[end + 1..].trim_start();
    !inner[..end].contains(['{', '}']) && (after.is_empty() || after.starts_with('#'))
}

/// `use_leader` inside a one-line `cli = { ... }`: `Some(true|false)` when
/// set, `None` when absent.
fn inline_use_leader(line: &str) -> Option<bool> {
    let (_, value) = line.split_once('=')?;
    let inner = value.trim_start().strip_prefix('{')?;
    let inner = &inner[..inner.find('}')?];
    split_inline_entries(inner).into_iter().find_map(|entry| {
        let (key, value) = entry.split_once('=')?;
        (key_of(entry).is_some() && key_of(entry) == Some("use_leader") && !key.trim().is_empty())
            .then(|| value.trim() == "true")
    })
}

/// The entries of a one-line inline table body, split at the commas
/// outside quoted strings, each kept verbatim apart from surrounding
/// whitespace.
fn split_inline_entries(body: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, c) in body.char_indices() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                ',' => {
                    entries.push(body[start..index].trim());
                    start = index + 1;
                }
                _ => {}
            },
        }
    }
    entries.push(body[start..].trim());
    entries
        .into_iter()
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// `line`, a one-line `cli = { ... }`, with `use_leader` set to `flag`:
/// replaced where present, else added first.
fn with_inline_use_leader(line: &str, flag: &str) -> Option<String> {
    let (head, value) = line.split_once('=')?;
    let value = value.trim_start();
    let inner = value.strip_prefix('{')?;
    let end = inner.find('}')?;
    let (body, tail) = (&inner[..end], &inner[end + 1..]);
    let mut entries: Vec<String> = split_inline_entries(body)
        .into_iter()
        .map(|entry| match entry.split_once('=') {
            Some((key, _)) if key_of(entry) == Some("use_leader") => {
                format!("{} = {flag}", key.trim())
            }
            _ => entry.to_string(),
        })
        .collect();
    if !entries
        .iter()
        .any(|entry| key_of(entry) == Some("use_leader"))
    {
        entries.insert(0, format!("use_leader = {flag}"));
    }
    Some(format!(
        "{} = {{ {} }}{}",
        head.trim_end(),
        entries.join(", "),
        tail.trim_end()
    ))
}

/// The comment a `key = value` line ends with, including its `#`, when the
/// value is a bare word (as a boolean is); empty otherwise.
fn trailing_comment(line: &str) -> &str {
    let Some((_, value)) = line.split_once('=') else {
        return "";
    };
    match value.find('#') {
        Some(at) => value[at..].trim_end(),
        None => "",
    }
}

/// The line ending `text` uses, from its first line; `\n` when it has none.
fn line_ending(text: &str) -> &'static str {
    match text.find('\n') {
        Some(at) if at > 0 && text.as_bytes()[at - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

/// Whether a `key = value` line's value is the TOML boolean `true`.
fn value_is_true(line: &str) -> bool {
    let Some((_, value)) = line.split_once('=') else {
        return false;
    };
    let value = value.split('#').next().unwrap_or("").trim();
    value == "true"
}

/// The replaced line keeps its indentation, its key as spelled, and its
/// trailing comment; every other line keeps its bytes.
fn rewrite_leader_line(line: &str, flag: &str) -> String {
    let key = line
        .split_once('=')
        .map(|(key, _)| key.trim())
        .unwrap_or("use_leader");
    let comment = trailing_comment(line);
    let comment = if comment.is_empty() {
        String::new()
    } else {
        format!(" {comment}")
    };
    format!("{}{key} = {flag}{comment}", indent_of(line))
}

/// `text` with `use_leader` set to `enabled` under `[cli]`, changing only the
/// line that sets it (or adding one), so comments, order and every other
/// setting stay as they are. An absent key is only ever added when enabling;
/// Grok's default is off.
pub fn with_use_leader(text: &str, enabled: bool) -> Result<String, Ambiguous> {
    let ending = line_ending(text);
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let found = find_use_leader(&lines.iter().map(String::as_str).collect::<Vec<_>>())?;
    let flag = if enabled { "true" } else { "false" };
    match found {
        Some(UseLeaderLine::InTable(index)) | Some(UseLeaderLine::Dotted(index)) => {
            lines[index] = rewrite_leader_line(&lines[index], flag);
        }
        Some(UseLeaderLine::Inline(index)) => {
            if !enabled && inline_use_leader(&lines[index]).is_none() {
                return Ok(text.to_string());
            }
            lines[index] = format!(
                "{}{}",
                indent_of(&lines[index]),
                with_inline_use_leader(lines[index].trim_start(), flag).ok_or(Ambiguous)?
            );
        }
        None if !enabled => return Ok(text.to_string()),
        None => {
            insert_leader_line(&mut lines);
        }
    }
    let mut updated = lines.join(ending);
    updated.push_str(ending);
    Ok(updated)
}

fn insert_leader_line(lines: &mut Vec<String>) {
    let header = lines
        .iter()
        .position(|line| table_header(line.trim_start()).as_deref() == Some("cli"));
    match header {
        Some(index) => lines.insert(index + 1, "use_leader = true".to_string()),
        None => {
            if lines.last().is_some_and(|line| !line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[cli]".to_string());
            lines.push("use_leader = true".to_string());
        }
    }
}

fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}
