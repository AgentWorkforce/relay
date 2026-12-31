//! Extracting and decoding string literals from JavaScript code-mode calls.

/// The string literals a JS source gives as a `cmd` or `command` property
/// (`{cmd: "…"}`, `{"command": '…'}`): what a code-mode script hands
/// `tools.exec_command`. A command built any other way is not seen.
pub(crate) fn js_command_literals(source: &str) -> Vec<String> {
    js_literals(source)
        .into_iter()
        .filter(|(_, command)| *command)
        .map(|(literal, _)| literal)
        .collect()
}

/// Every string literal in a JS source, decoded.
#[cfg(test)]
pub(crate) fn js_string_literals(source: &str) -> Vec<String> {
    js_literals(source)
        .into_iter()
        .map(|(literal, _)| literal)
        .collect()
}

fn is_js_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$')
}

/// Whether the literal starting at `quote` is the value of a `cmd` or
/// `command` property: `cmd:`, `"cmd":` or `'command':` right before it.
fn is_command_value(chars: &[char], quote: usize) -> bool {
    let mut at = quote;
    let skip_space = |at: &mut usize| {
        while *at > 0 && chars[*at - 1].is_whitespace() {
            *at -= 1;
        }
    };
    skip_space(&mut at);
    if at == 0 || chars[at - 1] != ':' {
        return false;
    }
    at -= 1;
    skip_space(&mut at);
    let mut end = at;
    let quoted = at > 0 && matches!(chars[at - 1], '"' | '\'');
    if quoted {
        end -= 1;
    }
    let mut begin = end;
    while begin > 0 && is_js_ident(chars[begin - 1]) {
        begin -= 1;
    }
    let key: String = chars[begin..end].iter().collect();
    if key != "cmd" && key != "command" {
        return false;
    }
    if quoted {
        begin > 0 && chars[begin - 1] == chars[end]
    } else {
        begin == 0 || !(is_js_ident(chars[begin - 1]) || chars[begin - 1] == '.')
    }
}

/// Reserved words after which a `/` starts a regular expression, not a
/// division (not after a `.`, where they are property names). `await` is
/// one too: a code-mode cell is a module with top-level `await`. `of` and
/// `yield` can be identifiers, so they are not here.
const REGEX_AFTER_WORDS: [&str; 11] = [
    "return", "typeof", "case", "do", "else", "in", "void", "delete", "throw", "new", "await",
];

fn starts_regex(last: Option<char>, word: &str, word_after_dot: bool) -> bool {
    last.is_none_or(|prev| "(,=:[!&|?{};+-*%<>~^".contains(prev))
        || (last.is_some_and(|prev| prev.is_ascii_alphanumeric())
            && !word_after_dot
            && REGEX_AFTER_WORDS.contains(&word))
}

fn skip_line_comment(chars: &[char], mut at: usize) -> usize {
    while at < chars.len() && chars[at] != '\n' {
        at += 1;
    }
    at
}

fn skip_block_comment(chars: &[char], mut at: usize) -> usize {
    at += 2;
    while at < chars.len() && !(chars[at] == '*' && chars.get(at + 1) == Some(&'/')) {
        at += 1;
    }
    at + 2
}

fn skip_comment(chars: &[char], at: usize) -> Option<usize> {
    if chars[at] != '/' {
        return None;
    }
    match chars.get(at + 1) {
        Some('/') => Some(skip_line_comment(chars, at)),
        Some('*') => Some(skip_block_comment(chars, at)),
        _ => None,
    }
}

fn skip_regex(chars: &[char], mut at: usize) -> usize {
    at += 1;
    let mut class = false;
    while at < chars.len() && chars[at] != '\n' {
        match chars[at] {
            '\\' => at += 1,
            '[' => class = true,
            ']' => class = false,
            '/' if !class => break,
            _ => {}
        }
        at += 1;
    }
    at + 1
}

fn advance_word(
    chars: &[char],
    at: usize,
    last: Option<char>,
    word: &mut String,
    word_after_dot: &mut bool,
) {
    let c = chars[at];
    if !is_js_ident(c) {
        word.clear();
        return;
    }
    if at == 0 || !is_js_ident(chars[at - 1]) {
        word.clear();
        *word_after_dot = last == Some('.');
    }
    word.push(c);
}

/// The string literals in a JS source, decoded, each with whether it is a
/// `cmd`/`command` property's value: `"…"`, `'…'`, and template literals
/// without substitutions. Comments and regular expression literals are
/// skipped; a template with a `${…}` substitution is not a literal.
fn js_literals(source: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = source.chars().collect();
    let mut literals = Vec::new();
    // The last significant character outside literals and comments, and
    // the word it ends, to tell a regular expression from a division.
    let mut last: Option<char> = None;
    let mut word = String::new();
    // Whether that word follows a `.` (a property name).
    let mut word_after_dot = false;
    let mut at = 0;
    while at < chars.len() {
        if let Some(next) = skip_comment(&chars, at) {
            at = next;
            continue;
        }
        let c = chars[at];
        match c {
            '/' if starts_regex(last, &word, word_after_dot) => {
                at = skip_regex(&chars, at);
                last = Some('/');
                word.clear();
                continue;
            }
            quote @ ('"' | '\'' | '`') => {
                let command = is_command_value(&chars, at);
                let (literal, next) = js_literal(&chars, at + 1, quote);
                if let Some(literal) = literal {
                    literals.push((literal, command));
                }
                at = next;
                last = Some(quote);
                word.clear();
                continue;
            }
            c if c.is_whitespace() => {}
            c => {
                advance_word(&chars, at, last, &mut word, &mut word_after_dot);
                last = Some(c);
            }
        }
        at += 1;
    }
    literals
}

