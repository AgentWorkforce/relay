//! Spawning, piping input to, and stopping detached agent processes.

#[cfg(unix)]
use super::scope_arguments;
#[cfg(windows)]
use crate::relay::inject::InjectOutcome;
use crate::relay::process::ProcessTable;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::ffi::OsString;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Makes the named pipe at `path`, replacing any file there. The one place
/// `mkfifo(3)` is called: std's `unix::fs::mkfifo` is not yet stable.
#[cfg(unix)]
pub(super) fn make_fifo(path: &Path) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    nix::unistd::mkfifo(path, nix::sys::stat::Mode::from_bits_truncate(0o600))
        .map_err(std::io::Error::from)
}

/// Starts an agent in a new process session through a short-lived shell,
/// so it outlives a core restart, and returns its pid. With `scope` (the
/// `systemd-run` path and a unit name) the shell, and so everything it
/// starts, runs in that transient scope, outside the core's cgroup. Its input is `fifo`,
/// held open by a second shell that writes the first message and then
/// waits for Claude to exit, closing it would end the session, and then
/// removes it. Arguments
/// and the message are passed through `"$@"` and the environment, never
/// interpolated into shell text.
/// Makes the agent's input pipe and starts it on it. The holder unlinks the
/// pipe once the agent has ended, never here on success: until then the
/// core writes later turns into it (`harness::claude::channel`), from this
/// core or one started after it. A failed start removes it.
#[cfg(unix)]
pub(crate) fn start_with_input(
    scope: Option<(&Path, &str)>,
    executable: &Path,
    arguments: &[String],
    fifo: &Path,
    log: &Path,
    directory: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<i32, String> {
    // A failed attempt removed its pipe, so a retry makes a fresh one.
    make_fifo(fifo).map_err(|error| format!("could not make its input: {error}"))?;
    let started = start_detached(
        scope,
        executable,
        arguments,
        fifo,
        log,
        directory,
        environment,
    );
    if started.is_err() {
        let _ = std::fs::remove_file(fifo);
    }
    started
}

/// The inputs this core holds for the agents it started on Windows, by the
/// `fifo` path their launch named (no file is made there), each written
/// with deadlines so an agent that stops reading holds up no other.
#[cfg(windows)]
type HeldInputs = std::collections::HashMap<
    PathBuf,
    std::sync::Arc<std::sync::Mutex<crate::platform::pipe::DeadlineWriter>>,
>;

/// How long the first message waits for room in the agent's input.
#[cfg(windows)]
const FIRST_INPUT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(windows)]
fn held_inputs() -> std::sync::MutexGuard<'static, HeldInputs> {
    static HELD: std::sync::OnceLock<std::sync::Mutex<HeldInputs>> = std::sync::OnceLock::new();
    HELD.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether this core holds the input named `fifo`: the agent started on it
/// still runs.
#[cfg(windows)]
pub(crate) fn holds_input(fifo: &Path) -> bool {
    held_inputs().contains_key(fifo)
}

/// Writes `bytes` whole into the input named `fifo`, beginning by `start`
/// and, once begun, finishing by `finish` (`DeadlineWriter::write_counted`).
/// `None` when this core holds no such input (the agent ended, or another
/// core started it); else, on failure, how much was written and why it
/// stopped. A write past its deadline returns `TimedOut`, its rest left to
/// the writer's own thread.
#[cfg(windows)]
pub(crate) fn write_input(
    fifo: &Path,
    bytes: &[u8],
    start: std::time::Instant,
    finish: std::time::Instant,
) -> Option<Result<(), crate::platform::pipe::Shortfall>> {
    let input = held_inputs().get(fifo).cloned()?;
    let mut input = input
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Some(input.write_counted(bytes, start, finish))
}

