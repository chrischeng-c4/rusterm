//! Of the two conversations of a tab, the one that was used last is resumed
//! (#376): what counts is the last prompt or answer in the transcript, and not
//! the last write, which Claude Code also makes when it ends.

use super::tests::{age, both, first, ids, launched, tab, Home};
use serde_json::{json, Value};

/// An entry of the type `kind` of the minute `minute`, with what `more` adds.
fn entry(kind: &str, minute: u32, more: Value) -> String {
    let mut entry = json!({
        "type": kind,
        "timestamp": format!("2026-12-20T10:{minute:02}:00.000Z"),
    });
    for (key, value) in more.as_object().unwrap() {
        entry[key] = value.clone();
    }
    entry.to_string()
}

fn prompt(minute: u32) -> String {
    entry("user", minute, json!({"message": {"content": "hi"}}))
}

fn answer(minute: u32) -> String {
    let content = json!([{"type": "text", "text": "hi"}]);
    let message = json!({"model": "claude-opus-5-5", "content": content});
    entry("assistant", minute, json!({ "message": message }))
}

/// Writes the conversations `own` and `other`, each `seconds` ago.
fn write(home: &Home, id: &str, lines: &[String], seconds: u64) {
    age(&home.write("default", id, lines), seconds);
}

/// The conversation that a tab with the own `own` and the waiting `other` gets.
fn resumed() -> String {
    let shown = launched(vec![tab(Some("own"), Some("other"))]);
    let (claude, waiting) = ids(first(&shown));
    let claude = claude.expect("one is resumed");
    let lost = if claude == "own" { "other" } else { "own" };
    assert_eq!(waiting.as_deref(), Some(lost), "the other one waits");
    claude
}

#[test]
fn the_one_that_was_used_last_is_resumed_whatever_ended_last() {
    let home = Home::new();
    write(&home, "own", &[prompt(20), answer(21)], 600);
    write(&home, "other", &[prompt(10), answer(11)], 120);
    assert_eq!(resumed(), "own");
    let shown = launched(vec![tab(Some("other"), Some("own"))]);
    assert_eq!(ids(first(&shown)), both(Some("own"), Some("other")));
}

/// What Claude Code writes by itself is no use of a conversation.
#[test]
fn only_what_the_user_or_claude_said_counts() {
    let text = |text: &str| json!({"message": {"content": text}});
    let result = json!([{"type": "tool_result", "content": "done"}]);
    let synthetic = json!({"model": "<synthetic>", "content": [{"type": "text", "text": "x"}]});
    let noise = [
        entry("system", 30, json!({"subtype": "local_command"})),
        entry("queue-operation", 30, json!({"operation": "enqueue"})),
        entry("attachment", 30, json!({})),
        entry("summary", 30, json!({"summary": "x"})),
        entry("progress", 30, json!({})),
        entry(
            "user",
            30,
            json!({"isMeta": true, "message": {"content": "x"}}),
        ),
        entry(
            "user",
            30,
            json!({"isSidechain": true, "message": {"content": "x"}}),
        ),
        entry(
            "assistant",
            30,
            json!({"isSidechain": true, "message": {"content": "x"}}),
        ),
        entry(
            "user",
            30,
            json!({"isCompactSummary": true, "message": {"content": "x"}}),
        ),
        entry("user", 30, text("<command-name>/exit</command-name>")),
        entry("user", 30, text("<command-message>exit</command-message>")),
        entry(
            "user",
            30,
            text("<local-command-stdout>Bye!</local-command-stdout>"),
        ),
        entry(
            "user",
            30,
            text("<local-command-caveat>x</local-command-caveat>"),
        ),
        entry("user", 30, text("[Request interrupted by user]")),
        entry("user", 30, text("<task-notification>x</task-notification>")),
        entry("user", 30, text("<system-reminder>x</system-reminder>")),
        entry("user", 30, text("<cross-session-message from=\"x\">y")),
        entry(
            "user",
            30,
            text("Another Claude session sent a message:\nx"),
        ),
        entry(
            "user",
            30,
            text("[SYSTEM NOTIFICATION - NOT USER INPUT]\nx"),
        ),
        entry("user", 30, text("<teammate-message teammate_id=\"a\">x")),
        entry("user", 30, text("<bash-stdout>x</bash-stdout>")),
        entry("user", 30, text("<bash-stderr>x</bash-stderr>")),
        entry("user", 30, json!({"message": {"content": result}})),
        entry("assistant", 30, json!({ "message": synthetic })),
        entry(
            "assistant",
            30,
            json!({"isApiErrorMessage": true, "message": {"content": "x"}}),
        ),
    ];
    for one in noise {
        let home = Home::new();
        write(&home, "own", &[prompt(20)], 600);
        write(&home, "other", &[prompt(10), one.clone()], 120);
        assert_eq!(resumed(), "own", "{one}");
    }
}

