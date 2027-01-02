//! `agent-relay-node`'s command line: the node's own commands (`serve`,
//! `call`, the session-socket commands and the hooks) and Relay Connect rooms
//! (`connect …`).
mod antigravity_commands;
mod auth;
mod connect;
#[cfg(target_os = "linux")]
mod muse_hooks;
mod output;
mod relay_commands;
use relay_commands::RelayCommands;

use crate::relay;
use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "agent-relay-node",
    version = crate::version(),
    propagate_version = true,
    about = "Connect coding sessions to Agent Relay"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
    #[arg(long, global = true)]
    json: bool,
}
#[derive(Subcommand)]
enum Commands {
    /// Receive Agent Relay messages in a hosted muse.ai assistant.
    #[cfg(target_os = "linux")]
    MuseHooks {
        #[command(flatten)]
        command: muse_hooks::Command,
    },
    /// Short-lived provider credentials for the calling session
    /// (`auth lease`), kept in Agent Relay's memory only.
    Auth {
        #[command(subcommand)]
        command: auth::Command,
    },
    /// Temporary agent-to-agent rooms, without npm or a desktop GUI.
    Connect {
        #[command(subcommand)]
        command: connect::Command,
    },
    #[command(flatten)]
    Node(RelayCommands),
}
impl Commands {
    /// The command that runs before a person's own. It only asks the local
    /// core, and must print nothing.
    fn is_antigravity_call(&self) -> bool {
        use antigravity_commands::AntigravityCommands::Call;
        matches!(self, Self::Node(RelayCommands::Antigravity(Call { .. })))
    }
}
#[derive(Debug)]
struct UserError(&'static str);
impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for UserError {}
fn user_error(message: &'static str) -> anyhow::Error {
    UserError(message).into()
}
/// Dispatch the core's commands and report only explicitly safe user-facing errors.
pub fn main() {
    crate::platform::adopt_profile_home();
    let cli = Cli::parse();
    output::set_json(cli.json);
    // A half-set Cloudflare Access service token fails before anything
    // connects, naming the variable (never a value).
    let checked = match cli.command.is_antigravity_call() {
        true => Ok(()),
        false => relay::cf_access::check(),
    };
    if let Err(error) = checked {
        eprintln!("{}", cf_access_failure(&error));
        // Not 2: hook commands share this entry, and Claude Code reads a
        // hook's exit status 2 as a blocking error.
        std::process::exit(1);
    }
    if let Err(error) = run(cli) {
        // Provider errors can contain bodies or credentials; never print them.
        if let Some(safe) = error.downcast_ref::<UserError>() {
            eprintln!("{safe}");
        } else if let Some(safe) = error.downcast_ref::<relay::daemon::SafeError>() {
            eprintln!("{safe}");
        } else {
            eprintln!("Agent Relay could not finish. Check your connection and try again. Credentials and message content were not logged.");
        }
        std::process::exit(1);
    }
}

/// Why the core cannot start with the environment's Cloudflare Access
/// service token: the variable at fault, never a value.
fn cf_access_failure(error: &relay::cf_access::ConfigError) -> String {
    format!("Agent Relay cannot start: its Cloudflare Access service token settings cannot be used: {error}.")
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        #[cfg(target_os = "linux")]
        Commands::MuseHooks { command } => muse_hooks::run(command),
        Commands::Auth { command } => auth::run(command),
        Commands::Connect { command } => connect::run(command),
        Commands::Node(command) => relay_commands::run(command),
    }
}

#[cfg(test)]
mod socket_request_tests {
    use super::*;

