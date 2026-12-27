//! The context usage of Claude Code (#209, docs/context-usage.md).
//!
//! The record that the status line wrapper writes, the choice of the user's own
//! status line command, the fallback and the totals from the conversation file,
//! what the Inspector and the tab list show, and the thread that reads it all.
//! The window part is `context_view`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::claude_session::Transcripts;

/// From this percentage a tab counts as nearly full (docs/context-usage.md, 6).
pub(crate) const NEARLY_FULL: u8 = 80;
/// The most that a record file may hold.
pub(crate) const RECORD_LIMIT: u64 = 4096;
/// The most that the wrapper reads from the standard input, and from a settings file.
pub(crate) const INPUT_LIMIT: u64 = 1 << 20;
/// The tail of a conversation file that the fallback reads.
pub(crate) const TAIL_LIMIT: u64 = 256 * 1024;
/// The most that one step of the totals reads.
pub(crate) const TOTALS_STEP: u64 = 32 << 20;
/// A larger conversation file gets no totals.
pub(crate) const TOTALS_LIMIT: u64 = 1 << 30;
/// Nor does one with a longer line.
pub(crate) const LINE_LIMIT: usize = 16 << 20;

/// What the status line gave, and nothing of the conversation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Record {
    pub session_id: String,
    pub used_percentage: Option<f64>,
    pub tokens: Option<u64>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The estimate of Claude Code for the conversation.
    pub cost_usd: Option<f64>,
    pub written_at: u64,
}

fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn percentage(value: Option<&Value>) -> Option<f64> {
    let percent = value?.as_f64().filter(|p| p.is_finite() && *p >= 0.)?;
    // Over the limit is full.
    Some(percent.min(100.))
}

fn token_count(value: Option<&Value>) -> Option<u64> {
    value?.as_u64().filter(|&n| n > 0)
}

