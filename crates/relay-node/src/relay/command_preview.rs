//! The command a spawned Claude or Codex asks to run, as its approval DM
//! shows it to everyone who may answer (the owner, the spawning agent, any
//! leader or delegate): redacted, cleaned of invisible characters, cut to
//! [`MAX_CHARS`] and put in a fenced code block it cannot break out of.
//!
//! Redaction is best effort and errs on hiding too much. It hides values of
//! assignments, flags and headers whose name looks like a credential
//! (`GITHUB_TOKEN=…`, `--password …`, `Authorization: …`), well-known token
//! formats (`ghp_…`, `sk-ant-…`, `xoxb-…`, `AKIA…`, JWTs), credentials in a
//! URL (`https://user:pass@host`) and private key blocks. A plain variable
//! reference (`TOKEN=$GITHUB_TOKEN`) stays visible: it names a secret, it
//! does not hold one.
//!
//! Only the text shown is redacted; the harness gets its input back
//! unchanged when the request is approved.

use std::ops::Range;

/// The marker each hidden value is shown as.
pub const REDACTED: &str = "[REDACTED]";

/// The most characters of a command shown.
pub const MAX_CHARS: usize = 1_000;

/// The most characters of a command scanned for secrets: the start that
/// can be shown, and room after it for the context that decides it.
const SCAN_CHARS: usize = 8 * MAX_CHARS;

/// The most characters of a description (Claude's `description`, Codex's
/// `reason`) shown.
pub const MAX_DESCRIPTION_CHARS: usize = 300;

/// What an approver is shown of a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    /// The redacted, cleaned and possibly cut command.
    pub text: String,
    /// How many values were hidden.
    pub redactions: usize,
    /// The command's length in characters when it was cut.
    pub truncated_from: Option<usize>,
}

/// `command` made safe to show.
pub fn preview(command: &str) -> Preview {
    // Only the start is ever shown, so only the start is scanned: a huge
    // command costs no more than this. What lies past the cut can only
    // hide more of what is shown (an unclosed quote runs to the cut).
    let total = command.chars().count();
    let (scanned, scan_cut) = scan(command);
    let (redacted, redactions) = redact_scanned(scanned, scan_cut);
    let visible = escape_invisible(&redacted);
    let (text, cut) = truncate(&visible, MAX_CHARS);
    // A command cut before scanning is reported cut, however short its
    // redacted start came out.
    let truncated_from = match (cut, scan_cut) {
        (_, true) => Some(total),
        (Some(shown_total), false) => Some(shown_total.max(total)),
        (None, false) => None,
    };
    Preview {
        text,
        redactions,
        truncated_from,
    }
}

/// The first [`SCAN_CHARS`] characters of `text`, and whether that cut it.
fn scan(text: &str) -> (&str, bool) {
    match text.char_indices().nth(SCAN_CHARS) {
        Some((end, _)) => (&text[..end], true),
        None => (text, false),
    }
}

/// The approval DM's body for a request from `harness` (`Claude`, `Codex`)
/// to run `command`, with the harness's own `description` of it.
pub fn render(harness: &str, command: Option<&str>, description: Option<&str>) -> String {
    let mut out = format!("{harness} requests permission to run a command.");
    if let Some(description) = description.and_then(one_line) {
        out.push_str("\nDescription: ");
        out.push_str(&description);
    }
    let Some(command) = command.filter(|command| !command.trim().is_empty()) else {
        out.push_str("\nNo command text was supplied.");
        return out;
    };
    let preview = preview(command);
    out.push('\n');
    out.push_str(&fenced(&preview.text));
    if let Some(total) = preview.truncated_from {
        out.push_str(&format!(
            "\n(Truncated: showing the first {} of {} characters.)",
            group(preview.text.chars().count()),
            group(total)
        ));
    }
    if preview.redactions > 0 {
        out.push_str(&format!(
            "\n{} that looked like {} shown as {REDACTED}{}.",
            match preview.redactions {
                1 => "One value".to_string(),
                n => format!("{n} values"),
            },
            if preview.redactions == 1 {
                "a credential is"
            } else {
                "credentials are"
            },
            if preview.truncated_from.is_some() {
                " (counted before truncation)"
            } else {
                ""
            },
        ));
    }
    out
}

/// `text` in a fenced code block whose fence is longer than any run of
/// backticks in it, so nothing in it can close the block early.
pub fn fenced(text: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{text}\n{fence}")
}

/// A description on one line: redacted, cleaned, whitespace collapsed and
/// cut to [`MAX_DESCRIPTION_CHARS`]; `None` when nothing is left.
fn one_line(description: &str) -> Option<String> {
    let (scanned, scan_cut) = scan(description);
    let (redacted, _) = redact_scanned(scanned, scan_cut);
    let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let visible = escape_invisible(&collapsed);
    let (text, cut) = truncate(&visible, MAX_DESCRIPTION_CHARS);
    let text = if cut.is_some() || scan_cut {
        // The ellipsis counts towards the cap.
        truncate(&visible, MAX_DESCRIPTION_CHARS - 1).0 + "…"
    } else {
        text
    };
    (!text.is_empty()).then_some(text)
}

