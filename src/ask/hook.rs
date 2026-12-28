//! The hook of Claude Code's own `AskUserQuestion` (#469): the question is shown
//! in the window, and the answer goes back through the hook. Whenever that
//! cannot be done, the hook says nothing, and Claude Code asks on its own
//! screen. It never allows another tool.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::client;
use crate::names::var;
use crate::terminal::SpawnOptions;

/// The program that the script of the hook runs, in the environment of a tab.
const PROGRAM: &str = var!("ASK_HOOK");
const TOOL: &str = "AskUserQuestion";
/// Before the 600 s of the hook in `plugin/hooks/hooks.json`.
const TAKE: Duration = Duration::from_secs(590);

/// Names the program of the hook in a new tab, or takes away what this process
/// inherited.
pub(crate) fn offer(options: &mut SpawnOptions, on: bool) {
    let exe = on.then(|| std::env::current_exe().ok()).flatten();
    match exe {
        Some(exe) => options.env.push((PROGRAM.into(), exe.into())),
        None => options.env_remove.push(PROGRAM.into()),
    }
}

/// `ask-hook claude [--timeout SECONDS]`. It ends with 0 whatever happens.
pub(crate) fn run(
    socket: &Path,
    args: &[String],
    stdin: &mut impl Read,
    stdout: &mut impl Write,
) -> i32 {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let take = match args.as_slice() {
        ["claude"] => Some(TAKE),
        ["claude", "--timeout", seconds] => seconds.parse().ok().map(Duration::from_secs),
        _ => None,
    };
    let mut input = String::new();
    let read = stdin.take(super::INPUT + 1).read_to_string(&mut input);
    if let (Some(take), Ok(_)) = (take, read) {
        if let Some(said) = answer(socket, take, &input) {
            let _ = writeln!(stdout, "{said}");
        }
    }
    0
}

/// What the hook says, when the user answered in the window.
fn answer(socket: &Path, take: Duration, input: &str) -> Option<Value> {
    // A script that was killed before the program could look left it to the
    // first process of the system: nobody would get the answer.
    let parent = std::os::unix::process::parent_id();
    if parent == 1 {
        return None;
    }
    let input: Value = serde_json::from_str(input).ok()?;
    if input["tool_name"] != TOOL {
        return None;
    }
    let tool = &input["tool_input"];
    let request = request(tool)?;
    let patience = crate::control::limits().caller;
    let cancel = client::Cancel::default();
    end_with_the_parent(parent, cancel.clone());
    let answer = client::ask(
        socket,
        &request,
        patience,
        Some(take),
        &cancel,
        client::Asker::Hook,
    )
    .ok()??;
    let answers = answers(&tool["questions"], &answer)?;
    let mut updated = tool.clone();
    updated["answers"] = answers.into();
    Some(json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "allow",
        "updatedInput": updated,
    }}))
}

/// How often the program looks whether the script that started it is there.
const PARENT: Duration = Duration::from_millis(500);

/// Ends the call when the script that waits for the answer is gone: nobody
/// would get it. A signal of Claude Code reaches the script alone, at times.
fn end_with_the_parent(parent: u32, cancel: client::Cancel) {
    // Without a thread the question stays until the hook's time is over.
    let _ = std::thread::Builder::new()
        .name("rusterm-ask-hook".into())
        .spawn(move || {
            while std::os::unix::process::parent_id() == parent {
                std::thread::sleep(PARENT);
            }
            cancel.cancel();
        });
}

/// Whether `value` is an object with no other field than these.
fn only<'a>(value: &'a Value, fields: &[&str]) -> Option<&'a Map<String, Value>> {
    let object = value.as_object()?;
    object
        .keys()
        .all(|key| fields.contains(&key.as_str()))
        .then_some(object)
}

/// The request to the window. `None` for an input with something that the
/// window does not show.
fn request(tool: &Value) -> Option<Value> {
    // `metadata` is for Claude Code itself, and nobody sees it.
    let questions = only(tool, &["questions", "metadata"])?
        .get("questions")?
        .as_array()?;
    let mut names: Vec<String> = Vec::new();
    let mut texts: Vec<&str> = Vec::new();
    let mut all = Vec::new();
    for (at, one) in questions.iter().enumerate() {
        let one = only(one, &["question", "header", "multiSelect", "options"])?;
        let text = one.get("question")?.as_str()?;
        // The answers are told apart by the text of the question.
        if texts.contains(&text) {
            return None;
        }
        texts.push(text);
        let header = one.get("header").and_then(Value::as_str).unwrap_or("");
        let header = match header.trim() {
            "" => "Question",
            header => header,
        };
        let mut name = header.to_owned();
        if names.contains(&name) {
            name = format!("{header} {}", at + 1);
        }
        names.push(name.clone());
        let options = one.get("options")?.as_array()?;
        let options = options
            .iter()
            .map(|option| only(option, &["label", "description"]).cloned())
            .collect::<Option<Vec<_>>>()?;
        let multiple = one.get("multiSelect").cloned().unwrap_or(Value::Null);
        all.push(json!({
            "name": name, "question": text, "multiple": multiple, "options": options,
        }));
    }
    let request = json!({ "questions": all });
    super::parse_hook(&request).ok()?;
    Some(request)
}

/// Claude Code's `answers`: the text of each question, and the chosen labels as
/// Claude Code wrote them, joined with commas.
fn answers(questions: &Value, answer: &Value) -> Option<Map<String, Value>> {
    if answer["result"] != "answered" {
        return None;
    }
    let given = answer["answers"].as_array()?;
    let questions = questions.as_array()?;
    if given.len() != questions.len() {
        return None;
    }
    let mut all = Map::new();
    for (question, given) in questions.iter().zip(given) {
        let mut said = Vec::new();
        for chosen in given["chosen"].as_array()? {
            let label = question["options"]
                .as_array()?
                .iter()
                .filter_map(|option| option["label"].as_str())
                .find(|label| Some(label.trim()) == chosen.as_str())?;
            said.push(label);
        }
        said.extend(given["own"].as_str());
        if said.is_empty() {
            return None;
        }
        all.insert(
            question["question"].as_str()?.to_owned(),
            said.join(",").into(),
        );
    }
    Some(all)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    /// The program gives the question back before Claude Code ends its hook,
    /// which would lose the line in the panel.
    #[test]
    fn the_program_ends_before_the_limit_of_the_hook() {
        let hooks: Value = serde_json::from_str(crate::start_hook::HOOKS).unwrap();
        let limit = hooks["hooks"]["PreToolUse"][0]["hooks"][0]["timeout"]
            .as_u64()
            .expect("a limit");
        assert!(TAKE.as_secs() + 10 <= limit, "{TAKE:?} of {limit} s");
    }

    #[test]
    fn a_tab_gets_the_program_of_the_hook_only_with_the_integration() {
        let offered = |on| {
            let mut options = SpawnOptions::new("/bin/sh", "/");
            offer(&mut options, on);
            (options.env, options.env_remove)
        };
        let name = || OsString::from("RUSTERM_ASK_HOOK");
        let exe = std::env::current_exe().unwrap();
        assert_eq!(
            offered(true),
            (vec![(name(), exe.into_os_string())], Vec::new())
        );
        // Nothing of the tab that this app was started from stays.
        assert_eq!(offered(false), (Vec::new(), vec![name()]));
    }
}
