//! Bounded wildcard matching for git `includeIf "gitdir:"` conditions.

use std::path::Path;

/// The longest `includeIf` pattern and git directory path matched; longer
/// ones fail the lookup.
pub(super) const MAX_GLOB_PATTERN: usize = 1024;
pub(super) const MAX_GLOB_TEXT: usize = 4096;
/// The most steps one match may take; more fails the lookup.
const MAX_GLOB_WORK: usize = 1_000_000;

/// Whether `text` matches the wildcard `pattern`: `**/` is zero or more
/// whole directories, a trailing `**` anything, `*` and `?` stay within one
/// name. `None` when the pattern or path is too long or the match takes too
/// much work: each (pattern, text) position is decided once (one byte each,
/// at most about 4 MiB) and every step counts against a fixed budget.
pub(super) fn glob(pattern: &[u8], text: &[u8]) -> Option<bool> {
    if pattern.len() > MAX_GLOB_PATTERN || text.len() > MAX_GLOB_TEXT {
        return None;
    }
    let mut matcher = Glob {
        pattern,
        text,
        memo: vec![0; (pattern.len() + 1) * (text.len() + 1)],
        work: MAX_GLOB_WORK,
    };
    matcher.at(0, 0)
}

struct Glob<'a> {
    pattern: &'a [u8],
    text: &'a [u8],
    /// 0 unknown, 1 no match, 2 match, per (pattern, text) position.
    memo: Vec<u8>,
    work: usize,
}

impl Glob<'_> {
    fn step(&mut self) -> Option<()> {
        self.work = self.work.checked_sub(1)?;
        Some(())
    }

    fn match_double_star_slash(&mut self, p: usize, t: usize) -> Option<bool> {
        let mut found = self.at(p + 3, t)?;
        let mut at = t;
        while !found && at < self.text.len() {
            self.step()?;
            if self.text[at] == b'/' {
                found = self.at(p + 3, at + 1)?;
            }
            at += 1;
        }
        Some(found)
    }

    fn match_double_star(&mut self, p: usize, t: usize) -> Option<bool> {
        for at in t..=self.text.len() {
            self.step()?;
            if self.at(p + 2, at)? {
                return Some(true);
            }
        }
        Some(false)
    }

    fn match_star(&mut self, p: usize, t: usize) -> Option<bool> {
        for at in t..=self.text.len() {
            self.step()?;
            if at > t && self.text[at - 1] == b'/' {
                break;
            }
            if self.at(p + 1, at)? {
                return Some(true);
            }
        }
        Some(false)
    }

    fn match_single(&mut self, p: usize, t: usize, expected: Option<u8>) -> Option<bool> {
        let Some(&actual) = self.text.get(t) else {
            return Some(false);
        };
        let matches = match expected {
            None => actual != b'/',
            Some(c) => actual == c,
        };
        if !matches {
            return Some(false);
        }
        self.at(p + 1, t + 1)
    }

    fn at(&mut self, p: usize, t: usize) -> Option<bool> {
        let slot = p * (self.text.len() + 1) + t;
        match self.memo[slot] {
            1 => return Some(false),
            2 => return Some(true),
            _ => {}
        }
        self.step()?;
        let answer = match &self.pattern[p..] {
            [] => t == self.text.len(),
            [b'*', b'*', b'/', ..] => self.match_double_star_slash(p, t)?,
            [b'*', b'*', ..] => self.match_double_star(p, t)?,
            [b'*', ..] => self.match_star(p, t)?,
            [b'?', ..] => self.match_single(p, t, None)?,
            [c, ..] => self.match_single(p, t, Some(*c))?,
        };
        self.memo[slot] = if answer { 2 } else { 1 };
        Some(answer)
    }
}

fn resolve_include_pattern(pattern: &str, including: &Path) -> Option<String> {
    let mut pattern = if let Some(rest) = pattern.strip_prefix("~/") {
        let home = super::config::home()?;
        format!("{}/{rest}", home.display())
    } else if let Some(rest) = pattern.strip_prefix("./") {
        format!(
            "{}/{rest}",
            including.parent().unwrap_or(Path::new("")).display()
        )
    } else if pattern.starts_with('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    };
    if pattern.ends_with('/') {
        pattern.push_str("**");
    }
    Some(pattern)
}

/// Whether an `includeIf` condition holds for the repository at `git_dir`
/// (`None` when its pattern is too long or costly to match, which fails the
/// lookup):
/// `gitdir:` and `gitdir/i:` as git reads them; any other condition
/// (`onbranch:`, `hasconfig:`) is taken as not holding.
pub(super) fn include_applies(
    condition: &str,
    git_dir: Option<&Path>,
    including: &Path,
) -> Option<bool> {
    let (pattern, fold) = if let Some(p) = condition.strip_prefix("gitdir/i:") {
        (p, true)
    } else if let Some(p) = condition.strip_prefix("gitdir:") {
        (p, false)
    } else {
        return Some(false);
    };
    let Some(git_dir) = git_dir else {
        return Some(false);
    };
    let Some(pattern) = resolve_include_pattern(pattern, including) else {
        return Some(false);
    };
    let mut text = git_dir.display().to_string();
    if !text.ends_with('/') {
        text.push('/');
    }
    let (pattern, text) = if fold {
        (pattern.to_lowercase(), text.to_lowercase())
    } else {
        (pattern, text)
    };
    Some(
        glob(pattern.as_bytes(), text.as_bytes())?
            || glob(pattern.as_bytes(), text.trim_end_matches('/').as_bytes())?,
    )
}
