//! Agent Relay's plugin in DeepSeek Harness: the plugin file in
//! `$DSH_HOME/relay`, and the entry in `$DSH_HOME/cordis.patch.yml` that
//! mounts it.
//!
//! The patch file is a top-level YAML list of patch entries. The entry is
//! written between two marker comments of its own (`relay init`'s MCP block
//! has others) and every other line is kept byte for byte; only a block
//! between these markers is ever rewritten or removed.
use super::{DeepSeekConfig, HOOK_SUBCOMMAND, LABEL, SETTING};
use crate::relay::existing_session::platform;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const FILE: &str = "cordis.patch.yml";

/// The plugin's source, as this build ships it.
pub const PLUGIN_SOURCE: &str = include_str!("plugin.mjs");

const BEGIN: &str = "# >>> agent-relay sessions (Agent Relay) >>>";
const END: &str = "# <<< agent-relay sessions (Agent Relay) <<<";

/// The patch entry's id, unique among the harness's plugins.
const ENTRY_ID: &str = "agent-relay-sessions";

/// Installs and removes Agent Relay's plugin. The patch file is the source
/// of truth: the setting reads on exactly when the marked block is there.
pub struct DeepSeekSettings {
    config: DeepSeekConfig,
    executable: PathBuf,
    lock: std::sync::Mutex<()>,
}

/// A YAML single-quoted scalar.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Where the marked block is: from its first line to past its end marker's
/// line break.
fn block(text: &str) -> Option<(usize, usize)> {
    let start = text.find(BEGIN)?;
    let marker = start + text[start..].find(END)?;
    let mut end = marker + END.len();
    if text[end..].starts_with("\r\n") {
        end += 2;
    } else if text[end..].starts_with('\n') {
        end += 1;
    }
    Some((start, end))
}

/// The lines of a patch file that are neither blank nor comments.
fn entries(text: &str) -> Vec<&str> {
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .collect()
}

