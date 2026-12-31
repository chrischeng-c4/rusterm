//! The Program Status Protocol, OSC 7501, revision 0.4: a program tells the
//! terminal what it is doing. See
//! <https://www.superlogical.com/rex/docs/build/program-status>.
//!
//! [`Reader`] reads the same bytes as the terminal parser, which drops an
//! OSC it does not know, and [`Records`] holds what the reports of one
//! terminal say. A report comes from any program, so it is not trusted:
//! [`REPLY`] is the only thing that is ever written back.

use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;

/// The answer to the feature detection query. It names no states and no
/// kinds, which means those of revision 0.4.
pub(super) const REPLY: &[u8] = b"\x1b]7501;?\x1b\\";

/// The bytes of one sequence, from OSC through its terminator.
const SEQUENCE_LIMIT: usize = 4096;
const CSI_LIMIT: usize = 32;
const RECORD_LIMIT: usize = 256;
const KEY_LIMIT: usize = 16;
const APP_LIMIT: usize = 32;
const ID_LIMIT: usize = 128;
const SEGMENT_LIMIT: usize = 32;
const DEPTH_LIMIT: usize = 8;
/// Encoded and decoded bytes.
const MESSAGE_LIMIT: (usize, usize) = (2732, 2048);
const TITLE_LIMIT: (usize, usize) = (256, 192);

/// What a program says it does. A later state is more urgent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum State {
    Idle,
    Working,
    Done,
    Error,
    /// It cannot go on until the user does something.
    Blocked,
}

impl State {
    /// Whether the state stays when its program has ended.
    pub(crate) fn is_a_result(self) -> bool {
        matches!(self, State::Done | State::Error)
    }
}

/// Why a program says it is blocked waiting on the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockKind {
    Permission,
    Question,
    Auth,
}

impl BlockKind {
    pub fn label(self) -> &'static str {
        match self {
            BlockKind::Permission => "Permission",
            BlockKind::Question => "Question",
            BlockKind::Auth => "Auth",
        }
    }
}

/// Raw OSC 7501 snapshot for loop delivery gates (never derived from acked UI state).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopStatusSnapshot {
    pub report_seq: u64,
    pub state: Option<State>,
    pub from_ack: bool,
    pub any_working_or_blocked: bool,
    /// Process group (`sender`) and leader start timestamp (`born_us`) when known.
    pub job_id: Option<u32>,
    pub job_generation: Option<u64>,
}

impl LoopStatusSnapshot {
    /// Canonical deliverable-status predicate shared by daemon loop gates and
    /// the PTY I/O guarded-write boundary.
    pub fn check_deliverable(&self) -> Result<(), &'static str> {
        if self.from_ack {
            return Err("ack-synthesized idle is not deliverable");
        }
        if self.any_working_or_blocked {
            return Err("agent or subtask is working or blocked");
        }
        match self.state {
            Some(State::Done | State::Idle) => Ok(()),
            Some(State::Working | State::Blocked | State::Error) | None => {
                Err("raw OSC 7501 state is not deliverable")
            }
        }
    }
}

/// The most urgent record of a terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramStatus {
    pub state: State,
    /// The program's name for itself, its own or that of a parent record.
    pub app: Option<String>,
    /// Optional block kind (`permission`, `question`, `auth`) on the active record.
    pub kind: Option<BlockKind>,
    /// Optional decoded `title` from the active record.
    pub title: Option<String>,
    /// Optional decoded `msg` from the active record.
    pub message: Option<String>,
    /// Optional `progress` percentage (`0..=100`) from the active record.
    pub progress: Option<u8>,
    /// Number of active sub-task (non-root) records tracked for this terminal.
    pub subtasks: usize,
    /// The job that sent the report, by its process group: 0 for the first
    /// program of the terminal. `None` from a `rustermd` of an earlier version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u32>,
}

/// A sequence that matters to the records or keyboard protocol.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Signal {
    /// The feature detection query.
    Query,
    Report(Report),
    /// A shell prompt begins (OSC 133 A).
    Prompt,
    /// A shell prompt ends (OSC 133 B).
    PromptEnd,
    /// A command starts or ends (OSC 133 C and D).
    Command,
    /// A full reset (RIS).
    Reset,
    /// Kitty keyboard protocol query (`CSI ? u`).
    KeyboardQuery,
    /// Kitty keyboard protocol push (`CSI > flags u`).
    KeyboardPush(u8),
    /// Kitty keyboard protocol pop (`CSI < count u`).
    KeyboardPop(usize),
    /// Kitty keyboard protocol set (`CSI = flags [; mode] u`).
    KeyboardSet {
        flags: u8,
        mode: u8,
    },
}

/// A report that is within the limits.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Report {
    /// Empty for the root record.
    id: String,
    /// `None` clears the record and all beneath it.
    state: Option<State>,
    app: Option<String>,
    kind: Option<BlockKind>,
    title: Option<String>,
    message: Option<String>,
    progress: Option<u8>,
}

#[derive(Clone, Copy, Default)]
enum Scan {
    #[default]
    Ground,
    Escape,
    /// An escape sequence with intermediate bytes, which is not RIS.
    Intermediate,
    /// A CSI sequence (`ESC [ ...`).
    Csi,
    Osc,
    /// ESC in an OSC: the first byte of ST, or of another sequence.
    OscEscape,
    /// DCS, SOS, PM or APC: their text is no sequence of its own.
    Text,
    TextEscape,
}

/// Finds the sequences in the output of a program. It keeps its place when
/// a sequence is split over reads, and holds no more than the sequence limit.
#[derive(Default)]
pub(super) struct Reader {
    scan: Scan,
    osc: Vec<u8>,
    too_long: bool,
    csi: Vec<u8>,
    csi_too_long: bool,
}

impl Reader {
    /// Reads up to the end of the next sequence that matters, or all of
    /// `bytes`. Returns how many it read, and that sequence.
    pub fn read(&mut self, bytes: &[u8]) -> (usize, Option<Signal>) {
        for (index, &byte) in bytes.iter().enumerate() {
            if let Some(signal) = self.step(byte) {
                return (index + 1, Some(signal));
            }
        }
        (bytes.len(), None)
    }

    fn step(&mut self, byte: u8) -> Option<Signal> {
        const BEL: u8 = 0x07;
        const CAN: u8 = 0x18;
        const SUB: u8 = 0x1a;
        const ESC: u8 = 0x1b;
        self.scan = match (self.scan, byte) {
            (Scan::Ground, ESC) => Scan::Escape,
            (Scan::Ground, _) => Scan::Ground,
            (Scan::OscEscape, b'\\') => {
                self.scan = Scan::Ground;
                return self.finish(2);
            }
            (Scan::TextEscape, b'\\') => Scan::Ground,
            // Not ST: the string is broken off, and the ESC starts anew.
            (Scan::OscEscape | Scan::TextEscape, _) => {
                self.scan = Scan::Escape;
                return self.step(byte);
            }
            (Scan::Osc, BEL) => {
                self.scan = Scan::Ground;
                return self.finish(1);
            }
            (Scan::Osc, ESC) => Scan::OscEscape,
            (Scan::Text, ESC) => Scan::TextEscape,
            (_, CAN | SUB) => Scan::Ground,
            (Scan::Osc, _) => {
                if self.osc.len() < SEQUENCE_LIMIT {
                    self.osc.push(byte);
                } else {
                    self.too_long = true;
                }
                Scan::Osc
            }
            (Scan::Text, _) => Scan::Text,
            (_, ESC) => Scan::Escape,
            // A control character acts and the sequence goes on.
            (scan, 0x00..=0x1f | 0x7f) => scan,
            (Scan::Escape, b'[') => {
                self.csi.clear();
                self.csi_too_long = false;
                Scan::Csi
            }
            (Scan::Csi, 0x20..=0x3f) => {
                if self.csi.len() < CSI_LIMIT {
                    self.csi.push(byte);
                } else {
                    self.csi_too_long = true;
                }
                Scan::Csi
            }
            (Scan::Csi, 0x40..=0x7e) => {
                self.scan = Scan::Ground;
                if byte == b'u' {
                    return self.finish_csi();
                }
                Scan::Ground
            }
            (Scan::Csi, _) => Scan::Ground,
            (Scan::Escape, b']') => {
                self.osc.clear();
                self.too_long = false;
                Scan::Osc
            }
            (Scan::Escape, b'P' | b'X' | b'^' | b'_') => Scan::Text,
            (Scan::Escape, b'c') => {
                self.scan = Scan::Ground;
                return Some(Signal::Reset);
            }
            (Scan::Escape | Scan::Intermediate, 0x20..=0x2f) => Scan::Intermediate,
            (Scan::Escape | Scan::Intermediate, _) => Scan::Ground,
        };
        None
    }

