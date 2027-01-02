//! Which kinds of session question escalation reaches: one row per
//! `SessionKind`, the only place that says so. `settings.get` serves the
//! table as `question_escalation_coverage` (a state the apps switch on and
//! a reason they may show) and writes `question_escalation_status` from it.
//!
//! A kind is `covered` only where a question's path is tested against the
//! harness's own wire shape. Every path fails open: a question that cannot
//! be taken over is asked in the session as it would be with escalation
//! off.

use crate::relay::contract::agents::{QuestionCoverage, QuestionCoverageState};
use crate::relay::store::SessionKind;
use serde_json::{Map, Value};

use QuestionCoverageState::{Covered, NotApplicable, NotCovered, Partial};

/// A terminal OpenCode's plugin and the Pi and omp extensions reach the core
/// over its Unix socket, which Windows does not have.
const TERMINAL_EXTENSION: QuestionCoverageState = if cfg!(windows) { NotCovered } else { Covered };

/// Every kind of session, in the order the table lists them.
pub const KINDS: [SessionKind; 19] = [
    SessionKind::ClaudeTerminal,
    SessionKind::ClaudeCloud,
    SessionKind::Codex,
    SessionKind::CursorCli,
    SessionKind::Copilot,
    SessionKind::OpenCode,
    SessionKind::OpenCodeOpen,
    SessionKind::Grok,
    SessionKind::GrokOpen,
    SessionKind::Devin,
    SessionKind::Droid,
    SessionKind::Pi,
    SessionKind::Omp,
    SessionKind::MuseOpen,
    SessionKind::OpenClaw,
    SessionKind::Hermes,
    SessionKind::Antigravity,
    SessionKind::Aside,
    SessionKind::T3,
];

/// One kind's row: its name as people know it, its state and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub label: &'static str,
    pub state: QuestionCoverageState,
    pub reason: &'static str,
}

