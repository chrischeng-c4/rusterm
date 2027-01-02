//! The file that keeps the workspaces and their tabs after a restart. Its
//! place is always given by the caller.

use crate::names::CLI;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::sort::SortOrder;

/// The version of the format. A file with a higher one is left alone.
const VERSION: u32 = 2;

/// A write waits until no change came for this long,
const QUIET: Duration = Duration::from_millis(200);
/// but no longer than this while changes keep coming.
const LONGEST: Duration = Duration::from_secs(1);

/// Three-state feature flag override for profiles, workspaces and tabs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FeatureFlag {
    #[default]
    Inherit,
    On,
    Off,
}

impl FeatureFlag {
    pub const fn is_inherit(&self) -> bool {
        matches!(self, Self::Inherit)
    }

    pub const fn resolve(self, fallback: bool) -> bool {
        match self {
            Self::On => true,
            Self::Off => false,
            Self::Inherit => fallback,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Inherit => "Inherit",
            Self::On => "On",
            Self::Off => "Off",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "inherit" => Some(Self::Inherit),
            "on" | "true" => Some(Self::On),
            "off" | "false" => Some(Self::Off),
            _ => None,
        }
    }
}

/// App-level (Global) feature flags with out-of-the-box defaults.
/// Global level has no `Inherit` state; every flag is a concrete `bool`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalFeatureFlags {
    /// Auto-nudge Claude Code to use `AskUserQuestion` on plain-text questions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_nudge: bool,
    /// Who judges before Auto-Ask (#468).
    #[serde(
        default,
        skip_serializing_if = "crate::judge::JudgeSettings::is_default"
    )]
    pub judge: crate::judge::JudgeSettings,
}

impl GlobalFeatureFlags {
    pub fn is_default(&self) -> bool {
        !self.auto_nudge && self.judge.is_default()
    }
}

/// Profile, workspace and tab feature flag overrides (all default to `Inherit`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureOverrides {
    #[serde(default, skip_serializing_if = "FeatureFlag::is_inherit")]
    pub auto_nudge: FeatureFlag,
}

impl FeatureOverrides {
    pub const fn is_default(&self) -> bool {
        self.auto_nudge.is_inherit()
    }
}

/// One entry of the saved Tab Inspector section list (#539).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedInspectorSection {
    pub id: String,
    pub open: bool,
}

/// Default built-in Inspector sections order and folding (#539).
pub(crate) fn is_default_inspector_sections(entries: &[SavedInspectorSection]) -> bool {
    const DEFAULT: [(&str, bool); 4] = [
        ("overview", true),
        ("processes", false),
        ("questions", false),
        ("messages", false),
    ];
    entries.is_empty()
        || (entries.len() == DEFAULT.len()
            && entries
                .iter()
                .zip(DEFAULT)
                .all(|(entry, (id, open))| entry.id == id && entry.open == open))
}

/// Deserializes `inspector_sections`, falling back to an empty list (first-start
/// state) when the value cannot be read so the rest of the file still loads.
fn deserialize_inspector_sections<'de, D>(
    deserializer: D,
) -> Result<Vec<SavedInspectorSection>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let Some(items) = value.as_array() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Ok(Vec::new());
        };
        let (Some(id), Some(open)) = (
            obj.get("id").and_then(serde_json::Value::as_str),
            obj.get("open").and_then(serde_json::Value::as_bool),
        ) else {
            return Ok(Vec::new());
        };
        out.push(SavedInspectorSection {
            id: id.to_owned(),
            open,
        });
    }
    Ok(out)
}

/// All that is kept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Saved {
    #[serde(flatten)]
    pub active: SavedDesk,
    #[serde(default)]
    pub inactive: Vec<SavedDesk>,
    #[serde(default)]
    pub profile_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<f32>,
    #[serde(default, skip_serializing_if = "GlobalFeatureFlags::is_default")]
    pub features: GlobalFeatureFlags,
    /// Whether the Tab Inspector is open. A file of an older version has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inspector_open: bool,
    /// Ordered folding state of the Tab Inspector sections (#539).
    #[serde(
        default,
        deserialize_with = "deserialize_inspector_sections",
        skip_serializing_if = "is_default_inspector_sections"
    )]
    pub inspector_sections: Vec<SavedInspectorSection>,
    /// The switch of `claude_tab` is off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plain_terminal: bool,
}

