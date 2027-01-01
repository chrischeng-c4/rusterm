//! A question of an agent that the window shows below the terminal (#466).
//! This module has what a question is and the two ways in; `client` asks,
//! `held` keeps the connection in the window's control server, `window` keeps
//! the questions and `panel` draws them. No text of a question or an answer is
//! written to a log or a file.

pub(crate) mod client;
pub(crate) mod held;
pub(crate) mod hook;
pub(crate) mod mcp;
mod once;
pub(crate) mod panel;
pub(crate) mod window;

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::names::{APP, CLI};

/// The method of the control socket.
pub(crate) const METHOD: &str = "ask.user";
/// What the window sends to itself when the caller of a question left.
pub(crate) const LEFT: &str = "ask.left";
/// What the server tells the window after writing `asked_back` or `stopped` to the socket (#537).
pub(crate) const SENT: &str = "ask.sent";
/// The MCP tool.
pub(crate) const TOOL: &str = "rusterm_ask_user";

const QUESTIONS: std::ops::RangeInclusive<usize> = 1..=4;
const OPTIONS: std::ops::RangeInclusive<usize> = 2..=4;
const NAME: usize = 20;
const QUESTION: usize = 300;
const LABEL: usize = 60;
const DESCRIPTION: usize = 200;
/// Claude Code writes longer ones for its own tool than an agent is told to
/// write for ours (#469).
const HOOK_QUESTION: usize = 600;
const HOOK_DESCRIPTION: usize = 300;
/// The field of a request that says the hook asks.
pub(crate) const HOOK: &str = "hook";
pub(crate) const OWN: usize = 2000;
const NO_WIDTH: usize = 8;
/// The most that a command reads from its input.
pub(crate) const INPUT: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Question {
    pub name: String,
    pub text: String,
    pub multiple: bool,
    pub options: Vec<Choice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Choice {
    pub label: String,
    pub description: Option<String>,
    pub recommended: bool,
}

/// The questions of a request, or which field breaks which rule.
pub(crate) fn parse(input: &Value) -> Result<Vec<Question>, String> {
    parse_to(input)?;
    parse_within(input, QUESTION, DESCRIPTION, true)
}

/// Validates the optional `to` field of a request (`rusterm ask --to` or MCP `to`).
pub(crate) fn parse_to(input: &Value) -> Result<Option<String>, String> {
    let Some(object) = input.as_object() else {
        return Err("the request must be an object".to_owned());
    };
    match object.get("to") {
        None | Some(Value::Null) => Ok(None),
        Some(_) => Ok(Some(text(object, "to", "the request", 256, false)?)),
    }
}

/// The same for a request of the hook of an agent's own tool.
pub(crate) fn parse_hook(input: &Value) -> Result<Vec<Question>, String> {
    parse_within(input, HOOK_QUESTION, HOOK_DESCRIPTION, false)
}

fn parse_within(
    input: &Value,
    asks: usize,
    about: usize,
    allow_to: bool,
) -> Result<Vec<Question>, String> {
    let allowed: &[&str] = match allow_to {
        true => &["questions", "to"],
        false => &["questions"],
    };
    let input = object(input, "the request", allowed)?;
    let questions = array(input, "questions", "questions", QUESTIONS)?;
    let mut all: Vec<Question> = Vec::new();
    for (at, value) in questions.iter().enumerate() {
        let here = format!("questions[{at}]");
        let fields = &["name", "question", "multiple", "options"];
        let one = object(value, &here, fields)?;
        let name = text(one, "name", &here, NAME, false)?;
        if all.iter().any(|other| other.name == name) {
            return Err(format!("{here}.name is the name of an earlier question"));
        }
        let question = text(one, "question", &here, asks, true)?;
        let multiple = flag(one, "multiple", &here)?;
        let mut options: Vec<Choice> = Vec::new();
        for (at, value) in array(one, "options", &format!("{here}.options"), OPTIONS)?
            .iter()
            .enumerate()
        {
            let here = format!("{here}.options[{at}]");
            let fields = &["label", "description", "recommended"];
            let choice = object(value, &here, fields)?;
            let label = text(choice, "label", &here, LABEL, false)?;
            if options.iter().any(|other| other.label == label) {
                return Err(format!("{here}.label is the label of an earlier option"));
            }
            let description = match choice.get("description") {
                None | Some(Value::Null) => None,
                Some(_) => Some(text(choice, "description", &here, about, true)?),
            };
            let recommended = flag(choice, "recommended", &here)?;
            if recommended && options.iter().any(|other| other.recommended) {
                return Err(format!(
                    "{here}.recommended: at most one option of a question is recommended"
                ));
            }
            options.push(Choice {
                label,
                description,
                recommended,
            });
        }
        all.push(Question {
            name,
            text: question,
            multiple,
            options,
        });
    }
    Ok(all)
}

fn object<'a>(
    value: &'a Value,
    here: &str,
    fields: &[&str],
) -> Result<&'a Map<String, Value>, String> {
    let Some(object) = value.as_object() else {
        return Err(format!("{here} must be an object"));
    };
    match object.keys().find(|key| !fields.contains(&key.as_str())) {
        // A name that somebody else wrote is not repeated as it is.
        Some(key) => Err(format!(
            "{here} has the unknown field {}",
            key.chars()
                .take(40)
                .flat_map(char::escape_debug)
                .collect::<String>()
        )),
        None => Ok(object),
    }
}

