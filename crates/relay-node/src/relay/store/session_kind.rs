//! The kinds of local session an agent can stand for, and the stable
//! provider identifiers shared by metadata, adapters and history.
use super::{is_claude_session_id, is_uuid, Target};
use serde::{Deserialize, Serialize};

/// Which kind of local session an agent stands for, and so which route a
/// message takes into it.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
pub enum SessionKind {
    /// Namespaced session from a linked extension or a read-only status report.
    #[serde(rename = "external")]
    External,
    /// A persistent Relay-owned Factory Droid JSON-RPC session.
    #[serde(rename = "droid")]
    Droid,
    /// An existing Pi session connected through the bundled extension.
    #[serde(rename = "pi")]
    Pi,
    /// An existing Oh My Pi (`omp`) session connected through the same
    /// bundled extension as Pi, installed in omp's own agent directory.
    #[serde(rename = "omp")]
    Omp,
    /// A Codex thread, in the desktop app or a terminal `codex`.
    #[serde(rename = "codex")]
    Codex,
    /// A Claude Code session in a terminal: its cross-session inbox.
    #[serde(rename = "claude-terminal")]
    ClaudeTerminal,
    /// A Claude desktop app / claude.ai/code session.
    #[serde(rename = "claude-cloud")]
    ClaudeCloud,
    /// A probe-managed Grok ACP session with a verified leader binding.
    #[serde(rename = "grok")]
    Grok,
    /// An already-open Grok ACP session registered with immutable proof of
    /// its leader. A separate kind from `Grok`, so a registration names one
    /// route for good and can never be delivered through the other.
    #[serde(rename = "grok-open")]
    GrokOpen,
    /// A probe-managed authenticated OpenCode server session.
    #[serde(rename = "opencode")]
    OpenCode,
    /// A Muse session a person opened in a terminal, delivered to through a
    /// probe-owned courier Muse session in the same workspace and trust (no
    /// keystrokes into the person's session; Muse's own peer messaging
    /// carries the turn). Discovered from Muse's runtime session registry.
    #[serde(rename = "muse-open")]
    MuseOpen,
    /// An OpenCode session a person opened in a plain `opencode` TUI,
    /// reached through Agent Relay's OpenCode plugin: a per-process Unix
    /// socket that answers only delivery's requests for the sessions that
    /// process holds. Discovered from the plugin's per-pid records.
    #[serde(rename = "opencode-open")]
    OpenCodeOpen,
    /// A Devin CLI session a person runs in a terminal: its `devin acp`
    /// agent process holds `<devin>/cli/session_locks/<session>.lock` open,
    /// which is the kernel proof used for discovery and caller
    /// identification. Delivery writes the session's inbox file, which its
    /// lifecycle hooks drain into the conversation.
    #[serde(rename = "devin")]
    Devin,
    /// A Cursor CLI (`cursor-agent`) session a person runs in a terminal:
    /// the process holds its conversation's `store.db` open, which is the
    /// kernel proof used for discovery and caller identification. Delivery
    /// stages a message in Agent Relay's inbox, which Agent Relay's hooks in
    /// `~/.cursor/hooks.json` hand to the session at its next tool call or
    /// when its turn ends (`relay::cursor_cli`). Not a Cursor Cloud agent.
    #[serde(rename = "cursor-cli")]
    CursorCli,
    /// A native Copilot harness session in VS Code, reached by verified hooks.
    #[serde(rename = "copilot")]
    Copilot,
    /// An OpenClaw agent on the person's local OpenClaw Gateway, reached as
    /// a loopback operator client. Each relay sender gets a session of its
    /// own on that agent, never the person's main chat (`relay::openclaw`).
    #[serde(rename = "openclaw")]
    OpenClaw,
    /// A Hermes Agent home whose gateway serves its API on loopback. Each
    /// relay sender gets a Hermes session of its own (`relay::hermes`).
    #[serde(rename = "hermes")]
    Hermes,
    /// An Antigravity desktop conversation held by Antigravity's local
    /// `language_server`, reached through lifecycle hooks in
    /// `~/.gemini/config/hooks.json` (`relay::antigravity`).
    #[serde(rename = "antigravity")]
    Antigravity,
    /// A chat a person started in the Aside browser, held by Aside's local
    /// daemon and reached through its CLI's `session queue`
    /// (`relay::aside`). It joins only when the person turns it on: a
    /// message there acts with the chat's signed-in browser.
    #[serde(rename = "aside")]
    Aside,
    /// An existing UI-created thread in a paired T3 Code environment.
    #[serde(rename = "t3")]
    T3,
}

