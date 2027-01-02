//! What the "New workspace" dialog holds, and what it asks of the file
//! system. The questions run on threads of their own: a folder may be large,
//! or on a disk that does not answer.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

use crate::discover::{self, WorktreeLayout};

/// The most folders that are listed.
const ROWS: usize = 50;

/// Folders of the home folder that macOS guards. Looking into one can make
/// it ask the user for access, which a list of names must not do.
const GUARDED: [&str; 7] = [
    "desktop",
    "documents",
    "downloads",
    "library",
    "movies",
    "music",
    "pictures",
];

/// A folder listing request for the dialog.
pub(crate) struct ListQuery {
    /// The text currently in the Folder field (or `""` when opened empty).
    pub text: String,
    /// When true, list child folders inside `text` rather than siblings matching it.
    pub inside: bool,
}

/// Reads on a thread of its own, one request at a time. While a read goes on,
/// only the newest of the requests that came after waits, so a disk that does
/// not answer holds one thread and no more.
pub(crate) struct Newest<T = String> {
    waiting: Arc<(Mutex<Waiting<T>>, Condvar)>,
    read: Arc<dyn Fn(T) + Send + Sync>,
}

struct Waiting<T> {
    next: Option<T>,
    /// A thread is there to take `next`.
    busy: bool,
}

impl<T> Default for Waiting<T> {
    fn default() -> Self {
        Self {
            next: None,
            busy: false,
        }
    }
}

