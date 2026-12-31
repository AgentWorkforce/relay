//! A session's question as an item in its owner's Agent Relay inbox
//! ("Needs your input"), not a direct message: each question the harness
//! asked becomes one owner question with a severity and its options as
//! structured choices, so the owner answers with a tap (Yes/No as a swipe)
//! in the app. The answer is read back by polling the item, and goes to the
//! session as an answer from the DM transport would.
//!
//! The route is the signed-in Desktop's own (`CloudAccess::request`, under
//! `<site>/cloud/api/v1`), and the asking agent proves itself with its own
//! Relaycast token beside its id, as `/messaging/delegation` does. The owner
//! is the signed-in person. Where the route is not served (an older Cloud or
//! Control), or nobody is signed in, the question goes as a direct message
//! instead (`super::Core::escalate_question`).
//!
//! Choice ids are fixed by position (`o1`…`o10`), except a question whose
//! two options read as yes and no (approve/deny, allow/deny), whose ids are
//! `yes` and `no` so the apps can show them as a swipe.

use super::text::{numbered, with_typed, Answer, Choice, Question};
use crate::relay::store::SessionKind;
use serde_json::{json, Map, Value};

/// The inbox's name in what the session and the log are told.
pub const INBOX: &str = "your owner's Agent Relay inbox";

/// How often an open item is read for its answer.
#[cfg(not(test))]
pub const POLL: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
pub const POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// The longest question text the inbox takes.
const MAX_QUESTION: usize = 4_000;
/// The longest choice label and description the inbox takes.
const MAX_LABEL: usize = 200;
const MAX_DESCRIPTION: usize = 500;
/// The fewest and most choices one item may carry: fewer is a question
/// answered in words, more is not taken as choices.
const MIN_CHOICES: usize = 2;
const MAX_CHOICES: usize = 10;

/// An inbox's priority for a question: every escalated question stops the
/// work that depends on it, so the owner is alerted at once.
pub const SEVERITY: &str = "blocking";

/// Where the question came from, shown beside it (it grants nothing).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Source {
    pub harness: String,
    pub session_id: String,
    pub tool: String,
    /// `repo (branch)` or the folder's name.
    pub place: String,
}

/// The harness name the owner knows `kind` by.
pub fn harness(kind: SessionKind) -> &'static str {
    super::coverage::row(kind).label
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Whether two labels read as a yes/no pair, yes first.
fn yes_no(options: &[Choice]) -> bool {
    let [yes, no] = options else {
        return false;
    };
    let word = |label: &str| {
        label
            .trim()
            .trim_end_matches(['.', '!'])
            .to_ascii_lowercase()
    };
    matches!(
        (word(&yes.label).as_str(), word(&no.label).as_str()),
        ("yes", "no") | ("approve", "deny") | ("allow", "deny") | ("approve", "reject")
    )
}

/// The id of `question`'s option at `index` (from 0).
pub fn choice_id(question: &Question, index: usize) -> String {
    if yes_no(&question.options) {
        return if index == 0 { "yes" } else { "no" }.to_string();
    }
    format!("o{}", index + 1)
}

/// Whether `question`'s options go to the inbox as choices.
fn has_choices(question: &Question) -> bool {
    (MIN_CHOICES..=MAX_CHOICES).contains(&question.options.len())
}

/// The least of a text-listed question's own words kept beside its
/// options: one whose options leave less is not filed (`fits`).
const MIN_TEXT: usize = 100;
/// The least room a description is given: less and it is left out.
const MIN_DESCRIPTION: usize = 20;

fn chars(text: &str) -> usize {
    text.chars().count()
}

/// The parts of question `index` of `total`: its number, its own words
/// (header and text), its options' lines as text when they do not go as
/// choices, and how to answer with who asks.
struct Parts {
    number: String,
    /// The header and its ": ", when it says something the text does not.
    lead: String,
    /// The question's text.
    text: String,
    /// `lead` and `text` together.
    words: String,
    labels: Vec<String>,
    tail: String,
}