    /// The OSC ended with a terminator of `terminator` bytes.
    fn finish(&mut self, terminator: usize) -> Option<Signal> {
        // The two bytes of OSC count too.
        if self.too_long || 2 + self.osc.len() + terminator > SEQUENCE_LIMIT {
            return None;
        }
        if let Some(body) = self.osc.strip_prefix(b"7501;") {
            return if body.trim_ascii() == b"?" {
                Some(Signal::Query)
            } else {
                parse(body).map(Signal::Report)
            };
        }
        let mark = self.osc.strip_prefix(b"133;")?;
        match mark {
            [b'A'] | [b'A', b';', ..] => Some(Signal::Prompt),
            [b'B'] | [b'B', b';', ..] => Some(Signal::PromptEnd),
            [b'C' | b'D'] | [b'C' | b'D', b';', ..] => Some(Signal::Command),
            _ => None,
        }
    }

    /// Parse a Kitty keyboard protocol sequence (`CSI ... u`).
    fn finish_csi(&self) -> Option<Signal> {
        if self.csi_too_long {
            return None;
        }
        match self.csi.as_slice() {
            b"?" => Some(Signal::KeyboardQuery),
            [b'>', rest @ ..] => {
                let flags = if rest.is_empty() {
                    0
                } else {
                    parse_decimal_u8(rest)?
                };
                Some(Signal::KeyboardPush(flags))
            }
            [b'<', rest @ ..] => {
                let count = if rest.is_empty() {
                    1
                } else {
                    parse_decimal_usize(rest)?.max(1)
                };
                Some(Signal::KeyboardPop(count))
            }
            [b'=', rest @ ..] => {
                let mut parts = rest.split(|&b| b == b';');
                let flags_part = parts.next()?;
                let flags = if flags_part.is_empty() {
                    0
                } else {
                    parse_decimal_u8(flags_part)?
                };
                let mode = match parts.next() {
                    None | Some([]) => 1,
                    Some(mode_part) => {
                        let m = parse_decimal_u8(mode_part)?;
                        if !(1..=3).contains(&m) {
                            return None;
                        }
                        m
                    }
                };
                if parts.next().is_some() {
                    return None;
                }
                Some(Signal::KeyboardSet { flags, mode })
            }
            _ => None,
        }
    }
}

fn parse_decimal_u8(bytes: &[u8]) -> Option<u8> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value: u16 = 0;
    for &b in bytes {
        value = value.saturating_mul(10).saturating_add(u16::from(b - b'0'));
    }
    Some(value.min(u16::from(u8::MAX)) as u8)
}

fn parse_decimal_usize(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value: usize = 0;
    for &b in bytes {
        value = value
            .saturating_mul(10)
            .saturating_add(usize::from(b - b'0'));
    }
    Some(value)
}

/// The report in `body`, or `None` when it is to be ignored: it breaks a
/// limit, its text is not readable, or it names no state or a bad id.
///
#[cfg(test)]
pub(super) fn parse_for_test(body: &[u8]) -> Option<Report> {
    parse(body)
}

/// A limit holds for each pair, as the limits of the spec say: one that
/// breaks it drops the report, also when a later pair has the same key.
/// All else is judged on the last value of a key, which is the one it has.
fn parse(body: &[u8]) -> Option<Report> {
    let (mut id, mut state, mut app, mut kind) = (None, None, None, None);
    let (mut title, mut message, mut progress) = (None, None, None);
    let (mut message_readable, mut title_readable) = (true, true);
    for pair in body.split(|&byte| byte == b':') {
        let Some(at) = pair.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let key = pair[..at].trim_ascii();
        let value = pair[at + 1..].trim_ascii();
        if key.len() > KEY_LIMIT {
            return None;
        }
        if key.is_empty() || !key.iter().all(u8::is_ascii_lowercase) {
            continue;
        }
        let valid = value
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || b"_.,+/=-".contains(&byte));
        // An id outside the value set is still the id: it must not fall
        // back to the root record.
        if key == b"id" {
            if is_long_id(value) {
                return None;
            }
            id = Some(value);
            continue;
        }
        if !valid {
            continue;
        }
        match key {
            b"state" => state = Some(value),
            b"app" => {
                if value.len() > APP_LIMIT {
                    return None;
                }
                app = name(value);
            }
            b"kind" => {
                kind = match value {
                    b"permission" => Some(BlockKind::Permission),
                    b"question" => Some(BlockKind::Question),
                    b"auth" => Some(BlockKind::Auth),
                    _ => None,
                };
            }
            b"msg" => match decode_text(value, MESSAGE_LIMIT)? {
                Some(text) => {
                    message = Some(text);
                    message_readable = true;
                }
                None => {
                    message = None;
                    message_readable = false;
                }
            },
            b"title" => match decode_text(value, TITLE_LIMIT)? {
                Some(text) => {
                    title = Some(text);
                    title_readable = true;
                }
                None => {
                    title = None;
                    title_readable = false;
                }
            },
            b"progress" => {
                progress = std::str::from_utf8(value)
                    .ok()
                    .and_then(|s| s.parse::<u8>().ok())
                    .filter(|&p| p <= 100);
            }
            _ => {}
        }
    }
    if !message_readable || !title_readable {
        return None;
    }
    let id = match id {
        Some(value) => record_id(value)?,
        None => String::new(),
    };
    let state = match state? {
        b"idle" => Some(State::Idle),
        b"working" => Some(State::Working),
        b"done" => Some(State::Done),
        b"blocked" => Some(State::Blocked),
        b"error" => Some(State::Error),
        b"clear" => None,
        _ => return None,
    };
    Some(Report {
        id,
        state,
        app,
        kind,
        title,
        message,
        progress,
    })
}

/// `value` as a name of `[A-Za-z0-9_.+-]`, or `None` when it is not one.
fn name(value: &[u8]) -> Option<String> {
    let valid = !value.is_empty()
        && value
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte));
    valid.then(|| String::from_utf8_lossy(value).into_owned())
}

fn segments(id: &[u8]) -> impl Iterator<Item = &[u8]> {
    id.split(|&byte| byte == b'/')
}

fn is_long_id(value: &[u8]) -> bool {
    value.len() > ID_LIMIT
        || segments(value).count() > DEPTH_LIMIT
        || segments(value).any(|part| part.len() > SEGMENT_LIMIT)
}

/// `value` as an id, or `None` when it does not match the grammar.
fn record_id(value: &[u8]) -> Option<String> {
    let valid = segments(value).all(|part| name(part).is_some());
    valid.then(|| String::from_utf8_lossy(value).into_owned())
}

/// Decodes base64 UTF-8 text without control characters.
/// - `None`: value exceeds encoded or decoded byte limit (drops whole report).
/// - `Some(None)`: invalid base64, invalid UTF-8, or contains control chars.
/// - `Some(Some(text))`: valid decoded text.
fn decode_text(value: &[u8], (encoded, decoded): (usize, usize)) -> Option<Option<String>> {
    const BASE64: GeneralPurpose = GeneralPurpose::new(
        &STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    if value.len() > encoded {
        return None;
    }
    let Ok(bytes) = BASE64.decode(value) else {
        return Some(None);
    };
    if bytes.len() > decoded {
        return None;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Some(None);
    };
    if text.chars().any(char::is_control) {
        return Some(None);
    }
    Some(Some(text))
}

/// A process of a job, as it is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Member {
    pub pid: i32,
    /// When it started, in microseconds. With the id it names one process.
    pub born: u64,
    pub stopped: bool,
}