impl<T: Send + 'static> Newest<T> {
    pub fn new(read: impl Fn(T) + Send + Sync + 'static) -> Self {
        Self {
            waiting: Arc::default(),
            read: Arc::new(read),
        }
    }

    pub fn ask(&self, item: T) {
        let mut waiting = self
            .waiting
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        waiting.next = Some(item);
        if std::mem::replace(&mut waiting.busy, true) {
            return;
        }
        let (waiting, read) = (Arc::clone(&self.waiting), Arc::clone(&self.read));
        std::thread::spawn(move || loop {
            let item = {
                let (waiting, idle) = &*waiting;
                let mut waiting = waiting.lock().unwrap_or_else(PoisonError::into_inner);
                let next = waiting.next.take();
                waiting.busy = next.is_some();
                match next {
                    Some(item) => item,
                    None => {
                        idle.notify_all();
                        return;
                    }
                }
            };
            read(item);
        });
    }

    /// Waits until the newest is done, but not after `end`.
    pub fn flush(&self, end: Instant) {
        let (waiting, idle) = &*self.waiting;
        let mut waiting = waiting.lock().unwrap_or_else(PoisonError::into_inner);
        while waiting.busy {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            waiting = idle
                .wait_timeout(waiting, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// A folder that matches what is typed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Row {
    /// The path as the field writes it, with the typed `~`.
    pub path: String,
    /// The folder is a git checkout.
    pub git: bool,
}

/// What a new workspace on a folder starts with (`docs/worktree-layout.md`).
#[derive(Default)]
pub(crate) struct Start {
    pub name: String,
    pub layout: WorktreeLayout,
}

impl Start {
    /// For the folder of a workspace that is made. It reads the disk.
    pub fn of(folder: &Path) -> Self {
        Self {
            name: discover::real_name(folder),
            layout: discover::default_layout(folder),
        }
    }
}

/// An answer to a question about the text `text` of the Folder field.
pub(crate) enum Answer {
    Listed {
        text: String,
        rows: Vec<Row>,
        start: Start,
    },
    Checked {
        text: String,
        folder: Result<(PathBuf, Start), &'static str>,
    },
    Picked(PathBuf),
    /// The main checkout of the repository that holds the folder of a workspace.
    Checkout {
        folder: PathBuf,
        main: PathBuf,
    },
    /// Whether a profile may be removed, for the question with this number.
    ProfileIdle(u64, Result<(), String>),
    /// The switch of the telemetry panel with this number has arrived, or was
    /// given up.
    Switched(u64),
}

/// The stable DOM ID of the Folder text field in the "New workspace" dialog.
pub(crate) const FOLDER_FIELD: &str = "workspace-folder";

/// The open "New workspace" or "Workspace settings" dialog.
#[derive(Default)]
pub(crate) struct Form {
    /// The layout, once the user has chosen it (or pre-filled in Edit mode).
    pub layout: Option<WorktreeLayout>,
    /// The layout that the last answer about the folder gave.
    pub default_layout: WorktreeLayout,
    /// The name that the folder of the text `rows_for` gives.
    default_name: String,
    /// `None` when creating a new workspace, `Some(index)` when editing an
    /// The stable key of the workspace being edited (`ws.key.number()`), or
    /// `None` when creating a new workspace.
    pub editing: Option<u64>,
    pub folder: String,
    /// The name, once the user has edited it (or pre-filled in Edit mode).
    pub name: Option<String>,
    /// The last list that fit what was typed.
    pub rows: Vec<Row>,
    /// The text `rows` are for. They stay in sight while another is read.
    rows_for: String,
    /// The row the user went to. It is one of `rows`.
    chosen: Option<usize>,
    /// Why the folder cannot be used.
    pub error: Option<&'static str>,
    /// Why the workspace name was refused (`#561`).
    pub name_error: Option<String>,
    /// The main checkout of the folder that the workspace has.
    pub checkout: Option<PathBuf>,
    /// Create/Save was asked for and the folder is being looked at.
    pub checking: bool,
    /// Where keyboard focus was before opening the dialog (e.g. `workspace-filter`).
    pub return_focus_to: Option<String>,
}

impl Form {
    pub fn with_return_focus(return_focus_to: Option<String>) -> Self {
        Self {
            return_focus_to,
            ..Self::default()
        }
    }

    /// Opens the dialog pre-filled for editing an existing workspace.
    pub fn for_edit(
        workspace_key: u64,
        folder: String,
        name: String,
        layout: WorktreeLayout,
        return_focus_to: Option<String>,
    ) -> Self {
        Self {
            layout: Some(layout),
            editing: Some(workspace_key),
            folder,
            name: Some(name),
            return_focus_to,
            ..Self::default()
        }
    }

    /// The stable ID of the Folder field (`caret_at_end_on_value_change` keeps
    /// the caret at the end after completion without swapping IDs).
    pub fn folder_field(&self) -> &'static str {
        FOLDER_FIELD
    }
    /// A folder of the list was taken.
    pub fn take_folder(&mut self, path: String) {
        self.type_folder(path);
    }

    /// The Folder field has another text.
    pub fn type_folder(&mut self, text: String) {
        self.folder = text;
        self.error = None;
        self.checking = false;
        self.chosen = None;
    }

    /// The folders for the text that is in the field arrived.
    pub fn list_arrived(&mut self, rows: Vec<Row>, start: Start) {
        self.default_layout = start.layout;
        self.default_name = start.name;
        self.rows = rows;
        self.rows_for.clone_from(&self.folder);
        self.chosen = None;
    }

    /// The chosen row of the list, if the user went to one.
    pub fn chosen(&self) -> Option<usize> {
        self.chosen
    }

    /// Whether the rows are those of the text in the field.
    fn rows_fit(&self) -> bool {
        self.rows_for == self.folder && !self.rows.is_empty()
    }

    /// Goes to the next row, or to the previous one, around the ends.
    pub fn choose(&mut self, forward: bool) {
        if !self.rows_fit() {
            return;
        }
        let count = self.rows.len();
        self.chosen = Some(match self.chosen {
            Some(row) => crate::step(row, count, forward),
            None if forward => 0,
            None => count - 1,
        });
    }

    /// The folder that completing the text takes: that of the chosen row, or
    /// else of the first one.
    pub fn completion(&self) -> Option<String> {
        self.rows_fit()
            .then(|| self.rows[self.chosen.unwrap_or(0)].path.clone())
    }

    /// The layout of the workspace, and the choice that is shown.
    pub fn layout(&self) -> WorktreeLayout {
        self.layout.unwrap_or(self.default_layout)
    }

    /// What the Name field shows: the name that the folder gives until the
    /// user writes one. Until the folder was looked at, only its path counts.
    /// When following the folder, returns the free name (`#561`).
    pub fn name_shown(
        &self,
        home: Option<&Path>,
        taken: &[crate::unique_names::TakenWorkspace],
    ) -> String {
        match &self.name {
            Some(name) => name.clone(),
            None => {
                let raw = if self.rows_for == self.folder {
                    self.default_name.clone()
                } else {
                    expanded(&self.folder, home).map_or_else(String::new, |path| {
                        discover::default_name(Some(&without_dots(&path)))
                    })
                };
                if raw.is_empty() {
                    raw
                } else {
                    crate::unique_names::decide_workspace_auto(taken, &raw)
                }
            }
        }
    }

    /// The name of the workspace. `default` is the one that its folder gives.
    #[cfg(test)]
    pub fn name_or(&self, default: &str) -> String {
        match self.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.replace(char::is_control, "?"),
            _ => default.to_owned(),
        }
    }
}

