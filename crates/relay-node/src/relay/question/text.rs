//! What an escalated question says, and how a reply to it is read: the
//! question's direct message, the `answer <ref> ...` grammar, and the
//! answer it gives the session.

use serde_json::Value;
use std::path::{Path, PathBuf};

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

/// The questions a hook hands over in its `tool_input`: Claude's
/// `AskUserQuestion` (`multiSelect`), Devin's `ask_user_question`
/// (`multi_select`), Grok's or Antigravity's `ask_question`
/// (`is_multi_select`), which share the shape `{questions: [{question,
/// header, options: [{label, description}] or [label]}]}`. Each always takes
/// an answer in the user's own words. Empty for any other shape.
pub fn hook_questions(input: &Value) -> Vec<Question> {
    // Strict: a shape none of them gives asks nothing, and the tool runs.
    let Some(asked) = input["questions"].as_array() else {
        return Vec::new();
    };
    read_questions(asked, false)
}

/// The questions Pi's and omp's extension hands over: omp's `ask`
/// (`{questions: [{id, question, header?, options, multi?}]}`),
/// `@juicesharp/rpiv-ask-user-question`'s `ask_user_question` (Claude's
/// shape), `pi-ask-user`'s `ask_user` (one question at the top level or
/// several in `questions`, options `{title, description}`, `allowMultiple`,
/// `allowFreeform`), or the `question` tool of Pi's example extension, which
/// asks one at the top level (`{question, options}`). Read as strictly as
/// `hook_questions`. `pi-ask-user`'s `context` goes with the first
/// question, so the owner sees what the session saw.
pub fn pi_questions(input: &Value) -> Vec<Question> {
    let mut questions = match input["questions"].as_array() {
        Some(asked) => read_questions(asked, true),
        None if input["question"].is_string() => read_questions(std::slice::from_ref(input), true),
        None => Vec::new(),
    };
    if let (Some(first), Some(context)) = (
        questions.first_mut(),
        input["context"]
            .as_str()
            .map(str::trim)
            .filter(|context| !context.is_empty()),
    ) {
        let context: String = context.chars().take(PI_CONTEXT_CHARS).collect();
        first.text = format!("{}\n\nContext: {context}", first.text);
    }
    questions
}

/// The most of `pi-ask-user`'s `context` shown with its question.
const PI_CONTEXT_CHARS: usize = 1000;

/// `asked` read strictly; `multi` names a multiple choice too (omp's).
fn read_questions(asked: &[Value], omp: bool) -> Vec<Question> {
    if asked.len() > MAX_QUESTIONS {
        return Vec::new();
    }
    let known = asked.iter().all(|question| {
        question["question"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
            && question.get("options").is_none_or(|options| {
                options.as_array().is_some_and(|options| {
                    options.len() <= MAX_OPTIONS
                        && options.iter().all(|option| {
                            option.is_string()
                                || option["label"].is_string()
                                || (omp && option["title"].is_string())
                        })
                })
            })
    });
    if !known {
        return Vec::new();
    }
    asked
        .iter()
        .map(|question| Question {
            id: String::new(),
            header: string(&question["header"]),
            text: string(&question["question"]),
            options: question["options"]
                .as_array()
                .into_iter()
                .flatten()
                // Claude's own free-text choice is not a choice to number.
                .filter(|option| option["isOther"] != true)
                .map(|option| match option.as_str() {
                    Some(label) => Choice {
                        label: label.trim().to_string(),
                        description: String::new(),
                    },
                    None => Choice {
                        label: match option["label"].as_str() {
                            Some(_) => string(&option["label"]),
                            None => string(&option["title"]),
                        },
                        description: string(&option["description"]),
                    },
                })
                .filter(|choice| !choice.label.is_empty())
                .collect(),
            multi: question["multiSelect"] == true
                || question["multi_select"] == true
                || question["is_multi_select"] == true
                || (omp && (question["multi"] == true || question["allowMultiple"] == true)),
            // `pi-ask-user` may turn its own-words answer off; an open
            // question always takes one.
            free: !(omp && question["allowFreeform"] == false)
                || question["options"].as_array().is_none_or(Vec::is_empty),
        })
        .collect()
}

/// The questions of Claude's `AskUserQuestion` `tool_input`; empty when it
/// asks none. Claude always takes an answer in the user's own words.
pub fn claude_questions(input: &Value) -> Vec<Question> {
    input["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|question| Question {
            id: String::new(),
            header: string(&question["header"]),
            text: string(&question["question"]),
            options: choices(question),
            multi: question["multiSelect"] == true || question["multi_select"] == true,
            free: true,
        })
        .filter(|question| !question.text.is_empty())
        .collect()
}

