//! One provider-owned hook file, preserving every hook the person installed.
use super::{proof, CopilotConfig};
use serde_json::{json, Value};
use std::io;
use std::path::{Path, PathBuf};
const OWNER: &str = "agent-relay-desktop";
const EVENTS: &[(&str, &str)] = &[
    ("sessionStart", "start"),
    ("preToolUse", "before"),
    ("postToolUse", "tool"),
    ("agentStop", "stop"),
];

pub struct CopilotSettings {
    config: CopilotConfig,
}
impl CopilotSettings {
    pub fn new(config: &CopilotConfig, executable: PathBuf) -> Self {
        config.set_helper(executable);
        Self {
            config: config.clone(),
        }
    }
    pub fn enabled(&self) -> bool {
        self.config.enabled()
    }
    pub fn set_enabled(&self, enabled: bool) -> Result<(), String> {
        if enabled && !proof::SUPPORTED {
            return Err("Copilot chat delivery is currently available only in VS Code and the GitHub Copilot app on macOS and Windows. Hosted MCP setup is available on this platform.".into());
        }
        if enabled && !self.config.helper().is_absolute() {
            return Err("Copilot requires an absolute managed helper path.".into());
        }
        let path = self.config.hooks_file();
        let exists = match std::fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(_) => return Err("Could not inspect Copilot hooks.".into()),
        };
        if exists && !owned_state(&self.config).map_err(|_| "Could not read Copilot hooks.")? {
            return Err("Copilot's Agent Relay hooks file contains unrecognized settings and was left unchanged.".into());
        }
        if !enabled {
            if exists {
                std::fs::remove_file(&path).map_err(|_| "Could not remove Copilot hooks.")?;
            }
            let legacy = self.config.legacy_dev_hooks_file();
            if let Ok(Some(value)) = document_at(&legacy) {
                if matches_owned_document(&value, true) {
                    std::fs::remove_file(&legacy).map_err(|_| "Could not remove Copilot hooks.")?;
                }
            }
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(&managed_value(&self.config, &self.config.helper()))
            .map_err(|_| "Could not encode Copilot hooks.")?;
        if exists && std::fs::read(&path).map_err(|_| "Could not read Copilot hooks.")? == bytes {
            return Ok(());
        }
        crate::platform::fs::create_private_dir_all(
            path.parent().ok_or("Missing Copilot hooks directory.")?,
        )
        .map_err(|_| "Could not open Copilot hooks directory.")?;
        crate::platform::fs::write_atomic(&path, &bytes)
            .map_err(|_| "Could not save Copilot hooks.".into())
    }
}
fn managed_value(_config: &CopilotConfig, executable: &Path) -> Value {
    managed_value_with_dev(executable, false)
}
/// Unix hooks use a shell command. Windows hooks launch the helper directly
/// with `exec` and `args`, making it the signed runtime's immediate child.
const COMMAND_FIELD: &str = "command";

/// The hook command line for one event. Unix `exec`s the helper so it is
/// the runtime's own child. On Windows this is only used to recognize and
/// migrate an older PowerShell-managed document, never to authorize a call.
fn hook_command(executable: &Path, flag: &str, legacy_dev: bool) -> String {
    let dev = if legacy_dev { " --dev" } else { "" };
    if cfg!(windows) {
        format!(
            "& {} copilot-hook --event {flag}{dev}",
            powershell_quote(&executable.to_string_lossy())
        )
    } else {
        format!(
            "exec {} copilot-hook --event {flag}{dev}",
            crate::relay::outbound::shell_quote(&executable.to_string_lossy())
        )
    }
}

/// The characters PowerShell treats as a single quote: the ASCII one and the
/// typographic ones (U+2018, U+2019, U+201A, U+201B).
const POWERSHELL_QUOTES: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'];