fn parts(question: &Question, index: usize, total: usize, asker: &str) -> Parts {
    let number = if total > 1 {
        format!("({} of {total}) ", index + 1)
    } else {
        String::new()
    };
    let mut lead = String::new();
    if !question.header.is_empty() && question.header != question.text {
        lead.push_str(&question.header);
        lead.push_str(": ");
    }
    let words = format!("{lead}{}", question.text);
    let listed = !question.options.is_empty() && !has_choices(question);
    let labels = if listed {
        question
            .options
            .iter()
            .enumerate()
            // Whole: options listed in words may differ only at their ends,
            // and one whose labels do not all fit goes as a direct message.
            .map(|(number, option)| format!("\n{}. {}", number + 1, option.label))
            .collect()
    } else {
        Vec::new()
    };
    let mut tail = String::new();
    if listed {
        tail.push_str("\n\nAnswer with a number");
        if question.multi {
            tail.push_str(" or several, separated by commas");
        }
        tail.push('.');
    }
    tail.push_str(&format!("\n\nAsked by {asker}."));
    Parts {
        number,
        lead,
        text: question.text.clone(),
        words,
        labels,
        tail,
    }
}

/// A question's own words in at most `room` characters: whole when they
/// fit; otherwise the header is cut before the text, and never takes more
/// than half the room the text needs, so a long header cannot crowd the
/// question itself out.
fn words_within(parts: &Parts, room: usize) -> String {
    if chars(&parts.words) <= room {
        return parts.words.clone();
    }
    let room = room.max(1);
    let text_room = chars(&parts.text).min(room.saturating_sub(chars(&parts.lead).min(room / 2)));
    let lead_room = room - text_room;
    let lead = if lead_room == 0 {
        String::new()
    } else {
        cut(&parts.lead, lead_room)
    };
    format!("{lead}{}", cut(&parts.text, text_room.max(1)))
}

/// What a text-listed question needs before its own words: its number,
/// every option's label and how to answer.
fn required(parts: &Parts) -> usize {
    chars(&parts.number) + parts.labels.iter().map(|l| chars(l)).sum::<usize>() + chars(&parts.tail)
}

/// Whether question `index` of `total` can be filed with every option it
/// lists in words still readable: one that cannot goes as a direct message
/// instead, which takes any length.
pub fn fits(question: &Question, index: usize, total: usize, asker: &str) -> bool {
    let parts = parts(question, index, total, asker);
    parts.labels.is_empty() || required(&parts) + MIN_TEXT.min(chars(&parts.words)) <= MAX_QUESTION
}

/// The text of question `index` of `total`, with who asks and where.
/// Options listed in words (too few or too many to go as choices) keep
/// every label and the answer instructions: the question's own words are
/// cut first, and descriptions share what is left.
fn question_text(question: &Question, index: usize, total: usize, asker: &str) -> String {
    let parts = parts(question, index, total, asker);
    if parts.labels.is_empty() {
        let room = MAX_QUESTION.saturating_sub(chars(&parts.number) + chars(&parts.tail));
        let text = format!(
            "{}{}{}",
            parts.number,
            words_within(&parts, room),
            parts.tail
        );
        return cut(&text, MAX_QUESTION);
    }
    let needed = required(&parts);
    let words = words_within(&parts, MAX_QUESTION.saturating_sub(needed).max(1));
    let left = MAX_QUESTION.saturating_sub(needed + chars(&words));
    let described = question
        .options
        .iter()
        .filter(|option| !option.description.is_empty())
        .count();
    // " (…)" around each description.
    let share = (left / described.max(1)).min(MAX_DESCRIPTION + 3);
    let mut text = format!("{}{words}", parts.number);
    for (line, option) in parts.labels.iter().zip(&question.options) {
        text.push_str(line);
        if !option.description.is_empty() && share >= MIN_DESCRIPTION + 3 {
            text.push_str(&format!(" ({})", cut(&option.description, share - 3)));
        }
    }
    text.push_str(&parts.tail);
    cut(&text, MAX_QUESTION)
}