/// `n` with thousands separators.
fn group(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The first `max` characters of `text`, and its length in characters when
/// it was longer. A cut never splits a character or a [`REDACTED`] marker.
fn truncate(text: &str, max: usize) -> (String, Option<usize>) {
    let total = text.chars().count();
    if total <= max {
        return (text.to_string(), None);
    }
    let end = text.char_indices().nth(max).map_or(text.len(), |(i, _)| i);
    let mut kept = &text[..end];
    // A marker cut in half would read as part of the command.
    if let Some(start) = kept.rfind('[') {
        let tail = &kept[start..];
        if tail.len() < REDACTED.len() && REDACTED.starts_with(tail) {
            kept = &kept[..start];
        }
    }
    (kept.to_string(), Some(total))
}

/// Control characters (but newlines and tabs), bidirectional overrides and
/// zero-width characters, written out as `\u{…}` so the approver sees what
/// the command really holds.
fn escape_invisible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let invisible = (c.is_control() && c != '\n' && c != '\t')
            || matches!(c,
                '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{061C}'
            );
        if invisible {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// `text` with every likely secret replaced by [`REDACTED`], and how many
/// were.
pub fn redact(text: &str) -> (String, usize) {
    redact_scanned(text, false)
}

/// [`redact`] of the start of a longer text (`cut`): its last word, which
/// may be the start of a secret seen only in part (a URL's password whose
/// `@` lies past the cut), is hidden too.
fn redact_scanned(text: &str, cut: bool) -> (String, usize) {
    let mut spans = Vec::new();
    if cut {
        let tail = text
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        spans.push(tail..text.len());
    }
    private_keys(text, &mut spans);
    url_credentials(text, &mut spans);
    known_tokens(text, &mut spans);
    words(text, &mut spans);
    let spans = merge(spans);
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for span in &spans {
        out.push_str(&text[at..span.start]);
        out.push_str(REDACTED);
        at = span.end;
    }
    out.push_str(&text[at..]);
    (out, spans.len())
}

/// Spans sorted, overlapping ones joined, empty ones dropped.
fn merge(mut spans: Vec<Range<usize>>) -> Vec<Range<usize>> {
    spans.retain(|span| span.start < span.end);
    spans.sort_by_key(|span| (span.start, span.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for span in spans {
        match merged.last_mut() {
            Some(last) if span.start <= last.end => last.end = last.end.max(span.end),
            _ => merged.push(span),
        }
    }
    merged
}

/// Whether a name (of a variable, flag, header or field) looks like it
/// holds a credential.
fn sensitive(name: &str) -> bool {
    // `AUTHOR` (`git log --author=…`) is no credential; `AUTHORIZATION` is.
    let upper = name
        .trim_start_matches('-')
        .to_ascii_uppercase()
        .replace("AUTHORIZ", "AUTHZ")
        .replace("AUTHOR", "");
    if upper.is_empty() {
        return false;
    }
    [
        "KEY",
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "PASS",
        "PWD_",
        "AUTH",
        "CREDENTIAL",
        "COOKIE",
        "SIGNATURE",
    ]
    .iter()
    .any(|part| upper.contains(part))
        // Short names that are only ever a credential.
        || ["PW", "PWD", "SIG", "JWT"].contains(&upper.as_str())
}

/// Whether `b` may be part of a variable, flag, header or field name.
fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// Where the quote opened at `open` (the quote's byte offset) closes:
/// the closing quote's offset, or the text's end when it never does.
fn closing_quote(text: &str, open: usize) -> usize {
    let quote = text.as_bytes()[open];
    let mut i = open + 1;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'\\' && quote == b'"' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i;
        }
        i += 1;
    }
    text.len()
}

/// Whether `value` is only a reference to an upper-case variable
/// (`$GITHUB_TOKEN`, `${API_KEY}`), which names a secret but holds none.
fn variable_reference(value: &str) -> bool {
    let Some(name) = value.strip_prefix('$') else {
        return false;
    };
    let name = name
        .strip_prefix('{')
        .and_then(|name| name.strip_suffix('}'))
        .unwrap_or(name);
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

/// A word of the command: its byte range, and the range of its core (the
/// word less wrapping quotes, parentheses and trailing separators).
#[derive(Clone, Debug)]
struct Word {
    range: Range<usize>,
    core: Range<usize>,
}

fn split_words(text: &str) -> Vec<Word> {
    let mut words = Vec::new();
    let mut start = None;
    for (i, c) in text
        .char_indices()
        .chain(std::iter::once((text.len(), ' ')))
    {
        match (c.is_whitespace(), start) {
            (true, Some(s)) => {
                words.push(word(text, s..i));
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    words
}

fn word(text: &str, range: Range<usize>) -> Word {
    let bytes = text.as_bytes();
    let (mut start, mut end) = (range.start, range.end);
    while start < end && matches!(bytes[start], b'"' | b'\'' | b'(' | b'`' | b'$') {
        // `$` only as part of `$(`, never a variable's own `$`.
        if bytes[start] == b'$' && bytes.get(start + 1) != Some(&b'(') {
            break;
        }
        start += 1;
    }
    while end > start
        && matches!(
            bytes[end - 1],
            b'"' | b'\'' | b';' | b')' | b'`' | b'&' | b'|' | b','
        )
    {
        end -= 1;
    }
    Word {
        range,
        core: start..end,
    }
}

/// The value starting at `start`, up to its end in the command: inside its
/// quotes when it opens with one, otherwise up to `limit` or the first
/// delimiter. The bool says whether it was single-quoted.
fn value_span(text: &str, start: usize, limit: usize, delimiters: &[u8]) -> (Range<usize>, bool) {
    let bytes = text.as_bytes();
    match bytes.get(start) {
        Some(&q @ (b'"' | b'\'')) => (start + 1..closing_quote(text, start), q == b'\''),
        _ => {
            let end = (start..limit)
                .find(|&i| delimiters.contains(&bytes[i]) || bytes[i].is_ascii_whitespace())
                .unwrap_or(limit);
            (start..end, false)
        }
    }
}

/// Adds `span` unless it is empty or only a variable reference.
fn push_value(text: &str, span: Range<usize>, single_quoted: bool, spans: &mut Vec<Range<usize>>) {
    if span.start >= span.end {
        return;
    }
    if !single_quoted && variable_reference(&text[span.clone()]) {
        return;
    }
    spans.push(span);
}

/// The quote a word opens and does not close, with its offset.
fn open_quote(text: &str, word: &Word) -> Option<usize> {
    let bytes = text.as_bytes();
    let first = word.range.start;
    let q = bytes[first];
    if !matches!(q, b'"' | b'\'') {
        return None;
    }
    (closing_quote(text, first) >= word.range.end).then_some(first)
}

/// Programs whose `-p` takes no value (`mkdir -p`, `git add -p`): the word
/// after it is an ordinary argument.
const FLAG_DASH_P: [&str; 10] = [
    "mkdir", "cp", "mv", "install", "rsync", "git", "tar", "netstat", "patch", "ls",
];

/// Programs whose `-p` names a package or plugin, never a password.
const PACKAGE_DASH_P: [&str; 3] = ["cargo", "rustup", "pytest"];

/// Programs whose `-p` is a port or a process id: a number after it stays.
const PORT_DASH_P: [&str; 11] = [
    "ssh",
    "ps",
    "lsof",
    "strace",
    "nc",
    "ncat",
    "psql",
    "pg_dump",
    "pg_restore",
    "pidstat",
    "top",
];

/// Container tools: their `-p` is a port or a project unless the command
/// logs in.
const CONTAINER_TOOLS: [&str; 5] = ["docker", "podman", "nerdctl", "helm", "oras"];

/// Programs whose quoted argument may be a command of its own
/// (`ssh host 'redis-cli -a …'`).
const QUOTED_COMMAND: [&str; 3] = ["ssh", "eval", "watch"];

/// Programs that carry another command: shells and remote runners.
const RUNNERS: [&str; 13] = [
    "sh", "bash", "zsh", "dash", "ksh", "ash", "fish", "mksh", "busybox", "ssh", "eval", "watch",
    "su",
];

/// Words that only wrap the program that follows.
const WRAPPERS: [&str; 8] = [
    "sudo", "env", "exec", "time", "nice", "nohup", "command", "xargs",
];

/// What a pending flag or header does to the next word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// Hides it.
    Value,
    /// Hides it unless it is a port or a process id (`ssh -p 22`).
    UnlessNumber,
    /// Hides what follows its `:` (`-u user:pass`).
    AfterColon,
    /// Hides it unless it is a flag: a word that may name a credential
    /// (`password`) may just as well be a file name (`-o password -u …`).
    Named,
}

/// For each byte of `text`, whether it is inside quotes (or escaped), as a
/// shell reads it.
fn quoted_bytes(text: &str) -> Vec<bool> {
    let bytes = text.as_bytes();
    let mut quoted = vec![false; bytes.len()];
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(b'"') if b == b'\\' => {
                quoted[i] = true;
                if i + 1 < bytes.len() {
                    quoted[i + 1] = true;
                }
                i += 2;
                continue;
            }
            Some(_) => quoted[i] = true,
            None if b == b'\\' => {
                if i + 1 < bytes.len() {
                    quoted[i + 1] = true;
                }
                i += 2;
                continue;
            }
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None => {}
        }
        i += 1;
    }
    quoted
}

/// For each byte of `text`, where the quoted region holding it closes (the
/// closing quote's offset), or the text's end when it is in none. An
/// opening quote belongs to its region.
fn quote_region_ends(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut ends = vec![bytes.len(); bytes.len()];
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' | b'\'' => {
                let close = closing_quote(text, i);
                for end in &mut ends[i..close.min(bytes.len())] {
                    *end = close;
                }
                i = close + 1;
            }
            _ => i += 1,
        }
    }
    ends
}

/// Whether the whitespace in `gap` holds a newline that ends a command:
/// neither quoted nor escaped (a `\` line continuation).
fn ends_command(gap: Range<usize>, text: &str, quoted: &[bool]) -> bool {
    gap.into_iter()
        .any(|i| text.as_bytes()[i] == b'\n' && !quoted[i])
}

/// Whether `value` is a port, a port mapping or a process id
/// (`22`, `8080:80`, `127.0.0.1:8080:80/tcp`, `1234`).
fn port_like(value: &str) -> bool {
    let value = value
        .strip_suffix("/tcp")
        .or_else(|| value.strip_suffix("/udp"))
        .unwrap_or(value);
    !value.is_empty()
        && value.bytes().any(|b| b.is_ascii_digit())
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.' | b'-'))
}

/// Assignments, flags and headers, word by word.
fn words(text: &str, spans: &mut Vec<Range<usize>>) {
    let words = split_words(text);
    let quoted_map = quoted_bytes(text);
    let region_ends = quote_region_ends(text);
    let bytes = text.as_bytes();
    let mut next: Option<Next> = None;
    // Every program the current command may run (`docker exec db sh -c
    // 'mysql …'` runs docker, sh and mysql), and whether it logs in. A
    // password rule applies if any of them matches; an exemption needs all.
    let mut programs: Vec<String> = Vec::new();
    let mut logs_in = false;
    // Whether the current command sets a secret (`gh secret set`) or a
    // setting (`aws configure set`, `npm config set`).
    let mut sets_secret = false;
    let mut sets_value = false;
    let mut new_segment = true;
    // A boundary inside a quoted argument (`mysql -c 'true; git' -pX`)
    // starts another program without ending the outer command.
    let mut quoted_boundary = false;
    let mut previous_end = 0;
    let mut previous_core = "";
    for (index, word) in words.iter().enumerate() {
        let core = &text[word.core.clone()];
        let lower = core.to_ascii_lowercase();
        let raw = &text[word.range.clone()];
        // No value runs past the close of the quote this word sits in
        // (`bash -c 'curl -u admin:pw' ; rm …`), unless the word's own
        // quote closes inside it and the word goes on (`"TOKEN=abc"def`).
        let opener = matches!(bytes[word.range.start], b'"' | b'\'')
            && region_ends[word.range.start] == closing_quote(text, word.range.start);
        let joined = opener
            && bytes
                .get(region_ends[word.range.start] + 1)
                .is_some_and(|b| {
                    !b.is_ascii_whitespace()
                        && !matches!(b, b';' | b'|' | b'&' | b')' | b'<' | b'>')
                });
        let hard = if joined {
            text.len()
        } else {
            region_ends[word.range.start]
        };
        // A quoted script after a `-c`-style flag (`bash -c '…'`,
        // `docker exec db bash --noprofile -c '…'`, `python -c '…'`), or a
        // quoted remote command (`ssh host '…'`), is read as a command too.
        let quoted = raw.starts_with(['"', '\'']);
        let script = quoted && script_flag(previous_core);
        let quoted_command = script
            || (quoted
                && programs
                    .iter()
                    .any(|p| QUOTED_COMMAND.contains(&p.as_str())));
        let starts_nested = raw.starts_with(['(', '`']) || raw.starts_with("$(") || quoted_command;
        previous_core = core;
        if ends_command(previous_end..word.range.start, text, &quoted_map) {
            new_segment = true;
            // A flag at a line's end took no value.
            next = None;
        }
        previous_end = word.range.end;

        // A long option right after a flag means the flag took no value:
        // read it as a flag in its own right. A short one may be the value
        // (`--password -hunter2`).
        let pending = next
            .take()
            .filter(|pending| *pending == Next::Named || !raw.starts_with("--"));
        if let Some(pending) = pending {
            match pending {
                Next::AfterColon => after_colon(text, word, word.range.start, hard, spans),
                Next::UnlessNumber if port_like(core) || raw.starts_with('-') => {}
                Next::Value | Next::UnlessNumber | Next::Named => hide_word(text, word, spans),
            }
            // A word that may name a credential (`password`) may be a file
            // name too: a flag after it is hidden as the possible password
            // and still read as a flag (`-o password -u admin:pw`).
            if !(pending == Next::Named && raw.starts_with('-')) {
                // A value is never a program.
                new_segment = false;
                continue;
            }
        }

        // `--` ends a program's options: what follows may be another
        // command (`kubectl exec pod -- mysql -p …`).
        if raw == "--" {
            new_segment = true;
            continue;
        }
        if new_segment || starts_nested {
            let candidate = lower.rsplit('/').next().unwrap_or_default().to_string();
            let assignment = core.contains('=') && !core.starts_with('-');
            if !assignment && !WRAPPERS.contains(&candidate.as_str()) && !candidate.is_empty() {
                if new_segment && !quoted_boundary {
                    programs.clear();
                    logs_in = false;
                    sets_secret = false;
                    sets_value = false;
                }
                programs.push(candidate);
                new_segment = false;
                quoted_boundary = false;
            }
        }
        if lower == "login" {
            logs_in = true;
        }
        if matches!(lower.as_str(), "secret" | "secrets") {
            sets_secret = true;
        }
        if matches!(lower.as_str(), "set" | "config" | "configure") {
            sets_value = true;
        }
        if raw.ends_with(';') || matches!(raw, "&&" | "||" | "|" | ";" | "&") || raw.ends_with("&&")
        {
            new_segment = true;
            quoted_boundary = quoted_map[word.range.end - 1];
        }

        assignments(text, word, script, hard, spans);
        headers(text, word, &words[index + 1..], spans);

        let boolean = lower.starts_with("--no-") || lower.starts_with("--with-");
        let secret_flag = (lower.starts_with("--") && !lower.contains('=') && !boolean && sensitive(&lower))
                || lower == "bearer"
                || (lower == "-a" && programs.iter().any(|p| p == "redis-cli"))
                // `gh secret set NAME --body VALUE`
                || (sets_secret && matches!(lower.as_str(), "--body" | "-b" | "--value"));
        // `gh secret set NAME --body=VALUE` or `-bVALUE`.
        let attached_secret = sets_secret
            .then(|| {
                ["--body=", "--value="]
                    .iter()
                    .find(|flag| lower.starts_with(*flag))
                    .map(|flag| flag.len())
                    .or((lower.starts_with("-b") && core.len() > 2).then_some(2))
            })
            .flatten();
        if secret_flag {
            next = Some(Next::Value);
        } else if let Some(skip) = attached_secret {
            let (span, single) = attached(text, word, word.core.start + skip, hard);
            push_value(text, span, single, spans);
        } else if secret_name(core, sets_value) {
            // `aws configure set aws_secret_access_key VALUE`,
            // `npm config set //host/:_authToken VALUE`, a netrc's
            // `password VALUE`: a credential's name, then its value.
            next = Some(Next::Named);
        } else if core == "-p" {
            next = dash_p(&programs, logs_in);
        } else if matches!(lower.as_str(), "-u" | "--user" | "--proxy-user") {
            next = Some(Next::AfterColon);
        } else if let Some(value) = ["--user=", "--proxy-user="]
            .iter()
            .find(|flag| lower.starts_with(*flag))
            .map(|flag| word.core.start + flag.len())
        {
            after_colon(text, word, value, hard, spans);
        } else if lower.starts_with("-u") && !lower.starts_with("--") && core.len() > 2 {
            after_colon(text, word, word.core.start + 2, hard, spans);
        } else if core.len() > 2
            && core.starts_with("-p")
            && !core.starts_with("--")
            && match dash_p(&programs, logs_in) {
                Some(Next::UnlessNumber) => !port_like(&core[2..]),
                Some(_) => true,
                None => false,
            }
        {
            let (span, single) = attached(text, word, word.core.start + 2, hard);
            push_value(text, span, single, spans);
        }
    }
}

/// Whether `core` ends in a credential's name that a value follows as the
/// next word: the word `password`, or, in a command that sets something
/// (`sets`), an identifier such as `aws_secret_access_key` or `_authToken`.
fn secret_name(core: &str, sets: bool) -> bool {
    let start = core
        .bytes()
        .rposition(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
        .map_or(0, |i| i + 1);
    let name = &core[start..];
    // An assignment is `assignments`'; `$NAME` refers to a secret, it does
    // not name the next word.
    if core.contains('=') || core[..start].ends_with(['$', '{']) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), "password" | "passwd")
        || (sets && name.contains('_') && name.len() > 4 && sensitive(name))
        || (sets && start > 0 && core.as_bytes()[start - 1] == b':' && sensitive(name))
}

