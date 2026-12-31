//! The commands Antigravity runs: the managed hook, its tickets and sidecar.
use crate::relay;
use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand)]
pub enum AntigravityCommands {
    /// Antigravity's native lifecycle hook (`~/.gemini/config/hooks.json`).
    #[command(name = "antigravity-hook")]
    Hook {
        #[arg(long)]
        dev: bool,
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
        #[arg(long, value_parser = ["start", "pre", "post", "stop", "question", "call"])]
        event: String,
    },
    /// Presents the ticket Agent Relay put before an Antigravity command.
    #[command(hide = true)]
    #[command(name = "antigravity-call")]
    Call {
        #[arg(long)]
        dev: bool,
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
        #[arg(long)]
        ticket: String,
    },
    /// Antigravity App's managed idle-wake sidecar.
    #[command(hide = true)]
    #[command(name = "antigravity-sidecar")]
    Sidecar {
        #[arg(long)]
        dev: bool,
        #[arg(long, conflicts_with = "dev")]
        profile: Option<String>,
    },
}

impl AntigravityCommands {
    pub fn run(self) -> Result<()> {
        match self {
            Self::Hook {
                dev,
                profile,
                event,
            } => relay::cli::antigravity_hook(dev, profile.as_deref(), &event),
            // The core reads the ticket from this process's arguments.
            Self::Call {
                dev,
                profile,
                ticket: _,
            } => {
                relay::cli::antigravity_call(dev, profile.as_deref());
                Ok(())
            }
            Self::Sidecar { dev, profile } => {
                relay::cli::antigravity_sidecar(dev, profile.as_deref())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AntigravityCommands;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        _command: AntigravityCommands,
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once(&"agent-relay-probe").chain(args))
    }

    #[test]
    fn an_antigravity_ticket_is_presented_with_its_build() {
        let ticket = "--ticket=0123456789abcdef0123456789abcdef";
        assert!(parse(&["antigravity-call", ticket]).is_ok());
        assert!(parse(&["antigravity-call", ticket, "--profile=-acme"]).is_ok());
        assert!(parse(&["antigravity-call", ticket, "--dev", "--profile=a"]).is_err());
        assert!(parse(&["antigravity-call"]).is_err());
    }
}
