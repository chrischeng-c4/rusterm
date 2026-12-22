//! The context usage of Claude Code (#209, docs/context-usage.md).
//!
//! Pure parts only: the record that the status line wrapper writes, the choice
//! of the user's own status line command, the fallback from the conversation
//! file, and what the Inspector and the tab list show.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

/// From this percentage a tab counts as nearly full (docs/context-usage.md, 6).
pub(crate) const NEARLY_FULL: u8 = 80;
/// The most that a record file may hold.
pub(crate) const RECORD_LIMIT: u64 = 4096;
/// The most that the wrapper reads from the standard input, and from a settings file.
pub(crate) const INPUT_LIMIT: u64 = 1 << 20;
/// The tail of a conversation file that the fallback reads.
pub(crate) const TAIL_LIMIT: u64 = 256 * 1024;

/// What the status line gave, and nothing of the conversation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Record {
    pub session_id: String,
    pub used_percentage: Option<f64>,
    pub tokens: Option<u64>,
    pub model: Option<String>,
    pub written_at: u64,
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn percentage(value: Option<&Value>) -> Option<f64> {
    value?.as_f64().filter(|p| p.is_finite() && (0. ..=100.).contains(p))
}

fn token_count(value: Option<&Value>) -> Option<u64> {
    value?.as_u64().filter(|&n| n > 0)
}