/// The questions of Codex's `item/tool/requestUserInput` params; `None`
/// when it asks none, or one is secret (its answer must never travel over
/// Relaycast).
pub fn codex_questions(params: &Value) -> Option<Vec<Question>> {
    let asked = params["questions"].as_array()?;
    if asked.is_empty()
        || asked.len() > MAX_QUESTIONS
        || asked.iter().any(|question| {
            question["isSecret"] == true
                || question["options"]
                    .as_array()
                    .is_some_and(|options| options.len() > MAX_OPTIONS)
        })
    {
        return None;
    }
    asked
        .iter()
        .map(|question| {
            let options = choices(question);
            let other = question["options"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|option| option["isOther"] == true);
            Some(Question {
                id: question["id"].as_str()?.to_string(),
                header: string(&question["header"]),
                text: string(&question["question"]),
                free: options.is_empty() || other || question["isOther"] == true,
                options,
                multi: false,
            })
        })
        .collect()
}

/// The questions in Codex's `request_user_input` arguments, as its
/// PreToolUse hook gives them (`tool_input`): `{questions: [{id, header,
/// question, options: [{label, description}]}]}`. Codex adds a free-text
/// choice to every one itself, so each takes text. Codex 0.180's
/// `request_user_input_async` arguments (`codex_async_questions`) are read
/// by their own tool name, not by trying both shapes. `None` for anything
/// else, so the question is shown as usual.
pub fn codex_tool_questions(tool: &str, input: &Value) -> Option<Vec<Question>> {
    let questions = match tool {
        "request_user_input" => codex_questions(input)?,
        "request_user_input_async" => return codex_async_questions(input),
        _ => return None,
    };
    if questions.iter().any(|question| question.text.is_empty()) {
        return None;
    }
    Some(
        questions
            .into_iter()
            .map(|question| Question {
                free: true,
                ..question
            })
            .collect(),
    )
}

/// The questions in Codex 0.180's `request_user_input_async` arguments, as
/// its PreToolUse hook gives them: `{questions: [{title, options: [label]}]}`.
/// The answer reaches Codex as the person's next message, so each question
/// takes text. Strict: any other shape, or a question with no title, is
/// `None`, and the tool runs as usual.
fn codex_async_questions(input: &Value) -> Option<Vec<Question>> {
    let asked = input["questions"].as_array()?;
    if asked.is_empty()
        || asked.len() > MAX_QUESTIONS
        || asked.iter().any(|question| question["isSecret"] == true)
    {
        return None;
    }
    asked
        .iter()
        .map(|question| {
            let text = string(&question["title"]);
            if text.is_empty() {
                return None;
            }
            let options = match question.get("options") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(options)) if options.len() <= MAX_OPTIONS => options
                    .iter()
                    .map(|option| {
                        option.as_str().map(|label| Choice {
                            label: label.trim().to_string(),
                            description: String::new(),
                        })
                    })
                    .collect::<Option<Vec<_>>>()?
                    .into_iter()
                    .filter(|choice| !choice.label.is_empty())
                    .collect(),
                Some(_) => return None,
            };
            Some(Question {
                id: String::new(),
                header: String::new(),
                text,
                options,
                multi: false,
                free: true,
            })
        })
        .collect()
}

/// The questions in Antigravity's `ask_question` arguments (agy 1.6.1):
/// `{questions: [{question, options: [label], is_multi_select?}]}`.
/// Antigravity adds a write-in choice to every question itself, so each
/// takes text. `None` for any other shape, so Antigravity asks it.
pub fn antigravity_questions(args: &Value) -> Option<Vec<Question>> {
    let asked = args["questions"].as_array()?;
    let known = !asked.is_empty()
        && asked.iter().all(|question| {
            question["options"]
                .as_array()
                .is_some_and(|options| options.iter().all(Value::is_string))
                && question
                    .get("is_multi_select")
                    .is_none_or(|multi| multi.is_boolean() || multi.is_null())
        });
    if !known {
        return None;
    }
    let questions = hook_questions(args);
    (questions.len() == asked.len()).then_some(questions)
}