/// `path` with each `..` taken out along with the part before it. It reads
/// nothing, so a link before a `..` can make it differ from the disk; the
/// workspace takes its folder and name from the disk.
fn without_dots(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                plain.pop();
            }
            part => plain.push(part),
        }
    }
    plain
}

/// The path that `text` names, without the spaces around it. `~` stands for
/// `home`. `None` for a text that is not a full path.
fn expanded(text: &str, home: Option<&Path>) -> Option<PathBuf> {
    let text = text.trim();
    if text == "~" {
        return home.map(Path::to_path_buf);
    }
    match text.strip_prefix("~/") {
        Some(rest) => home.map(|home| home.join(rest.trim_start_matches('/'))),
        None => text.starts_with('/').then(|| PathBuf::from(text)),
    }
}

/// The starting folder for the native Finder chooser, resolved from the
/// current `Folder` field text (`~` expanded), falling back to `$HOME/repos`
/// when it exists or `$HOME`.
pub(crate) fn initial_pick_dir(text: &str, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = expanded(text, home) {
        if path.is_dir() {
            return Some(path);
        }
        if let Some(parent) = path.parent().filter(|parent| parent.is_dir()) {
            return Some(parent.to_path_buf());
        }
    }
    let home = home?;
    let repos = home.join("repos");
    if repos.is_dir() {
        Some(repos)
    } else {
        Some(home.to_path_buf())
    }
}

/// The folders that match `text`: those in the folder before its last `/`
/// whose names start with what follows it. Capitals do not matter. When
/// `text` is empty, lists the subfolders of `home`.
pub(crate) fn matching(text: &str, home: Option<&Path>) -> Vec<Row> {
    let text = text.trim();
    let text = if text.is_empty() || text == "~" {
        "~/"
    } else {
        text
    };
    let Some(cut) = text.rfind('/') else {
        return Vec::new();
    };
    let (parent, typed) = text.split_at(cut + 1);
    let Some(entries) = expanded(parent, home).and_then(|path| std::fs::read_dir(path).ok()) else {
        return Vec::new();
    };
    let start = typed.to_lowercase();
    let mut found: Vec<(String, String, std::fs::DirEntry)> = entries
        .flatten()
        .filter_map(|entry| {
            // A name that the field cannot hold is not offered.
            let name = entry.file_name().into_string().ok()?;
            let hidden = name.starts_with('.') && !typed.starts_with('.');
            let lower = name.to_lowercase();
            let fits = !hidden && lower.starts_with(&start) && !name.contains(char::is_control);
            fits.then_some((lower, name, entry))
        })
        .collect();
    found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    found
        .into_iter()
        .filter_map(|(_, name, entry)| {
            let git = git_mark(&entry, home)?;
            Some(Row {
                path: format!("{parent}{name}"),
                git,
            })
        })
        .take(ROWS)
        .collect()
}