fn model_name(value: Option<&Value>) -> Option<String> {
    let name = value?.as_str()?.trim();
    (!name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}

impl Record {
    /// The record of the JSON that Claude Code gives the status line command.
    pub(crate) fn from_status(input: &[u8], now: u64) -> Option<Record> {
        let json: Value = serde_json::from_slice(input).ok()?;
        let session_id = json.get("session_id")?.as_str()?;
        if !valid_session_id(session_id) {
            return None;
        }
        let window = json.get("context_window");
        Some(Record {
            session_id: session_id.to_owned(),
            used_percentage: percentage(window.and_then(|w| w.get("used_percentage"))),
            tokens: token_count(window.and_then(|w| w.get("total_input_tokens"))),
            model: model_name(json.get("model").and_then(|m| m.get("display_name"))),
            written_at: now,
        })
    }

    pub(crate) fn to_json(&self) -> String {
        json!({
            "session_id": self.session_id,
            "used_percentage": self.used_percentage,
            "tokens": self.tokens,
            "model": self.model,
            "written_at": self.written_at,
        })
        .to_string()
    }

    /// A record file's content.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Record> {
        let json: Value = serde_json::from_slice(bytes).ok()?;
        let session_id = json.get("session_id")?.as_str()?;
        if !valid_session_id(session_id) {
            return None;
        }
        Some(Record {
            session_id: session_id.to_owned(),
            used_percentage: percentage(json.get("used_percentage")),
            tokens: token_count(json.get("tokens")),
            model: model_name(json.get("model")),
            written_at: json.get("written_at").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

/// The folder of the records below the data folder of the channel.
pub(crate) fn record_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("context")
}

fn euid() -> u32 {
    // SAFETY: no arguments, no failure.
    unsafe { libc::geteuid() }
}

fn bad(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.to_owned())
}

/// The record file of a tab, for a tab id of the form that Rusterm makes.
fn record_file(data_dir: &Path, tab_id: &str) -> Option<PathBuf> {
    (crate::tab_id::normalized(tab_id).as_deref() == Some(tab_id))
        .then(|| record_dir(data_dir).join(format!("{tab_id}.json")))
}

/// The folder of the records, made when it is missing. A link, or a folder of
/// somebody else, is refused.
fn private_dir(data_dir: &Path) -> io::Result<PathBuf> {
    let dir = record_dir(data_dir);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() && meta.uid() == euid() => Ok(dir),
        Ok(_) => Err(bad("the folder of the records is not a plain folder of this user")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(data_dir)?;
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
            Ok(dir)
        }
        Err(err) => Err(err),
    }
}

/// Writes the record of a tab. Only below `data_dir`, and for a tab id of the
/// form of a UUID.
pub(crate) fn write_record(data_dir: &Path, tab_id: &str, record: &Record) -> io::Result<()> {
    let target = record_file(data_dir, tab_id).ok_or_else(|| bad("not a tab id"))?;
    let dir = private_dir(data_dir)?;
    if fs::symlink_metadata(&target).is_ok_and(|meta| !meta.is_file()) {
        return Err(bad("the record file is not a plain file"));
    }
    let temp = dir.join(format!(".{tab_id}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)?;
        file.write_all(record.to_json().as_bytes())?;
        fs::rename(&temp, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// The bytes of a plain file of at most `limit` bytes. A link is refused when
/// `follow` is false.
fn read_plain(path: &Path, limit: u64, follow: bool) -> Option<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    if !follow {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// The record of a tab. A link, a large file or a broken one gives `None`.
pub(crate) fn read_record(data_dir: &Path, tab_id: &str) -> Option<Record> {
    let path = record_file(data_dir, tab_id)?;
    let dir = fs::symlink_metadata(record_dir(data_dir)).ok()?;
    if !dir.is_dir() {
        return None;
    }
    Record::parse(&read_plain(&path, RECORD_LIMIT, false)?)
}

/// Where the wrapper looks.
pub(crate) struct ChainEnv {
    /// `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
    pub config_dir: PathBuf,
    /// The state file of Claude (`.claude.json`) that records trusted folders.
    pub state_file: PathBuf,
    /// The files of managed settings.
    pub managed: Vec<PathBuf>,
}

/// The state file can be large; this is a bound, not a typical size.
const STATE_LIMIT: u64 = 32 << 20;

fn settings(path: &Path, follow: bool) -> Option<Value> {
    serde_json::from_slice(&read_plain(path, INPUT_LIMIT, follow)?).ok()
}

fn flag(settings: &Option<Value>, name: &str) -> bool {
    settings.as_ref().and_then(|s| s.get(name)).and_then(Value::as_bool) == Some(true)
}

fn command_of(settings: &Option<Value>) -> Option<String> {
    let line = settings.as_ref()?.get("statusLine")?;
    if line.get("type").is_some_and(|kind| kind != "command") {
        return None;
    }
    let command = line.get("command")?.as_str()?;
    (!command.trim().is_empty()).then(|| command.to_owned())
}

/// Whether Claude Code recorded trust for `project_dir` or a folder above it.
fn trusted(state_file: &Path, project_dir: &Path) -> bool {
    let Some(bytes) = read_plain(state_file, STATE_LIMIT, true) else {
        return false;
    };
    let Ok(state) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(projects) = state.get("projects").and_then(Value::as_object) else {
        return false;
    };
    let real = fs::canonicalize(project_dir).ok();
    [Some(project_dir.to_path_buf()), real]
        .into_iter()
        .flatten()
        .flat_map(|dir| dir.ancestors().map(Path::to_path_buf).collect::<Vec<_>>())
        .any(|dir| {
            projects
                .get(dir.to_string_lossy().as_ref())
                .and_then(|p| p.get("hasTrustDialogAccepted"))
                .and_then(Value::as_bool)
                == Some(true)
        })
}

/// The status line command that Claude Code itself would have run without the
/// wrapper, or `None` when nothing may run. The settings of a project come from
/// a repository: they count only for a folder that Claude recorded as trusted.
/// Policy files are above `--settings`, so Claude runs a managed command
/// itself; here they can only switch the chain off.
pub(crate) fn chain_command(env: &ChainEnv, project_dir: &Path) -> Option<String> {
    let managed: Vec<Option<Value>> = env.managed.iter().map(|p| settings(p, true)).collect();
    if managed
        .iter()
        .any(|m| flag(m, "allowManagedHooksOnly") || flag(m, "disableAllHooks"))
    {
        return None;
    }
    let user = settings(&env.config_dir.join("settings.json"), true);
    let claude = project_dir.join(".claude");
    let local = settings(&claude.join("settings.local.json"), false);
    let project = settings(&claude.join("settings.json"), false);
    if [&user, &local, &project].into_iter().any(|s| flag(s, "disableAllHooks")) {
        return None;
    }
    if trusted(&env.state_file, project_dir) {
        if let Some(command) = command_of(&local).or_else(|| command_of(&project)) {
            return Some(command);
        }
    }
    command_of(&user)
}

/// The tokens of the last answer of the main conversation in the tail of a
/// conversation file, subagents left out.
pub(crate) fn transcript_tokens(path: &Path) -> Option<u64> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let start = meta.len().saturating_sub(TAIL_LIMIT);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL_LIMIT).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if start > 0 {
        // The first line is cut.
        lines.next();
    }
    lines
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record.get("type").and_then(Value::as_str) == Some("assistant"))
        .filter(|record| record.get("isSidechain").and_then(Value::as_bool) != Some(true))
        .find_map(|record| {
            let usage = record.get("message")?.get("usage")?;
            let part = |name: &str| usage.get(name).and_then(Value::as_u64);
            let sum = part("input_tokens")
                .into_iter()
                .chain(part("cache_creation_input_tokens"))
                .chain(part("cache_read_input_tokens"))
                .sum::<u64>();
            (sum > 0).then_some(sum)
        })
}

/// What the Inspector shows for the context of a tab.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Shown {
    Percent { percent: u8, model: Option<String> },
    Tokens { tokens: u64, model: Option<String> },
    None,
}

/// What is shown. `session_id` is the conversation that Rusterm found for the
/// tab, `running` whether Claude runs in it, `connected` whether the switch was
/// on for the tab, `fallback` the tokens of the conversation file.
pub(crate) fn shown(
    record: Option<&Record>,
    session_id: Option<&str>,
    running: bool,
    connected: bool,
    fallback: Option<u64>,
) -> Shown {
    if !running {
        return Shown::None;
    }
    let record = record
        .filter(|r| connected && session_id == Some(r.session_id.as_str()));
    let model = record.and_then(|r| r.model.clone());
    if let Some(percent) = record.and_then(|r| r.used_percentage) {
        return Shown::Percent { percent: percent.round() as u8, model };
    }
    match record.and_then(|r| r.tokens).or(fallback) {
        Some(tokens) => Shown::Tokens { tokens, model },
        None => Shown::None,
    }
}

impl Shown {
    /// The tab list marks only a real percentage at or above the limit.
    pub(crate) fn nearly_full(&self) -> bool {
        matches!(self, Shown::Percent { percent, .. } if *percent >= NEARLY_FULL)
    }
}

/// `148k tokens`, `950 tokens`, `1.2M tokens`.
pub(crate) fn tokens_words(tokens: u64) -> String {
    match tokens {
        1 => "1 token".to_owned(),
        0..=999 => format!("{tokens} tokens"),
        1000..=999_499 => format!("{}k tokens", (tokens + 500) / 1000),
        _ => format!("{:.1}M tokens", tokens as f64 / 1_000_000.),
    }
}

/// What the worker reads for one tab.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Target {
    pub tab_id: String,
    /// The conversation that Rusterm found for the tab.
    pub session_id: Option<String>,
    /// The conversation file, only for the tab that the Inspector shows: the
    /// tokens are a fallback, and a tab list mark needs a percentage.
    pub transcript: Option<PathBuf>,
}

/// What is shown for each target. A target with nothing to show is not in it.
pub(crate) fn collect(data_dir: Option<&Path>, targets: &[Target]) -> HashMap<String, Shown> {
    eprintln!("DBG collect {data_dir:?} {targets:?}");
    targets
        .iter()
        .filter_map(|target| {
            let record = data_dir.and_then(|dir| read_record(dir, &target.tab_id));
            let fallback = target
                .transcript
                .as_deref()
                .filter(|_| record.as_ref().is_none_or(|r| r.used_percentage.is_none()))
                .and_then(transcript_tokens);
            // The switch of #203 is not part of this change yet: a tab is
            // connected whenever a record of its conversation is there.
            let shown = shown(record.as_ref(), target.session_id.as_deref(), true, true, fallback);
            eprintln!("DBG rec {record:?} -> {shown:?}");
            (shown != Shown::None).then(|| (target.tab_id.clone(), shown))
        })
        .collect()
}

/// How often the files are read again while nothing is asked.
const EVERY: Duration = Duration::from_secs(2);

/// Reads the records and the conversation file on its own thread, so that
/// reading never blocks the window.
pub(crate) struct ContextWorker {
    ask: mpsc::Sender<Vec<Target>>,
}

impl ContextWorker {
    /// `found` is called when what is shown is another than before.
    pub(crate) fn start(
        data_dir: Option<PathBuf>,
        found: impl Fn(HashMap<String, Shown>) + Send + 'static,
    ) -> Self {
        let (ask, asked) = mpsc::channel::<Vec<Target>>();
        let _ = thread::Builder::new()
            .name("context usage".to_owned())
            .spawn(move || {
                let mut wanted: Vec<Target> = Vec::new();
                let mut last: HashMap<String, Shown> = HashMap::new();
                loop {
                    match asked.recv_timeout(EVERY) {
                        Ok(next) => wanted = next,
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                    let now = collect(data_dir.as_deref(), &wanted);
                    if now != last {
                        last = now.clone();
                        found(now);
                    }
                }
            });
        Self { ask }
    }

    pub(crate) fn want(&self, targets: Vec<Target>) {
        let _ = self.ask.send(targets);
    }
}

/// The folder of the records of this channel, below the home folder.
pub(crate) fn data_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(
        PathBuf::from(home)
            .join("Library/Application Support")
            .join(crate::instance_name()),
    )
}

/// The conversation file of `session_id` in the folder `cwd`, below the
/// Claude folder of the user.
pub(crate) fn transcript_path(session_id: &str, cwd: &Path) -> Option<PathBuf> {
    if !crate::claude_session::is_valid_session_id(session_id) {
        return None;
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".claude/projects")
            .join(crate::claude_session::encode_project_dir(cwd))
            .join(format!("{session_id}.jsonl")),
    )
}