impl std::ops::Deref for Saved {
    type Target = SavedDesk;
    fn deref(&self) -> &SavedDesk {
        &self.active
    }
}
impl std::ops::DerefMut for Saved {
    fn deref_mut(&mut self) -> &mut SavedDesk {
        &mut self.active
    }
}
impl Saved {
    /// The desk of the Default profile, which may not be the selected one.
    pub(crate) fn default_desk(&self) -> &SavedDesk {
        match self.inactive.first() {
            Some(first) if self.profile_index != 0 => first,
            _ => &self.active,
        }
    }
    pub(crate) fn valid(&self) -> bool {
        let mut ids = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        let first = if self.profile_index == 0 {
            Some(&self.active)
        } else {
            self.inactive.first()
        };
        let mut all = std::iter::once(&self.active).chain(&self.inactive);
        self.profile_index <= self.inactive.len()
            && first.is_some_and(|p| p.profile.native())
            && all.all(|p| {
                let profile = &p.profile;
                profile.binding().valid()
                    && ids.insert(&profile.id)
                    && names.insert(profile.name.to_lowercase())
                    && !profile.name.trim().is_empty()
                    && profile.name.chars().count() <= 48
                    && !profile.name.chars().any(char::is_control)
                    && (!profile.native()
                        || (profile.name == "Default" && !p.workspaces.is_empty()))
                    && p.workspaces.iter().flat_map(|w| &w.tabs).all(|t| {
                        (t.auth_source == crate::profiles::AuthSource::Native) == profile.native()
                    })
            })
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedDesk {
    #[serde(default)]
    pub profile: crate::profiles::Profile,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub filter: String,
    pub selected: usize,
    pub workspaces: Vec<SavedWorkspace>,

    #[serde(default, skip_serializing_if = "SortOrder::is_manual")]
    pub workspace_sort: SortOrder,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedWorkspace {
    #[serde(default)]
    pub worktree_layout: crate::discover::WorktreeLayout,
    pub name: String,
    /// Where its new tabs start.
    #[serde(with = "folder")]
    pub folder: Option<PathBuf>,
    pub selected: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "SortOrder::is_manual")]
    pub tab_sort: SortOrder,
    #[serde(default, skip_serializing_if = "FeatureOverrides::is_default")]
    pub features: FeatureOverrides,
    /// Stable `tab_id` of this workspace's designated console tab (#499).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_tab_id: Option<String>,
    pub tabs: Vec<SavedTab>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedTab {
    #[serde(default, skip_serializing_if = "crate::profiles::AuthSource::native")]
    pub auth_source: crate::profiles::AuthSource,
    /// The stable id of the tab. A file of an older version has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    /// Where its shell is. `None` is the folder of the launch.
    #[serde(with = "folder")]
    pub folder: Option<PathBuf>,
    /// Whether the tab is pinned to the left of the tab strip.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Active Claude Code session ID running in this tab, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_session_id: Option<String>,
    /// A conversation that was not resumed. A file without it loads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_claude_session_id: Option<String>,
    /// More conversations that wait, the newest first (#289). A file without
    /// them loads, and an older version leaves them out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub further_waiting_session_ids: Vec<String>,
    /// The conversation of another agent than Claude Code (#412). An older
    /// version ignores it and leaves it out at its next save.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::other_agent::lenient"
    )]
    pub other_agent: Option<crate::other_agent::AgentSession>,
    /// `--resume` was asked for the conversation and no Claude has been seen
    /// since: a window that attaches meanwhile must not take its absence for an
    /// end of the conversation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume_pending: bool,
    /// Its own conversation was not resumed while another one waits too, and
    /// the tab did not see it since (#289).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_waits: bool,
    /// Optional Claude Code / user session name (e.g. from `/rename`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    /// The last session name the tab had, also after its Claude Code ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub former_name: Option<String>,
    /// Rusterm gave `session_name` (#471). An older version ignores this and
    /// the next field, and leaves them out at its next save.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub named_here: bool,
    /// The name that Claude Code last showed in the tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_name: Option<crate::pane_name::ClaudeName>,
    /// Last known tab status (`"running"` / `"waiting"` / `"done"` / `"failed"` / `"idle"`).
    #[serde(default, alias = "status", skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    /// The effort of the conversations above, by their id (#384).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub claude_efforts: std::collections::BTreeMap<String, String>,
    /// Last known OSC 7501 task summary, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_summary: Option<String>,
    /// Whether this tab's agent was launched read-only (`--role reviewer`, #515).
    /// A file without this field loads as `false`; an unknown value also loads
    /// as `false` without quarantining the file; an older version drops it.
    #[serde(
        default,
        skip_serializing_if = "std::ops::Not::not",
        deserialize_with = "lenient_bool"
    )]
    pub read_only: bool,
    /// Conversation IDs belonging to read-only launches in this tab (Claude IDs
    /// or `agy:<id>` keys, #515 Rule 7). Hand-started conversations are not added.
    /// A file without this field or with an unknown value loads safely; an older
    /// version drops it.
    #[serde(
        default,
        skip_serializing_if = "std::collections::BTreeSet::is_empty",
        deserialize_with = "lenient_string_set"
    )]
    pub read_only_sessions: std::collections::BTreeSet<String>,
    #[serde(default, skip_serializing_if = "FeatureOverrides::is_default")]
    pub features: FeatureOverrides,
}

/// Accepts a boolean; any unrecognized value loads as `false` so a newer or
/// damaged optional field never quarantines `workspaces.json`.
fn lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_bool().unwrap_or(false))
}

/// Accepts an array of strings, ignoring non-array or non-string entries so
/// unknown future shapes never quarantine `workspaces.json`.
fn lenient_string_set<'de, D>(
    deserializer: D,
) -> Result<std::collections::BTreeSet<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let mut set = std::collections::BTreeSet::new();
    if let Some(items) = value.as_array() {
        for item in items {
            if let Some(s) = item.as_str() {
                set.insert(s.to_owned());
            }
        }
    }
    Ok(set)
}