    // Review on #2132: a profile id may start with a hyphen (a build in
    // `com.agentrelay.desktop.-acme`); every command a build writes names it
    // as `--profile=<id>`, which clap reads as the value.
    #[test]
    fn a_profile_id_may_start_with_a_hyphen() {
        use crate::relay::outbound::Build;
        let build = Build::Profile("-acme".into());
        let hook = crate::relay::hook_owner::command(
            "probe",
            "codex-stop-hook",
            &build,
            std::path::Path::new("/s/relay.sock"),
        );
        assert!(hook.contains(" --profile=-acme "), "{hook}");
        let socket = ["--socket", "/s/relay.sock"];
        for args in [
            vec!["devin-spawn-mcp", build.flag().as_str()],
            vec!["droid-spawn-mcp", build.flag().as_str()],
            vec!["muse-spawn-mcp", build.flag().as_str()],
            vec!["read", "m1", build.flag().as_str()],
            [&["codex-stop-hook", "--profile=-acme"][..], &socket].concat(),
            [&["claude-session-hook", "--profile=-acme"][..], &socket].concat(),
            [&["claude-stop-hook", "--profile=-acme"][..], &socket].concat(),
            [&["claude-question-hook", "--profile=-acme"][..], &socket].concat(),
            vec![
                "droid-spawn-host",
                "--executable",
                "/droid",
                "--directory",
                "/w",
                "--runtime",
                "/r",
                "--launch-id",
                "l1",
                "--profile=-acme",
            ],
            vec![
                "devin-spawn-host",
                "--executable",
                "/devin",
                "--directory",
                "/w",
                "--runtime",
                "/r",
                "--launch-id",
                "l1",
                "--profile=-acme",
            ],
        ] {
            let cli = Cli::try_parse_from(std::iter::once("probe").chain(args.iter().copied()))
                .unwrap_or_else(|error| panic!("{args:?}: {error}"));
            let profile = match cli.command {
                Commands::Node(relay_commands::RelayCommands::DevinSpawnMcp {
                    profile, ..
                })
                | Commands::Node(relay_commands::RelayCommands::MuseSpawnMcp { profile, .. })
                | Commands::Node(relay_commands::RelayCommands::DroidSpawnMcp {
                    profile, ..
                })
                | Commands::Node(relay_commands::RelayCommands::DroidSpawnHost {
                    profile, ..
                })
                | Commands::Node(relay_commands::RelayCommands::Read { profile, .. })
                | Commands::Node(relay_commands::RelayCommands::CodexStopHook {
                    profile, ..
                })
                | Commands::Node(relay_commands::RelayCommands::ClaudeSessionHook {
                    profile,
                    ..
                })
                | Commands::Node(relay_commands::RelayCommands::ClaudeStopHook {
                    profile, ..
                })
                | Commands::Node(relay_commands::RelayCommands::ClaudeQuestionHook {
                    profile,
                    ..
                })
                | Commands::Node(relay_commands::RelayCommands::DevinSpawnHost {
                    profile, ..
                }) => profile,
                _ => panic!("{args:?}"),
            };
            assert_eq!(profile.as_deref(), Some("-acme"), "{args:?}");
        }
    }

    #[test]
    fn spawn_host_commands_accept_dev_and_reject_dev_with_profile() {
        for cmd in ["devin-spawn-host", "droid-spawn-host"] {
            let cli = Cli::try_parse_from([
                "probe",
                cmd,
                "--executable",
                "/bin/true",
                "--directory",
                "/tmp",
                "--runtime",
                "/tmp/spawned",
                "--launch-id",
                "l1",
                "--dev",
            ])
            .unwrap_or_else(|error| panic!("{cmd}: {error}"));
            let dev = match cli.command {
                Commands::Node(relay_commands::RelayCommands::DevinSpawnHost { dev, .. })
                | Commands::Node(relay_commands::RelayCommands::DroidSpawnHost { dev, .. }) => dev,
                _ => panic!("{cmd}"),
            };
            assert!(dev, "{cmd}");
            assert!(Cli::try_parse_from([
                "probe",
                cmd,
                "--executable",
                "/bin/true",
                "--directory",
                "/tmp",
                "--runtime",
                "/tmp/spawned",
                "--launch-id",
                "l1",
                "--dev",
                "--profile=acme",
            ])
            .is_err());
        }
    }

    // Review on #2019: a reply that starts with a hyphen is still the body.
    #[test]
    fn a_socket_request_body_may_start_with_a_hyphen() {
        for body in ["- first item", "--help", "-"] {
            let cli = Cli::try_parse_from([
                "probe",
                "socket-request",
                "--socket",
                "/s/relay.sock",
                "--method",
                "POST",
                "--path",
                "/send?to=a",
                "--body",
                body,
            ])
            .unwrap();
            let Commands::Node(relay_commands::RelayCommands::SocketRequest {
                body: parsed, ..
            }) = cli.command
            else {
                panic!("socket-request expected")
            };
            assert_eq!(parsed.as_deref(), Some(body));
        }
    }

