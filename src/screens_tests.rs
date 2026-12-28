//! Every screen and dialog in one list (#436). One test asks each drawn text
//! for its family, the other writes a picture of each screen into the folder
//! `RUSTERM_TEST_PICTURES` (`--ignored --nocapture`).

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use surface::{ExtendedDisplayList, ExtendedPaintOp, FontFamily, NodeId, PaintOp};
use surface_app::Runtime;
use surface_wgpu::{Renderer, TextSystem};

use super::*;
use crate::home::Alone;
use crate::move_in as mi;
use crate::move_view as mv;
use crate::old_install::MacProcesses;
use crate::profile_view::Page;
use crate::resume_notice::{Notice, State};
use crate::start_claude::{Facts, Recent};
use crate::stop_check::{Ask, Check, Missing, Stop};

const WHOLE: (f32, f32) = (1280., 800.);
const NARROW: (f32, f32) = (420., 600.);

/// Scenes that are shown in a narrow window too.
const ALSO_NARROW: &[&str] = &[
    "main",
    "tab-list",
    "app-settings",
    "profile-settings",
    "tab-settings",
    "workspace-settings",
    "update-notice",
    "update-needs-stop",
    "restart-error",
    "two-tabs",
    "resume-notice",
    "ended-tab",
    "shell-fallback",
    "agent-error",
];

/// Surface parts that cannot name a family: a part of the id or role of a
/// finding, and why (chrischeng-c4/surface#674). Filled after the update.
const CANNOT_NAME: &[(&str, &str)] = &[
    ("-above-label ", "the label of a text field of Surface"),
    ("-floating-label ", "the label of a text field of Surface"),
    ("-inline-label ", "the label of a text field of Surface"),
    ("-heading Heading", "the heading of a dialog of Surface"),
    ("-dialog-actions:", "a button of a dialog of Surface"),
    ("browse-workspace-folder-label ", "a button of Surface"),
    ("use-key-label ", "a button of Surface"),
    ("use-oauth-label ", "a button of Surface"),
    ("start-again-label ", "a button of Surface"),
    ("quick-tab-worktree-create-label ", "a button of Surface"),
    ("-on-label ", "a segmented button of Surface"),
    ("-off-label ", "a segmented button of Surface"),
    ("-inherit-label ", "a segmented button of Surface"),
    ("ws-grouped-label ", "a segmented button of Surface"),
    ("ws-alongside-label ", "a segmented button of Surface"),
    ("tab-sort-", "a segmented button of Surface"),
    ("workspace-sort-", "a menu of Surface"),
    ("tab-menu-", "a menu of Surface"),
    ("workspace-menu-", "a menu of Surface"),
    ("-message Status", "a banner of Surface"),
    (
        "workspace-settings-dialog-supporting ",
        "Surface has no dialog with both a disabled confirm and a font",
    ),
    (
        "new-workspace-dialog-supporting ",
        "Surface has no dialog with both a disabled confirm and a font",
    ),
];

/// The parts of Surface that can name a family, and the one that the artboards
/// have there: an id, or with a `-` in front the end of one.
const NAMED_PARTS: &[(&str, &str)] = &[
    (
        "close-workspace-dialog-supporting",
        crate::look::UI_FONT_FAMILY,
    ),
    (
        "quick-tab-picker-dialog-supporting",
        crate::look::UI_FONT_FAMILY,
    ),
    ("workspace-folder", crate::look::FONT_FAMILY),
    ("workspace-name", crate::look::UI_FONT_FAMILY),
    ("quick-tab-worktree-input", crate::look::FONT_FAMILY),
    ("go-to-tab-input", crate::look::UI_FONT_FAMILY),
    ("profile-name", crate::look::UI_FONT_FAMILY),
    ("copy-filter", crate::look::UI_FONT_FAMILY),
];

/// What each shell of a scene runs: it prints, then waits for input.
const SCRIPT: &str = "printf '%s\\r\\n' 'Rusterm 終端機 pictures' '$ cargo test  -> ok'; \
                      exec /bin/cat";

type Wake = Box<dyn Fn() + Send + Sync>;
/// Changes the state before the window shows it.
type Change = fn(&mut Rusterm, &Sessions);
/// Runs in the window, as a press does.
type After = fn(Shared, &Ui);
type Make = Rc<dyn Fn(Wake, (f32, f32)) -> WeaveApp>;

#[derive(Clone, Copy)]
enum Shell {
    Runs,
    Fallback,
    Fails,
}

#[derive(Clone)]
struct Scene {
    name: String,
    size: (f32, f32),
    /// `#id` for a node with that id, else words that a node says.
    marks: Vec<String>,
    /// The id of a button that leads to the state.
    press: Option<&'static str>,
    make: Make,
}

/// The folder of the shells, in the home of this test program.
fn folder() -> PathBuf {
    let folder = crate::home::home().join("screens");
    std::fs::create_dir_all(&folder).expect("a folder");
    folder
}