/// An attached value from `start` in `word` (`-pVALUE`, `--body=VALUE`):
/// inside the word's own quote when it opens with one (`"-pabc"def`), and
/// every part the shell joins to it, within `hard`.
fn attached(text: &str, word: &Word, start: usize, hard: usize) -> (Range<usize>, bool) {
    let first = text.as_bytes()[word.range.start];
    let inside = (matches!(first, b'"' | b'\'') && closing_quote(text, word.range.start) >= start)
        .then_some(first);
    shell_value(text, start, hard, hard, inside)
}

/// Whether `core` is a shell's flag whose next word is a script
/// (`-c`, `-lc`, `-ec`).
fn script_flag(core: &str) -> bool {
    core.len() >= 2
        && core.starts_with('-')
        && !core.starts_with("--")
        && core.ends_with('c')
        && core[1..].bytes().all(|b| b.is_ascii_lowercase())
}

/// What `-p` does to the next word in a command that may run `programs`.
/// It is hidden unless, for every one of them, `-p` takes no value or
/// names a package, a container tool's command does not log in, or the
/// value is a port or process id.
fn dash_p(programs: &[String], logs_in: bool) -> Option<Next> {
    let one = |p: &str| match p {
        p if FLAG_DASH_P.contains(&p) || PACKAGE_DASH_P.contains(&p) => None,
        p if CONTAINER_TOOLS.contains(&p) && !logs_in => None,
        p if PORT_DASH_P.contains(&p) => Some(Next::UnlessNumber),
        // A number may be a password too (`docker login -p 123456`).
        _ => Some(Next::Value),
    };
    // A shell or remote runner only carries the command whose `-p` it is
    // (`bash -lc 'cargo test -p x'`), unless it is all there is.
    let carried: Vec<&String> = programs
        .iter()
        .filter(|p| !RUNNERS.contains(&p.as_str()))
        .collect();
    let considered: Vec<&String> = if carried.is_empty() {
        programs.iter().collect()
    } else {
        carried
    };
    let each: Vec<Option<Next>> = considered.iter().map(|p| one(p)).collect();
    if each.is_empty() || each.contains(&Some(Next::Value)) {
        Some(Next::Value)
    } else if each.contains(&Some(Next::UnlessNumber)) {
        Some(Next::UnlessNumber)
    } else {
        None
    }
}

