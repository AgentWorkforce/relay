//! Hook, gateway, and settings extension assembly helpers for `plugins`.

use super::*;

pub(super) fn configure_gateways(
    local: &mut LocalConfig,
    config: &Config,
    production: bool,
    client_home: &Path,
    client_env: &BTreeMap<String, String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> crate::relay::trusted::TrustedSenders {
    // The person's OpenClaw Gateway, reached on loopback; on unless
    // `AGENT_RELAY_ENABLE_OPENCLAW=0`, and listed only while it answers.
    local.openclaw = (production && env("AGENT_RELAY_ENABLE_OPENCLAW").as_deref() != Some("0"))
        .then(|| {
            crate::relay::openclaw::OpenClawConfig::new(
                client_env,
                client_home,
                &config.app_data_dir,
            )
        });
    // The person's Hermes, through its loopback API; on unless
    // `AGENT_RELAY_ENABLE_HERMES=0`, and listed only while the API answers.
    local.hermes =
        (production && env("AGENT_RELAY_ENABLE_HERMES").as_deref() != Some("0")).then(|| {
            crate::relay::hermes::HermesConfig::new(client_env, client_home, &config.app_data_dir)
        });
    let trusted_senders = crate::relay::trusted::TrustedSenders::new(&config.app_data_dir);
    if let Some(openclaw) = &mut local.openclaw {
        openclaw.trusted = trusted_senders.clone();
    }
    if let Some(hermes) = &mut local.hermes {
        hermes.trusted = trusted_senders.clone();
    }
    trusted_senders
}

pub(super) fn build_claude_settings(local: &LocalConfig, production: bool) -> Arc<ClaudeSettings> {
    let settings = Arc::new(ClaudeSettings::new(&local.claude));
    // Other Claude logins (`~/.claude-<name>`) follow this one's direct
    // delivery; one added since the last start is brought in line here.
    if production {
        let settings = settings.clone();
        let _ = std::thread::Builder::new()
            .name("claude-logins".into())
            .spawn(move || {
                let _ = settings.follow_default();
            });
    }
    settings
}

pub(super) fn build_antigravity_settings(
    local: &LocalConfig,
    probe: &Path,
    production: bool,
) -> Arc<crate::relay::antigravity::AntigravitySettings> {
    // Agent Relay's Antigravity hooks in ~/.gemini/config/hooks.json hand
    // staged messages to the session at its next tool call or turn end. An
    // installed copy is brought up to date off the start path in production.
    let antigravity_settings = Arc::new(crate::relay::antigravity::AntigravitySettings::new(
        &local.antigravity,
        probe.to_path_buf(),
    ));
    if production {
        let antigravity_settings = antigravity_settings.clone();
        let _ = std::thread::Builder::new()
            .name("antigravity-hooks".into())
            .spawn(move || {
                if let Err(error) = antigravity_settings.refresh() {
                    crate::relay::diagnostics::write(format_args!(
                        "antigravity: hooks refresh failed: {error}"
                    ));
                }
            });
    }
    antigravity_settings
}

pub(super) fn build_cursor_settings(
    local: &LocalConfig,
    probe: &Path,
    production: bool,
) -> Arc<crate::relay::cursor_cli::CursorSettings> {
    // Agent Relay's Cursor CLI hooks in ~/.cursor/hooks.json hand staged
    // messages to the session at its next tool call or turn end. An
    // installed copy is brought up to date off the start path in production.
    let cursor_settings = Arc::new(crate::relay::cursor_cli::CursorSettings::new(
        &local.cursor,
        crate::relay::cursor_cli::CursorSettings::command_for(probe),
    ));
    if production {
        let cursor_settings = cursor_settings.clone();
        let _ = std::thread::Builder::new()
            .name("cursor-hooks".into())
            .spawn(move || {
                if let Err(error) = cursor_settings.refresh() {
                    crate::relay::diagnostics::write(format_args!(
                        "cursor: hooks refresh failed: {error}"
                    ));
                }
            });
    }
    cursor_settings
}

pub(super) struct HookContext<'a> {
    pub(super) config: &'a Config,
    pub(super) local: &'a LocalConfig,
    pub(super) build: &'a outbound::Build,
    pub(super) development: bool,
    pub(super) probe: &'a Path,
    pub(super) relay_send_socket: &'a Path,
    pub(super) hook_runtime: codex::stop_hook::HookRuntime,
    pub(super) probe_alias: Arc<crate::relay::probe_alias::ProbeAlias>,
}

