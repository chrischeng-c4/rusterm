//! Start Claude and resume a recent session (#75): the name, the line that is
//! typed, the recent sessions of a folder, and the thread that asks about
//! them. The view is in `start_claude_view.rs`.

use crate::names::CLI;
use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::claude_session::{encode_project_dir, is_valid_session_id};
use crate::profiles::Binding;
use crate::resume_guard::{Answer, Free, Guard, Places, WATCH};
use crate::resume_notice::{State, Typed};
use crate::resume_once;
use crate::terminal::Prompt;
use crate::transport::SessionTransport;
use crate::Rusterm;

/// The most bytes of a session name.
pub const NAME_LIMIT: usize = 128;

/// A character that a name may not hold: it could send the line early, act in
/// the terminal or show the name as another.
pub(crate) fn refused(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}'
                | '\u{2029}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// `text` in at most `limit` bytes.
fn cut(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `name` without the characters that a name may not hold, within the limit.
pub(crate) fn clean(name: &str) -> String {
    let kept: String = name.chars().filter(|&c| !refused(c)).collect();
    cut(&kept, NAME_LIMIT).to_owned()
}

/// The line that starts Claude with `name`, or `None` when the name must not
/// be typed. An empty name starts it without a name.
pub fn start_line(name: &str) -> Option<String> {
    if name.len() > NAME_LIMIT || name.chars().any(refused) {
        return None;
    }
    if name.trim().is_empty() {
        return Some("claude".to_owned());
    }
    // Inside single quotes nothing is expanded. A quote ends the quoted part,
    // stands for itself and starts the next part.
    Some(format!("claude --name='{}'", name.replace('\'', r"'\''")))
}

/// The line that resumes the session `id`.
pub(crate) fn resume_line(id: &str) -> Option<String> {
    // An id that starts with `-` would be read as an option.
    (is_valid_session_id(id) && !id.starts_with('-')).then(|| format!("claude --resume {id}"))
}

/// The line that resumes a read-only Claude Code reviewer session using a
/// settings file in the channel's data folder so the typed line stays short and
/// safe (#515, Rules 6 and 8).
pub(crate) fn read_only_resume_line(id: &str, settings_file: &std::path::Path) -> Option<String> {
    let base = resume_line(id)?;
    let quoted = crate::roles::shell_quote_single(&settings_file.to_string_lossy());
    Some(format!(
        "{base} --permission-mode dontAsk --tools Read,Glob,Grep,Bash --settings {quoted}"
    ))
}

/// The ids of the Claude Code sessions that other tabs than `tab_id` hold, in
/// all workspaces.
pub(crate) fn open_elsewhere(rusterm: &Rusterm, tab_id: &str) -> Vec<String> {
    let mut ids: Vec<String> = rusterm
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.sessions)
        .filter(|session| session.tab_id != tab_id)
        .flat_map(|session| {
            [
                session.claude_session_id.clone(),
                session.waiting_claude_session_id.clone(),
                // Seen in it, and the disk has not answered yet.
                crate::resume_look::own_by_now(session),
            ]
            .into_iter()
            .flatten()
            .chain(session.further_waiting_session_ids.iter().cloned())
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// What a press of Resume asks about, as the tabs are now.
pub(crate) struct Click {
    pub tab_id: String,
    pub id: String,
    /// The conversations that other tabs hold.
    pub open: Vec<String>,
    pub binding: Binding,
    pub places: Places,
    pub typed: Typed,
    /// What the tab keeps of the effort of its conversations.
    pub efforts: crate::effort::Efforts,
    /// Whether this tab's agent runs read-only (`--role reviewer`, #515).
    pub read_only: bool,
    /// Working folder used for Claude Code's `denyWrite` when resuming read-only.
    pub folder: Option<std::path::PathBuf>,
}

/// `None` when another tab has the conversation `id`. Reads no file.
pub(crate) fn resume_now(rusterm: &Rusterm, tab_id: &str, id: &str) -> Option<Click> {
    let open = open_elsewhere(rusterm, tab_id);
    if open.iter().any(|open| open == id) {
        return None;
    }
    let tab = rusterm
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.sessions)
        .find(|session| session.tab_id == tab_id)?;
    Some(Click {
        tab_id: tab_id.to_owned(),
        id: id.to_owned(),
        open,
        binding: Binding {
            profile_id: rusterm.profile.id.clone(),
            auth_source: tab.auth_source,
        },
        places: Places::current(),
        typed: rusterm.typed.clone(),
        efforts: tab.efforts.clone(),
        read_only: tab.read_only,
        folder: tab.path.clone(),
    })
}

impl Click {
    /// Whether the conversation is free, else what it is. It reads the files and
    /// the processes, and waits when the conversation was written lately: not
    /// for the thread that draws.
    pub(crate) fn free(&self) -> Result<(Guard, Free), State> {
        let mut guard = Guard::of(&self.places, &self.binding.profile_id);
        let answer = guard.ask(&self.id);
        let Answer::Free(free) = answer else {
            return Err(guard.state(&answer));
        };
        if self.open.contains(&free.end) {
            return Err(State::Elsewhere);
        }
        if free.written.is_some() {
            thread::sleep(WATCH);
            let mut guard = Guard::of(&self.places, &self.binding.profile_id);
            let answer = guard.confirm(&self.id, &free);
            if !matches!(answer, Answer::Free(_)) {
                return Err(guard.state(&answer));
            }
        }
        Ok((guard, free))
    }

    /// The session to resume and the line for it, when the conversation is
    /// free. The files of a profile get what they need for it.
    pub(crate) fn line(&self) -> Result<(String, String), State> {
        let (mut guard, free) = self.free()?;
        if !resume_once::bring(&mut guard, &self.places, &self.binding, &free) {
            return Err(guard.unknown(&self.id));
        }
        let line = if self.read_only {
            let folder = self
                .folder
                .as_deref()
                .ok_or_else(|| guard.unknown(&self.id))?;
            let data_dir =
                crate::restart_window::data_dir().ok_or_else(|| guard.unknown(&self.id))?;
            let socket = crate::control::default_socket_path();
            let settings_file =
                crate::roles::write_claude_read_only_settings_file(&data_dir, folder, &socket)
                    .map_err(|_| guard.unknown(&self.id))?;
            read_only_resume_line(&free.end, &settings_file)
                .ok_or_else(|| guard.unknown(&self.id))?
        } else {
            resume_line(&free.end).ok_or_else(|| guard.unknown(&self.id))?
        };
        let effort = crate::effort::of(&self.efforts, &[&free.end, &self.id]);
        let line = crate::effort::with(line, effort);
        Ok((free.end, self.binding.auth_source.claude_line(&line)))
    }
}

/// What the prompt was. `None` when the answer was lost.
pub(crate) fn type_line(transport: &dyn SessionTransport, line: &str) -> Option<Prompt> {
    // Sent once, also when the answer is lost.
    match transport.type_at_prompt(line) {
        Ok(Prompt::Ready) => {
            transport.acknowledge_status();
            transport.scroll_to_bottom();
            Some(Prompt::Ready)
        }
        Ok(reason) => {
            eprintln!("{CLI}: not typed: {reason:?}");
            Some(reason)
        }
        Err(error) => {
            eprintln!("{CLI}: typing the line: {error}");
            None
        }
    }
}

/// The proposed name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Proposal {
    pub name: String,
    /// What the rules gave before a number was added.
    pub base: String,
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The name for a tab, first rule that applies (`docs/inspector.md` 4.1).
/// `others` are the session names of the other open tabs of all workspaces.
pub(crate) fn propose(
    former: Option<&str>,
    worktree: Option<&str>,
    workspace: &str,
    folder: &str,
    branch: Option<&str>,
    others: &[&str],
) -> Proposal {
    let taken = |name: &str| others.iter().any(|other| same(other, name));
    let filled = |text: &str| Some(clean(text)).filter(|text| !text.trim().is_empty());
    let joined = |part: &str| clean(&format!("{workspace}:{part}"));
    let base = if let Some(former) = former.and_then(filled) {
        former
    } else if let Some(worktree) = worktree.and_then(filled) {
        joined(&worktree)
    } else if !taken(&joined("console")) {
        joined("console")
    } else {
        let branch = branch.and_then(filled);
        let part = match filled(folder) {
            Some(folder) if same(&folder, workspace) => Some(branch.unwrap_or(folder)),
            Some(folder) => Some(folder),
            None => branch,
        };
        part.map_or_else(|| clean(workspace), |part| joined(&part))
    };
    let mut name = base.clone();
    let mut number = 1;
    while taken(&name) {
        number += 1;
        let suffix = format!("-{number}");
        name = format!("{}{suffix}", cut(&base, NAME_LIMIT - suffix.len()));
    }
    Proposal { name, base }
}

/// The most bytes read of a `.git` file.
const POINTER_LIMIT: u64 = 4096;

/// The name of the linked git worktree that `folder` is in.
pub(crate) fn worktree_name(folder: &Path) -> Option<String> {
    for dir in folder.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if !meta.is_file() {
            return None;
        }
        let mut text = String::new();
        File::open(dot_git)
            .ok()?
            .take(POINTER_LIMIT)
            .read_to_string(&mut text)
            .ok()?;
        let target = text.lines().find_map(|line| line.strip_prefix("gitdir:"))?;
        // A worktree points into `.git/worktrees/`, a submodule elsewhere.
        let kind = Path::new(target.trim()).parent()?.file_name()?;
        return (kind == "worktrees")
            .then(|| dir.file_name()?.to_str().map(str::to_owned))
            .flatten();
    }
    None
}

/// A Claude Code session of a folder that can be resumed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Recent {
    pub id: String,
    pub title: String,
    pub modified: SystemTime,
}