/// Copilot's `toolArgs` as an object: GitHub's hook reference shows it as
/// the arguments' JSON text, and the CLI 1.0.112 sends the object itself.
/// Read as one value either way, so the same question hashes the same.
pub fn copilot_args(args: &Value) -> Option<Value> {
    match args {
        Value::String(text) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object),
        Value::Object(_) => Some(args.clone()),
        _ => None,
    }
}

/// The questions in Copilot's `ask_user` arguments, in either of the two
/// shapes its runtime gives the tool (`askUserVariant`):
/// - `legacy` (`{question, choices?, allowFreeform?}`, `choices` a list of
///   strings), as Copilot runtime 1.0.94 and VS Code's agent host ask;
/// - `elicitation` (`{message, requestedSchema: {properties}}`), as the
///   Copilot CLI 1.0.112 asks (`copilot_form_questions`).
///
/// `None` for any other shape, so Copilot shows it.
pub fn copilot_questions(args: &Value) -> Option<Vec<Question>> {
    if args.get("requestedSchema").is_some() || args.get("message").is_some() {
        return copilot_form_questions(args);
    }
    let text = args["question"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())?;
    let options = match args.get("choices") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(choices)) if choices.len() <= MAX_OPTIONS => choices
            .iter()
            .map(|choice| {
                choice.as_str().map(|label| Choice {
                    label: label.trim().to_string(),
                    description: String::new(),
                })
            })
            .collect::<Option<Vec<Choice>>>()?
            .into_iter()
            .filter(|choice| !choice.label.is_empty())
            .collect(),
        Some(_) => return None,
    };
    let free = match args.get("allowFreeform") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(free)) => *free,
        Some(_) => return None,
    };
    Some(vec![Question {
        id: String::new(),
        header: String::new(),
        text: text.to_string(),
        free: free || options.is_empty(),
        options,
        multi: false,
    }])
}

/// The questions of one of OpenCode's pending question requests
/// (`GET /question`, OpenCode 1.18): `{id, sessionID, questions: [{question,
/// header, options: [{label, description}], multiple?, custom?}]}`;
/// `custom` (on unless false) lets the person type their own answer.
/// `None` for any other shape, or more than the caps allow: the question
/// is then left to OpenCode's own dialog.
pub fn opencode_questions(request: &Value) -> Option<Vec<Question>> {
    let asked = request["questions"].as_array()?;
    if asked.is_empty() || asked.len() > MAX_QUESTIONS {
        return None;
    }
    asked
        .iter()
        .map(|question| {
            let text = question["question"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())?;
            let options = match question.get("options") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(options)) if options.len() <= MAX_OPTIONS => options
                    .iter()
                    .map(|option| {
                        Some(Choice {
                            label: option["label"].as_str()?.trim().to_string(),
                            description: string(&option["description"]),
                        })
                    })
                    .collect::<Option<Vec<Choice>>>()?
                    .into_iter()
                    .filter(|choice| !choice.label.is_empty())
                    .collect(),
                Some(_) => return None,
            };
            let free = match question.get("custom") {
                None | Some(Value::Null) => true,
                Some(Value::Bool(custom)) => *custom,
                Some(_) => return None,
            };
            Some(Question {
                id: String::new(),
                header: string(&question["header"]),
                text: text.to_string(),
                free: free || options.is_empty(),
                options,
                multi: question["multiple"] == true,
            })
        })
        .collect()
}

/// The answer a spawned OpenCode agent's question gets when no one can be
/// asked (`Core::poll_opencode_questions`): its tool completes with it, and
/// the agent goes on.
pub const NO_ANSWER: &str =
    "No answer: no one could be asked. Go on with your best judgment and say what you assumed.";