pub(super) fn build_stop_hook_settings(
    ctx: &HookContext<'_>,
    stop_hook_inbox: Arc<codex::stop_hook::StopHookInbox>,
    home_hooks: Arc<codex::stop_hook::HomeHooks>,
) -> Arc<codex::stop_hook::CodexStopHookSettings> {
    // Codex trusts the hook by its command, so on Windows, where each release
    // installs in a folder of its own, the hook runs a copy kept at one path
    // (`hook_program`) and an update does not ask for its review again.
    let hook_program = if ctx.development {
        ctx.probe.to_path_buf()
    } else {
        crate::relay::hook_program::stable(ctx.probe, &ctx.config.app_data_dir)
    };
    let hook_codex = ctx.local.codex.clone();
    let stop_hook_settings = Arc::new(
        codex::stop_hook::CodexStopHookSettings::with_cli_lookup(
            ctx.local.codex.home.clone(),
            codex::stop_hook::CodexStopHookSettings::command_for_build(
                &hook_program,
                ctx.build,
                ctx.relay_send_socket,
            ),
            move || hook_codex.executable().map(Path::to_path_buf),
            stop_hook_inbox,
            ctx.hook_runtime,
        )
        .with_startup_discovery(ctx.local.codex.startup_executable.clone())
        .with_mcp_server(crate::relay::hosted_mcp::server_for(ctx.config))
        .with_sandbox_rules(codex::stop_hook::SandboxRules {
            probe: ctx.probe.to_path_buf(),
            socket: ctx.relay_send_socket.to_path_buf(),
        })
        .with_state_dir(ctx.config.app_data_dir.clone())
        .with_probe_alias(ctx.probe_alias.clone())
        // And in every other shared Codex home, removed from one unshared.
        .with_other_homes(ctx.local.codex_homes.clone(), home_hooks),
    );
    if !ctx.development {
        let stop_hook_settings = stop_hook_settings.clone();
        let discovery = ctx.local.codex.startup_executable.clone();
        let _ = std::thread::Builder::new()
            .name("codex-stop-hook".into())
            .spawn(move || {
                // Conductor's preferred bundled CLI may already be usable even
                // while an unrelated generic CLI directory probe is stalled.
                stop_hook_settings.refresh();
                if let Some(probe) = discovery {
                    let _ = probe.wait();
                    // Every result, including None, can change the selection.
                    stop_hook_settings.refresh();
                }
            });
    } else {
        stop_hook_settings.reconcile_probe_alias();
    }
    stop_hook_settings
}

pub(super) fn build_session_hook_settings(
    ctx: &HookContext<'_>,
) -> Arc<claude::session_hook::ClaudeSessionHookSettings> {
    let session_hook_settings = Arc::new(
        claude::session_hook::ClaudeSessionHookSettings::new(
            &ctx.local.claude,
            claude::session_hook::ClaudeSessionHookSettings::command_for_build(
                ctx.probe,
                ctx.build,
                ctx.relay_send_socket,
            ),
        )
        .with_permission_rules(
            claude::session_hook::PermissionRules {
                probe: ctx.probe.to_path_buf(),
                socket: ctx.relay_send_socket.to_path_buf(),
            },
            ctx.config.app_data_dir.clone(),
        )
        .with_state_dir(ctx.config.app_data_dir.clone())
        .with_probe_alias(ctx.probe_alias.clone()),
    );
    if !ctx.development {
        let session_hook_settings = session_hook_settings.clone();
        let _ = std::thread::Builder::new()
            .name("claude-session-hook".into())
            .spawn(move || session_hook_settings.refresh());
    } else {
        session_hook_settings.reconcile_probe_alias();
    }
    session_hook_settings
}

