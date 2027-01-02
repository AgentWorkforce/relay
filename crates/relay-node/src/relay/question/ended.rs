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
/// tables, headings and inline code are left out. What follows it does not
/// matter: the paragraph that introduces a code block is still the last
/// thing said.
fn last_paragraph(message: &str) -> Option<String> {
    let mut last: Vec<&str> = Vec::new();
    // The next line starts a paragraph of its own.
    let mut ended = true;
    let mut fence: Option<(char, usize)> = None;
    // Up to the next empty line.
    let (mut quoted, mut table) = (false, false);
    // Indented text after an empty line continues a list item, else is code.
    let mut list = false;
    for line in message.lines() {
        let trimmed = line.trim();
        if let Some((mark, length)) = fence {
            let (found, rest) = run(trimmed, mark);
            if found >= length && rest.is_empty() {
                fence = None;
            }
            continue;
        }
        if trimmed.is_empty() {
            (ended, quoted, table) = (true, false, false);
            continue;
        }
        let indented = line.starts_with("    ") || line.starts_with('\t');
        if indented && ended && !list {
            continue;
        }
        if let Some(open) = opening_fence(trimmed) {
            fence = Some(open);
            (ended, quoted, table) = (true, false, false);
            continue;
        }
        let item = list_item(trimmed);
        if trimmed.starts_with('>') {
            quoted = true;
        } else if item {
            quoted = false;
        }
        if quoted || table || trimmed.starts_with('|') {
            continue;
        }
        if table_rule(trimmed) && !ended {
            // The line above was the table's header.
            last.pop();
            table = true;
            continue;
        }
        if underline(trimmed) && !ended {
            // The lines above were a heading.
            last.clear();
            ended = true;
            continue;
        }
        if heading(trimmed) || rule(trimmed) {
            ended = true;
            continue;
        }
        if item || !indented {
            list = item || (list && !ended);
        }
        if std::mem::take(&mut ended) {
            last.clear();
        }
        last.push(trimmed);
    }
    (!last.is_empty()).then(|| without_code(&last.join("\n")))
}

/// How many `mark`s `text` starts with, and what follows them.
fn run(text: &str, mark: char) -> (usize, &str) {
    let rest = text.trim_start_matches(mark);
    (text.len() - rest.len(), rest)
}

fn opening_fence(line: &str) -> Option<(char, usize)> {
    ['`', '~'].into_iter().find_map(|mark| {
        let (length, info) = run(line, mark);
        (length >= 3 && !(mark == '`' && info.contains('`'))).then_some((mark, length))
    })
}

fn list_item(line: &str) -> bool {
    let after = line.strip_prefix(['-', '*', '+']).or_else(|| {
        let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
        (rest.len() < line.len())
            .then(|| rest.strip_prefix(['.', ')']))
            .flatten()
    });
    after.is_some_and(|after| after.starts_with([' ', '\t'])) && !rule(line)
}

fn heading(line: &str) -> bool {
    let (level, rest) = run(line, '#');
    (1..=6).contains(&level) && (rest.is_empty() || rest.starts_with([' ', '\t']))
}

/// The line under a heading's text.
fn underline(line: &str) -> bool {
    line.len() >= 2 && ['=', '-'].iter().any(|mark| run(line, *mark).1.is_empty())
}

/// A horizontal rule.
fn rule(line: &str) -> bool {
    ['-', '*', '_'].iter().any(|mark| {
        line.matches(*mark).count() >= 3 && line.chars().all(|c| c == *mark || c.is_whitespace())
    })
}

/// The line between a table's header and its rows.
fn table_rule(line: &str) -> bool {
    line.contains('|')
        && line.contains('-')
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':') || c.is_whitespace())
}

/// `text` with each `inline code` span replaced by a plain word. A span
/// closes with as many backticks as opened it.
fn without_code(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('`') {
        out.push_str(&rest[..at]);
        let (length, mut after) = run(&rest[at..], '`');
        let inside = after;
        rest = loop {
            let Some(close) = after.find('`') else {
                // Never closed: plain backticks.
                break inside;
            };
            let (found, tail) = run(&after[close..], '`');
            if found == length {
                out.push_str("code");
                break tail;
            }
            after = tail;
        };
    }
    out.push_str(rest);
    out
}

/// `text` with each "quotation" replaced by a plain word.
fn without_quotes(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['"', '“', '‘', '\'']) {
        let (before, quoted) = rest.split_at(at);
        out.push_str(before);
        let open = quoted.chars().next().unwrap_or('"');
        let inner = &quoted[open.len_utf8()..];
        // An apostrophe opens nothing.
        let opens = open != '\''
            || out
                .chars()
                .next_back()
                .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '*' | '_'));
        match opens.then(|| closing(inner, open)).flatten() {
            Some((end, after)) if end <= MAX_QUOTE => {
                out.push_str("quote");
                rest = &inner[after..];
            }
            _ => {
                out.push(open);
                rest = inner;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Where the quotation `open` started ends in `inner`, and what follows its
/// closing mark starts.
fn closing(inner: &str, open: char) -> Option<(usize, usize)> {
    let marks: &[char] = match open {
        '‘' => &['’'],
        '\'' => &['\''],
        _ => &['"', '”'],
    };
    inner.match_indices(marks).find_map(|(at, mark)| {
        let after = at + mark.len();
        let apostrophe = matches!(open, '‘' | '\'')
            && inner[after..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric);
        (!apostrophe).then_some((at, after))
    })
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
            "Should I push it?\n\n---",
            "Done.\n\n- It's in.\n\n    Should I push it?",
            "#12 or #14?",
            "Don't we need the users' consent?",
            "```text\na\n```\nShould I push it?",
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
            "Ready? | Result\n--- | ---\nDone? | Yes",
            "All set.\n\nWhat next?\n==========",
            "What next?\n---\n\nNothing.",
            "Example:\n\n    ready?",
            "Example:\n\n\tready?",
            "Literal: ``what? more``",
            "It runs ``SELECT ? FROM `users` ``.",
            "It prints `Should I\ndeploy? now`.",
            "Example:\n\n````markdown\n```text\nready?\n```\n````",
            "```\n```not closed\nready?\n```",
            "The dialog says \"Delete\nthis file?\" first.",
            "The dialog says ‘Don’t you want it?’ first.",
            "The dialog says 'Don't you want it?' first.",
            "> The dialog asks\nDelete this file?",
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