/// A prompt with a picture or a file is a list of blocks.
#[test]
fn a_prompt_of_blocks_counts_as_one() {
    let blocks = json!([{"type": "image"}, {"type": "text", "text": "hi"}]);
    let home = Home::new();
    write(&home, "own", &[prompt(20)], 120);
    let other = entry("user", 30, json!({"message": {"content": blocks}}));
    write(&home, "other", &[other], 600);
    assert_eq!(resumed(), "other");
}

/// A line that is still being written says nothing.
#[test]
fn a_line_that_is_not_whole_is_passed_over() {
    let home = Home::new();
    write(&home, "own", &[prompt(20)], 600);
    let half = prompt(30)[..40].to_owned();
    write(&home, "other", &[prompt(10), half], 120);
    assert_eq!(resumed(), "own");
}

/// Without a time, the last write counts, as before.
#[test]
fn without_a_time_the_last_write_counts() {
    let none = r#"{"type":"user","message":{"content":"hi"}}"#.to_owned();
    let home = Home::new();
    write(&home, "own", std::slice::from_ref(&none), 600);
    write(&home, "other", std::slice::from_ref(&none), 120);
    assert_eq!(resumed(), "other");
    // One has a time, and the last write of the other one is later.
    write(&home, "own", &[prompt(20)], 600);
    assert_eq!(resumed(), "other");
}

#[test]
fn of_two_that_were_used_at_once_the_own_one_is_resumed() {
    let home = Home::new();
    write(&home, "own", &[prompt(20)], 600);
    write(&home, "other", &[prompt(20)], 120);
    assert_eq!(resumed(), "own");
}

/// A conversation that went on under another id, where nothing was said yet.
#[test]
fn the_time_of_an_earlier_part_counts_when_the_end_has_none() {
    let home = Home::new();
    let moved = super::tests::moved("own", "own-2");
    write(&home, "own", &[prompt(20), moved], 600);
    let title = entry("custom-title", 40, json!({"customTitle": "x"}));
    write(&home, "own-2", &[title], 600);
    write(&home, "other", &[prompt(10)], 120);
    let shown = launched(vec![tab(Some("own"), Some("other"))]);
    assert_eq!(ids(first(&shown)), both(Some("own-2"), Some("other")));
}

/// The end of a very large file is read, and no more of it.
#[test]
fn a_very_large_transcript_is_read_only_at_its_end() {
    let home = Home::new();
    let filler = entry("progress", 30, json!({"data": "x".repeat(1024)}));
    // Times after any last write here, so that the own one would win if its
    // prompt were read, and loses with its last write.
    let late = |minute| prompt(minute).replace("2026-", "2099-");
    let mut lines = vec![late(59)];
    lines.extend(std::iter::repeat_n(filler, 8 * 1024));
    write(&home, "own", &lines, 600);
    write(&home, "other", &[late(10)], 120);
    super::test::READ.with(|read| read.set(0));
    // Its prompt is too far from the end: the last write counts.
    assert_eq!(resumed(), "other");
    let read = super::test::READ.with(std::cell::Cell::get);
    assert!(read > 0 && read < 7 * 1024 * 1024, "{read}");
}
