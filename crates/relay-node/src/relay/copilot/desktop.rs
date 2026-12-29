//! GitHub Copilot desktop's signed Tauri host and downloaded SDK runtime.
use crate::relay::process::{ProcessInfo, ProcessTable};
use std::path::Path;

/// Copilot desktop starts `copilot-runtime --server --stdio` directly. Each
/// runtime can hold several native chats; the usual held-inode check still
/// selects the chat, never the process alone.
pub(super) fn runtime(
    table: &dyn ProcessTable,
    process: ProcessInfo,
    exe: &Path,
) -> Option<ProcessInfo> {
    let home = crate::relay::paths::home().ok()?;
    runtime_with_home(table, process, exe, &home)
}

fn runtime_with_home(
    table: &dyn ProcessTable,
    process: ProcessInfo,
    exe: &Path,
    home: &Path,
) -> Option<ProcessInfo> {
    if cfg!(windows) {
        return windows_runtime_with_home(table, process, exe, home);
    }
    if !runtime_cache_path(exe, home) || !table.is_trusted_copilot(process.pid, exe) {
        return None;
    }
    let args = table.arguments(process.pid);
    if !args.iter().any(|a| a == "--server")
        || !args.iter().any(|a| a == "--stdio")
        || args.iter().any(|a| a.starts_with("--inspect"))
    {
        return None;
    }
    let host = table.process(process.parent)?;
    let host_exe = table.executable(host.pid)?;
    let bundle = host_exe.parent()?.parent()?.parent()?;
    if host.uid != process.uid
        || table.zombie(host.pid)
        || bundle.file_name()? != "GitHub Copilot.app"
        || host_exe != bundle.join("Contents/MacOS/github")
        || !table.is_trusted_copilot_host(host.pid, &host_exe, bundle)
    {
        return None;
    }
    (table.process(host.pid) == Some(host)
        && table.process(process.pid) == Some(process)
        && table.executable(host.pid).as_deref() == Some(host_exe.as_path()))
    .then_some(process)
}

/// The Windows app's per-user installer starts its version-pinned CLI from
/// the same user's local cache. The CLI's open hold still names the chat.
fn windows_runtime_with_home(
    table: &dyn ProcessTable,
    process: ProcessInfo,
    exe: &Path,
    home: &Path,
) -> Option<ProcessInfo> {
    let local = home.join("AppData/Local");
    if !windows_runtime_cache_path(exe, &local) || !table.is_trusted_copilot(process.pid, exe) {
        return None;
    }
    let args = table.arguments(process.pid);
    if !args.iter().any(|a| a == "--server")
        || !args.iter().any(|a| a == "--stdio")
        || args.iter().any(|a| a.starts_with("--inspect"))
    {
        return None;
    }
    let host = table.process(process.parent)?;
    let host_exe = table.executable(host.pid)?;
    let bundle = local.join("Programs/GitHub Copilot");
    let expected = bundle.join("github.exe");
    if host.uid != process.uid
        || table.zombie(host.pid)
        || !windows_same_path(&host_exe, &expected)
        || !table.is_trusted_copilot_host(host.pid, &host_exe, &bundle)
    {
        return None;
    }
    (table.process(host.pid) == Some(host)
        && table.process(process.pid) == Some(process)
        && table
            .executable(host.pid)
            .is_some_and(|path| windows_same_path(&path, &host_exe)))
    .then_some(process)
}

fn windows_same_path(left: &Path, right: &Path) -> bool {
    crate::relay::antigravity::proof::windows_key(left)
        == crate::relay::antigravity::proof::windows_key(right)
}

fn windows_runtime_cache_path(exe: &Path, local: &Path) -> bool {
    let Some(version_dir) = exe.parent() else {
        return false;
    };
    let Some(root) = version_dir.parent() else {
        return false;
    };
    windows_same_path(root, &local.join("github-copilot-sdk/cli"))
        && exe
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("copilot.exe"))
        && version_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|version| {
                !version.is_empty()
                    && version.starts_with(|c: char| c.is_ascii_digit())
                    && version
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            })
}