/// The inbox's body for question `index` of `total`.
pub fn ask_body(
    question: &Question,
    (index, total): (usize, usize),
    asker: &str,
    source: &Source,
    idempotency_key: &str,
    expires_in_minutes: u64,
) -> Value {
    let mut body = Map::new();
    body.insert(
        "question".into(),
        json!(question_text(question, index, total, asker)),
    );
    body.insert("severity".into(), json!(SEVERITY));
    body.insert("idempotency_key".into(), json!(cut(idempotency_key, 128)));
    body.insert("inbox_version".into(), json!(1));
    body.insert(
        "expires_in_minutes".into(),
        json!(expires_in_minutes.clamp(1, 1_440)),
    );
    if has_choices(question) {
        let choices: Vec<Value> = question
            .options
            .iter()
            .enumerate()
            .map(|(number, option)| {
                let mut choice = json!({
                    "id": choice_id(question, number),
                    "label": cut(&option.label, MAX_LABEL),
                });
                if !option.description.is_empty() {
                    choice["description"] = json!(cut(&option.description, MAX_DESCRIPTION));
                }
                choice
            })
            .collect();
        body.insert("choices".into(), Value::Array(choices));
        if question.multi {
            body.insert("multi_select".into(), json!(true));
        }
        if question.free {
            body.insert("allow_other".into(), json!(true));
        }
    }
    let mut from = Map::new();
    let mut put = |key: &str, value: &str, max: usize| {
        if !value.is_empty() {
            from.insert(key.into(), json!(cut(value, max)));
        }
    };
    put("harness", &source.harness, 32);
    put("session_id", &source.session_id, 128);
    put("tool", &source.tool, 64);
    put("cwd_label", &source.place, 200);
    if !from.is_empty() {
        body.insert("source".into(), Value::Object(from));
    }
    Value::Object(body)
}

/// What an inbox item says now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Answered(Answer),
    /// Expired, cancelled, or answered with nothing the question takes.
    Closed(String),
}

/// The item's view, whether the route wraps it in `data` or not.
fn view(answer: &Value) -> &Value {
    if answer.get("request_id").is_some() || answer.get("status").is_some() {
        return answer;
    }
    answer.get("data").unwrap_or(answer)
}