/// The form of Copilot's `elicitation` `ask_user`: `message` and one field
/// per `requestedSchema.properties` entry, by name. Each field is one
/// question; every kind the tool's own schema allows takes an answer in the
/// user's own words:
/// - `string` with `enum` (labels in `enumNames`) or `oneOf: [{const,
///   title}]`: one choice;
/// - `array` with `items.enum` or `items.anyOf: [{const, title}]`: any
///   number of choices;
/// - `boolean`: Yes or No;
/// - `string`, `number` or `integer` without suggestions: free text.
///
/// A field's `default` is marked on its option. A one-field form asks its
/// `message`; in a longer one each field asks its own description (or
/// title) and the first is led by the `message`. `None` for a URL form,
/// a field of another kind, or more than `MAX_QUESTIONS` fields or
/// `MAX_OPTIONS` options.
pub fn copilot_form_questions(args: &Value) -> Option<Vec<Question>> {
    let message = args["message"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())?;
    if args
        .get("mode")
        .is_some_and(|mode| mode.as_str() != Some("form"))
    {
        return None;
    }
    let fields = args["requestedSchema"]["properties"].as_object()?;
    if fields.is_empty() || fields.len() > MAX_QUESTIONS {
        return None;
    }
    let several = fields.len() > 1;
    fields
        .iter()
        .enumerate()
        .map(|(index, (key, field))| {
            let (options, multi) = form_options(field)?;
            let title = string(&field["title"]);
            let description = string(&field["description"]);
            let header = if title.is_empty() && several {
                key.trim().to_string()
            } else {
                title.clone()
            };
            let own = [description.as_str(), title.as_str(), key.trim()]
                .into_iter()
                .find(|text| !text.is_empty())
                .unwrap_or_default();
            let text = match (several, index) {
                (false, _) if description.is_empty() => message.to_string(),
                (false, _) => format!("{message} ({description})"),
                (true, 0) => format!("{message}\n{own}"),
                (true, _) => own.to_string(),
            };
            Some(Question {
                id: key.clone(),
                header,
                text,
                options,
                multi,
                free: true,
            })
        })
        .collect()
}

/// One form field's options and whether several may be chosen; `None` for a
/// kind the `ask_user` schema does not have.
fn form_options(field: &Value) -> Option<(Vec<Choice>, bool)> {
    let defaults: Vec<&str> = match &field["default"] {
        Value::String(value) => vec![value.as_str()],
        Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let choice = |value: &str, label: Option<&str>| {
        let label = label
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .unwrap_or(value);
        Choice {
            label: label.trim().to_string(),
            description: if defaults.contains(&value) {
                "default".into()
            } else {
                String::new()
            },
        }
    };
    // `enum` with optional `enumNames`, or `oneOf`/`anyOf` of `{const, title}`.
    let suggested = |holder: &Value, labelled: &str| -> Option<Option<Vec<Choice>>> {
        if let Some(values) = holder.get("enum") {
            let values = values.as_array()?;
            let names = holder["enumNames"]
                .as_array()
                .filter(|names| names.len() == values.len());
            return Some(Some(
                values
                    .iter()
                    .enumerate()
                    .map(|(i, value)| {
                        let label = names.and_then(|names| names[i].as_str());
                        value.as_str().map(|value| choice(value, label))
                    })
                    .collect::<Option<Vec<_>>>()?,
            ));
        }
        if let Some(values) = holder.get(labelled) {
            return Some(Some(
                values
                    .as_array()?
                    .iter()
                    .map(|value| {
                        let value_text = value["const"].as_str()?;
                        Some(choice(value_text, value["title"].as_str()))
                    })
                    .collect::<Option<Vec<_>>>()?,
            ));
        }
        Some(None)
    };
    let (options, multi) = match field["type"].as_str()? {
        "string" => (suggested(field, "oneOf")?.unwrap_or_default(), false),
        "array" => (suggested(&field["items"], "anyOf")??, true),
        "boolean" => {
            let default = field["default"].as_bool();
            let answer = |label: &str, value: bool| Choice {
                label: label.into(),
                description: if default == Some(value) {
                    "default".into()
                } else {
                    String::new()
                },
            };
            (vec![answer("Yes", true), answer("No", false)], false)
        }
        "number" | "integer" => (Vec::new(), false),
        _ => return None,
    };
    let options: Vec<Choice> = options
        .into_iter()
        .filter(|choice| !choice.label.is_empty())
        .collect();
    (options.len() <= MAX_OPTIONS).then_some((options, multi))
}

/// Who asked, for the message's first lines.
pub struct Asker<'a> {
    pub reference: &'a str,
    pub agent: &'a str,
    pub host: &'a str,
    pub cwd: &'a str,
    pub session: &'a str,
}

