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

mod fields;
mod tokens;
mod values;
mod words;

use std::ops::Range;
use tokens::{known_tokens, private_keys, url_credentials};
use words::words;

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

/// Write out controls (except newlines and tabs), direction marks, Unicode
/// separators and invisible formatting characters so approvers can see them.
fn escape_invisible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let invisible = (c.is_control() && c != '\n' && c != '\t')
            || is_default_ignorable(c)
            || matches!(c,
                // Line and paragraph separators.
                '\u{2028}'..='\u{2029}'
                // Spaces other than U+0020 and the Braille blank: they look
                // like a space, but the shell keeps them inside the word.
                | '\u{00A0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200A}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{2800}'
                // Interlinear annotation characters.
                | '\u{FFF9}'..='\u{FFFB}'
                // Combining overlays (canonical combining class 1), which
                // change how the previous character looks.
                | '\u{0334}'..='\u{0338}'
                | '\u{1CD4}'
                | '\u{1CE2}'..='\u{1CE8}'
                | '\u{20D2}'..='\u{20D3}'
                | '\u{20D8}'..='\u{20DA}'
                | '\u{20E5}'..='\u{20E6}'
                | '\u{20EA}'..='\u{20EB}'
                | '\u{10A39}'
                | '\u{16AF0}'..='\u{16AF4}'
                | '\u{1BC9E}'
                | '\u{1D167}'..='\u{1D169}'
            );
        if invisible {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Unicode's `Default_Ignorable_Code_Point` property (DerivedCoreProperties),
/// characters that render as nothing when not supported: soft hyphen,
/// fillers, variation selectors, bidi and zero-width marks, tags.
fn is_default_ignorable(c: char) -> bool {
    matches!(c,
        '\u{00AD}'
        | '\u{034F}'
        | '\u{061C}'
        | '\u{115F}'..='\u{1160}'
        | '\u{17B4}'..='\u{17B5}'
        | '\u{180B}'..='\u{180F}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}'
        | '\u{3164}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FEFF}'
        | '\u{FFA0}'
        | '\u{FFF0}'..='\u{FFF8}'
        | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}'
        | '\u{E0000}'..='\u{E0FFF}'
    )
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

#[cfg(test)]
mod tests;