fn model_name(value: Option<&Value>) -> Option<String> {
    let name = value?.as_str()?.trim();
    (!name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}

fn effort_name(value: Option<&Value>) -> Option<String> {
    let name = value?.as_str()?;
    (!name.is_empty() && name.len() <= 16 && name.bytes().all(|b| b.is_ascii_lowercase()))
        .then(|| name.to_owned())
}

fn cost(value: Option<&Value>) -> Option<f64> {
    value?.as_f64().filter(|c| c.is_finite() && *c > 0.)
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
            effort: effort_name(json.get("effort").and_then(|e| e.get("level"))),
            cost_usd: cost(json.get("cost").and_then(|c| c.get("total_cost_usd"))),
            written_at: now,
        })
    }

    pub(crate) fn to_json(&self) -> String {
        json!({
            "session_id": self.session_id,
            "used_percentage": self.used_percentage,
            "tokens": self.tokens,
            "model": self.model,
            "effort": self.effort,
            "cost_usd": self.cost_usd,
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
            effort: effort_name(json.get("effort")),
            cost_usd: cost(json.get("cost_usd")),
            written_at: json.get("written_at").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

/// The folder of the records below the data folder of the channel.
pub(crate) fn record_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("context")
}

pub(crate) fn euid() -> u32 {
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
        Ok(_) => Err(bad(
            "the folder of the records is not a plain folder of this user",
        )),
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
/// `follow` is false. It never waits, whatever stands at `path`.
pub(crate) fn read_plain(path: &Path, limit: u64, follow: bool) -> Option<Vec<u8>> {
    let mut options = OpenOptions::new();
    let mut flags = libc::O_NONBLOCK | libc::O_NOCTTY;
    if !follow {
        flags |= libc::O_NOFOLLOW;
    }
    options.read(true).custom_flags(flags);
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

/// Removes the record of a tab, if there is one.
pub(crate) fn remove_record(data_dir: &Path, tab_id: &str) {
    let real = fs::symlink_metadata(record_dir(data_dir)).is_ok_and(|meta| meta.is_dir());
    if let Some(path) = record_file(data_dir, tab_id).filter(|_| real) {
        let _ = fs::remove_file(path);
    }
}

/// [`remove_record`], for a record that was written before `at`.
pub(crate) fn remove_record_before(data_dir: &Path, tab_id: &str, at: SystemTime) {
    let newer = record_file(data_dir, tab_id)
        .and_then(|path| fs::symlink_metadata(path).ok()?.modified().ok())
        .is_some_and(|written| written >= at);
    if !newer {
        remove_record(data_dir, tab_id);
    }
}

/// Removes the records that are older than `age` and not of a tab in `keep`.
/// Another window with its own tabs can use the same folder.
pub(crate) fn prune_records(data_dir: &Path, keep: &HashSet<String>, age: Duration) {
    for entry in fs::read_dir(record_dir(data_dir))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let Some(tab_id) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|since| since >= age));
        if old && !keep.contains(tab_id) {
            remove_record(data_dir, tab_id);
        }
    }
}

/// The settings that a Claude launch gets with `--settings`: only the status
/// line, with `exe` as the wrapper. How the user's own status line in
/// `user_settings` looks stays, because the key is replaced as a whole.
pub(crate) fn launch_settings(exe: &Path, user_settings: Option<&Path>) -> Option<String> {
    let exe = exe.to_str().filter(|exe| !exe.contains(char::is_control))?;
    let mut line = json!({
        "type": "command",
        "command": format!("'{}' statusline-tap", exe.replace('\'', r"'\''")),
    });
    let user = user_settings.and_then(|path| settings(path, true));
    if let Some(user) = user.as_ref().and_then(|user| user.get("statusLine")) {
        for name in ["padding", "refreshInterval"] {
            if let Some(number) = user.get(name).filter(|value| value.is_number()) {
                line[name] = number.clone();
            }
        }
        if let Some(hide) = user
            .get("hideVimModeIndicator")
            .filter(|value| value.is_boolean())
        {
            line["hideVimModeIndicator"] = hide.clone();
        }
    }
    Some(json!({ "statusLine": line }).to_string())
}

/// The folders of the context usage.
#[derive(Clone, Debug)]
pub(crate) struct Folders {
    /// The data folder of the channel, for the records.
    pub data: PathBuf,
    /// The home folder, for the settings and the conversations of Claude.
    pub home: PathBuf,
}

static FOLDERS: OnceLock<Folders> = OnceLock::new();

/// Names the folders. Only the program does it: a window without them, as in
/// most tests, reads and removes nothing of the user (#183).
pub(crate) fn set_folders(home: &Path) {
    let _ = FOLDERS.set(Folders {
        data: home
            .join("Library/Application Support")
            .join(crate::instance_name()),
        home: home.to_path_buf(),
    });
}

pub(crate) fn folders() -> Option<Folders> {
    // A unit test has the folder that it set, for both.
    #[cfg(test)]
    if let Some(data) = crate::restart_window::data_dir() {
        return Some(Folders {
            home: data.clone(),
            data,
        });
    }
    FOLDERS.get().cloned()
}

/// Where the wrapper looks.
pub(crate) struct ChainEnv {
    /// `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
    pub config_dir: PathBuf,
    /// The state file of Claude (`.claude.json`) that records trusted folders.
    pub state_file: PathBuf,
    /// The files of managed settings.
    pub managed: Vec<PathBuf>,
    /// The home folder.
    pub home: Option<PathBuf>,
    /// The number of the user.
    pub user: u32,
}

/// The state file can be large; this is a bound, not a typical size.
const STATE_LIMIT: u64 = 32 << 20;

fn settings(path: &Path, follow: bool) -> Option<Value> {
    serde_json::from_slice(&read_plain(path, INPUT_LIMIT, follow)?).ok()
}

fn flag(settings: &Option<Value>, name: &str) -> Option<bool> {
    settings.as_ref()?.get(name)?.as_bool()
}

fn command_of(settings: &Option<Value>) -> Option<String> {
    let line = settings.as_ref()?.get("statusLine")?;
    if line.get("type").is_some_and(|kind| kind != "command") {
        return None;
    }
    let command = line.get("command")?.as_str()?;
    (!command.trim().is_empty()).then(|| command.to_owned())
}

/// The root of the git repository that holds `dir`, by its `.git`.
fn repository(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
        .map(Path::to_path_buf)
}

/// The main checkout of the worktree at `root`; `root` itself when it is none.
/// The `.git` file of a worktree names its entry in the main repository. Any
/// folder can hold such a file and bring an entry of its own, so the entry has
/// to be one of the main repository, and has to name the file back.
fn main_checkout(root: &Path) -> PathBuf {
    let read = |path: PathBuf| {
        let bytes = read_plain(&path, 4096, false)?;
        Some(String::from_utf8(bytes).ok()?.trim().to_owned())
    };
    let main = || {
        let link = root.join(".git");
        let text = read(link.clone())?;
        let admin = fs::canonicalize(root.join(text.strip_prefix("gitdir:")?.trim())).ok()?;
        let back = fs::canonicalize(admin.join(read(admin.join("gitdir"))?)).ok()?;
        if back != fs::canonicalize(link).ok()? {
            return None;
        }
        let common = fs::canonicalize(admin.join(read(admin.join("commondir"))?)).ok()?;
        if admin.parent()? != common.join("worktrees") {
            return None;
        }
        // A bare repository has no main checkout.
        (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
    };
    main().unwrap_or_else(|| root.to_path_buf())
}

/// Whether Claude Code recorded trust for `dir`, a resolved path. In a
/// repository only its root counts, `root`, for a worktree that of the main
/// checkout. Elsewhere a folder above counts too: none of them is in a
/// repository, or `dir` would be.
fn trusted(state_file: &Path, dir: &Path, root: Option<&Path>) -> bool {
    let Some(bytes) = read_plain(state_file, STATE_LIMIT, true) else {
        return false;
    };
    let Ok(state) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(projects) = state.get("projects").and_then(Value::as_object) else {
        return false;
    };
    let recorded = |dir: &Path| {
        projects
            .get(dir.to_string_lossy().as_ref())
            .and_then(|p| p.get("hasTrustDialogAccepted"))
            .and_then(Value::as_bool)
            == Some(true)
    };
    match root {
        Some(root) => recorded(root),
        None => dir.ancestors().any(recorded),
    }
}

/// Whether Claude keeps the local settings at `root`, the root of a repository,
/// and not in the folder where it was started.
fn keeps_local_settings(env: &ChainEnv, root: &Path) -> bool {
    let home = env
        .home
        .as_ref()
        .and_then(|home| fs::canonicalize(home).ok());
    let own = |path: &Path| fs::symlink_metadata(path).map(|meta| meta.uid() == env.user);
    home.as_deref() != Some(root)
        && own(root).unwrap_or(false)
        && own(&root.join(".git")).unwrap_or(false)
        // There can be no such folder.
        && own(&root.join(".claude")).unwrap_or_else(|e| e.kind() == io::ErrorKind::NotFound)
}

/// The status line command that Claude Code itself would have run without the
/// wrapper, or `None` when nothing may run. The settings of a project come from
/// a repository: they count only for a folder that Claude recorded as trusted.
/// Policy files are above `--settings`, so Claude runs a managed command
/// itself; here they can only switch the chain off.
pub(crate) fn chain_command(env: &ChainEnv, project_dir: &Path) -> Option<String> {
    let managed: Vec<Option<Value>> = env.managed.iter().map(|p| settings(p, true)).collect();
    if managed.iter().any(|m| {
        flag(m, "allowManagedHooksOnly") == Some(true) || flag(m, "disableAllHooks") == Some(true)
    }) {
        return None;
    }
    let user = settings(&env.config_dir.join("settings.json"), true);
    // A link in a trusted folder can lead out of it.
    let Ok(dir) = fs::canonicalize(project_dir) else {
        return command_of(&user).filter(|_| flag(&user, "disableAllHooks") != Some(true));
    };
    let root = repository(&dir).map(|root| main_checkout(&root));
    // Claude reads the shared settings where it was started, and the local ones
    // at the root of the repository, for a worktree in the main checkout.
    let project = settings(&dir.join(".claude/settings.json"), false);
    let local = root
        .as_deref()
        .filter(|root| keeps_local_settings(env, root))
        .unwrap_or(&dir);
    let local = settings(&local.join(".claude/settings.local.json"), false);
    let trusted = trusted(&env.state_file, &dir, root.as_deref());
    let off = |settings| flag(settings, "disableAllHooks");
    let off = if trusted {
        off(&local).or(off(&project)).or(off(&user)) == Some(true)
    } else {
        // Such a folder can switch off, but not on again.
        [&local, &project, &user]
            .into_iter()
            .any(|settings| off(settings) == Some(true))
    };
    if off {
        return None;
    }
    if trusted {
        if let Some(command) = command_of(&local).or_else(|| command_of(&project)) {
            return Some(command);
        }
    }
    command_of(&user)
}

/// The last answer of the main conversation, from the conversation file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Answer {
    /// What the context held. `None` since a compaction.
    pub tokens: Option<u64>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// The name of a model id: `Opus 5.5` for `claude-opus-5-5`. An id of another
/// form is its own name.
pub(crate) fn model_of_id(id: &str) -> String {
    let known = || {
        let bare = id.strip_prefix("claude-")?;
        let bare = bare.split_once('[').map_or(bare, |(bare, _)| bare);
        let mut family = None;
        let mut version = Vec::new();
        for part in bare.split('-') {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            if digits && part.len() == 8 {
                // The date of the release.
            } else if digits && part.len() <= 2 {
                version.push(part);
            } else if part.bytes().all(|b| b.is_ascii_lowercase()) && family.is_none() {
                family = Some(part);
            } else {
                return None;
            }
        }
        let family = family.filter(|name| !name.is_empty())?;
        (1..=2).contains(&version.len()).then(|| {
            let (first, rest) = family.split_at(1);
            format!("{}{rest} {}", first.to_ascii_uppercase(), version.join("."))
        })
    };
    known().unwrap_or_else(|| id.to_owned())
}

/// Whether a line of a conversation file is an answer of the main conversation.
fn is_main_answer(line: &Value) -> bool {
    line.get("type").and_then(Value::as_str) == Some("assistant")
        && line.get("isSidechain").and_then(Value::as_bool) != Some(true)
}

fn usage_part(usage: &Value, name: &str) -> u64 {
    usage.get(name).and_then(Value::as_u64).unwrap_or(0)
}

fn open_plain(path: &Path) -> Option<(fs::File, fs::Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    meta.is_file().then_some((file, meta))
}

fn is_compaction(line: &Value) -> bool {
    let is = |name: &str, value: &str| line.get(name).and_then(Value::as_str) == Some(value);
    is("type", "system")
        && is("subtype", "compact_boundary")
        && line.get("isSidechain").and_then(Value::as_bool) != Some(true)
}

/// What an answer says. `None` for one without tokens.
fn answer_of(line: &Value) -> Option<Answer> {
    let message = line.get("message")?;
    let usage = message.get("usage")?;
    let tokens = usage_part(usage, "input_tokens")
        .saturating_add(usage_part(usage, "cache_creation_input_tokens"))
        .saturating_add(usage_part(usage, "cache_read_input_tokens"));
    (tokens > 0).then(|| Answer {
        tokens: Some(tokens),
        model: model_name(message.get("model")).map(|id| model_of_id(&id)),
        effort: effort_name(line.get("effort")),
    })
}

/// The last answer of the main conversation in the tail of a conversation
/// file, subagents left out. After a compaction its model still counts, but
/// not its tokens.
#[cfg(test)]
pub(crate) fn last_answer(path: &Path) -> Option<Answer> {
    last_marked(path).map(|(answer, _)| answer)
}

/// What names the answer of a line: its id, else that of the line.
fn mark_of(line: &Value) -> Option<String> {
    let of = |value: &Value, name: &str| value.get(name)?.as_str().map(str::to_owned);
    let message = line.get("message").and_then(|message| of(message, "id"));
    message.or_else(|| of(line, "uuid"))
}

/// As [`last_answer`], with what names the answer.
fn last_marked(path: &Path) -> Option<(Answer, Option<String>)> {
    let (mut file, meta) = open_plain(path)?;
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
    let mut compacted = false;
    for line in lines.rev() {
        let Ok(line) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if is_compaction(&line) {
            compacted = true;
        }
        if let Some(mut answer) = answer_of(&line).filter(|_| is_main_answer(&line)) {
            if compacted {
                answer.tokens = None;
            }
            return Some((answer, mark_of(&line)));
        }
    }
    let nothing = Answer {
        tokens: None,
        model: None,
        effort: None,
    };
    compacted.then_some((nothing, None))
}

/// The tokens of the whole conversation, without input read from the cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Totals {
    pub input: u64,
    pub output: u64,
}

/// Sums the answers of a conversation file, in steps and then only what was
/// added. It says a sum only when it was at the end of the file once, and none
/// when a part could not be read.
#[derive(Default)]
pub(crate) struct TotalsReader {
    /// The device and the number of the file that was read.
    file: Option<(u64, u64)>,
    offset: u64,
    /// The start of a line whose end was not read yet.
    rest: Vec<u8>,
    /// Each answer once, by its id: one is written as several lines.
    answers: HashMap<String, Totals>,
    sum: Totals,
    whole: Option<Totals>,
    /// The last answer so far, without its tokens after a compaction.
    last: Option<Answer>,
    /// The end of the file was reached.
    done: bool,
    failed: bool,
}

impl TotalsReader {
    pub(crate) fn totals(&self) -> Option<Totals> {
        self.whole.filter(|sum| *sum != Totals::default())
    }

    /// What is kept of a line whose end was not read yet, with its room.
    #[cfg(test)]
    pub(crate) fn unfinished(&self) -> &Vec<u8> {
        &self.rest
    }

    /// The last answer of the conversation. `tail` is what [`last_answer`]
    /// found just before the last step.
    fn answer(&mut self, tail: Option<Answer>) -> Option<Answer> {
        match tail {
            Some(answer) if answer.tokens.is_some() || answer.model.is_some() => {
                // Otherwise the steps keep it, and they can be ahead of `tail`.
                if self.failed {
                    self.last = Some(answer.clone());
                }
                Some(answer)
            }
            _ if self.done => self.last.clone(),
            // A compaction can be in what was not read.
            _ => self.last.clone().map(|last| Answer {
                tokens: None,
                ..last
            }),
        }
    }

    fn fail(&mut self) -> bool {
        self.failed = true;
        self.whole = None;
        self.rest = Vec::new();
        self.answers = HashMap::new();
        false
    }

    /// Reads the next part. Returns whether more is left.
    pub(crate) fn step(&mut self, path: &Path) -> bool {
        let Some((mut file, meta)) = open_plain(path) else {
            *self = Self::default();
            return false;
        };
        let id = (meta.dev(), meta.ino());
        if self.file != Some(id) || meta.len() < self.offset {
            *self = Self {
                file: Some(id),
                ..Self::default()
            };
        }
        self.done = false;
        if self.failed {
            return false;
        }
        if meta.len() > TOTALS_LIMIT {
            return self.fail();
        }
        let mut bytes = std::mem::take(&mut self.rest);
        let read = file
            .seek(SeekFrom::Start(self.offset))
            .and_then(|_| file.take(TOTALS_STEP).read_to_end(&mut bytes));
        let Ok(read) = read else {
            return self.fail();
        };
        self.offset += read as u64;
        let end = bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1);
        for line in bytes[..end].split(|b| *b == b'\n') {
            if line.len() > LINE_LIMIT || self.add(line).is_none() {
                return self.fail();
            }
        }
        bytes.drain(..end);
        if bytes.len() > LINE_LIMIT {
            return self.fail();
        }
        // Not the room of the whole step: many conversations are kept (#321).
        bytes.shrink_to_fit();
        self.rest = bytes;
        if self.offset < meta.len() {
            return true;
        }
        self.whole = Some(self.sum);
        self.done = true;
        false
    }

    /// Adds one line. `None` when it cannot be read and may be an answer or a
    /// compaction.
    fn add(&mut self, line: &[u8]) -> Option<()> {
        // Most lines are something else, and some are long.
        let text = String::from_utf8_lossy(line);
        if !text.contains("\"assistant\"") && !text.contains("\"compact_boundary\"") {
            return Some(());
        }
        let line: Value = serde_json::from_slice(line).ok()?;
        if is_compaction(&line) {
            if let Some(last) = &mut self.last {
                last.tokens = None;
            }
        }
        if !is_main_answer(&line) {
            return Some(());
        }
        if let Some(answer) = answer_of(&line) {
            self.last = Some(answer);
        }
        let message = line.get("message")?;
        let Some(usage) = message.get("usage").filter(|usage| usage.is_object()) else {
            return Some(());
        };
        let now = Totals {
            input: usage_part(usage, "input_tokens")
                .saturating_add(usage_part(usage, "cache_creation_input_tokens")),
            output: usage_part(usage, "output_tokens"),
        };
        let id = message.get("id")?.as_str()?;
        let before = self.answers.insert(id.to_owned(), now).unwrap_or_default();
        self.sum.input = (self.sum.input - before.input).saturating_add(now.input);
        self.sum.output = (self.sum.output - before.output).saturating_add(now.output);
        Some(())
    }
}