fn options() -> SpawnOptions {
    let mut options = SpawnOptions::new("/bin/sh", folder()).args(["-c", SCRIPT]);
    options.alone();
    options
}

/// A tab with a shell, as `sessions` makes it, with made-up names.
fn live_tab(sessions: &Sessions, branch: &str, program: Program, name: &str) -> Session {
    let mut tab = sessions.open(Some(&folder()), Some("rusterm"));
    tab.folder = "~/projects/rusterm-performance-surface-upgrade".to_owned();
    tab.branch = Some(branch.to_owned());
    tab.program = program;
    tab.status = Status::Running;
    tab.session_name = Some(name.to_owned());
    tab
}

fn idle_tab(at: usize) -> Session {
    let (program, status, name) = [
        (
            Program::Codex,
            Status::Waiting,
            "升級 Surface 與 Weave 後的分頁名稱很長很長",
        ),
        (
            Program::Agy,
            Status::Done,
            "a-session-name-that-does-not-fit-in-one-tab",
        ),
        (Program::Shell, Status::Idle, "notes"),
    ][at % 3];
    let mut tab = Session::new(
        &format!("~/projects/a-folder-with-a-long-name-{at}"),
        Some("fix/a-branch-name-that-is-longer-than-the-column"),
        program,
        status,
    );
    tab.session_name = Some(name.to_owned());
    tab
}

fn base(sessions: &Sessions) -> Rusterm {
    let first = live_tab(
        sessions,
        "perf/surface-027-with-a-long-branch-name",
        Program::Claude,
        "Surface v0.27.0 and Weave v0.27.0 pictures",
    );
    let mut main = Workspace::new(
        "rusterm-console-and-a-long-workspace-name",
        vec![first, idle_tab(0), idle_tab(1), idle_tab(2)],
    );
    main.folder = Some(folder());
    Rusterm::new(vec![
        main,
        Workspace::new("文件與設計稿的工作區", vec![idle_tab(1)]),
        Workspace::new("docs", vec![idle_tab(2)]),
    ])
}

/// The window of Rusterm over `base`.
fn window_app(wake: Wake, shell: Shell, change: Change, after: After) -> WeaveApp {
    WeaveApp::new(wake, move |cx: &mut Setup| {
        let (woken, inbox) = cx.channel();
        let (answered, answers) = cx.channel();
        let (telemetry, _) = cx.channel();
        let (sys, _) = cx.channel();
        let launch = move || match shell {
            Shell::Fails => Err("the shell /opt/none/rush cannot be started".to_owned()),
            _ => Ok(Launch {
                options: options(),
                fallback: matches!(shell, Shell::Fallback),
            }),
        };
        let sessions = Rc::new(Sessions::new(
            launch,
            Clipboard::memory(),
            woken,
            answered,
            telemetry,
            sys,
            Arc::new(|_, _| {}),
        ));
        let mut shown = base(&sessions);
        change(&mut shown, &sessions);
        let state = signal(shown);
        let drawn = Rc::clone(&sessions);
        cx.receive(inbox, move |id| {
            if let Some(live) = drawn.live(id) {
                live.refresh();
            }
        });
        let asked = Rc::clone(&sessions);
        cx.receive(answers, move |answer| {
            take_answer((state.0, state.1), &asked, answer)
        });
        let (go, gone) = cx.channel::<()>();
        let ui = Some(Rc::clone(&sessions));
        cx.receive(gone, move |()| after(state, &ui));
        go.send(());
        view_of(cx, state, Some(sessions), None)
    })
}

fn scene(name: &str, size: (f32, f32), marks: &[&str], make: Make) -> Scene {
    Scene {
        name: name.to_owned(),
        size,
        marks: marks.iter().map(|mark| (*mark).to_owned()).collect(),
        press: None,
        make,
    }
}

fn shelled(name: &str, shell: Shell, marks: &[&str], change: Change, after: After) -> Scene {
    let make: Make =
        Rc::new(move |wake: Wake, _: (f32, f32)| window_app(wake, shell, change, after));
    scene(name, WHOLE, marks, make)
}

fn win(name: &str, marks: &[&str], change: Change) -> Scene {
    shelled(name, Shell::Runs, marks, change, |_, _| {})
}

fn acted(name: &str, marks: &[&str], change: Change, after: After) -> Scene {
    shelled(name, Shell::Runs, marks, change, after)
}

fn alone_app(
    name: &str,
    marks: &[&str],
    make: impl Fn(Wake, (f32, f32)) -> WeaveApp + 'static,
) -> Scene {
    scene(name, WHOLE, marks, Rc::new(make))
}

/// A dialog of the profiles, with two of them.
fn profile(name: &str, marks: &[&str], after: After) -> Scene {
    acted(name, marks, with_profile, after)
}