/// Hides what follows the first `:` of the argument starting at `start` in
/// `word` (`user:pass`), to the argument's end: its closing quote when it
/// opens one, which may be words later.
fn after_colon(text: &str, word: &Word, start: usize, hard: usize, spans: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let (mut from, mut end) = (start, word.core.end.max(start));
    let enclosing = (word.range.start..=start.min(word.range.end - 1))
        .rev()
        .find(|&i| matches!(bytes[i], b'"' | b'\''))
        .filter(|&open| closing_quote(text, open) >= word.core.end);
    if let Some(open) = enclosing {
        from = from.max(open + 1);
        end = closing_quote(text, open);
    }
    if from >= end {
        return;
    }
    if let Some(colon) = text[from..end].find(':').map(|i| from + i) {
        if enclosing.is_some() {
            // `'user:two word secret'`: to the enclosing quote's close.
            push_value(text, colon + 1..end, true, spans);
        } else {
            // `user:'two words'more`, `user:''x`: every part the shell
            // joins into the password.
            let (span, _) = shell_value(text, colon + 1, hard, hard, None);
            push_value(text, span, true, spans);
        }
    }
}

fn is_scheme(lower: &str) -> bool {
    matches!(
        lower,
        "bearer" | "basic" | "token" | "digest" | "negotiate" | "apikey" | "api-key"
    )
}

