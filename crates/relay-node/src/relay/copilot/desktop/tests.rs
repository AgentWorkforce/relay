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
