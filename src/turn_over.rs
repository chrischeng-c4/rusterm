//! Turn-boundary signs for handing a queued message over when only allowed
//! background work remains after an agent turn (#567; `docs/message-queue.md`,
//! `docs/start-hook.md`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::claude_session::{self, Children, Folder};
use crate::deliver::agent as deliver_agent;
use crate::input_box;
use crate::terminal::{ProgramStatus, Snapshot, State};
use crate::Program;

/// Private directory (`0700`) below the channel data directory.
pub(crate) const DIR: &str = "turn-over";
/// Claude Code `background_tasks[].type` values allowed for handover after `Stop`.
/// Try 3 adds `"monitor"`. Subagents intentionally wait in 0.10.0 (no second sign).
pub(crate) const CLAUDE_ALLOWED_KINDS: &[&str] = &["shell"];
/// `agy` footer background kinds allowed for handover after `Stop(fullyIdle: false)`.
/// Try 4 adds `"subagent"`.
pub(crate) const AGY_ALLOWED_KINDS: &[&str] = &["task"];
/// Rule 3: minimum age of an `.over` record before it counts.
pub(crate) const MIN_AGE: Duration = Duration::from_secs(1);
/// Rule 7: wait between the two confirming looks directly before delivery.
pub(crate) const CONFIRM_GAP: Duration = Duration::from_millis(250);
/// Watcher interval while at least one message waits on a `Running` tab.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum bytes read from stdin in `turn-hook`.
pub(crate) const INPUT_LIMIT: u64 = 1024 * 1024;
/// Maximum bytes read from a `.start` or `.over` sign file.
pub(crate) const SIGN_FILE_LIMIT: u64 = 4096;

