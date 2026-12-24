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
    let (redacted, redactions) = redact(command);
    let visible = escape_invisible(&redacted);
    let (text, truncated_from) = truncate(&visible, MAX_CHARS);
    Preview {
        text,
        redactions,
        truncated_from,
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
            group(MAX_CHARS),
            group(total)
        ));
    }
    if preview.redactions > 0 {
        out.push_str(&format!(
            "\n{} that looked like {} shown as {REDACTED}.",
            match preview.redactions {
                1 => "One value".to_string(),
                n => format!("{n} values"),
            },
            if preview.redactions == 1 {
                "a credential is"
            } else {
                "credentials are"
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
    let (redacted, _) = redact(description);
    let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let visible = escape_invisible(&collapsed);
    let (text, cut) = truncate(&visible, MAX_DESCRIPTION_CHARS);
    (!text.is_empty()).then(|| if cut.is_some() { text + "…" } else { text })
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
    let mut spans = Vec::new();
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

/// Programs whose `-p` never takes a password: a parent directory, a port,
/// a package, a process id, a patch hunk.
const PLAIN_DASH_P: [&str; 26] = [
    "mkdir", "cp", "mv", "install", "rsync", "ssh", "scp", "sftp", "git", "cargo", "rustup", "ps",
    "pgrep", "pkill", "lsof", "pytest", "python", "python3", "node", "ls", "tar", "patch",
    "kubectl", "nc", "netstat", "strace",
];

/// Programs whose `-p` may hold a password in the same word (`-pSECRET`).
const ATTACHED_DASH_P: [&str; 4] = ["mysql", "mariadb", "mysqldump", "mysqladmin"];

/// Words that only wrap the program that follows.
const WRAPPERS: [&str; 8] = [
    "sudo", "env", "exec", "time", "nice", "nohup", "command", "xargs",
];

/// What a pending flag or header does to the next word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// Hides it.
    Value,
    /// Hides what follows its `:` (`-u user:pass`).
    AfterColon,
}

/// Assignments, flags and headers, word by word.
fn words(text: &str, spans: &mut Vec<Range<usize>>) {
    let words = split_words(text);
    let mut next: Option<Next> = None;
    // The program of the current command, and the word after it.
    let mut program: Option<String> = None;
    let mut subcommand: Option<String> = None;
    let mut new_segment = true;
    for word in &words {
        let core = &text[word.core.clone()];
        let lower = core.to_ascii_lowercase();
        let raw = &text[word.range.clone()];
        let starts_nested = raw.starts_with(['"', '\'', '(', '`']) || raw.starts_with("$(");

        // A flag right after a flag means the first took no value
        // (`--private --source .`): read it as a flag in its own right.
        if let Some(pending) = next.take().filter(|_| !raw.starts_with('-')) {
            match pending {
                Next::AfterColon => {
                    if let Some(colon) = core.find(':') {
                        let start = word.core.start + colon + 1;
                        push_value(text, start..word.core.end, false, spans);
                    }
                }
                Next::Value => hide_word(text, word, spans),
            }
            // A value is never a program.
            new_segment = false;
            continue;
        }

        if new_segment || starts_nested {
            let candidate = lower.rsplit('/').next().unwrap_or_default().to_string();
            let assignment = core.contains('=') && !core.starts_with('-');
            if !assignment && !WRAPPERS.contains(&candidate.as_str()) && !candidate.is_empty() {
                program = Some(candidate);
                subcommand = None;
                new_segment = false;
            }
        } else if subcommand.is_none() && !lower.starts_with('-') {
            subcommand = Some(lower.clone());
        }
        if raw.ends_with(';') || matches!(raw, "&&" | "||" | "|" | ";" | "&") || raw.ends_with("&&")
        {
            new_segment = true;
        }

        assignments(text, word, spans);
        headers(text, word, &words, spans);

        let secret_flag = (lower.starts_with("--") && !lower.contains('=') && sensitive(&lower))
            || lower == "bearer"
            || (lower == "-a" && program.as_deref() == Some("redis-cli"))
            || (core == "-p" && dash_p_secret(program.as_deref(), subcommand.as_deref()));
        if secret_flag {
            next = Some(Next::Value);
        } else if matches!(lower.as_str(), "-u" | "--user" | "--proxy-user") {
            next = Some(Next::AfterColon);
        } else if core.len() > 2
            && core.starts_with("-p")
            && program
                .as_deref()
                .is_some_and(|p| ATTACHED_DASH_P.contains(&p))
        {
            push_value(text, word.core.start + 2..word.core.end, false, spans);
        }
    }
}

fn is_scheme(lower: &str) -> bool {
    matches!(
        lower,
        "bearer" | "basic" | "token" | "digest" | "negotiate" | "apikey" | "api-key"
    )
}

/// Whether `-p` of `program` may hold a password: unless the program is
/// one whose `-p` never does (a container tool's only when it logs in).
fn dash_p_secret(program: Option<&str>, subcommand: Option<&str>) -> bool {
    match program {
        Some("docker" | "podman" | "nerdctl" | "helm" | "oras") => subcommand == Some("login"),
        Some(program) => !PLAIN_DASH_P.contains(&program),
        None => true,
    }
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
fn assignments(text: &str, word: &Word, spans: &mut Vec<Range<usize>>) {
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
        let (mut span, single) = value_span(text, eq + 1, word.range.end, b"&#;\"'),}|`");
        // `${NAME}` keeps its closing brace.
        if text[span.clone()].starts_with("${") && bytes.get(span.end) == Some(&b'}') {
            span.end += 1;
        }
        // `"TOKEN=a b"`: the whole assignment is quoted, so its value runs
        // to that quote's end.
        if span.end == word.range.end
            || bytes
                .get(span.end)
                .is_some_and(|b| *b == b'"' || *b == b'\'')
        {
            if let Some(open) = open_quote(text, word).filter(|open| *open < name_start) {
                span.end = closing_quote(text, open);
            }
        }
        push_value(text, span, single, spans);
    }
}

/// `Authorization: value`, `"token": "value"` and other sensitive headers
/// or fields in `word`.
fn headers(text: &str, word: &Word, words: &[Word], spans: &mut Vec<Range<usize>>) {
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
        if !sensitive(&text[name_start..name_end]) {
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
                    let mut following = words.iter().filter(|w| w.range.start >= start);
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
        push_value(text, value_start..end, false, spans);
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