/// What a new workspace on the folder that `text` names starts with. A guarded
/// folder is not looked into: the user may still be typing.
pub(crate) fn start_for(text: &str, home: Option<&Path>) -> Start {
    let Some(folder) = expanded(text, home) else {
        return Start::default();
    };
    let real = std::fs::canonicalize(&folder).unwrap_or_else(|_| without_dots(&folder));
    let guarded = |path: &Path| guarded_depth(path, home);
    // Where a link leads is not what the user typed.
    let closed = guarded(&real).is_some()
        && guarded(&folder).is_none_or(|(depth, name)| depth == 1 || name == "library");
    Start {
        name: discover::default_name(Some(&real)),
        layout: if closed {
            discover::layout_of_main(&real)
        } else {
            discover::default_layout(&folder)
        },
    }
}

/// Whether the folder behind `entry` gets the git mark. `None` when there is
/// no folder behind it. The type that the listing gave is used, so that only
/// a link is followed, and a guarded folder is not looked into.
fn git_mark(entry: &std::fs::DirEntry, home: Option<&Path>) -> Option<bool> {
    let kind = entry.file_type().ok()?;
    let mut folder = entry.path();
    let closed = if kind.is_symlink() {
        folder = std::fs::canonicalize(folder).ok()?;
        if !folder.is_dir() {
            return None;
        }
        // Where a link leads is not what the user typed.
        guarded_depth(&folder, home).is_some()
    } else if kind.is_dir() {
        // Its contents were asked for when it is deeper than the home folder.
        guarded_depth(&folder, home).is_some_and(|(depth, name)| depth == 1 || name == "library")
    } else {
        return None;
    };
    Some(!closed && folder.join(".git").exists())
}

/// For a folder that is or is inside a guarded one: how many levels below the
/// home folder it is, and the name of the guarded one. Volumes are guarded
/// too.
fn guarded_depth(folder: &Path, home: Option<&Path>) -> Option<(usize, String)> {
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    let folder = lower(folder);
    if folder.parent() == Some(Path::new("/volumes")) {
        return Some((1, String::new()));
    }
    let rest = folder.strip_prefix(lower(home?)).ok()?;
    let first = rest.components().next()?.as_os_str().to_str()?;
    GUARDED
        .contains(&first)
        .then(|| (rest.components().count(), first.to_owned()))
}