/// Current wall-clock time in nanoseconds since the Unix epoch.
pub(crate) fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Whether `bytes` contain an Enter key (`\r`, `\n`, or any Kitty `CSI 13 ... u`).
pub(crate) fn has_enter(bytes: &[u8]) -> bool {
    if bytes.contains(&b'\r') || bytes.contains(&b'\n') {
        return true;
    }
    let mut i = 0;
    while i + 5 <= bytes.len() {
        if bytes[i..].starts_with(b"\x1b[13") {
            let next = bytes[i + 4];
            if next == b'u' {
                return true;
            }
            if next == b';' || next == b':' {
                let mut j = i + 5;
                while j < bytes.len()
                    && (bytes[j].is_ascii_digit() || matches!(bytes[j], b';' | b':'))
                {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'u' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Lock-free per-session timestamps for rules 4 and 5.
///
/// Initialized at the current time so signs written before this window started
/// mean waiting until a fresh `Stop` hook fires while this window is watching.
#[derive(Clone, Debug)]
pub struct TurnMarks {
    inner: Arc<TurnMarksInner>,
}

#[derive(Debug)]
struct TurnMarksInner {
    last_enter_ns: AtomicU64,
    last_subtasks_change_ns: AtomicU64,
    last_idle_or_done_ns: AtomicU64,
    last_subtasks: AtomicUsize,
}

impl Default for TurnMarks {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnMarks {
    pub(crate) fn new() -> Self {
        Self::with_start(now_ns())
    }

    pub(crate) fn with_start(start_ns: u64) -> Self {
        Self {
            inner: Arc::new(TurnMarksInner {
                last_enter_ns: AtomicU64::new(start_ns),
                last_subtasks_change_ns: AtomicU64::new(0),
                last_idle_or_done_ns: AtomicU64::new(0),
                last_subtasks: AtomicUsize::new(usize::MAX),
            }),
        }
    }

    pub(crate) fn note_enter(&self, ns: u64) {
        self.inner.last_enter_ns.fetch_max(ns, Ordering::AcqRel);
    }

    pub(crate) fn note_subtasks_change(&self, ns: u64) {
        self.inner
            .last_subtasks_change_ns
            .fetch_max(ns, Ordering::AcqRel);
    }

    pub(crate) fn note_idle_or_done(&self, ns: u64) {
        self.inner
            .last_idle_or_done_ns
            .fetch_max(ns, Ordering::AcqRel);
    }

    /// Observes one OSC 7501 status update and records subtask changes and
    /// `Idle`/`Done` visits for rule 5.
    pub(crate) fn observe_status(&self, status: Option<&ProgramStatus>, ns: u64) {
        let Some(status) = status else { return };
        let prev = self
            .inner
            .last_subtasks
            .swap(status.subtasks, Ordering::AcqRel);
        if prev != usize::MAX && prev != status.subtasks {
            self.note_subtasks_change(ns);
        }
        if matches!(status.state, State::Idle | State::Done) {
            self.note_idle_or_done(ns);
        }
    }

    pub(crate) fn last_enter_ns(&self) -> u64 {
        self.inner.last_enter_ns.load(Ordering::Acquire)
    }

    pub(crate) fn last_subtasks_change_ns(&self) -> u64 {
        self.inner.last_subtasks_change_ns.load(Ordering::Acquire)
    }

    pub(crate) fn last_idle_or_done_ns(&self) -> u64 {
        self.inner.last_idle_or_done_ns.load(Ordering::Acquire)
    }
}

/// Serialized contents of `<session_id>-<ppid>.over`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OverSign {
    pub(crate) t: u64,
    pub(crate) pid: u32,
    pub(crate) agent: String,
    #[serde(default)]
    pub(crate) kinds: Vec<String>,
}

/// Second sign observed directly from the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SecondSign {
    ClaudeShell,
    AgyFooter(Vec<(String, usize)>),
}

/// Both signs agreeing at one instant, bound to the writer process identity
/// (`over.pid` and its `start_ns`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Confirmed {
    pub(crate) over: OverSign,
    pub(crate) start_ns: u64,
    pub(crate) second: SecondSign,
}

impl Confirmed {
    /// Checks whether `over.pid` still runs with this exact `start_ns` and its
    /// process group is the foreground job of `shell_pid`.
    /// Returns `false` both when the process changed/exited and when it cannot
    /// be read.
    pub(crate) fn matches_running_process(
        &self,
        shell_pid: Option<u32>,
        env: &dyn ProcEnv,
    ) -> bool {
        let Some(shell) = shell_pid else {
            return false;
        };
        if env.process_start_ns(self.over.pid) != Some(self.start_ns) {
            return false;
        }
        let Some(pgid) = env.process_pgid(self.over.pid) else {
            return false;
        };
        let shell_pgid = env.process_pgid(shell);
        let pid_job = if shell_pgid == Some(pgid) { 0 } else { pgid };
        env.front_job(shell) == Some(pid_job)
    }
}

/// Process and session-file queries used by [`evaluate`] (stubbed in tests).
pub(crate) trait ProcEnv {
    fn shell_pid(&self) -> Option<u32>;
    fn is_descendant(&self, shell: u32, pid: u32) -> bool;
    fn process_start_ns(&self, pid: u32) -> Option<u64>;
    fn process_pgid(&self, pid: u32) -> Option<u32>;
    fn front_job(&self, shell: u32) -> Option<u32>;
    /// `Some(false)` only when the full ancestry to `shell` was read with no
    /// intervening agent.
    fn is_inner(&self, shell: u32, pid: u32) -> Option<bool>;
    /// Reads `"status"` from Claude Code's session file for `pid`, only when
    /// the file matches `process_start_ns(pid)`.
    fn claude_session_status(&self, pid: u32) -> Option<String>;
}

/// Live macOS implementation of [`ProcEnv`] using `sysctl` and Claude Code's
/// session file directory.
pub(crate) struct LiveProcEnv {
    shell: Option<u32>,
    children: Children,
    folder: Folder,
    sessions_dir: Option<PathBuf>,
}

impl LiveProcEnv {
    pub(crate) fn snapshot(shell: Option<u32>, sessions_dir: Option<PathBuf>) -> Self {
        let sessions_dir = sessions_dir.or_else(claude_session::default_sessions_dir);
        let table = claude_session::list_pid_ppid();
        let children = Children::of(&table);
        let folder = sessions_dir
            .as_deref()
            .map(Folder::load)
            .unwrap_or_else(|| Folder::load(Path::new("/nonexistent-sessions")));
        Self {
            shell,
            children,
            folder,
            sessions_dir,
        }
    }
}

impl ProcEnv for LiveProcEnv {
    fn shell_pid(&self) -> Option<u32> {
        self.shell
    }

    fn is_descendant(&self, shell: u32, pid: u32) -> bool {
        self.children.ancestors_up_to(shell, pid).is_some()
    }

    fn process_start_ns(&self, pid: u32) -> Option<u64> {
        claude_session::process_start_ns(pid)
    }

    fn process_pgid(&self, pid: u32) -> Option<u32> {
        claude_session::process_pgid(pid)
    }

    fn front_job(&self, shell: u32) -> Option<u32> {
        deliver_agent::front_job(Some(shell))
    }

    fn is_inner(&self, shell: u32, pid: u32) -> Option<bool> {
        match claude_session::classify_inner(
            shell,
            pid,
            &self.children,
            &self.folder,
            &claude_session::process_args,
            &claude_session::process_name,
        ) {
            claude_session::Inner::Yes => Some(true),
            claude_session::Inner::No => Some(false),
            claude_session::Inner::UnknownStable | claude_session::Inner::UnknownTransient => None,
        }
    }

    fn claude_session_status(&self, pid: u32) -> Option<String> {
        let dir = self.sessions_dir.as_deref()?;
        let start_sec = claude_session::process_start(pid)?;
        if start_sec <= 0 {
            return None;
        }
        let path = dir.join(format!("{pid}.json"));
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > (1 << 20) {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(1 << 20).read_to_end(&mut bytes).ok()?;
        let json: Value = serde_json::from_slice(&bytes).ok()?;
        if let Some(started_at) = json.get("startedAt").and_then(Value::as_u64) {
            // `startedAt` is in ms; reject files written by an earlier process.
            let proc_ms = u64::try_from(start_sec).ok()?.saturating_mul(1000);
            if started_at.saturating_add(2000) < proc_ms {
                return None;
            }
        }
        json.get("status")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
}

fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    unsafe { libc::geteuid() }
}

/// Verifies `dir` is an existing regular directory (not a symlink), owned by
/// the current user, with no group/other permissions (`mode & 0o077 == 0`).
fn verify_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::other("turn-over path is not a directory"));
    }
    if meta.uid() != current_uid() {
        return Err(io::Error::other("turn-over directory has wrong owner"));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("turn-over directory is not private"));
    }
    Ok(())
}

