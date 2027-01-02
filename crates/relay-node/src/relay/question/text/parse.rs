//! Parsing harness-specific question payloads into `Question` values.

use super::{choices, string, Choice, Question, MAX_OPTIONS, MAX_QUESTIONS};
use serde_json::Value;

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