/// A PowerShell single-quoted string: every single-quote character inside
/// it is written twice.
fn powershell_quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if POWERSHELL_QUOTES.contains(&c) {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// The words of a managed hook command: the operator (`exec` or `&`), the
/// helper, then its arguments. Anything but the shape `hook_command` writes
/// is refused.
fn command_words(command: &str) -> Option<Vec<String>> {
    if !cfg!(windows) {
        return shell_words::split(command).ok();
    }
    let rest = command.strip_prefix("& '")?;
    let mut helper = String::new();
    let mut chars = rest.chars().peekable();
    loop {
        match chars.next()? {
            c if POWERSHELL_QUOTES.contains(&c) && chars.peek() == Some(&c) => {
                chars.next();
                helper.push(c);
            }
            c if POWERSHELL_QUOTES.contains(&c) => break,
            c => helper.push(c),
        }
    }
    let tail: String = chars.collect();
    if !tail.starts_with(' ') {
        return None;
    }
    let mut words = vec!["&".to_owned(), helper];
    words.extend(tail.split_whitespace().map(str::to_owned));
    Some(words)
}

fn managed_value_with_dev(executable: &Path, legacy_dev: bool) -> Value {
    let mut hooks = serde_json::Map::new();
    for (event, flag) in EVENTS {
        let timeout = if *flag == "stop" {
            3600
        } else if *flag == "before" {
            60
        } else if *flag == "start" {
            20
        } else {
            10
        };
        let hook = if cfg!(windows) {
            let mut args = vec!["copilot-hook", "--event", *flag];
            if legacy_dev {
                args.push("--dev");
            }
            json!({"type":"command", "exec":executable, "args":args, "timeoutSec":timeout})
        } else {
            json!({"type":"command", COMMAND_FIELD:hook_command(executable, flag, legacy_dev), "timeoutSec":timeout})
        };
        hooks.insert((*event).into(), json!([hook]));
    }
    json!({"version":1,"agentRelayManagedBy":OWNER,"hooks":hooks})
}

fn legacy_windows_value(executable: &Path, legacy_dev: bool) -> Value {
    let mut hooks = serde_json::Map::new();
    for (event, flag) in EVENTS {
        let timeout = if *flag == "stop" {
            3600
        } else if *flag == "before" {
            60
        } else if *flag == "start" {
            20
        } else {
            10
        };
        hooks.insert((*event).into(), json!([{"type":"command", "powershell":hook_command(executable, flag, legacy_dev), "timeoutSec":timeout}]));
    }
    json!({"version":1,"agentRelayManagedBy":OWNER,"hooks":hooks})
}
/// Only a missing file is absent. Other errors must keep discovery unavailable
/// and must never authorize replacing an existing file.
pub(super) fn installed_state(config: &CopilotConfig) -> io::Result<bool> {
    if !config.helper().is_absolute() {
        return Ok(false);
    }
    let Some(value) = document(config)? else {
        return Ok(false);
    };
    if value == managed_value(config, &config.helper()) {
        return Ok(true);
    }
    let Some(helper) = managed_helper(&value).filter(|p| p.is_absolute()) else {
        return Ok(false);
    };
    Ok(same_helper_file(&helper, &config.helper()) && value == managed_value(config, &helper))
}

fn managed_helper(value: &Value) -> Option<PathBuf> {
    if cfg!(windows) {
        return value["hooks"]["sessionStart"][0]["exec"]
            .as_str()
            .map(PathBuf::from);
    }
    let command = value["hooks"]["sessionStart"][0][COMMAND_FIELD].as_str()?;
    let args = command_words(command)?;
    args.get(1).filter(|p| !p.is_empty()).map(PathBuf::from)
}

fn same_helper_file(left: &Path, right: &Path) -> bool {
    left == right || same_file::is_same_file(left, right).unwrap_or(false)
}
// Setup can repair or remove an old managed helper (including a legacy
// relative path that is never accepted for discovery), but discovery and calls
// still require the exact helper the host currently selected.
fn owned_state(config: &CopilotConfig) -> io::Result<bool> {
    let Some(value) = document(config)? else {
        return Ok(false);
    };
    Ok(matches_owned_document(&value, false))
}
fn matches_owned_document(value: &Value, legacy_dev: bool) -> bool {
    if cfg!(windows) {
        if let Some(helper) = managed_helper(value) {
            return value == &managed_value_with_dev(&helper, legacy_dev);
        }
        let Some(command) = value["hooks"]["sessionStart"][0]["powershell"].as_str() else {
            return false;
        };
        let Some(args) = command_words(command) else {
            return false;
        };
        let Some(helper) = args.get(1).filter(|p| !p.is_empty()).map(Path::new) else {
            return false;
        };
        let mut expected = legacy_windows_value(helper, legacy_dev);
        if value == &expected {
            return true;
        }
        expected["hooks"]["preToolUse"][0]["timeoutSec"] = json!(20);
        if value == &expected {
            return true;
        }
        expected["hooks"]["sessionStart"][0]["timeoutSec"] = json!(10);
        return value == &expected;
    }
    let Some(command) = value["hooks"]["sessionStart"][0][COMMAND_FIELD].as_str() else {
        return false;
    };
    let Some(args) = command_words(command) else {
        return false;
    };
    let Some(helper) = args.get(1).filter(|p| !p.is_empty()).map(Path::new) else {
        return false;
    };
    let mut expected = managed_value_with_dev(helper, legacy_dev);
    if value == &expected {
        return true;
    }
    // Earlier managed adapters used a 20-second pre-tool timeout and the
    // initial adapter also used a 10-second start timeout. Recognize only
    // these complete owned documents; other edits still remain untouched.
    expected["hooks"]["preToolUse"][0]["timeoutSec"] = json!(20);
    if value == &expected {
        return true;
    }
    expected["hooks"]["sessionStart"][0]["timeoutSec"] = json!(10);
    value == &expected
}
fn document(config: &CopilotConfig) -> io::Result<Option<Value>> {
    document_at(&config.hooks_file())
}
fn document_at(path: &Path) -> io::Result<Option<Value>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file()
        || !crate::platform::fs::owned_by_current_user(&metadata)
        || !crate::platform::fs::private_to_owner(&metadata, 0o022)
    {
        return Ok(None);
    }
    serde_json::from_slice(&std::fs::read(path)?)
        .map(Some)
        .map_err(io::Error::other)
}