/// Ensures `dir` exists as a private `0700` directory (not a symlink).
pub(crate) fn ensure_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(_) => verify_dir(dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::create_dir(dir).or_else(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(e)
                }
            })?;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            verify_dir(dir)
        }
        Err(err) => Err(err),
    }
}

fn open_regular_private(path: &Path, limit: u64) -> Option<File> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file()
        || meta.len() > limit
        || meta.uid() != current_uid()
        || meta.permissions().mode() & 0o077 != 0
    {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.ino() != meta.ino() || opened.dev() != meta.dev() {
        return None;
    }
    Some(file)
}

fn read_regular_json(path: &Path) -> Option<Value> {
    let file = open_regular_private(path, SIGN_FILE_LIMIT)?;
    let mut bytes = Vec::new();
    file.take(SIGN_FILE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > SIGN_FILE_LIMIT {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn remove_over(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.is_file() || meta.file_type().is_symlink() {
            let _ = fs::remove_file(path);
        }
    }
}

fn write_regular_atomic(dir: &Path, name: &str, body: &[u8]) -> io::Result<()> {
    verify_dir(dir)?;
    let target = dir.join(name);
    if let Ok(meta) = fs::symlink_metadata(&target) {
        if !meta.is_file() {
            return Err(io::Error::other("refusing to replace non-regular file"));
        }
    }
    let tmp = dir.join(format!(".tmp-{}-{}", std::process::id(), now_ns()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp)?;
    let written = file.write_all(body).and_then(|()| file.flush());
    drop(file);
    if let Err(err) = written {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn parse_session_id(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn read_stdin_capped(stdin: &mut impl Read) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    stdin.take(INPUT_LIMIT + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > INPUT_LIMIT {
        return None;
    }
    Some(buf)
}

fn is_agy_subagent(json: &Value) -> bool {
    let conv = json
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let root = json
        .get("rootConversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    matches!((conv, root), (Some(c), Some(r)) if c != r)
}

fn is_agy_main(json: &Value) -> bool {
    let conv = json
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let root = json
        .get("rootConversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    matches!((conv, root), (Some(c), Some(r)) if c == r)
}

/// `turn-hook <start|stop> <claude|agy> <dir> <ppid>`. Always exits `0`.
pub(crate) fn run_cli(args: &[String], stdin: &mut impl Read) -> i32 {
    let t_begin = now_ns();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let [event, agent, dir_raw, ppid_raw] = args.as_slice() else {
        return 0;
    };
    let Ok(session_raw) = std::env::var("RUSTERM_SESSION_ID") else {
        return 0;
    };
    let Some(session_id) = parse_session_id(&session_raw) else {
        return 0;
    };
    let Ok(ppid) = ppid_raw.parse::<u32>() else {
        return 0;
    };
    if ppid == 0 {
        return 0;
    }
    let dir = Path::new(dir_raw);
    if verify_dir(dir).is_err() {
        return 1;
    }
    let start_name = format!("{session_id}-{ppid}.start");
    let over_name = format!("{session_id}-{ppid}.over");
    let over_path = dir.join(&over_name);
    let record_start = || {
        let prev = read_regular_json(&dir.join(&start_name))
            .and_then(|v| v.get("t").and_then(Value::as_u64))
            .unwrap_or(0);
        let t = prev.max(t_begin);
        let body = json!({ "t": t }).to_string();
        let _ = write_regular_atomic(dir, &start_name, body.as_bytes());
    };

    match (*event, *agent) {
        ("start", "claude") => {
            remove_over(&over_path);
            record_start();
        }
        ("stop", "claude") => {
            let Some(bytes) = read_stdin_capped(stdin) else {
                remove_over(&over_path);
                return 0;
            };
            let Ok(json) = serde_json::from_slice::<Value>(&bytes) else {
                remove_over(&over_path);
                return 0;
            };
            let allowed = json
                .get("background_tasks")
                .and_then(Value::as_array)
                .filter(|tasks| !tasks.is_empty())
                .and_then(|tasks| {
                    tasks
                        .iter()
                        .map(|task| {
                            let kind = task.get("type").and_then(Value::as_str)?;
                            CLAUDE_ALLOWED_KINDS
                                .contains(&kind)
                                .then(|| kind.to_owned())
                        })
                        .collect::<Option<Vec<_>>>()
                });
            match allowed {
                Some(kinds) => {
                    let sign = OverSign {
                        t: t_begin,
                        pid: ppid,
                        agent: "claude".to_owned(),
                        kinds,
                    };
                    if let Ok(body) = serde_json::to_vec(&sign) {
                        if write_regular_atomic(dir, &over_name, &body).is_err() {
                            remove_over(&over_path);
                            return 1;
                        }
                    }
                }
                None => remove_over(&over_path),
            }
        }
        ("start", "agy") => {
            if let Some(bytes) = read_stdin_capped(stdin) {
                if let Ok(json) = serde_json::from_slice::<Value>(&bytes) {
                    if is_agy_subagent(&json) {
                        return 0;
                    }
                }
            }
            // Equal, missing, oversized, or unreadable ids count as main.
            remove_over(&over_path);
            record_start();
        }
        ("stop", "agy") => {
            let Some(bytes) = read_stdin_capped(stdin) else {
                remove_over(&over_path);
                return 0;
            };
            let Ok(json) = serde_json::from_slice::<Value>(&bytes) else {
                remove_over(&over_path);
                return 0;
            };
            if is_agy_subagent(&json) {
                return 0;
            }
            if is_agy_main(&json) && json.get("fullyIdle").and_then(Value::as_bool) == Some(false) {
                let sign = OverSign {
                    t: t_begin,
                    pid: ppid,
                    agent: "agy".to_owned(),
                    kinds: Vec::new(),
                };
                if let Ok(body) = serde_json::to_vec(&sign) {
                    if write_regular_atomic(dir, &over_name, &body).is_err() {
                        remove_over(&over_path);
                        return 1;
                    }
                }
            } else {
                remove_over(&over_path);
            }
        }
        _ => {}
    }
    0
}

/// Evaluates rules 1–6 once. Returns `Some` only when every rule passes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate(
    dir: &Path,
    session_id: u64,
    program: Program,
    status: &ProgramStatus,
    marks: &TurnMarks,
    screen: &Snapshot,
    env: &dyn ProcEnv,
    now_ns: u64,
) -> Option<Confirmed> {
    // Rule 1: report must say Working (not Idle, Done, Blocked, or Error).
    if status.state != State::Working {
        return None;
    }
    let agent = match program {
        Program::Claude => "claude",
        Program::Agy => "agy",
        Program::Codex | Program::Shell => return None,
    };
    let shell = env.shell_pid()?;
    let report_job = status.job?;
    let front_job = env.front_job(shell)?;
    if front_job != report_job {
        return None;
    }
    let shell_pgid = env.process_pgid(shell);
    verify_dir(dir).ok()?;

    let prefix = format!("{session_id}-");
    let entries = fs::read_dir(dir).ok()?;
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix(&prefix) else {
            continue;
        };
        let Some(pid_str) = rest.strip_suffix(".over") else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let Some(json) = read_regular_json(&entry.path()) else {
            continue;
        };
        let Ok(over) = serde_json::from_value::<OverSign>(json) else {
            continue;
        };
        if over.pid != pid || over.agent != agent {
            continue;
        }
        // Rule 2: alive, started at or before sign, descendant of shell,
        // belongs to report.job == front_job, not an inner agent.
        if !env.is_descendant(shell, pid) {
            continue;
        }
        let Some(proc_start) = env.process_start_ns(pid) else {
            continue;
        };
        if proc_start > over.t {
            continue;
        }
        let Some(pgid) = env.process_pgid(pid) else {
            continue;
        };
        let pid_job = if shell_pgid == Some(pgid) { 0 } else { pgid };
        if pid_job != report_job {
            continue;
        }
        if env.is_inner(shell, pid) != Some(false) {
            continue;
        }
        matches.push((over, proc_start));
    }
    if matches.len() != 1 {
        return None;
    }
    let (over, start_ns) = matches.pop()?;

    // Rule 3: at least 1 s old and strictly newer than the last start.
    let age = now_ns.checked_sub(over.t)?;
    if age < u64::try_from(MIN_AGE.as_nanos()).unwrap_or(u64::MAX) {
        return None;
    }
    let start_path = dir.join(format!("{session_id}-{}.start", over.pid));
    let start_t = read_regular_json(&start_path)?
        .get("t")
        .and_then(Value::as_u64)?;
    if over.t <= start_t {
        return None;
    }

    // Rule 4: no Enter went into the tab since `over`.
    if over.t <= marks.last_enter_ns() {
        return None;
    }

    // Rule 5: subtasks count unchanged and state not Idle/Done since `over`.
    if over.t <= marks.last_subtasks_change_ns() || over.t <= marks.last_idle_or_done_ns() {
        return None;
    }

    // Rule 6: second sign agrees.
    let second = match program {
        Program::Claude => {
            if over.kinds.is_empty()
                || !over
                    .kinds
                    .iter()
                    .all(|k| CLAUDE_ALLOWED_KINDS.contains(&k.as_str()))
            {
                return None;
            }
            if env.claude_session_status(over.pid).as_deref() != Some("shell") {
                return None;
            }
            SecondSign::ClaudeShell
        }
        Program::Agy => {
            let kinds = input_box::agy_resting_background(screen)?;
            if kinds.is_empty() || !kinds.iter().all(|(k, _)| AGY_ALLOWED_KINDS.contains(k)) {
                return None;
            }
            SecondSign::AgyFooter(kinds.into_iter().map(|(k, n)| (k.to_owned(), n)).collect())
        }
        Program::Codex | Program::Shell => return None,
    };

    Some(Confirmed {
        over,
        start_ns,
        second,
    })
}

/// Rule 7: runs `check` twice separated by `gap` and returns `Some` only when
/// both looks return the exact same [`Confirmed`] sign.
pub(crate) fn confirm_twice(
    gap: Duration,
    mut check: impl FnMut() -> Option<Confirmed>,
) -> Option<Confirmed> {
    let first = check()?;
    std::thread::sleep(gap);
    let second = check()?;
    (first == second).then_some(first)
}

/// Helper for `turn-over` directory path under the channel data dir.
pub(crate) fn default_dir() -> Option<PathBuf> {
    crate::restart_window::data_dir().map(|d| d.join(DIR))
}

#[cfg(test)]
#[path = "turn_over_tests.rs"]
mod tests;
