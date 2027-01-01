//! Whether an agent's final message leaves its person a question to answer.
//!
//! Only for harnesses whose turn ends with no structured signal. The rule is
//! narrow on purpose: a question mark in the final paragraph, outside code,
//! quotations, tables, headings and links. An offer ("let me know if…") is
//! not a question, and a question earlier in the message is missed rather
//! than guessed at, so `false` never means the agent has nothing to ask.

/// The longest quotation set aside as someone else's words.
const MAX_QUOTE: usize = 300;

/// Whether `message`, a turn's final message, ends on a question. Its text
/// goes no further than this answer.
pub(crate) fn ends_with_question(message: &str) -> bool {
    last_paragraph(message).is_some_and(|paragraph| asks(&without_quotes(&paragraph)))
}

/// The last paragraph that says something once code blocks, block quotes,
/// tables, headings and inline code are left out.
fn last_paragraph(message: &str) -> Option<String> {
    let mut last = String::new();
    let mut ended = false;
    let mut fence: Option<char> = None;
    for line in message.lines() {
        let trimmed = line.trim();
        let marker = ['`', '~']
            .into_iter()
            .find(|mark| trimmed.starts_with(&mark.to_string().repeat(3)));
        match (fence, marker) {
            (Some(open), Some(mark)) if open == mark => {
                fence = None;
                ended = true;
                continue;
            }
            (Some(_), _) => continue,
            (None, Some(mark)) => {
                fence = Some(mark);
                ended = true;
                continue;
            }
            (None, None) => {}
        }
        if trimmed.is_empty() {
            ended = true;
            continue;
        }
        if trimmed.starts_with(['>', '|', '#']) {
            continue;
        }
        if std::mem::take(&mut ended) {
            last.clear();
        }
        last.push_str(&without_code(trimmed));
        last.push('\n');
    }
    // What follows the last paragraph is code: the message ends on that, but
    // the paragraph that introduces it is still the last thing said.
    (!last.is_empty()).then_some(last)
}

/// `line` with each `inline code` span replaced by a plain word.
fn without_code(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some((before, after)) = rest.split_once('`') {
        out.push_str(before);
        let Some((_, tail)) = after.split_once('`') else {
            out.push_str(after);
            return out;
        };
        out.push_str("code");
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// `text` with each "quotation" on one line replaced by a plain word.
fn without_quotes(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['"', '“']) {
        let (before, quoted) = rest.split_at(at);
        out.push_str(before);
        let open = quoted.chars().next().map_or(1, char::len_utf8);
        let inner = &quoted[open..];
        match inner.find(['"', '”', '\n']) {
            Some(end) if !inner[end..].starts_with('\n') && end <= MAX_QUOTE => {
                out.push_str("quote");
                let close = inner[end..].chars().next().map_or(1, char::len_utf8);
                rest = &inner[end + close..];
            }
            _ => rest = inner,
        }
    }
    out.push_str(rest);
    out
}

/// Whether a word of `text` ends with a question mark. One inside a word, as
/// in a link's query, asks nothing.
fn asks(text: &str) -> bool {
    text.split_whitespace()
        .filter(|word| !word.contains("://"))
        .any(|word| {
            word.trim_end_matches([')', ']', '*', '_', '\'', '’', '"', '”', '!'])
                .ends_with(['?', '？', '؟'])
        })
}

#[cfg(test)]
mod tests {
    use super::ends_with_question;

    #[test]
    fn a_question_in_the_final_paragraph_is_one() {
        for message in [
            "Which one should I build?",
            "The parser is fixed.\n\nShould I open a PR?",
            "Done.\n\n**Should I push it?** It is one commit.",
            "Two ways:\n\n- keep `a?b`\n- drop it\n\nWhich do you prefer (the first is shorter)?",
            "Shall I run this?\n\n```sh\nmake all\n```",
            "どちらにしますか？",
        ] {
            assert!(ends_with_question(message), "{message}");
        }
    }

    #[test]
    fn offers_quotations_code_and_earlier_questions_are_not() {
        for message in [
            "",
            "All done.",
            "Let me know if you want the longer version.",
            "## Does it scale?\n\nYes, to a thousand rows.",
            "It works.\n\n## What next?",
            "The dialog now says \"Delete this file?\" before it acts.",
            "The dialog now says “Delete this file?” before it acts.",
            "I replied.\n\n> Should we ship it?",
            "The query is `select ?`.",
            "See https://example.test/find?q=1 for the list.",
            "See https://example.test/find? for the list.",
            "Run it:\n\n```\nwhat?\n```",
            "| Ready? | Yes |\n| --- | --- |",
        ] {
            assert!(!ends_with_question(message), "{message}");
        }
    }

    #[test]
    fn unclosed_marks_do_not_hide_or_panic() {
        assert!(ends_with_question("Use the 5\" one?"));
        assert!(ends_with_question("Keep the ` as it is?"));
        assert!(!ends_with_question("```\nnever closed?"));
    }
}