/// Hides `word` whole, less its wrapping quotes; one opening a quote it
/// does not close hides up to that quote's end.
fn hide_word(text: &str, word: &Word, spans: &mut Vec<Range<usize>>) {
    if let Some(open) = open_quote(text, word) {
        push_value(text, open + 1..closing_quote(text, open), true, spans);
        return;
    }
    let single = text.as_bytes()[word.range.start] == b'\'';
    push_value(text, word.core.clone(), single, spans);
}

/// `NAME=value`, `--flag=value` and `?name=value` in `word` whose name is
/// sensitive.
fn assignments(text: &str, word: &Word, script: bool, hard: usize, spans: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut search = word.range.start;
    while let Some(offset) = text[search..word.range.end].find('=') {
        let eq = search + offset;
        search = eq + 1;
        let mut name_start = eq;
        while name_start > word.range.start && name_byte(bytes[name_start - 1]) {
            name_start -= 1;
        }
        if !sensitive(&text[name_start..eq]) {
            continue;
        }
        // A shell assignment or a flag (`PASSWORD=…`, `--token=…`) takes
        // the whole word, as the shell does; a field within it
        // (`?token=…&page=2`) ends where a URL's or a list's would.
        let shell_level = text[word.range.start..name_start]
            .bytes()
            .all(|b| matches!(b, b'"' | b'\'' | b'(' | b'`' | b'$'));
        let delimiters: &[u8] = if shell_level { b";|)`" } else { b"&#;\"'),}|`" };
        let limit = if shell_level {
            word.core.end.max(eq + 1)
        } else {
            word.range.end
        };
        let first = bytes[word.range.start];
        // A script's own shell reads its words (`bash -c 'T=a b'`), so
        // only a plain argument's quote holds the whole value.
        let inside = (shell_level
            && !script
            && matches!(first, b'"' | b'\'')
            && word.range.start < name_start
            && closing_quote(text, word.range.start) > eq)
            .then_some(first);
        let (mut span, single) = if shell_level {
            shell_value(text, eq + 1, limit, hard, inside)
        } else {
            value_span(text, eq + 1, limit, delimiters)
        };
        // `${NAME}` keeps its closing brace.
        if text[span.clone()].starts_with("${") && bytes.get(span.end) == Some(&b'}') {
            span.end += 1;
        }
        // `"TOKEN=a b"`: the whole assignment is quoted, so its value runs
        // to that quote's end; in a quoted script (`bash -c '…'`) it ends
        // with its word, as that script's shell reads it.
        let in_script = script && open_quote(text, word).is_some();
        let reaches_end = span.end == word.range.end
            || span.end == limit
            || bytes
                .get(span.end)
                .is_some_and(|b| *b == b'"' || *b == b'\'');
        if !in_script && reaches_end {
            if let Some(open) = open_quote(text, word).filter(|open| *open < name_start) {
                span.end = closing_quote(text, open);
            }
        }
        // Inside single quotes (`'PASSWORD=$ABC'`), `$ABC` may be literal
        // text, so it is hidden.
        let single = single || text.as_bytes()[word.range.start] == b'\'';
        push_value(text, span, single, spans);
    }
}