/// The most sessions that are listed.
pub(crate) const RECENT_LIMIT: usize = 3;
/// The most entries of a project folder that are looked at.
const ENTRY_LIMIT: usize = 2000;
/// The most transcripts that are opened.
const OPEN_LIMIT: usize = 10;
/// The most bytes read at each end of a transcript.
const END_LIMIT: u64 = 64 * 1024;

/// The first and the last bytes of a file, as whole lines.
fn ends(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let mut head = Vec::new();
    file.by_ref().take(END_LIMIT).read_to_end(&mut head).ok()?;
    let mut text = String::from_utf8_lossy(&head).into_owned();
    if length > END_LIMIT {
        let start = length.saturating_sub(END_LIMIT).max(END_LIMIT);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut tail = Vec::new();
        file.take(END_LIMIT).read_to_end(&mut tail).ok()?;
        text.push('\n');
        text.push_str(&String::from_utf8_lossy(&tail));
    }
    Some(text)
}

/// The title of the session in `path`, or `None` when it is not of `cwd`.
fn title(path: &Path, id: &str, cwd: &str) -> Option<String> {
    let text = ends(path)?;
    let (mut custom, mut agent, mut generated) = (None, None, None);
    let (mut branch, mut folder) = (None, None);
    for line in text.lines() {
        // A line that was cut does not parse.
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let field = |name: &str| record.get(name).and_then(Value::as_str).map(str::to_owned);
        match record.get("type").and_then(Value::as_str) {
            Some("custom-title") => custom = field("customTitle").or(custom),
            Some("agent-name") => agent = field("agentName").or(agent),
            Some("ai-title") => generated = field("aiTitle").or(generated),
            _ => {}
        }
        folder = folder.or_else(|| field("cwd"));
        branch = branch.or_else(|| field("gitBranch").filter(|b| b != "HEAD"));
    }
    // Two folders can have the same directory name.
    if folder.is_some_and(|folder| folder != cwd) {
        return None;
    }
    let one_line = |text: String| {
        let flat: String = text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let words = flat.split_whitespace().collect::<Vec<_>>().join(" ");
        Some(clean(&words)).filter(|line| !line.is_empty())
    };
    [custom, agent, generated, branch]
        .into_iter()
        .flatten()
        .find_map(one_line)
        .or_else(|| Some(id.chars().take(8).collect()))
}