/// What the Inspector shows of a Claude tab. A part that is not known is not there.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Shown {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub percent: Option<u8>,
    /// The tokens in the context.
    pub tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub totals: Option<Totals>,
}

/// What is shown. `session_id` is the conversation that Rusterm found for the
/// tab, `running` whether Claude runs in it, `answer` and `totals` what the
/// conversation file says. `None` without a number to show.
pub(crate) fn shown(
    record: Option<&Record>,
    session_id: Option<&str>,
    running: bool,
    answer: Option<&Answer>,
    totals: Option<Totals>,
) -> Option<Shown> {
    if !running {
        return None;
    }
    let record = record.filter(|r| session_id == Some(r.session_id.as_str()));
    // Both from one source: a model without an effort gets none of the other.
    let (model, effort) = match (record, answer) {
        (Some(r), _) if r.model.is_some() => (r.model.clone(), r.effort.clone()),
        (_, Some(a)) => (a.model.clone(), a.effort.clone()),
        _ => (None, None),
    };
    let shown = Shown {
        model,
        effort,
        percent: record
            .and_then(|r| r.used_percentage)
            .map(|percent| percent.round() as u8),
        tokens: record
            .and_then(|r| r.tokens)
            .or(answer.and_then(|answer| answer.tokens)),
        cost_usd: record.and_then(|r| r.cost_usd),
        totals,
    };
    let known = shown.percent.is_some()
        || shown.tokens.is_some()
        || shown.cost_usd.is_some()
        || shown.totals.is_some();
    known.then_some(shown)
}

