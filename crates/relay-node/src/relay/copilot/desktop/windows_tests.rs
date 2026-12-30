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
    const HELPER: &str = r"C:\Users\me\AppData\Local\Programs\AgentRelay\bin\agent-relay-probe.exe";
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
    let mut payload =
        json!({"sessionId":sid.clone(),"relayEvent":"start","relayBinding":"windows-app-binding"});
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
