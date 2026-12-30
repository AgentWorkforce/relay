//! Constructs the Codex and Claude hooks and schedules their startup refreshes.

use super::*;

pub(super) struct DesktopHooks {
    pub(super) stop_hook_inbox: Arc<codex::stop_hook::StopHookInbox>,
    pub(super) home_hooks: Arc<codex::stop_hook::HomeHooks>,
    pub(super) stop_hook_settings: Arc<codex::stop_hook::CodexStopHookSettings>,
    pub(super) session_hook_settings: Arc<claude::session_hook::ClaudeSessionHookSettings>,
}

pub(super) fn setup(
    config: &Config,
    local: &LocalConfig,
    build: &outbound::Build,
    relay_send_socket: &Path,
    hook_runtime: codex::stop_hook::HookRuntime,
) -> DesktopHooks {
    let development = build.is_development();
    // Agent Relay's Codex hook, which hands relayed messages into a running
    // turn (`codex::turn_hook`, its route claims kept beside the store) and
    // shows them in Conductor's Codex chats (`codex::stop_hook`). An
    // installed copy is brought up to date and trusted again off the start
    // path, as that asks Codex's own app-server.
    let stop_hook_inbox = Arc::new(codex::stop_hook::StopHookInbox::with_turns(
        codex::turn_hook::TurnInbox::open(config.app_data_dir.join(codex::turn_hook::RECORD)),
    ));
    // With the hook, Codex rules that let the probe's own client reach this
    // core's session socket from Codex's sandbox (`stop_hook::SandboxRules`).
    let probe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-relay-node"));
    // Codex matches its rules only against an unquoted program, so while
    // either hook's rules are in place a probe whose path needs quoting is
    // named by a space-free link to it, in the rules and the hints alike.
    let probe_alias = crate::relay::probe_alias::ProbeAlias::system(
        probe.clone(),
        &config.home,
        &config.app_data_dir,
        build,
    );
    // Codex trusts the hook by its command, so on Windows, where each release
    // installs in a folder of its own, the hook runs a copy kept at one path
    // (`hook_program`) and an update does not ask for its review again.
    let hook_program = if development {
        probe.clone()
    } else {
        crate::relay::hook_program::stable(&probe, &config.app_data_dir)
    };
    // Each other shared Codex home's own hook inbox, its running-turn claims
    // kept apart from the default home's (`stop_hook::HomeHooks`).
    let home_hooks = Arc::new(codex::stop_hook::HomeHooks::new(
        local.codex.home.clone(),
        stop_hook_inbox.clone(),
        Some(config.app_data_dir.clone()),
    ));
    let hook_codex = local.codex.clone();
    let stop_hook_settings = Arc::new(
        codex::stop_hook::CodexStopHookSettings::with_cli_lookup(
            local.codex.home.clone(),
            codex::stop_hook::CodexStopHookSettings::command_for_build(
                &hook_program,
                build,
                relay_send_socket,
            ),
            move || hook_codex.executable().map(Path::to_path_buf),
            stop_hook_inbox.clone(),
            hook_runtime,
        )
        .with_mcp_server(crate::relay::hosted_mcp::server_for(config))
        .with_sandbox_rules(codex::stop_hook::SandboxRules {
            probe: probe.clone(),
            socket: relay_send_socket.to_path_buf(),
        })
        .with_state_dir(config.app_data_dir.clone())
        .with_probe_alias(probe_alias.clone())
        // And in every other shared Codex home, removed from one unshared.
        .with_other_homes(local.codex_homes.clone(), home_hooks.clone()),
    );
    if !development {
        let stop_hook_settings = stop_hook_settings.clone();
        let discovery = local.codex.startup_executable.clone();
        let _ = std::thread::Builder::new()
            .name("codex-stop-hook".into())
            .spawn(move || {
                let pending = discovery.filter(|probe| probe.get().is_none());
                stop_hook_settings.refresh();
                // Wait outside hook settings serialization. Refresh reads
                // the current choice again after the probe publishes.
                if pending.is_some_and(|probe| probe.wait().is_some()) {
                    stop_hook_settings.refresh();
                }
            });
    } else {
        stop_hook_settings.reconcile_probe_alias();
    }
    // Claude Code SessionStart hook (`claude::session_hook`), on by default
    // after sign-in unless the person chose Off. Its join prompt is shown only
    // for selected-session sharing; an installed copy is brought up to date
    // and copied to a login added since. With the hook, Claude Code rules
    // that let the session run this probe's read and reply commands on this
    // core's session socket without a prompt (`session_hook::PermissionRules`).
    let session_hook_settings = Arc::new(
        claude::session_hook::ClaudeSessionHookSettings::new(
            &local.claude,
            claude::session_hook::ClaudeSessionHookSettings::command_for_build(
                &probe,
                build,
                relay_send_socket,
            ),
        )
        .with_permission_rules(
            claude::session_hook::PermissionRules {
                probe: probe.clone(),
                socket: relay_send_socket.to_path_buf(),
            },
            config.app_data_dir.clone(),
        )
        .with_state_dir(config.app_data_dir.clone())
        .with_probe_alias(probe_alias),
    );
    if !development {
        let session_hook_settings = session_hook_settings.clone();
        let _ = std::thread::Builder::new()
            .name("claude-session-hook".into())
            .spawn(move || session_hook_settings.refresh());
    } else {
        session_hook_settings.reconcile_probe_alias();
    }
    DesktopHooks {
        stop_hook_inbox,
        home_hooks,
        stop_hook_settings,
        session_hook_settings,
    }
}
