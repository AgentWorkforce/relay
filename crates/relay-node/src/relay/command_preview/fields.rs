//! Assignments, headers, and JSON fields whose names look sensitive.

use super::values::{
    closing_quote, hide_word, is_scheme, name_byte, open_quote, push_value, sensitive, shell_value,
    value_span, word_core_end, Word,
};
use std::ops::Range;

fn assignment_name_start(bytes: &[u8], word_start: usize, eq: usize) -> usize {
    let mut name_start = eq;
    while name_start > word_start && name_byte(bytes[name_start - 1]) {
        name_start -= 1;
    }
    name_start
}

fn assignment_span(
    text: &str,
    word: &Word,
    name_start: usize,
    eq: usize,
    script: bool,
    hard: usize,
) -> (Range<usize>, bool) {
    let bytes = text.as_bytes();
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
    let single = single || first == b'\'';
    (span, single)
}

/// `NAME=value`, `--flag=value` and `?name=value` in `word` whose name is
/// sensitive.
pub(super) fn assignments(
    text: &str,
    word: &Word,
    script: bool,
    hard: usize,
    spans: &mut Vec<Range<usize>>,
) {
    let bytes = text.as_bytes();
    let mut search = word.range.start;
    while let Some(offset) = text[search..word.range.end].find('=') {
        let eq = search + offset;
        search = eq + 1;
        let name_start = assignment_name_start(bytes, word.range.start, eq);
        if !sensitive(&text[name_start..eq]) {
            continue;
        }
        let (span, single) = assignment_span(text, word, name_start, eq, script, hard);
        push_value(text, span, single, spans);
    }
}

fn header_name_range(bytes: &[u8], word_start: usize, colon: usize) -> Range<usize> {
    let mut name_end = colon;
    // A JSON field's closing quote.
    if name_end > word_start && matches!(bytes[name_end - 1], b'"' | b'\'') {
        name_end -= 1;
    }
    let mut name_start = name_end;
    while name_start > word_start && name_byte(bytes[name_start - 1]) {
        name_start -= 1;
    }
    name_start..name_end
}

fn skip_spaces_and_tabs(bytes: &[u8], mut start: usize) -> usize {
    while start < bytes.len() && matches!(bytes[start], b' ' | b'\t') {
        start += 1;
    }
    start
}

fn skip_header_scheme(text: &str, start: usize, end: usize) -> usize {
    let bytes = text.as_bytes();
    // Keep the scheme (`Bearer`) visible.
    let scheme_end = (start..end)
        .find(|&i| bytes[i].is_ascii_whitespace())
        .unwrap_or(end);
    if !is_scheme(&text[start..scheme_end].to_ascii_lowercase()) || scheme_end >= end {
        return start;
    }
    let mut value_start = scheme_end;
    while value_start < end && bytes[value_start].is_ascii_whitespace() {
        value_start += 1;
    }
    value_start
}

fn redact_following_header_word(text: &str, following: &[Word], spans: &mut Vec<Range<usize>>) {
    let mut following = following.iter();
    match following.next() {
        Some(w) if is_scheme(&text[w.core.clone()].to_ascii_lowercase()) => {
            if let Some(after) = following.next() {
                hide_word(text, after, spans);
            }
        }
        Some(w) => hide_word(text, w, spans),
        None => {}
    }
}

fn redact_header_at(
    text: &str,
    word: &Word,
    colon: usize,
    following: &[Word],
    spans: &mut Vec<Range<usize>>,
) {
    let bytes = text.as_bytes();
    // A URL's scheme, never a header.
    if text[colon..].starts_with("://") {
        return;
    }
    let name = header_name_range(bytes, word.range.start, colon);
    // A URL's user (`https://oauth2:…@host`) is `url_credentials`'.
    if !sensitive(&text[name.clone()]) || text[..name.start].ends_with("//") {
        return;
    }
    // The value starts after the colon and any spaces.
    let start = skip_spaces_and_tabs(bytes, colon + 1);
    if start >= text.len() {
        return;
    }
    if matches!(bytes[start], b'"' | b'\'') {
        let (span, single) = value_span(text, start, text.len(), b"");
        push_value(text, span, single, spans);
        return;
    }
    // Inside a quoted header (`-H "Authorization: Bearer x"`): to the
    // quote's end, keeping the scheme.
    let enclosing = (word.range.start..name.start)
        .rev()
        .find(|&i| matches!(bytes[i], b'"' | b'\''))
        .filter(|&open| closing_quote(text, open) > colon);
    let end = match enclosing {
        Some(open) => closing_quote(text, open),
        None if start < word.range.end => word_core_end(text, start, word.range.end),
        None => {
            redact_following_header_word(text, following, spans);
            return;
        }
    };
    let value_start = skip_header_scheme(text, start, end);
    // Single quotes make `$ABC` literal text, never a reference.
    let single = enclosing.is_some_and(|open| bytes[open] == b'\'');
    push_value(text, value_start..end, single, spans);
}

/// `Authorization: value`, `"token": "value"` and other sensitive headers
/// or fields in `word`, with the `following` words.
pub(super) fn headers(
    text: &str,
    word: &Word,
    following: &[Word],
    spans: &mut Vec<Range<usize>>,
) {
    let mut search = word.range.start;
    while let Some(offset) = text[search..word.range.end].find(':') {
        let colon = search + offset;
        search = colon + 1;
        redact_header_at(text, word, colon, following, spans);
    }
}