impl Shown {
    /// The tab list marks only a real percentage at or above the limit.
    pub(crate) fn nearly_full(&self) -> bool {
        self.percent.is_some_and(|percent| percent >= NEARLY_FULL)
    }

    /// `Opus 5.5 · medium effort`, or only the name.
    pub(crate) fn model_words(&self) -> Option<String> {
        let model = self.model.as_deref()?;
        Some(match &self.effort {
            Some(effort) => format!("{model} · {effort} effort"),
            None => model.to_owned(),
        })
    }
}

/// `950`, `148k`, `1.2M`.
pub(crate) fn count_words(count: u64) -> String {
    match count {
        0..=999 => count.to_string(),
        1000..=999_499 => format!("{}k", (count + 500) / 1000),
        _ => format!("{:.1}M", count as f64 / 1_000_000.),
    }
}

/// `148k tokens`, `950 tokens`, `1.2M tokens`.
pub(crate) fn tokens_words(tokens: u64) -> String {
    match tokens {
        1 => "1 token".to_owned(),
        _ => format!("{} tokens", count_words(tokens)),
    }
}

/// `About $4.80`: the cost is an estimate.
pub(crate) fn cost_words(cost: f64) -> String {
    if cost < 0.005 {
        "Under $0.01".to_owned()
    } else {
        // Half a cent rounds up, also where the float is a little below it.
        format!("About ${:.2}", (cost * 100. + 1e-6).round() / 100.)
    }
}

