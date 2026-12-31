//! Rendering escalated questions, cleaning and resolving replies, and reading
//! repository context from `.git`.

use super::{Answer, Asker, Question, CUT_NOTE, MAX_ANSWER};
use std::path::{Path, PathBuf};

/// The direct message that escalates `questions`.
pub fn render(asker: &Asker<'_>, questions: &[Question], minutes: u64) -> String {
    let Asker {
        reference,
        agent,
        host,
        cwd,
        session,
    } = asker;
    let mut lines = vec![format!("[Question {reference} from @{agent} on {host}]")];
    let working = if cwd.is_empty() { "unknown" } else { cwd };
    lines.push(match repository(Path::new(cwd)) {
        Some((repo, branch)) => format!("Working on: {working} ({repo} @ {branch})"),
        None => format!("Working on: {working}"),
    });
    lines.push(format!("session {session}"));
    let several = questions.len() > 1;
    for (index, question) in questions.iter().enumerate() {
        let numbered = if several {
            format!("({}/{}) ", index + 1, questions.len())
        } else {
            String::new()
        };
        lines.push(match question.header.as_str() {
            "" => format!("{numbered}{}", question.text),
            header => format!("{numbered}{header}: {}", question.text),
        });
        for (number, choice) in question.options.iter().enumerate() {
            lines.push(match choice.description.as_str() {
                "" => format!("{}. {}", number + 1, choice.label),
                description => format!("{}. {} — {description}", number + 1, choice.label),
            });
        }
        lines.push(
            match (question.options.is_empty(), question.multi, question.free) {
                (true, _, _) => "free text".to_string(),
                (false, true, true) => {
                    "Choose one or more (comma-separated numbers), or answer in free text."
                        .to_string()
                }
                (false, true, false) => "Choose one or more (comma-separated numbers).".into(),
                (false, false, true) => "Choose a number, or answer in free text.".into(),
                (false, false, false) => "Choose a number.".into(),
            },
        );
    }
    let form = if several {
        let each = vec!["<n|text>"; questions.len()].join("; ");
        format!("answer {reference} {each} (one per question, in order)")
    } else {
        format!("answer {reference} <n|text>")
    };
    lines.push(format!(
        "Reply: {form}. Expires in {minutes} min; the agent continues without it."
    ));
    lines.join("\n")
}

/// Whether `word` is a question reference: `q` and 8 hex digits, any case.
pub fn is_reference(word: &str) -> bool {
    word.len() == 9
        && word.as_bytes()[0].eq_ignore_ascii_case(&b'q')
        && word[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// `text` made safe to type into a session: escape sequences (CSI, OSC and
/// the rest) dropped, then on one line (`policy::one_line`: control, format
/// and line-separator characters become spaces, brackets parentheses,
/// whitespace runs collapse), and at most `MAX_ANSWER` characters.
pub fn clean(text: &str) -> String {
    capped(crate::relay::delivery::policy::one_line(&without_escapes(
        text,
    )))
}

/// `text` as a structured answer takes it (OpenCode's reply): escape
/// sequences and control characters out, nothing else rewritten, so
/// brackets and the sender's own spacing stay as written.
pub fn structured(text: &str) -> String {
    let plain: String = without_escapes(text)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    capped(plain.trim().to_string())
}

fn capped(line: String) -> String {
    if line.chars().count() <= MAX_ANSWER {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_ANSWER - 1).collect();
    cut.push('…');
    cut
}

/// Skips CSI parameters and intermediates up to a final byte.
fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for c in chars.by_ref() {
        if ('\u{40}'..='\u{7e}').contains(&c) {
            break;
        }
    }
}

/// Skips OSC, DCS, SOS, PM, and APC sequences up to BEL or ST (`ESC \`).
fn skip_string_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        if c == '\u{7}' || c == '\u{9c}' {
            break;
        }
        if c == '\u{1b}' {
            chars.next_if_eq(&'\\');
            break;
        }
    }
}

/// Skips the body of an escape sequence after `\u{1b}`.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => skip_csi(chars),
        Some(']' | 'P' | 'X' | '^' | '_') => skip_string_escape(chars),
        // Any other escape is two characters long.
        _ => {}
    }
}