fn trim_line_breaks(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

/// `text` with `rendered` in place of its block, or appended to its list.
pub(super) fn with_block(text: &str, rendered: &str) -> Result<String, String> {
    if let Some((start, end)) = block(text) {
        return Ok(format!("{}{rendered}{}", &text[..start], &text[end..]));
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let found = entries(text);
    if found.is_empty() {
        let gap = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            eol
        };
        return Ok(format!("{text}{gap}{rendered}"));
    }
    if found.len() == 1 && found[0].trim() == "[]" {
        // An empty list becomes a list holding the entry.
        let rest: Vec<&str> = text
            .lines()
            .map(|line| line.trim_end_matches('\r'))
            .filter(|line| line.trim() != "[]")
            .collect();
        let rest = rest.join(eol);
        let rest = trim_line_breaks(&rest);
        return Ok(if rest.trim().is_empty() {
            rendered.to_string()
        } else {
            format!("{rest}{eol}{eol}{rendered}")
        });
    }
    if !found[0].starts_with("- ") {
        return Err(format!(
            "~/.dsh/{FILE} is not a top-level list of patch entries, so it was left unchanged"
        ));
    }
    let gap = if text.ends_with('\n') {
        eol.to_string()
    } else {
        format!("{eol}{eol}")
    };
    Ok(format!("{text}{gap}{rendered}"))
}

/// `text` without the block. A list left with no entries becomes `[]`,
/// which DeepSeek Harness accepts.
pub(super) fn without_block(text: &str) -> String {
    let Some((start, end)) = block(text) else {
        return text.to_string();
    };
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut before = text[..start].to_string();
    // Collapse the blank line the block was appended after.
    let kept = trim_line_breaks(&before).len();
    if before.len() > kept {
        before.truncate(kept);
        before.push_str(eol);
    }
    let rest = format!("{before}{}", &text[end..]);
    if rest.trim().is_empty() {
        return String::new();
    }
    if !entries(&rest).is_empty() {
        return rest;
    }
    let gap = if rest.ends_with('\n') { "" } else { eol };
    format!("{rest}{gap}[]{eol}")
}

impl DeepSeekSettings {
    pub fn new(config: &DeepSeekConfig, executable: PathBuf) -> DeepSeekSettings {
        DeepSeekSettings {
            config: config.clone(),
            executable,
            lock: std::sync::Mutex::new(()),
        }
    }

    /// DeepSeek Harness has run on this computer: its folder exists. The
    /// setting is offered only then. Never on Windows.
    fn installed(&self) -> bool {
        platform::SUPPORTED && self.config.home.is_dir()
    }

    /// The marked block for this build, with `eol` line breaks.
    fn rendered(&self, eol: &str) -> String {
        let path = |path: &Path| quoted(&path.to_string_lossy());
        let lines = [
            BEGIN.to_string(),
            "- insert:".into(),
            format!("    - id: {ENTRY_ID}"),
            format!("      name: {}", path(&self.config.plugin_file())),
            "      config:".into(),
            format!("        command: {}", path(&self.executable)),
            "        args:".into(),
            format!("          - {}", quoted(HOOK_SUBCOMMAND)),
            format!("          - {}", quoted("--home")),
            format!("          - {}", path(&self.config.home)),
            format!("        inbox: {}", path(&self.config.inbox())),
            END.to_string(),
        ];
        format!("{}{eol}", lines.join(eol))
    }

    fn read_patch(&self) -> Result<String, String> {
        match std::fs::read(self.config.patch_file()) {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|_| format!("~/.dsh/{FILE} is not UTF-8, so it was left unchanged")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(_) => Err(format!("~/.dsh/{FILE} cannot be read")),
        }
    }

    fn enabled(&self) -> bool {
        self.read_patch().is_ok_and(|text| block(&text).is_some())
    }

    /// Writes this build's plugin, when the file holds anything else.
    fn write_plugin(&self) -> Result<(), String> {
        let path = self.config.plugin_file();
        if std::fs::read(&path).is_ok_and(|bytes| bytes == PLUGIN_SOURCE.as_bytes()) {
            return Ok(());
        }
        crate::platform::fs::write_private(&path, PLUGIN_SOURCE.as_bytes())
            .map_err(|_| format!("{LABEL}'s Agent Relay plugin cannot be written"))
    }

    /// Applies `enable`: the plugin file is in place before the patch names
    /// it, and taken out after the patch no longer does.
    fn edit(&self, enable: bool) -> Result<(), String> {
        let _held = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let original = self.read_patch()?;
        let text = if enable {
            self.write_plugin()?;
            let eol = if original.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            with_block(&original, &self.rendered(eol))?
        } else {
            without_block(&original)
        };
        if text != original {
            let path = self.config.patch_file();
            let existing = std::fs::read(&path).ok();
            crate::relay::claude_settings::write_keeping_file(
                &crate::relay::claude_settings::resolve_symlinks(&path),
                existing.as_deref(),
                text.as_bytes(),
                ".relay-desktop-backup",
                0o644,
            )
            .map_err(|_| format!("~/.dsh/{FILE} cannot be written"))?;
        }
        if !enable {
            match std::fs::remove_file(self.config.plugin_file()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(format!("{LABEL}'s Agent Relay plugin cannot be removed")),
            }
        }
        Ok(())
    }

    /// Brings an installed plugin and its patch entry up to date with this
    /// build. Sessions started afterwards load it; running ones keep the
    /// version they loaded. Nothing is installed where it is off.
    pub fn refresh(&self) -> Result<(), String> {
        if !self.installed() || !self.enabled() {
            return Ok(());
        }
        self.edit(true)
    }
}

/// Never turned on by default: where DeepSeek Harness has run and the
/// plugin is off, the apps offer it (`deepseek_direct_delivery` false).
impl crate::relay::agents::SettingsExtension for DeepSeekSettings {
    fn get(&self) -> Map<String, Value> {
        let mut settings = Map::new();
        if self.installed() {
            settings.insert(SETTING.into(), Value::Bool(self.enabled()));
        }
        settings
    }

    fn refuse(&self, key: &str, value: &Value) -> Option<String> {
        if key != SETTING {
            return None;
        }
        if let Some(reason) = platform::unsupported(LABEL) {
            return Some(reason);
        }
        (value.as_bool() == Some(true) && !self.installed())
            .then(|| "DeepSeek Harness has never run on this computer.".into())
    }

    fn set(&self, key: &str, value: &Value) -> Option<Result<(), String>> {
        if key != SETTING {
            return None;
        }
        if let Some(reason) = self.refuse(key, value) {
            return Some(Err(reason));
        }
        let Some(enabled) = value.as_bool() else {
            return Some(Err(format!("{SETTING} must be true or false.")));
        };
        Some(self.edit(enabled))
    }
}