/// The time between two looks at the files.
pub(crate) const PERIOD: Duration = Duration::from_secs(2);

/// The conversation files that stay known while other tabs are looked at.
const KEPT_TALKS: usize = 16;

/// A tab that runs Claude and is looked at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Want {
    pub tab_id: String,
    pub session_id: String,
    /// The folder of the conversation files.
    pub projects: PathBuf,
    /// The Inspector shows it: only then its conversation file is read.
    pub inspected: bool,
    /// Its workspace is shown. Of another one only what a resume needs is
    /// reported.
    pub shown: bool,
}

/// What was read for a tab.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Usage {
    pub session_id: String,
    pub record: Option<Record>,
    pub answer: Option<Answer>,
    /// The answer came after the reader began to read the conversation file.
    pub fresh: bool,
    pub totals: Option<Totals>,
}

impl Usage {
    /// Whether both show the same. The time of the record is not shown.
    fn same(&self, other: &Usage) -> bool {
        let untimed = |usage: &Usage| {
            let mut usage = usage.clone();
            if let Some(record) = &mut usage.record {
                record.written_at = 0;
            }
            usage
        };
        untimed(self) == untimed(other)
    }
}

/// By the id of the tab.
pub(crate) type Found = BTreeMap<String, Usage>;

enum Ask {
    Want(Vec<Want>),
    Forget(String),
    Prune(HashSet<String>, Duration),
}