/// What the records ask about the jobs of the terminal. Each call costs system
/// calls.
pub(super) trait Look {
    /// The process group that has the terminal now.
    fn group(&self) -> i32;
    /// Whether the job `job` has a process left.
    fn there(&self, job: i32) -> bool;
    /// The processes of the job `job` that can be read. None of them when its
    /// leader cannot be read, as that of another user.
    fn members(&self, job: i32) -> Vec<Member>;
    /// Whether the process reads or writes the terminal itself. A helper of a
    /// program often does not, and comes and goes.
    fn holds_terminal(&self, pid: i32) -> bool;
}

#[derive(Clone)]
struct Record {
    id: String,
    state: State,
    app: Option<String>,
    kind: Option<BlockKind>,
    title: Option<String>,
    message: Option<String>,
    progress: Option<u8>,
    /// The job that sent the report. `None` for the shell itself.
    sender: Option<i32>,
    updated: u64,
    /// True when `state` was converted from `Done`/`Error` to `Idle` by `seen()`.
    from_ack: bool,
    /// Start timestamp (`born_us`) of the PGID leader (`pid == sender`), kept
    /// separately from terminal-holder `processes` so non-holder leaders stay verifiable.
    leader_born: Option<u64>,
    /// The processes of the job that hold the terminal, by id and start, at
    /// the first look after the report. All of the job when none holds it.
    processes: Option<Vec<(i32, u64)>>,
    /// It is in [`Records::kept`], and its job was seen stopped.
    stopped: bool,
    /// Its job has lost the terminal.
    left: bool,
}

impl Record {
    /// A result whose job has lost the terminal: nothing more to look at,
    /// until the user has seen it.
    fn done_with(&self) -> bool {
        self.left && self.state.is_a_result()
    }
}

/// Fixed-size state machine tracking a true human command submission across
/// raw root OSC 7501 reports (never unlocked by subtasks, ACK-synthesized
/// `Idle`, stale `Done`, or another job/generation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum HumanTurnPhase {
    #[default]
    Clear,
    AwaitingWorking {
        job: Option<(i32, u64)>,
        base_seq: u64,
    },
    SawWorking {
        job: (i32, u64),
        working_seq: u64,
    },
    /// Completion report observed after `Working`; awaits `jobs()` verifying
    /// the root record's real `leader_born` matches `job.1` before clearing.
    PendingVerifyClear {
        job: (i32, u64),
        base_seq: u64,
    },
}

/// The records of one terminal.
#[derive(Default)]
pub(super) struct Records {
    list: Vec<Record>,
    /// Copies of the records of jobs that do not have the terminal, to be
    /// shown again when a job that was only stopped has it again (#375).
    kept: Vec<Record>,
    reports: u64,
    human_turn: HumanTurnPhase,
    human_turn_cleared_notice: bool,
}

impl Records {
    /// Stores a report that the job `sender` sent.
    pub fn apply(&mut self, report: Report, sender: Option<i32>) {
        let Report {
            id,
            state,
            app,
            kind,
            title,
            message,
            progress,
        } = report;
        // What the job reports now takes the place of what was kept of it.
        self.kept.retain(|record| {
            let beneath = record
                .id
                .strip_prefix(&id)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            let replaced = match state {
                Some(_) => record.id == id,
                None => id.is_empty() || beneath,
            };
            // A report of no job in front can be one of a job in the
            // background.
            !(replaced && (sender.is_none() || record.sender == sender))
        });
        let Some(state) = state else {
            self.list.retain(|record| {
                let beneath = record
                    .id
                    .strip_prefix(&id)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
                !id.is_empty() && !beneath
            });
            return;
        };
        self.reports += 1;
        let is_root = id.is_empty();
        let record = Record {
            id,
            state,
            app,
            kind,
            title,
            message,
            progress,
            sender,
            updated: self.reports,
            from_ack: false,
            leader_born: None,
            processes: None,
            stopped: false,
            left: false,
        };
        if is_root {
            self.advance_human_turn(sender, record.updated, state);
        }
        if let Some(old) = self.list.iter_mut().find(|old| old.id == record.id) {
            *old = record;
            return;
        }
        if self.list.len() == RECORD_LIMIT {
            let oldest = (0..self.list.len()).min_by_key(|&index| self.list[index].updated);
            if let Some(oldest) = oldest {
                self.list.swap_remove(oldest);
            }
        }
        self.list.push(record);
    }

    /// A shell prompt began, or the program of the terminal ended.
    pub fn end_of_work(&mut self) {
        self.keep(|record| !record.done_with());
        self.list.retain(|record| record.state.is_a_result());
    }

    /// The program of the terminal has ended, and with it all its jobs.
    pub fn forget_kept(&mut self) {
        self.kept.clear();
    }

    /// Copies the records that `of` names to [`Records::kept`], where the
    /// next look decides about them.
    fn keep(&mut self, of: impl Fn(&Record) -> bool) {
        for record in &self.list {
            if record.sender.is_none() || !of(record) {
                continue;
            }
            let same = |kept: &&mut Record| kept.sender == record.sender && kept.id == record.id;
            match self.kept.iter_mut().find(same) {
                Some(kept) => {
                    let (processes, stopped) = (kept.processes.take(), kept.stopped);
                    *kept = record.clone();
                    if stopped {
                        (kept.processes, kept.stopped) = (processes, true);
                    }
                }
                None => self.kept.push(record.clone()),
            }
        }
        while self.kept.len() > RECORD_LIMIT {
            let oldest = (0..self.kept.len()).min_by_key(|&index| self.kept[index].updated);
            if let Some(oldest) = oldest {
                self.kept.swap_remove(oldest);
            }
        }
    }

    /// What is kept of stopped jobs stays: a `reset` in the shell is not
    /// theirs.
    pub fn reset(&mut self) {
        self.list.clear();
    }

    /// The user has seen the results.
    pub fn seen(&mut self) {
        for record in self.list.iter_mut().chain(&mut self.kept) {
            if record.state.is_a_result() {
                record.state = State::Idle;
                record.from_ack = true;
            }
        }
    }

    /// Whether a record would go away with its job.
    #[cfg(test)]
    pub fn has_jobs(&self) -> bool {
        self.list
            .iter()
            .any(|record| record.sender.is_some() && !record.state.is_a_result())
    }

    /// Whether [`Records::jobs`] has something to do.
    pub fn follows_jobs(&self) -> bool {
        let looked_at = |record: &Record| record.sender.is_some() && !record.done_with();
        !self.kept.is_empty() || self.list.iter().any(looked_at)
    }

    pub fn keeps_any(&self) -> bool {
        !self.kept.is_empty()
    }

    #[cfg(test)]
    pub(super) fn set_root_leader_born_for_test(&mut self, born: u64) {
        if let Some(root) = self.list.iter_mut().find(|r| r.id.is_empty()) {
            root.leader_born = Some(born);
        }
    }

    /// Returns the raw loop-gate status snapshot for the **root** foreground
    /// record (`id == ""`), failing closed (`None`) when no root report exists
    /// or when `expected_job` does not match the recorded `(PGID, leader born_us)`.
    /// Subtask-only `Done` reports never masquerade as root completion.
    pub fn loop_status_snapshot(
        &self,
        expected_job: Option<(i32, u64)>,
    ) -> Option<LoopStatusSnapshot> {
        let root = self.list.iter().find(|record| record.id.is_empty())?;
        let any_working_or_blocked = self
            .list
            .iter()
            .any(|r| matches!(r.state, State::Working | State::Blocked));
        let job_id = root.sender.map(|job| job.unsigned_abs());
        let job_generation = match expected_job {
            Some((exp_pid, exp_born)) => {
                if root.sender != Some(exp_pid) || root.leader_born != Some(exp_born) {
                    return None;
                }
                Some(exp_born)
            }
            None => root.leader_born,
        };
        Some(LoopStatusSnapshot {
            report_seq: root.updated,
            state: Some(root.state),
            from_ack: root.from_ack,
            any_working_or_blocked,
            job_id,
            job_generation,
        })
    }

    /// Records that a true human command submit boundary was written to the PTY.
    /// Resets any prior `Working` evidence.
    pub(crate) fn begin_human_turn(&mut self, job: Option<(i32, u64)>, base_seq: u64) {
        self.human_turn = HumanTurnPhase::AwaitingWorking { job, base_seq };
    }