/// The recent sessions of `cwd` under `projects` (`~/.claude/projects`),
/// newest first, without those in `open`.
pub(crate) fn recent_sessions(projects: &Path, cwd: &Path, open: &[String]) -> Vec<Recent> {
    let Ok(entries) = fs::read_dir(projects.join(encode_project_dir(cwd))) else {
        return Vec::new();
    };
    let mut found: Vec<(SystemTime, String, PathBuf)> = entries
        .take(ENTRY_LIMIT)
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let id = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
            resume_line(id)?;
            // Left out before the limits, so that older ones move up.
            if open.iter().any(|open| open == id) {
                return None;
            }
            let id = id.to_owned();
            // Not a link: it is not followed out of the folder.
            let meta = entry.metadata().ok()?;
            (meta.is_file() && meta.len() > 0).then_some((meta.modified().ok()?, id, path))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let cwd = cwd.to_string_lossy();
    found
        .into_iter()
        .take(OPEN_LIMIT)
        .filter_map(|(modified, id, path)| {
            let title = title(&path, &id, &cwd)?;
            Some(Recent {
                id,
                title,
                modified,
            })
        })
        .take(RECENT_LIMIT)
        .collect()
}

/// What the panel knows of a shell tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Facts {
    pub prompt: Prompt,
    pub worktree: Option<String>,
    pub recent: Vec<Recent>,
}