/// The last answer of a tab that is not inspected and whose status says
/// nothing: it has the effort that a resume needs. No totals are read.
#[derive(Default)]
struct Glance {
    version: Option<(PathBuf, u64, Option<SystemTime>)>,
    /// Without its tokens: nothing shows them.
    answer: Option<Answer>,
    mark: Option<String>,
}

impl Glance {
    fn look(&mut self, path: Option<PathBuf>) {
        let version = path.and_then(version_of);
        if version == self.version {
            return;
        }
        let found = version.as_ref().and_then(|(path, ..)| last_marked(path));
        (self.answer, self.mark) = match found {
            Some((answer, mark)) => (Some(effort_only(&answer)), mark),
            None => (None, None),
        };
        self.version = version;
    }
}

/// Of an answer what a resume needs: its effort, and whether it names a model.
fn effort_only(answer: &Answer) -> Answer {
    Answer {
        tokens: None,
        model: answer.model.as_ref().map(|_| String::new()),
        effort: answer.effort.clone(),
    }
}

/// The same of a record.
fn effort_only_of(record: &Record) -> Record {
    Record {
        session_id: record.session_id.clone(),
        used_percentage: None,
        tokens: None,
        model: record.model.as_ref().map(|_| String::new()),
        effort: record.effort.clone(),
        cost_usd: None,
        written_at: 0,
    }
}