/// A shell assignment's value from `start`: every quoted and unquoted part
/// the shell joins into one word (`''hunter2`, `"a"'b'c`), up to `limit`
/// outside quotes. A value that is one quoted part keeps its quotes
/// visible. The bool says whether that part was single-quoted.
fn shell_value(
    text: &str,
    start: usize,
    limit: usize,
    hard: usize,
    inside: Option<u8>,
) -> (Range<usize>, bool) {
    let bytes = text.as_bytes();
    let hard = hard.min(bytes.len());
    let mut i = start;
    let mut limit = limit.min(hard);
    // Inside the word's own quote (`"TOKEN=a b"def`): to that quote's
    // close whatever it holds, then on through the parts joined to it.
    let mut open = inside;
    let mut closed_at = None;
    while i < bytes.len() {
        if let Some(q) = open {
            if i >= hard {
                break;
            }
            match bytes[i] {
                b'\\' if q == b'"' => i += 2,
                b if b == q => {
                    open = None;
                    closed_at = Some(i);
                    i += 1;
                    limit = (i..hard)
                        .find(|&j| bytes[j].is_ascii_whitespace())
                        .unwrap_or(hard);
                }
                _ => i += 1,
            }
            continue;
        }
        match bytes[i] {
            // An escaped character (`a\ b`) is part of the value, and the
            // word it joins is too.
            b'\\' if i < limit => {
                i = (i + 2).min(bytes.len());
                limit = limit
                    .max(
                        (i..bytes.len())
                            .find(|&j| bytes[j].is_ascii_whitespace())
                            .unwrap_or(bytes.len()),
                    )
                    .min(hard);
            }
            // The word's end, or its enclosing quote's close: never a new
            // quoted part.
            _ if i >= limit => break,
            b'"' | b'\'' => {
                // A quoted part may run past the word, never past `hard`.
                i = (closing_quote(text, i) + 1).min(hard.max(i + 1));
            }
            b if b.is_ascii_whitespace() || matches!(b, b';' | b'|' | b')' | b'`') => break,
            _ => i += 1,
        }
    }
    let i = i.min(bytes.len());
    // Nothing joined after the word's own quote: that quote stays visible.
    if closed_at.is_some_and(|close| close + 1 == i) {
        return (start..i - 1, inside == Some(b'\''));
    }
    let single_part = bytes.get(start).is_some_and(|b| matches!(b, b'"' | b'\''))
        && closing_quote(text, start) + 1 == i;
    if single_part {
        return value_span(text, start, i, b"");
    }
    (start..i, false)
}