/// The shell tab that the panel shows.
#[derive(Clone)]
pub(crate) struct Watch {
    pub tab_id: String,
    /// The sessions of the tab's profile. `None` is the worker's folder.
    pub projects: Option<PathBuf>,
    pub folder: Option<PathBuf>,
    /// The sessions that other tabs hold ([`open_elsewhere`]).
    pub open: Vec<String>,
    pub transport: Arc<dyn SessionTransport>,
}

impl PartialEq for Watch {
    fn eq(&self, other: &Self) -> bool {
        self.tab_id == other.tab_id
            && self.projects == other.projects
            && self.folder == other.folder
            && self.open == other.open
            && Arc::ptr_eq(&self.transport, &other.transport)
    }
}

/// What was read of a folder, and when.
struct FolderFacts {
    projects: Option<PathBuf>,
    folder: Option<PathBuf>,
    /// The sessions that were left out.
    open: Vec<String>,
    at: Instant,
    worktree: Option<String>,
    recent: Vec<Recent>,
}

impl FolderFacts {
    fn read(projects: Option<&Path>, folder: Option<PathBuf>, open: Vec<String>) -> Self {
        let cwd = folder.as_deref();
        let recent = match (projects, cwd) {
            (Some(projects), Some(cwd)) => recent_sessions(projects, cwd, &open),
            _ => Vec::new(),
        };
        Self {
            worktree: cwd.and_then(worktree_name),
            at: Instant::now(),
            projects: projects.map(Path::to_path_buf),
            folder,
            open,
            recent,
        }
    }
}

pub(crate) enum Ask {
    Watch(Option<Watch>),
    /// Type a line at the prompt of this transport.
    Type(Arc<dyn SessionTransport>, String),
}

/// How often the prompt of the shown tab is asked about.
const PROMPT_EVERY: Duration = Duration::from_millis(250);
/// How old the worktree and the recent sessions may get.
const FOLDER_EVERY: Duration = Duration::from_secs(10);

/// Starts the thread. It asks only while a tab is watched, so the window
/// never waits for `rustermd` or for files. `found` is called when the facts
/// of a tab change.
pub(crate) fn start_worker(
    projects: Option<PathBuf>,
    found: impl Fn(String, Facts) + Send + 'static,
) -> mpsc::Sender<Ask> {
    let (ask, asked) = mpsc::channel::<Ask>();
    let _ = thread::Builder::new()
        .name("inspector shell".to_owned())
        .spawn(move || {
            let mut watch: Option<Watch> = None;
            let mut told: HashMap<String, Facts> = HashMap::new();
            let mut read: Option<FolderFacts> = None;
            loop {
                let next = match &watch {
                    None => asked.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    Some(_) => asked.recv_timeout(PROMPT_EVERY),
                };
                match next {
                    Ok(Ask::Watch(next)) => watch = next,
                    Ok(Ask::Type(transport, line)) => {
                        type_line(transport.as_ref(), &line);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                let Some(watch) = &watch else {
                    continue;
                };
                let folder = watch.projects.as_deref().or(projects.as_deref());
                let current = match read.take() {
                    Some(read)
                        if read.projects.as_deref() == folder
                            && read.folder == watch.folder
                            && read.open == watch.open
                            && read.at.elapsed() < FOLDER_EVERY =>
                    {
                        read
                    }
                    _ => FolderFacts::read(folder, watch.folder.clone(), watch.open.clone()),
                };
                let current = read.insert(current);
                let facts = Facts {
                    prompt: watch.transport.prompt(),
                    worktree: current.worktree.clone(),
                    recent: current.recent.clone(),
                };
                if told.get(&watch.tab_id) != Some(&facts) {
                    told.insert(watch.tab_id.clone(), facts.clone());
                    found(watch.tab_id.clone(), facts);
                }
            }
        });
    ask
}

/// What the window keeps for the shell content of the Inspector.
#[derive(Debug, Default)]
pub(crate) struct ShellPanel {
    /// Of each tab by its id.
    pub facts: HashMap<String, Facts>,
    /// The names the user changed, by tab id. They are not saved.
    pub names: HashMap<String, String>,
    pub ask: Option<mpsc::Sender<Ask>>,
    /// Set while the name field gets a clipboard chord, so that the shortcut
    /// of the terminal does not take it.
    pub chord_in_field: Rc<Cell<bool>>,
}