/// The row for `kind`. A new kind does not compile until it has one.
pub fn row(kind: SessionKind) -> Row {
    let row = |label, state, reason| Row {
        label,
        state,
        reason,
    };
    match kind {
        SessionKind::External => row("External", NotApplicable, "Status reports have no question route."),
        SessionKind::ClaudeTerminal => row(
            "Claude Code",
            Covered,
            "AskUserQuestion, in sessions you start and sessions Agent Relay starts, through \
Agent Relay's Claude Code hook (claude_session_hook).",
        ),
        SessionKind::ClaudeCloud => row(
            "Claude Code in the cloud",
            NotCovered,
            "Claude app and claude.ai/code sessions run in the cloud, where Agent Relay's Claude \
Code hook does not run.",
        ),
        SessionKind::Codex => row(
            "Codex",
            Partial,
            "Questions Codex 0.135 or later asks with request_user_input (Plan mode), in a \
terminal Codex and in sessions Agent Relay starts, through Agent Relay's Codex hook \
(codex_stop_hook); its payload and refusal checked live in Codex 0.170 and 0.179, and \
0.180's request_user_input_async in an app-server thread. An older Codex asks in its dialog. Not verified yet in the Codex app.",
        ),
        SessionKind::CursorCli => row(
            "Cursor CLI",
            NotCovered,
            "Cursor's AskQuestion is asked through Cursor's servers, not as a tool its hooks see, \
so no Cursor hook can take it over.",
        ),
        SessionKind::Copilot => row(
            "Copilot",
            Partial,
            "ask_user, in both its question and form shapes, through Agent Relay's Copilot hooks \
(VS Code and the GitHub Copilot app on macOS and Windows). Its hook payload and refusal are \
checked live in the Copilot CLI 1.0.112, whose sessions Agent Relay does not yet take; not yet \
proven end to end in VS Code or the Copilot app.",
        ),
        SessionKind::Antigravity => row(
            "Antigravity",
            Partial,
            "ask_question, through Agent Relay's Antigravity hooks (antigravity_direct_delivery), \
in the agy CLI. Its hook contract and arguments are read from agy 1.6.1 itself; not yet proven \
in a live session, and the desktop app may not run tool hooks.",
        ),
        SessionKind::Aside => row(
            "Aside",
            NotCovered,
            "Aside asks its questions in its own browser window, and runs no hook Agent Relay \
could take them over with.",
        ),
        SessionKind::OpenCode => row(
            "OpenCode",
            Covered,
            "OpenCode's question tool, on a server Agent Relay runs: read from the server, sent \
to the inbox, and the inbox's answer is the tool's result. An agent Agent Relay spawned waits \
for it, and gets no answer and goes on when it cannot be sent, is turned off or expires; in a \
person's session the question also stays in OpenCode's dialog and the first answer wins.",
        ),
        SessionKind::OpenCodeOpen => row(
            "OpenCode",
            TERMINAL_EXTENSION,
            "OpenCode's question tool, in an OpenCode run in a terminal, through Agent Relay's \
OpenCode plugin (opencode_plugin), before OpenCode shows its dialog. Not on Windows.",
        ),
        SessionKind::Grok | SessionKind::GrokOpen => row(
            "Grok",
            Partial,
            "ask_user_question, through Agent Relay's Claude Code hook, which Grok runs from \
~/.claude/settings.json for its own tool: proven live with Grok 1.0.116 in its terminal and over \
ACP (grok agent stdio, as Agent Relay runs it), where Grok honours the hook's refusal and \
keeps working. The route is tested with those payloads. The answer goes back as a new prompt \
through Agent Relay's usual delivery to Grok, not yet proven for an answer in a live session.",
        ),
        SessionKind::Devin => row(
            "Devin",
            Partial,
            "ask_user_question, through Agent Relay's Devin question hook, which goes in wherever \
Devin has run: in sessions Agent Relay starts, and in others while its Devin hooks \
(devin_direct_delivery) are on. Its argument names are read from the Devin CLI itself; not yet \
proven in a live session.",
        ),
        SessionKind::Droid => row(
            "Droid",
            NotCovered,
            "Not yet: Agent Relay starts no Droid sessions until inherited MCP server startup can \
be isolated, and does not take over terminal Droid sessions, so Droid asks with its own AskUser \
as usual.",
        ),
        SessionKind::Pi => row(
            "Pi",
            TERMINAL_EXTENSION,
            "Pi has no ask tool of its own: through Agent Relay's Pi extension (pi_extension), \
the ask_user_question of @juicesharp/rpiv-ask-user-question, the ask_user of pi-ask-user and \
the question tool of Pi's own example, or the extension's own ask_user_question where none is \
loaded. Not on Windows.",
        ),
        SessionKind::Omp => row(
            "Oh My Pi",
            TERMINAL_EXTENSION,
            "omp's ask tool, and the Pi question tools above when omp loads them, through Agent \
Relay's Oh My Pi extension (pi_extension). Not on Windows.",
        ),
        SessionKind::MuseOpen => row(
            "Muse",
            NotApplicable,
            "Muse has no tool that asks its person a question.",
        ),
        SessionKind::OpenClaw => row(
            "OpenClaw",
            NotApplicable,
            "Agent Relay reaches OpenClaw through sessions of each sender's own, with no dialog \
for the person, and OpenClaw sends no question Agent Relay can see.",
        ),
        SessionKind::Hermes => row(
            "Hermes",
            NotApplicable,
            "Agent Relay reaches Hermes through sessions of each sender's own, with no dialog \
for the person, and Hermes's runs have no waiting-for-input state.",
        ),
        SessionKind::T3 => row(
            "T3 Code",
            NotCovered,
            "A T3 Code thread asks in T3 Code. Agent Relay does not answer T3 Code's pending \
requests yet, and T3 Code's MCP server cannot approve permission requests.",
        ),
    }
}

/// `question_escalation_coverage`: each kind's state and reason, by kind.
pub fn value() -> Value {
    let map: Map<String, Value> = KINDS
        .iter()
        .map(|kind| {
            let row = row(*kind);
            let entry = QuestionCoverage {
                state: row.state,
                reason: row.reason.to_string(),
            };
            (
                kind.as_str().to_string(),
                serde_json::to_value(entry).unwrap_or(Value::Null),
            )
        })
        .collect();
    Value::Object(map)
}

/// The labels of the kinds in `state`, once each, in table order.
fn labels(state: QuestionCoverageState) -> Vec<&'static str> {
    let mut labels = Vec::new();
    for kind in KINDS {
        let row = row(kind);
        if row.state == state && !labels.contains(&row.label) {
            labels.push(row.label);
        }
    }
    labels
}