/// What changes when the file does.
fn version_of(path: PathBuf) -> Option<(PathBuf, u64, Option<SystemTime>)> {
    let meta = fs::symlink_metadata(&path).ok()?;
    Some((path, meta.len(), meta.modified().ok()))
}

/// A conversation file as it was read last.
#[derive(Default)]
struct Talk {
    version: Option<(PathBuf, u64, Option<SystemTime>)>,
    answer: Option<Answer>,
    /// Of the last answer in the tail of the file.
    mark: Option<String>,
    totals: TotalsReader,
    more: bool,
}

impl Talk {
    /// Reads what changed, at most one step of the totals.
    fn look(&mut self, path: Option<PathBuf>) {
        let version = path.and_then(version_of);
        if version == self.version && !self.more {
            return;
        }
        match &version {
            Some((path, ..)) => {
                let found = last_marked(path);
                self.mark = found.as_ref().and_then(|(_, mark)| mark.clone());
                let tail = found.map(|(answer, _)| answer);
                self.more = self.totals.step(path);
                self.answer = self.totals.answer(tail);
            }
            None => *self = Self::default(),
        }
        self.version = version;
    }
}

/// The thread that reads the records and the conversation files. It sleeps
/// while no tab is asked for.
pub(crate) struct Worker {
    ask: mpsc::Sender<Ask>,
}

impl Worker {
    /// `found` gets what is known of all tabs that are asked for, on the
    /// thread, whenever that is something else than before.
    pub(crate) fn start(
        data_dir: Option<PathBuf>,
        period: Duration,
        found: impl Fn(Found) + Send + 'static,
    ) -> Self {
        let (ask, asked) = mpsc::channel();
        // Without the thread nothing is shown.
        let _ = thread::Builder::new()
            .name("context usage".to_owned())
            .spawn(move || work(data_dir.as_deref(), period, &asked, &found));
        Self { ask }
    }

    /// Looks at these tabs from now on.
    pub(crate) fn want(&self, tabs: Vec<Want>) {
        let _ = self.ask.send(Ask::Want(tabs));
    }

    /// Claude ended in this tab: its record goes.
    pub(crate) fn forget(&self, tab_id: String) {
        let _ = self.ask.send(Ask::Forget(tab_id));
    }

