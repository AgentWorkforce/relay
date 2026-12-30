//! The plugins `serve` runs with on this computer: discovery,
//! injection, the settings extensions, the relay-send socket and the
//! spawner, assembled from the environment.

use super::*;
use std::collections::BTreeMap;

/// The daemon's plugins for this computer: discovery, injection, Claude
/// Code's direct-delivery setting and the relay-send socket.
pub fn plugins(config: &Config) -> Plugins {
    plugins_with(config, None)
}

/// Where this build's agent CLIs keep their settings, when not in this
/// person's own home: a development build's private profiles.
pub struct ClientProfile {
    pub home: PathBuf,
    pub env: BTreeMap<String, String>,
    pub agent_environment: claude::AgentEnvironment,
    /// Whether the profiles are private; nothing else runs when they are not.
    pub safe: bool,
}

/// `plugins`, launching agent CLIs with `agent_environment`.
pub fn plugins_with(
    config: &Config,
    agent_environment: Option<claude::AgentEnvironment>,
) -> Plugins {
    plugins_for(config, agent_environment, None)
}

/// Whether `config` is a development build's.
pub fn is_development(config: &Config) -> bool {
    config
        .app_data_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".dev"))
}

/// This computer's agent configuration for a client home and environment.
pub fn local_config(
    config: &Config,
    client_home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> LocalConfig {
    let mut local = LocalConfig::from_env(env, client_home);
    if is_development(config) {
        local.development_build = true;
        local.claude.dirs =
            crate::relay::claude_dirs::ClaudeDirs::development(&config.app_data_dir);
    }
    local
}

/// `plugins_with`, with a build's client `profile`.
pub fn plugins_for(
    config: &Config,
    agent_environment: Option<claude::AgentEnvironment>,
    profile: Option<ClientProfile>,
) -> Plugins {
    plugins_with_options(config, agent_environment, profile, true, Default::default())
}

/// `plugins_for`; `install_unasked` false (a core `relay init`
/// manages) leaves Pi's folder alone until `pi_extension` is turned on,
/// and Devin's `config.json` until `devin_direct_delivery` is.
/// `sources` are what the build knows about sessions beyond this computer's
/// discovery.
pub fn plugins_with_options(
    config: &Config,
    agent_environment: Option<claude::AgentEnvironment>,
    profile: Option<ClientProfile>,
    install_unasked: bool,
    sources: crate::relay::session_sources::SessionSources,
) -> Plugins {
    assemble_plugins(
        config,
        agent_environment,
        profile,
        install_unasked,
        sources,
        local_config,
        Default::default(),
    )
}

fn assemble_plugins(
    config: &Config,
    agent_environment: Option<claude::AgentEnvironment>,
    profile: Option<ClientProfile>,
    install_unasked: bool,
    sources: crate::relay::session_sources::SessionSources,
    load_local: impl FnOnce(&Config, &Path, &dyn Fn(&str) -> Option<String>) -> LocalConfig,
    hook_runtime: codex::stop_hook::HookRuntime,
) -> Plugins {
    let build = outbound::Build::of(&config.app_data_dir);
    let development = build.is_development();
    // Agent Relay itself: the one build that owns the integrations whose
    // files or inboxes every build would share (Pi, OMP, Grok, OpenCode,
    // Devin, Cursor, Antigravity, OpenClaw, Hermes, the other Claude logins).
    // Agent Relay Dev and profile builds leave them to it.
    let production = build == outbound::Build::Production;
    let clients = profile;
    let client_home = clients
        .as_ref()
        .map(|clients| &clients.home)
        .unwrap_or(&config.home);
    let client_env = clients
        .as_ref()
        .map(|clients| &clients.env)
        .unwrap_or(&config.env);
    let agent_environment = clients
        .as_ref()
        .map(|clients| clients.agent_environment.clone())
        .or(agent_environment);
    let env = |key: &str| client_env.get(key).cloned();
    let mut local = load_local(config, client_home, &env);
    if clients.as_ref().is_some_and(|clients| !clients.safe) {
        return Plugins::default();
    }
    if development {
        let isolated_profile = clients.is_some();
        migrate_legacy_dev_inbox(
            &local.devin.data_dir.join("relay").join("inbox-dev.d"),
            &local.devin.inbox(),
            isolated_profile,
        );
        migrate_legacy_dev_inbox(
            &local
                .cursor
                .home
                .join(".agentworkforce")
                .join("desktop")
                .join("cursor")
                .join("inbox-dev.d"),
            &local.cursor.inbox(),
            isolated_profile,
        );
    }
    // Pi's and OMP's extension is one file every build would share, so a
    // profile build never writes it, not even at start.
    let install_pi_at_start = install_unasked && !matches!(build, outbound::Build::Profile(_));
    let pi_setup = Arc::new(crate::relay::pi::setup::PiSetup::new(
        &local.pi,
        install_pi_at_start,
    ));
    let omp_setup = Arc::new(crate::relay::pi::setup::PiSetup::new(
        &local.omp,
        install_pi_at_start,
    ));
    local.spawned_grok = Some(config.app_data_dir.join("spawned-agents/grok"));
    local.existing_grok = enablement::Paths::from_env(&env, &config.app_data_dir);
    // The relay-send (session) socket this core serves: reads, reply hints
    // and Codex's sandbox rules (`stop_hook::SandboxRules`) all name it.
    let relay_send_socket = outbound::default_socket(&env, &config.app_data_dir, local.uid);
    crate::relay::message_pointer::configure(&config.app_data_dir, &relay_send_socket);
    // The journal is this route's dedupe record under app data, created on
    // the first delivery. A Paseo `muse serve` can be the only Muse store on
    // the machine, and a path here creates nothing until a message is sent.
    local.existing_muse_journal = local.muse_open.then(|| {
        config
            .app_data_dir
            .join("existing-muse-sessions")
            .join("journal")
    });
    // Actions (injection, launches, stops) read the kernel directly; scans
    // share one time-bounded snapshot over the same table.
    let table: Arc<dyn ProcessTable> = Arc::new(SystemProcesses::default());
    let scans: Arc<dyn ProcessTable> = Arc::new(ProcessSnapshot::new(table.clone()));
    let serving = ServingPath::default();
    let routes = Arc::new(SystemCodexRoutes::new(
        local.codex.clone(),
        table.clone(),
        local.uid,
    ));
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
    let grok_settings = Arc::new(GrokSettings::new(&local.grok));
    let opencode_settings = Arc::new(OpenCodeSettings::new(&local.opencode));
    local.sources = sources;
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
    // Devin's lifecycle hooks in ~/.config/devin/config.json drain the
    // inbox deliveries stage into the conversation — the managed route in.
    let devin_settings = Arc::new(
        devin::DevinSettings::new(
            &local.devin,
            devin::DevinSettings::command_for(
                &std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-relay-node")),
            ),
        )
        .with_question_hook_unasked(install_unasked),
    );
    // Agent Relay's Antigravity hooks in ~/.gemini/config/hooks.json hand
    // staged messages to the session at its next tool call or turn end. An
    // installed copy is brought up to date off the start path in production.
    local.antigravity.set_build(build.clone());
    let antigravity_settings = Arc::new(crate::relay::antigravity::AntigravitySettings::new(
        &local.antigravity,
        std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-relay-node")),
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
    // Agent Relay's Cursor CLI hooks in ~/.cursor/hooks.json hand staged
    // messages to the session at its next tool call or turn end. An
    // installed copy is brought up to date off the start path in production.
    let cursor_settings = Arc::new(crate::relay::cursor_cli::CursorSettings::new(
        &local.cursor,
        crate::relay::cursor_cli::CursorSettings::command_for(
            &std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-relay-node")),
        ),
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
    // OpenCode processes started from now on load this build's plugin. A
    // copy that cannot be rewritten keeps working as the older version.
    if production {
        let _ = opencode_settings.refresh_plugin();
    }
    local.spawn_logs = Some(
        config
            .app_data_dir
            .join(crate::relay::spawn::launch::SPAWN_LOGS),
    );
    local.opencode_open_journal = local.opencode_open.then(|| {
        config
            .app_data_dir
            .join("existing-opencode-sessions")
            .join("journal")
    });
    let managed = Arc::new(ManagedSessions::system(
        &config.app_data_dir,
        table.clone(),
        &env,
        agent_environment.clone(),
    ));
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
        &build,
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
                &build,
                &relay_send_socket,
            ),
            move || hook_codex.executable().map(Path::to_path_buf),
            stop_hook_inbox.clone(),
            hook_runtime,
        )
        .with_mcp_server(crate::relay::hosted_mcp::server_for(config))
        .with_sandbox_rules(codex::stop_hook::SandboxRules {
            probe: probe.clone(),
            socket: relay_send_socket.clone(),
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
                &build,
                &relay_send_socket,
            ),
        )
        .with_permission_rules(
            claude::session_hook::PermissionRules {
                probe: probe.clone(),
                socket: relay_send_socket.clone(),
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
    // Each harness's adapter, on this computer.
    let harnesses = crate::relay::harness::HarnessContext {
        environment: agent_environment.clone(),
        antigravity: Some(local.antigravity.clone()),
        codex: Some(local.codex.clone()),
        opencode_owner_socket: Some(relay_send_socket.clone()),
        ..crate::relay::harness::HarnessContext::system(
            client_env,
            client_home,
            &config.app_data_dir,
            table.clone(),
        )
    };
    let spawner = Arc::new(crate::relay::spawn::launch::RegistrySpawner(
        crate::relay::harness::Registry::builtin(&harnesses),
    ));
    // Trusted senders apply to OpenClaw and Hermes alike; shown while
    // either is set up.
    let trusted = {
        let (openclaw, hermes) = (local.openclaw.clone(), local.hermes.clone());
        Arc::new(crate::relay::trusted::TrustedSettings::new(
            trusted_senders,
            move || {
                openclaw.as_ref().is_some_and(|c| c.installed())
                    || hermes.as_ref().is_some_and(|c| c.installed())
            },
        ))
    };

    // Agent Relay's tools for OpenClaw agents, signed in from Settings; the
    // OpenClaw setting serves them (`SettingsExtension::openclaw_tools`).
    let openclaw_tools = local.openclaw.as_ref().map(|openclaw| {
        Arc::new(crate::relay::openclaw::relay_tools::RelayTools::system(
            openclaw,
            table.clone(),
            local.uid,
            client_home,
        ))
    });
    // Which shared Codex home each thread was last proven in, one record for
    // delivery and the session directory (`codex_homes`).
    let codex_home_index = super::CodexHomeIndex::default();
    Plugins {
        injector: Arc::new(
            LocalInjector::new(
                local.clone(),
                table.clone(),
                CodexRouter::new(routes).with_stop_hook(stop_hook_inbox.clone()),
                serving.clone(),
            )
            .with_codex_home_index(codex_home_index.clone())
            .with_codex_home_hooks(home_hooks.clone())
            .with_managed(managed.clone())
            .with_agent_environment(agent_environment),
        ),
        sessions: Arc::new(
            LocalSessions::new(local.clone(), table.clone())
                .with_codex_home_index(codex_home_index)
                .with_scans(scans.clone())
                .with_codex_hook(stop_hook_inbox.clone())
                .with_managed(managed),
        ),
        settings: {
            // The Codex homes watched (`codex_dirs`), kept in this client's
            // relay home; delivery reads them through `LocalConfig`.
            let codex_homes = Arc::new(crate::relay::codex_dirs::CodexHomeSettings::from_env(
                &env,
                client_home,
            ));
            let mut extensions: Vec<Arc<dyn crate::relay::agents::SettingsExtension>> =
                if development {
                    // Agent Relay Dev leaves shared user-level hook settings
                    // (Devin, Cursor, Antigravity, etc.) to the production
                    // build, and the Codex homes, kept in the shared relay
                    // home, too.
                    vec![settings.clone()]
                } else if !production {
                    // A profile build's own hooks, marked with its session
                    // socket (`hook_owner`); nothing every build shares.
                    vec![
                        settings.clone(),
                        codex_homes,
                        stop_hook_settings,
                        session_hook_settings,
                    ]
                } else {
                    vec![
                        settings.clone(),
                        codex_homes,
                        pi_setup,
                        omp_setup,
                        grok_settings,
                        opencode_settings,
                        devin_settings,
                        cursor_settings,
                        antigravity_settings,
                        stop_hook_settings,
                        session_hook_settings,
                    ]
                };
            if let Some(openclaw) = &local.openclaw {
                extensions.push(Arc::new(
                    crate::relay::openclaw::OpenClawSettings::new(openclaw)
                        .with_tools(openclaw_tools.clone()),
                ));
            }
            if let Some(hermes) = &local.hermes {
                extensions.push(Arc::new(crate::relay::hermes::HermesSettings::new(hermes)));
            }
            extensions.push(trusted.clone());
            extensions
        },
        trusted: Some(trusted),
        codex_stop_hook: Some(stop_hook_inbox),
        codex_home_hooks: Some(home_hooks),
        relay_send: Some(RelaySend {
            socket: relay_send_socket,
            pointer: outbound::pointer_path(&config.home, &config.app_data_dir),
            direct_delivery: settings,
            serving,
            agent_led_defaults_at_start: false,
        }),
        spawner,
        processes: scans,
        ..Plugins::default()
    }
}

/// Only what finds sessions on this computer, for `serve --observer`: it
/// reads what the agents keep, and constructs nothing that installs,
/// refreshes or delivers.
pub fn discovery_plugins(config: &Config, profile: Option<ClientProfile>) -> Plugins {
    crate::relay::config_dirs::leave_running_unrecorded();
    if profile.as_ref().is_some_and(|profile| !profile.safe) {
        return Plugins::default();
    }
    let (home, env) = profile
        .as_ref()
        .map_or((&config.home, &config.env), |profile| {
            (&profile.home, &profile.env)
        });
    let lookup = |key: &str| env.get(key).cloned();
    let mut local = local_config(config, home, &lookup);
    local.existing_grok = enablement::Paths::from_env(&lookup, &config.app_data_dir);
    local
        .antigravity
        .set_build(outbound::Build::of(&config.app_data_dir));
    // Whether its API answers, only read. Named by the production core's
    // directory, where turning Hermes off is kept. OpenClaw's Gateway lists
    // nothing before it pairs a device that may write, so it is left out.
    local.hermes = (lookup("AGENT_RELAY_ENABLE_HERMES").as_deref() != Some("0")).then(|| {
        crate::relay::hermes::HermesConfig::new(
            env,
            home,
            &crate::relay::app_store::default_data_dir(&lookup, home),
        )
    });
    let table: Arc<dyn ProcessTable> = Arc::new(SystemProcesses::default());
    let scans: Arc<dyn ProcessTable> = Arc::new(ProcessSnapshot::new(table.clone()));
    Plugins {
        sessions: Arc::new(LocalSessions::new(local, table).with_scans(scans.clone())),
        processes: scans,
        ..Plugins::default()
    }
}

/// One-time Dev-only upgrade migration: moves pending messages and consumed-message
/// records (`drained/`, `claimed/`) from a pre-upgrade `inbox-dev.d` queue into
/// `inbox.d`. Production never calls this. When running outside an isolated
/// `ClientProfile` (`!isolated_profile`), an existing `inbox.d` belongs to
/// Production and is never merged into.
fn migrate_legacy_dev_inbox(legacy: &Path, current: &Path, isolated_profile: bool) {
    let Ok(meta) = std::fs::symlink_metadata(legacy) else {
        return;
    };
    if !meta.file_type().is_dir() || !crate::platform::fs::owned_by_current_user(&meta) {
        return;
    }
    if !isolated_profile && std::fs::symlink_metadata(current).is_ok() {
        return;
    }
    let Some(parent) = current.parent() else {
        return;
    };
    let Ok(_lock) = crate::platform::fs::lock_exclusive(&parent.join(".inbox-migrate.lock")) else {
        return;
    };
    let Ok(meta) = std::fs::symlink_metadata(legacy) else {
        return;
    };
    if !meta.file_type().is_dir() || !crate::platform::fs::owned_by_current_user(&meta) {
        return;
    }
    if std::fs::symlink_metadata(current).is_err() {
        if std::fs::rename(legacy, current).is_ok() {
            let _ = crate::platform::fs::sync_dir(parent);
        }
        return;
    }
    if !isolated_profile {
        return;
    }
    merge_inbox_dir(legacy, current, true);
    let _ = std::fs::remove_dir(legacy);
}

fn merge_inbox_dir(from: &Path, into: &Path, allow_subdirs: bool) {
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    let _ = crate::platform::fs::create_private_dir_all(into);
    for entry in entries.flatten() {
        let src = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&src) else {
            continue;
        };
        if !crate::platform::fs::owned_by_current_user(&meta) {
            continue;
        }
        let dst = into.join(entry.file_name());
        if meta.file_type().is_file() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".oversized-"))
            {
                // Retained bytes are not delivery candidates. Move collisions
                // to another excluded name, never overwrite either original.
                let _ = move_recovery_marker(&src, into, &dst);
            } else if std::fs::symlink_metadata(&dst).is_err() {
                let _ = std::fs::rename(&src, &dst);
            } else {
                let _ = std::fs::remove_file(&src);
            }
        } else if allow_subdirs
            && meta.file_type().is_dir()
            && matches!(
                entry.file_name().to_str(),
                Some("drained" | "claimed" | "waiting")
            )
        {
            merge_inbox_dir(&src, &dst, false);
            let _ = std::fs::remove_dir(&src);
        }
    }
    let _ = crate::platform::fs::sync_dir(into);
}

fn move_recovery_marker(source: &Path, into: &Path, target: &Path) -> std::io::Result<()> {
    let target = match std::fs::hard_link(source, target) {
        Ok(()) => target.to_path_buf(),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && same_regular_file_no_follow(source, target) =>
        {
            target.to_path_buf()
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let collision = into.join(format!(
                ".oversized-collision-{}.msg",
                crate::relay::store::random_uuid()
            ));
            std::fs::hard_link(source, &collision)?;
            collision
        }
        Err(e) => return Err(e),
    };
    crate::platform::fs::sync_dir(into)?;
    std::fs::remove_file(source)?;
    if let Some(parent) = source.parent() {
        crate::platform::fs::sync_dir(parent)?;
    }
    crate::relay::diagnostics::write(format_args!(
        "[devin] retained legacy recovery bytes moved to {}",
        target.display()
    ));
    Ok(())
}

fn same_regular_file_no_follow(first: &Path, second: &Path) -> bool {
    let open = |path: &Path| -> std::io::Result<same_file::Handle> {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() || !crate::platform::fs::owned_by_current_user(&meta) {
            return Err(std::io::Error::other("Invalid retained recovery file"));
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        let file = crate::platform::fs::no_follow(&mut options).open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || !crate::platform::fs::owned_by_current_user(&meta) {
            return Err(std::io::Error::other("Invalid retained recovery file"));
        }
        same_file::Handle::from_file(file)
    };
    match (open(first), open(second)) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::relay::paths::CorePaths;
    use std::time::Duration;

    fn config(home: &Path) -> Config {
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.to_path_buf(),
            app_data_dir: home.join(crate::relay::app_store::APP_ID),
            env: [
                ("AGENT_RELAY_ENABLE_OPENCLAW", "0"),
                ("AGENT_RELAY_ENABLE_HERMES", "0"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        }
    }

    #[test]
    fn production_plugins_refresh_the_hook_when_codex_discovery_finishes_late() {
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::OnceLock;
        use std::time::Instant;

        let home = tempfile::tempdir().unwrap();
        let mut config = config(home.path());
        // Keep local config loading from probing installed Codex candidates.
        config.env.insert(
            "RELAY_DESKTOP_CODEX".into(),
            home.path()
                .join("absent-codex")
                .to_string_lossy()
                .into_owned(),
        );
        let codex_home = home.path().join(".codex");
        std::fs::create_dir(&codex_home).unwrap();

        let probe = std::env::current_exe().unwrap();
        let hook_command = codex::stop_hook::CodexStopHookSettings::command_for_build(
            &probe,
            &outbound::Build::Production,
            Path::new(""),
        );
        let hooks = json!({"hooks": {"Stop": [{"hooks": [
            {"type": "command", "command": hook_command}
        ]}]}});
        std::fs::write(codex_home.join("hooks.json"), hooks.to_string()).unwrap();
        let cli = home.path().join("late-codex");
        let listed = json!({"id": 2, "result": {"data": [{"hooks": [
            {"eventName": "stop", "command": hook_command, "trustStatus": "trusted"},
            {"eventName": "postToolUse", "command": hook_command, "trustStatus": "trusted"}
        ]}]}});
        std::fs::write(
            &cli,
            format!(
                "#!/bin/sh\nset -eu\nread -r init\nprintf '%s\\n' '{{\"id\":1,\"result\":{{}}}}'\nread -r initialized\nread -r list\nprintf '%s\\n' \"$list\" > \"$CODEX_HOME/hooks-list-request.json\"\n/bin/cat <<'JSON'\n{listed}\nJSON\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();

        let discovery = Arc::new(OnceLock::new());
        let plugins = assemble_plugins(
            &config,
            None,
            None,
            false,
            Default::default(),
            |config, home, env| {
                let mut local = local_config(config, home, env);
                local.codex.startup_executable = Some(discovery.clone());
                local
            },
            // Exercise disk trust through the published CLI only.
            codex::stop_hook::HookRuntime {
                select_cli: |installed| installed.map(Path::to_path_buf),
                refresh_live: |_, _| Ok(()),
            },
        );
        let key = codex::stop_hook::SETTING;
        let hook = plugins
            .settings
            .iter()
            .find(|s| s.get().contains_key(key))
            .unwrap();
        let wait_for = |enabled| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while hook.get()[key] != json!(enabled) {
                assert!(
                    Instant::now() < deadline,
                    "Codex hook did not become {enabled}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for(false);
        let request = codex_home.join("hooks-list-request.json");
        assert!(!request.exists());
        discovery.set(Some(cli)).unwrap();
        wait_for(true);
        let request: serde_json::Value =
            serde_json::from_slice(&std::fs::read(request).unwrap()).unwrap();
        assert_eq!(request["method"], "hooks/list");
        assert_eq!(request["params"]["cwds"], json!([codex_home]));
    }

    #[test]
    fn a_cli_managed_start_leaves_pis_folder_alone_and_the_desktop_installs() {
        let home = tempfile::tempdir().unwrap();
        let agent_dir = home.path().join(".pi/agent");
        std::fs::create_dir_all(&agent_dir).unwrap();

        let managed =
            plugins_with_options(&config(home.path()), None, None, false, Default::default());
        assert!(!agent_dir.join("extensions").exists());
        let pi_extension = managed
            .settings
            .iter()
            .find_map(|s| s.get().get("pi_extension").cloned());
        assert_eq!(pi_extension, Some(serde_json::Value::Bool(false)));

        plugins_with(&config(home.path()), None);
        assert!(agent_dir.join("extensions/agent-relay.js").is_file());
    }

    // A profile build (`build-app.sh --coexist`) shares the person's agent
    // folders with Agent Relay, so it installs only the hooks that carry its
    // own marker (Codex, Claude Code) and leaves Pi's single shared file to
    // Agent Relay.
    #[test]
    fn a_profile_build_leaves_the_shared_single_file_integrations_alone() {
        let home = tempfile::tempdir().unwrap();
        let agent_dir = home.path().join(".pi/agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let mut profile = config(home.path());
        profile.app_data_dir = home.path().join("com.agentrelay.desktop.devaws");
        let plugins = plugins_with(&profile, None);
        assert!(!agent_dir.join("extensions").exists());
        let keys: Vec<String> = plugins
            .settings
            .iter()
            .flat_map(|s| s.get().keys().cloned().collect::<Vec<_>>())
            .collect();
        assert!(!keys.iter().any(|k| k == "pi_extension"), "{keys:?}");
    }

    /// The plugins a packaged profile build starts with install its Codex
    /// join hook for the MCP entry that profile writes, not the stock one.
    #[test]
    fn a_profile_build_installs_its_codex_join_hook_for_its_own_mcp_entry() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let mut profile = config(home.path());
        profile.app_data_dir = home.path().join("com.agentrelay.desktop.alpha");
        profile.paths =
            CorePaths::for_socket(home.path().join("core.com.agentrelay.desktop.alpha.sock"))
                .unwrap();
        let plugins = plugins_with_options(&profile, None, None, false, Default::default());
        let codex = plugins
            .settings
            .iter()
            .find(|s| s.get().contains_key(codex::stop_hook::SETTING))
            .expect("the Codex hook setting");
        // Trusting the hook needs a real Codex; the entry is written first.
        let _ = codex.set(codex::stop_hook::SETTING, &serde_json::Value::Bool(true));
        let hooks: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join(".codex/hooks.json")).unwrap(),
        )
        .unwrap();
        let matchers: Vec<&str> = hooks["hooks"][codex::stop_hook::QUESTION_EVENT]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|group| group["matcher"].as_str())
            .collect();
        assert_eq!(
            matchers,
            ["^(request_user_input(_async)?|mcp__agent[-_]relay[-_]alpha__join_relay)$"],
            "{hooks}"
        );
    }

    #[test]
    fn dev_upgrade_migrates_legacy_inbox_dev_preserving_messages_and_tombstones() {
        let home = tempfile::tempdir().unwrap();
        let client_home = home.path().join("dev-profile");
        let devin_legacy = client_home.join(".local/share/devin/relay/inbox-dev.d");
        let devin_current = client_home.join(".local/share/devin/relay/inbox.d");
        let cursor_legacy = client_home.join(".agentworkforce/desktop/cursor/inbox-dev.d");
        let cursor_current = client_home.join(".agentworkforce/desktop/cursor/inbox.d");

        // 1) Fast path: inbox.d does not exist yet — whole directory moves atomically.
        std::fs::create_dir_all(devin_legacy.join("drained")).unwrap();
        std::fs::write(devin_legacy.join("s1.m1.msg"), "pending devin").unwrap();
        std::fs::write(devin_legacy.join("drained/s1.m0.msg"), "consumed").unwrap();
        migrate_legacy_dev_inbox(&devin_legacy, &devin_current, true);
        assert!(!devin_legacy.exists());
        assert_eq!(
            std::fs::read_to_string(devin_current.join("s1.m1.msg")).unwrap(),
            "pending devin"
        );
        assert!(devin_current.join("drained/s1.m0.msg").is_file());

        // 2) Merge path in isolated profile: inbox.d already exists — merge without clobbering.
        std::fs::create_dir_all(cursor_legacy.join("drained")).unwrap();
        std::fs::create_dir_all(cursor_legacy.join("claimed")).unwrap();
        std::fs::create_dir_all(cursor_current.join("drained")).unwrap();
        std::fs::write(cursor_legacy.join("c1.m1.msg"), "legacy pending").unwrap();
        std::fs::write(cursor_legacy.join("c1.m1.msg.lease"), "").unwrap();
        std::fs::write(cursor_legacy.join("c1.m2.msg"), "older duplicate").unwrap();
        std::fs::write(cursor_current.join("c1.m2.msg"), "newer current").unwrap();
        std::fs::write(cursor_legacy.join("drained/c1.m0.msg"), "").unwrap();
        std::fs::write(cursor_legacy.join("claimed/c1.m3.msg"), "in-flight").unwrap();
        migrate_legacy_dev_inbox(&cursor_legacy, &cursor_current, true);
        assert!(!cursor_legacy.exists());
        assert_eq!(
            std::fs::read_to_string(cursor_current.join("c1.m1.msg")).unwrap(),
            "legacy pending"
        );
        assert!(cursor_current.join("c1.m1.msg.lease").is_file());
        assert_eq!(
            std::fs::read_to_string(cursor_current.join("c1.m2.msg")).unwrap(),
            "newer current"
        );
        assert!(cursor_current.join("drained/c1.m0.msg").is_file());
        assert!(cursor_current.join("claimed/c1.m3.msg").is_file());

        // 3) Shared home (!isolated_profile) with existing Production inbox.d is never merged.
        let shared_legacy = home.path().join("shared/inbox-dev.d");
        let shared_prod = home.path().join("shared/inbox.d");
        std::fs::create_dir_all(&shared_legacy).unwrap();
        std::fs::create_dir_all(&shared_prod).unwrap();
        std::fs::write(shared_legacy.join("s1.dev.msg"), "dev only").unwrap();
        std::fs::write(shared_prod.join("s1.prod.msg"), "prod only").unwrap();
        migrate_legacy_dev_inbox(&shared_legacy, &shared_prod, false);
        assert!(shared_legacy.join("s1.dev.msg").is_file());
        assert!(!shared_prod.join("s1.dev.msg").exists());
    }
    #[test]
    fn isolated_merge_preserves_recovery_markers_without_delivering_or_overwriting() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join("inbox-dev.d");
        let current = home.path().join("inbox.d");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(legacy.join(".oversized-one.msg"), "legacy bytes").unwrap();
        std::fs::write(legacy.join(".oversized-collision.msg"), "old bytes").unwrap();
        std::fs::write(current.join(".oversized-collision.msg"), "current bytes").unwrap();
        migrate_legacy_dev_inbox(&legacy, &current, true);
        assert_eq!(
            std::fs::read_to_string(current.join(".oversized-one.msg")).unwrap(),
            "legacy bytes"
        );
        assert_eq!(
            std::fs::read_to_string(current.join(".oversized-collision.msg")).unwrap(),
            "current bytes"
        );
        let collisions: Vec<_> = std::fs::read_dir(&current)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".oversized-collision-")
            })
            .collect();
        assert_eq!(collisions.len(), 1);
        assert_eq!(
            std::fs::read_to_string(collisions[0].path()).unwrap(),
            "old bytes"
        );
        assert!(!legacy.exists());
        assert!(!current.join("drained").exists());
        assert!(!current.join("claimed").exists());
    }

    #[test]
    fn recovery_destination_symlink_never_masquerades_as_a_completed_move() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join("inbox-dev.d");
        let current = home.path().join("inbox.d");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        let source = legacy.join(".oversized-collision.msg");
        let target = current.join(".oversized-collision.msg");
        std::fs::write(&source, "retained original").unwrap();
        std::os::unix::fs::symlink(&source, &target).unwrap();
        assert!(!same_regular_file_no_follow(&source, &target));
        migrate_legacy_dev_inbox(&legacy, &current, true);
        assert!(std::fs::symlink_metadata(&target).unwrap().is_symlink());
        let retained: Vec<_> = std::fs::read_dir(&current)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".oversized-collision-")
            })
            .collect();
        assert_eq!(retained.len(), 1);
        assert_eq!(
            std::fs::read_to_string(retained[0].path()).unwrap(),
            "retained original"
        );
        assert!(!legacy.exists());
    }
}