/// `question_escalation_status`: the table in one sentence per state.
pub fn status_text() -> String {
    let mut parts = Vec::new();
    for (state, lead) in [
        (Covered, "Available for"),
        (Partial, "Partly available for"),
        (NotCovered, "Unavailable for"),
        (NotApplicable, "Not applicable to"),
    ] {
        let labels = labels(state);
        if !labels.is_empty() {
            parts.push(format!("{lead} {}.", labels.join(", ")));
        }
    }
    parts.push(
        "Where it is unavailable, a question is asked in the session as usual; \
question_escalation_coverage says why for each kind of session."
            .into(),
    );
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Its place in `KINDS`: a new kind does not compile until it is
    /// placed, and the test below then fails until `KINDS` lists it.
    fn place(kind: SessionKind) -> usize {
        match kind {
            SessionKind::External => unreachable!("presentation-only rows cannot register"),
            SessionKind::ClaudeTerminal => 0,
            SessionKind::ClaudeCloud => 1,
            SessionKind::Codex => 2,
            SessionKind::CursorCli => 3,
            SessionKind::Copilot => 4,
            SessionKind::OpenCode => 5,
            SessionKind::OpenCodeOpen => 6,
            SessionKind::Grok => 7,
            SessionKind::GrokOpen => 8,
            SessionKind::Devin => 9,
            SessionKind::Droid => 10,
            SessionKind::Pi => 11,
            SessionKind::Omp => 12,
            SessionKind::MuseOpen => 13,
            SessionKind::OpenClaw => 14,
            SessionKind::Hermes => 15,
            SessionKind::Antigravity => 16,
            SessionKind::Aside => 17,
            SessionKind::T3 => 18,
        }
    }

    #[test]
    fn every_kind_has_one_row() {
        for (i, kind) in KINDS.iter().enumerate() {
            assert_eq!(place(*kind), i, "{kind:?}");
            let row = row(*kind);
            assert!(!row.label.is_empty() && !row.reason.is_empty());
            // Text a person reads: no stray continuation or line break.
            for text in [row.label, row.reason] {
                assert!(
                    !text.contains('\\') && !text.contains('\n') && !text.contains("  "),
                    "{kind:?}: {text}"
                );
            }
        }
        let value = value();
        let map = value.as_object().unwrap();
        assert_eq!(map.len(), KINDS.len());
        for kind in KINDS {
            let entry = &map[kind.as_str()];
            assert!(entry["state"].is_string(), "{entry}");
            assert!(entry["reason"].is_string(), "{entry}");
        }
    }

    /// The states the apps switch on are stable codes.
    #[test]
    fn states_are_stable_codes() {
        let value = value();
        let state = |kind: SessionKind| value[kind.as_str()]["state"].clone();
        assert_eq!(state(SessionKind::ClaudeTerminal), "covered");
        for kind in [
            SessionKind::OpenCode,
            SessionKind::OpenCodeOpen,
            SessionKind::Pi,
            SessionKind::Omp,
        ] {
            assert_eq!(state(kind), "covered", "{kind:?}");
        }
        assert_eq!(state(SessionKind::Codex), "partial");
        assert_eq!(state(SessionKind::ClaudeCloud), "not_covered");
        for kind in [
            SessionKind::MuseOpen,
            SessionKind::OpenClaw,
            SessionKind::Hermes,
        ] {
            assert_eq!(state(kind), "not_applicable", "{kind:?}");
        }
        for code in value.as_object().unwrap().values() {
            assert!(
                ["covered", "partial", "not_covered", "not_applicable"]
                    .contains(&code["state"].as_str().unwrap()),
                "{code}"
            );
        }
    }

    #[test]
    fn the_status_text_is_written_from_the_table() {
        let text = status_text();
        assert!(
            text.starts_with("Available for Claude Code, OpenCode, Pi, Oh My Pi."),
            "{text}"
        );
        assert!(
            text.contains("Partly available for Codex, Copilot, Grok, Devin, Antigravity."),
            "{text}"
        );
        assert!(
            text.contains("Unavailable for Claude Code in the cloud,"),
            "{text}"
        );
        assert!(
            text.contains("Not applicable to Muse, OpenClaw, Hermes."),
            "{text}"
        );
        // A label shared by two kinds is named once.
        assert_eq!(text.matches("Grok").count(), 1, "{text}");
        assert!(
            text.ends_with("says why for each kind of session."),
            "{text}"
        );
    }
}