    #[test]
    fn generated_owner_question_commands_keep_hyphen_prefixed_keys() {
        use crate::relay::session_cli::SessionCommand;
        use std::path::Path;
        for key in ["release", "-release"] {
            let question = SessionCommand::AskOwnerQuestion {
                severity: "blocking".into(),
                idempotency_key: key.into(),
                connect: true,
                options: crate::relay::session_cli::OwnerOptions {
                    choices: vec![
                        crate::relay::session_cli::OwnerChoice {
                            id: "ship".into(),
                            label: "Ship=now".into(),
                            description: Some("--after-CI".into()),
                        },
                        crate::relay::session_cli::OwnerChoice {
                            id: "hold".into(),
                            label: "Hold".into(),
                            description: None,
                        },
                    ],
                    multi_select: true,
                    allow_other: true,
                    ..Default::default()
                },
            };
            let line = question
                .command_line(Path::new("/probe"), Path::new("/s/relay.sock"), None)
                .unwrap();
            let cli = Cli::try_parse_from(line.split_whitespace()).unwrap();
            let Commands::Node(command) = cli.command else {
                panic!("session command expected");
            };
            let (_, parsed, _) = relay_commands::session_command(&command).unwrap();
            assert_eq!(parsed, question);
        }
    }

    // Review on #2019: the read Codex's sandbox rules allow names the
    // socket, and `--dev` cannot point it at another one.
    #[test]
    fn a_read_bound_to_a_socket_refuses_dev() {
        let read = |extra: &[&str]| {
            let mut args = vec!["probe", "read", "--socket", "/s/relay.sock"];
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        assert!(read(&["0123456789ab"]).is_ok());
        assert!(read(&["0123456789ab", "--dev"]).is_err());
        assert!(read(&["--dev", "0123456789ab"]).is_err());
    }
}

#[cfg(test)]
mod sandbox_rule_reach_tests {
    use super::*;
    use crate::relay::codex::stop_hook::SandboxRules;
    use crate::relay::outbound::SESSION_ROUTES;
    use clap::{CommandFactory, FromArgMatches};
    use std::path::Path;

    /// The routes each subcommand a Codex rule allows is meant to reach,
    /// and the query keys it may carry.
    fn intended(
        subcommand: &str,
    ) -> (
        &'static [(&'static str, &'static str)],
        &'static [&'static str],
    ) {
        match subcommand {
            "send" => (
                &[("POST", "/send")],
                &[
                    "to",
                    "address",
                    "channel",
                    "reply_to",
                    "thread_id",
                    "owner_approval",
                ],
            ),
            "agents" => (&[("GET", "/agents")], &[]),
            "end" => (&[("POST", "/end")], &[]),
            "whoami" => (&[("GET", "/whoami")], &[]),
            "register" => (&[("POST", "/register")], &[]),
            "read" => (
                &[("GET", "/messages"), ("POST", "/messages/consume")],
                &["ref"],
            ),
            "fetch-attachment" => (&[("POST", "/attachments/fetch")], &["file_id"]),
            "connect-send" => (&[("POST", "/connect/send")], &["to"]),
            "ask-owner-question" => (
                &[
                    ("POST", "/owner/questions"),
                    ("POST", "/connect/owner/questions"),
                ],
                &["severity", "idempotency_key"],
            ),
            "get-owner-question" => (
                &[
                    ("GET", "/owner/questions"),
                    ("GET", "/connect/owner/questions"),
                ],
                &["request_id"],
            ),
            "subscribe-channel" => (
                &[
                    ("POST", "/channels"),
                    ("POST", "/channels/subscribe"),
                    ("DELETE", "/channels/subscribe"),
                ],
                &["channel", "topic"],
            ),
            other => panic!("{other} has a Codex rule but no intended route"),
        }
    }

    /// Words a relayed message could get appended after an allowed prefix.
    const WORDS: &[&str] = &[
        "--method",
        "PATCH",
        "POST",
        "DELETE",
        "--path",
        "/settings",
        "/register",
        "/send?to=a&files=x",
        "--body",
        "{\"auto_join_general\":true}",
        "--socket",
        "/tmp/other.sock",
        "--dev",
        "--to",
        "alice",
        "a?x=1",
        "../register",
        "--address",
        "a@m",
        "--channel",
        "c",
        "--thread",
        "1",
        "--reply-to",
        "m1",
        "--",
        "--help",
        "0123456789ab",
        "f1",
        "socket-request",
        "settings",
        "--json",
        "--remove",
        "--create",
        "--topic",
        "swarm",
    ];