    pub(crate) fn human_turn_blocking(&self) -> bool {
        !matches!(self.human_turn, HumanTurnPhase::Clear)
    }

    pub(crate) fn take_human_turn_cleared_notice(&mut self) -> bool {
        std::mem::take(&mut self.human_turn_cleared_notice)
    }

    fn advance_human_turn(&mut self, sender: Option<i32>, report_seq: u64, state: State) {
        let Some(pgid) = sender else {
            return;
        };
        match self.human_turn {
            HumanTurnPhase::Clear | HumanTurnPhase::PendingVerifyClear { .. } => {}
            HumanTurnPhase::AwaitingWorking {
                job: Some(job),
                base_seq,
            } => {
                if pgid == job.0 && report_seq > base_seq && state == State::Working {
                    self.human_turn = HumanTurnPhase::SawWorking {
                        job,
                        working_seq: report_seq,
                    };
                }
            }
            HumanTurnPhase::AwaitingWorking { job: None, .. } => {}
            HumanTurnPhase::SawWorking { job, working_seq } => {
                if pgid == job.0
                    && report_seq > working_seq
                    && matches!(state, State::Done | State::Idle)
                {
                    self.human_turn = HumanTurnPhase::PendingVerifyClear {
                        job,
                        base_seq: working_seq,
                    };
                }
            }
        }
    }

    fn resolve_pending_human_turn_clear(&mut self) {
        let HumanTurnPhase::PendingVerifyClear { job, base_seq } = self.human_turn else {
            return;
        };
        let Some(root) = self.list.iter().find(|r| r.id.is_empty()) else {
            return;
        };
        if root.sender == Some(job.0) && root.leader_born == Some(job.1) {
            self.human_turn = HumanTurnPhase::Clear;
            self.human_turn_cleared_notice = true;
        } else if root.sender == Some(job.0) && root.leader_born.is_some() {
            self.human_turn = HumanTurnPhase::AwaitingWorking {
                job: Some(job),
                base_seq,
            };
        }
    }

    /// Whether something of the job `job` is kept.
    pub fn keeps(&self, job: i32) -> bool {
        self.kept.iter().any(|record| record.sender == Some(job))
    }

    /// Takes the unfinished records of the jobs that `gone` names out of the
    /// list. A result stays there, and both are kept for the look.
    fn drop_jobs(&mut self, gone: impl Fn(i32) -> bool) {
        let goes = |record: &Record| !record.done_with() && record.sender.is_some_and(&gone);
        self.keep(goes);
        self.list
            .retain(|record| record.state.is_a_result() || !goes(record));
        for record in &mut self.list {
            record.left |= goes(record);
        }
    }

    /// Follows the jobs of the terminal, whose first program is `shell`.
    /// Returns the job that has the terminal, `None` for the shell.
    ///
    /// The records of a job that loses the terminal are dropped. Those of a
    /// job that is stopped then are kept, and are back when it has the
    /// terminal again, its processes are still the same, and it did not go on
    /// in the background meanwhile.
    ///
    /// No job is asked about twice, and none at all while the job in front is
    /// the one that sent every report.
    pub fn jobs(&mut self, shell: i32, look: &impl Look) -> Option<i32> {
        let group = look.group();
        let settled = |record: &Record| {
            record.sender.is_none()
                || (record.done_with() && record.sender != Some(group))
                || (record.sender == Some(group) && record.processes.is_some() && !record.left)
        };
        let settled = self.kept.is_empty() && self.list.iter().all(settled);
        // It can have ended with the terminal still its own.
        if group != shell
            && settled
            && look.there(group)
            && !matches!(self.human_turn, HumanTurnPhase::PendingVerifyClear { .. })
        {
            return Some(group);
        }
        let seen = RefCell::new(Vec::<(i32, Vec<Member>)>::new());
        let members = |job: i32| -> Vec<Member> {
            let mut seen = seen.borrow_mut();
            if let Some((_, members)) = seen.iter().find(|(of, _)| *of == job) {
                return members.clone();
            }
            let members = look.members(job);
            seen.push((job, members.clone()));
            members
        };
        // A job whose processes cannot be read is there all the same.
        let there = |job: i32| !members(job).is_empty() || look.there(job);
        let front = (group != shell && there(group)).then_some(group);
        for record in self.list.iter_mut().chain(&mut self.kept) {
            if record.sender == front {
                record.left = false;
            }
            let Some(job) = record.sender else {
                continue;
            };
            if record.processes.is_none() {
                let all = members(job);
                record.leader_born = all.iter().find(|m| m.pid == job).map(|m| m.born);
                let mut known: Vec<&Member> =
                    all.iter().filter(|m| look.holds_terminal(m.pid)).collect();
                if known.is_empty() {
                    known = all.iter().collect();
                }
                record.processes = Some(known.iter().map(|m| (m.pid, m.born)).collect());
            }
        }
        // Another job in front does not take the records of one that is there.
        self.drop_jobs(|job| front.is_none() || (front != Some(job) && !there(job)));
        self.kept.retain_mut(|record| {
            let (Some(job), Some(known)) = (record.sender, record.processes.as_ref()) else {
                return false;
            };
            let now = members(job);
            let still =
                |&(pid, born): &(i32, u64)| now.iter().any(|m| (m.pid, m.born) == (pid, born));
            // `known` is empty for a job that could not be read.
            if known.is_empty() || !known.iter().all(still) {
                return false;
            }
            if front == Some(job) {
                return record.stopped;
            }
            // Stopped, or `fg` has given it the terminal since `group` was
            // asked. Otherwise it went on in the background.
            let stopped = now.iter().any(|member| member.stopped);
            let stays = stopped || (record.stopped && look.group() == job);
            record.stopped |= stopped;
            stays
        });
        let (back, kept) = std::mem::take(&mut self.kept)
            .into_iter()
            .partition::<Vec<_>, _>(|record| front.is_some() && record.sender == front);
        self.kept = kept;
        for mut record in back {
            // The next stop is looked at as the first one.
            record.stopped = false;
            record.left = false;
            match self.list.iter().position(|old| old.id == record.id) {
                Some(at) => self.list[at] = record,
                None if self.list.len() < RECORD_LIMIT => self.list.push(record),
                None => {}
            }
        }
        self.resolve_pending_human_turn_clear();
        front
    }

    pub fn shown(&self) -> Option<ProgramStatus> {
        let record = self
            .list
            .iter()
            .max_by_key(|record| (record.state, record.updated))?;
        let subtasks = self.list.iter().filter(|r| !r.id.is_empty()).count();
        Some(ProgramStatus {
            state: record.state,
            app: self.app_of(&record.id),
            kind: record.kind,
            title: record.title.clone(),
            message: record.message.clone(),
            progress: record.progress,
            subtasks,
            job: Some(record.sender.map_or(0, |job| job.unsigned_abs())),
        })
    }

