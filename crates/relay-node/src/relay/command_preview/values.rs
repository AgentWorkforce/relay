//! Quoting, word-splitting, and value-span primitives for command redaction.

use std::ops::Range;

/// Whether a name (of a variable, flag, header or field) looks like it
/// holds a credential.
pub(super) fn sensitive(name: &str) -> bool {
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
pub(super) fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// Where the quote opened at `open` (the quote's byte offset) closes:
/// the closing quote's offset, or the text's end when it never does.
pub(super) fn closing_quote(text: &str, open: usize) -> usize {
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
pub(super) fn variable_reference(value: &str) -> bool {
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
pub(super) struct Word {
    pub(super) range: Range<usize>,
    pub(super) core: Range<usize>,
}

pub(super) fn split_words(text: &str) -> Vec<Word> {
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
pub(super) fn value_span(
    text: &str,
    start: usize,
    limit: usize,
    delimiters: &[u8],
) -> (Range<usize>, bool) {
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
pub(super) fn push_value(
    text: &str,
    span: Range<usize>,
    single_quoted: bool,
    spans: &mut Vec<Range<usize>>,
) {
    if span.start >= span.end {
        return;
    }
    if !single_quoted && variable_reference(&text[span.clone()]) {
        return;
    }
    if runs_code(text, &span) {
        // A substitution makes its secret at run time, and hiding it would
        // hide code the approver is about to run.
        return;
    }
    spans.push(span);
}

/// Whether the shell runs code from inside `span`: `span` holds, or lies
/// within, a `$(…)` or `` `…` `` outside single quotes, or a `<(…)` or
/// `>(…)` outside any quotes.
pub(super) fn runs_code(text: &str, span: &Range<usize>) -> bool {
    let bytes = text.as_bytes();
    let opens = |i: usize| bytes.get(i + 1) == Some(&b'(');
    let mut quote: Option<u8> = None;
    // Open substitutions: parentheses deep, and whether in backticks.
    let (mut depth, mut tick) = (0usize, false);
    let mut i = 0;
    while i < span.end.min(bytes.len()) {
        if i >= span.start && (depth > 0 || tick) {
            return true;
        }
        let b = bytes[i];
        if quote == Some(b'\'') {
            if b == b'\'' {
                quote = None;
            }
            i += 1;
            continue;
        }
        let double = quote.is_some();
        match b {
            b'\\' => i += 1,
            b'"' => quote = if double { None } else { Some(b) },
            b'\'' if !double => quote = Some(b),
            b'`' => tick = !tick,
            b'$' if opens(i) => {
                depth += 1;
                i += 1;
            }
            b'<' | b'>' if !double && opens(i) => {
                depth += 1;
                i += 1;
            }
            b'(' if depth > 0 => depth += 1,
            b')' if depth > 0 => depth -= 1,
            _ => {}
        }
        if i >= span.start && (depth > 0 || tick) {
            return true;
        }
        i += 1;
    }
    false
}

/// The quote a word opens and does not close, with its offset.
pub(super) fn open_quote(text: &str, word: &Word) -> Option<usize> {
    let bytes = text.as_bytes();
    let first = word.range.start;
    let q = bytes[first];
    if !matches!(q, b'"' | b'\'') {
        return None;
    }
    (closing_quote(text, first) >= word.range.end).then_some(first)
}

/// For each byte of `text`, whether it is inside quotes (or escaped), as a
/// shell reads it.
pub(super) fn quoted_bytes(text: &str) -> Vec<bool> {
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
pub(super) fn quote_region_ends(text: &str) -> Vec<usize> {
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
pub(super) fn ends_command(gap: Range<usize>, text: &str, quoted: &[bool]) -> bool {
    gap.into_iter()
        .any(|i| text.as_bytes()[i] == b'\n' && !quoted[i])
}

/// Whether `value` is a port, a port mapping or a process id
/// (`22`, `8080:80`, `127.0.0.1:8080:80/tcp`, `1234`).
pub(super) fn port_like(value: &str) -> bool {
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

/// An attached value from `start` in `word` (`-pVALUE`, `--body=VALUE`):
/// inside the word's own quote when it opens with one (`"-pabc"def`), and
/// every part the shell joins to it, within `hard`.
pub(super) fn attached(text: &str, word: &Word, start: usize, hard: usize) -> (Range<usize>, bool) {
    let first = text.as_bytes()[word.range.start];
    let inside = (matches!(first, b'"' | b'\'') && closing_quote(text, word.range.start) >= start)
        .then_some(first);
    shell_value(text, start, hard, hard, inside)
}

/// Hides what follows the first `:` of the argument starting at `start` in
/// `word` (`user:pass`), to the argument's end: its closing quote when it
/// opens one, which may be words later.
pub(super) fn after_colon(
    text: &str,
    word: &Word,
    start: usize,
    hard: usize,
    spans: &mut Vec<Range<usize>>,
) {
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

pub(super) fn is_scheme(lower: &str) -> bool {
    matches!(
        lower,
        "bearer" | "basic" | "token" | "digest" | "negotiate" | "apikey" | "api-key"
    )
}

/// Hides `word` whole, less its wrapping quotes; one opening a quote it
/// does not close hides up to that quote's end.
pub(super) fn hide_word(text: &str, word: &Word, spans: &mut Vec<Range<usize>>) {
    if let Some(open) = open_quote(text, word) {
        push_value(text, open + 1..closing_quote(text, open), true, spans);
        return;
    }
    let single = text.as_bytes()[word.range.start] == b'\'';
    push_value(text, word.core.clone(), single, spans);
}

/// A shell assignment's value from `start`: every quoted and unquoted part
/// the shell joins into one word (`''hunter2`, `"a"'b'c`), up to `limit`
/// outside quotes. A value that is one quoted part keeps its quotes
/// visible. The bool says whether that part was single-quoted.
pub(super) fn shell_value(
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

/// Where an unquoted value starting at `start` ends within a word ending at
/// `end`: before any trailing quote or separator.
pub(super) fn word_core_end(text: &str, start: usize, end: usize) -> usize {
    let bytes = text.as_bytes();
    let mut stop = end;
    while stop > start && matches!(bytes[stop - 1], b'"' | b'\'' | b';' | b')' | b'`' | b',') {
        stop -= 1;
    }
    stop
}
