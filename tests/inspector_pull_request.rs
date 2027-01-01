//! The pull request line of the Tab Inspector in the window (issue 65). A
//! stub `gh` on `PATH` answers, and no test makes a network request.

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rusterm::Launch;
use serde_json::{json, Value};
use support::{sh, Scratch, Window};

const WIDE: (f32, f32) = (1280., 800.);

const GH_FOUND: &str = r#"[{"number":65,"title":"Inspector: show the pull request","url":"https://github.com/owner/repo/pull/65","reviewDecision":"APPROVED","statusCheckRollup":[{"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"}]}]"#;

fn report(body: &str) -> String {
    format!("printf '\\033]7501;{body}\\033\\\\'")
}

fn saved(folder: &Path) -> Value {
    json!({
        "version": 1,
        "selected": 0,
        "workspaces": [{
            "name": "home",
            "folder": null,
            "selected": 0,
            "tabs": [{ "folder": folder.to_str().unwrap() }],
        }],
    })
}

fn keeping(file: &Path, script: &str) -> Window {
    let script = script.to_owned();
    let mut window = Window::keeping(
        move || {
            Ok(Launch {
                options: sh(&script),
                fallback: false,
            })
        },
        file.to_path_buf(),
    );
    window.resize(WIDE.0, WIDE.1);
    window
}

/// A folder that git reads as a checkout of `main` on GitHub. No git program runs.
fn checkout(folder: &Path) {
    let git = folder.join(".git");
    std::fs::create_dir_all(&git).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        git.join("config"),
        "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n",
    )
    .unwrap();
}

fn an_agent_tab_shows_the_pull_request_from_gh() {
    let scratch = Scratch::new("pr-line");
    let root: PathBuf = std::fs::canonicalize(&scratch.0).unwrap();

    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(&gh, format!("#!/bin/sh\nprintf '%s' '{GH_FOUND}'\n")).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", bin.display()));

    let repo = root.join("repo");
    checkout(&repo);
    let file = root.join("workspaces.json");
    std::fs::write(&file, serde_json::to_vec(&saved(&repo)).unwrap()).unwrap();

    let agent = report("state=working:app=claude-code");
    let mut window = keeping(&file, &format!("stty -echo; {agent}; read a"));
    window.press("inspector-toggle-btn");
    window.wait("the pull request line", |w| w.has("inspector-pr-line"));

    let name = window.name("inspector-pr-line");
    assert!(name.contains("#65"), "{name}");
    assert!(name.contains("open in the browser"), "{name}");
    let texts = window.texts();
    assert!(texts.contains("PULL REQUEST"), "{texts}");
    assert!(texts.contains("Checks passing · Approved"), "{texts}");
}

/// The node `id` of the window: its left, top, right and bottom edges.
fn edges(window: &Window, id: &str) -> (f32, f32, f32, f32) {
    let node = window
        .runtime()
        .dom()
        .by_id(id)
        .unwrap_or_else(|| panic!("no {id}"));
    let rect = window.runtime().computed().expect("a layout").nodes[node.index()].bounds;
    (rect.x, rect.y, rect.x + rect.width, rect.y + rect.height)
}

fn a_shell_tab_asks_nothing_until_an_agent_starts_in_it() {
    let scratch = Scratch::new("pr-shell");
    let root: PathBuf = std::fs::canonicalize(&scratch.0).unwrap();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls = root.join("calls");
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\necho call >> '{}'\nprintf '%s' '{GH_FOUND}'\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", bin.display()));
    let count = || {
        std::fs::read_to_string(&calls)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    let repo = root.join("repo");
    checkout(&repo);
    let file = root.join("workspaces.json");
    std::fs::write(&file, serde_json::to_vec(&saved(&repo)).unwrap()).unwrap();
    let agent = report("state=working:app=claude-code");
    let mut window = keeping(&file, &format!("stty -echo; read a; {agent}; read b"));
    window.press("inspector-toggle-btn");
    window.settle(std::time::Duration::from_millis(800));
    assert_eq!(count(), 0, "a shell tab asked gh");
    assert!(!window.has("inspector-pr-line"));

    window.enter();
    window.wait("the pull request line", |w| w.has("inspector-pr-line"));
    assert_eq!(count(), 1, "the agent asked gh once");
}

fn a_quiet_line_stays_inside_the_panel_at_1280() {
    let scratch = Scratch::new("pr-quiet");
    let root: PathBuf = std::fs::canonicalize(&scratch.0).unwrap();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\necho 'error connecting to api.github.com' 1>&2\necho 'check your internet connection: dial tcp: lookup api.github.com: no such host' 1>&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", bin.display()));

    let repo = root.join("repo");
    checkout(&repo);
    let file = root.join("workspaces.json");
    std::fs::write(&file, serde_json::to_vec(&saved(&repo)).unwrap()).unwrap();
    let agent = report("state=working:app=claude-code");
    let mut window = keeping(&file, &format!("stty -echo; {agent}; read a"));
    window.press("inspector-toggle-btn");
    window.wait("the quiet line", |w| {
        w.texts().contains("No connection to the host")
    });
    let (left, _, right, bottom) = edges(&window, "inspector-pr-line");
    let (pane_left, _, pane_right, pane_bottom) = edges(&window, "inspector-pane");
    assert!(
        left >= pane_left && right <= pane_right,
        "{left} {right} in {pane_left} {pane_right}"
    );
    assert!(bottom <= pane_bottom, "{bottom} > {pane_bottom}");
}

/// On the Processes page (#64) the section is not shown and `gh` is not asked;
/// the Overview asks.
fn the_processes_page_asks_nothing() {
    let scratch = Scratch::new("pr-pages");
    let root: PathBuf = std::fs::canonicalize(&scratch.0).unwrap();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls = root.join("calls");
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\necho call >> '{}'\nprintf '%s' '{GH_FOUND}'\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", bin.display()));
    let count = || {
        std::fs::read_to_string(&calls)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    // Not a checkout yet, so nothing is asked before the page is chosen.
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let file = root.join("workspaces.json");
    std::fs::write(&file, serde_json::to_vec(&saved(&repo)).unwrap()).unwrap();
    let agent = report("state=working:app=claude-code");
    let mut window = keeping(
        &file,
        &format!("stty -echo; {agent}; read a; echo moved; read b"),
    );
    window.press("inspector-toggle-btn");
    window.wait("the sections", |w| w.has("inspector-section-processes"));
    // Fold Overview so PR lookup pauses while Processes is unfolded.
    window.press("inspector-section-overview");
    window.press("inspector-section-processes");

    checkout(&repo);
    window.enter();
    window.wait("the branch", |w| w.has("info-branch"));
    window.settle(std::time::Duration::from_millis(800));
    assert_eq!(count(), 0, "a folded Overview asked gh");
    assert!(!window.has("inspector-pr-line"));

    window.press("inspector-section-overview");
    window.wait("the pull request line", |w| w.has("inspector-pr-line"));
    assert_eq!(count(), 1, "the Overview asked gh once");

    window.press("inspector-section-overview");
    assert!(!window.has("inspector-pr-line"));
    assert!(!window.texts().contains("PULL REQUEST"));
    window.settle(std::time::Duration::from_millis(800));
    assert_eq!(count(), 1);
}

/// The cases share `PATH`, which the stubs use, so they run one after
/// another in one test.
#[test]
fn the_pull_request_line_in_the_window() {
    an_agent_tab_shows_the_pull_request_from_gh();
    a_shell_tab_asks_nothing_until_an_agent_starts_in_it();
    a_quiet_line_stays_inside_the_panel_at_1280();
    the_processes_page_asks_nothing();
}