fn first_tab(app: &mut Rusterm) -> &mut Session {
    &mut app.workspaces[0].sessions[0]
}

/// A second profile with a workspace of its own.
fn other_profile(app: &mut Rusterm) -> usize {
    let at = app.add_profile("Acme").expect("a profile");
    app.profiles[at]
        .workspaces
        .push(Workspace::new("acme-site", vec![idle_tab(0)]));
    at
}

fn with_profile(app: &mut Rusterm, _: &Sessions) {
    other_profile(app);
}

fn ask(app: &mut Rusterm, stop: Stop) {
    app.restart_ask = Some(Ask::new(stop));
}

fn page(state: Shared, page: Page) {
    crate::profile_view::open(state, page)();
}

fn main_window() -> Vec<Scene> {
    let inspect: Change = |app, _| {
        app.inspector_open = true;
        app.sys_metrics = Some(crate::sample::sys_metrics());
    };
    let mut many = win("main-30-tabs", &["#session-0"], |app, _| {
        app.workspaces[0].sessions.extend((3..29).map(idle_tab));
    });
    many.size = (900., 600.);
    vec![
        win("main", &["#session-0", "#workspace-0"], |_, _| {}),
        many,
        win("inspector-overview", &["#inspector-pane"], inspect),
        win(
            "inspector-processes",
            &["#inspector-tab-processes"],
            |app, _| {
                app.inspector_open = true;
                app.inspector_page = process_page::InspectorPage::Processes;
            },
        ),
        win(
            "inspector-start-claude",
            &["#inspector-start-claude", "#inspector-resume-0"],
            |app, _| {
                app.inspector_open = true;
                let tab = first_tab(app);
                tab.program = Program::Shell;
                tab.status = Status::Idle;
                let id = tab.tab_id.clone();
                let facts = Facts {
                    prompt: crate::terminal::Prompt::Ready,
                    worktree: Some("surface-027".to_owned()),
                    recent: vec![Recent {
                        id: "abc-123".to_owned(),
                        title: "fix/a-session-title-that-is-long-enough-to-be-cut".to_owned(),
                        modified: SystemTime::now(),
                    }],
                };
                app.shell_panel.facts.insert(id, facts);
            },
        ),
        win("telemetry", &["#telemetry-panel"], |app, _| {
            app.telemetry_open = true;
            app.telemetry = Some(crate::sample::telemetry());
            app.sys_metrics = Some(crate::sample::sys_metrics());
        }),
        acted(
            "hive-runs",
            &["#hive-dialog"],
            |_, _| {},
            |state, _| crate::hive_view::open(state, false)(),
        ),
        acted(
            "hive-profiles",
            &["#hive-dialog", "Runs"],
            |_, _| {},
            |state, _| crate::hive_view::open(state, true)(),
        ),
        win("tab-list", &["#tab-row-0"], |app, _| app.tab_list = true),
        win("sort-menu", &["#workspace-sort-manual"], |app, _| {
            app.workspace_sort_menu = true;
        }),
        win("tab-menu", &["#tab-menu-pin"], |app, _| {
            app.tab_menu = Some(TabContextMenu {
                index: 0,
                position: (360., 90.),
            });
        }),
        win("workspace-menu", &["#workspace-menu-pin"], |app, _| {
            app.workspace_menu = Some(WorkspaceContextMenu {
                index: 0,
                position: (120., 150.),
            });
        }),
        win("find-bar", &["#terminal-search-bar"], |app, _| {
            app.search_open = true;
            app.search_query = "cargo".to_owned();
            app.search_match = (1, 2);
        }),
        win("go-to-tab", &["#go-to-tab-dialog"], |app, _| {
            app.picker = Some(picker::Picker {
                query: String::new(),
                chosen: 0,
            });
        }),
        win("go-to-tab-empty", &["#go-to-tab-empty"], |app, _| {
            app.picker = Some(picker::Picker {
                query: "zzzzzz".to_owned(),
                chosen: 0,
            });
        }),
        acted(
            "new-tab-picker",
            &["#quick-tab-picker-dialog"],
            |_, _| {},
            |state, ui| open_quick_tab_picker(state, ui)(),
        ),
        // In a repository the picker has a field for a new worktree.
        acted(
            "new-tab-picker-worktree",
            &["#quick-tab-worktree-input"],
            |app, _| {
                let repo = folder().join("repo");
                let mut git = std::process::Command::new("git");
                git.args(["init", "-q"]).arg(&repo).alone();
                assert!(git.status().expect("git").success());
                app.workspaces[0].folder = Some(repo);
            },
            |state, ui| open_quick_tab_picker(state, ui)(),
        ),
    ]
}