/// `Authorization: value`, `"token": "value"` and other sensitive headers
/// or fields in `word`, with the `following` words.
fn headers(text: &str, word: &Word, following: &[Word], spans: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut search = word.range.start;
    while let Some(offset) = text[search..word.range.end].find(':') {
        let colon = search + offset;
        search = colon + 1;
        // A URL's scheme, never a header.
        if text[colon..].starts_with("://") {
            continue;
        }
        let mut name_end = colon;
        // A JSON field's closing quote.
        if name_end > word.range.start && matches!(bytes[name_end - 1], b'"' | b'\'') {
            name_end -= 1;
        }
        let mut name_start = name_end;
        while name_start > word.range.start && name_byte(bytes[name_start - 1]) {
            name_start -= 1;
        }
        // A URL's user (`https://oauth2:…@host`) is `url_credentials`'.
        if !sensitive(&text[name_start..name_end]) || text[..name_start].ends_with("//") {
            continue;
        }
        // The value starts after the colon and any spaces.
        let mut start = colon + 1;
        while start < text.len() && matches!(bytes[start], b' ' | b'\t') {
            start += 1;
        }
        if start >= text.len() {
            continue;
        }
        if matches!(bytes[start], b'"' | b'\'') {
            let (span, single) = value_span(text, start, text.len(), b"");
            push_value(text, span, single, spans);
            continue;
        }
        // Inside a quoted header (`-H "Authorization: Bearer x"`): to the
        // quote's end, keeping the scheme.
        let enclosing = (word.range.start..name_start)
            .rev()
            .find(|&i| matches!(bytes[i], b'"' | b'\''))
            .filter(|&open| closing_quote(text, open) > colon);
        let end = match enclosing {
            Some(open) => closing_quote(text, open),
            None => {
                // Unquoted: the rest of this word, or the next word (and
                // the one after a scheme).
                let rest = word.range.end;
                if start < rest {
                    word_core_end(text, start, rest)
                } else {
                    let mut following = following.iter();
                    match following.next() {
                        Some(w) if is_scheme(&text[w.core.clone()].to_ascii_lowercase()) => {
                            if let Some(after) = following.next() {
                                hide_word(text, after, spans);
                            }
                            continue;
                        }
                        Some(w) => {
                            hide_word(text, w, spans);
                            continue;
                        }
                        None => continue,
                    }
                }
            }
        };
        let mut value_start = start;
        // Keep the scheme (`Bearer`) visible.
        let scheme_end = (start..end)
            .find(|&i| bytes[i].is_ascii_whitespace())
            .unwrap_or(end);
        if is_scheme(&text[start..scheme_end].to_ascii_lowercase()) && scheme_end < end {
            value_start = scheme_end;
            while value_start < end && bytes[value_start].is_ascii_whitespace() {
                value_start += 1;
            }
        }
        // Single quotes make `$ABC` literal text, never a reference.
        let single = enclosing.is_some_and(|open| bytes[open] == b'\'');
        push_value(text, value_start..end, single, spans);
    }
}

