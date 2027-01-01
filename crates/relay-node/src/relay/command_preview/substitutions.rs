//! Command and process substitutions (`$(…)`, `` `…` ``, `<(…)`, `>(…)`):
//! code the shell runs. A hidden value that holds one keeps it visible, so
//! the approver sees every command that runs, while the literal text
//! around it stays hidden.

use std::ops::Range;

use super::values::split_words;
use super::words::script_flag;

/// Programs that run a `-c` script as shell code.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "mksh", "ash"];

/// A substitution: its bytes, delimiters included, and its inside.
#[derive(Clone, Debug)]
pub(super) struct Substitution {
    pub(super) outer: Range<usize>,
    pub(super) inner: Range<usize>,
}

/// The outermost substitutions in `text`, read the way a shell reads them,
/// and those inside a single-quoted `-c` script (`bash -lc '…'`), which
/// the inner shell runs.
pub(super) fn substitutions(text: &str) -> Vec<Substitution> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    scan(bytes, 0, bytes.len(), None, Some(&mut found));
    let words = split_words(text);
    for i in 1..words.len() {
        let (flag, script) = (&words[i - 1], &words[i]);
        if bytes[script.range.start] != b'\'' || !script_flag(&text[flag.core.clone()]) {
            continue;
        }
        // Only a shell runs its `-c` script as shell code (`python -c '…'`
        // does not): the program is the word before the flags.
        let program = words[..i - 1]
            .iter()
            .rev()
            .find(|word| !text[word.core.clone()].starts_with('-'));
        let is_shell = program.is_some_and(|word| {
            let core = &text[word.core.clone()];
            SHELLS.contains(&core.rsplit('/').next().unwrap_or(core))
        });
        if !is_shell {
            continue;
        }
        let open = script.range.start;
        let Some(close) = text[open + 1..].find('\'').map(|i| open + 1 + i) else {
            continue;
        };
        scan(bytes, open + 1, close, None, Some(&mut found));
    }
    found.sort_by_key(|s| (s.outer.start, s.outer.end));
    found
}

/// Reads `bytes[i..end]` as shell code in a quoting context of its own,
/// up to `close` (a substitution's `)` or `` ` ``) outside quotes and
/// brackets. Returns the index just past `close`, or `end` when there is
/// no `close`; `None` when `close` never comes. Records each substitution
/// it passes at this level in `found`.
fn scan(
    bytes: &[u8],
    mut i: usize,
    end: usize,
    close: Option<u8>,
    mut found: Option<&mut Vec<Substitution>>,
) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let mut parens = 0usize;
    // Whether `#` here would start a comment.
    let mut word_start = true;
    while i < end {
        let b = bytes[i];
        if quote == Some(b'$') {
            // `$'…'`: a backslash escapes the next byte, `\'` included.
            match b {
                b'\\' => i += 2,
                b'\'' => {
                    quote = None;
                    i += 1;
                }
                _ => i += 1,
            }
            continue;
        }
        if quote == Some(b'\'') {
            if b == b'\'' {
                quote = None;
            }
            i += 1;
            continue;
        }
        let double = quote == Some(b'"');
        let opens = bytes.get(i + 1) == Some(&b'(');
        let opener = match b {
            b'\\' => {
                i += 2;
                word_start = false;
                continue;
            }
            b'`' if close == Some(b'`') => return Some(i + 1),
            b'`' => Some((1, b'`')),
            b'$' if opens => Some((2, b')')),
            b'<' | b'>' if opens && !double => Some((2, b')')),
            _ => None,
        };
        if let Some((len, inner_close)) = opener {
            let after = scan(bytes, i + len, end, Some(inner_close), None)?;
            if let Some(found) = found.as_deref_mut() {
                found.push(Substitution {
                    outer: i..after,
                    inner: i + len..after - 1,
                });
            }
            i = after;
            word_start = false;
            continue;
        }
        if double {
            if b == b'"' {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                quote = Some(b'$');
                i += 2;
                word_start = false;
                continue;
            }
            b'\'' | b'"' => quote = Some(b),
            b'#' if word_start => {
                while i < end && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'(' => parens += 1,
            b')' if parens > 0 => parens -= 1,
            b')' if close == Some(b')') => return Some(i + 1),
            _ => {}
        }
        word_start = b.is_ascii_whitespace() || matches!(b, b';' | b'&' | b'|' | b'(' | b')');
        i += 1;
    }
    close.is_none().then_some(end)
}

/// The parts of the hidden `span` that are not substitutions it holds. A
/// span holds one that lies inside it whole; a `value` span (a named value,
/// not a token format) also holds one it starts with, since some scanners
/// hide a word less its `$(` or only up to a space in it. A span that
/// starts inside one is a value written in the code and is kept as it is.
/// Parts that are only quotes or spaces are dropped.
pub(super) fn split_span(
    text: &str,
    span: Range<usize>,
    subs: &[Substitution],
    value: bool,
) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut at = span.start;
    for sub in subs {
        let whole = span.start <= sub.outer.start && sub.outer.end <= span.end;
        let starts = (sub.outer.start..=sub.inner.start).contains(&span.start);
        // Skip one that is not held, or that starts before what is left
        // of the span (a span may start inside the `$(` it holds).
        if !(whole || (value && starts)) || sub.inner.start < at {
            continue;
        }
        parts.push(at..sub.outer.start.max(at));
        at = sub.outer.end.min(span.end).max(at);
    }
    parts.push(at..span.end);
    parts.retain(|part| {
        text[part.clone()]
            .bytes()
            .any(|b| !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\''))
    });
    parts
}