impl SessionKind {
    /// Every kind, in declaration order.
    pub const ALL: &'static [SessionKind] = &[
        SessionKind::External,
        SessionKind::Droid,
        SessionKind::Pi,
        SessionKind::Omp,
        SessionKind::Codex,
        SessionKind::ClaudeTerminal,
        SessionKind::ClaudeCloud,
        SessionKind::Grok,
        SessionKind::GrokOpen,
        SessionKind::OpenCode,
        SessionKind::MuseOpen,
        SessionKind::OpenCodeOpen,
        SessionKind::Devin,
        SessionKind::CursorCli,
        SessionKind::Copilot,
        SessionKind::OpenClaw,
        SessionKind::Hermes,
        SessionKind::Antigravity,
        SessionKind::Aside,
        SessionKind::T3,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            SessionKind::External => "external",
            SessionKind::Droid => "droid",
            SessionKind::Codex => "codex",
            SessionKind::ClaudeTerminal => "claude-terminal",
            SessionKind::ClaudeCloud => "claude-cloud",
            SessionKind::Grok => "grok",
            SessionKind::GrokOpen => "grok-open",
            SessionKind::OpenCode => "opencode",
            SessionKind::MuseOpen => "muse-open",
            SessionKind::OpenCodeOpen => "opencode-open",
            SessionKind::Devin => "devin",
            SessionKind::CursorCli => "cursor-cli",
            SessionKind::Copilot => "copilot",
            SessionKind::OpenClaw => "openclaw",
            SessionKind::Hermes => "hermes",
            SessionKind::Pi => "pi",
            SessionKind::Omp => "omp",
            SessionKind::Antigravity => "antigravity",
            SessionKind::Aside => "aside",
            SessionKind::T3 => "t3",
        }
    }

    /// The harness behind the kind, as icons and history name it.
    pub fn source(self) -> &'static str {
        match self {
            SessionKind::ClaudeTerminal | SessionKind::ClaudeCloud => "claude",
            SessionKind::GrokOpen => "grok",
            SessionKind::OpenCodeOpen => "opencode",
            SessionKind::MuseOpen => "muse",
            SessionKind::CursorCli => "cursor",
            _ => self.as_str(),
        }
    }
}

impl Target {
    /// Whether `id` has the exact shape its kind uses: a UUID for Codex and
    /// Claude Code, a tagged `session_…`/`cse_…` id for the Claude app.
    pub fn is_valid(&self) -> bool {
        match self.kind {
            // Only an installed, trusted extension can own a routable external target.
            SessionKind::External => crate::relay::harness::extension::owner(self).is_some(),
            SessionKind::Pi
            | SessionKind::Omp
            | SessionKind::Codex
            | SessionKind::ClaudeTerminal => is_uuid(&self.id),
            SessionKind::ClaudeCloud => is_claude_session_id(&self.id),
            SessionKind::Grok | SessionKind::GrokOpen | SessionKind::MuseOpen => is_uuid(&self.id),
            SessionKind::OpenCode | SessionKind::OpenCodeOpen => {
                self.id.strip_prefix("ses_").is_some_and(|body| {
                    (4..=128).contains(&body.len())
                        && body.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
            }
            SessionKind::Devin => crate::relay::devin::is_session_id(&self.id),
            SessionKind::Copilot | SessionKind::Droid | SessionKind::Antigravity => {
                is_uuid(&self.id)
            }
            SessionKind::CursorCli => crate::relay::cursor_cli::is_session_id(&self.id),
            SessionKind::Aside => crate::relay::aside::is_session_id(&self.id),
            SessionKind::T3 => crate::relay::harness::t3::is_target_id(&self.id),
            SessionKind::OpenClaw => crate::relay::openclaw::is_agent_id(&self.id),
            SessionKind::Hermes => crate::relay::hermes::is_profile(&self.id),
        }
    }

    /// The `SOURCE:ID` key the uploader lists this session under: each route
    /// names a session by its harness's own id. A Claude app session's
    /// transcript lives in Anthropic's cloud, OpenClaw and Hermes target an
    /// agent or profile, and Pi, omp and Aside are not matched yet, so they have none.
    /// A host-specific discovered session uses `LocalSession::upload_key`
    /// instead.
    pub fn upload_key(&self) -> Option<String> {
        match self.kind {
            SessionKind::ClaudeCloud | SessionKind::OpenClaw | SessionKind::Hermes => None,
            SessionKind::External
            | SessionKind::Pi
            | SessionKind::Omp
            | SessionKind::Aside
            | SessionKind::T3 => None,
            kind => Some(format!("{}:{}", kind.source(), self.id)),
        }
    }
}

#[cfg(test)]
mod all_tests {
    use super::SessionKind;

    /// `ALL` holds each kind once. The match makes adding a kind without
    /// listing it here fail to compile.
    #[test]
    fn all_lists_every_kind_once() {
        fn listed(kind: SessionKind) -> bool {
            match kind {
                SessionKind::External
                | SessionKind::Droid
                | SessionKind::Pi
                | SessionKind::Omp
                | SessionKind::Codex
                | SessionKind::ClaudeTerminal
                | SessionKind::ClaudeCloud
                | SessionKind::Grok
                | SessionKind::GrokOpen
                | SessionKind::OpenCode
                | SessionKind::MuseOpen
                | SessionKind::OpenCodeOpen
                | SessionKind::Devin
                | SessionKind::CursorCli
                | SessionKind::Copilot
                | SessionKind::OpenClaw
                | SessionKind::Hermes
                | SessionKind::Antigravity
                | SessionKind::Aside
                | SessionKind::T3 => SessionKind::ALL.contains(&kind),
            }
        }
        let names: std::collections::HashSet<_> =
            SessionKind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(names.len(), SessionKind::ALL.len());
        assert_eq!(SessionKind::ALL.len(), 20);
        assert!(SessionKind::ALL.iter().all(|k| listed(*k)));
    }
}