/// A folder as the file writes it: its text, or its bytes when it is not
/// UTF-8.
mod folder {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Name {
        Text(String),
        Bytes { bytes: Vec<u8> },
    }

    pub fn serialize<S: Serializer>(folder: &Option<PathBuf>, to: S) -> Result<S::Ok, S::Error> {
        let name = folder.as_deref().map(|folder| match folder.to_str() {
            Some(text) => Name::Text(text.to_owned()),
            None => Name::Bytes {
                bytes: folder.as_os_str().as_bytes().to_vec(),
            },
        });
        name.serialize(to)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Option<PathBuf>, D::Error> {
        let name = Option::<Name>::deserialize(from)?;
        Ok(name.map(|name| match name {
            Name::Text(text) => text.into(),
            Name::Bytes { bytes } => OsString::from_vec(bytes).into(),
        }))
    }
}

#[derive(Serialize)]
struct Document<'a> {
    version: u32,
    #[serde(flatten)]
    saved: &'a Saved,
}

/// What the start of the window finds.
#[derive(Debug, PartialEq)]
pub(crate) enum Loaded {
    /// No file, or one that was set aside as damaged. It may be written.
    Nothing,
    Legacy(Saved),
    Saved(Saved),
    /// A file that must stay as it is, and why.
    LeaveAlone(String),
}

/// Reads the file. A damaged one gets another name, so that no write
/// replaces it.
pub(crate) fn load(file: &Path) -> Loaded {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Loaded::Nothing,
        Err(error) => return Loaded::LeaveAlone(format!("cannot be read: {error}")),
    };
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    match serde_json::from_slice::<Version>(&bytes) {
        Ok(Version { version }) if version > VERSION => {
            return Loaded::LeaveAlone(format!("is of the newer version {version}"));
        }
        Ok(Version {
            version: version @ (1 | VERSION),
        }) => {
            if let Ok(saved) = serde_json::from_slice::<Saved>(&bytes) {
                if saved.valid() {
                    return if version == 1 {
                        Loaded::Legacy(saved)
                    } else {
                        Loaded::Saved(saved)
                    };
                }
            }
        }
        _ => {}
    }
    match set_aside(file) {
        Ok(kept) => {
            eprintln!(
                "{CLI}: {} is damaged; it is kept as {}",
                file.display(),
                kept.display()
            );
            Loaded::Nothing
        }
        Err(error) => Loaded::LeaveAlone(format!("is damaged and cannot be renamed: {error}")),
    }
}

/// Gives `file` a name that nothing has yet.
fn set_aside(file: &Path) -> io::Result<PathBuf> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let kept = with_suffix(file, &format!("damaged-{}", now.as_nanos()));
    fs::rename(file, &kept)?;
    Ok(kept)
}

fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    name.into()
}

/// Serializes `saved` with the current file format version.
pub(crate) fn serialize_saved(saved: &Saved) -> io::Result<Vec<u8>> {
    let document = Document {
        version: VERSION,
        saved,
    };
    serde_json::to_vec_pretty(&document).map_err(io::Error::other)
}

/// Replaces the file in one step: a temporary file beside it, of this process
/// alone, is filled, flushed to the disk and then renamed over it. So the
/// file is always a whole one, also with two windows.
pub(crate) fn write(file: &Path, saved: &Saved) -> io::Result<()> {
    let folder = file.parent().unwrap_or(Path::new("."));
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    replace(file, &serialize_saved(saved)?)
}

/// The step of [`write`] that puts `bytes` in the place of `file`, which is in a
/// folder that exists.
pub(crate) fn replace(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let folder = file.parent().unwrap_or(Path::new("."));
    let temporary = with_suffix(file, &format!("{}.tmp", std::process::id()));
    let result = fill(&temporary, bytes).and_then(|()| fs::rename(&temporary, file));
    if result.is_err() {
        // The error of the write is the one to report.
        let _ = fs::remove_file(&temporary);
        return result;
    }
    // So that the new name is on the disk too.
    File::open(folder)?.sync_all()
}

fn fill(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut to = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(file)?;
    to.write_all(bytes)?;
    to.sync_all()
}

/// What the thread of a [`Saver`] is asked to write.
enum Change {
    Save(Saved),
    /// Write it now and say how it went.
    Flush(Saved, mpsc::Sender<Result<(), String>>),
}

/// Writes the newest state on a thread of its own: once for many changes in a
/// short time, and always the last one, also when it is dropped.
pub(crate) struct Saver {
    changes: Option<mpsc::Sender<Change>>,
    thread: Option<JoinHandle<()>>,
}