    /// See [`prune_records`].
    pub(crate) fn prune(&self, keep: HashSet<String>, age: Duration) {
        let _ = self.ask.send(Ask::Prune(keep, age));
    }
}

fn work(
    data_dir: Option<&Path>,
    period: Duration,
    asked: &mpsc::Receiver<Ask>,
    found: &impl Fn(Found),
) {
    let mut wants: Vec<Want> = Vec::new();
    let mut places = Transcripts::default();
    let mut talks: HashMap<(PathBuf, String), Talk> = HashMap::new();
    let mut glances: HashMap<(PathBuf, String), Glance> = HashMap::new();
    // The last answer when the reading of a file began, by conversation.
    let mut first: HashMap<(PathBuf, String), Option<String>> = HashMap::new();
    let mut last = Found::new();
    let mut due = Instant::now();
    loop {
        let ask = if wants.is_empty() {
            asked.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            asked.recv_timeout(due.saturating_duration_since(Instant::now()))
        };
        match ask {
            Ok(Ask::Want(tabs)) => {
                wants = tabs;
                glances.retain(|(projects, id), _| {
                    wants
                        .iter()
                        .any(|w| w.session_id == *id && w.projects == *projects)
                });
                // Another workspace may be shown for a moment only.
                first.retain(|(projects, id), _| {
                    wants
                        .iter()
                        .any(|w| w.session_id == *id && w.projects == *projects)
                });
                if talks.len() > KEPT_TALKS {
                    talks.retain(|(projects, id), _| {
                        wants
                            .iter()
                            .any(|w| w.shown && w.session_id == *id && w.projects == *projects)
                    });
                }
            }
            Ok(Ask::Forget(tab_id)) => {
                if let Some(data) = data_dir {
                    remove_record(data, &tab_id);
                }
            }
            Ok(Ask::Prune(keep, age)) => {
                if let Some(data) = data_dir {
                    prune_records(data, &keep, age);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        places.start_pass();
        let mut more = false;
        let next: Found = wants
            .iter()
            .map(|want| {
                let mut usage = Usage {
                    session_id: want.session_id.clone(),
                    record: data_dir.and_then(|data| read_record(data, &want.tab_id)),
                    answer: None,
                    fresh: false,
                    totals: None,
                };
                // A record that names a model says the effort; the file is
                // then not what counts.
                let covered = usage
                    .record
                    .as_ref()
                    .is_some_and(|r| r.session_id == want.session_id && r.model.is_some());
                let key = (want.projects.clone(), want.session_id.clone());
                // What names the last answer, when the file was read.
                let mut read = None;
                if want.inspected {
                    let talk = talks.entry(key.clone()).or_default();
                    let path = places.place(&want.projects, &want.session_id);
                    let there = path.is_some();
                    talk.look(path);
                    more |= talk.more;
                    usage.answer = talk.answer.clone();
                    usage.totals = talk.totals.totals();
                    read = there.then(|| talk.mark.clone());
                } else if !covered {
                    let path = places.place(&want.projects, &want.session_id);
                    let there = path.is_some();
                    let glance = glances.entry(key.clone()).or_default();
                    glance.look(path);
                    usage.answer = glance.answer.clone();
                    read = there.then(|| glance.mark.clone());
                }
                match read {
                    Some(mark) if !covered => {
                        usage.fresh = *first.entry(key).or_insert_with(|| mark.clone()) != mark;
                    }
                    // The reading begins anew when the record is gone.
                    _ if covered => {
                        first.remove(&key);
                    }
                    _ => {}
                }
                if !want.shown {
                    usage.record = usage.record.as_ref().map(effort_only_of);
                    usage.answer = usage.answer.as_ref().map(effort_only);
                }
                (want.tab_id.clone(), usage)
            })
            .collect();
        due = Instant::now() + if more { Duration::ZERO } else { period };
        let same = next.len() == last.len()
            && next
                .iter()
                .zip(&last)
                .all(|((tab, now), (was_tab, was))| tab == was_tab && now.same(was));
        if !same {
            last.clone_from(&next);
            found(next);
        }
    }
}

#[cfg(test)]
#[path = "context_usage_cost_tests.rs"]
mod cost_tests;