/// The direct message that escalates `questions`.
pub fn render(asker: &Asker<'_>, questions: &[Question], minutes: u64) -> String {
    let Asker {
        reference,
        agent,
        host,
        cwd,
        session,
    } = asker;
    let mut lines = vec![format!("[Question {reference} from @{agent} on {host}]")];
    let working = if cwd.is_empty() { "unknown" } else { cwd };
    lines.push(match repository(Path::new(cwd)) {
        Some((repo, branch)) => format!("Working on: {working} ({repo} @ {branch})"),
        None => format!("Working on: {working}"),
    });
    lines.push(format!("session {session}"));
    let several = questions.len() > 1;
    for (index, question) in questions.iter().enumerate() {
        let numbered = if several {
            format!("({}/{}) ", index + 1, questions.len())
        } else {
            String::new()
        };
        lines.push(match question.header.as_str() {
            "" => format!("{numbered}{}", question.text),
            header => format!("{numbered}{header}: {}", question.text),
        });
        for (number, choice) in question.options.iter().enumerate() {
            lines.push(match choice.description.as_str() {
                "" => format!("{}. {}", number + 1, choice.label),
                description => format!("{}. {} — {description}", number + 1, choice.label),
            });
        }
        lines.push(
            match (question.options.is_empty(), question.multi, question.free) {
                (true, _, _) => "free text".to_string(),
                (false, true, true) => {
                    "Choose one or more (comma-separated numbers), or answer in free text."
                        .to_string()
                }
                (false, true, false) => "Choose one or more (comma-separated numbers).".into(),
                (false, false, true) => "Choose a number, or answer in free text.".into(),
                (false, false, false) => "Choose a number.".into(),
            },
        );
    }
    let form = if several {
        let each = vec!["<n|text>"; questions.len()].join("; ");
        format!("answer {reference} {each} (one per question, in order)")
    } else {
        format!("answer {reference} <n|text>")
    };
    lines.push(format!(
        "Reply: {form}. Expires in {minutes} min; the agent continues without it."
    ));
    lines.join("\n")
}

/// Whether `word` is a question reference: `q` and 8 hex digits, any case.
pub fn is_reference(word: &str) -> bool {
    word.len() == 9
        && word.as_bytes()[0].eq_ignore_ascii_case(&b'q')
        && word[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The longest answer typed into a session, in characters.
pub const MAX_ANSWER: usize = 4096;

/// `text` made safe to type into a session: escape sequences (CSI, OSC and
/// the rest) dropped, then on one line (`policy::one_line`: control, format
/// and line-separator characters become spaces, brackets parentheses,
/// whitespace runs collapse), and at most `MAX_ANSWER` characters.
pub fn clean(text: &str) -> String {
    capped(crate::relay::delivery::policy::one_line(&without_escapes(
        text,
    )))
}

/// `text` as a structured answer takes it (OpenCode's reply): escape
/// sequences and control characters out, nothing else rewritten, so
/// brackets and the sender's own spacing stay as written.
pub fn structured(text: &str) -> String {
    let plain: String = without_escapes(text)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    capped(plain.trim().to_string())
}

fn capped(line: String) -> String {
    if line.chars().count() <= MAX_ANSWER {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_ANSWER - 1).collect();
    cut.push('…');
    cut
}

/// `text` without terminal escape sequences.
fn without_escapes(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters and intermediates up to a final byte.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC, DCS, SOS, PM, APC: up to BEL or ST (ESC \).
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || c == '\u{9c}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                // Any other escape is two characters long.
                _ => {}
            },
            // C1 CSI.
            '\u{9b}' => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            c => plain.push(c),
        }
    }
    plain
}