impl Saver {
    /// Queue migration even when the first view equals the v1 document.
    /// Atomic replacement leaves the original inode intact in the backup.
    pub fn migrate(file: PathBuf, legacy: &Saved) -> io::Result<Self> {
        // An older backup stays: after a downgrade, the file that is about to
        // be replaced is newer than it.
        let mut backup = with_suffix(&file, "v1.bak");
        let mut number = 1;
        while let Err(error) = fs::hard_link(&file, &backup) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
            if fs::read(&backup)? == fs::read(&file)? {
                break;
            }
            number += 1;
            backup = with_suffix(&file, &format!("v1.bak.{number}"));
        }
        let saver = Self::new(file, None)?;
        saver.save(legacy.clone());
        Ok(saver)
    }

    /// A saver for `file`, which holds `known` now.
    pub fn new(file: PathBuf, known: Option<Saved>) -> io::Result<Self> {
        Self::writing(QUIET, LONGEST, known, move |saved| write(&file, saved))
    }

    pub(crate) fn writing(
        quiet: Duration,
        longest: Duration,
        mut known: Option<Saved>,
        mut write: impl FnMut(&Saved) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let (changes, inbox) = mpsc::channel::<Change>();
        let thread = std::thread::Builder::new()
            .name("rusterm-store".to_owned())
            .spawn(move || {
                let mut failed = None;
                while let Ok(change) = inbox.recv() {
                    let (mut newest, mut asked) = match change {
                        Change::Save(saved) => (saved, None),
                        Change::Flush(saved, done) => (saved, Some(done)),
                    };
                    let latest = Instant::now() + longest;
                    while asked.is_none() {
                        let left = latest.saturating_duration_since(Instant::now());
                        match inbox.recv_timeout(quiet.min(left)) {
                            Ok(Change::Save(next)) => newest = next,
                            Ok(Change::Flush(next, done)) => {
                                (newest, asked) = (next, Some(done));
                            }
                            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                                break
                            }
                        }
                        if left.is_zero() {
                            break;
                        }
                    }
                    // A flush writes also what is written already: it answers
                    // for the file as it is now.
                    if asked.is_none() && known.as_ref() == Some(&newest) {
                        continue;
                    }
                    let result = write(&newest).map_err(|error| error.to_string());
                    match &result {
                        Ok(()) => {
                            known = Some(newest);
                            failed = None;
                        }
                        // The next change tries again. Each reason is said once.
                        Err(error) => {
                            known = None;
                            if failed.as_ref() != Some(error) {
                                eprintln!("{CLI}: cannot save the workspaces: {error}");
                            }
                            failed = Some(error.clone());
                        }
                    }
                    if let Some(done) = asked {
                        let _ = done.send(result);
                    }
                }
            })?;
        Ok(Self {
            changes: Some(changes),
            thread: Some(thread),
        })
    }

    /// Writes `saved` now and says how it went.
    pub fn flush(&self, saved: Saved, done: mpsc::Sender<Result<(), String>>) {
        if let Some(changes) = &self.changes {
            let _ = changes.send(Change::Flush(saved, done));
        }
    }

    pub fn save(&self, saved: Saved) {
        if let Some(changes) = &self.changes {
            // The thread ends only when this sender is gone.
            let _ = changes.send(Change::Save(saved));
        }
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.changes = None;
        if let Some(thread) = self.thread.take() {
            // A thread that panicked has said so already.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn saved(selected: usize) -> Saved {
        Saved {
            inactive: vec![],
            profile_index: 0,
            inspector_open: false,
            inspector_sections: Vec::new(),
            plain_terminal: false,
            active: SavedDesk {
                filter: String::new(),
                profile: Default::default(),
                selected,
                workspaces: vec![SavedWorkspace {
                    worktree_layout: Default::default(),
                    name: "home".to_owned(),
                    folder: None,
                    selected: 0,
                    pinned: false,
                    tab_sort: SortOrder::Manual,
                    features: FeatureOverrides::default(),
                    console_tab_id: None,
                    tabs: vec![SavedTab {
                        auth_source: Default::default(),
                        tab_id: None,
                        folder: Some("/tmp".into()),
                        pinned: false,
                        claude_session_id: None,
                        waiting_claude_session_id: None,
                        further_waiting_session_ids: Vec::new(),
                        other_agent: None,
                        resume_pending: false,
                        own_waits: false,
                        session_name: None,
                        named_here: false,
                        claude_name: None,
                        former_name: None,
                        last_status: None,
                        task_summary: None,
                        claude_efforts: Default::default(),
                        read_only: false,
                        read_only_sessions: Default::default(),
                        features: FeatureOverrides::default(),
                    }],
                }],
                workspace_sort: SortOrder::Manual,
            },
            font_size: None,
            features: GlobalFeatureFlags::default(),
        }
    }

    /// An empty folder for one test.
    fn scratch(test: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("rusterm-store-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// A saver that notes what it writes, after failing `failures` times.
    fn noting(
        quiet: u64,
        longest: u64,
        failures: usize,
    ) -> (Saver, Arc<Mutex<Vec<usize>>>, mpsc::Receiver<()>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let (tried, tries) = mpsc::channel();
        let noted = Arc::clone(&written);
        let mut left = failures;
        let saver = Saver::writing(
            Duration::from_millis(quiet),
            Duration::from_millis(longest),
            Some(saved(0)),
            move |saved: &Saved| {
                let _ = tried.send(());
                if left > 0 {
                    left -= 1;
                    return Err(io::Error::other("the disk is full"));
                }
                noted.lock().unwrap().push(saved.selected);
                Ok(())
            },
        )
        .unwrap();
        (saver, written, tries)
    }

    #[test]
    fn a_second_migration_keeps_both_backups() {
        let dir = std::env::temp_dir().join(format!("hg-bak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("workspaces.json");
        std::fs::write(dir.join("workspaces.json.v1.bak"), b"first").unwrap();
        let newer = br#"{"version":1,"selected":0,"workspaces":[]}"#;
        std::fs::write(&file, newer).unwrap();
        let legacy: super::Saved = serde_json::from_slice(newer).unwrap();
        drop(super::Saver::migrate(file, &legacy).unwrap());
        let kept = |name: &str| std::fs::read(dir.join(name)).unwrap();
        assert_eq!(kept("workspaces.json.v1.bak"), b"first");
        assert_eq!(kept("workspaces.json.v1.bak.2"), newer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_version_1_file_keeps_every_tab_field_in_version_2() {
        let folder = scratch("v1-fields");
        let file = folder.join("workspaces.json");
        let v1 = serde_json::json!({
            "version": 1,
            "selected": 0,
            "inspector_open": true,
            "workspaces": [{
                "name": "home", "folder": "/tmp", "selected": 0, "pinned": true,
                "tabs": [{
                    "tab_id": "11111111-1111-4111-8111-111111111111",
                    "folder": "/tmp", "pinned": true, "claude_session_id": "abc-1",
                    "session_name": "home:console", "former_name": "home:old"
                }]
            }]
        });
        fs::write(&file, v1.to_string()).unwrap();
        let Loaded::Legacy(saved) = load(&file) else {
            panic!("a version 1 file");
        };
        write(&file, &saved).unwrap();
        let v2: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(v2["version"], 2);
        assert_eq!(v2["inspector_open"], true);
        assert_eq!(v2["workspaces"][0]["pinned"], true);
        assert_eq!(v2["workspaces"][0]["tabs"], v1["workspaces"][0]["tabs"]);
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn validate_default_position_identity_and_tab_binding_before_restore() {
        use crate::profiles::AuthSource;
        let mut s = saved(0);
        let mut work = s.active.clone();
        work.profile.id = "f".repeat(32);
        work.profile.name = "Work".into();
        work.profile.source = AuthSource::OAuth;
        work.workspaces[0].tabs[0].auth_source = AuthSource::ApiKey;
        s.inactive.push(work);
        assert!(s.valid());
        s.profile_index = 1;
        assert!(!s.valid());
        std::mem::swap(&mut s.active, &mut s.inactive[0]);
        assert!(s.valid());
        s.profile_index = 2;
        assert!(!s.valid());
        s.profile_index = 1;
        s.active.profile.name = "default".into();
        assert!(!s.valid());
        s.active.profile.name = "Work".into();
        s.active.workspaces[0].tabs[0].auth_source = AuthSource::Native;
        assert!(!s.valid());
        s.active.workspaces.clear();
        assert!(s.valid());
        s.active.profile.id = "../invalid".into();
        assert!(!s.valid());
    }

    #[test]
    fn many_changes_in_a_short_time_are_one_write() {
        let (saver, written, _) = noting(60_000, 60_000, 0);
        for selected in 1..=100 {
            saver.save(saved(selected));
        }
        drop(saver);
        assert_eq!(*written.lock().unwrap(), [100], "and the last one");
    }

    #[test]
    fn what_the_file_holds_is_not_written_again() {
        let (saver, written, _) = noting(60_000, 60_000, 0);
        saver.save(saved(0));
        drop(saver);
        assert!(written.lock().unwrap().is_empty());
    }

    #[test]
    fn changes_that_keep_coming_are_still_written() {
        let (saver, written, tries) = noting(60_000, 20, 0);
        let start = Instant::now();
        let mut selected = 0;
        while tries.try_recv().is_err() {
            assert!(start.elapsed() < Duration::from_secs(10), "never written");
            selected += 1;
            saver.save(saved(selected));
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(saver);
        assert_eq!(written.lock().unwrap().last(), Some(&selected));
    }

    #[test]
    fn a_write_that_failed_is_tried_again_with_the_next_change() {
        let (saver, written, tries) = noting(1, 1, 2);
        for selected in [1, 2, 3] {
            saver.save(saved(selected));
            tries.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        drop(saver);
        assert_eq!(*written.lock().unwrap(), [3]);
    }

    #[test]
    fn what_is_written_is_read_back() {
        let folder = scratch("round");
        let file = folder.join("deep/workspaces.json");
        let mut state = saved(0);
        state.workspaces[0].name = "退款 流程 🚀".to_owned();
        state.workspaces[0].folder = Some(OsString::from_vec(b"/a/\xff".to_vec()).into());
        write(&file, &state).unwrap();
        assert_eq!(load(&file), Loaded::Saved(state));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_write_that_cannot_finish_leaves_the_file_and_no_other() {
        let folder = scratch("cut");
        let file = folder.join("workspaces.json");
        // A folder where the file should be: the rename fails.
        fs::create_dir_all(file.join("in the way")).unwrap();
        assert!(write(&file, &saved(1)).is_err());
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        assert!(matches!(load(&file), Loaded::LeaveAlone(_)));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_damaged_file_that_cannot_be_renamed_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let folder = scratch("stuck");
        let file = folder.join("workspaces.json");
        fs::write(&file, "garbage").unwrap();
        let mode = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o500);
        let loaded = load(&file);
        mode(0o700);
        assert!(matches!(loaded, Loaded::LeaveAlone(_)), "{loaded:?}");
        assert_eq!(fs::read(&file).unwrap(), b"garbage");
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn two_windows_that_write_at_once_leave_a_whole_file() {
        // Two processes have two temporary names. Threads of one process
        // share theirs, so the second writer stands for another process.
        let folder = scratch("two");
        let file = folder.join("workspaces.json");
        write(&file, &saved(0)).unwrap();
        let other = {
            let file = file.clone();
            let temporary = folder.join("workspaces.json.other.tmp");
            std::thread::spawn(move || {
                for selected in 0..50 {
                    let state = saved(selected);
                    let document = Document {
                        version: VERSION,
                        saved: &state,
                    };
                    fill(&temporary, &serde_json::to_vec(&document).unwrap()).unwrap();
                    fs::rename(&temporary, &file).unwrap();
                }
            })
        };
        for selected in 0..50 {
            write(&file, &saved(selected)).unwrap();
            assert!(matches!(load(&file), Loaded::Saved(_)));
        }
        other.join().unwrap();
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn font_size_round_trips_and_legacy_v1_without_font_size_loads() {
        let folder = scratch("font-size");
        let file = folder.join("workspaces.json");

        // Legacy v1 JSON without `font_size` loads cleanly as `None`.
        let legacy = br#"{
            "version": 1,
            "selected": 0,
            "workspaces": [
                { "name": "home", "folder": null, "selected": 0, "tabs": [{ "folder": "/tmp" }] }
            ]
        }"#;
        fs::write(&file, legacy).unwrap();
        assert_eq!(load(&file), Loaded::Legacy(saved(0)));

        // When `font_size` is None, serialized JSON omits the field.
        write(&file, &saved(0)).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("font_size"), "default omits field:\n{text}");

        // When `font_size` is Some(16.0), it round-trips cleanly under version 2.
        let mut zoomed = saved(0);
        zoomed.font_size = Some(16.0);
        write(&file, &zoomed).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"font_size\": 16.0"), "{text}");
        assert_eq!(load(&file), Loaded::Saved(zoomed));

        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn pinned_round_trips_and_legacy_v1_without_pinned_loads() {
        let folder = scratch("pinned");
        let file = folder.join("workspaces.json");

        // Legacy v1 JSON without `pinned` loads cleanly as `false`.
        let legacy = br#"{
            "version": 1,
            "selected": 0,
            "workspaces": [
                { "name": "home", "folder": null, "selected": 0, "tabs": [{ "folder": "/tmp" }] }
            ]
        }"#;
        fs::write(&file, legacy).unwrap();
        assert_eq!(load(&file), Loaded::Legacy(saved(0)));

        // Unpinned tabs omit `"pinned"` in serialized JSON.
        write(&file, &saved(0)).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("pinned"), "unpinned omits field:\n{text}");

        // Pinned tabs serialize `"pinned": true` and round-trip cleanly under v2.
        let mut with_pin = saved(0);
        with_pin.workspaces[0].tabs[0].pinned = true;
        write(&file, &with_pin).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"pinned\": true"), "{text}");
        assert_eq!(load(&file), Loaded::Saved(with_pin));

        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn claude_session_id_last_status_and_task_summary_round_trip_and_legacy_loads() {
        let folder = scratch("claude-status");
        let file = folder.join("workspaces.json");

        // Legacy v1 JSON without the new optional fields loads cleanly.
        let legacy = br#"{
            "version": 1,
            "selected": 0,
            "workspaces": [
                { "name": "home", "folder": null, "selected": 0, "tabs": [{ "folder": "/tmp" }] }
            ]
        }"#;
        fs::write(&file, legacy).unwrap();
        assert_eq!(load(&file), Loaded::Legacy(saved(0)));

        // None values are omitted in serialized JSON.
        write(&file, &saved(0)).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("claude_session_id"), "{text}");
        assert!(!text.contains("session_name"), "{text}");
        assert!(!text.contains("last_status"), "{text}");
        assert!(!text.contains("task_summary"), "{text}");

        // Round-trip all statuses + claude_session_id + session_name + task_summary under version 2.
        for status in ["running", "waiting", "done", "failed", "idle"] {
            let mut state = saved(0);
            let tab = &mut state.workspaces[0].tabs[0];
            tab.claude_session_id = Some("550e8400-e29b-41d4-a716-446655440000".to_owned());
            tab.session_name = Some("qa:console".to_owned());
            tab.last_status = Some(status.to_owned());
            tab.task_summary = Some("Refactoring auth middleware".to_owned());
            write(&file, &state).unwrap();
            let text = fs::read_to_string(&file).unwrap();
            assert!(
                text.contains("\"claude_session_id\": \"550e8400-e29b-41d4-a716-446655440000\""),
                "{text}"
            );
            assert!(text.contains("\"session_name\": \"qa:console\""), "{text}");
            assert!(
                text.contains(&format!("\"last_status\": \"{status}\"")),
                "{text}"
            );
            assert!(
                text.contains("\"task_summary\": \"Refactoring auth middleware\""),
                "{text}"
            );
            assert_eq!(load(&file), Loaded::Saved(state));
        }

        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn workspace_pin_and_sort_orders_round_trip_and_legacy_v1_loads() {
        let folder = scratch("sort-pin");
        let file = folder.join("workspaces.json");

        // Legacy v1 JSON without `workspace_sort`, `pinned`, or `tab_sort` loads cleanly.
        let legacy = br#"{
            "version": 1,
            "selected": 0,
            "workspaces": [
                { "name": "home", "folder": null, "selected": 0, "tabs": [{ "folder": "/tmp" }] }
            ]
        }"#;
        fs::write(&file, legacy).unwrap();
        assert_eq!(load(&file), Loaded::Legacy(saved(0)));

        // Defaults omit `workspace_sort`, `pinned`, and `tab_sort`.
        write(&file, &saved(0)).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("workspace_sort"), "{text}");
        assert!(!text.contains("tab_sort"), "{text}");
        assert!(!text.contains("pinned"), "{text}");

        // Non-default values serialize and round-trip cleanly under version 2.
        let mut custom = saved(0);
        custom.workspace_sort = SortOrder::Status;
        custom.workspaces[0].pinned = true;
        custom.workspaces[0].tab_sort = SortOrder::Name;
        write(&file, &custom).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"workspace_sort\": \"status\""), "{text}");
        assert!(text.contains("\"pinned\": true"), "{text}");
        assert!(text.contains("\"tab_sort\": \"name\""), "{text}");
        assert_eq!(load(&file), Loaded::Saved(custom));

        fs::remove_dir_all(folder).unwrap();
    }

    /// The handoff (#125): the old window keeps its saver while the new one
    /// starts, so a change made during the wait is written.
    #[test]
    fn a_change_made_while_a_restart_waits_is_written() {
        let folder = scratch("handoff-wait");
        let file = folder.join("workspaces.json");
        let saver = Saver::new(file.clone(), None).unwrap();
        saver.save(saved(1));
        // The restart is requested; the window does not drop the saver.
        saver.save(saved(2));
        // The new window never starts: the old window keeps running and keeps saving.
        saver.save(saved(3));
        drop(saver);
        assert_eq!(load(&file), Loaded::Saved(saved(3)));
        fs::remove_dir_all(folder).unwrap();
    }

    /// The saver was dropped for the handoff, and the new window then failed:
    /// a saver made again from the state last written keeps the later changes.
    #[test]
    fn a_saver_made_again_after_a_failed_handoff_writes_later_changes() {
        let folder = scratch("handoff-again");
        let file = folder.join("workspaces.json");
        let saver = Saver::new(file.clone(), None).unwrap();
        saver.save(saved(1));
        drop(saver);
        assert_eq!(load(&file), Loaded::Saved(saved(1)));
        let again = Saver::new(file.clone(), Some(saved(1))).unwrap();
        again.save(saved(4));
        drop(again);
        assert_eq!(load(&file), Loaded::Saved(saved(4)));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn workspace_console_tab_id_round_trips_and_defaults_to_none() {
        let folder = scratch("console-tab-id");
        let file = folder.join("workspaces.json");

        // Omitted when unset so older versions ignore cleanly.
        let unset = saved(0);
        write(&file, &unset).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("console_tab_id"), "{text}");
        assert_eq!(load(&file), Loaded::Saved(unset));

        // Round-trips when set.
        let mut with_console = saved(0);
        with_console.workspaces[0].console_tab_id = Some("tab-uuid-console".to_owned());
        write(&file, &with_console).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(
            text.contains("\"console_tab_id\": \"tab-uuid-console\""),
            "{text}"
        );
        assert_eq!(load(&file), Loaded::Saved(with_console));

        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn saved_tab_read_only_defaults_false_omits_false_and_round_trips_true() {
        let without: SavedTab = serde_json::from_value(serde_json::json!({
            "folder": "/tmp"
        }))
        .expect("file without read_only loads");
        assert!(!without.read_only);
        let written_false = serde_json::to_value(&without).unwrap();
        assert!(
            written_false.get("read_only").is_none(),
            "read_only=false should be omitted: {written_false}"
        );

        let mut ro = without;
        ro.read_only = true;
        let written_true = serde_json::to_value(&ro).unwrap();
        assert_eq!(written_true["read_only"], true);
        let back: SavedTab = serde_json::from_value(written_true).unwrap();
        assert!(back.read_only);
        assert!(back.read_only_sessions.is_empty());

        let mut with_ids = back;
        with_ids.read_only_sessions.insert("conv-ro".to_owned());
        with_ids.read_only_sessions.insert("agy:a1".to_owned());
        let written_ids = serde_json::to_value(&with_ids).unwrap();
        let back_ids: SavedTab = serde_json::from_value(written_ids).unwrap();
        assert!(back_ids.read_only_sessions.contains("conv-ro"));
        assert!(back_ids.read_only_sessions.contains("agy:a1"));

        // Unknown values in optional read-only fields must load without error.
        let unknown: SavedTab = serde_json::from_value(serde_json::json!({
            "folder": "/tmp",
            "read_only": "maybe",
            "read_only_sessions": ["valid-id", 42, null, {"nested": true}]
        }))
        .expect("unknown read-only field values load leniently");
        assert!(!unknown.read_only);
        assert_eq!(unknown.read_only_sessions.len(), 1);
        assert!(unknown.read_only_sessions.contains("valid-id"));
    }

    #[test]
    fn profile_roles_round_trip_and_malformed_roles_never_quarantine() {
        let folder = scratch("profile-roles");
        let file = folder.join("workspaces.json");

        // Malformed top-level `roles` (string instead of object) must load cleanly,
        // create no `.damaged-*` quarantine file, and preserve the raw JSON value.
        let malformed = serde_json::json!({
            "version": 2,
            "profile": {
                "id": "default",
                "name": "Default",
                "roles": "corrupt-value"
            },
            "selected": 0,
            "workspaces": [{
                "name": "home",
                "folder": "/tmp",
                "selected": 0,
                "tabs": [{ "folder": "/tmp" }]
            }]
        });
        fs::write(&file, malformed.to_string()).unwrap();
        let Loaded::Saved(loaded) = load(&file) else {
            panic!("malformed roles must never quarantine workspaces.json");
        };
        assert!(!loaded.active.profile.roles.warnings().is_empty());
        let damaged: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("damaged"))
            .collect();
        assert!(damaged.is_empty(), "unexpected quarantine: {damaged:?}");

        write(&file, &loaded).unwrap();
        let saved_back: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved_back["profile"]["roles"], "corrupt-value");

        // Valid roles + unknown future role + extra field round-trip verbatim.
        let future = serde_json::json!({
            "version": 2,
            "profile": {
                "id": "default",
                "name": "Default",
                "roles": {
                    "console": { "agent": "claude", "model": "sonnet", "effort": "medium", "auth_slot": "x" },
                    "reviewer": { "agent": "codex", "model": "gpt-6.3-astra", "effort": "persistent" },
                    "architect": { "agent": "agy" }
                }
            },
            "selected": 0,
            "workspaces": [{
                "name": "home",
                "folder": "/tmp",
                "selected": 0,
                "tabs": [{ "folder": "/tmp" }]
            }]
        });
        fs::write(&file, future.to_string()).unwrap();
        let Loaded::Saved(loaded_future) = load(&file) else {
            panic!("future roles must load cleanly");
        };
        write(&file, &loaded_future).unwrap();
        let future_back: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(future_back["profile"]["roles"], future["profile"]["roles"]);

        // Three-role file (without `planner`) loads with no warnings, keeps
        // console's saved effort, and does not insert `planner` on save.
        let three_roles = serde_json::json!({
            "version": 2,
            "profile": {
                "id": "default",
                "name": "Default",
                "roles": {
                    "console": { "agent": "claude", "model": "opus", "effort": "high" },
                    "worker": { "agent": "agy", "model": "gemini-helium", "effort": "high" },
                    "reviewer": { "agent": "codex", "model": "gpt-6.3-astra", "effort": "persistent" }
                }
            },
            "selected": 0,
            "workspaces": [{
                "name": "home",
                "folder": "/tmp",
                "selected": 0,
                "tabs": [{ "folder": "/tmp" }]
            }]
        });
        fs::write(&file, three_roles.to_string()).unwrap();
        let Loaded::Saved(loaded_three) = load(&file) else {
            panic!("three-role file must load cleanly");
        };
        assert!(
            loaded_three.active.profile.roles.warnings().is_empty(),
            "{:?}",
            loaded_three.active.profile.roles.warnings()
        );
        write(&file, &loaded_three).unwrap();
        let three_back: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            three_back["profile"]["roles"],
            three_roles["profile"]["roles"]
        );

        // Explicit `"roles": null` warns, never quarantines, and preserves `null` on save.
        let explicit_null = serde_json::json!({
            "version": 2,
            "profile": {
                "id": "default",
                "name": "Default",
                "roles": null
            },
            "selected": 0,
            "workspaces": [{
                "name": "home",
                "folder": "/tmp",
                "selected": 0,
                "tabs": [{ "folder": "/tmp" }]
            }]
        });
        fs::write(&file, explicit_null.to_string()).unwrap();
        let Loaded::Saved(loaded_null) = load(&file) else {
            panic!("explicit null roles must never quarantine workspaces.json");
        };
        assert!(!loaded_null.active.profile.roles.warnings().is_empty());
        write(&file, &loaded_null).unwrap();
        let null_back: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(
            null_back["profile"].get("roles"),
            Some(&serde_json::Value::Null),
            "{null_back}"
        );

        fs::remove_dir_all(folder).unwrap();
    }
}