#[cfg(windows)]
pub(crate) fn write_input_checked(
    fifo: &Path,
    bytes: &[u8],
    start: std::time::Instant,
    finish: std::time::Instant,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
) -> Option<Result<(), crate::platform::pipe::CheckedWriteError<InjectOutcome>>> {
    let input = held_inputs().get(fifo).cloned()?;
    let mut input = input
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Some(input.write_counted_checked(bytes, start, finish, &|| admit.check()))
}

/// Holds `input` as the input named `fifo`, as `start_with_input` does.
#[cfg(test)]
#[cfg(windows)]
pub(crate) fn hold_input(fifo: &Path, input: impl std::io::Write + Send + 'static) {
    held_inputs().insert(
        fifo.to_path_buf(),
        std::sync::Arc::new(std::sync::Mutex::new(
            crate::platform::pipe::DeadlineWriter::new(input),
        )),
    );
}

/// Lets go of the input named `fifo`.
#[cfg(test)]
#[cfg(windows)]
pub(crate) fn release_input(fifo: &Path) {
    held_inputs().remove(fifo);
}

/// The program to start for `executable` on Windows: an npm command shim
/// (`claude.cmd`) is resolved to what it runs (`node` and the script, or
/// the native program it names), so the pid reported is the agent's own and
/// not that of the `cmd.exe` running the shim, which is not the process
/// Claude publishes its session under. Anything else is started as is.
#[cfg(windows)]
fn direct_program(
    executable: &Path,
    arguments: &[String],
    environment: &BTreeMap<String, String>,
) -> (PathBuf, Vec<String>) {
    let path = environment
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| std::ffi::OsStr::new(value.as_str()));
    match crate::platform::exe::shim_target(executable, path) {
        Some((program, mut leading)) => {
            leading.extend(arguments.iter().cloned());
            (program, leading)
        }
        None => (executable.to_path_buf(), arguments.to_vec()),
    }
}