/// The socket peer must be the configured hook executable, running its exact
/// event command; a runtime's MCP or tool child is not a hook merely by ancestry.
pub(super) fn caller_is_hook(
    config: &CopilotConfig,
    table: &dyn crate::relay::process::ProcessTable,
    pid: i32,
    event: &str,
) -> bool {
    let Ok(bytes) = std::fs::read(config.hooks_file()) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some((native, _)) = EVENTS.iter().find(|(_, flag)| *flag == event) else {
        return false;
    };
    if cfg!(windows) {
        let hook = &value["hooks"][native][0];
        let Some(program) = hook["exec"].as_str() else {
            return false;
        };
        let Some(args) = hook["args"].as_array() else {
            return false;
        };
        let expected: Option<Vec<&str>> = args.iter().map(Value::as_str).collect();
        let Some(expected) = expected else {
            return false;
        };
        if expected != ["copilot-hook", "--event", event] {
            return false;
        }
        let program = Path::new(program);
        let Some(actual) = table.executable(pid) else {
            return false;
        };
        let resolved = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
        return same_helper_file(&actual, &resolved)
            && same_helper_file(&resolved, &config.helper())
            && table.is_trusted_relay_helper(pid, &actual)
            && table.arguments(pid).get(1..)
                == Some(&expected.iter().map(|s| s.to_string()).collect::<Vec<_>>()[..]);
    }
    let Some(command) = value["hooks"][native][0][COMMAND_FIELD].as_str() else {
        return false;
    };
    let Some(expected) = command_words(command) else {
        return false;
    };
    if expected.len() < 5 {
        return false;
    }
    let Some(actual) = table.executable(pid) else {
        return false;
    };
    let program = std::path::Path::new(&expected[1]);
    let resolved = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    // macOS may report either bundled hard-link name (the ordinary helper or
    // its Sessions alias) for the very same running executable. A different
    // file with identical bytes must still fail, as must an untrusted process.
    same_helper_file(&actual, &resolved)
        && same_helper_file(&resolved, &config.helper())
        && table.is_trusted_relay_helper(pid, &actual)
        && table.arguments(pid).get(1..) == Some(&expected[2..])
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::relay::copilot::proof::tests::fixture;

    const HELPER: &str = r"C:\Users\me\AppData\Local\Programs\AgentRelay\bin\agent-relay-probe.exe";

    #[test]
    fn windows_hooks_launch_the_helper_directly() {
        let value = managed_value_with_dev(Path::new(HELPER), false);
        let start = &value["hooks"]["sessionStart"][0];
        assert!(start["command"].is_null());
        assert!(start["powershell"].is_null());
        assert_eq!(start["exec"], HELPER);
        assert_eq!(start["args"], json!(["copilot-hook", "--event", "start"]));
        assert_eq!(managed_helper(&value), Some(PathBuf::from(HELPER)));
        assert!(matches_owned_document(&value, false));
        // The older PowerShell document is still owned for migration only.
        let odd = r"C:\Users\o'brien\agent-relay-probe.exe";
        let command = hook_command(Path::new(odd), "stop", false);
        assert_eq!(
            command,
            r"& 'C:\Users\o''brien\agent-relay-probe.exe' copilot-hook --event stop"
        );
        assert_eq!(
            command_words(&command).unwrap(),
            ["&", odd, "copilot-hook", "--event", "stop"]
        );
        // PowerShell also ends a single-quoted string at a typographic quote.
        for quote in ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            let odd = format!(r"C:\Users\o{quote}brien\agent-relay-probe.exe");
            let command = hook_command(Path::new(&odd), "stop", false);
            assert!(
                command.contains(&format!("o{quote}{quote}brien")),
                "{command}"
            );
            assert_eq!(command_words(&command).unwrap()[1], odd);
        }
        for wrong in [
            "exec /opt/helper copilot-hook --event start",
            r"& 'C:\helper.exe'copilot-hook",
            r"& 'C:\helper.exe",
        ] {
            assert!(command_words(wrong).is_none(), "{wrong}");
        }
        assert!(matches_owned_document(
            &legacy_windows_value(Path::new(HELPER), false),
            false
        ));
    }

    #[test]
    fn a_windows_hook_requires_exact_direct_exec_and_arguments() {
        let (_home, config, table, _) = fixture();
        CopilotSettings::new(&config, HELPER.into())
            .set_enabled(true)
            .unwrap();
        assert!(installed_state(&config).unwrap());
        table
            .trusted_relay_helpers
            .lock()
            .unwrap()
            .insert(HELPER.into());
        {
            let mut all = table.processes.lock().unwrap();
            let hook = all.get_mut(&103).unwrap();
            hook.executable = Some(HELPER.into());
            hook.arguments = [HELPER, "copilot-hook", "--event", "before"]
                .into_iter()
                .map(str::to_owned)
                .collect();
        }
        assert!(caller_is_hook(&config, &table, 103, "before"));
        assert!(!caller_is_hook(&config, &table, 103, "stop"));
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&103)
            .unwrap()
            .arguments[3] = "stop".into();
        assert!(!caller_is_hook(&config, &table, 103, "before"));
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&103)
            .unwrap()
            .arguments[3] = "before".into();
        let old = legacy_windows_value(Path::new(HELPER), false);
        std::fs::write(
            config.hooks_file(),
            serde_json::to_vec_pretty(&old).unwrap(),
        )
        .unwrap();
        assert!(!installed_state(&config).unwrap());
        assert!(!caller_is_hook(&config, &table, 103, "before"));
        CopilotSettings::new(&config, HELPER.into())
            .set_enabled(true)
            .unwrap();
        assert!(installed_state(&config).unwrap());
    }
}
