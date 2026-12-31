//! Well-known token formats, URL credentials, and PEM private key blocks.

use std::ops::Range;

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

fn match_prefixed_token(rest: &str, bytes: &[u8], i: usize) -> Option<usize> {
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
    for (prefix, min) in PREFIXED {
        if rest.starts_with(prefix) {
            let body = run(bytes, i + prefix.len(), token_byte);
            return (body >= min).then_some(prefix.len() + body);
        }
    }
    None
}

fn match_slack_token(rest: &str, bytes: &[u8], i: usize) -> Option<usize> {
    // Slack: xoxb-, xoxp-, xoxa-, xoxr-, xoxs-, xoxe-…
    if rest.len() <= 5
        || !rest.starts_with("xox")
        || !bytes[i + 3].is_ascii_lowercase()
        || bytes[i + 4] != b'-'
    {
        return None;
    }
    let body = run(bytes, i + 5, token_byte);
    (body >= 10).then_some(5 + body)
}

fn match_aws_key(rest: &str, bytes: &[u8], i: usize) -> Option<usize> {
    // AWS access key ids: AKIA or ASIA and 16 upper-case letters or digits.
    if !rest.starts_with("AKIA") && !rest.starts_with("ASIA") {
        return None;
    }
    let body = run(bytes, i + 4, |b| {
        b.is_ascii_uppercase() || b.is_ascii_digit()
    });
    (body == 16).then_some(20)
}

fn match_jwt(rest: &str, bytes: &[u8], i: usize) -> Option<usize> {
    // A JWT: three base64url parts, the first a JSON header.
    if !rest.starts_with("eyJ") {
        return None;
    }
    let b64 = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=');
    let first = run(bytes, i, b64);
    if first < 10 || bytes.get(i + first) != Some(&b'.') {
        return None;
    }
    let second_start = i + first + 1;
    let second = run(bytes, second_start, b64);
    if second < 10 || bytes.get(second_start + second) != Some(&b'.') {
        return None;
    }
    let third = run(bytes, second_start + second + 1, b64);
    Some(first + 1 + second + 1 + third)
}

fn match_known_token(rest: &str, bytes: &[u8], i: usize) -> Option<usize> {
    match_prefixed_token(rest, bytes, i)
        .or_else(|| match_slack_token(rest, bytes, i))
        .or_else(|| match_aws_key(rest, bytes, i))
        .or_else(|| match_jwt(rest, bytes, i))
}

/// Well-known token formats, wherever they appear.
pub(super) fn known_tokens(text: &str, spans: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !boundary(bytes, i) || !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        match match_known_token(&text[i..], bytes, i) {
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
pub(super) fn url_credentials(text: &str, spans: &mut Vec<Range<usize>>) {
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
pub(super) fn private_keys(text: &str, spans: &mut Vec<Range<usize>>) {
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