    /// The `app` of the record `id`, or of its nearest ancestor with one.
    fn app_of(&self, mut id: &str) -> Option<String> {
        loop {
            let record = self.list.iter().find(|record| record.id == id);
            if let Some(app) = record.and_then(|record| record.app.clone()) {
                return Some(app);
            }
            if id.is_empty() {
                return None;
            }
            id = id.rfind('/').map_or("", |at| &id[..at]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signals(bytes: &[u8]) -> Vec<Signal> {
        read_in(&mut Reader::default(), bytes)
    }

    fn read_in(reader: &mut Reader, mut bytes: &[u8]) -> Vec<Signal> {
        let mut signals = Vec::new();
        while !bytes.is_empty() {
            let (count, signal) = reader.read(bytes);
            signals.extend(signal);
            bytes = &bytes[count..];
        }
        signals
    }

    fn report(id: &str, state: Option<State>, app: Option<&str>) -> Report {
        Report {
            id: id.to_owned(),
            state,
            app: app.map(str::to_owned),
            kind: None,
            title: None,
            message: None,
            progress: None,
        }
    }

    fn parsed(body: &str) -> Option<Report> {
        parse(body.as_bytes())
    }

    fn records(bodies: &[&str]) -> Records {
        let mut records = Records::default();
        for body in bodies {
            records.apply(parsed(body).expect(body), None);
        }
        records
    }

    fn shown(records: &Records) -> Option<(State, Option<String>)> {
        records.shown().map(|status| (status.state, status.app))
    }

    fn stopped(pid: i32, born: u64) -> Member {
        Member {
            pid,
            born,
            stopped: true,
        }
    }

    fn runs(pid: i32, born: u64) -> Member {
        Member {
            pid,
            born,
            stopped: false,
        }
    }

    const SHELL: i32 = 1;

    /// A terminal where only job 7 has processes. A process below 50 holds
    /// the terminal.
    struct Seen {
        group: i32,
        processes: Vec<Member>,
    }

    impl Look for Seen {
        fn group(&self) -> i32 {
            self.group
        }

        fn there(&self, job: i32) -> bool {
            !self.members(job).is_empty()
        }

        fn members(&self, job: i32) -> Vec<Member> {
            let there = job == 7 || job == self.group;
            if there {
                self.processes.clone()
            } else {
                Vec::new()
            }
        }

        fn holds_terminal(&self, pid: i32) -> bool {
            pid < 50
        }
    }

    fn looked(all: &mut Records, group: i32, processes: &[Member]) {
        let processes = processes.to_vec();
        all.jobs(SHELL, &Seen { group, processes });
    }

    /// The records after job 7 has reported, with `processes` then.
    fn job_reports(body: &str, processes: &[Member]) -> Records {
        let mut all = Records::default();
        all.apply(parsed(body).expect(body), Some(7));
        looked(&mut all, 7, processes);
        all
    }

    /// The shell has the terminal, and job 7 has these processes.
    fn shell_in_front(all: &mut Records, processes: &[Member]) {
        looked(all, SHELL, processes);
    }

    fn job_in_front(all: &mut Records, job: i32, processes: &[Member]) {
        looked(all, job, processes);
    }

    #[test]
    fn the_report_of_a_stopped_job_is_back_when_it_is_in_front() {
        let working = Some((State::Working, Some("a".into())));
        let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[stopped(7, 100)]);
        assert_eq!(shown(&all), None);
        assert!(all.follows_jobs(), "it is waited for");
        shell_in_front(&mut all, &[stopped(7, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), working);
        // The prompt mark comes before the look at the jobs.
        all.end_of_work();
        shell_in_front(&mut all, &[stopped(7, 100)]);
        assert_eq!(shown(&all), None);
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), working);
    }

    #[test]
    fn a_job_that_is_not_stopped_at_a_prompt_loses_its_report() {
        let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
        all.end_of_work();
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), None);
        let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[runs(7, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), None, "it ran in the background");
        // Also one that was stopped before and is back since.
        let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[stopped(7, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        shell_in_front(&mut all, &[runs(7, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), None, "it was not stopped this time");
    }

    #[test]
    fn a_process_id_that_another_program_has_got_gets_no_report() {
        for later in [&[stopped(7, 101)][..], &[]] {
            let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
            shell_in_front(&mut all, &[stopped(7, 100)]);
            shell_in_front(&mut all, later);
            job_in_front(&mut all, 7, &[runs(7, 101)]);
            assert_eq!(shown(&all), None, "{later:?}");
        }
        // Also when nobody looked in between.
        let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[stopped(7, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 101)]);
        assert_eq!(shown(&all), None);
    }

    /// A wrapper and its program hold the terminal; each of them has to be
    /// there again. Process 90 is a helper without the terminal.
    #[test]
    fn each_process_that_held_the_terminal_has_to_be_there_again() {
        let working = Some((State::Working, Some("a".into())));
        let reported = [runs(7, 100), runs(8, 100), runs(90, 100)];
        let mut all = job_reports("state=working:app=a", &reported);
        shell_in_front(&mut all, &[stopped(7, 100), stopped(8, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 100), runs(8, 100), runs(91, 100)]);
        assert_eq!(shown(&all), working);

        // Gone at the stop: whatever it reported is not shown again.
        let mut all = job_reports("state=working:app=a", &reported);
        shell_in_front(&mut all, &[stopped(7, 100), stopped(90, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 100), runs(90, 100)]);
        assert_eq!(shown(&all), None, "one of them has ended");

        // Where none holds it, all of them count.
        let mut all = job_reports("state=working:app=a", &[runs(90, 100), runs(91, 100)]);
        shell_in_front(&mut all, &[stopped(90, 100)]);
        job_in_front(&mut all, 90, &[runs(90, 100)]);
        assert_eq!(shown(&all), None);
    }

    /// A job that had no process left at the first look gets nothing later,
    /// whoever has its number then.
    #[test]
    fn a_job_that_was_gone_at_once_keeps_nothing() {
        let mut all = job_reports("state=working:app=a", &[]);
        shell_in_front(&mut all, &[stopped(7, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), None);
    }

    /// The shell has not taken the terminal back yet.
    #[test]
    fn a_job_that_ended_with_the_terminal_loses_its_report() {
        let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
        job_in_front(&mut all, 7, &[]);
        assert_eq!(shown(&all), None);
    }

    /// Whoever sent it: a report of no job in front is newer than what is
    /// kept, and a job that was seen to go on in the background has said what
    /// it had to say since.
    #[test]
    fn nothing_old_comes_back_after_the_job_ran_in_the_background() {
        for body in ["state=clear", "state=idle:app=b"] {
            let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
            shell_in_front(&mut all, &[stopped(7, 100)]);
            all.apply(parsed(body).expect(body), None);
            job_in_front(&mut all, 7, &[runs(7, 100)]);
            assert_ne!(shown(&all).map(|(state, _)| state), Some(State::Working));
        }
        let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[stopped(7, 100)]);
        shell_in_front(&mut all, &[runs(7, 100)]);
        shell_in_front(&mut all, &[stopped(7, 100)]);
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), None, "it was seen running");
    }

    /// The calls of one look: each job is asked once, and none while the job
    /// in front sent everything.
    #[test]
    fn a_look_asks_about_no_job_twice_and_not_at_all_when_nothing_changed() {
        struct Counted(Seen, std::cell::RefCell<Vec<i32>>);
        impl Look for Counted {
            fn group(&self) -> i32 {
                self.0.group
            }
            fn there(&self, job: i32) -> bool {
                self.0.there(job)
            }
            fn members(&self, job: i32) -> Vec<Member> {
                self.1.borrow_mut().push(job);
                self.0.members(job)
            }
            fn holds_terminal(&self, pid: i32) -> bool {
                self.0.holds_terminal(pid)
            }
        }
        let look = |all: &mut Records, group: i32, processes: &[Member]| {
            let processes = processes.to_vec();
            let counted = Counted(Seen { group, processes }, Default::default());
            all.jobs(SHELL, &counted);
            counted.1.into_inner()
        };
        let mut all = Records::default();
        for id in 0..10 {
            all.apply(parsed(&format!("state=working:id={id}")).unwrap(), Some(7));
        }
        assert_eq!(look(&mut all, 7, &[runs(7, 100)]), [7]);
        assert_eq!(look(&mut all, 7, &[runs(7, 100)]), [0; 0]);
        assert_eq!(look(&mut all, SHELL, &[stopped(7, 100)]), [7]);
        assert_eq!(look(&mut all, SHELL, &[stopped(7, 100)]), [7]);
        // A result of a job that has ended is not looked at again.
        let mut all = job_reports("state=done:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[]);
        assert!(!all.follows_jobs());
        all.end_of_work();
        assert!(!all.follows_jobs());
        assert_eq!(look(&mut all, SHELL, &[]), [0; 0]);
    }

    /// A result of a job that has ended costs nothing while another job runs:
    /// each look asks only whether that job is there.
    #[test]
    fn a_left_result_costs_one_call_while_another_job_is_in_front() {
        struct Counted(Seen, RefCell<Vec<(&'static str, i32)>>);
        impl Look for Counted {
            fn group(&self) -> i32 {
                self.1.borrow_mut().push(("group", 0));
                self.0.group
            }
            fn there(&self, job: i32) -> bool {
                self.1.borrow_mut().push(("there", job));
                self.0.there(job)
            }
            fn members(&self, job: i32) -> Vec<Member> {
                self.1.borrow_mut().push(("members", job));
                self.0.members(job)
            }
            fn holds_terminal(&self, pid: i32) -> bool {
                self.1.borrow_mut().push(("holds_terminal", pid));
                self.0.holds_terminal(pid)
            }
        }
        let mut all = job_reports("state=done:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[]);
        assert!(!all.follows_jobs());
        for _ in 0..3 {
            let processes = vec![runs(8, 200)];
            let seen = Seen {
                group: 8,
                processes,
            };
            let counted = Counted(seen, Default::default());
            assert_eq!(all.jobs(SHELL, &counted), Some(8));
            assert_eq!(counted.1.into_inner(), [("group", 0), ("there", 8)]);
        }
        assert_eq!(shown(&all), Some((State::Done, Some("a".into()))));
    }

    #[test]
    fn a_result_that_was_seen_stays_seen_when_it_comes_back() {
        let mut all = job_reports("state=done:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[stopped(7, 100)]);
        assert_eq!(shown(&all), Some((State::Done, Some("a".into()))));
        all.seen();
        all.apply(parsed("state=working:app=b").unwrap(), Some(9));
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), Some((State::Idle, Some("a".into()))));
    }

    #[test]
    fn a_report_that_comes_back_replaces_the_kept_one() {
        let mut all = job_reports("state=working:app=a", &[runs(7, 100)]);
        shell_in_front(&mut all, &[stopped(7, 100)]);
        // Before the look at the jobs, in one read with the `fg`.
        all.apply(parsed("state=clear").unwrap(), Some(7));
        job_in_front(&mut all, 7, &[runs(7, 100)]);
        assert_eq!(shown(&all), None);
    }

    #[test]
    fn a_sequence_ends_with_bel_or_st_and_may_be_split_anywhere() {
        let working = || Signal::Report(report("", Some(State::Working), Some("cargo")));
        for bytes in [
            &b"a\x1b]7501;state=working:app=cargo\x07b"[..],
            &b"a\x1b]7501;state=working:app=cargo\x1b\\b"[..],
        ] {
            assert_eq!(signals(bytes), [working()]);
            for at in 0..bytes.len() {
                let mut reader = Reader::default();
                let mut found = read_in(&mut reader, &bytes[..at]);
                found.extend(read_in(&mut reader, &bytes[at..]));
                assert_eq!(found, [working()], "split at {at}");
            }
        }
    }

    #[test]
    fn the_query_the_prompt_and_a_full_reset_are_found() {
        let bytes = b"\x1b]7501;?\x1b\\\x1b[c\x1b]133;A\x07\x1b]133;A;cl=m\x1b\\\x1bc";
        assert_eq!(
            signals(bytes),
            [Signal::Query, Signal::Prompt, Signal::Prompt, Signal::Reset]
        );
    }

    #[test]
    fn what_only_looks_like_a_sequence_is_not_one() {
        for bytes in [
            // A soft reset, a character set, and another OSC 133 mark.
            &b"\x1b[!p"[..],
            b"\x1b(c",
            b"\x1b]133;P\x07",
            b"\x1b]133;Ax\x07",
            b"\x1b]133;Bx\x07",
            b"\x1b]0;7501;state=done\x07",
            // Text of a device control string.
            b"\x1bPq]7501;state=done\x07\x1b\\",
            // Cancelled, and broken off by another sequence.
            b"\x1b]7501;state=done\x18\x07",
            b"\x1b]7501;state=done\x1b[0m\x07",
            // Not ended yet.
            b"\x1b]7501;state=done",
        ] {
            assert_eq!(signals(bytes), [], "{bytes:?}");
        }
        // The sequence that breaks another off is read.
        assert_eq!(signals(b"\x1b]7501;state=done\x1bc"), [Signal::Reset]);
        // Also after an ESC or an intermediate byte that led nowhere.
        assert_eq!(signals(b"\x1b\x1bc"), [Signal::Reset]);
        assert_eq!(signals(b"\x1b(\x1bc"), [Signal::Reset]);
    }

    #[test]
    fn a_sequence_over_the_limit_is_dropped_whole() {
        let sized = |length: usize| {
            let mut bytes = b"\x1b]7501;state=done:x=".to_vec();
            bytes.resize(length - 1, b'a');
            bytes.push(0x07);
            bytes
        };
        assert_eq!(signals(&sized(SEQUENCE_LIMIT)).len(), 1);
        assert_eq!(signals(&sized(SEQUENCE_LIMIT + 1)), []);
        let mut reader = Reader::default();
        assert_eq!(read_in(&mut reader, &sized(1 << 20)), []);
        assert!(reader.osc.len() <= SEQUENCE_LIMIT);
        assert_eq!(read_in(&mut reader, &sized(100)).len(), 1);
    }

    #[test]
    fn bad_pairs_and_unknown_keys_are_skipped() {
        let done = |app| Some(report("", Some(State::Done), app));
        assert_eq!(parsed("junk:=x:state=done:new=1:app=a b"), done(None));
        assert_eq!(parsed(" state = done : app = brew "), done(Some("brew")));
        assert_eq!(parsed("state=working:state=done"), done(None));
        assert_eq!(parsed("state=done:app=a/b"), done(None));
        for body in [
            "app=brew",
            "state=sleeping",
            "state=done:state=sleeping",
            "state=",
        ] {
            assert_eq!(parsed(body), None, "{body}");
        }
    }

    #[test]
    fn a_bad_id_does_not_reach_the_root_record() {
        for id in ["", "a//b", "/a", "a b", "a,b", "1/2/3/4/5/6/7/8/9"] {
            assert_eq!(parsed(&format!("state=done:id={id}")), None, "{id:?}");
        }
        let long = "a".repeat(SEGMENT_LIMIT + 1);
        assert_eq!(parsed(&format!("state=done:id={long}")), None);
        let part = "a".repeat(SEGMENT_LIMIT);
        let longest = [part.as_str(); 4].join("/");
        assert_eq!(parsed(&format!("state=done:id={longest}")), None);
        assert!(parsed("state=done:id=1/2/3/4/5/6/7/8").is_some());
    }

    #[test]
    fn the_last_value_of_a_repeated_key_is_the_one_that_is_judged() {
        let encode = |text: &[u8]| base64::engine::general_purpose::STANDARD.encode(text);
        // What is not a limit is judged on the value that wins.
        for id in ["a//b", "a b", "a,b", ""] {
            let body = format!("state=done:id={id}:id=ok");
            assert_eq!(parsed(&body), parsed("state=done:id=ok"), "{body}");
            let body = format!("state=done:id=ok:id={id}");
            assert_eq!(parsed(&body), None, "{body}");
        }
        let readable = encode(b"ready");
        for key in ["msg", "title"] {
            for bad in ["a".to_owned(), encode(b"a\nb"), encode(b"\xff")] {
                let body = format!("state=done:{key}={bad}:{key}={readable}");
                assert!(parsed(&body).is_some(), "{body}");
                let body = format!("state=done:{key}={readable}:{key}={bad}");
                assert!(parsed(&body).is_none(), "{body}");
            }
        }
    }

    #[test]
    fn a_value_over_a_limit_drops_the_report_also_when_the_key_is_repeated() {
        let encode = |text: &[u8]| base64::engine::general_purpose::STANDARD.encode(text);
        let segment = "a".repeat(SEGMENT_LIMIT + 1);
        for (key, over) in [
            ("id", segment),
            ("id", "1/2/3/4/5/6/7/8/9".to_owned()),
            ("app", "a".repeat(APP_LIMIT + 1)),
            ("msg", encode(&[b'a'; 2049])),
            ("msg", "a".repeat(MESSAGE_LIMIT.0 + 1)),
            ("title", encode(&[b'a'; 193])),
        ] {
            let body = format!("state=done:{key}={over}:{key}=ok0=");
            assert_eq!(parsed(&body), None, "{key} of {}", over.len());
        }
    }

    #[test]
    fn white_space_is_trimmed_and_other_control_bytes_spoil_their_pair() {
        // Tab, line feed, form feed and carriage return are white space.
        for space in [" ", "\t", "\n", "\x0c", "\r"] {
            let body = format!("{space}state{space}={space}done{space}:app=brew{space}");
            assert_eq!(parsed(&body), parsed("state=done:app=brew"), "{space:?}");
        }
        // Another control byte is not in the value set: the pair is skipped
        // and the rest of the report is applied.
        for byte in ["\0", "\x01", "\x7f", "a\nb"] {
            let body = format!("state=done:app=brew{byte}x:msg=aG{byte}k");
            assert_eq!(parsed(&body), parsed("state=done"), "{byte:?}");
        }
    }

    #[test]
    fn a_report_over_a_limit_or_with_unreadable_text_is_dropped() {
        let encode = |text: &[u8]| base64::engine::general_purpose::STANDARD.encode(text);
        let with = |key: &str, value: &str| parsed(&format!("state=done:{key}={value}"));
        assert!(with("msg", &encode("完成 ✓".as_bytes())).is_some());
        // Padding is optional.
        assert!(with("msg", "aGk").is_some());
        assert!(with("msg", &encode(&[b'a'; 2048])).is_some());
        assert!(with("msg", &encode(&[b'a'; 2049])).is_none());
        assert!(with("title", &encode(&[b'a'; 192])).is_some());
        assert!(with("title", &encode(&[b'a'; 193])).is_none());
        for text in [
            &b"a\nb"[..],
            b"a\tb",
            b"\x1b[2J",
            "\u{9b}".as_bytes(),
            b"\x7f",
            b"\xff",
        ] {
            assert!(with("msg", &encode(text)).is_none(), "{text:?}");
            assert!(with("title", &encode(text)).is_none(), "{text:?}");
        }
        assert!(with("msg", "a").is_none(), "not base64");
        assert!(with("app", &"a".repeat(APP_LIMIT + 1)).is_none());
        assert!(with(&"k".repeat(KEY_LIMIT + 1), "1").is_none());
    }

    #[test]
    fn each_report_replaces_its_record_and_the_most_urgent_one_shows() {
        let mut all = records(&["state=working:app=deploy"]);
        all.apply(parsed("state=done:id=us").unwrap(), None);
        // A child takes the app of its parent.
        assert_eq!(shown(&all), Some((State::Done, Some("deploy".into()))));
        all.apply(parsed("state=error:id=eu/west").unwrap(), None);
        all.apply(parsed("state=blocked:id=ap:app=other").unwrap(), None);
        assert_eq!(shown(&all), Some((State::Blocked, Some("other".into()))));
        all.apply(parsed("state=clear:id=ap").unwrap(), None);
        assert_eq!(shown(&all), Some((State::Error, Some("deploy".into()))));
        all.apply(parsed("state=clear:id=eu").unwrap(), None);
        assert_eq!(shown(&all), Some((State::Done, Some("deploy".into()))));
        // Without `app` in the new report, the record has none.
        all.apply(parsed("state=working").unwrap(), None);
        all.apply(parsed("state=clear:id=us").unwrap(), None);
        assert_eq!(shown(&all), Some((State::Working, None)));
        all.apply(parsed("state=done:id=us").unwrap(), None);
        all.apply(parsed("state=clear").unwrap(), None);
        assert_eq!(shown(&all), None);
    }

    #[test]
    fn the_record_updated_longest_ago_makes_room() {
        let mut all = records(&["state=blocked:id=first", "state=error:id=second"]);
        for index in 2..RECORD_LIMIT {
            all.apply(parsed(&format!("state=idle:id=r{index}")).unwrap(), None);
        }
        assert_eq!(all.list.len(), RECORD_LIMIT);
        all.apply(parsed("state=idle:id=more").unwrap(), None);
        assert_eq!(all.list.len(), RECORD_LIMIT);
        assert_eq!(shown(&all), Some((State::Error, None)));
    }

    #[test]
    fn work_is_more_urgent_than_rest_and_a_result_more_than_work() {
        let mut all = records(&["state=idle:id=a", "state=working:id=b"]);
        all.apply(parsed("state=idle:id=c").unwrap(), None);
        assert_eq!(shown(&all), Some((State::Working, None)));
        all.apply(parsed("state=done:id=d").unwrap(), None);
        all.apply(parsed("state=working:id=e").unwrap(), None);
        assert_eq!(shown(&all), Some((State::Done, None)));
    }

    #[test]
    fn results_outlive_their_work_until_they_are_seen() {
        let mut all = records(&[
            "state=working:id=a",
            "state=blocked:id=b",
            "state=idle:id=c",
        ]);
        all.apply(parsed("state=done:app=brew").unwrap(), None);
        all.end_of_work();
        assert_eq!(shown(&all), Some((State::Done, Some("brew".into()))));
        all.seen();
        assert_eq!(shown(&all), Some((State::Idle, Some("brew".into()))));
        all.end_of_work();
        assert_eq!(shown(&all), None);
    }

    #[test]
    fn only_the_unfinished_records_of_a_job_that_is_gone_are_dropped() {
        let mut all = Records::default();
        all.apply(parsed("state=working:id=job").unwrap(), Some(7));
        all.apply(parsed("state=done:id=result").unwrap(), Some(7));
        all.apply(parsed("state=idle:id=shell").unwrap(), None);
        assert!(all.has_jobs());
        all.drop_jobs(|job| job == 7);
        assert!(!all.has_jobs());
        let left: Vec<&str> = all.list.iter().map(|record| record.id.as_str()).collect();
        assert_eq!(left, ["result", "shell"]);
    }

    #[test]
    fn title_msg_and_progress_are_exposed_on_program_status() {
        let encode = |text: &str| base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        let title = encode("Refactoring checkout");
        let msg = encode("Running cart tests");
        let body = format!("state=working:app=codex:title={title}:msg={msg}:progress=65");
        let all = records(&[&body]);
        let status = all.shown().expect("status");
        assert_eq!(status.state, State::Working);
        assert_eq!(status.app.as_deref(), Some("codex"));
        assert_eq!(status.title.as_deref(), Some("Refactoring checkout"));
        assert_eq!(status.message.as_deref(), Some("Running cart tests"));
        assert_eq!(status.progress, Some(65));

        // Out-of-range progress is ignored cleanly.
        let bad = records(&["state=working:progress=150"]);
        assert_eq!(bad.shown().unwrap().progress, None);
    }

    #[test]
    fn block_kind_subtasks_and_control_char_rejection() {
        let encode = |text: &str| base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        for (raw, expected) in [
            ("permission", Some(BlockKind::Permission)),
            ("question", Some(BlockKind::Question)),
            ("auth", Some(BlockKind::Auth)),
            ("unknown", None),
        ] {
            let body = format!("state=blocked:app=agy:kind={raw}");
            let all = records(&[&body]);
            assert_eq!(all.shown().unwrap().kind, expected, "kind={raw}");
        }

        // Sub-task records are counted alongside the winning record.
        let title = encode("Deploy pipeline");
        let msg = encode("Allow git push?");
        let all = records(&[
            &format!("state=working:app=agy:title={title}:progress=68"),
            "id=sub1:state=working",
            &format!("id=sub2:state=blocked:kind=permission:msg={msg}"),
        ]);
        let shown = all.shown().expect("status");
        assert_eq!(shown.state, State::Blocked);
        assert_eq!(shown.kind, Some(BlockKind::Permission));
        assert_eq!(shown.message.as_deref(), Some("Allow git push?"));
        assert_eq!(shown.subtasks, 2);

        // Control characters in base64 title/msg drop the whole report.
        let ctrl_msg = encode("hello\x1b[31mworld");
        let ctrl_title = encode("bad\ntitle");
        assert!(parsed(&format!("state=blocked:msg={ctrl_msg}")).is_none());
        assert!(parsed(&format!("state=working:title={ctrl_title}")).is_none());
    }

    #[test]
    fn kitty_keyboard_csi_u_sequences_and_error_cases() {
        let scan_all = |mut bytes: &[u8]| {
            let mut r = Reader::default();
            let mut out = Vec::new();
            while !bytes.is_empty() {
                let (used, sig) = r.read(bytes);
                if let Some(s) = sig {
                    out.push(s);
                }
                bytes = &bytes[used..];
            }
            out
        };

        assert_eq!(scan_all(b"\x1b[?u"), vec![Signal::KeyboardQuery]);
        assert_eq!(scan_all(b"\x1b[>u"), vec![Signal::KeyboardPush(0)]);
        assert_eq!(scan_all(b"\x1b[>5u"), vec![Signal::KeyboardPush(5)]);
        assert_eq!(scan_all(b"\x1b[<u"), vec![Signal::KeyboardPop(1)]);
        assert_eq!(scan_all(b"\x1b[<3u"), vec![Signal::KeyboardPop(3)]);
        assert_eq!(
            scan_all(b"\x1b[=;2u"),
            vec![Signal::KeyboardSet { flags: 0, mode: 2 }]
        );
        assert_eq!(
            scan_all(b"\x1b[=3;1u"),
            vec![Signal::KeyboardSet { flags: 3, mode: 1 }]
        );

        // Invalid Kitty CSI forms are ignored cleanly.
        assert!(scan_all(b"\x1b[=1;9u").is_empty());
        assert!(scan_all(b"\x1b[=1;2;3u").is_empty());
        assert!(scan_all(b"\x1b[>abcu").is_empty());
        assert!(scan_all(b"\x1b[<abcu").is_empty());
        assert!(scan_all(b"\x1b[99u").is_empty());
        // Over-length CSI parameter sequence and non-CSI control byte abort cleanly.
        let long_csi = format!("\x1b[>{}u", "1".repeat(CSI_LIMIT + 8));
        assert!(scan_all(long_csi.as_bytes()).is_empty());
        assert!(scan_all(b"\x1b[1\x01u").is_empty());
    }

    #[test]
    fn loop_status_snapshot_tracks_raw_seq_and_blocks_post_ack_idle() {
        let mut all = Records::default();
        all.apply(parsed("state=working:app=agy").unwrap(), Some(42));
        all.apply(parsed("state=done:app=agy").unwrap(), Some(42));

        let done = all
            .loop_status_snapshot(None)
            .expect("loop_status_snapshot implemented");
        assert_eq!(done.report_seq, 2);
        assert_eq!(done.state, Some(State::Done));
        assert!(!done.from_ack);

        // Once seen() converts Done -> Idle, loops MUST see from_ack == true.
        all.seen();
        let acked = all
            .loop_status_snapshot(None)
            .expect("loop_status_snapshot after seen");
        assert_eq!(acked.report_seq, 2);
        assert_eq!(acked.state, Some(State::Idle));
        assert!(acked.from_ack);

        // A genuinely new Working -> Idle report clears from_ack and advances report_seq.
        all.apply(parsed("state=working:app=agy").unwrap(), Some(42));
        all.apply(parsed("state=idle:app=agy").unwrap(), Some(42));
        let fresh_idle = all
            .loop_status_snapshot(None)
            .expect("loop_status_snapshot after fresh idle");
        assert_eq!(fresh_idle.report_seq, 4);
        assert_eq!(fresh_idle.state, Some(State::Idle));
        assert!(!fresh_idle.from_ack);
    }

    #[test]
    fn loop_status_snapshot_flags_any_working_or_blocked_subtask() {
        let all_working = records(&["state=done:app=agy", "id=sub1:state=working"]);
        let snap_working = all_working
            .loop_status_snapshot(None)
            .expect("loop_status_snapshot implemented");
        assert!(snap_working.any_working_or_blocked);

        let all_blocked = records(&["state=done:app=agy", "id=sub2:state=blocked:kind=question"]);
        let snap_blocked = all_blocked
            .loop_status_snapshot(None)
            .expect("loop_status_snapshot implemented");
        assert!(snap_blocked.any_working_or_blocked);
    }

    #[test]
    fn loop_status_snapshot_detects_pid_reuse_with_different_born_generation() {
        // job_reports uses PGID/sender 7, so the leader member must also be 7.
        let all = job_reports("state=done:app=agy", &[runs(7, 1_000)]);
        let matching = all
            .loop_status_snapshot(Some((7, 1_000)))
            .expect("loop_status_snapshot matching group leader");
        assert_eq!(matching.job_id, Some(7));
        assert_eq!(matching.job_generation, Some(1_000));

        // Same PGID 7 with a different start timestamp (2_000) MUST NOT match.
        assert!(
            all.loop_status_snapshot(Some((7, 2_000))).is_none(),
            "same PGID with different born timestamp must be rejected"
        );
        // Different group (8) MUST NOT match group 7.
        assert!(
            all.loop_status_snapshot(Some((8, 1_000))).is_none(),
            "cross-group lookup must be rejected"
        );
    }

    #[test]
    fn loop_status_snapshot_retains_non_holder_leader_and_rejects_missing_leader() {
        struct LeaderAndHolder {
            group: i32,
            members: Vec<Member>,
            holder_pid: i32,
        }
        impl Look for LeaderAndHolder {
            fn group(&self) -> i32 {
                self.group
            }
            fn there(&self, job: i32) -> bool {
                job == self.group
            }
            fn members(&self, job: i32) -> Vec<Member> {
                if job == self.group {
                    self.members.clone()
                } else {
                    Vec::new()
                }
            }
            fn holds_terminal(&self, pid: i32) -> bool {
                pid == self.holder_pid
            }
        }

        // Leader 7 (born 1_000) does NOT hold the terminal; holder 42 (born 2_000) does.
        let mut with_leader = Records::default();
        with_leader.apply(parsed("state=done:app=agy").unwrap(), Some(7));
        with_leader.jobs(
            SHELL,
            &LeaderAndHolder {
                group: 7,
                members: vec![runs(7, 1_000), runs(42, 2_000)],
                holder_pid: 42,
            },
        );
        let snap = with_leader
            .loop_status_snapshot(Some((7, 1_000)))
            .expect("must retain leader (7, 1_000) even when only holder 42 holds the terminal");
        assert_eq!(snap.job_id, Some(7));
        assert_eq!(snap.job_generation, Some(1_000));
        assert!(with_leader.loop_status_snapshot(Some((7, 9_999))).is_none());
        assert!(with_leader.loop_status_snapshot(Some((8, 1_000))).is_none());

        // Missing leader info (only holder 42 present) must fail closed for (7, 1_000).
        let mut missing_leader = Records::default();
        missing_leader.apply(parsed("state=done:app=agy").unwrap(), Some(7));
        missing_leader.jobs(
            SHELL,
            &LeaderAndHolder {
                group: 7,
                members: vec![runs(42, 2_000)],
                holder_pid: 42,
            },
        );
        assert!(
            missing_leader
                .loop_status_snapshot(Some((7, 1_000)))
                .is_none(),
            "missing leader identity must fail closed"
        );
    }

    #[test]
    fn loop_status_snapshot_report_seq_tracks_selected_record_not_unrelated_subtask() {
        let mut all = Records::default();
        all.apply(parsed("state=working:app=agy").unwrap(), Some(7));
        all.apply(parsed("state=done:app=agy").unwrap(), Some(7));
        let done_snap = all
            .loop_status_snapshot(None)
            .expect("loop_status_snapshot implemented");
        assert_eq!(done_snap.state, Some(State::Done));
        let done_seq = done_snap.report_seq;

        // An unrelated subtask report advances global `self.reports`,
        // but must NOT advance the selected Done record's own report_seq.
        all.apply(parsed("id=other:state=idle").unwrap(), Some(7));
        let after_other = all
            .loop_status_snapshot(None)
            .expect("loop_status_snapshot after unrelated report");
        assert_eq!(after_other.state, Some(State::Done));
        assert_eq!(
            after_other.report_seq, done_seq,
            "unrelated record report must not make stale Done appear newer"
        );
    }

    #[test]
    fn loop_status_snapshot_rejects_subtask_only_done_without_root_record() {
        let mut all = Records::default();
        all.apply(parsed("id=sub1:state=done:app=agy").unwrap(), Some(7));
        all.jobs(
            SHELL,
            &Seen {
                group: 7,
                processes: vec![runs(7, 1_000)],
            },
        );

        assert!(
            all.loop_status_snapshot(Some((7, 1_000)))
                .is_none_or(|s| s.state != Some(State::Done)),
            "subtask-only Done without a root foreground record must not release loops"
        );
    }
}