/// `answer <ref> <rest>` or `answer <ref>: <rest>` (the verb in any case):
/// the reference, lower case, and the rest, `clean`ed (empty when none).
pub fn parse_answer(text: &str) -> Option<(String, String)> {
    parse_answer_with(text, clean)
}

/// `parse_answer`, with the rest as a structured answer takes it
/// (`structured`).
pub fn parse_structured_answer(text: &str) -> Option<(String, String)> {
    parse_answer_with(text, structured)
}

fn parse_answer_with(text: &str, tidy: fn(&str) -> String) -> Option<(String, String)> {
    let text = text.trim_start();
    let (verb, rest) = text.split_once(char::is_whitespace)?;
    if !verb.eq_ignore_ascii_case("answer") {
        return None;
    }
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| c.is_whitespace() || c == ':')
        .unwrap_or(rest.len());
    let (reference, rest) = rest.split_at(end);
    if !is_reference(reference) {
        return None;
    }
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim();
    Some((reference.to_ascii_lowercase(), tidy(rest)))
}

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

/// The answers `rest` gives `questions`, one per question (`;` between
/// them when there are several); or why it cannot be read.
pub fn resolve(questions: &[Question], rest: &str) -> Result<Vec<Answer>, String> {
    resolve_with(questions, rest, clean)
}

/// `resolve`, with free text as a structured answer takes it.
pub fn resolve_structured(questions: &[Question], rest: &str) -> Result<Vec<Answer>, String> {
    resolve_with(questions, rest, structured)
}

fn resolve_with(
    questions: &[Question],
    rest: &str,
    tidy: fn(&str) -> String,
) -> Result<Vec<Answer>, String> {
    if rest.is_empty() {
        return Err("give a number or text after the reference".into());
    }
    let parts: Vec<&str> = if questions.len() > 1 {
        rest.split(';').map(str::trim).collect()
    } else {
        vec![rest]
    };
    if parts.len() != questions.len() || parts.iter().any(|part| part.is_empty()) {
        return Err(format!(
            "answer each of the {} questions in order, separated by ;",
            questions.len()
        ));
    }
    questions
        .iter()
        .zip(parts)
        .map(|(question, part)| resolve_one(question, part, tidy))
        .collect()
}