/// The folder that `text` names, if a shell can start in it and its files
/// can be listed. The error is what the field says.
pub(crate) fn usable(text: &str, home: Option<&Path>) -> Result<PathBuf, &'static str> {
    const CLOSED: &str = "This folder cannot be opened.";
    if text.trim().is_empty() {
        return Err("Enter a folder.");
    }
    let path = expanded(text, home).ok_or("Use a full path, or one that starts with ~.")?;
    let found = std::fs::metadata(&path).map_err(|error| match error.kind() {
        ErrorKind::NotFound => "There is no such folder.",
        ErrorKind::NotADirectory => "This is not a folder.",
        _ => CLOSED,
    })?;
    if !found.is_dir() {
        return Err("This is not a folder.");
    }
    // Entering a folder and listing it are two permissions.
    std::fs::metadata(path.join(".")).map_err(|_| CLOSED)?;
    std::fs::read_dir(&path).map_err(|_| CLOSED)?;
    // The last part of such a path is not the name of the folder.
    if path.components().any(|part| part == Component::ParentDir) {
        return std::fs::canonicalize(path).map_err(|_| CLOSED);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tilde_is_the_given_home() {
        let home = Some(Path::new("/Users/a"));
        let path = |text: &str| expanded(text, home);
        assert_eq!(path("~"), Some("/Users/a".into()));
        assert_eq!(path("~/dev"), Some("/Users/a/dev".into()));
        assert_eq!(path("~//dev"), Some("/Users/a/dev".into()));
        assert_eq!(path("/dev"), Some("/dev".into()));
        assert_eq!(path("~b"), None);
        assert_eq!(path("dev"), None);
        assert_eq!(expanded("~", None), None);
    }

    #[test]
    fn a_name_is_the_last_part_of_a_folder() {
        let name = |path| Form::default().name_or(&Start::of(Path::new(path)).name);
        assert_eq!(name("/a/b/"), "b");
        assert_eq!(name("/"), "/");
    }

    #[test]
    fn no_layout_looks_into_a_protected_folder_of_the_home() {
        let home = home(
            "layout",
            &["repo/main/.git/worktrees/w", "Documents/deep", "plain"],
        );
        let gitdir = home.join("repo/main/.git/worktrees/w");
        for folder in ["Documents", "Documents/deep", "plain"] {
            let link = format!("gitdir: {}\n", gitdir.display());
            std::fs::write(home.join(folder).join(".git"), link).unwrap();
        }
        std::os::unix::fs::symlink(home.join("Documents/deep"), home.join("link")).unwrap();
        let layouts = ["~/plain", "~/Documents", "~/Documents/deep", "~/link"]
            .map(|text| start_for(text, Some(&home)).layout);
        std::fs::remove_dir_all(&home).unwrap();
        use WorktreeLayout::{Alongside, Grouped};
        // The folder in it is one that the user chose to look into.
        assert_eq!(layouts, [Alongside, Grouped, Alongside, Grouped]);
    }

    #[test]
    fn a_text_without_a_folder_part_lists_nothing() {
        assert!(matching("", None).is_empty());
        assert!(matching("dev", None).is_empty());
        assert!(matching("dev/", None).is_empty());
        assert!(matching("/no such folder here/", None).is_empty());
    }

    #[test]
    fn a_path_through_a_file_is_not_a_folder() {
        let file = std::env::current_exe().unwrap();
        let through = format!("{}/x", file.display());
        assert_eq!(usable(&through, None), Err("This is not a folder."));
    }

    /// A form in which `text` is typed and these folders are listed for it.
    fn listed(text: &str, paths: &[&str]) -> Form {
        let mut form = Form::default();
        form.type_folder(text.to_owned());
        form.list_arrived(
            paths
                .iter()
                .map(|path| Row {
                    path: (*path).to_owned(),
                    git: false,
                })
                .collect(),
            Start::default(),
        );
        form
    }

    #[test]
    fn no_row_is_chosen_until_one_is_asked_for() {
        assert_eq!(listed("/a", &["/ab", "/ac"]).chosen(), None);
    }

    #[test]
    fn next_and_previous_go_around_the_rows() {
        let mut form = listed("/a", &["/ab", "/ac", "/ad"]);
        let mut seen = Vec::new();
        for forward in [true, true, true, true, false, false] {
            form.choose(forward);
            seen.push(form.chosen().unwrap());
        }
        assert_eq!(seen, [0, 1, 2, 0, 2, 1]);
        let mut from_the_end = listed("/a", &["/ab", "/ac", "/ad"]);
        from_the_end.choose(false);
        assert_eq!(from_the_end.chosen(), Some(2));
    }

    #[test]
    fn completing_takes_the_chosen_row_or_else_the_first() {
        let mut form = listed("/a", &["/ab", "/ac"]);
        assert_eq!(form.completion().as_deref(), Some("/ab"));
        form.choose(true);
        form.choose(true);
        assert_eq!(form.completion().as_deref(), Some("/ac"));
    }

    #[test]
    fn without_rows_there_is_nothing_to_choose() {
        let mut form = listed("/a", &[]);
        form.choose(true);
        form.choose(false);
        assert_eq!(form.chosen(), None);
        assert_eq!(form.completion(), None);
    }

    #[test]
    fn rows_of_another_text_are_not_chosen() {
        let mut form = listed("/a", &["/ab"]);
        form.choose(true);
        form.type_folder("/x".to_owned());
        assert_eq!(form.chosen(), None, "the choice goes with the text");
        form.choose(true);
        assert_eq!(form.chosen(), None, "the list is not there yet");
        assert_eq!(form.completion(), None);
    }

    #[test]
    fn a_new_list_has_no_chosen_row() {
        let mut form = listed("/a", &["/ab", "/ac"]);
        form.choose(false);
        form.list_arrived(Vec::new(), Start::default());
        assert_eq!(form.chosen(), None);
    }

    /// A home folder of its own with these folders in it.
    fn home(test: &str, folders: &[&str]) -> PathBuf {
        let home = std::env::temp_dir().join(format!("rusterm-{test}-{}", std::process::id()));
        for folder in folders {
            std::fs::create_dir_all(home.join(folder)).unwrap();
        }
        std::fs::canonicalize(home).unwrap()
    }

    /// The listed folders with whether each has the git mark.
    fn marks(text: &str, home: &Path) -> Vec<(String, bool)> {
        matching(text, Some(home))
            .into_iter()
            .map(|row| (row.path, row.git))
            .collect()
    }

    fn row(path: &str, git: bool) -> (String, bool) {
        (path.to_owned(), git)
    }

    #[test]
    fn no_git_mark_looks_into_a_protected_folder_of_the_home() {
        let home = home(
            "protected",
            &[
                "Desktop/.git",
                "documents/.git",
                "documents/repo/.git",
                "Downloads/.git",
                "Library/.git",
                "Library/Mobile Documents/.git",
                "plain/.git",
            ],
        );
        std::os::unix::fs::symlink(home.join("documents"), home.join("to-documents")).unwrap();
        std::os::unix::fs::symlink(home.join("plain"), home.join("to-plain")).unwrap();
        std::fs::write(home.join("file"), "").unwrap();
        std::os::unix::fs::symlink(home.join("file"), home.join("to-file")).unwrap();
        let listed = marks("~/", &home);
        // The folder that the user typed is one they chose to look into.
        let inside = marks("~/documents/", &home);
        let library = marks("~/Library/", &home);
        std::fs::remove_dir_all(&home).unwrap();
        assert_eq!(
            listed,
            [
                row("~/Desktop", false),
                row("~/documents", false),
                row("~/Downloads", false),
                row("~/Library", false),
                row("~/plain", true),
                row("~/to-documents", false),
                row("~/to-plain", true),
            ]
        );
        assert_eq!(inside, [row("~/documents/repo", true)]);
        assert_eq!(library, [row("~/Library/Mobile Documents", false)]);
    }

    #[test]
    fn a_volume_is_guarded_and_what_is_on_it_is_not() {
        let home = Some(Path::new("/Users/someone"));
        assert!(guarded_depth(Path::new("/Volumes/disk"), home).is_some());
        assert!(guarded_depth(Path::new("/Volumes/disk/folder"), home).is_none());
        assert!(guarded_depth(Path::new("/usr/share"), home).is_none());
    }

    #[test]
    fn empty_text_lists_home_subfolders_without_probing_guarded_ones() {
        let home = home(
            "empty-home",
            &["Desktop/.git", "repos/.git", ".hidden/.git"],
        );
        let listed = marks("", &home);
        std::fs::remove_dir_all(&home).unwrap();
        assert_eq!(listed, [row("~/Desktop", false), row("~/repos", true)]);
    }

    #[test]
    fn initial_pick_dir_prefers_typed_folder_then_repos_then_home() {
        let home = home("pick-dir", &["repos/app", "other"]);
        assert_eq!(
            initial_pick_dir("~/other", Some(&home)),
            Some(home.join("other"))
        );
        // Partial child path falls back to its existing parent.
        assert_eq!(
            initial_pick_dir("~/repos/nonexistent", Some(&home)),
            Some(home.join("repos"))
        );
        // Empty input prefers `$HOME/repos` when present.
        assert_eq!(initial_pick_dir("", Some(&home)), Some(home.join("repos")));
        // Without `$HOME/repos`, falls back to `$HOME`.
        std::fs::remove_dir_all(home.join("repos")).unwrap();
        assert_eq!(initial_pick_dir("", Some(&home)), Some(home.clone()));
        assert_eq!(initial_pick_dir("", None), None);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