fn settings() -> Vec<Scene> {
    vec![
        win("app-settings", &["#app-settings-dialog"], |app, _| {
            app.app_settings_open = true;
        }),
        win("tab-settings", &["#tab-settings-dialog"], |app, _| {
            app.tab_settings_open = true;
        }),
        acted(
            "workspace-settings",
            &["#workspace-settings-dialog"],
            |_, _| {},
            |state, ui| open_workspace_settings_for(state, ui, Some(0))(),
        ),
        win("close-workspace", &["#close-workspace-dialog"], |app, _| {
            app.close_confirm = Some(0);
        }),
        acted(
            "new-workspace",
            &["#new-workspace-dialog"],
            |_, _| {},
            |state, ui| {
                if let Some(sessions) = ui {
                    open_workspace_dialog(state, sessions);
                }
            },
        ),
        profile("profile-menu", &["#profile-manage"], |state, _| {
            page(state, Page::Menu)
        }),
        profile("profile-settings", &["#profile-dialog"], |state, _| {
            page(state, Page::Settings)
        }),
        acted(
            "profile-settings-custom",
            &["#profile-dialog"],
            |app, _| {
                let at = other_profile(app);
                app.select_profile(at);
            },
            |state, _| page(state, Page::Settings),
        ),
        profile(
            "profile-new",
            &["#profile-dialog", "New profile"],
            |state, _| page(state, Page::New),
        ),
        profile(
            "profile-rename",
            &["#profile-dialog", "Rename profile"],
            |state, _| page(state, Page::Rename),
        ),
        profile(
            "profile-copy",
            &["#profile-dialog", "Copy workspaces"],
            |state, _| page(state, Page::Copy),
        ),
        profile(
            "profile-delete",
            &["#profile-dialog", "Remove profile?"],
            |state, _| page(state, Page::Delete),
        ),
        profile(
            "profile-sign-out",
            &["#profile-dialog", "Sign out of Claude Code"],
            |state, _| page(state, Page::SignOut),
        ),
        profile(
            "profile-remove-key",
            &["#profile-dialog", "Remove this API key"],
            |state, _| page(state, Page::RemoveKey),
        ),
        profile(
            "profile-tab",
            &["#profile-dialog", "how Claude Code authenticates"],
            |state, _| page(state, Page::Tab),
        ),
        win("profile-sign-in", &["#login-cancel"], |app, sessions| {
            let tty = sessions.open_tty(options(), SessionId::MAX);
            app.panel.login = tty.expect("a terminal").live;
        }),
    ]
}

fn questions_and_notices() -> Vec<Scene> {
    vec![
        win("quit-dialog", &["#quit-dialog"], |app, _| {
            app.quit_dialog = Some(QuitDialog {
                live_sessions: 3,
                daemon_connected: true,
                daemon_pid: Some(4242),
            });
        }),
        win("quit-check", &["#stop-confirm"], |app, _| {
            ask(app, Stop::Quit);
        }),
        win("quit-check-missing", &["#stop-confirm"], |app, _| {
            ask(app, Stop::Quit);
            if let Some(ask) = &mut app.restart_ask {
                ask.check = Check::Missing(Missing {
                    names: vec!["api-gateway".to_owned(), "meeting-notes".to_owned()],
                    doubt: true,
                });
            }
        }),
        win("update-stop-question", &["#upgrade-dialog"], |app, _| {
            ask(app, Stop::Update { tabs: 4 });
        }),
        win("would-end", &["#would-end-confirm"], |app, _| {
            let ending = crate::restart_claude::WouldEnd {
                private: 1,
                in_window: 2,
            };
            ask(app, Stop::WouldEnd(ending));
        }),
        win("update-notice", &["#update-restart"], |app, _| {
            app.update_build = Some("9.9.9+abc1234".to_owned());
        }),
        win(
            "update-needs-stop",
            &["#update-restart", "needs a newer"],
            |app, _| {
                app.update_build = Some("9.9.9+abc1234".to_owned());
                app.update_needs_stop = true;
            },
        ),
        win("restart-error", &["#restart-error"], |app, _| {
            app.restart_error = Some("the tabs differ".to_owned());
        }),
        win(
            "two-tabs",
            &["also open in another tab"],
            |app, sessions| {
                app.workspaces[0].sessions[1] =
                    live_tab(sessions, "main", Program::Claude, "meeting-notes");
                for tab in &mut app.workspaces[0].sessions[..2] {
                    tab.claude_session_id = Some("x".to_owned());
                }
            },
        ),
        win(
            "resume-notice",
            &["still runs in the background"],
            |app, _| {
                let tab = first_tab(app);
                tab.waiting_claude_session_id = Some("x".to_owned());
                let id = tab.tab_id.clone();
                let binding = Binding {
                    profile_id: crate::profiles::DEFAULT.to_owned(),
                    auth_source: AuthSource::Native,
                };
                let state = State::Job {
                    job: "j1".to_owned(),
                    config: folder(),
                };
                app.notices
                    .insert(id, Notice::new("x", state, &binding, None));
            },
        ),
        win("ended-tab", &["ended with code 1"], |app, _| {
            first_tab(app).exit = Some(ExitStatus::Code(1));
        }),
        shelled(
            "shell-fallback",
            Shell::Fallback,
            &["rush was not found"],
            |_, _| {},
            |_, _| {},
        ),
        shelled(
            "failed-tab",
            Shell::Fails,
            &["#failed-close"],
            |_, _| {},
            |_, _| {},
        ),
        win("agent-error", &["Agent reported error"], |app, _| {
            first_tab(app).status = Status::Failed;
        }),
        win(
            "empty-workspace",
            &["This workspace has no session."],
            |app, _| app.workspaces[0].sessions.clear(),
        ),
        win("empty-profile", &["#profile-workspace"], |app, _| {
            app.workspaces.clear();
        }),
    ]
}