/// `text` without terminal escape sequences.
fn without_escapes(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => skip_escape(&mut chars),
            // C1 CSI.
            '\u{9b}' => skip_csi(&mut chars),
            c => plain.push(c),
        }
    }
    plain
}

/// `answer <ref> <rest>` or `answer <ref>: <rest>` (the verb in any case):
/// the reference, lower case, and the rest, `clean`ed (empty when none).
pub fn parse_answer(text: &str) -> Option<(String, String)> {
    parse_answer_with(text, clean)
}

/// `parse_answer`, with the rest as a structured answer takes it
/// (`structured`).
pub fn parse_structured_answer(text: &str) -> Option<(String, String)> {
    parse_answer_with(text, structured)
}

fn parse_answer_with(text: &str, tidy: fn(&str) -> String) -> Option<(String, String)> {
    let text = text.trim_start();
    let (verb, rest) = text.split_once(char::is_whitespace)?;
    if !verb.eq_ignore_ascii_case("answer") {
        return None;
    }
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| c.is_whitespace() || c == ':')
        .unwrap_or(rest.len());
    let (reference, rest) = rest.split_at(end);
    if !is_reference(reference) {
        return None;
    }
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim();
    Some((reference.to_ascii_lowercase(), tidy(rest)))
}

/// The answers `rest` gives `questions`, one per question (`;` between
/// them when there are several); or why it cannot be read.
pub fn resolve(questions: &[Question], rest: &str) -> Result<Vec<Answer>, String> {
    resolve_with(questions, rest, clean)
}

/// `resolve`, with free text as a structured answer takes it.
pub fn resolve_structured(questions: &[Question], rest: &str) -> Result<Vec<Answer>, String> {
    resolve_with(questions, rest, structured)
}

fn resolve_with(
    questions: &[Question],
    rest: &str,
    tidy: fn(&str) -> String,
) -> Result<Vec<Answer>, String> {
    if rest.is_empty() {
        return Err("give a number or text after the reference".into());
    }
    let parts: Vec<&str> = if questions.len() > 1 {
        rest.split(';').map(str::trim).collect()
    } else {
        vec![rest]
    };
    if parts.len() != questions.len() || parts.iter().any(|part| part.is_empty()) {
        return Err(format!(
            "answer each of the {} questions in order, separated by ;",
            questions.len()
        ));
    }
    questions
        .iter()
        .zip(parts)
        .map(|(question, part)| resolve_one(question, part, tidy))
        .collect()
}