fn runtime_cache_path(exe: &Path, home: &Path) -> bool {
    let layouts = [
        (
            "Library/Caches/github-copilot-sdk/cli",
            "copilot-sdk-runtime-",
        ),
        ("Library/Caches/copilot-sdk/cli", ""),
    ];
    layouts.iter().any(|(root, prefix)| {
        let Ok(relative) = exe.strip_prefix(home.join(root)) else {
            return false;
        };
        let parts: Vec<_> = relative.iter().collect();
        parts.len() == 2
            && parts[1] == "copilot-runtime"
            && parts[0].to_str().is_some_and(|version| {
                let version = version.strip_prefix(prefix).unwrap_or("");
                !version.is_empty()
                    && version.starts_with(|c: char| c.is_ascii_digit())
                    && version
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            })
    })
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::relay::copilot::{hook_answer, proof, send, CopilotSettings};
    use crate::relay::inject::InjectOutcome;
    use crate::relay::process::{FakeProcesses, ProcessTable};
    use serde_json::{json, Value};

    fn fixture() -> anyhow::Result<(
        tempfile::TempDir,
        crate::relay::copilot::CopilotConfig,
        FakeProcesses,
    )> {
        let (temporary, config, mut table, _) = proof::tests::fixture();
        let home = crate::relay::paths::home()?;
        let local = home.join("AppData/Local");
        let runtime = local.join("github-copilot-sdk/cli/1.0.80/copilot.exe");
        let bundle = local.join("Programs/GitHub Copilot");
        let host = bundle.join("github.exe");
        let trusted = table
            .trusted_copilot
            .get_mut()
            .unwrap_or_else(|e| e.into_inner());
        trusted.extend([runtime.clone(), host.clone()]);
        table
            .trusted_copilot_bundles
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bundle);
        let processes = table.processes.get_mut().unwrap_or_else(|e| e.into_inner());
        let child = processes
            .get_mut(&102)
            .ok_or_else(|| anyhow::anyhow!("the fixture adds pid 102"))?;
        child.parent = 100;
        child.executable = Some(runtime);
        child.arguments = ["copilot.exe", "--server", "--stdio", "--no-auto-update"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let app = processes
            .get_mut(&100)
            .ok_or_else(|| anyhow::anyhow!("the fixture adds pid 100"))?;
        app.executable = Some(host);
        Ok((temporary, config, table))
    }

    #[test]
    fn signed_windows_app_runtime_holds_exact_chat_and_hook() {
        let (_temporary, config, table) = fixture().expect("windows copilot fixture");
        let ids = proof::held(&config, &table, 102, 501);
        assert_eq!(ids.len(), 1);
        assert!(proof::hook_holds(&config, &table, 103, 501, &ids[0]));
        assert!(proof::held(&config, &table, 102, 999).is_empty());
    }

    #[test]
    fn signed_windows_app_chat_takes_a_relay_offer_from_its_stop_hook() {
        const HELPER: &str =
            r"C:\Users\me\AppData\Local\Programs\AgentRelay\bin\agent-relay-probe.exe";
        let (_temporary, config, table) = fixture().expect("windows copilot fixture");
        let sid = proof::held(&config, &table, 102, 501).pop().unwrap();
        CopilotSettings::new(&config, HELPER.into())
            .set_enabled(true)
            .unwrap();
        table
            .trusted_relay_helpers
            .lock()
            .unwrap()
            .insert(HELPER.into());
        let hooks: Value =
            serde_json::from_slice(&std::fs::read(config.hooks_file()).unwrap()).unwrap();
        let set_hook = |event: &str, hook: &str| {
            assert_eq!(hooks["hooks"][hook][0]["exec"], HELPER);
            let mut processes = table.processes.lock().unwrap();
            let process = processes.get_mut(&103).unwrap();
            process.executable = Some(HELPER.into());
            process.arguments = [HELPER, "copilot-hook", "--event", event]
                .into_iter()
                .map(str::to_owned)
                .collect();
        };
        set_hook("start", "sessionStart");
        let mut payload = json!({"sessionId":sid.clone(),"relayEvent":"start","relayBinding":"windows-app-binding"});
        assert_eq!(
            hook_answer(&config, &table, 501, 103, &payload),
            Some(json!({}))
        );
        let message_id = "windows-app-relay-message";
        let text = "[via Agent Relay] Hello from Codex";
        assert!(matches!(
            send(
                &config,
                &table,
                501,
                &sid,
                "windows-app-binding",
                message_id,
                text
            ),
            InjectOutcome::Waiting(_)
        ));
        set_hook("stop", "agentStop");
        payload["relayEvent"] = json!("stop");
        payload["stopReason"] = json!("end_turn");
        let answer = hook_answer(&config, &table, 501, 103, &payload).unwrap();
        assert_eq!(answer["decision"], "block");
        assert!(answer["reason"].as_str().unwrap().contains(text));
        assert_eq!(
            hook_answer(&config, &table, 501, 103, &payload),
            None,
            "a second stop is released and cannot take the same claim"
        );
    }

    #[test]
    fn copied_or_unsigned_windows_runtime_and_wrong_host_are_refused() {
        for failure in 0..7 {
            let (_temporary, config, table) = fixture().expect("windows copilot fixture");
            match failure {
                0 => table.trusted_copilot.lock().unwrap().clear(),
                1 => table.trusted_copilot_bundles.lock().unwrap().clear(),
                2 => {
                    table
                        .processes
                        .lock()
                        .unwrap()
                        .get_mut(&102)
                        .unwrap()
                        .parent = 101
                }
                _ => match failure {
                    3 => {
                        table
                            .processes
                            .lock()
                            .unwrap()
                            .get_mut(&102)
                            .unwrap()
                            .executable =
                            Some(r"C:\Users\me\AppData\Local\GitHubCopilotCLI\copilot.exe".into());
                    }
                    4 => {
                        let other = crate::relay::paths::home()
                            .unwrap()
                            .join("AppData/Local/Programs/Other App/github.exe");
                        table.trusted_copilot.lock().unwrap().insert(other.clone());
                        table
                            .processes
                            .lock()
                            .unwrap()
                            .get_mut(&100)
                            .unwrap()
                            .executable = Some(other);
                    }
                    5 => {
                        table
                            .processes
                            .lock()
                            .unwrap()
                            .get_mut(&102)
                            .unwrap()
                            .arguments = ["copilot.exe", "--stdio"]
                            .into_iter()
                            .map(str::to_owned)
                            .collect();
                    }
                    _ => {
                        table
                            .processes
                            .lock()
                            .unwrap()
                            .get_mut(&102)
                            .unwrap()
                            .arguments
                            .push("--inspect=9000".into());
                    }
                },
            }
            assert!(
                proof::held(&config, &table, 102, 501).is_empty(),
                "case {failure}"
            );
        }
    }

    #[test]
    fn only_versioned_app_cache_layout_is_accepted() {
        let local = Path::new(r"C:\Users\me\AppData\Local");
        assert!(windows_runtime_cache_path(
            Path::new(r"c:\users\ME\AppData\Local\github-copilot-sdk\cli\1.0.80-9\COPILOT.EXE"),
            local,
        ));
        for path in [
            r"C:\Users\me\AppData\Local\github-copilot-sdk\cli\latest\copilot.exe",
            r"C:\Users\me\AppData\Local\github-copilot-sdk\cli\1.0.80\sub\copilot.exe",
            r"C:\Users\me\AppData\Local\copilot-sdk\cli\1.0.80\copilot.exe",
            r"C:\Users\me\AppData\Local\GitHubCopilotCLI\copilot.exe",
            r"C:\Users\me\AppData\Local\github-copilot-sdk\cli\1.0.80\copilot-runtime.exe",
        ] {
            assert!(
                !windows_runtime_cache_path(Path::new(path), local),
                "{path}"
            );
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use crate::relay::copilot::proof;
    use crate::relay::process::{FakeProcesses, ProcessInfo, ProcessTable};

    #[test]
    fn current_and_previous_signed_runtime_cache_layouts() {
        let home = crate::relay::paths::home().unwrap();
        for relative in [
            "Library/Caches/github-copilot-sdk/cli/copilot-sdk-runtime-1.0.106/copilot-runtime",
            "Library/Caches/copilot-sdk/cli/1.0.115-7/copilot-runtime",
        ] {
            let (_temp, _config, table) = fixture().expect("copilot fixture");
            let path = home.join(relative);
            table.trusted_copilot.lock().unwrap().insert(path.clone());
            table
                .processes
                .lock()
                .unwrap()
                .get_mut(&102)
                .unwrap()
                .executable = Some(path);
            assert!(proof::runtime(&table, 102, 501).is_some(), "{relative}");
        }
        for relative in [
            "Library/Caches/copilot-sdk/cli/latest/copilot-runtime",
            "Library/Caches/copilot-sdk/cli/1.0.115-7/sub/copilot-runtime",
            "Library/Caches/other-sdk/cli/1.0.115-7/copilot-runtime",
        ] {
            assert!(
                !super::runtime_cache_path(&home.join(relative), &home),
                "{relative}"
            );
        }
    }

    #[test]
    fn a_host_renamed_during_bundle_validation_is_not_the_checked_install() {
        struct RenamedHost(FakeProcesses);
        impl ProcessTable for RenamedHost {
            fn process(&self, pid: i32) -> Option<ProcessInfo> {
                self.0.process(pid)
            }
            fn all_pids(&self) -> Vec<i32> {
                self.0.all_pids()
            }
            fn executable(&self, pid: i32) -> Option<std::path::PathBuf> {
                self.0.executable(pid)
            }
            fn is_trusted_codex(&self, executable: &std::path::Path) -> bool {
                self.0.is_trusted_codex(executable)
            }
            fn command_line(&self, pid: i32) -> crate::relay::process::CommandLine {
                self.0.command_line(pid)
            }
            fn arguments(&self, pid: i32) -> Vec<String> {
                self.0.arguments(pid)
            }
            fn open_files(&self, pid: i32) -> Vec<std::path::PathBuf> {
                self.0.open_files(pid)
            }
            fn cwd(&self, pid: i32) -> Option<std::path::PathBuf> {
                self.0.cwd(pid)
            }
            fn start_clock(&self) -> crate::relay::process::StartClock {
                self.0.start_clock()
            }
            fn is_trusted_copilot(&self, pid: i32, executable: &std::path::Path) -> bool {
                self.0.is_trusted_copilot(pid, executable)
            }
            fn is_trusted_copilot_bundle(&self, bundle: &std::path::Path) -> bool {
                let valid = self.0.is_trusted_copilot_bundle(bundle);
                self.0
                    .processes
                    .lock()
                    .unwrap()
                    .get_mut(&100)
                    .unwrap()
                    .executable =
                    Some("/Applications/Renamed Copilot.app/Contents/MacOS/github".into());
                valid
            }
        }
        let (_home, _config, table) = fixture().expect("copilot fixture");
        let process = table.process(102).unwrap();
        let exe = table.executable(102).unwrap();
        assert!(super::runtime(&RenamedHost(table), process, &exe).is_none());
    }

    fn fixture() -> anyhow::Result<(
        tempfile::TempDir,
        crate::relay::copilot::CopilotConfig,
        FakeProcesses,
    )> {
        let (home, config, mut table, _) = proof::tests::fixture();
        let user_home = crate::relay::paths::home()?;
        let exe = user_home.join(
            "Library/Caches/github-copilot-sdk/cli/copilot-sdk-runtime-1.0.106/copilot-runtime",
        );
        let bundle = std::path::PathBuf::from("/Applications/GitHub Copilot.app");
        let host = bundle.join("Contents/MacOS/github");
        let trusted = table
            .trusted_copilot
            .get_mut()
            .unwrap_or_else(|e| e.into_inner());
        trusted.extend([exe.clone(), host.clone()]);
        table
            .trusted_copilot_bundles
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .insert(bundle);
        let processes = table.processes.get_mut().unwrap_or_else(|e| e.into_inner());
        let runtime = processes
            .get_mut(&102)
            .ok_or_else(|| anyhow::anyhow!("the fixture adds pid 102"))?;
        runtime.parent = 100;
        runtime.executable = Some(exe);
        runtime.arguments = vec![
            "copilot-runtime".into(),
            "--server".into(),
            "--stdio".into(),
        ];
        let app = processes
            .get_mut(&100)
            .ok_or_else(|| anyhow::anyhow!("the fixture adds pid 100"))?;
        app.executable = Some(host);
        Ok((home, config, table))
    }

    #[test]
    fn signed_desktop_runtime_holds_exact_sessions_and_direct_hooks() {
        let (_home, config, table) = fixture().expect("copilot fixture");
        let ids = proof::held(&config, &table, 102, 501);
        assert_eq!(ids.len(), 1);
        assert!(proof::hook_holds(&config, &table, 103, 501, &ids[0]));
        assert!(proof::held(&config, &table, 102, 999).is_empty());
    }

    #[test]
    fn unsigned_code_or_an_unsealed_desktop_bundle_is_refused() {
        for runtime in [true, false] {
            let (_home, config, table) = fixture().expect("copilot fixture");
            if runtime {
                table.trusted_copilot.lock().unwrap().clear();
            } else {
                table.trusted_copilot_bundles.lock().unwrap().clear();
            }
            assert!(proof::held(&config, &table, 102, 501).is_empty());
        }
    }

    #[test]
    fn a_copied_runtime_or_unrelated_parent_cannot_name_a_chat() {
        for parent in [true, false] {
            let (_home, config, table) = fixture().expect("copilot fixture");
            let mut processes = table.processes.lock().unwrap();
            if parent {
                processes.get_mut(&102).unwrap().parent = 101;
            } else {
                let copy = std::path::PathBuf::from("/tmp/copilot-sdk-runtime-1/copilot-runtime");
                table.trusted_copilot.lock().unwrap().insert(copy.clone());
                processes.get_mut(&102).unwrap().executable = Some(copy);
            }
            drop(processes);
            assert!(proof::held(&config, &table, 102, 501).is_empty());
        }
    }

    #[test]
    fn debugged_or_wrong_mode_runtime_is_refused() {
        for args in [
            vec!["--server", "--stdio", "--inspect=9000"],
            vec!["--stdio"],
        ] {
            let (_home, config, table) = fixture().expect("copilot fixture");
            table
                .processes
                .lock()
                .unwrap()
                .get_mut(&102)
                .unwrap()
                .arguments = args.into_iter().map(str::to_owned).collect();
            assert!(proof::held(&config, &table, 102, 501).is_empty());
        }
    }
}