/// The windows that have no tabs: the old and the absent `rustermd`.
fn daemon_pages() -> Vec<Scene> {
    let socket = || folder().join("no-rustermd.sock");
    let upgrade = move |wake: Wake, _: (f32, f32)| {
        let socket = socket();
        let counts = daemon_upgrade::Counts::look(&socket, None);
        daemon_upgrade::app(wake, socket, None, counts, || {})
    };
    let mut stop = alone_app("daemon-upgrade-stop", &["#upgrade-dialog"], upgrade);
    stop.press = Some("upgrade-stop");
    vec![
        alone_app("daemon-upgrade", &["#upgrade-stop"], upgrade),
        stop,
        alone_app("still-stopping", &["#stopping-close"], |wake, _| {
            // A program that was told to end and has not: this test.
            let socket = folder().join("stopping.sock");
            let me = MacProcesses.one(std::process::id()).expect("this process");
            let record = format!("program {} {}\n", me.pid, me.started_us);
            std::fs::write(folder().join("stopping.sock.stopping"), record).expect("a record");
            still_stopping_app(wake, socket, || false, Duration::from_secs(600))
        }),
        alone_app("waiting", &["Waiting for your tabs"], |wake, _| {
            daemon_upgrade::no_answer_yet(wake, Duration::ZERO, Vec::new)
        }),
        alone_app("unreachable", &["#unreachable-again"], |wake, _| {
            let error = "rustermd did not answer within 5 seconds.".to_owned();
            daemon_upgrade::unreachable(wake, daemon_upgrade::Unreachable::Silent, error, || {})
        }),
        alone_app(
            "unreachable-refused",
            &["Something else uses"],
            |wake, _| {
                let error = "the socket belongs to another user".to_owned();
                daemon_upgrade::unreachable(
                    wake,
                    daemon_upgrade::Unreachable::Refused,
                    error,
                    || {},
                )
            },
        ),
        alone_app("restart-failed", &["did not restart"], |wake, _| {
            restart_failed_app(wake, "the previous window did not close".to_owned())
        }),
    ]
}

/// The answers behind one screen of the move.
struct Still {
    screen: mi::Screen,
    seen: mv::Seen,
    due: bool,
    /// `check` waits here, for the screen that is shown meanwhile.
    hold: Option<mpsc::Receiver<()>>,
}