pub(super) struct SettingsBundle {
    pub(super) claude: Arc<ClaudeSettings>,
    pub(super) pi: Arc<crate::relay::pi::setup::PiSetup>,
    pub(super) omp: Arc<crate::relay::pi::setup::PiSetup>,
    pub(super) grok: Arc<GrokSettings>,
    pub(super) opencode: Arc<OpenCodeSettings>,
    pub(super) devin: Arc<devin::DevinSettings>,
    pub(super) cursor: Arc<crate::relay::cursor_cli::CursorSettings>,
    pub(super) antigravity: Arc<crate::relay::antigravity::AntigravitySettings>,
    pub(super) stop_hook: Arc<codex::stop_hook::CodexStopHookSettings>,
    pub(super) session_hook: Arc<claude::session_hook::ClaudeSessionHookSettings>,
    pub(super) trusted: Arc<crate::relay::trusted::TrustedSettings>,
    pub(super) openclaw_tools: Option<Arc<crate::relay::openclaw::relay_tools::RelayTools>>,
}

pub(super) fn build_settings_extensions(
    local: &LocalConfig,
    env: &dyn Fn(&str) -> Option<String>,
    client_home: &Path,
    development: bool,
    production: bool,
    bundle: SettingsBundle,
) -> Vec<Arc<dyn crate::relay::agents::SettingsExtension>> {
    // The Codex homes watched (`codex_dirs`), kept in this client's
    // relay home; delivery reads them through `LocalConfig`.
    let codex_homes = Arc::new(crate::relay::codex_dirs::CodexHomeSettings::from_env(
        env,
        client_home,
    ));
    let mut extensions: Vec<Arc<dyn crate::relay::agents::SettingsExtension>> = if development {
        // Agent Relay Dev leaves shared user-level hook settings
        // (Devin, Cursor, Antigravity, etc.) to the production
        // build, and the Codex homes, kept in the shared relay
        // home, too.
        vec![bundle.claude]
    } else if !production {
        // A profile build's own hooks, marked with its session
        // socket (`hook_owner`); nothing every build shares.
        vec![
            bundle.claude,
            codex_homes,
            bundle.stop_hook,
            bundle.session_hook,
        ]
    } else {
        vec![
            bundle.claude,
            codex_homes,
            bundle.pi,
            bundle.omp,
            bundle.grok,
            bundle.opencode,
            bundle.devin,
            bundle.cursor,
            bundle.antigravity,
            bundle.stop_hook,
            bundle.session_hook,
        ]
    };
    if let Some(openclaw) = &local.openclaw {
        extensions.push(Arc::new(
            crate::relay::openclaw::OpenClawSettings::new(openclaw)
                .with_tools(bundle.openclaw_tools),
        ));
    }
    if let Some(hermes) = &local.hermes {
        extensions.push(Arc::new(crate::relay::hermes::HermesSettings::new(hermes)));
    }
    extensions.push(bundle.trusted);
    extensions
}

pub(super) fn build_trusted_settings(
    local: &LocalConfig,
    trusted_senders: crate::relay::trusted::TrustedSenders,
) -> Arc<crate::relay::trusted::TrustedSettings> {
    let (openclaw, hermes) = (local.openclaw.clone(), local.hermes.clone());
    Arc::new(crate::relay::trusted::TrustedSettings::new(
        trusted_senders,
        move || {
            openclaw.as_ref().is_some_and(|c| c.installed())
                || hermes.as_ref().is_some_and(|c| c.installed())
        },
    ))
}
