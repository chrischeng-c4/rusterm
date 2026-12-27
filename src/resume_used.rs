//! When a conversation was used last (#376): the time of the last prompt or
//! answer that its transcript records. The last write does not say that, as
//! Claude Code also writes when it ends. Only the time is taken from the file:
//! nothing of its content is kept or logged.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

/// How much of the end of a transcript is looked at first.
const FIRST: u64 = 64 * 1024;
/// And at the most, over all parts of one conversation.
const MOST: u64 = 4 * 1024 * 1024;
/// How long the look for one conversation takes at the most. A read that does
/// not return is not cut off by this, as for the other reads of the thread.
const LONGEST: Duration = Duration::from_millis(250);

/// What may still be read for one conversation.
pub(super) struct Budget {
    bytes: u64,
    until: Instant,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self {
            bytes: MOST + MOST / 3 + FIRST,
            until: Instant::now() + LONGEST,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    r#type: String,
    timestamp: Option<String>,
    #[serde(default)]
    is_sidechain: bool,
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    is_compact_summary: bool,
    #[serde(default)]
    is_api_error_message: bool,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    model: Option<String>,
    content: Option<Value>,
}

/// The time of the line, when it is a prompt of the user or an answer of the
/// model. What Claude Code writes by itself is neither.
fn said_at(line: &[u8]) -> Option<SystemTime> {
    let entry: Entry = serde_json::from_slice(line).ok()?;
    if entry.is_sidechain || entry.is_meta || entry.is_compact_summary || entry.is_api_error_message
    {
        return None;
    }
    let message = entry.message?;
    let content = message.content?;
    match entry.r#type.as_str() {
        // Not a message that Claude Code made up, for example at a resume.
        "assistant" if message.model.as_deref() != Some("<synthetic>") => {}
        "user" if typed(&content) => {}
        _ => return None,
    }
    time(entry.timestamp.as_deref()?)
}

/// Whether a `user` entry is a prompt: not the result of a tool, a command of
/// Claude Code itself or the note that a turn was cut off.
fn typed(content: &Value) -> bool {
    let own = |text: &str| {
        [
            "<command-name>",
            "<command-message>",
            "<local-command-",
            "[Request interrupted by user",
            "<task-notification>",
            "<system-reminder>",
            "<cross-session-message",
            "Another Claude session sent a message:",
            "[SYSTEM NOTIFICATION",
            "<teammate-message",
            "<bash-stdout>",
            "<bash-stderr>",
        ]
        .iter()
        .any(|start| text.starts_with(start))
    };
    match content {
        Value::String(text) => !own(text),
        Value::Array(blocks) => blocks.iter().any(|block| match block["type"].as_str() {
            Some("tool_result") => false,
            Some("text") => !block["text"].as_str().is_some_and(own),
            _ => true,
        }),
        _ => false,
    }
}

/// `2026-12-20T10:00:00.123Z`, as Claude Code writes it.
fn time(text: &str) -> Option<SystemTime> {
    let text = text.strip_suffix('Z')?;
    let (date, clock) = text.split_once('T')?;
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, "0"));
    let number = |part: &str| -> Option<u64> {
        let digits = part.bytes().all(|b| b.is_ascii_digit()) && part.len() <= 9;
        digits.then(|| part.parse().ok()).flatten()
    };
    let mut date = date.split('-').map(number);
    let mut clock = clock.split(':').map(number);
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if date.next().is_some() || clock.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days from 1970-01-01, with the year counted from March.
    let year = if month <= 2 { year - 1 } else { year };
    let of_era = year % 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = year / 400 * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
    let nanos = number(fraction)? * 10_u64.pow(9 - u32::try_from(fraction.len()).ok()?);
    Some(UNIX_EPOCH + Duration::new(seconds, u32::try_from(nanos).ok()?))
}

/// The time of the last prompt or answer of the transcript at `path`, as far
/// as its end and `budget` say.
pub(super) fn last_said(path: &Path, budget: &mut Budget) -> Option<SystemTime> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok().filter(|found| found.is_file())?.len();
    // Where what was looked at begins.
    let mut seen = length;
    let mut window = FIRST;
    // The beginning of a line whose start is further up.
    let mut rest = Vec::new();
    while seen > 0 && budget.bytes > 0 && Instant::now() < budget.until {
        let size = window.min(seen).min(budget.bytes);
        seen -= size;
        budget.bytes -= size;
        file.seek(SeekFrom::Start(seen)).ok()?;
        let mut bytes = Vec::new();
        (&mut file).take(size).read_to_end(&mut bytes).ok()?;
        #[cfg(test)]
        super::test::count(bytes.len());
        bytes.append(&mut rest);
        let mut lines = bytes.split(|&b| b == b'\n');
        let first = if seen > 0 { lines.next() } else { None };
        for line in lines.rev() {
            if let Some(at) = said_at(line) {
                return Some(at);
            }
            if Instant::now() >= budget.until {
                return None;
            }
        }
        rest = first.map(<[u8]>::to_vec).unwrap_or_default();
        window *= 4;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_time_as_claude_code_writes_it() {
        let at =
            |seconds, millis: u32| Some(UNIX_EPOCH + Duration::new(seconds, millis * 1_000_000));
        assert_eq!(time("1970-01-01T00:00:00Z"), at(0, 0));
        assert_eq!(time("2000-03-01T00:00:00.000Z"), at(951_868_800, 0));
        assert_eq!(time("2024-02-29T23:59:59.5Z"), at(1_709_251_199, 500));
        assert_eq!(time("2026-12-27T10:20:30.123Z"), at(1_798_366_830, 123));
        for no in [
            "",
            "2026-12-27",
            "2026-12-27T10:20:30",
            "2026-13-01T00:00:00Z",
            "x",
        ] {
            assert_eq!(time(no), None, "{no}");
        }
    }
}