impl mv::Work for Still {
    fn start(&mut self, _: &mut dyn FnMut(mi::Progress)) -> mi::Screen {
        self.screen.clone()
    }
    fn check(&mut self, _: &mut dyn FnMut(mi::Progress)) -> mi::Screen {
        if let Some(hold) = self.hold.take() {
            let _ = hold.recv_timeout(Duration::from_secs(10));
        }
        self.screen.clone()
    }
    fn confirm(&mut self, _: &mut dyn FnMut(mi::Progress)) -> mi::Screen {
        self.screen.clone()
    }
    fn cancel(&mut self) -> mi::Screen {
        self.screen.clone()
    }
    fn seen(&mut self, _: &mv::Page) -> mv::Seen {
        self.seen.clone()
    }
    fn stops(&self) -> usize {
        0
    }
    fn service_is_due(&self) -> bool {
        self.due
    }
    fn service(&mut self) -> Result<(), String> {
        Err("no".to_owned())
    }
    fn leave(&mut self) -> bool {
        true
    }
    fn open_old(&mut self) -> Option<mv::Page> {
        None
    }
    fn start_without(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// The answers for one artboard, as `move_view_tests.rs` has them.
fn still(name: &str) -> Still {
    let confirmation = || mi::Confirmation {
        tabs: 9,
        resumable: 4,
        others: 5,
        unsure: vec!["api-gateway".into()],
        ..mi::Confirmation::default()
    };
    let found = |window| mi::Screen::Found { tabs: 9, window };
    let held = |profile: Option<(&str, &str)>| {
        mv::Back::Held(vec![mv::Held {
            name: "api-gateway".into(),
            profile: profile.map(|(name, folder)| (name.into(), folder.into())),
        }])
    };
    let mut around = mi::Around {
        running: Some(9),
        resumable: 4,
        others: 5,
        unanswered: None,
    };
    let mut back = mv::Back::Refused;
    let screen = match name {
        "Rename-found" | "Rename-checking" => found(mi::Window::Closed),
        "Rename-found-hangar-open" => found(mi::Window::Open),
        "Rename-found-no-tabs" => mi::Screen::FoundNoTabs { window_open: false },
        "Rename-confirm" => mi::Screen::Confirm(mi::Confirmation {
            background: vec!["shell".into()],
            ..confirmation()
        }),
        "Rename-confirm-changed" => mi::Screen::Confirm(mi::Confirmation {
            changed: true,
            ..confirmation()
        }),
        "Rename-failed-before" => mi::Screen::FailedBefore {
            reason: "there is not enough space on the disk".into(),
        },
        "Rename-cannot-reach" => {
            around.unanswered = Some(10);
            mi::Screen::CannotReach
        }
        "Rename-file-unreadable" => mi::Screen::FileUnreadable,
        "Rename-file-missing" => mi::Screen::FileMissing,
        "Rename-still-stopping" => mi::Screen::StillStopping,
        "Rename-hangar-opened" => mi::Screen::HangarOpened { tabs: 2 },
        "Rename-own-file-appeared" => {
            (around.running, back) = (Some(0), mv::Back::Free);
            mi::Screen::OwnFileAppeared
        }
        "Rename-failed-after" => {
            (around.running, back) = (Some(0), mv::Back::Free);
            mi::Screen::Normal
        }
        "Rename-failed-after-background" => {
            (around.running, back) = (Some(0), held(None));
            mi::Screen::Normal
        }
        "Rename-failed-after-profile" => {
            let profile = ("Work", "~/.hangar/profiles/3f2a…/claude");
            (around.running, back) = (Some(0), held(Some(profile)));
            mi::Screen::Normal
        }
        other => panic!("no state for the artboard {other}"),
    };
    let (keep, hold) = mpsc::channel();
    // `check` waits for it until the test ends.
    std::mem::forget(keep);
    Still {
        screen,
        seen: mv::Seen { around, back },
        due: name.starts_with("Rename-failed-after"),
        hold: Some(hold),
    }
}

fn move_screens() -> Vec<Scene> {
    #[derive(serde::Deserialize)]
    struct Artboards {
        screens: BTreeMap<String, Vec<String>>,
    }
    let text = include_str!("../tests/fixtures/rename/screens.json");
    let artboards: Artboards = serde_json::from_str(text).expect("the artboards");
    artboards
        .screens
        .into_iter()
        .map(|(name, texts)| {
            let artboard = name.clone();
            let make: Make = Rc::new(
                move |wake: Wake, size: (f32, f32)| match artboard.as_str() {
                    "Rename-progress" => WeaveApp::new(wake, move |_| {
                        let doing = mv::Doing::Step(mi::Step::StopWait);
                        move || mv::progress_view(&crate::names::NEW, doing, 9, size)
                    }),
                    "Rename-done" | "Rename-done-not-resumed" => {
                        let arrived = if artboard == "Rename-done" {
                            mv::Arrived {
                                tabs: 9,
                                resumed: 4,
                                held: 1,
                                statistics_lost: true,
                                ..mv::Arrived::default()
                            }
                        } else {
                            mv::Arrived {
                                tabs: 9,
                                resumed: 3,
                                unknown: vec!["api-gateway".into()],
                                sign_in_again: true,
                                ..mv::Arrived::default()
                            }
                        };
                        WeaveApp::new(wake, move |_| {
                            move || {
                                let new = &crate::names::NEW;
                                mv::arrived_view(new, &arrived, size, action(|| {}), [])
                            }
                        })
                    }
                    name => mv::app_with(wake, &crate::names::NEW, still(name)),
                },
            );
            let press = (name == "Rename-checking").then_some("move-stop");
            // The progress is drawn with other numbers than its artboard.
            let marks = if name == "Rename-progress" {
                vec!["Moving your tabs".to_owned()]
            } else {
                texts
            };
            Scene {
                name,
                size: WHOLE,
                marks,
                press,
                make,
            }
        })
        .collect()
}

fn scenes() -> Vec<Scene> {
    let mut all = main_window();
    all.extend(settings());
    all.extend(questions_and_notices());
    all.extend(daemon_pages());
    all.extend(move_screens());
    let narrow: Vec<_> = all
        .iter()
        .filter(|scene| ALSO_NARROW.contains(&scene.name.as_str()))
        .map(|scene| Scene {
            name: format!("narrow-{}", scene.name),
            size: NARROW,
            ..scene.clone()
        })
        .collect();
    assert_eq!(narrow.len(), ALSO_NARROW.len());
    all.extend(narrow);
    all
}

/// A window of a scene, with no window of the system.
struct Win {
    runtime: Runtime<WeaveApp>,
    woken: Arc<AtomicBool>,
    size: (f32, f32),
    clock: f64,
}

impl Win {
    /// The window of `scene`, once it shows what the scene is about.
    fn open(scene: &Scene, text: &mut TextSystem) -> (Self, ExtendedDisplayList) {
        let woken = Arc::new(AtomicBool::new(false));
        let wake = Arc::clone(&woken);
        let wake: Wake = Box::new(move || wake.store(true, Ordering::Release));
        let app = (scene.make)(wake, scene.size);
        let mut runtime = Runtime::new(app).expect("a view");
        runtime
            .set_viewport(scene.size.0, scene.size.1)
            .expect("a size");
        let mut win = Self {
            runtime,
            woken,
            size: scene.size,
            clock: 0.,
        };
        if let Some(button) = scene.press {
            win.settle(text, |win| win.runtime.dom().by_id(button).is_some());
            win.runtime.activate(button).expect("a button");
        }
        let list = win.settle(text, |win| scene.marks.iter().all(|mark| win.has(mark)));
        (win, list)
    }

    /// Draws until `done` holds for some frames without a wake.
    fn settle(
        &mut self,
        text: &mut TextSystem,
        done: impl Fn(&Self) -> bool,
    ) -> ExtendedDisplayList {
        let mut quiet = 0;
        for round in 0..500 {
            let woke = self.woken.swap(false, Ordering::AcqRel);
            if woke {
                self.runtime.wake().expect("a view");
            }
            // Far enough on for every spring to have come to rest.
            self.clock += 10_000.;
            self.runtime.set_time(self.clock);
            let list = self
                .runtime
                .render_extended(self.size.0, self.size.1, text)
                .expect("a frame");
            quiet = if !woke && done(self) { quiet + 1 } else { 0 };
            // The first half second is for what a shell prints.
            if quiet >= 10 && round >= 50 {
                return list;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the scene is not shown; it says:\n{}", self.says());
    }

    fn has(&self, mark: &str) -> bool {
        match mark.strip_prefix('#') {
            Some(id) => self.runtime.dom().by_id(id).is_some(),
            None => self.says().contains(mark),
        }
    }

    /// Each node in the order of the tree, with what names it in a finding.
    fn nodes(&self) -> Vec<(NodeId, String)> {
        let dom = self.runtime.dom();
        let mut all = Vec::new();
        let mut left = vec![(dom.root(), String::new())];
        while let Some((at, outer)) = left.pop() {
            let node = dom.get(at).expect("a node");
            let (label, inner) = match node.stable_id() {
                Some(id) => (format!("{id} {:?}", node.role()), id.to_owned()),
                None => (format!("{:?} in {outer}", node.role()), outer),
            };
            all.push((at, label));
            let children: Vec<_> = dom.children(at).collect();
            left.extend(children.into_iter().rev().map(|id| (id, inner.clone())));
        }
        all
    }

    fn says(&self) -> String {
        let dom = self.runtime.dom();
        let mut all = String::new();
        for (id, _) in self.nodes() {
            let node = dom.get(id).expect("a node");
            all.push_str(node.name());
            all.push('\n');
            if let Some(value) = node.text_value().filter(|value| *value != node.name()) {
                all.push_str(value);
                all.push('\n');
            }
        }
        all
    }

    /// Each text without a family: those of the tree, and those that only the
    /// frame has, such as the placeholder of a field.
    fn without_family(&self, list: &ExtendedDisplayList) -> Vec<String> {
        let dom = self.runtime.dom();
        let nodes = self.nodes();
        let mut found = Vec::new();
        let mut of_the_tree = BTreeSet::new();
        for (id, label) in &nodes {
            let node = dom.get(*id).expect("a node");
            if node.style().font_family != FontFamily::Default {
                continue;
            }
            let value = node.text_value().map(str::to_owned).or_else(|| {
                node.spans()
                    .map(|spans| spans.iter().map(|span| span.text.as_str()).collect())
            });
            if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
                found.push(format!("{label}: {value}"));
                of_the_tree.insert(value);
            }
        }
        let layout = self.runtime.computed().expect("a layout");
        for op in list.ops() {
            let run = match op {
                ExtendedPaintOp::Legacy(run) => run,
                ExtendedPaintOp::AlignedText(text) => text.run(),
                ExtendedPaintOp::WrappedText(text) => text.run(),
                ExtendedPaintOp::TextSelection(text) => text.run(),
                _ => continue,
            };
            let (rect, value) = match run {
                PaintOp::Text { rect, text, .. } | PaintOp::EditableText { rect, text, .. } => {
                    (rect, text)
                }
                PaintOp::StyledText {
                    rect, text, style, ..
                } if style.family == FontFamily::Default => (rect, text),
                _ => continue,
            };
            if value.trim().is_empty() || of_the_tree.contains(value) {
                continue;
            }
            // The node that is on top at the middle of the text.
            let (x, y) = (rect.x + rect.width / 2., rect.y + rect.height / 2.);
            let at = nodes.iter().rev().find(|(id, _)| {
                let b = layout.nodes[id.index()].bounds;
                x >= b.x && x <= b.x + b.width && y >= b.y && y <= b.y + b.height
            });
            let label = at.map_or("no node", |(_, label)| label.as_str());
            found.push(format!("painted {label}: {value}"));
        }
        found
    }
}

impl Win {
    /// The parts of [`NAMED_PARTS`] on this screen with another family, and
    /// which parts are there.
    fn other_family(&self, seen: &mut BTreeSet<&'static str>) -> Vec<String> {
        let dom = self.runtime.dom();
        let mut found = Vec::new();
        for (id, _) in self.nodes() {
            let node = dom.get(id).expect("a node");
            let Some(name) = node.stable_id() else {
                continue;
            };
            let part = NAMED_PARTS
                .iter()
                .find(|(part, _)| name == *part || (part.starts_with('-') && name.ends_with(part)));
            if let Some((part, family)) = part {
                seen.insert(part);
                let have = &node.style().font_family;
                if *have != FontFamily::Named((*family).to_owned()) {
                    found.push(format!("{name}: {have:?}, not {family}"));
                }
            }
        }
        found
    }
}

/// The fonts that `main.rs` adds.
fn add_fonts(text: &mut TextSystem) {
    for font in crate::fonts() {
        text.add_shared_font(Arc::new(font));
    }
    for path in crate::system_fallback_font_paths() {
        let _ = text.add_font_file(path);
    }
}

#[test]
fn every_text_names_a_family() {
    let mut text = TextSystem::default();
    add_fonts(&mut text);
    let mut found = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for scene in scenes() {
        let ran = catch_unwind(AssertUnwindSafe(|| {
            let (win, list) = Win::open(&scene, &mut text);
            let mut all = win.without_family(&list);
            all.extend(win.other_family(&mut seen));
            all
        }));
        match ran {
            Ok(all) => found.extend(
                all.into_iter()
                    .filter(|what| !CANNOT_NAME.iter().any(|(part, _)| what.contains(part)))
                    .map(|what| format!("{}: {what}", scene.name)),
            ),
            Err(_) => {
                found.insert(format!("{}: the scene failed, see above", scene.name));
            }
        }
    }
    for (part, _) in NAMED_PARTS {
        if !seen.contains(part) {
            found.insert(format!("{part}: on no screen"));
        }
    }
    let found: Vec<_> = found.into_iter().collect();
    assert!(
        found.is_empty(),
        "{} texts without their family:\n{}",
        found.len(),
        found.join("\n")
    );
}

/// Writes `list` as a bitmap with twice the pixels of `size`.
fn save(renderer: &mut Renderer, file: &Path, list: &ExtendedDisplayList, size: (f32, f32)) {
    let (width, height) = (size.0 as u32 * 2, size.1 as u32 * 2);
    let shot = renderer
        .capture_extended(list, width, height, 2.)
        .expect("a picture");
    // A bitmap needs no library: the size, then the rows from the bottom.
    let mut bytes = b"BM".to_vec();
    let length = 54 + shot.rgba.len() as u32;
    for word in [length, 0, 54, 40, shot.width, shot.height] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend([1, 0, 32, 0]);
    bytes.extend([0; 24]);
    for row in shot.rgba.chunks(shot.width as usize * 4).rev() {
        for pixel in row.chunks(4) {
            bytes.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    std::fs::write(file, bytes).expect("a file");
}

#[test]
#[ignore = "draws on a GPU and writes pictures"]
fn every_screen_in_pictures() {
    let into = PathBuf::from(std::env::var_os("RUSTERM_TEST_PICTURES").expect("a folder"));
    std::fs::create_dir_all(&into).expect("a folder");
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(Renderer::request(&instance, None)).expect("a GPU");
    let mut renderer = pollster::block_on(Renderer::new(&adapter, wgpu::TextureFormat::Rgba8Unorm))
        .expect("a renderer");
    add_fonts(&mut renderer.text);
    let mut failed = Vec::new();
    for scene in scenes() {
        let ran = catch_unwind(AssertUnwindSafe(|| {
            let (_win, list) = Win::open(&scene, &mut renderer.text);
            let file = into.join(format!("{}.bmp", scene.name));
            save(&mut renderer, &file, &list, scene.size);
        }));
        match ran {
            Ok(()) => println!("{}", scene.name),
            Err(_) => failed.push(scene.name),
        }
    }
    assert!(failed.is_empty(), "no picture of: {}", failed.join(", "));
}