/// Where an unquoted value starting at `start` ends within a word ending at
/// `end`: before any trailing quote or separator.
fn word_core_end(text: &str, start: usize, end: usize) -> usize {
    let bytes = text.as_bytes();
    let mut stop = end;
    while stop > start && matches!(bytes[stop - 1], b'"' | b'\'' | b';' | b')' | b'`' | b',') {
        stop -= 1;
    }
    stop
}

/// Whether `bytes[i]` starts a token: the text's start or after a byte
/// that cannot be part of one.
fn boundary(bytes: &[u8], i: usize) -> bool {
    i == 0 || !bytes[i - 1].is_ascii_alphanumeric()
}

/// How many bytes from `start` are `allowed`.
fn run(bytes: &[u8], start: usize, allowed: impl Fn(u8) -> bool) -> usize {
    bytes[start..].iter().take_while(|b| allowed(**b)).count()
}

fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// Well-known token formats, wherever they appear.
fn known_tokens(text: &str, spans: &mut Vec<Range<usize>>) {
    // A prefix and the fewest token bytes that must follow it.
    const PREFIXED: [(&str, usize); 16] = [
        ("github_pat_", 20),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghu_", 16),
        ("ghs_", 16),
        ("ghr_", 16),
        ("sk-ant-", 16),
        ("sk-", 16),
        ("sk_live_", 16),
        ("sk_test_", 16),
        ("rk_live_", 16),
        ("glpat-", 16),
        ("xapp-", 10),
        ("npm_", 30),
        ("AIza", 30),
        ("hf_", 30),
    ];
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !boundary(bytes, i) || !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let rest = &text[i..];
        let mut matched = None;
        for (prefix, min) in PREFIXED {
            if rest.starts_with(prefix) {
                let body = run(bytes, i + prefix.len(), token_byte);
                if body >= min {
                    matched = Some(prefix.len() + body);
                }
                break;
            }
        }
        // Slack: xoxb-, xoxp-, xoxa-, xoxr-, xoxs-, xoxe-…
        if matched.is_none()
            && rest.len() > 5
            && rest.starts_with("xox")
            && bytes[i + 3].is_ascii_lowercase()
            && bytes[i + 4] == b'-'
        {
            let body = run(bytes, i + 5, token_byte);
            if body >= 10 {
                matched = Some(5 + body);
            }
        }
        // AWS access key ids: AKIA or ASIA and 16 upper-case letters or
        // digits.
        if matched.is_none() && (rest.starts_with("AKIA") || rest.starts_with("ASIA")) {
            let body = run(bytes, i + 4, |b| {
                b.is_ascii_uppercase() || b.is_ascii_digit()
            });
            if body == 16 {
                matched = Some(20);
            }
        }
        // A JWT: three base64url parts, the first a JSON header.
        if matched.is_none() && rest.starts_with("eyJ") {
            let b64 = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=');
            let first = run(bytes, i, b64);
            let second_start = i + first + 1;
            if first >= 10 && bytes.get(i + first) == Some(&b'.') {
                let second = run(bytes, second_start, b64);
                if second >= 10 && bytes.get(second_start + second) == Some(&b'.') {
                    let third = run(bytes, second_start + second + 1, b64);
                    matched = Some(first + 1 + second + 1 + third);
                }
            }
        }
        match matched {
            Some(len) => {
                spans.push(i..i + len);
                i += len;
            }
            None => i += 1,
        }
    }
}

/// The user and password in `scheme://user:pass@host`, or a long user part
/// alone (a token used as the user).
fn url_credentials(text: &str, spans: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut search = 0;
    while let Some(offset) = text[search..].find("://") {
        let start = search + offset + 3;
        search = start;
        let end = (start..bytes.len())
            .find(|&i| {
                matches!(
                    bytes[i],
                    b'/' | b'?' | b'#' | b'"' | b'\'' | b'>' | b')' | b'`'
                ) || bytes[i].is_ascii_whitespace()
            })
            .unwrap_or(bytes.len());
        let Some(at) = text[start..end].rfind('@') else {
            continue;
        };
        let user = &text[start..start + at];
        if !user.is_empty() && (user.contains(':') || user.len() >= 16) {
            spans.push(start..start + at);
        }
    }
}

/// The body of a PEM private key block.
fn private_keys(text: &str, spans: &mut Vec<Range<usize>>) {
    let mut search = 0;
    while let Some(offset) = text[search..].find("-----BEGIN ") {
        let begin = search + offset;
        let Some(header_end) = text[begin + 11..].find("-----").map(|i| begin + 11 + i + 5) else {
            break;
        };
        search = header_end;
        if !text[begin..header_end].contains("PRIVATE KEY") {
            continue;
        }
        let end = text[header_end..]
            .find("-----END ")
            .map_or(text.len(), |i| header_end + i);
        spans.push(header_end..end);
        search = end.max(header_end);
    }
}

#[cfg(test)]
mod tests;