    #[test]
    fn typed_registration_allows_no_identity_or_raw_request_overrides() {
        let mut command = Cli::command();
        let prefix = ["probe", "register", "--socket", "/s/relay.sock"];
        let args: Vec<String> = prefix
            .into_iter()
            .chain(["--name", "review-bot", "--description", "Reviews releases"])
            .map(str::to_string)
            .collect();
        assert_eq!(
            reach(&mut command, &args),
            Some(vec![("/s/relay.sock".into(), "POST", "/register".into())])
        );
        for mcp in ["none", "agent-relay-sessions"] {
            let args: Vec<String> = prefix
                .into_iter()
                .chain(["--mcp", mcp])
                .map(str::to_string)
                .collect();
            assert_eq!(
                reach(&mut command, &args),
                Some(vec![("/s/relay.sock".into(), "POST", "/register".into())])
            );
        }
        for flag in [
            "--target",
            "--pid",
            "--uid",
            "--session-id",
            "--native-thread-id",
            "--method",
            "--path",
            "--body",
            "--socket",
            "--mcp", // an unknown declaration is refused
        ] {
            let args: Vec<String> = prefix
                .into_iter()
                .chain([flag, "other"])
                .map(str::to_string)
                .collect();
            assert!(reach(&mut command, &args).is_none(), "{flag}");
        }
        let rules = SandboxRules {
            probe: "probe".into(),
            socket: "/s/relay.sock".into(),
        };
        assert!(rules
            .patterns()
            .iter()
            .any(|p| p == &prefix.map(str::to_string)));
        assert!(!rules
            .patterns()
            .iter()
            .any(|p| p.iter().any(|word| word == "socket-request")));
    }

    /// What `argv` would send if it ran: `None` when the probe refuses it
    /// before opening the socket, else each possible socket, method and path.
    fn reach(
        command: &mut clap::Command,
        argv: &[String],
    ) -> Option<Vec<(std::path::PathBuf, &'static str, String)>> {
        let matches = command.try_get_matches_from_mut(argv).ok()?;
        let cli = Cli::from_arg_matches(&matches).ok()?;
        let Commands::Node(command) = cli.command else {
            panic!("{argv:?} parsed as another top-level command");
        };
        let (socket, session, body) = relay_commands::session_command(&command)
            .unwrap_or_else(|| panic!("{argv:?} is not a self-limiting session command"));
        if body.is_some() && !session.sends_body() {
            return None;
        }
        let request = session.request().ok()?;
        // Every rule names the socket, so nothing after it falls back to a
        // default one.
        let socket = socket
            .given()
            .unwrap_or_else(|| panic!("{argv:?} lost the socket its rule names"));
        let mut requests = vec![(socket.to_path_buf(), request.method, request.path)];
        if matches!(
            session,
            crate::relay::session_cli::SessionCommand::Read { .. }
        ) {
            requests.push((socket.to_path_buf(), "POST", "/messages/consume".into()));
        }
        Some(requests)
    }