/// The item's id in the route's answer to filing it.
pub fn request_id(answer: &Value) -> Option<String> {
    view(answer)["request_id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_string)
}

/// What `answer`, the route's view of `question`'s item, says.
pub fn status(question: &Question, answer: &Value) -> Status {
    let view = view(answer);
    match view["status"].as_str().unwrap_or_default() {
        "answered" => match answered(question, view) {
            Some(answer) => Status::Answered(answer),
            None => Status::Closed("it was answered with nothing the question takes".into()),
        },
        closed @ ("expired" | "cancelled") => Status::Closed(format!("it is {closed}")),
        // Any other status (one a newer inbox may add) is still open.
        _ => Status::Pending,
    }
}

/// The words an owner typed beside the choices `ids` (labelled `labels`)
/// in `view`: its `other` field, or, from a server that does not send
/// `other`, whatever its `answer` (the labels as the server holds them and
/// the typed words, joined with `", "`) carries after the labels. The
/// server's labels come from the view's own `choices` where it returns
/// them (they may be normalized beyond what was sent), and otherwise are
/// the labels as filed, cut to `MAX_LABEL`.
fn typed_beside(view: &Value, ids: &[String], labels: &[String]) -> Option<String> {
    let other = match view["other"].as_str() {
        Some(other) => other.trim().to_string(),
        None => {
            let answer = view["answer"].as_str().unwrap_or_default().trim();
            let held = |id: &String| {
                view["choices"]
                    .as_array()?
                    .iter()
                    .find(|choice| choice["id"].as_str() == Some(id.as_str()))?["label"]
                    .as_str()
                    .map(str::to_string)
            };
            let filed: Vec<String> = ids
                .iter()
                .zip(labels)
                .map(|(id, label)| held(id).unwrap_or_else(|| cut(label, MAX_LABEL)))
                .collect();
            let prefix = format!("{}, ", filed.join(", "));
            answer.strip_prefix(&prefix)?.trim().to_string()
        }
    };
    (!other.is_empty()).then_some(other)
}

fn choice_ids(view: &Value) -> Vec<String> {
    let mut ids: Vec<String> = view["choice_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| id.as_str().map(str::to_string))
        .collect();
    if ids.is_empty() {
        if let Some(id) = view["choice_id"].as_str() {
            ids.push(id.to_string());
        }
    }
    ids
}

fn answer_from_choice_ids(question: &Question, view: &Value, ids: &[String]) -> Option<Answer> {
    let mut chosen: Vec<usize> = Vec::new();
    for id in ids {
        let index = (0..question.options.len()).find(|&index| choice_id(question, index) == *id)?;
        if !chosen.contains(&index) {
            chosen.push(index);
        }
    }
    if chosen.len() > 1 && !question.multi {
        return None;
    }
    let mut values: Vec<String> = chosen
        .iter()
        .map(|&index| question.options[index].label.clone())
        .collect();
    let mut shown = chosen
        .iter()
        .zip(&values)
        .map(|(index, label)| format!("{}. {label}", index + 1))
        .collect::<Vec<_>>()
        .join(", ");
    // The choices by number alone, from the ids chosen (never from
    // labels, which two options may share), for a line too long to
    // name them.
    let mut brief = numbered(chosen.iter().map(|index| index + 1));
    // Words typed beside the choices (`allow_other` with `multi_select`)
    // are part of the answer: a condition such as "only after a backup"
    // must reach the session, not be dropped for the labels.
    if question.free && question.multi {
        let held: Vec<String> = chosen
            .iter()
            .map(|&index| choice_id(question, index))
            .collect();
        if let Some(other) = typed_beside(view, &held, &values) {
            let other = cut(&other, MAX_QUESTION);
            shown = format!("{shown}, {other}");
            brief = with_typed(&brief, &other);
            values.push(other);
        }
    }
    Some(Answer {
        values,
        shown,
        brief: Some(brief),
    })
}

fn answer_from_numbers(question: &Question, words: &str) -> Option<Answer> {
    let numbers: Vec<usize> = words
        .split(',')
        .map(|number| number.trim().parse::<usize>().ok())
        .collect::<Option<Vec<_>>>()?;
    let valid = numbers
        .iter()
        .all(|&number| (1..=question.options.len()).contains(&number))
        && (question.multi || numbers.len() == 1);
    if !valid {
        return None;
    }
    let mut chosen: Vec<usize> = Vec::new();
    for number in numbers {
        if !chosen.contains(&number) {
            chosen.push(number);
        }
    }
    let values: Vec<String> = chosen
        .iter()
        .map(|&number| question.options[number - 1].label.clone())
        .collect();
    let shown = chosen
        .iter()
        .zip(&values)
        .map(|(number, label)| format!("{number}. {label}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(Answer {
        values,
        shown,
        brief: Some(numbered(chosen.iter().copied())),
    })
}

fn answer_from_label(question: &Question, words: &str) -> Option<Answer> {
    let index = question
        .options
        .iter()
        .position(|option| option.label.eq_ignore_ascii_case(words))?;
    let label = question.options[index].label.clone();
    Some(Answer {
        shown: format!("{}. {label}", index + 1),
        values: vec![label],
        brief: Some(numbered(std::iter::once(index + 1))),
    })
}

/// The answer an answered `view` gives `question`: its chosen options by
/// id, plus any words typed beside them, or else its words when the
/// question takes words.
fn answered(question: &Question, view: &Value) -> Option<Answer> {
    let ids = choice_ids(view);
    if !ids.is_empty() && has_choices(question) {
        return answer_from_choice_ids(question, view, &ids);
    }
    let words = view["answer"].as_str().unwrap_or_default().trim();
    if words.is_empty() {
        return None;
    }
    // Options listed in words are answered by their numbers.
    if !question.options.is_empty() && !has_choices(question) {
        if let Some(answer) = answer_from_numbers(question, words) {
            return Some(answer);
        }
    }
    // Words that name an option exactly are that option.
    if let Some(answer) = answer_from_label(question, words) {
        return Some(answer);
    }
    if !question.free && !question.options.is_empty() {
        return None;
    }
    let words = cut(words, MAX_QUESTION);
    Some(Answer {
        values: vec![words.clone()],
        shown: words,
        brief: None,
    })
}

/// The route for the owner's questions in `workspace`: one route that
/// files (`question`…), reads (`request_id`) and cancels (`request_id`,
/// `cancel`), every call proved by the asking agent's id and token.
pub fn route(workspace: &str) -> String {
    format!(
        "/workspaces/{}/messaging/owner-questions",
        crate::relay::cloud_session::segment(workspace)
    )
}

/// The body that reads item `id`.
pub fn read_body(id: &str) -> Value {
    json!({ "request_id": id })
}

/// The body that cancels item `id`.
pub fn cancel_body(id: &str) -> Value {
    json!({ "request_id": id, "cancel": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(labels: &[&str], multi: bool, free: bool) -> Question {
        Question {
            id: String::new(),
            header: "Deploy".into(),
            text: "Ship it to staging?".into(),
            options: labels
                .iter()
                .map(|label| Choice {
                    label: label.to_string(),
                    description: format!("{label} it"),
                })
                .collect(),
            multi,
            free,
        }
    }

    fn source() -> Source {
        Source {
            harness: "Claude Code".into(),
            session_id: "s-1".into(),
            tool: "AskUserQuestion".into(),
            place: "relay (main)".into(),
        }
    }

    #[test]
    fn a_yes_no_question_is_filed_with_yes_and_no_choices_and_a_severity() {
        let body = ask_body(
            &question(&["Yes", "No"], false, false),
            (0, 1),
            "@worker on mac",
            &source(),
            "key-1",
            30,
        );
        assert_eq!(body["severity"], "blocking");
        assert_eq!(body["inbox_version"], 1);
        assert_eq!(body["expires_in_minutes"], 30);
        assert_eq!(
            body["choices"][0],
            json!({"id": "yes", "label": "Yes", "description": "Yes it"})
        );
        assert_eq!(body["choices"][1]["id"], "no");
        assert!(body.get("multi_select").is_none());
        assert!(body.get("allow_other").is_none());
        assert_eq!(body["source"]["harness"], "Claude Code");
        assert_eq!(body["source"]["cwd_label"], "relay (main)");
        let text = body["question"].as_str().unwrap();
        assert!(text.starts_with("Deploy: Ship it to staging?"));
        assert!(text.ends_with("Asked by @worker on mac."));
    }

    #[test]
    fn approve_deny_reads_as_yes_no_but_three_options_do_not() {
        let pair = question(&["Approve", "Deny"], false, false);
        assert_eq!(choice_id(&pair, 0), "yes");
        assert_eq!(choice_id(&pair, 1), "no");
        let three = question(&["Yes", "No", "Later"], true, true);
        assert_eq!(choice_id(&three, 2), "o3");
        let body = ask_body(&three, (1, 2), "@a", &Source::default(), "k", 30);
        assert_eq!(body["multi_select"], true);
        assert_eq!(body["allow_other"], true);
        assert!(body.get("source").is_none());
        assert!(body["question"].as_str().unwrap().starts_with("(2 of 2) "));
    }

    #[test]
    fn a_question_without_enough_options_is_asked_in_words() {
        let none = question(&[], false, true);
        let body = ask_body(&none, (0, 1), "@a", &source(), "k", 30);
        assert!(body.get("choices").is_none());
        let labels: Vec<String> = (1..=12).map(|n| format!("option {n}")).collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let many = question(&labels, false, false);
        let body = ask_body(&many, (0, 1), "@a", &source(), "k", 30);
        assert!(body.get("choices").is_none());
        assert!(body["question"]
            .as_str()
            .unwrap()
            .contains("\n12. option 12"));
    }

    #[test]
    fn every_option_listed_in_words_stays_readable_beside_long_descriptions() {
        // 11 options with 400-character descriptions: more than the inbox
        // takes in one question, so descriptions share what is left and
        // the last option and the answer instructions are still there.
        let mut many = question(&[], false, false);
        many.options = (1..=11)
            .map(|n| Choice {
                label: format!("option {n}"),
                description: "d".repeat(400),
            })
            .collect();
        assert!(fits(&many, 0, 1, "@a on mac"));
        let body = ask_body(&many, (0, 1), "@a on mac", &source(), "k", 29);
        let text = body["question"].as_str().unwrap();
        assert!(text.chars().count() <= MAX_QUESTION, "{}", text.len());
        assert!(text.contains("\n11. option 11 (d"), "{text}");
        assert!(text.contains("Answer with a number."), "{text}");
        assert!(text.ends_with("Asked by @a on mac."), "{text}");
        assert!(text.contains("Deploy: Ship it to staging?"), "{text}");
        // A long question's own words are cut before any option.
        many.text = "w".repeat(5_000);
        let body = ask_body(&many, (1, 2), "@a on mac", &source(), "k", 29);
        let text = body["question"].as_str().unwrap();
        assert!(text.chars().count() <= MAX_QUESTION);
        assert!(text.starts_with("(2 of 2) Deploy: www"));
        assert!(text.contains("\n11. option 11"), "{text}");
        assert!(text.ends_with("Asked by @a on mac."));
    }

    #[test]
    fn options_listed_in_words_keep_their_whole_labels() {
        // 11 options that differ only after their 210th character.
        let mut long = question(&[], false, false);
        long.options = (1..=11)
            .map(|n| Choice {
                label: format!("{} end {n}", "l".repeat(210)),
                description: String::new(),
            })
            .collect();
        assert!(fits(&long, 0, 1, "@a"));
        let body = ask_body(&long, (0, 1), "@a", &source(), "k", 29);
        let text = body["question"].as_str().unwrap();
        for n in 1..=11 {
            assert!(
                text.contains(&format!(" end {n}\n")) || text.contains(&format!(" end {n}\n\n")),
                "{n}"
            );
        }
        // Whole labels that cannot all fit go as a direct message.
        long.options = (1..=11)
            .map(|n| Choice {
                label: format!("{} end {n}", "l".repeat(400)),
                description: String::new(),
            })
            .collect();
        assert!(!fits(&long, 0, 1, "@a"));
    }

    #[test]
    fn a_long_header_never_crowds_the_question_out() {
        // An open question, and one listing 11 options in words, each with
        // a header longer than the inbox takes.
        let mut open = question(&[], false, true);
        open.header = "h".repeat(5_000);
        open.text = "Which region should the canary run in?".into();
        let mut listed = open.clone();
        listed.options = (1..=11)
            .map(|n| Choice {
                label: format!("option {n}"),
                description: String::new(),
            })
            .collect();
        for asked in [&open, &listed] {
            assert!(fits(asked, 0, 1, "@a"));
            let body = ask_body(asked, (0, 1), "@a", &source(), "k", 29);
            let text = body["question"].as_str().unwrap();
            assert!(text.chars().count() <= MAX_QUESTION);
            assert!(
                text.contains("Which region should the canary run in?"),
                "{}",
                &text[text.len() - 300..]
            );
            assert!(text.starts_with("hhh"));
            assert!(text.ends_with("Asked by @a."));
        }
    }

    #[test]
    fn a_question_whose_options_cannot_all_be_read_is_not_filed() {
        let mut huge = question(&[], false, false);
        huge.options = (1..=50)
            .map(|n| Choice {
                label: format!("{n} {}", "l".repeat(190)),
                description: String::new(),
            })
            .collect();
        assert!(!fits(&huge, 0, 1, "@a"));
        // Choices and open questions always fit.
        assert!(fits(&question(&["Yes", "No"], false, false), 0, 1, "@a"));
        assert!(fits(&question(&[], false, true), 0, 1, "@a"));
    }

    #[test]
    fn an_answered_item_gives_its_chosen_labels() {
        let pair = question(&["Yes", "No"], false, false);
        let view = json!({"data": {"request_id": "huq_1", "status": "answered", "answer": "No", "choice_ids": ["no"], "choice_id": "no"}});
        assert_eq!(
            status(&pair, &view),
            Status::Answered(Answer {
                values: vec!["No".into()],
                shown: "2. No".into(),
                brief: Some("option 2".into())
            })
        );
        // #466's single choice id alone is read too.
        let view = json!({"status": "answered", "answer": "Yes", "choice_id": "yes"});
        assert_eq!(
            status(&pair, &view),
            Status::Answered(Answer {
                values: vec!["Yes".into()],
                shown: "1. Yes".into(),
                brief: Some("option 1".into())
            })
        );
    }

    #[test]
    fn several_choices_need_a_multi_select_question() {
        let multi = question(&["a", "b", "c"], true, false);
        let view = json!({"status": "answered", "choice_ids": ["o3", "o1"]});
        assert_eq!(
            status(&multi, &view),
            Status::Answered(Answer {
                values: vec!["c".into(), "a".into()],
                shown: "3. c, 1. a".into(),
                brief: Some("options 3, 1".into())
            })
        );
        let single = question(&["a", "b", "c"], false, false);
        assert!(matches!(status(&single, &view), Status::Closed(_)));
        let unknown = json!({"status": "answered", "choice_ids": ["o9"]});
        assert!(matches!(status(&single, &unknown), Status::Closed(_)));
    }

    #[test]
    fn words_typed_beside_choices_reach_the_session() {
        let mixed = question(&["Deploy", "Migrate", "Notify"], true, true);
        let expected = Status::Answered(Answer {
            values: vec![
                "Deploy".into(),
                "Notify".into(),
                "only after a backup".into(),
            ],
            shown: "1. Deploy, 3. Notify, only after a backup".into(),
            brief: Some("options 1, 3; typed: only after a backup".into()),
        });
        // The words come in `other`, as Cloud and relay-control send them.
        let view = json!({"status": "answered", "choice_ids": ["o1", "o3"],
            "answer": "Deploy, Notify, only after a backup", "other": "  only after a backup  "});
        assert_eq!(status(&mixed, &view), expected);
        // A server without `other` still carries them after the labels in `answer`.
        let older = json!({"status": "answered", "choice_ids": ["o1", "o3"],
            "answer": "Deploy, Notify, only after a backup"});
        assert_eq!(status(&mixed, &older), expected);
        // A long label is filed cut, and the answer names it as filed.
        let long = "L".repeat(MAX_LABEL + 50);
        let lengthy = question(&[long.as_str(), "Notify"], true, true);
        let filed = format!("{}, Notify, only after a backup", cut(&long, MAX_LABEL));
        let cut_view = json!({"status": "answered", "choice_ids": ["o1", "o2"], "answer": filed});
        assert_eq!(
            status(&lengthy, &cut_view),
            Status::Answered(Answer {
                values: vec![long.clone(), "Notify".into(), "only after a backup".into()],
                shown: format!("1. {long}, 2. Notify, only after a backup"),
                brief: Some("options 1, 2; typed: only after a backup".into()),
            })
        );
        // Choices alone stay the choices.
        let plain = json!({"status": "answered", "choice_ids": ["o1", "o3"],
            "answer": "Deploy, Notify", "other": null});
        assert_eq!(
            status(&mixed, &plain),
            Status::Answered(Answer {
                values: vec!["Deploy".into(), "Notify".into()],
                shown: "1. Deploy, 3. Notify".into(),
                brief: Some("options 1, 3".into())
            })
        );
        // A question that takes no words takes none beside its choices.
        let strict = question(&["Deploy", "Migrate", "Notify"], true, false);
        assert_eq!(
            status(&strict, &view),
            Status::Answered(Answer {
                values: vec!["Deploy".into(), "Notify".into()],
                shown: "1. Deploy, 3. Notify".into(),
                brief: Some("options 1, 3".into())
            })
        );
    }

    #[test]
    fn a_long_condition_survives_the_session_line() {
        let a = "A".repeat(100);
        let b = "B".repeat(100);
        let mixed = question(&[a.as_str(), b.as_str(), "c"], true, true);
        let other = format!("{} only after a backup", "x".repeat(MAX_QUESTION - 20));
        let other = cut(&other, MAX_QUESTION);
        assert!(other.ends_with("only after a backup"));
        let view = json!({"status": "answered", "choice_ids": ["o1", "o2"], "other": other});
        let Status::Answered(answer) = status(&mixed, &view) else {
            panic!("answered");
        };
        assert_eq!(answer.values, vec![a.clone(), b.clone(), other.clone()]);
        let line =
            super::super::text::answer_line("q0123abcd", std::slice::from_ref(&mixed), &[answer]);
        assert_eq!(
            line,
            format!("[Answer to question q0123abcd] options 1, 2; typed: {other}")
        );
    }

    #[test]
    fn the_short_form_names_the_choice_by_its_id_not_its_label() {
        let twins = question(&["Same", "Same", "Same, ok"], true, true);
        let view = json!({"status": "answered", "choice_ids": ["o2"], "other": "Same"});
        let Status::Answered(answer) = status(&twins, &view) else {
            panic!("answered");
        };
        assert_eq!(answer.brief.as_deref(), Some("option 2; typed: Same"));
        assert_eq!(answer.values, vec!["Same".to_string(), "Same".to_string()]);
    }

    #[test]
    fn a_typed_number_never_reads_as_a_choice_in_the_short_form() {
        let pick = question(&["a", "b", "c"], true, true);
        let two = json!({"status": "answered", "choice_ids": ["o1", "o2"]});
        let typed = json!({"status": "answered", "choice_ids": ["o1"], "other": "2"});
        let brief = |view| match status(&pick, &view) {
            Status::Answered(answer) => answer.brief.unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(brief(two), "options 1, 2");
        assert_eq!(brief(typed), "option 1; typed: 2");
    }

    #[test]
    fn the_fallback_reads_the_labels_the_server_holds() {
        // The server trims a leading U+FEFF that Rust's trim keeps.
        let mixed = question(&["\u{feff}Deploy", "Notify"], true, true);
        let view = json!({"status": "answered", "choice_ids": ["o1"],
            "choices": [{"id": "o1", "label": "Deploy"}, {"id": "o2", "label": "Notify"}],
            "answer": "Deploy, only after a backup"});
        let Status::Answered(answer) = status(&mixed, &view) else {
            panic!("answered");
        };
        assert_eq!(answer.values.last().unwrap(), "only after a backup");
    }

    #[test]
    fn words_are_taken_only_where_the_question_takes_words() {
        let free = question(&["a", "b"], false, true);
        let view =
            json!({"status": "answered", "answer": "  something else  ", "choice_ids": null});
        assert_eq!(
            status(&free, &view),
            Status::Answered(Answer {
                values: vec!["something else".into()],
                shown: "something else".into(),
                brief: None
            })
        );
        let strict = question(&["a", "b"], false, false);
        assert!(matches!(status(&strict, &view), Status::Closed(_)));
        // Words naming an option are that option, even where words are not taken.
        let named = json!({"status": "answered", "answer": "B"});
        assert_eq!(
            status(&strict, &named),
            Status::Answered(Answer {
                values: vec!["b".into()],
                shown: "2. b".into(),
                brief: Some("option 2".into())
            })
        );
    }

    #[test]
    fn pending_expired_and_cancelled_items() {
        let pair = question(&["Yes", "No"], false, false);
        assert_eq!(
            status(&pair, &json!({"status": "pending"})),
            Status::Pending
        );
        assert_eq!(
            status(&pair, &json!({"status": "expired"})),
            Status::Closed("it is expired".into())
        );
        assert_eq!(
            status(&pair, &json!({"data": {"status": "cancelled"}})),
            Status::Closed("it is cancelled".into())
        );
        assert_eq!(
            request_id(&json!({"data": {"request_id": "huq_abc"}})),
            Some("huq_abc".into())
        );
        assert_eq!(request_id(&json!({"request_id": ""})), None);
    }

    #[test]
    fn one_route_files_reads_and_cancels() {
        assert_eq!(
            route("ws 1"),
            "/workspaces/ws%201/messaging/owner-questions"
        );
        assert_eq!(read_body("huq_1"), json!({"request_id": "huq_1"}));
        assert_eq!(
            cancel_body("huq_1"),
            json!({"request_id": "huq_1", "cancel": true})
        );
    }
}