/// Starts an agent that reads its input from a pipe, on Windows, and
/// returns its pid. Windows has no FIFO a later core could open, so `fifo`
/// is never made and the agent's input is an anonymous pipe this core
/// holds under that name (`holds_input`, `write_input`), the channel
/// `harness::claude::channel` writes later turns and the answers to
/// Claude's control requests (permission prompts) into, as on Unix. The
/// first message (`AGENT_RELAY_SPAWN_INPUT`) is its first line; a thread
/// waits for the agent to exit, then lets go of the input and records the
/// exit status beside the log (`.exit`). The agent is started directly,
/// never through a shell (an npm `.cmd` shim is resolved to what it runs),
/// in its own console process group without a window. Because the core
/// holds the input, an agent whose input ends with it (stream-json Claude)
/// ends when the core does. `scope` is a `systemd-run` scope, which Windows
/// has no counterpart for.
#[cfg(windows)]
pub(crate) fn start_with_input(
    scope: Option<(&Path, &str)>,
    executable: &Path,
    arguments: &[String],
    fifo: &Path,
    log: &Path,
    directory: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<i32, String> {
    let _ = scope;
    let opened = |error: std::io::Error| format!("could not open its log: {error}");
    let output = std::fs::File::create(log).map_err(opened)?;
    let errors = output.try_clone().map_err(opened)?;
    let (program, arguments) = direct_program(executable, arguments, environment);
    let mut command = Command::new(&program);
    crate::relay::detach::new_session(&mut command);
    let mut child = command
        .args(&arguments)
        .current_dir(directory)
        .env_clear()
        .envs(child_environment(environment))
        .stdin(Stdio::piped())
        .stdout(output)
        .stderr(errors)
        .spawn()
        .map_err(|error| error.to_string())?;
    let pid =
        i32::try_from(child.id()).map_err(|_| "its launcher did not report it".to_string())?;
    let fifo = fifo.to_path_buf();
    if let Some(input) = child.stdin.take() {
        held_inputs().insert(
            fifo.clone(),
            std::sync::Arc::new(std::sync::Mutex::new(
                crate::platform::pipe::DeadlineWriter::new(input),
            )),
        );
        if let Some(first) = environment.get("AGENT_RELAY_SPAWN_INPUT") {
            let by = std::time::Instant::now() + FIRST_INPUT_WAIT;
            let _ = write_input(&fifo, format!("{first}\n").as_bytes(), by, by);
        }
    }
    let exit_file = log.with_extension("exit");
    let held = fifo.clone();
    let watched = std::thread::Builder::new()
        .name("spawned-agent-input".into())
        .spawn(move || {
            let status = child.wait();
            held_inputs().remove(&held);
            if let Ok(status) = status {
                let code = status.code().unwrap_or(-1);
                let _ = crate::relay::detach::record_exit(&exit_file, &format!("{code}\n"));
            }
        });
    if let Err(error) = watched {
        held_inputs().remove(&fifo);
        return Err(format!("could not keep its input open: {error}"));
    }
    Ok(pid)
}

#[cfg(unix)]
pub(super) fn start_detached(
    scope: Option<(&Path, &str)>,
    executable: &Path,
    arguments: &[String],
    fifo: &Path,
    log: &Path,
    directory: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<i32, String> {
    const SCRIPT: &str = r#"umask 077
fifo=$1; log=$2; exit_file=$3; shift 3
(
"$@" <"$fifo" >"$log" 2>&1 &
agent=$!
(
  exec 3>"$fifo"
  printf '%s\n' "$AGENT_RELAY_SPAWN_INPUT" >&3
  while kill -0 "$agent" 2>/dev/null \
    && ! grep -qs ') [ZX] ' "/proc/$agent/stat"; do sleep 5; done
  rm -f "$fifo"
) </dev/null >/dev/null 2>&1 &
printf '%s\n' "$agent"
exec >/dev/null 2>&1
wait "$agent"
printf '%s\n' "$?" >"$exit_file.tmp" && command -p mv -f "$exit_file.tmp" "$exit_file"
) &"#;
    let mut command = match scope {
        Some((systemd_run, unit)) => {
            let mut command = Command::new(systemd_run);
            command.args(scope_arguments(unit)).arg("/bin/sh");
            command
        }
        None => Command::new("/bin/sh"),
    };
    crate::relay::detach::new_session(&mut command);
    let output = command
        .args(["-c", SCRIPT, "agent-relay-spawn"])
        .arg(fifo)
        .arg(log)
        .arg(log.with_extension("exit"))
        .arg(executable)
        .args(arguments.iter().map(OsString::from))
        .current_dir(directory)
        .env_clear()
        .envs(child_environment(environment))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(crate::relay::harness::diagnostics::redact(&format!(
            "its launcher failed: exit_status={}; stderr_tail={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .filter(|pid| *pid > 1)
        .ok_or_else(|| "its launcher did not report it".into())
}

/// Ends `pid`, if it is still the process that started at `start`.
pub(crate) fn stop_process(table: &dyn ProcessTable, pid: i32, start: Option<u64>) {
    let same = match (table.process(pid), start) {
        (Some(info), Some(start)) => info.start == start,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if same {
        // `SIGTERM`; Windows terminates it (it has no polite stop).
        crate::platform::process::terminate(pid as u32);
    }
}

/// A spawned agent's environment: `environment` without the credential
/// variables (`agent_environment`), so no agent inherits the node's
/// credential.
pub(super) fn child_environment(
    environment: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    agent_environment(environment)
}

/// The environment an agent process starts with: `environment` without
/// the workspace credential variables or the other secrets no child
/// inherits (`workspace::without_workspace_key_env`: `CLOUD_API_ACCESS_TOKEN`,
/// a `RELAY_LAUNCH_CREDENTIAL` left in the node's environment). A launch's
/// one-time credential never reaches the agent: the node redeems it at
/// relaygate itself before the harness starts (`spawn::launch_gate`).
pub(crate) fn agent_environment(
    environment: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    crate::relay::workspace::without_workspace_key_env(environment.clone())
}