fn resolve_one(
    question: &Question,
    part: &str,
    tidy: fn(&str) -> String,
) -> Result<Answer, String> {
    let numbers: Option<Vec<usize>> = (!question.options.is_empty())
        .then(|| {
            part.split(',')
                .map(|number| number.trim().parse::<usize>().ok())
                .collect()
        })
        .flatten();
    let choose = || format!("choose a number from 1 to {}", question.options.len());
    let text = || {
        let words = tidy(part);
        Answer {
            values: vec![words.clone()],
            shown: words,
            brief: None,
        }
    };
    let Some(numbers) = numbers else {
        if !question.free {
            return Err(choose());
        }
        return Ok(text());
    };
    // A number that names no option is free text when the question takes it.
    if question.free
        && numbers
            .iter()
            .any(|&number| number == 0 || number > question.options.len())
    {
        return Ok(text());
    }
    if numbers.len() > 1 && !question.multi {
        return Err("this question takes one choice".into());
    }
    let mut chosen: Vec<usize> = Vec::new();
    for number in numbers {
        if number == 0 || number > question.options.len() {
            return Err(choose());
        }
        if !chosen.contains(&number) {
            chosen.push(number);
        }
    }
    let values: Vec<String> = chosen
        .iter()
        .map(|number| question.options[number - 1].label.clone())
        .collect();
    let shown = chosen
        .iter()
        .zip(&values)
        .map(|(number, label)| format!("{number}. {label}"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Answer {
        values,
        shown,
        brief: Some(numbered(chosen.iter().copied())),
    })
}

/// Chosen option `numbers` (counted from 1) as `brief` gives them:
/// "option 2" or "options 1, 3", so no number reads as typed words.
pub fn numbered(numbers: impl Iterator<Item = usize>) -> String {
    let numbers: Vec<String> = numbers.map(|number| number.to_string()).collect();
    let word = if numbers.len() == 1 {
        "option"
    } else {
        "options"
    };
    format!("{word} {}", numbers.join(", "))
}

/// `brief` with the words typed beside its choices, marked as typed so
/// they never read as more choices.
pub fn with_typed(brief: &str, words: &str) -> String {
    format!("{brief}; typed: {words}")
}

/// The line the session is given for `answers`. Where it would pass
/// `MAX_ANSWER`, each answer goes in its `brief` form (its chosen options
/// by number alone, so words typed after them, where a condition often
/// comes last, are kept); where even that does not fit, the line is cut
/// and says so (`CUT_NOTE`).
pub fn answer_line(reference: &str, questions: &[Question], answers: &[Answer]) -> String {
    let tidy = |shown: String| crate::relay::delivery::policy::one_line(&without_escapes(&shown));
    let mut body = tidy(answers_shown(questions, answers, |answer| {
        answer.shown.clone()
    }));
    if body.chars().count() > MAX_ANSWER {
        body = tidy(answers_shown(questions, answers, |answer| {
            answer.brief.clone().unwrap_or_else(|| answer.shown.clone())
        }));
    }
    if body.chars().count() > MAX_ANSWER {
        let keep = MAX_ANSWER - CUT_NOTE.chars().count();
        body = body
            .chars()
            .take(keep)
            .collect::<String>()
            .trim_end()
            .to_string()
            + CUT_NOTE;
    }
    format!("[Answer to question {reference}] {body}")
}

fn answers_shown(
    questions: &[Question],
    answers: &[Answer],
    show: impl Fn(&Answer) -> String,
) -> String {
    if let [answer] = answers {
        return show(answer);
    }
    questions
        .iter()
        .zip(answers)
        .map(|(question, answer)| {
            let name = if question.header.is_empty() {
                &question.text
            } else {
                &question.header
            };
            format!("{name}: {}", show(answer))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The line a session that is still running is given when its question
/// expires.
pub fn expired_line(reference: &str) -> String {
    format!("[Question {reference} expired without an answer; continue without it]")
}

/// The repository `cwd` is in and its branch (or short commit), read from
/// its `.git` without running git; `None` outside a repository.
pub fn repository(cwd: &Path) -> Option<(String, String)> {
    if cwd.as_os_str().is_empty() {
        return None;
    }
    let (top, git_dir) = cwd.ancestors().find_map(|dir| {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some((dir.to_path_buf(), dot_git));
        }
        // A worktree or submodule: `gitdir: <path>`.
        let file = std::fs::read_to_string(&dot_git).ok()?;
        let target = PathBuf::from(file.trim().strip_prefix("gitdir:")?.trim());
        Some((dir.to_path_buf(), dir.join(target)))
    })?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let branch = match head.strip_prefix("ref:") {
        Some(reference) => {
            let reference = reference.trim();
            reference
                .strip_prefix("refs/heads/")
                .unwrap_or(reference)
                .to_string()
        }
        None => head.chars().take(7).collect(),
    };
    // A linked worktree keeps its config in the common directory.
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .map(|common| git_dir.join(common.trim()))
        .unwrap_or(git_dir);
    let repo = std::fs::read_to_string(common.join("config"))
        .ok()
        .and_then(|config| origin_name(&config))
        .or_else(|| Some(top.file_name()?.to_string_lossy().into_owned()))?;
    (!branch.is_empty()).then_some((repo, branch))
}

/// The repository name in `origin`'s URL in a git config.
fn origin_name(config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_origin = line.replace(' ', "") == "[remote\"origin\"]";
            continue;
        }
        let Some(url) = line
            .strip_prefix("url")
            .and_then(|rest| rest.trim_start().strip_prefix('='))
            .filter(|_| in_origin)
        else {
            continue;
        };
        let url = url.trim().trim_end_matches('/');
        let name = url.rsplit(['/', ':']).next()?;
        let name = name.strip_suffix(".git").unwrap_or(name);
        return (!name.is_empty()).then(|| name.to_string());
    }
    None
}