fn resolve_one(
    question: &Question,
    part: &str,
    tidy: fn(&str) -> String,
) -> Result<Answer, String> {
    let numbers: Option<Vec<usize>> = (!question.options.is_empty())
        .then(|| {
            part.split(',')
                .map(|number| number.trim().parse::<usize>().ok())
                .collect()
        })
        .flatten();
    let choose = || format!("choose a number from 1 to {}", question.options.len());
    let text = || {
        let words = tidy(part);
        Answer {
            values: vec![words.clone()],
            shown: words,
            brief: None,
        }
    };
    let Some(numbers) = numbers else {
        if !question.free {
            return Err(choose());
        }
        return Ok(text());
    };
    // A number that names no option is free text when the question takes it.
    if question.free
        && numbers
            .iter()
            .any(|&number| number == 0 || number > question.options.len())
    {
        return Ok(text());
    }
    if numbers.len() > 1 && !question.multi {
        return Err("this question takes one choice".into());
    }
    let mut chosen: Vec<usize> = Vec::new();
    for number in numbers {
        if number == 0 || number > question.options.len() {
            return Err(choose());
        }
        if !chosen.contains(&number) {
            chosen.push(number);
        }
    }
    let values: Vec<String> = chosen
        .iter()
        .map(|number| question.options[number - 1].label.clone())
        .collect();
    let shown = chosen
        .iter()
        .zip(&values)
        .map(|(number, label)| format!("{number}. {label}"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Answer {
        values,
        shown,
        brief: Some(numbered(chosen.iter().copied())),
    })
}

/// Chosen option `numbers` (counted from 1) as `brief` gives them:
/// "option 2" or "options 1, 3", so no number reads as typed words.
pub fn numbered(numbers: impl Iterator<Item = usize>) -> String {
    let numbers: Vec<String> = numbers.map(|number| number.to_string()).collect();
    let word = if numbers.len() == 1 {
        "option"
    } else {
        "options"
    };
    format!("{word} {}", numbers.join(", "))
}

/// `brief` with the words typed beside its choices, marked as typed so
/// they never read as more choices.
pub fn with_typed(brief: &str, words: &str) -> String {
    format!("{brief}; typed: {words}")
}

/// What `answer_line` adds where even its shortest form does not fit, so
/// the session never takes a cut answer for the whole of it.
pub const CUT_NOTE: &str = " … [cut: the owner's answer is longer than a session line holds; ask them for the rest before acting on it]";

/// The line the session is given for `answers`. Where it would pass
/// `MAX_ANSWER`, each answer goes in its `brief` form (its chosen options
/// by number alone, so words typed after them, where a condition often
/// comes last, are kept); where even that does not fit, the line is cut
/// and says so (`CUT_NOTE`).
pub fn answer_line(reference: &str, questions: &[Question], answers: &[Answer]) -> String {
    let tidy = |shown: String| crate::relay::delivery::policy::one_line(&without_escapes(&shown));
    let mut body = tidy(answers_shown(questions, answers, |answer| {
        answer.shown.clone()
    }));
    if body.chars().count() > MAX_ANSWER {
        body = tidy(answers_shown(questions, answers, |answer| {
            answer.brief.clone().unwrap_or_else(|| answer.shown.clone())
        }));
    }
    if body.chars().count() > MAX_ANSWER {
        let keep = MAX_ANSWER - CUT_NOTE.chars().count();
        body = body
            .chars()
            .take(keep)
            .collect::<String>()
            .trim_end()
            .to_string()
            + CUT_NOTE;
    }
    format!("[Answer to question {reference}] {body}")
}

fn answers_shown(
    questions: &[Question],
    answers: &[Answer],
    show: impl Fn(&Answer) -> String,
) -> String {
    if let [answer] = answers {
        return show(answer);
    }
    questions
        .iter()
        .zip(answers)
        .map(|(question, answer)| {
            let name = if question.header.is_empty() {
                &question.text
            } else {
                &question.header
            };
            format!("{name}: {}", show(answer))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The line a session that is still running is given when its question
/// expires.
pub fn expired_line(reference: &str) -> String {
    format!("[Question {reference} expired without an answer; continue without it]")
}

/// The repository `cwd` is in and its branch (or short commit), read from
/// its `.git` without running git; `None` outside a repository.
pub fn repository(cwd: &Path) -> Option<(String, String)> {
    if cwd.as_os_str().is_empty() {
        return None;
    }
    let (top, git_dir) = cwd.ancestors().find_map(|dir| {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some((dir.to_path_buf(), dot_git));
        }
        // A worktree or submodule: `gitdir: <path>`.
        let file = std::fs::read_to_string(&dot_git).ok()?;
        let target = PathBuf::from(file.trim().strip_prefix("gitdir:")?.trim());
        Some((dir.to_path_buf(), dir.join(target)))
    })?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let branch = match head.strip_prefix("ref:") {
        Some(reference) => {
            let reference = reference.trim();
            reference
                .strip_prefix("refs/heads/")
                .unwrap_or(reference)
                .to_string()
        }
        None => head.chars().take(7).collect(),
    };
    // A linked worktree keeps its config in the common directory.
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .map(|common| git_dir.join(common.trim()))
        .unwrap_or(git_dir);
    let repo = std::fs::read_to_string(common.join("config"))
        .ok()
        .and_then(|config| origin_name(&config))
        .or_else(|| Some(top.file_name()?.to_string_lossy().into_owned()))?;
    (!branch.is_empty()).then_some((repo, branch))
}

/// The repository name in `origin`'s URL in a git config.
fn origin_name(config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_origin = line.replace(' ', "") == "[remote\"origin\"]";
            continue;
        }
        let Some(url) = line
            .strip_prefix("url")
            .and_then(|rest| rest.trim_start().strip_prefix('='))
            .filter(|_| in_origin)
        else {
            continue;
        };
        let url = url.trim().trim_end_matches('/');
        let name = url.rsplit(['/', ':']).next()?;
        let name = name.strip_suffix(".git").unwrap_or(name);
        return (!name.is_empty()).then(|| name.to_string());
    }
    None
}
