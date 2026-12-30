//! Courier PTY screen tail diagnostics and terminal-query replies.

use std::iter::Peekable;
use std::str::Chars;

/// The last few KB a courier printed, kept for the readiness-timeout log.
#[derive(Default)]
pub(super) struct ScreenTail {
    bytes: Vec<u8>,
}

fn skip_escape_sequence(chars: &mut Peekable<Chars<'_>>) {
    match chars.next() {
        // CSI: parameters, then one final byte in @..~.
        Some('[') => {
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
        // OSC: up to BEL or ST.
        Some(']') => {
            while let Some(next) = chars.next() {
                if next == '\x07' {
                    break;
                }
                if next == '\x1b' {
                    chars.next();
                    break;
                }
            }
        }
        _ => {}
    }
}

fn push_tail_char(out: &mut String, c: char) {
    match c {
        '\r' | '\n' => {
            if !out.ends_with(" | ") && !out.is_empty() {
                out.push_str(" | ");
            }
        }
        c if c.is_control() => {}
        c => out.push(c),
    }
}

impl ScreenTail {
    const KEEP: usize = 4096;

    pub(super) fn push(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
        if self.bytes.len() > Self::KEEP {
            let cut = self.bytes.len() - Self::KEEP;
            self.bytes.drain(..cut);
        }
    }

    /// What the courier is stuck on, from the readable text, as a fixed
    /// category: Muse's sign-in screen, a macOS Keychain refusal, the
    /// workspace trust prompt, a self-update, or nothing recognised.
    pub(super) fn stuck_on(&self) -> &'static str {
        let text = self.text().to_lowercase();
        if text.is_empty() {
            "nothing at all"
        } else if text.contains("keychain") {
            "a macOS Keychain refusal (unlock the Keychain or run `muse login`)"
        } else if text.contains("log in with browser")
            || text.contains("muse login")
            || text.contains("set an api key")
        {
            "Muse's sign-in screen (run `muse login`)"
        } else if text.contains("trust this workspace") {
            "the workspace trust prompt"
        } else if text.contains("updated") || text.contains("updating") {
            "a Muse self-update"
        } else {
            "a screen it did not recognise"
        }
    }

    /// The readable text: escape sequences removed, lines joined, at most 600 characters.
    pub(super) fn text(&self) -> String {
        let raw = String::from_utf8_lossy(&self.bytes);
        let mut out = String::new();
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                skip_escape_sequence(&mut chars);
            } else {
                push_tail_char(&mut out, c);
            }
        }
        let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
        let chars: Vec<char> = collapsed.chars().collect();
        let start = chars.len().saturating_sub(600);
        chars[start..].iter().collect()
    }
}

/// Answers the queries a terminal emulator answers, from a courier's output.
/// Muse asks for the cursor position (`CSI 6n`), device attributes
/// (`CSI c`), its foreground, background and palette colours (OSC 10, 11,
/// 4), the colour scheme (`CSI ?996n`) and keyboard protocol (`CSI ?u`)
/// before it starts; a sequence split across reads is answered once whole.
#[derive(Default)]
pub(super) struct TerminalQueries {
    carry: Vec<u8>,
}

impl TerminalQueries {
    pub(super) fn replies(&mut self, data: &[u8]) -> Vec<u8> {
        let mut input = std::mem::take(&mut self.carry);
        input.extend_from_slice(data);
        let mut out = Vec::new();
        let mut i = 0;
        let mut consumed = 0;
        while i < input.len() {
            if input[i] != 0x1b {
                i += 1;
                continue;
            }
            match query_at(&input[i..]) {
                Query::Complete { len, reply } => {
                    out.extend_from_slice(&reply);
                    i += len;
                    consumed = i;
                }
                Query::Partial => break,
                Query::None => {
                    i += 1;
                    consumed = i;
                }
            }
        }
        if i < input.len() {
            // An escape sequence may continue in the next read: keep it (bounded).
            let tail = &input[consumed.max(i)..];
            if tail.len() <= 64 {
                self.carry = tail.to_vec();
            }
        }
        out
    }
}

enum Query {
    Complete { len: usize, reply: Vec<u8> },
    Partial,
    None,
}

/// The query (and its reply) starting at an ESC byte.
fn query_at(bytes: &[u8]) -> Query {
    const FIXED: &[(&[u8], &[u8])] = &[
        (b"\x1b[6n", b"\x1b[1;1R"),
        (b"\x1b[c", b"\x1b[?62;22c"),
        (b"\x1b[0c", b"\x1b[?62;22c"),
        (b"\x1b[?996n", b"\x1b[?997;1n"),
        (b"\x1b[?u", b"\x1b[?0u"),
    ];
    for (query, reply) in FIXED {
        if bytes.starts_with(query) {
            return Query::Complete {
                len: query.len(),
                reply: reply.to_vec(),
            };
        }
        if query.starts_with(bytes) {
            return Query::Partial;
        }
    }
    // OSC <n>;?<BEL|ST> for 10 (foreground), 11 (background) and 4;<i> (palette).
    if bytes.starts_with(b"\x1b]") {
        // Whichever terminator comes first, BEL or ST, ends this sequence.
        let bel = bytes.iter().position(|&b| b == 0x07).map(|p| (p, p + 1));
        let st = bytes[2..]
            .windows(2)
            .position(|w| w == b"\x1b\\")
            .map(|p| (p + 2, p + 4));
        let Some(end) = [bel, st].into_iter().flatten().min_by_key(|(at, _)| *at) else {
            return if bytes.len() < 32 {
                Query::Partial
            } else {
                Query::None
            };
        };
        let body = &bytes[2..end.0];
        let reply = match body {
            b"10;?" => Some(b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\".to_vec()),
            b"11;?" => Some(b"\x1b]11;rgb:0000/0000/0000\x1b\\".to_vec()),
            _ => body
                .strip_prefix(b"4;")
                .and_then(|rest| rest.strip_suffix(b";?"))
                .filter(|index| !index.is_empty() && index.iter().all(u8::is_ascii_digit))
                .map(|index| {
                    let mut reply = b"\x1b]4;".to_vec();
                    reply.extend_from_slice(index);
                    reply.extend_from_slice(b";rgb:8080/8080/8080\x1b\\");
                    reply
                }),
        };
        return match reply {
            Some(reply) => Query::Complete { len: end.1, reply },
            None => Query::None,
        };
    }
    Query::None
}
