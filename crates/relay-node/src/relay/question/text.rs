//! What an escalated question says, and how a reply to it is read: the
//! question's direct message, the `answer <ref> ...` grammar, and the
//! answer it gives the session.

use serde_json::Value;

mod parse;
mod reply;

pub use parse::{
    antigravity_questions, claude_questions, codex_questions, codex_tool_questions, copilot_args,
    copilot_form_questions, copilot_questions, hook_questions, opencode_questions, pi_questions,
};
pub use reply::{
    answer_line, clean, expired_line, is_reference, numbered, parse_answer,
    parse_structured_answer, render, repository, resolve, resolve_structured, structured,
    with_typed,
};

/// One option of a question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub label: String,
    pub description: String,
}

/// One question, as Claude's `AskUserQuestion` or Codex's
/// `item/tool/requestUserInput` asks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// Codex's question id; Claude's questions have none.
    pub id: String,
    pub header: String,
    pub text: String,
    pub options: Vec<Choice>,
    /// Several options may be chosen.
    pub multi: bool,
    /// An answer in the sender's own words is taken.
    pub free: bool,
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().trim().to_string()
}

fn choices(question: &Value) -> Vec<Choice> {
    question["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|option| option["isOther"] != true)
        .map(|option| Choice {
            label: string(&option["label"]),
            description: string(&option["description"]),
        })
        .filter(|choice| !choice.label.is_empty())
        .collect()
}

/// The most questions, and options in one question, a hook's input may
/// have; more asks nothing, and the harness shows its question.
pub const MAX_QUESTIONS: usize = 10;
pub const MAX_OPTIONS: usize = 50;

/// The answer a spawned OpenCode agent's question gets when no one can be
/// asked (`Core::poll_opencode_questions`): its tool completes with it, and
/// the agent goes on.
pub const NO_ANSWER: &str =
    "No answer: no one could be asked. Go on with your best judgment and say what you assumed.";

/// Who asked, for the message's first lines.
pub struct Asker<'a> {
    pub reference: &'a str,
    pub agent: &'a str,
    pub host: &'a str,
    pub cwd: &'a str,
    pub session: &'a str,
}

/// The longest answer typed into a session, in characters.
pub const MAX_ANSWER: usize = 4096;

/// What a reply chose for one question: the labels (or the sender's own
/// words), and how the session is told it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub values: Vec<String>,
    pub shown: String,
    /// `shown` with its chosen options by number alone (and any words
    /// typed beside them as they are), where it chose options: what
    /// `answer_line` gives the session where the full line would not fit.
    pub brief: Option<String>,
}

/// What `answer_line` adds where even its shortest form does not fit, so
/// the session never takes a cut answer for the whole of it.
pub const CUT_NOTE: &str = " … [cut: the owner's answer is longer than a session line holds; ask them for the rest before acting on it]";