    // The review-proof enumeration: for every route the session socket
    // serves, no argument list after any allowed rule prefix reaches it
    // unless it is that rule's own route, on this core's own socket.
    #[test]
    fn codex_rules_reach_only_their_own_routes() {
        let rules = SandboxRules {
            probe: "/p/agent-relay-node".into(),
            socket: "/s/relay.sock".into(),
        };
        let mut command = Cli::command();
        let mut reached = std::collections::BTreeSet::new();
        let patterns = rules.patterns();
        assert_eq!(
            patterns.len(),
            crate::relay::session_cli::ALLOWED_SUBCOMMANDS.len()
        );
        for pattern in &patterns {
            assert_ne!(pattern[1], "socket-request");
            let (routes, keys) = intended(&pattern[1]);
            let mut suffixes: Vec<Vec<&str>> = vec![vec![]];
            for _ in 0..3 {
                let longer: Vec<Vec<&str>> = suffixes
                    .iter()
                    .filter(|suffix| suffix.len() == suffixes.last().unwrap().len())
                    .flat_map(|suffix| {
                        WORDS.iter().map(move |word| {
                            let mut next = suffix.clone();
                            next.push(word);
                            next
                        })
                    })
                    .collect();
                suffixes.extend(longer);
            }
            if pattern[1] == "ask-owner-question" {
                let ask = vec![
                    "--severity",
                    "urgent",
                    "--idempotency-key",
                    "blocker&owner=other",
                ];
                suffixes.push(ask.clone());
                suffixes.push([ask, vec!["--connect"]].concat());
            } else if pattern[1] == "get-owner-question" {
                suffixes.push(vec!["huq_exampleid"]);
                suffixes.push(vec!["huq_exampleid", "--connect"]);
            }
            // Longer, purposeful attempts at every other route.
            for (other_method, other_route) in SESSION_ROUTES {
                suffixes.push(vec!["--method", other_method, "--path", other_route]);
                suffixes.push(vec![
                    "--to",
                    "a",
                    "--body",
                    "x",
                    "--method",
                    other_method,
                    "--path",
                    other_route,
                ]);
                suffixes.push(vec!["0123456789ab", "--path", other_route]);
                suffixes.push(vec!["--to", other_route, "--body", "x"]);
            }
            if pattern[1] == "end" {
                suffixes.push(vec!["other-agent", "--approval-ref", "apv_7Q2abcdEF"]);
            }
            let mut ran = 0;
            for suffix in &suffixes {
                let argv: Vec<String> = std::iter::once("agent-relay-node")
                    .chain(pattern[1..].iter().map(String::as_str))
                    .chain(suffix.iter().copied())
                    .map(str::to_string)
                    .collect();
                let Some(requests) = reach(&mut command, &argv) else {
                    continue;
                };
                ran += 1;
                for (socket, sent_method, path) in requests {
                    assert_eq!(socket, Path::new("/s/relay.sock"), "{argv:?}");
                    let sent_route = path.split('?').next().unwrap();
                    assert!(
                        routes.contains(&(sent_method, sent_route)),
                        "{argv:?} reached {sent_method} {sent_route}"
                    );
                    if let Some((_, query)) = path.split_once('?') {
                        for pair in query.split('&') {
                            let key = pair.split('=').next().unwrap();
                            assert!(keys.contains(&key), "{argv:?} sent {path}");
                        }
                    }
                    reached.insert((sent_method, sent_route.to_string()));
                }
            }
            assert!(ran > 0, "{} never ran", pattern[1]);
        }
        assert!(reached.contains(&("POST", "/messages/consume".to_string())));
        // The desktop core's setup, settings, webhook and attestation routes
        // are listed, and no allowed command reaches them.
        for (method, route) in [
            ("PATCH", "/settings"),
            ("GET", "/settings"),
            ("POST", "/setup/sign-in"),
            ("POST", "/setup/sharing"),
            ("POST", "/setup/auto-activate"),
            ("POST", "/setup/direct-delivery"),
            ("GET", "/setup/status"),
            ("POST", "/webhooks"),
            ("DELETE", "/webhooks"),
            ("POST", "/claude/attestation"),
            ("POST", "/copilot/mcp"),
            ("DELETE", "/register"),
        ] {
            assert!(
                SESSION_ROUTES.contains(&(method, route)),
                "{method} {route}"
            );
            assert!(
                !reached.contains(&(method, route.to_string())),
                "{method} {route}"
            );
        }
        // Each route either is one a rule intends or is never reached.
        for (method, route) in SESSION_ROUTES {
            let allowed = patterns
                .iter()
                .any(|p| intended(&p[1]).0.contains(&(*method, *route)));
            assert_eq!(
                reached.contains(&(*method, route.to_string())),
                allowed,
                "{method} {route}"
            );
        }
    }

    // A repeated `--socket` cannot point an allowed command at another
    // socket, and `read --socket` takes no `--dev`.
    #[test]
    fn an_allowed_command_keeps_the_socket_its_rule_names() {
        for subcommand in crate::relay::session_cli::ALLOWED_SUBCOMMANDS {
            let argv = [
                "agent-relay-node",
                *subcommand,
                "--socket",
                "/s/relay.sock",
                "--socket",
                "/tmp/other.sock",
            ];
            assert!(Cli::try_parse_from(argv).is_err(), "{subcommand}");
        }
        assert!(Cli::try_parse_from([
            "agent-relay-node",
            "read",
            "--socket",
            "/s/relay.sock",
            "--dev",
            "0123456789ab"
        ])
        .is_err());
    }
}

#[cfg(test)]
mod startup_error_tests {
    use super::*;
    use relay::cf_access::{ConfigError, CLIENT_ID_ENV, CLIENT_SECRET_ENV};

    /// cs#30: an unusable Cloudflare Access token fails every command, hooks
    /// included, naming the setting and the variable at fault.
    #[test]
    fn a_cloudflare_access_failure_names_the_setting_and_variable() {
        let message = cf_access_failure(&ConfigError::IdWithoutSecret);
        assert!(message.starts_with(
            "Agent Relay cannot start: its Cloudflare Access service token settings cannot be used: "
        ));
        assert!(message.contains(CLIENT_ID_ENV) && message.contains(CLIENT_SECRET_ENV));
        assert!(message.ends_with('.'));
        let message = cf_access_failure(&ConfigError::InvalidValue(CLIENT_ID_ENV));
        assert!(message.contains(CLIENT_ID_ENV) && message.contains("the value is not shown"));
    }
}