/// Skips a `${…}` template substitution starting at `$`, minding nested braces.
fn skip_template_substitution(chars: &[char], mut at: usize) -> usize {
    let mut depth = 0usize;
    at += 1;
    while at < chars.len() {
        match chars[at] {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        at += 1;
    }
    at + 1
}

/// Decodes one escape sequence whose indicator character is `escaped` and
/// whose body (if any) starts at `after`. Returns `None` for an undecodable
/// escape.
fn decode_escape(chars: &[char], escaped: char, after: usize, text: &mut String) -> Option<usize> {
    match escaped {
        'n' => text.push('\n'),
        'r' => text.push('\r'),
        't' => text.push('\t'),
        'b' => text.push('\u{8}'),
        'f' => text.push('\u{c}'),
        'v' => text.push('\u{b}'),
        '0' if !chars.get(after).is_some_and(char::is_ascii_digit) => text.push('\0'),
        '\r' => {
            return Some(if chars.get(after) == Some(&'\n') {
                after + 1
            } else {
                after
            });
        }
        '\n' | '\u{2028}' | '\u{2029}' => {}
        'x' => {
            let (decoded, next) = decode_hex_escape(chars, after)?;
            text.push(decoded);
            return Some(next);
        }
        'u' => {
            let (decoded, next) = decode_unicode_escape(chars, after)?;
            text.push_str(&decoded);
            return Some(next);
        }
        other => text.push(other),
    }
    Some(after)
}

fn decode_hex_escape(chars: &[char], at: usize) -> Option<(char, usize)> {
    let hex: String = chars.iter().skip(at).take(2).collect();
    if hex.len() != 2 {
        return None;
    }
    let decoded = u32::from_str_radix(&hex, 16)
        .ok()
        .and_then(char::from_u32)?;
    Some((decoded, at + 2))
}

/// One JS string literal whose body starts at `at`: its decoded text (`None`
/// for a template with a substitution, or one left unterminated) and the
/// index after its closing quote.
fn js_literal(chars: &[char], mut at: usize, quote: char) -> (Option<String>, usize) {
    let mut text = String::new();
    let mut substituted = false;
    while at < chars.len() {
        let c = chars[at];
        if c == quote {
            return ((!substituted).then_some(text), at + 1);
        }
        if quote != '`' && c == '\n' {
            return (None, at);
        }
        if quote == '`' && c == '$' && chars.get(at + 1) == Some(&'{') {
            substituted = true;
            at = skip_template_substitution(chars, at);
            continue;
        }
        if c != '\\' {
            text.push(c);
            at += 1;
            continue;
        }
        let Some(&escaped) = chars.get(at + 1) else {
            break;
        };
        match decode_escape(chars, escaped, at + 2, &mut text) {
            Some(next) => at = next,
            None => return (None, skip_to(chars, at + 2, quote)),
        }
    }
    (None, chars.len())
}

/// After an undecodable escape: the index after the literal's closing quote.
fn skip_to(chars: &[char], mut at: usize, quote: char) -> usize {
    while at < chars.len() {
        match chars[at] {
            '\\' => at += 2,
            c if c == quote => return at + 1,
            _ => at += 1,
        }
    }
    chars.len()
}

/// `\uXXXX` (pairing a surrogate with a following `\uXXXX`) or `\u{X…}`
/// whose body starts at `at`: the text and the index after it.
fn decode_unicode_escape(chars: &[char], at: usize) -> Option<(String, usize)> {
    let hex = |from: usize, count: usize| -> Option<u32> {
        let digits: String = chars.iter().skip(from).take(count).collect();
        (digits.len() == count && digits.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| u32::from_str_radix(&digits, 16).ok())
            .flatten()
    };
    if chars.get(at) == Some(&'{') {
        let close = (at + 1..chars.len().min(at + 9)).find(|&i| chars[i] == '}')?;
        let digits: String = chars[at + 1..close].iter().collect();
        let code = u32::from_str_radix(&digits, 16).ok()?;
        return Some((char::from_u32(code)?.to_string(), close + 1));
    }
    let first = hex(at, 4)?;
    if (0xD800..0xDC00).contains(&first)
        && chars.get(at + 4) == Some(&'\\')
        && chars.get(at + 5) == Some(&'u')
    {
        if let Some(second) = hex(at + 6, 4).filter(|s| (0xDC00..0xE000).contains(s)) {
            let code = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
            return Some((char::from_u32(code)?.to_string(), at + 10));
        }
    }
    Some((char::from_u32(first)?.to_string(), at + 4))
}