fn array<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    here: &str,
    count: std::ops::RangeInclusive<usize>,
) -> Result<&'a Vec<Value>, String> {
    let list = object.get(key).and_then(Value::as_array);
    list.filter(|list| count.contains(&list.len()))
        .ok_or_else(|| {
            format!(
                "{here} must be a list of {} to {}",
                count.start(),
                count.end()
            )
        })
}

fn flag(object: &Map<String, Value>, key: &str, here: &str) -> Result<bool, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(format!("{here}.{key} must be true or false")),
    }
}

/// A text that can be shown as it is. With `breaks`, a line break is a blank.
fn text(
    object: &Map<String, Value>,
    key: &str,
    here: &str,
    most: usize,
    breaks: bool,
) -> Result<String, String> {
    let here = format!("{here}.{key}");
    let Some(raw) = object.get(key).and_then(Value::as_str) else {
        return Err(format!("{here} must be a text"));
    };
    let raw = match breaks {
        true => blanks(raw),
        false => raw.to_owned(),
    };
    let text = raw.trim();
    if text.is_empty() {
        return Err(format!("{here} is empty"));
    }
    if text.chars().count() > most {
        return Err(format!("{here} has more than {most} characters"));
    }
    if let Some(bad) = text.chars().find(|c| is_refused(*c)) {
        return Err(format!(
            "{here} has the character U+{:04X}, which is not shown",
            u32::from(bad)
        ));
    }
    let mut run = 0;
    for c in text.chars() {
        run = match unicode_width::UnicodeWidthChar::width(c) {
            Some(0) => run + 1,
            _ => 0,
        };
        if run > NO_WIDTH {
            return Err(format!(
                "{here} has more than {NO_WIDTH} characters of no width in a row"
            ));
        }
    }
    Ok(text.to_owned())
}

/// Line breaks and tabs as one blank each.
pub(crate) fn blanks(raw: &str) -> String {
    raw.replace("\r\n", " ")
        .replace(['\n', '\r', '\t', '\u{2028}', '\u{2029}'], " ")
}

/// Control characters and those that turn the direction of a text.
pub(crate) fn is_refused(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The instruction returned with `asked_back` (measured in #557, 3/3).
pub(crate) const ASKED_BACK_NEXT: &str =
    "The user has not decided yet. Answer this in a few sentences, then ask again with the same tool. This is no answer and no approval.";
/// The instruction returned with `stopped` (text 2 measured in #557, 3/3).
pub(crate) const STOPPED_NEXT: &str =
    "The user closed the question and wants you to stop. Do not decide by yourself, do not go on with other work, do not ask the question again (not even in plain text), and do not list or offer the options again. Reply with one short sentence saying you stopped and are waiting for the next message, then end your turn.";

/// Cleans free text entered by the user using the same rules and 2000-char limit as own answers.
pub(crate) fn clean_user_text(raw: &str) -> String {
    let text = blanks(raw);
    text.chars().filter(|c| !is_refused(*c)).take(OWN).collect()
}

pub(crate) fn not_answered(reason: &str) -> Value {
    json!({ "result": "not_answered", "reason": reason })
}

pub(crate) fn stopped() -> Value {
    json!({ "result": "not_answered", "reason": "stopped", "next": STOPPED_NEXT })
}

pub(crate) fn asked_back(name: Option<&str>, message: &str) -> Value {
    match name {
        Some(name) => json!({
            "result": "asked_back",
            "name": name,
            "message": message,
            "next": ASKED_BACK_NEXT,
        }),
        None => json!({
            "result": "asked_back",
            "message": message,
            "next": ASKED_BACK_NEXT,
        }),
    }
}

/// The text of the MCP tool, and what it takes.
pub(crate) fn tool_definition() -> Value {
    let option = json!({
        "type": "object",
        "properties": {
            "label": {"type": "string", "description": "Up to 60 characters. No two equal."},
            "description": {"type": "string", "description": "What the choice means. Up to 200 characters."},
            "recommended": {"type": "boolean", "description": "At most one option of a question."},
        },
        "required": ["label"],
        "additionalProperties": false,
    });
    let question = json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "A short name of the question, up to 20 characters."},
            "question": {"type": "string", "description": "Up to 300 characters."},
            "multiple": {"type": "boolean", "description": "Several options can be chosen."},
            "options": {"type": "array", "items": option, "minItems": 2, "maxItems": 4},
        },
        "required": ["name", "question", "options"],
        "additionalProperties": false,
    });
    json!({
        "name": TOOL,
        "description": format!(
            "Asks the user 1 to 4 questions of choices in the Tab Inspector's Questions section \
             of the {APP} window, and waits for the answer. The user can always write an own \
             answer. Only for decisions that are the user's: never ask for a permission with it, \
             and an answer is never the approval of a command or of anything a permission is \
             needed for. The answer can take long. If this call moves to the background, go on \
             with other work only: Do not decide the question by yourself while it waits. A \
             result asked_back means the user wants an explanation first: answer in a few \
             sentences and ask again with the same tool. A result not_answered with reason \
             stopped means the user closed the question and wants you to end your turn and wait. \
             Both asked_back and not_answered are no answer and no approval. If the tool says \
             that it cannot tell the tab, run `{CLI} ask` in the shell with the same JSON on stdin."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "questions": {"type": "array", "items": question, "minItems": 1, "maxItems": 4},
                "to": {"type": "string", "description": "Optional target tab. Accepted only when it names this workspace's live console tab."},
            },
            "required": ["questions"],
            "additionalProperties": false,
        },
    })
}

