//! Reading and expanding git configuration files and `include` / `includeIf`
//! directives with bounded file, byte, and recursion budgets.

use super::glob::include_applies;
use std::path::{Path, PathBuf};

/// The largest git config read; a real one is far smaller.
pub(super) const MAX_CONFIG_BYTES: u64 = 256 * 1024;
/// How many directories up a session's directory is searched for `.git`.
const MAX_DEPTH: usize = 64;
/// How deep `include` and `includeIf` files are followed, as git limits it.
const MAX_INCLUDE_DEPTH: usize = 10;
/// The most config files one lookup reads, includes counted.
const MAX_INCLUDE_FILES: usize = 64;
/// The most config text one lookup reads, includes counted.
const MAX_INCLUDE_BYTES: usize = 1024 * 1024;

/// The person's home directory.
pub(super) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// The git directories of the work tree that contains `directory`: its own
/// (`.git`, or a linked work tree's `.git/worktrees/<name>`) and the one
/// holding the shared config (the main repository's, through `commondir`).
pub(super) fn git_dirs(directory: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut current = Some(directory);
    for _ in 0..MAX_DEPTH {
        let here = current?;
        let dot_git = here.join(".git");
        if dot_git.is_dir() {
            return Some((dot_git.clone(), dot_git));
        }
        if dot_git.is_file() {
            let text = read_small(&dot_git)?;
            let pointed = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
            let own = here.join(pointed);
            // `includeIf "gitdir:"` is matched against the directory itself,
            // so `..` in a relative `gitdir:` is resolved first.
            let own = std::fs::canonicalize(&own).unwrap_or(own);
            let common = read_small(&own.join("commondir"))
                .map(|c| own.join(c.trim()))
                .unwrap_or_else(|| own.clone());
            return Some((own, common));
        }
        current = here.parent();
    }
    None
}

/// What one repository lookup may read through `include` files: a bound on
/// files and bytes shared by every config of the lookup, so a config that
/// includes itself or fans out cannot stall it. Spending past it fails the
/// lookup (no repository, so nothing is forced or labelled).
pub(crate) struct Budget {
    files: usize,
    bytes: usize,
    /// The lookup failed: a bound was passed, a file was too large or
    /// unreadable, an include looped, or a pattern took too much work.
    pub(super) failed: bool,
}

impl Budget {
    /// The bound for one lookup.
    pub(crate) fn new() -> Budget {
        Budget {
            files: MAX_INCLUDE_FILES,
            bytes: MAX_INCLUDE_BYTES,
            failed: false,
        }
    }

    /// Takes one file of `len` bytes from the budget; `false` when it is spent.
    fn take(&mut self, len: usize) -> bool {
        if self.files == 0 || len > self.bytes {
            self.failed = true;
            return false;
        }
        self.files -= 1;
        self.bytes -= len;
        true
    }
}

/// The config at `path` with its `include` and applicable `includeIf` files
/// put in where git reads them, as one text.
pub(super) fn expanded(path: &Path, git_dir: Option<&Path>, budget: &mut Budget) -> Option<String> {
    let mut chain = Vec::new();
    expanded_in(path, git_dir, budget, &mut chain, 0)
}

fn parse_include_header(trimmed: &str) -> Option<Option<String>> {
    let (section, sub, _, _) = config_entries(&format!("{trimmed}\nx=y\n"))
        .into_iter()
        .next()?;
    if section == "include" && sub.is_none() {
        Some(None)
    } else if section == "includeif" {
        Some(sub)
    } else {
        None
    }
}

fn include_target(path: &Path, value: &str) -> Option<PathBuf> {
    match value.strip_prefix("~/") {
        Some(rest) => home().map(|home| home.join(rest)),
        None => Some(path.parent().unwrap_or(Path::new("")).join(value)),
    }
}

fn expand_include_line(
    trimmed: &str,
    include: Option<&Option<String>>,
    path: &Path,
    git_dir: Option<&Path>,
    budget: &mut Budget,
    chain: &mut Vec<PathBuf>,
    depth: usize,
) -> Option<String> {
    let condition = include?;
    let (_, _, key, value) = config_entries(&format!("[x]\n{trimmed}\n"))
        .into_iter()
        .next()?;
    if key != "path" {
        return None;
    }
    if let Some(condition) = condition {
        match include_applies(condition, git_dir, path) {
            Some(true) => {}
            Some(false) => return None,
            None => {
                budget.failed = true;
                return None;
            }
        }
    }
    let target = include_target(path, &value)?;
    expanded_in(&target, git_dir, budget, chain, depth + 1)
}

/// [`expanded`], within the files already being expanded (`chain`): a file
/// that includes itself, directly or through others, fails the lookup.
fn expanded_in(
    path: &Path,
    git_dir: Option<&Path>,
    budget: &mut Budget,
    chain: &mut Vec<PathBuf>,
    depth: usize,
) -> Option<String> {
    let text = match read_config(path) {
        Ok(Some(text)) => text,
        Ok(None) => return None,
        Err(()) => {
            budget.failed = true;
            return None;
        }
    };
    if !budget.take(text.len()) {
        return None;
    }
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if chain.contains(&canonical) || depth >= MAX_INCLUDE_DEPTH {
        budget.failed = true;
        return None;
    }
    chain.push(canonical);
    let mut out = String::new();
    let mut header = String::new();
    let mut include: Option<Option<String>> = None;
    for line in logical_lines(&text) {
        out.push_str(&line);
        out.push('\n');
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            header = trimmed.to_string();
            include = parse_include_header(trimmed);
            continue;
        }
        let included = expand_include_line(
            trimmed,
            include.as_ref(),
            path,
            git_dir,
            budget,
            chain,
            depth,
        );
        if budget.failed {
            chain.pop();
            return None;
        }
        if let Some(included) = included {
            out.push_str(&included);
            out.push('\n');
            // What follows the include line is still in this section.
            out.push_str(&header);
            out.push('\n');
        }
    }
    chain.pop();
    Some(out)
}

