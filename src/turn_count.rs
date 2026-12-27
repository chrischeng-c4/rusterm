//! Counts what made the thread of the window work, by cause (#467). The record
//! of slow moments sees each turn; this adds them up, and writes a line now and
//! then. What is in it: `docs/slow-record.md`.
//!
//! Only numbers, and names from [`CAUSES`].

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use objc2_app_kit::NSEventType;
use serde_json::{json, Map, Value};

/// How long one line covers.
const EVERY: Duration = Duration::from_secs(300);

/// The key code of V.
const KEY_V: u16 = 9;

/// What can make the thread work: the names of `redraws::arrived`, those that
/// `came` hears, those of [`of_event`], and [`OF_PARTS`].
const CAUSES: &[&str] = &[
    "shown tab",
    "hidden tab",
    "closed tab",
    "system metrics",
    "elapsed time",
    "changed files",
    "transcripts",
    "pull request",
    "control command",
    "answer",
    "telemetry",
    "hive",
    "context",
    "telemetry history",
    "start facts",
    "notice",
    "sign in",
    "update",
    "rush version",
    "resume",
    "stop check",
    "profile",
    "pointer move",
    "click",
    "wheel",
    "key",
    "key up",
    "shortcut",
    "paste",
    "modifier key",
    "system event",
    "start of a tab",
    "open window",
    "other",
];

/// The causes that a part of a turn of the same name is.
const OF_PARTS: [&str; 3] = ["key", "start of a tab", "open window"];

#[derive(Clone, Copy, Default)]
struct Sum {
    turns: u64,
    /// Those of them that built the view.
    views: u64,
    /// The processor time of the thread in them.
    ran: Duration,
}

pub(crate) struct Count {
    every: Duration,
    /// When the line began, and how long the thread had run until then.
    began: Instant,
    had_run: Duration,
    /// The causes of this turn, one bit for each.
    now: u64,
    /// How often each cause came.
    values: [u64; CAUSES.len()],
    /// The turns, by all the causes that they had.
    turns: BTreeMap<u64, Sum>,
    unseen: u64,
}

impl Count {
    pub(crate) fn new(had_run: Duration) -> Self {
        Self::since(Instant::now(), had_run)
    }

    /// A line that began at `began`, when the thread had run for `had_run`.
    pub(crate) fn since(began: Instant, had_run: Duration) -> Self {
        Self {
            every: EVERY,
            began,
            had_run,
            now: 0,
            values: [0; CAUSES.len()],
            turns: BTreeMap::new(),
            unseen: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn every(&mut self, every: Duration) {
        self.every = every;
    }

    pub(crate) fn turn_begins(&mut self) {
        self.now = 0;
    }

    /// Something of `cause` came.
    pub(crate) fn came(&mut self, cause: &str) {
        let place = place(cause);
        self.values[place] += 1;
        self.now |= 1 << place;
    }

    /// A turn ended in which the thread ran for `ran`, with these parts.
    pub(crate) fn turn_ends(&mut self, parts: &[(&str, Duration)], ran: Duration, unseen: bool) {
        let has = |name: &str| parts.iter().any(|(part, _)| *part == name);
        for name in OF_PARTS {
            // Not once more when it came by another way too.
            if has(name) && self.now & (1 << place(name)) == 0 {
                self.came(name);
            }
        }
        let causes = std::mem::take(&mut self.now);
        let sum = self.turns.entry(causes).or_default();
        sum.turns += 1;
        sum.views += u64::from(has("view"));
        sum.ran += ran;
        self.unseen += u64::from(unseen);
    }

    pub(crate) fn is_due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.began) >= self.every
    }

    /// The line so far, without the time of day. A new one begins.
    pub(crate) fn take(&mut self, now: Instant, has_run: Duration) -> Map<String, Value> {
        let ms = |time: Duration| (time.as_secs_f64() * 10_000.).round() / 10.;
        let turns = self.turns.iter().map(|(&causes, sum)| {
            let sum = json!([sum.turns, sum.views, ms(sum.ran)]);
            (names(causes), sum)
        });
        let values = CAUSES.iter().zip(self.values);
        let values = values.filter(|(_, n)| *n > 0);
        let values = values.map(|(&name, n)| (name.to_owned(), json!(n)));
        let line = [
            (
                "s",
                json!(now.saturating_duration_since(self.began).as_secs()),
            ),
            ("thread", json!(ms(has_run.saturating_sub(self.had_run)))),
            ("unseen", json!(self.unseen)),
            ("values", Value::Object(values.collect())),
            ("turns", Value::Object(turns.collect())),
        ];
        let line = line.into_iter();
        let line = line.map(|(name, value)| (name.to_owned(), value)).collect();
        let (every, causes) = (self.every, self.now);
        *self = Self::new(has_run);
        (self.every, self.began, self.now) = (every, now, causes);
        line
    }
}

/// The cause that an event of AppKit is. `command` says whether ⌘ was down
/// and `code` which key, both only of a key.
pub(crate) fn of_event(kind: NSEventType, command: bool, code: u16) -> &'static str {
    match kind {
        NSEventType::MouseMoved
        | NSEventType::LeftMouseDragged
        | NSEventType::RightMouseDragged
        | NSEventType::OtherMouseDragged
        | NSEventType::MouseEntered
        | NSEventType::MouseExited => "pointer move",
        NSEventType::LeftMouseDown
        | NSEventType::LeftMouseUp
        | NSEventType::RightMouseDown
        | NSEventType::RightMouseUp
        | NSEventType::OtherMouseDown
        | NSEventType::OtherMouseUp
        | NSEventType::Pressure => "click",
        NSEventType::ScrollWheel
        | NSEventType::Magnify
        | NSEventType::SmartMagnify
        | NSEventType::Swipe
        | NSEventType::Rotate
        | NSEventType::BeginGesture
        | NSEventType::EndGesture
        | NSEventType::Gesture => "wheel",
        NSEventType::KeyDown if !command => "key",
        NSEventType::KeyDown if code == KEY_V => "paste",
        NSEventType::KeyDown => "shortcut",
        NSEventType::KeyUp => "key up",
        NSEventType::FlagsChanged => "modifier key",
        _ => "system event",
    }
}

fn place(cause: &str) -> usize {
    let other = CAUSES.len() - 1;
    CAUSES
        .iter()
        .position(|name| *name == cause)
        .unwrap_or(other)
}

fn names(causes: u64) -> String {
    let names = CAUSES.iter().enumerate();
    let names = names.filter(|(place, _)| causes & (1 << place) != 0);
    let names: Vec<&str> = names.map(|(_, &name)| name).collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(" + ")
    }
}