/// `rusterm ask`: the question on stdin, the answer on stdout.
pub(crate) fn run_cli(
    socket: &Path,
    take: Option<Duration>,
    to: Option<String>,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    let answer = (|| {
        let mut input = String::new();
        stdin
            .take(INPUT + 1)
            .read_to_string(&mut input)
            .map_err(|error| format!("cannot read the question: {error}"))?;
        if input.len() as u64 > INPUT {
            return Err(format!("the request has more than {INPUT} bytes"));
        }
        let mut input: Value = serde_json::from_str(&input)
            .map_err(|error| format!("the request is not JSON: {error}"))?;
        if let Some(target) = to {
            let Some(obj) = input.as_object_mut() else {
                return Err("the request must be an object".to_owned());
            };
            obj.insert("to".into(), target.into());
        }
        let patience = crate::control::limits().caller;
        let cancel = client::Cancel::default();
        client::ask(
            socket,
            &input,
            patience,
            take,
            &cancel,
            client::Asker::Command,
        )
    })();
    match answer {
        Ok(Some(answer)) => match writeln!(stdout, "{answer}") {
            Ok(()) => 0,
            Err(_) => 1,
        },
        // Nothing cancels a command but its end.
        Ok(None) => 1,
        Err(why) => {
            let _ = writeln!(stderr, "{CLI} ask: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// The start text sends an agent to this example (`rusterm help agent`).
    #[test]
    fn the_example_of_the_agent_help_is_a_question_that_is_taken() {
        let guide = include_str!("../docs/agent-guide.md");
        let (_, after) = guide
            .split_once("rusterm ask <<'JSON'\n")
            .expect("an example");
        let (example, _) = after.split_once("\nJSON").expect("its end");
        let example: Value = serde_json::from_str(example).expect("JSON");
        super::parse(&example).expect("a question");
    }

    #[test]
    fn tool_definition_exposes_optional_to_field() {
        let def = super::tool_definition();
        let props = def["inputSchema"]["properties"].as_object().expect("props");
        assert_eq!(props["to"]["type"], "string");
        let req = def["inputSchema"]["required"].as_array().expect("required");
        assert!(!req.iter().any(|v| v == "to"), "to must be optional");
    }

    #[test]
    fn parse_allows_optional_to_and_rejects_bad_to() {
        let mut ok = serde_json::json!({
            "questions": [{
                "name": "Q",
                "question": "Pick one?",
                "options": [{"label": "A"}, {"label": "B"}]
            }],
            "to": "console"
        });
        assert_eq!(super::parse_to(&ok).unwrap().as_deref(), Some("console"));
        super::parse(&ok).expect("valid request with optional to");

        ok["to"] = serde_json::json!("   ");
        assert!(super::parse_to(&ok).is_err());
        assert!(super::parse(&ok).is_err());

        ok["to"] = serde_json::json!("bad\nline");
        assert!(super::parse_to(&ok).is_err());

        ok["extra"] = serde_json::json!(true);
        ok["to"] = serde_json::json!("console");
        assert!(super::parse(&ok).is_err());
    }

    #[test]
    fn tool_definition_describes_inspector_and_both_new_results() {
        let def = super::tool_definition();
        let desc = def["description"].as_str().expect("description");
        assert!(
            !desc.contains("below the terminal"),
            "description still says below the terminal: {desc}"
        );
        assert!(desc.contains("Tab Inspector"), "{desc}");
        assert!(desc.contains("asked_back"), "{desc}");
        assert!(desc.contains("stopped"), "{desc}");
        assert!(desc.contains("no answer and no approval"), "{desc}");
    }

    #[test]
    fn existing_not_answered_results_are_unchanged() {
        assert_eq!(
            super::not_answered("timeout"),
            serde_json::json!({ "result": "not_answered", "reason": "timeout" })
        );
        assert_eq!(
            super::not_answered("tab_closed"),
            serde_json::json!({ "result": "not_answered", "reason": "tab_closed" })
        );
    }
}