/// A config file as a lookup reads it: `Ok(None)` when there is none (git
/// skips a missing include), `Err` when it exists but is larger than a
/// config can be or cannot be read, which fails the lookup: a config is used
/// whole or not at all, never its prefix.
fn read_config(path: &Path) -> Result<Option<String>, ()> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let mut text = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(drop)?;
    if text.len() as u64 > MAX_CONFIG_BYTES {
        return Err(());
    }
    Ok(Some(text))
}

/// The text of `path`, or `None` when it cannot be read or is larger than
/// a config can be: a config is read whole or not at all, never its prefix.
pub(super) fn read_small(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= MAX_CONFIG_BYTES).then_some(text)
}

/// A config's lines as git reads them: a line ending in an unescaped `\`
/// continues on the next.
fn logical_lines(config: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    // Whether the logical line so far ends inside quotes: a continued
    // value keeps its quoting on the next physical line, as git reads it.
    let mut quoted = false;
    for line in config.lines() {
        let (more, still_quoted) = continues(line, quoted);
        if more {
            current.push_str(&line[..line.len() - 1]);
            quoted = still_quoted;
            continue;
        }
        quoted = false;
        current.push_str(line);
        lines.push(std::mem::take(&mut current));
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Whether `line` ends in a `\` that continues it (not inside a comment,
/// whole-line or after the value, and not escaped), and whether it ends
/// inside quotes; `quoted` is whether it starts inside quotes, carried from
/// the line it continues, where `#` and `;` are text, not comments.
fn continues(line: &str, quoted: bool) -> (bool, bool) {
    let trimmed = line.trim_start();
    if !quoted && (trimmed.starts_with('#') || trimmed.starts_with(';')) {
        return (false, false);
    }
    let mut quoted = quoted;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if chars.next().is_none() {
                    return (true, quoted);
                }
            }
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => return (false, false),
            _ => {}
        }
    }
    (false, quoted)
}

/// A git config value as git reads it: quotes removed, a `#` or `;`
/// outside quotes starts a comment, and `\"` / `\\` are escapes.
fn config_value(raw: &str) -> String {
    let mut value = String::new();
    let mut quoted = false;
    let mut chars = raw.trim().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' => {
                if let Some(next) = chars.next() {
                    value.push(match next {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                }
            }
            '#' | ';' if !quoted => break,
            other => value.push(other),
        }
    }
    value.trim_end().to_string()
}

/// Each `key = value` of a git config's text, with its section and
/// subsection (`[remote "origin"]` is `("remote", Some("origin"))`); keys and
/// section names lower-cased, as git compares them.
pub(super) fn config_entries(config: &str) -> Vec<(String, Option<String>, String, String)> {
    let mut entries = Vec::new();
    let (mut section, mut subsection) = (String::new(), None::<String>);
    for line in logical_lines(config) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let header = header.split(']').next().unwrap_or_default().trim();
            match header.split_once(char::is_whitespace) {
                Some((name, sub)) => {
                    section = name.to_ascii_lowercase();
                    subsection = Some(sub.trim().trim_matches('"').to_string());
                }
                None => {
                    // `[remote.origin]` is the old spelling of a subsection.
                    match header.split_once('.') {
                        Some((name, sub)) => {
                            section = name.to_ascii_lowercase();
                            subsection = Some(sub.to_string());
                        }
                        None => {
                            section = header.to_ascii_lowercase();
                            subsection = None;
                        }
                    }
                }
            }
            continue;
        }
        // A key without `=` is a boolean that is true, as git reads it.
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key, config_value(value)),
            None => (
                line.split(['#', ';']).next().unwrap_or_default(),
                "true".to_string(),
            ),
        };
        entries.push((
            section.clone(),
            subsection.clone(),
            key.trim().to_ascii_lowercase(),
            value,
        ));
    }
    entries
}

/// The `url` of `[remote "origin"]` in git configs' texts, read in order:
/// the first one set, which is the one `git fetch` uses (more add push
/// targets).
pub(super) fn origin_url(config: &str) -> Option<String> {
    config_entries(config)
        .into_iter()
        .find(|(section, sub, key, _)| {
            section == "remote" && sub.as_deref() == Some("origin") && key == "url"
        })
        .map(|(_, _, _, value)| value)
}

/// `url` after git's `url.<base>.insteadOf` rewrites in `configs`: the
/// longest matching prefix is replaced by its base, as git does.
pub(super) fn rewritten(url: &str, configs: &[String]) -> String {
    let mut best: Option<(String, String)> = None;
    for config in configs {
        for (section, base, key, prefix) in config_entries(config) {
            let Some(base) = base else { continue };
            if section != "url" || key != "insteadof" || prefix.is_empty() {
                continue;
            }
            if url.starts_with(&prefix) && best.as_ref().is_none_or(|(p, _)| prefix.len() > p.len())
            {
                best = Some((prefix, base));
            }
        }
    }
    match best {
        Some((prefix, base)) => format!("{base}{}", &url[prefix.len()..]),
        None => url.to_string(),
    }
}

/// Where the person's global git configs are.
pub(super) fn global_paths() -> Vec<PathBuf> {
    let home = home();
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    [
        xdg.map(|x| x.join("git/config")),
        home.map(|h| h.join(".gitconfig")),
    ]
    .into_iter()
    .flatten()
    .collect()
}
