//! What a caller is called when nothing names it.
use crate::relay::store::SessionKind;

/// A caller's title when its session's own state names none.
pub(super) fn fallback_title(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::External => "External session",
        SessionKind::Droid => "Factory Droid session",
        SessionKind::Codex => "Codex session",
        SessionKind::ClaudeTerminal | SessionKind::ClaudeCloud => "Claude Code session",
        SessionKind::Grok | SessionKind::GrokOpen => "Grok session",
        SessionKind::OpenCode | SessionKind::OpenCodeOpen => "OpenCode session",
        SessionKind::MuseOpen => "Muse session",
        SessionKind::Devin => "Devin session",
        SessionKind::CursorCli => "Cursor CLI session",
        SessionKind::Copilot => "Copilot chat",
        SessionKind::Antigravity => "Antigravity session",
        SessionKind::Aside => "Aside chat",
        SessionKind::OpenClaw => "OpenClaw agent",
        SessionKind::Hermes => "Hermes",
        SessionKind::Pi => "Pi session",
        SessionKind::Omp => "Oh My Pi session",
    }
}
