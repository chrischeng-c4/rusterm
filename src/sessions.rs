//! The sessions of the window that run a program, by ID.

use crate::names::{CLI, DAEMON};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use surface::CellGridFit;
use surface_app::Queue;
use surface_platform::Clipboard;
use weave_desktop::{Action, Sender};

use crate::auto_nudge::AutoNudgeNotice;
use crate::claude_scan::{shells_of, ScanLoop, ScanOutcome, Shells};
use crate::claude_tab;
use crate::control::ControlServer;
use crate::copies::Copies;
use crate::daemon::{DaemonLayout, DaemonPush, DaemonRequest, SessionInfo, SpawnSessionRequest};
use crate::daemon_client::DaemonClient;
use crate::discover;
use crate::later::{OnWindow, Waiting};
use crate::layouts::{LastWords, Layouts};
use crate::live::{Live, SessionId};
use crate::new_workspace::{self, Answer, ListQuery, Newest, Start};
use crate::quick_tabs::Look;
use crate::rush_bridge::{self, RushBridge, TelemetrySnapshot};
use crate::slow_record::Record;
use crate::sys_metrics::{SysMetricsSampler, SystemMetrics};
use crate::tab_id;
use crate::transport::{self, SessionTransport};
use crate::window_transport::{Listener, Readers, WindowTransport};
use crate::{
    folder, git_head, look, shown_state, shown_summary, Launch, Program, Reading, Session, Status,
};

/// Default grace period during which a closed tab's PTY stays alive for instant revival.
pub const DEFAULT_UNDO_GRACE: Duration = Duration::from_secs(60);

/// Maximum number of recently closed tabs kept in the reopen stack.
pub const MAX_CLOSED_TABS: usize = 20;

/// Called before the dialog reads a folder.
pub(crate) type BeforeRead = Arc<dyn Fn(Reading, &str) + Send + Sync>;

/// Opens a native folder picker starting at `initial_dir` and returns the
/// chosen folder, or `None` when cancelled.
pub(crate) type FolderPicker = Arc<dyn Fn(Option<PathBuf>) -> Option<PathBuf> + Send + Sync>;

/// The default native folder picker (macOS Finder chooser via `/usr/bin/osascript`).
pub(crate) fn default_folder_picker() -> FolderPicker {
    Arc::new(|initial_dir| choose_folder_macos(initial_dir.as_deref()))
}

#[cfg(target_os = "macos")]
const CHOOSE_FOLDER_SCRIPT: &str = r#"on run argv
    set hasStart to false
    if (count of argv) > 0 then
        try
            set startAlias to POSIX file (item 1 of argv) as alias
            set hasStart to true
        end try
    end if
    if hasStart then
        set chosen to choose folder with prompt "Select workspace folder" default location startAlias
    else
        set chosen to choose folder with prompt "Select workspace folder"
    end if
    return POSIX path of chosen
end run"#;

#[cfg(target_os = "macos")]
fn choose_folder_macos(initial_dir: Option<&Path>) -> Option<PathBuf> {
    let mut cmd = std::process::Command::new("/usr/bin/osascript");
    cmd.arg("-e").arg(CHOOSE_FOLDER_SCRIPT).arg("--");
    if let Some(dir) = initial_dir {
        cmd.arg(dir);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_picked_path(&String::from_utf8(output.stdout).ok()?)
}

#[cfg(not(target_os = "macos"))]
fn choose_folder_macos(_initial_dir: Option<&Path>) -> Option<PathBuf> {
    None
}

/// Cleans the POSIX path returned by `osascript` (strips trailing newline and
/// redundant trailing `/`, preserving root `"/"`).
fn parse_picked_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = if trimmed.len() > 1 {
        let without = trimmed.trim_end_matches('/');
        if without.is_empty() {
            "/"
        } else {
            without
        }
    } else {
        trimmed
    };
    Some(PathBuf::from(cleaned))
}

/// The window closes. In-process programs (both active and soft-closed/parked)
/// are told to end before any is waited for, so that ones that ignore SIGHUP
/// cost half a second together, not each. When backed by `rustermd`, dropping
/// detaches cleanly without sending SIGHUP; only closed tabs end.
impl Drop for Sessions {
    fn drop(&mut self) {
        self.close_mail_hub();
        self.flush_rest();
        let live = if self.daemon.is_some() {
            // Only ordinary tabs can detach. A pending TTY belongs to this
            // window and its waiting control connection.
            self.tty_jobs
                .borrow()
                .keys()
                .filter_map(|&id| self.live(id))
                .collect()
        } else {
            let mut live = self.all_live();
            live.extend(self.all_parked_live());
            live
        };
        for live in &live {
            live.end();
        }
        for live in &live {
            live.wait_for_end();
        }
    }
}

const TABS: &str = "the state of the tabs is not in";

/// Tells the `rustermd` that is the process `pid`. Another one has other tabs
/// with the same numbers and is told nothing, and one that is gone needs no
/// switches. `lost` begins the line that says why the right one did not get it.
fn tell(client: &DaemonClient, pid: u32, value: &DaemonRequest, lost: &str) {
    if let Err(error) = client.tell_only(pid, value) {
        if !crate::window_transport::daemon_gone(&error) {
            eprintln!("{CLI}: {lost} {DAEMON}: {error}");
        }
    }
}

/// The switches of the telemetry panel, for a thread that sends them in the
/// order in which they were made.
struct Switches {
    waiting: Arc<Mutex<Vec<(u64, DaemonRequest)>>>,
    worker: Newest<()>,
}

impl Switches {
    /// Each one is answered with [`Answer::Switched`].
    fn new(client: Arc<DaemonClient>, pid: u32, answered: Sender<Answer>) -> Self {
        let waiting: Arc<Mutex<Vec<(u64, DaemonRequest)>>> = Arc::default();
        let all = Arc::clone(&waiting);
        let worker = Newest::new(move |()| loop {
            let mut waiting = lock(&all);
            if waiting.is_empty() {
                return;
            }
            let (number, next) = waiting.remove(0);
            drop(waiting);
            tell(&client, pid, &next, "a telemetry switch did not reach");
            answered.send(Answer::Switched(number));
        });
        Self { waiting, worker }
    }

    fn ask(&self, number: u64, switch: DaemonRequest) {
        let mut waiting = lock(&self.waiting);
        waiting.retain(|(_, old)| !replaces(&switch, old));
        waiting.push((number, switch));
        drop(waiting);
        self.worker.ask(());
    }
}

fn lock<T>(of: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    of.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether `new` is another value for the switch of `old`.
fn replaces(new: &DaemonRequest, old: &DaemonRequest) -> bool {
    use DaemonRequest::{TelemetrySetDebug, TelemetrySetGate, TelemetrySetOpen};
    match (new, old) {
        (TelemetrySetOpen { .. }, TelemetrySetOpen { .. })
        | (TelemetrySetGate { .. }, TelemetrySetGate { .. }) => true,
        (TelemetrySetDebug { session_id: a, .. }, TelemetrySetDebug { session_id: b, .. }) => {
            a == b
        }
        _ => false,
    }
}

struct DaemonRuntime {
    client: Arc<DaemonClient>,
    /// Keep what the window knows of the tabs current.
    readers: Arc<Readers>,
    _subscription: Listener,
    daemon_pid: u32,
    /// What `rustermd` is told of the tabs. Only the newest counts, and the
    /// thread that draws does not wait for it.
    layouts: Layouts,
    nudges: Newest<(bool, Vec<(SessionId, bool)>)>,
    /// Who judges before Auto-Ask. It goes with each of the `nudges`.
    judge: Arc<Mutex<crate::judge::JudgeSettings>>,
    asking: Arc<Mutex<Vec<SessionId>>>,
    switches: Switches,
}

/// What is behind a tab.
#[derive(Clone)]
pub(crate) enum Tab {
    Running {
        live: Rc<Live>,
        /// The shell that runs because rush was not found.
        fallback: Option<PathBuf>,
    },
    /// Why the shell did not start.
    Failed(Rc<str>),
}

pub(crate) struct Sessions {
    pub(crate) background_request: Cell<bool>,
    tabs: RefCell<BTreeMap<SessionId, Tab>>,
    /// Gone with the window: a start that is on its way gives up then.
    window: Arc<()>,
    pub(crate) tty_jobs: RefCell<BTreeMap<SessionId, crate::tty::Job>>,
    /// The numbers of the tabs that rustermd does not know, from the top down.
    next_own: Cell<SessionId>,
    /// Soft-closed tabs kept alive during `undo_grace` for instant revival.
    parked: RefCell<BTreeMap<SessionId, (Tab, Instant)>>,
    /// Closed tabs of which `rustermd` may not have heard yet.
    closing: RefCell<Vec<Rc<Live>>>,
    /// When the wait of [`Self::flush`] is over.
    pub(crate) last_words: LastWords,
    /// Grace period before a soft-closed tab's PTY is reaped.
    undo_grace: Cell<Duration>,
    next: Cell<SessionId>,
    launch: Arc<LaunchFn>,
    /// The switch of `claude_tab` is off.
    plain: Cell<bool>,
    clipboard: Clipboard,
    /// The copies of all tabs: ⌘C in one is for ⌘V in any.
    copies: Copies,
    /// The home folder, with its links resolved.
    home: Option<PathBuf>,
    answered_lines: OnceLock<Sender<(SessionId, u64)>>,
    woken: Sender<SessionId>,
    /// Lists folders for the dialog, and looks at the one Create asks for.
    /// Each has its own thread, so a list that does not end holds up no
    /// Create.
    lists: Newest<ListQuery>,
    checks: Newest,
    checkouts: Newest<PathBuf>,
    last_switch: Cell<u64>,
    answered: Sender<Answer>,
    pick_folder_fn: FolderPicker,
    /// Guards against opening two native Finder choosers on double-click.
    picking: Arc<AtomicBool>,
    /// The size of the window, for the dialog.
    viewport: Cell<(f32, f32)>,
    queue: RefCell<Option<Queue<Action>>>,
    rush_dirs: Option<rush_bridge::RushDirs>,
    /// Automatic `rush --daemon` supervision & telemetry bridge (initialized on
    /// first non-fallback `rush` shell launch).
    rush: RefCell<Option<RushBridge>>,
    telemetry: Sender<TelemetrySnapshot>,
    /// Native macOS host + per-session process-tree metrics sampler.
    sys_metrics: Option<SysMetricsSampler>,
    /// The `RUSTERM_TAB_ID` of each session, for the process rows of its tab.
    tab_ids: RefCell<BTreeMap<SessionId, String>>,
    /// Terminal font size applied to newly opened and live sessions.
    font_size: Cell<f32>,
    /// Local Unix-domain-socket control plane server, when active.
    control_server: Option<ControlServer>,
    /// Private sibling `mailbox` directory derived from this window's trusted
    /// `workspaces.json` path (never from `HOME` or client RPC params).
    mail_root: Option<PathBuf>,
    /// Per-window in-memory mailbox authority hub and background FIFO worker.
    mail_hub: RefCell<Option<Arc<crate::mailbox::rpc::LiveMailHub>>>,
    /// Per-window queued/in-flight/retry mailbox deactivation flush state.
    mail_deact_flushes: RefCell<crate::profile_view::DeactFlushTracker>,
    /// Optional connection to a `rustermd` background PTY daemon.
    daemon: Option<DaemonRuntime>,
    /// Why there is none although a `rustermd` was given: a thread for its
    /// tabs could not be started.
    no_threads: Option<std::io::Error>,
    /// Pending inline Auto-Ask notices pushed by `rustermd` awaiting GUI pickup.
    auto_nudge_notices: Arc<Mutex<BTreeMap<SessionId, AutoNudgeNotice>>>,
    /// Finds the Claude session of the daemon-backed tabs.
    claude_scan: Option<Arc<ScanLoop>>,
    /// The tabs of which nothing was known at their last sync.
    claude_unread: RefCell<HashSet<SessionId>>,
    /// What was last read of each workspace, for the tab picker.
    pub(crate) looked: RefCell<HashMap<u64, Look>>,
    /// Each command and dialog that waits for a new shell holds a clone.
    on_the_way: Arc<()>,
    /// What is typed in new tabs before their shells run, by tab id.
    pub(crate) kept: RefCell<std::collections::HashMap<String, crate::typed_ahead::Kept>>,
    /// The keyboard went to a shown tab that has no shell yet, and the user has
    /// not gone to the search bar since.
    pub(crate) start_has_keyboard: Cell<bool>,
    /// How a thread gets something done in the window.
    way_back: RefCell<Option<Sender<OnWindow>>>,
    /// What goes on when a tab has its shell, in the order it began to wait.
    waiting: RefCell<Vec<(String, Waiting)>>,
}

/// How the shell of a new tab is chosen. A thread can ask.
type LaunchFn = dyn Fn() -> Result<Launch, String> + Send + Sync;

/// What the window knows, without the disk, of the shell of a new tab. A thread
/// does the rest: it reads the disk, which can be late, and asks `rustermd`.
pub(crate) struct Asker {
    client: Arc<DaemonClient>,
    window: Weak<()>,
    launch: Arc<LaunchFn>,
    claude: Option<ClaudeSetup>,
    tab_id: String,
    folder: Option<PathBuf>,
    workspace: String,
    binding: crate::profiles::Binding,
}

/// What `rustermd` is going to be asked for the shell of a new tab.
pub(crate) struct Ready {
    client: Arc<DaemonClient>,
    window: Weak<()>,
    request: SpawnSessionRequest,
}

impl Asker {
    /// Reads the disk. The error says why there is no shell to ask for.
    pub(crate) fn ready(self) -> Result<Ready, String> {
        let mut launch = (self.launch)()?;
        if let Some(folder) = self.folder {
            launch.options.cwd = folder;
        }
        crate::ensure_rush_login_arg(&mut launch);
        if let Some(claude) = self.claude {
            claude.apply(&mut launch.options, &self.tab_id, &self.binding);
        }
        tab_id::set_in(&mut launch.options.env, &self.tab_id);
        let mut request =
            SpawnSessionRequest::from_options(self.workspace, launch.options, launch.fallback);
        request.binding = self.binding;
        // The disk can be late: the next window starts the tab itself.
        if self.window.strong_count() == 0 {
            return Err("the window was closed meanwhile".to_owned());
        }
        Ok(Ready {
            client: self.client,
            window: self.window,
            request,
        })
    }

    /// Both steps, for the folder of the tab or for `folder`.
    pub(crate) fn ask(self, folder: Option<&Path>) -> Result<SessionInfo, String> {
        self.ready()?.ask(folder, None)
    }
}

impl Ready {
    /// Waits for as long as the window is there. `folder` and `workspace` take
    /// the place of what was not known when the request was made.
    pub(crate) fn ask(
        self,
        folder: Option<&Path>,
        workspace: Option<&str>,
    ) -> Result<SessionInfo, String> {
        let shell = self.ask_why(folder, workspace);
        shell.map_err(|error| error.to_string())
    }

    /// [`Self::ask`], with the kind of the error.
    pub(crate) fn ask_why(
        self,
        folder: Option<&Path>,
        workspace: Option<&str>,
    ) -> std::io::Result<SessionInfo> {
        let Self {
            client,
            window,
            mut request,
        } = self;
        if let Some(folder) = folder {
            request.options.cwd = folder.to_path_buf();
        }
        if let Some(workspace) = workspace {
            workspace.clone_into(&mut request.workspace);
        }
        client.spawn_until(request, &mut || window.strong_count() == 0)
    }
}

/// Why a tab has no shell, and what the tab then shows of its folder.
#[derive(Debug)]
pub(crate) struct NoShell {
    why: String,
    branch: Option<String>,
}

impl NoShell {
    /// Reads the branch of `folder` from the disk, so it is not for the thread
    /// of the window.
    pub(crate) fn new(why: String, folder: Option<&Path>) -> Self {
        let branch = folder.and_then(git_head::branch_for);
        Self { why, branch }
    }
}

/// What a new shell gets for Claude Code. The folders and the switch are those
/// at the start of the tab.
struct ClaudeSetup {
    data: PathBuf,
    folders: Option<crate::context_usage::Folders>,
    on: bool,
    /// When the start began.
    since: SystemTime,
}

impl ClaudeSetup {
    /// Reads the disk.
    fn apply(
        self,
        options: &mut crate::terminal::SpawnOptions,
        tab_id: &str,
        binding: &crate::profiles::Binding,
    ) {
        // What an agent wrote into the folder of a hook does not stay.
        let args = self.on.then(|| {
            if let Err(err) = claude_tab::write_plugin(&self.data) {
                eprintln!("{CLI}: cannot write the plugin for Claude Code: {err}");
            }
            crate::start_hook::agent_args(&self.data)
                .inspect_err(|err| eprintln!("{CLI}: cannot write the start hook: {err}"))
        });
        crate::start_hook::offer(options, args.and_then(Result::ok));
        // Not one that could not be written.
        let plugin = claude_tab::plugin_in(&self.data);
        claude_tab::apply(options, plugin.as_deref(), self.on, |name| {
            std::env::var_os(name)
        });
        let settings = self.folders.and_then(|folders| {
            // What an earlier shell of this tab left. Without the connection
            // nothing would replace it.
            crate::context_usage::remove_record_before(&folders.data, tab_id, self.since);
            let user = binding.config(&folders.home).join("settings.json");
            let managed =
                Path::new("/Library/Application Support/ClaudeCode/managed-settings.json");
            // Of the project only the folder that the tab opens in is known.
            let project = options.cwd.join(".claude");
            let project = [
                project.join("settings.json"),
                project.join("settings.local.json"),
            ];
            crate::start_hook::respect(options, &[&user, managed, &project[0], &project[1]]);
            let exe = std::env::current_exe().ok()?;
            crate::context_usage::launch_settings(&exe, Some(&user))
        });
        claude_tab::connect(options, settings, self.on);
        crate::ask::hook::offer(options, self.on);
    }
}

impl Sessions {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(
        launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
        clipboard: Clipboard,
        woken: Sender<SessionId>,
        answered: Sender<Answer>,
        telemetry: Sender<TelemetrySnapshot>,
        sys_metrics_tx: Sender<SystemMetrics>,
        before_read: BeforeRead,
    ) -> Self {
        Self::new_with_daemon(
            launch,
            clipboard,
            woken,
            answered,
            telemetry,
            sys_metrics_tx,
            before_read,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_daemon(
        launch: impl Fn() -> Result<Launch, String> + Send + Sync + 'static,
        clipboard: Clipboard,
        woken: Sender<SessionId>,
        answered: Sender<Answer>,
        telemetry: Sender<TelemetrySnapshot>,
        sys_metrics_tx: Sender<SystemMetrics>,
        before_read: BeforeRead,
        // With the process that it is.
        daemon_client: Option<(Arc<DaemonClient>, u32)>,
    ) -> Self {
        // As [`Self::home`], for the threads.
        let home = std::env::var_os("HOME")
            .map(|home| std::fs::canonicalize(&home).unwrap_or_else(|_| home.into()));
        let lists = {
            let (home, answered) = (home.clone(), answered.clone());
            let before_read = Arc::clone(&before_read);
            Newest::new(move |query: ListQuery| {
                before_read(Reading::List, &query.text);
                let rows = if query.inside {
                    let probe = format!("{}/", query.text.trim_end_matches('/'));
                    new_workspace::matching(&probe, home.as_deref())
                } else {
                    new_workspace::matching(&query.text, home.as_deref())
                };
                answered.send(Answer::Listed {
                    start: new_workspace::start_for(&query.text, home.as_deref()),
                    text: query.text,
                    rows,
                });
            })
        };
        let checks = {
            let (home, answered) = (home.clone(), answered.clone());
            Newest::new(move |text: String| {
                before_read(Reading::Create, &text);
                let folder = new_workspace::usable(&text, home.as_deref()).map(|folder| {
                    let start = Start::of(&folder);
                    (folder, start)
                });
                answered.send(Answer::Checked { text, folder });
            })
        };
        let checkouts = {
            let answered = answered.clone();
            Newest::new(move |folder: PathBuf| {
                if let Ok(main) = discover::main_checkout(&folder) {
                    answered.send(Answer::Checkout { folder, main });
                }
            })
        };
        let sys_metrics = SysMetricsSampler::start(move |snap| {
            sys_metrics_tx.send(snap);
        })
        .ok();
        if let Some(sampler) = &sys_metrics {
            sampler.watch(&crate::seen::of_the_next_window());
        }
        let auto_nudge_notices: Arc<Mutex<BTreeMap<SessionId, AutoNudgeNotice>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        // Output and reports of a tab are when its Claude session changes, also
        // when the window is not woken for them.
        let looking = Arc::<OnceLock<Weak<ScanLoop>>>::default();
        let looked = Arc::clone(&looking);
        let mut no_threads = None;
        let daemon = daemon_client.and_then(|(client, daemon_pid)| {
            // Another one at the same socket has other tabs with these numbers.
            client.only(daemon_pid);
            let read_woken = woken.clone();
            let look = move || {
                if let Some(scan) = looked.get().and_then(Weak::upgrade) {
                    scan.request();
                }
            };
            let readers = Readers::start(&client, look, move |id| {
                let _ = read_woken.send(id);
            })
            .map_err(|error| no_threads = Some(error))
            .ok()?;
            let sub_readers = Arc::clone(&readers);
            let sub_woken = woken.clone();
            let sub_telemetry = telemetry.clone();
            let sub_notices = Arc::clone(&auto_nudge_notices);
            let sub = Listener::start(&client, &readers, daemon_pid, move |push| match push {
                DaemonPush::Wake { session_id } => {
                    // The window hears of it when the tab has been read.
                    if !sub_readers.mark(session_id) {
                        let _ = sub_woken.send(session_id);
                    }
                }
                DaemonPush::Telemetry { snapshot } => {
                    let _ = sub_telemetry.send(*snapshot);
                }
                DaemonPush::AutoNudgeFired {
                    session_id,
                    reason,
                    debounce_ms,
                } => {
                    if let Ok(mut map) = sub_notices.lock() {
                        map.insert(
                            session_id,
                            AutoNudgeNotice {
                                reason,
                                debounce_ms,
                            },
                        );
                    }
                    let _ = sub_woken.send(session_id);
                }
                DaemonPush::Shutdown => {}
            })
            .map_err(|error| no_threads = Some(error))
            .ok()?;
            let (layout_client, nudge_client) = (Arc::clone(&client), Arc::clone(&client));
            let judge = Arc::new(Mutex::new(Default::default()));
            let asking: Arc<Mutex<Vec<SessionId>>> = Arc::default();
            Some(DaemonRuntime {
                switches: Switches::new(Arc::clone(&client), daemon_pid, answered.clone()),
                client,
                readers,
                _subscription: sub,
                daemon_pid,
                layouts: Layouts::new(layout_client, daemon_pid),
                judge: Arc::clone(&judge),
                asking: Arc::clone(&asking),
                nudges: Newest::new(move |(global, sessions)| {
                    let global = Some(global);
                    let judge = *lock(&judge);
                    let asking = lock(&asking).clone();
                    tell(
                        &nudge_client,
                        daemon_pid,
                        &DaemonRequest::SetAutoNudge {
                            global,
                            sessions,
                            judge,
                            asking,
                        },
                        TABS,
                    );
                }),
            })
        });
        let claude_scan = daemon.as_ref().and_then(|runtime| {
            let client = Arc::clone(&runtime.client);
            let pid = runtime.daemon_pid;
            let shells: Shells = Arc::new(move || {
                let status = client.status().ok().filter(|s| s.daemon_pid == pid);
                status.map(|status| shells_of(&status))
            });
            let woken = woken.clone();
            ScanLoop::start(shells, move |id| {
                let _ = woken.send(id);
            })
            .ok()
            .map(Arc::new)
        });
        if let Some(scan) = &claude_scan {
            let _ = looking.set(Arc::downgrade(scan));
        }
        Self {
            background_request: Cell::new(false),
            window: Arc::new(()),
            tabs: RefCell::default(),
            parked: RefCell::default(),
            closing: RefCell::default(),
            last_words: LastWords::default(),
            undo_grace: Cell::new(DEFAULT_UNDO_GRACE),
            next: Cell::new(0),
            launch: Arc::new(launch),
            plain: Cell::new(false),
            clipboard,
            copies: Copies::default(),
            home,
            woken,
            answered_lines: OnceLock::new(),
            lists,
            checks,
            checkouts,
            last_switch: Cell::new(0),
            answered,
            pick_folder_fn: default_folder_picker(),
            picking: Arc::new(AtomicBool::new(false)),
            viewport: Cell::new((1000., 640.)),
            queue: RefCell::new(None),
            tty_jobs: RefCell::new(BTreeMap::new()),
            // The daemon assigns increasing IDs from zero. Temporary PTYs
            // are GUI-local even in daemon mode. Keep IDs exact in JSON.
            next_own: Cell::new((1 << 53) - 1),
            rush_dirs: rush_bridge::default_dirs(),
            rush: RefCell::new(None),
            telemetry,
            sys_metrics,
            tab_ids: RefCell::new(BTreeMap::new()),
            font_size: Cell::new(look::FONT_SIZE),
            control_server: None,
            mail_root: None,
            mail_hub: RefCell::new(None),
            mail_deact_flushes: RefCell::default(),
            daemon,
            no_threads,
            auto_nudge_notices,
            claude_scan,
            claude_unread: RefCell::default(),
            looked: RefCell::default(),
            on_the_way: Arc::default(),
            kept: RefCell::default(),
            start_has_keyboard: Cell::new(false),
            way_back: RefCell::default(),
            waiting: RefCell::default(),
        }
    }

    /// The tabs whose report changed only in what the window does not show of a
    /// hidden tab. It was not woken for them.
    pub(crate) fn take_details(&self) -> Vec<SessionId> {
        let daemon = self.daemon.as_ref();
        daemon.map_or_else(Vec::new, |daemon| daemon.readers.take_details())
    }

    /// Takes any pending Auto-Ask notice pushed by `rustermd` for `id`.
    pub fn take_auto_nudge_notice(&self, id: SessionId) -> Option<AutoNudgeNotice> {
        self.auto_nudge_notices.lock().ok()?.remove(&id)
    }

    /// The `--dir` of the `rush --daemon` these tabs talk to. Without a
    /// `HOME` there is none, and the path leads nowhere.
    pub(crate) fn rush_runtime_dir(&self) -> PathBuf {
        self.rush_dirs
            .as_ref()
            .map_or_else(|| PathBuf::from("/dev/null"), |dirs| dirs.daemon.clone())
    }

    /// Sets the trusted per-window private mailbox root derived from `workspaces.json`.
    pub fn with_mail_root(mut self, root: Option<PathBuf>) -> Self {
        self.mail_root = root;
        self
    }

    /// Returns this window's trusted private mailbox root, if configured.
    pub(crate) fn mail_root(&self) -> Option<&Path> {
        self.mail_root.as_deref()
    }

    /// Attaches this window's in-memory mailbox authority hub and worker.
    pub(crate) fn set_mail_hub(&self, hub: Arc<crate::mailbox::rpc::LiveMailHub>) {
        *self.mail_hub.borrow_mut() = Some(hub);
    }

    /// Returns this window's in-memory mailbox authority hub, if attached.
    pub(crate) fn mail_hub(&self) -> Option<Arc<crate::mailbox::rpc::LiveMailHub>> {
        self.mail_hub.borrow().clone()
    }

    /// Immediately marks the window's mailbox hub closed on window exit.
    pub(crate) fn close_mail_hub(&self) {
        if let Some(hub) = self.mail_hub.borrow().as_ref() {
            hub.mark_window_closed();
        }
    }

    /// Explicitly and permanently deactivates `profile_id` after profile removal.
    pub(crate) fn deactivate_mail_profile(&self, profile_id: &str) {
        if let Some(hub) = self.mail_hub.borrow().as_ref() {
            hub.deactivate_profile(profile_id);
        }
    }

    pub(crate) fn enqueue_mail_deactivation_flush(&self, profile_id: String) {
        self.mail_deact_flushes.borrow_mut().enqueue(profile_id);
    }

    pub(crate) fn take_queued_mail_deactivations(&self) -> Vec<String> {
        self.mail_deact_flushes.borrow_mut().take_queued()
    }

    pub(crate) fn record_mail_deactivation_pending(&self, profile_id: String, seq: u64) {
        self.mail_deact_flushes
            .borrow_mut()
            .record_pending(profile_id, seq);
    }

    pub(crate) fn take_mail_deactivation_pending(&self, seq: u64, profile_id: &str) -> bool {
        self.mail_deact_flushes
            .borrow_mut()
            .take_pending(seq, profile_id)
    }

    pub(crate) fn mark_mail_deactivation_retry(&self, profile_id: String) {
        self.mail_deact_flushes.borrow_mut().mark_retry(profile_id);
    }

    /// Immediately invalidates any live mailbox caller tied to `id`.
    fn invalidate_mail_session(&self, id: SessionId) {
        if let Ok(sid) = i64::try_from(id) {
            if let Some(hub) = self.mail_hub.borrow().as_ref() {
                hub.invalidate_session(sid);
            }
        }
    }

    /// Set when the `rustermd` that was given is not connected. A window with
    /// these tabs must not start shells of its own then (#355).
    pub(crate) fn no_threads(&self) -> Option<&std::io::Error> {
        self.no_threads.as_ref()
    }

    pub fn is_daemon_connected(&self) -> bool {
        self.daemon.is_some()
    }

    pub(crate) fn daemon_socket(&self) -> Option<std::path::PathBuf> {
        self.daemon
            .as_ref()
            .map(|d| d.client.socket_path().to_owned())
    }

    pub fn daemon_pid(&self) -> Option<u32> {
        self.daemon.as_ref().map(|d| d.daemon_pid)
    }

    /// Asks whether no agent of the profile works. The answer comes as
    /// [`Answer::ProfileIdle`] with this number.
    pub(crate) fn check_profile_idle(&self, id: &str, number: u64) {
        let answered = self.answered.clone();
        let Some(daemon) = &self.daemon else {
            answered.send(Answer::ProfileIdle(number, Ok(())));
            return;
        };
        let (client, id) = (Arc::clone(&daemon.client), id.to_owned());
        let failed = self.answered.clone();
        let asks = std::thread::Builder::new()
            .name("profile".into())
            .spawn(move || {
                // The window may have been started from a tab of another
                // instance. Never use that inherited identity here.
                let ask = crate::hive::Request::CheckIdle { profile_id: id };
                let idle = client.pipeline_for(ask, Some(Default::default()), None);
                let idle = idle.map(|_| ()).map_err(|error| error.to_string());
                answered.send(Answer::ProfileIdle(number, idle));
            });
        if let Err(error) = asks {
            let error = format!("cannot start a thread: {error}");
            failed.send(Answer::ProfileIdle(number, Err(error)));
        }
    }

    /// Asks a thread for the main checkout of the folder of a workspace, for
    /// its settings. The answer comes as [`Answer::Checkout`].
    pub(crate) fn find_checkout(&self, folder: PathBuf) {
        self.checkouts.ask(folder);
    }

    /// Keeps the layout in `rustermd` for the next window, if it does not have
    /// it yet. Another `rustermd` does not have these tabs, and keeps its own.
    /// Returns at once.
    pub fn save_daemon_layout(&self, layout: DaemonLayout) {
        if let Some(daemon) = self.daemon.as_ref().filter(|d| !d.readers.ended()) {
            daemon.layouts.ask(layout);
        }
    }

    /// Who judges. The next [`Self::sync_auto_nudge`] takes it along.
    pub fn set_judge(&self, settings: crate::judge::JudgeSettings) {
        if let Some(daemon) = &self.daemon {
            *lock(&daemon.judge) = settings;
        }
    }

    /// The tabs with a panel of a question, sent with the next
    /// [`Self::sync_auto_nudge`].
    pub(crate) fn set_asking(&self, sessions: Vec<SessionId>) {
        if let Some(daemon) = &self.daemon {
            *lock(&daemon.asking) = sessions;
        }
    }

    /// Syncs the resolved per-session Auto-Ask enabled state to `rustermd`.
    /// Another one has other tabs with these numbers, and Auto-Ask types.
    /// Returns at once.
    pub fn sync_auto_nudge(&self, global: bool, sessions: Vec<(SessionId, bool)>) {
        if let Some(daemon) = self.daemon.as_ref().filter(|d| !d.readers.ended()) {
            daemon.nudges.ask((global, sessions));
        }
    }

    /// Re-attaches an already-running daemon session to a local [`Live`] view.
    pub fn attach_existing(&self, info: &SessionInfo) -> Session {
        let Some(daemon) = &self.daemon else {
            let mut session = Session::new(
                &self.shown_folder(&info.folder),
                info.branch.as_deref(),
                Program::Shell,
                Status::Idle,
            );
            if let Some(id) = &info.tab_id {
                session.tab_id.clone_from(id);
            }
            return session;
        };
        let next = self.next.get().max(info.id + 1);
        self.next.set(next);

        let folder = Arc::new(Mutex::new(info.folder.clone()));
        let branch = Arc::new(Mutex::new(info.branch.clone()));
        let transport: Arc<dyn SessionTransport> = Arc::new(WindowTransport::attach(
            &daemon.client,
            &daemon.readers,
            info,
            Arc::clone(&folder),
            Arc::clone(&branch),
        ));
        let live = Live::from_transport(
            info.id,
            Arc::new(AtomicBool::new(true)),
            folder,
            branch,
            transport,
            self.clipboard.clone(),
        );
        self.watch_claude(info.id, &live, &info.binding);
        let (woken, id) = (self.woken.clone(), info.id);
        live.set_waker(move || {
            woken.send(id);
        });
        live.set_copies(&self.copies);
        live.set_font_size(self.font_size.get());
        if let Some(queue) = &*self.queue.borrow() {
            live.attach(queue.clone());
        }
        let tab = Tab::Running {
            live,
            fallback: info.fallback.clone(),
        };
        self.tabs.borrow_mut().insert(info.id, tab);
        if let Some(id) = &info.tab_id {
            self.tab_ids.borrow_mut().insert(info.id, id.clone());
        }
        self.sync_sys_roots();

        let shown = self.shown_folder(&info.folder);
        let (program, status) = shown_state(info.exit, info.status.as_ref());
        let (task_summary, progress) = shown_summary(info.status.as_ref());
        let mut session = Session::new(&shown, info.branch.as_deref(), program, status);
        if let Some(id) = &info.tab_id {
            session.tab_id.clone_from(id);
        }
        session.live = Some(info.id);
        session.path = Some(info.folder.clone());
        session.exit = info.exit;
        session.auth_source = info.binding.auth_source;
        session.block_kind = info.status.as_ref().and_then(|r| r.kind);
        session.task_title = info.status.as_ref().and_then(|r| r.title.clone());
        session.task_message = info.status.as_ref().and_then(|r| r.message.clone());
        session.task_summary = task_summary;
        session.progress = progress;
        session.subtasks = info.status.as_ref().map_or(0, |r| r.subtasks);
        session.reported = info.status.is_some();
        // The daemon keeps no time of the change, so it counts from here.
        session.status_since = session.reported.then(Instant::now);
        session
    }

    /// Has the Claude session of a daemon-backed tab looked for on a wake. Its
    /// folder, branch and state are current already.
    pub fn sync_claude(&self, id: SessionId) {
        if self.daemon.is_none() || self.live(id).is_none() {
            return;
        }
        // Output and status of the tab are the moments its Claude session changes.
        if let Some(scan) = &self.claude_scan {
            // Said before the window reads the value: a pass that ends between
            // the two must not make an empty value a Claude that ended.
            let mut unread = self.claude_unread.borrow_mut();
            if scan.scanner().unknown(id) {
                unread.insert(id);
            } else {
                unread.remove(&id);
            }
            scan.request();
        }
    }

    /// Whether no pass could say yet what runs in this tab, for example while
    /// its session file is half written. The window keeps its saved id then.
    pub(crate) fn claude_unknown(&self, id: SessionId) -> bool {
        self.claude_unread.borrow().contains(&id)
            || self
                .claude_scan
                .as_ref()
                .is_some_and(|scan| scan.scanner().unknown(id))
    }

    /// Looks for the Claude sessions of all tabs now and returns at once.
    /// `done` is called once, on a background thread, when that is done or
    /// after `max`. The window applies each changed tab as after a wake before
    /// it saves or ends the shells; `TimedOut` and `Unavailable` do not say
    /// that the saved ids are right.
    pub(crate) fn begin_claude_scan(
        &self,
        max: Duration,
        done: impl FnOnce(ScanOutcome) + Send + 'static,
    ) {
        match &self.claude_scan {
            Some(scan) => scan.scanner().scan_within(max, done),
            None => drop(std::thread::spawn(move || done(ScanOutcome::Unavailable))),
        }
    }

    /// Number of running sessions whose underlying program has not yet exited.
    pub fn live_session_count(&self) -> usize {
        self.all_live()
            .into_iter()
            .filter(|live| live.exit().is_none())
            .count()
    }

    /// Records which tab has the terminal `id`. `rustermd` knows only the tab
    /// id that it was started with.
    pub(crate) fn name_terminal(&self, id: SessionId, tab_id: &str) {
        self.tab_ids.borrow_mut().insert(id, tab_id.to_owned());
    }

    /// The window is about to end: ends the closed tabs, which nobody can
    /// reopen after it, and waits until `rustermd` has that, what was typed and
    /// the last layout, for [`LastWords`] at the most.
    pub(crate) fn flush(&self) {
        self.last_words.begin(Instant::now());
        self.flush_rest();
    }

    /// Ends and waits for what came after [`Self::flush`], but only until the
    /// time of that wait is over. Without one it waits as long as that.
    pub(crate) fn flush_rest(&self) {
        let Some(daemon) = &self.daemon else { return };
        let end = self.last_words.end(Instant::now());
        // They ended with their `rustermd`, and another one has other tabs with
        // these numbers.
        let ended = daemon.readers.ended();
        let closed = std::mem::take(&mut *self.parked.borrow_mut());
        for (tab, _) in closed.into_values().filter(|_| !ended) {
            if let Tab::Running { live, .. } = tab {
                self.end(live);
            }
        }
        for live in self.all_live() {
            live.transport().flush(end);
        }
        for live in self.closing.take() {
            live.transport().flush(end);
        }
        daemon.layouts.flush(end);
        daemon.nudges.flush(end);
        daemon.switches.worker.flush(end);
    }

    /// Ends a tab without waiting. `rustermd` hears of it later, and a window
    /// that closes waits for that.
    fn end(&self, live: Rc<Live>) {
        live.end();
        let mut closing = self.closing.borrow_mut();
        let now = Instant::now();
        closing.push(live);
        closing.retain(|live| !live.transport().flush(now));
    }

    /// Requests the window host to close immediately without re-invoking
    /// `close_requested`.
    pub fn close_window(&self) {
        if let Some(queue) = &*self.queue.borrow() {
            queue.close();
        }
    }

    /// Explicitly terminates all live sessions: sends `daemon.shutdown` when
    /// connected to `rustermd`, or terminates and reaps all in-process sessions.
    pub fn shutdown_all(&self) {
        if let Some(daemon) = &self.daemon {
            let _ = daemon.client.shutdown();
            return;
        }
        let mut live = self.all_live();
        live.extend(self.all_parked_live());
        for item in &live {
            item.end();
        }
        for item in &live {
            item.wait_for_end();
        }
    }

    /// Replaces the native folder picker callback (used by headless tests).
    pub fn with_folder_picker(mut self, pick_folder_fn: FolderPicker) -> Self {
        self.pick_folder_fn = pick_folder_fn;
        self
    }

    /// Attaches the active local control server so its socket path is injected
    /// into spawned tabs (`RUSTERM_SOCKET`) and cleaned up on drop.
    pub fn with_control_server(mut self, server: Option<ControlServer>) -> Self {
        self.control_server = server;
        self
    }

    /// Configures how long soft-closed tabs stay alive for instant revival
    /// (`Duration::ZERO` disables parking and terminates immediately).
    pub fn with_undo_grace(self, grace: Duration) -> Self {
        self.undo_grace.set(grace);
        self
    }

    /// Tabs of `rustermd` that come after this say there when they were late.
    pub(crate) fn with_record(self, record: Option<&Record>) -> Self {
        if let (Some(daemon), Some(record)) = (&self.daemon, record) {
            daemon.readers.record_to(record.clone());
        }
        self
    }

    /// Path of the active control socket, if the control server is running.
    pub fn control_socket(&self) -> Option<&Path> {
        self.control_server.as_ref().map(ControlServer::socket_path)
    }

    /// Run the program itself as the PTY leader, so its exit (including
    /// signals) is authoritative. Never write a command into a login shell.
    pub(crate) fn open_tty(
        &self,
        options: crate::terminal::SpawnOptions,
        parent: SessionId,
    ) -> Result<Session, String> {
        let id = self.next_own.get();
        self.next_own.set(id - 1);
        let mut session = Session::new(
            &self.shown_folder(&options.cwd),
            None,
            Program::Shell,
            Status::Running,
        );
        session.live = Some(id);
        session.path = Some(options.cwd.clone());
        session.tty_parent = Some(parent);
        session.features.auto_nudge = crate::FeatureFlag::Off;
        session.session_name = Some("Interactive TTY".into());
        let mut options = options.env(crate::names::var!("SESSION_ID"), id.to_string());
        crate::record_tab_owner(&mut options.env);
        tab_id::set_in(&mut options.env, &session.tab_id);
        let live = self.start_local(id, options, true)?;
        self.tabs.borrow_mut().insert(
            id,
            Tab::Running {
                live,
                fallback: None,
            },
        );
        Ok(session)
    }

    /// Starts a shell, in `folder` if one is given, and returns the tab that
    /// shows it. Injects `RUSTERM_SESSION_ID`, `RUSTERM_WORKSPACE` (when known),
    /// and `RUSTERM_SOCKET` (when the control server is active).
    #[cfg(test)]
    pub fn open(&self, folder: Option<&Path>, workspace_name: Option<&str>) -> Session {
        self.start_in(
            &tab_id::new(),
            folder,
            workspace_name,
            true,
            &Default::default(),
        )
    }

    /// Starts a shell in `folder` with explicit initial visibility (`visible =
    /// false` keeps background tabs silent until switched into view).
    pub(crate) fn start_in(
        &self,
        tab_id: &str,
        folder: Option<&Path>,
        workspace_name: Option<&str>,
        visible: bool,
        binding: &crate::profiles::Binding,
    ) -> Session {
        if self.daemon.is_some() {
            let mut session =
                self.open_in_daemon(tab_id, folder, workspace_name.unwrap_or(""), binding);
            session.auth_source = binding.auth_source;
            return session;
        }
        let id = self.next.get();
        self.next.set(id + 1);
        let tab = match self.start(id, tab_id, folder, workspace_name, visible, binding) {
            Ok(tab) => tab,
            Err(error) => Tab::Failed(error.into()),
        };
        let (path, branch) = match &tab {
            Tab::Running { live, .. } => (Some(live.folder()), live.branch()),
            Tab::Failed(_) => {
                let path = folder.map(Path::to_path_buf);
                let branch = path.as_deref().and_then(git_head::branch_for);
                (path, branch)
            }
        };
        let shown = path
            .as_deref()
            .map_or_else(|| "~".to_owned(), |path| self.shown_folder(path));
        self.tabs.borrow_mut().insert(id, tab);
        self.tab_ids.borrow_mut().insert(id, tab_id.to_owned());
        self.sync_sys_roots();
        let mut session = Session::new(&shown, branch.as_deref(), Program::Shell, Status::Idle);
        session.tab_id = tab_id.to_owned();
        session.live = Some(id);
        session.path = path;
        session.auth_source = binding.auth_source;
        session
    }

    /// Tabs that are opened from now on get the Rusterm skills and startup
    /// text, or with `plain` neither. Writes the plugin of this build.
    pub(crate) fn set_plain_terminal(&self, plain: bool) {
        self.plain.set(plain);
        if !plain {
            if let Some(Err(err)) =
                crate::restart_window::data_dir().map(|data| claude_tab::write_plugin(&data))
            {
                eprintln!("{CLI}: cannot write the plugin for Claude Code: {err}");
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_plain_terminal(&self) -> bool {
        self.plain.get()
    }

    /// The switch as the file keeps it.
    pub(crate) fn apply_claude_switch(&self, saved: &crate::store::Saved) {
        self.set_plain_terminal(saved.plain_terminal);
    }

    /// `None` without a data folder: there is no installation to speak of then.
    fn claude_setup(&self) -> Option<ClaudeSetup> {
        Some(ClaudeSetup {
            data: crate::restart_window::data_dir()?,
            folders: crate::context_usage::folders(),
            on: !self.plain.get(),
            since: SystemTime::now(),
        })
    }

    /// Starts a shell in `rustermd` and waits for it. The three steps are also
    /// for a caller that must not wait: the first and the last belong to the
    /// thread of the window, what is between them to any thread.
    fn open_in_daemon(
        &self,
        tab_id: &str,
        folder: Option<&Path>,
        workspace: &str,
        binding: &crate::profiles::Binding,
    ) -> Session {
        let Some(asker) = self.asker_for(tab_id, folder, workspace, binding) else {
            unreachable!("checked by caller");
        };
        let spawned = asker.ready().and_then(|ready| {
            let spawned = ready.client.spawn_session(ready.request);
            spawned.map_err(|error| error.to_string())
        });
        let spawned = spawned.map_err(|why| NoShell::new(why, folder));
        self.attach_spawned(tab_id, folder, spawned)
    }

    /// Starts a shell in `rustermd` on a thread of its own, which waits for as
    /// long as the window is there. `false` without a `rustermd`.
    pub(crate) fn start_off_thread(
        &self,
        tab_id: &str,
        folder: Option<&Path>,
        workspace: &str,
        binding: &crate::profiles::Binding,
        tell: impl FnOnce(Result<SessionInfo, NoShell>) + Send + 'static,
    ) -> bool {
        let Some(asker) = self.asker_for(tab_id, folder, workspace, binding) else {
            return false;
        };
        let folder = folder.map(Path::to_path_buf);
        let worker = std::thread::Builder::new().name("tab-start".into());
        let started = worker.spawn(move || {
            let shell = asker.ask(None);
            tell(shell.map_err(|why| NoShell::new(why, folder.as_deref())));
        });
        started.expect("a thread for the start of a tab");
        true
    }

    /// Who can ask for the shell of a tab. `None` without a `rustermd`.
    pub(crate) fn asker(
        &self,
        tab_id: &str,
        workspace: &str,
        binding: &crate::profiles::Binding,
    ) -> Option<Asker> {
        self.asker_for(tab_id, None, workspace, binding)
    }

    fn asker_for(
        &self,
        tab_id: &str,
        folder: Option<&Path>,
        workspace: &str,
        binding: &crate::profiles::Binding,
    ) -> Option<Asker> {
        let daemon = self.daemon.as_ref()?;
        Some(Asker {
            client: Arc::clone(&daemon.client),
            window: Arc::downgrade(&self.window),
            launch: Arc::clone(&self.launch),
            claude: self.claude_setup(),
            tab_id: tab_id.to_owned(),
            folder: folder.map(Path::to_path_buf),
            workspace: workspace.to_owned(),
            binding: binding.clone(),
        })
    }

    /// Counts a shell that is asked for and has no tab yet, until it is
    /// dropped. The quit question counts it.
    pub(crate) fn shell_on_the_way(&self) -> Arc<()> {
        Arc::clone(&self.on_the_way)
    }

    pub(crate) fn shells_on_the_way(&self) -> usize {
        Arc::strong_count(&self.on_the_way) - 1
    }

    pub(crate) fn has_daemon(&self) -> bool {
        self.daemon.is_some()
    }

    pub(crate) fn set_way_back(&self, back: Sender<OnWindow>) {
        *self.way_back.borrow_mut() = Some(back);
    }

    /// `None` in a window of a unit test.
    pub(crate) fn way_back(&self) -> Option<Sender<OnWindow>> {
        self.way_back.borrow().clone()
    }

    pub(crate) fn when_it_has_a_shell(&self, tab_id: String, then: Waiting) {
        self.waiting.borrow_mut().push((tab_id, then));
    }

    /// Takes what no longer waits for the tab that it names.
    pub(crate) fn take_waiting(&self, waits: impl Fn(&str) -> bool) -> Vec<Waiting> {
        let all = std::mem::take(&mut *self.waiting.borrow_mut());
        let (still, ready): (Vec<_>, Vec<_>) = all.into_iter().partition(|(tab, _)| waits(tab));
        *self.waiting.borrow_mut() = still;
        ready.into_iter().map(|(_, then)| then).collect()
    }

    /// Closes a shell that arrived for no tab, unless somebody typed into it.
    /// After a lost answer, two starts of one tab can find the same shell.
    pub(crate) fn close_unused(&self, id: SessionId) -> Option<std::thread::JoinHandle<()>> {
        if self.tabs.borrow().contains_key(&id) || self.parked.borrow().contains_key(&id) {
            return None;
        }
        let client = Arc::clone(&self.daemon.as_ref()?.client);
        Some(std::thread::spawn(move || {
            if client
                .program_status(id)
                .is_ok_and(|now| now.user_input_seq == 0)
            {
                let _ = client.close_session(id);
            }
        }))
    }

    /// The tab for the answer to an [`Asker`]. An error is shown in the tab.
    pub(crate) fn attach_spawned(
        &self,
        tab_id: &str,
        folder: Option<&Path>,
        spawned: Result<SessionInfo, NoShell>,
    ) -> Session {
        match spawned {
            Ok(info) => {
                let mut session = self.attach_existing(&info);
                // Also with an older daemon, which does not send the id back.
                session.tab_id = tab_id.to_owned();
                self.tab_ids.borrow_mut().insert(info.id, tab_id.to_owned());
                session
            }
            Err(NoShell { why, branch }) => {
                // rustermd gives the next number to the next shell.
                let id = self.next_own.get();
                self.next_own.set(id - 1);
                let path = folder.map(Path::to_path_buf);
                let shown = path
                    .as_deref()
                    .map_or_else(|| "~".to_owned(), |path| self.shown_folder(path));
                self.tabs.borrow_mut().insert(id, Tab::Failed(why.into()));
                let mut session =
                    Session::new(&shown, branch.as_deref(), Program::Shell, Status::Idle);
                session.tab_id = tab_id.to_owned();
                session.live = Some(id);
                session.path = path;
                session
            }
        }
    }

    /// A folder as a tab writes it, with `~` for the home folder.
    pub fn shown_folder(&self, path: &Path) -> String {
        folder::shown(path, self.home.as_deref())
    }

    fn start(
        &self,
        id: SessionId,
        tab_id: &str,
        folder: Option<&Path>,
        workspace_name: Option<&str>,
        visible: bool,
        binding: &crate::profiles::Binding,
    ) -> Result<Tab, String> {
        let mut launch = (self.launch)()?;
        if let Some(folder) = folder {
            launch.options.cwd = folder.to_path_buf();
        }
        if let Some(claude) = self.claude_setup() {
            claude.apply(&mut launch.options, tab_id, binding);
        }
        // Unconditionally inject Rusterm session identity & control-plane socket
        // into every spawned PTY (including `$SHELL` fallback).
        if let Some(socket) = self.control_socket() {
            if !launch
                .options
                .env
                .iter()
                .any(|(k, _)| k == crate::names::var!("SOCKET"))
            {
                launch.options.env.push((
                    crate::names::var!("SOCKET").into(),
                    socket.as_os_str().to_os_string(),
                ));
            }
        } else if !launch
            .options
            .env
            .iter()
            .any(|(k, _)| k == crate::names::var!("SOCKET"))
        {
            launch.options.env.push((
                crate::names::var!("SOCKET").into(),
                transport::default_control_socket_path().into_os_string(),
            ));
        }
        crate::record_tab_owner(&mut launch.options.env);
        launch.options.env.push((
            crate::names::var!("SESSION_ID").into(),
            id.to_string().into(),
        ));
        tab_id::set_in(&mut launch.options.env, tab_id);
        if let Some(ws) = workspace_name.filter(|s| !s.is_empty()) {
            launch
                .options
                .env
                .push((crate::names::var!("WORKSPACE").into(), ws.into()));
        }
        crate::ensure_rush_login_arg(&mut launch);
        if !launch.fallback && rush_bridge::is_rush_program(&launch.options.program) {
            self.ensure_rush_bridge(&launch.options.program);
            if let Some(bridge) = self.rush.borrow().as_ref() {
                let rush = launch.options.program.clone();
                if let Err(err) = bridge.prepare_session(&rush, id, &mut launch.options) {
                    eprintln!("{CLI}: rush shims unavailable: {err}");
                }
            }
        }
        crate::start_hook::mark(&mut launch.options, id);
        binding.prepare_shell(&mut launch.options)?;
        let fallback = launch.fallback.then(|| launch.options.program.clone());
        let live = self.start_local(id, launch.options, visible)?;
        Ok(Tab::Running { live, fallback })
    }

    fn start_local(
        &self,
        id: SessionId,
        options: crate::terminal::SpawnOptions,
        visible: bool,
    ) -> Result<Rc<Live>, String> {
        let woken = self.woken.clone();
        let live =
            Live::start_with_visibility(id, options, self.clipboard.clone(), visible, move |id| {
                woken.send(id);
            })?;
        live.set_copies(&self.copies);
        live.set_font_size(self.font_size.get());
        if let Some(queue) = &*self.queue.borrow() {
            live.attach(queue.clone());
        }
        Ok(live)
    }

    fn ensure_rush_bridge(&self, rush_program: &Path) {
        if self.rush.borrow().is_some() {
            return;
        }
        let tx = self.telemetry.clone();
        let Some(dirs) = self.rush_dirs.clone() else {
            eprintln!("{CLI}: rush shims unavailable: HOME is not set");
            return;
        };
        if let Ok(bridge) = RushBridge::start_with(
            rush_program.to_path_buf(),
            dirs,
            rush_bridge::REPAIR_INTERVAL,
            move |snap| {
                tx.send(snap);
            },
        ) {
            *self.rush.borrow_mut() = Some(bridge);
        }
    }

    /// Test seam: reads the Claude session files of this folder.
    #[cfg(test)]
    pub(crate) fn set_agy_dir(&self, dir: PathBuf) {
        if let Some(scan) = &self.claude_scan {
            scan.scanner().set_agy_dir(dir);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_claude_sessions_dir(&self, dir: PathBuf) {
        if let Some(scan) = &self.claude_scan {
            scan.scanner().set_dir(dir);
        }
    }

    /// Puts a daemon-backed tab under the Claude scanner, and asks for a pass.
    fn watch_claude(&self, id: SessionId, live: &Live, binding: &crate::profiles::Binding) {
        if let Some(scan) = &self.claude_scan {
            // `Default` uses the scanner's own folder, which tests can replace.
            let dir = (binding.profile_id != crate::profiles::DEFAULT)
                .then(|| binding.directory())
                .flatten()
                .map(|dir| dir.join("sessions"));
            scan.scanner().register_in(id, live.claude_slot(), dir);
            scan.scanner().watch_agy(id, live.agy_slot());
            scan.request();
        }
    }

    /// Whether the daemon could not be asked lately. While it is so, the
    /// window keeps the Claude ids of its tabs: the shells end with the daemon.
    pub fn daemon_unreachable(&self) -> bool {
        let lost = |daemon: &DaemonRuntime| daemon.readers.lost();
        self.daemon.as_ref().is_some_and(lost)
            || self
                .claude_scan
                .as_ref()
                .is_some_and(|scan| scan.scanner().unreachable())
    }

    /// Whether `rustermd` is gone, for a thread that must not keep the readers.
    pub(crate) fn daemon_gone(&self) -> impl Fn() -> bool + Send + 'static {
        let readers = self.daemon.as_ref().map(|d| Arc::downgrade(&d.readers));
        move || {
            let gone = |readers: &Weak<Readers>| readers.upgrade().is_none_or(|r| r.lost());
            readers.as_ref().is_some_and(gone)
        }
    }

    /// Whether the sampler runs at the rate of the open telemetry panel.
    #[cfg(test)]
    pub(crate) fn telemetry_sampling(&self) -> bool {
        self.sys_metrics
            .as_ref()
            .is_some_and(SysMetricsSampler::is_panel_open)
    }

    pub fn set_telemetry_open(&self, open: bool) {
        if let Some(daemon) = &self.daemon {
            daemon
                .switches
                .ask(self.next_switch(), DaemonRequest::TelemetrySetOpen { open });
        } else if let Some(bridge) = self.rush.borrow().as_ref() {
            bridge.set_panel_open(open);
        }
        if let Some(sampler) = &self.sys_metrics {
            sampler.set_panel_open(open);
        }
    }

    fn sync_sys_roots(&self) {
        let Some(sampler) = &self.sys_metrics else {
            return;
        };
        let tabs = self.tabs.borrow();
        let tab_ids = self.tab_ids.borrow();
        let roots: Vec<(SessionId, u32)> = tabs
            .iter()
            .filter_map(|(&id, tab)| match tab {
                Tab::Running { live, .. } => live.pid().map(|pid| (id, pid)),
                Tab::Failed(_) => None,
            })
            .collect();
        let process_roots: Vec<crate::processes::TabRoot> = tabs
            .iter()
            .filter_map(|(id, tab)| match tab {
                Tab::Running { live, .. } => Some((id, live.pid()?)),
                Tab::Failed(_) => None,
            })
            .filter_map(|(id, pid)| {
                Some(crate::processes::TabRoot {
                    tab_id: tab_ids.get(id)?.clone(),
                    pid,
                })
            })
            .collect();
        sampler.set_roots(roots);
        sampler.set_process_roots(process_roots);
    }

    /// Whether the Processes page is open: command text and ports are read
    /// only then.
    pub fn set_process_detail(&self, tab: Option<String>) {
        if let Some(sampler) = &self.sys_metrics {
            sampler.set_process_detail(tab);
        }
    }

    /// The process rows of each tab at the last sampler tick.
    pub fn processes(&self) -> Vec<crate::processes::TabProcesses> {
        self.sys_metrics
            .as_ref()
            .map(SysMetricsSampler::processes)
            .unwrap_or_default()
    }

    fn next_switch(&self) -> u64 {
        self.last_switch.set(self.last_switch.get() + 1);
        self.last_switch.get()
    }

    /// The answer comes as [`Answer::Switched`] with the number.
    pub fn set_gate(&self, limit: usize) -> u64 {
        let number = self.next_switch();
        if let Some(daemon) = &self.daemon {
            let switch = DaemonRequest::TelemetrySetGate { limit };
            daemon.switches.ask(number, switch);
            return number;
        }
        if let Some(bridge) = self.rush.borrow().as_ref() {
            bridge.set_gate(limit);
        }
        self.answered.send(Answer::Switched(number));
        number
    }

    /// As [`Self::set_gate`].
    pub fn set_debug(&self, session_id: &str, enabled: bool) -> u64 {
        let number = self.next_switch();
        if let Some(daemon) = &self.daemon {
            let switch = DaemonRequest::TelemetrySetDebug {
                session_id: session_id.to_owned(),
                enabled,
            };
            daemon.switches.ask(number, switch);
            return number;
        }
        if let Some(bridge) = self.rush.borrow().as_ref() {
            bridge.set_debug(session_id, enabled);
        }
        self.answered.send(Answer::Switched(number));
        number
    }

    pub fn reset_stats(&self) {
        if let Some(daemon) = &self.daemon {
            let number = self.next_switch();
            daemon.switches.ask(number, DaemonRequest::TelemetryReset);
        } else if let Some(bridge) = self.rush.borrow().as_ref() {
            bridge.reset_stats();
        }
    }

    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// The clipboard now, and the ⌘C that is on its way, if one is.
    pub(crate) fn clipboard_now(
        &self,
    ) -> (
        Option<String>,
        Option<std::sync::Arc<crate::copies::Copied>>,
    ) {
        // Asked before the clipboard is read, as for a paste in a tab.
        let late = self.copies.late();
        (crate::copies::text_of(&self.clipboard), late)
    }

    /// The copies of the window, for a copy button that is not in a tab.
    pub(crate) fn copies(&self) -> &Copies {
        &self.copies
    }

    /// Has the window look at the tab of `id` again.
    pub(crate) fn wake(&self, id: SessionId) {
        self.woken.send(id);
    }

    pub(crate) fn hear_answered(&self, to: Sender<(SessionId, u64)>) {
        let _ = self.answered_lines.set(to);
    }

    /// Says after `time` that the time of `line` of `id` is over.
    pub(crate) fn after(&self, id: SessionId, line: u64, time: std::time::Duration) {
        let Some(to) = self.answered_lines.get().cloned() else {
            return;
        };
        // Without a thread the line stays until the next question.
        let _ = std::thread::Builder::new()
            .name("rusterm-answered".into())
            .spawn(move || {
                std::thread::sleep(time);
                to.send((id, line));
            });
    }

    pub(crate) fn copy_text(&self, text: &str) {
        if let Err(error) = self.copies.put(&self.clipboard, text) {
            eprintln!("{CLI}: {error}");
        }
    }

    /// A copy whose text another thread brings, and where it goes.
    pub(crate) fn copy_on_its_way(&self) -> (crate::copies::Copying, Clipboard) {
        (self.copies.start(), self.clipboard.clone())
    }

    #[cfg(test)]
    pub(crate) fn copied(&self) -> Option<String> {
        self.clipboard.get_text().ok().flatten()
    }

    /// Lists the folders that match `text`, off this thread.
    pub fn list(&self, text: String) {
        self.lists.ask(ListQuery {
            text,
            inside: false,
        });
    }

    /// Lists the direct child folders inside `path`, off this thread, tagging
    /// the answer with `path` so the dialog displays subfolders immediately.
    pub fn list_inside(&self, path: String) {
        self.lists.ask(ListQuery {
            text: path,
            inside: true,
        });
    }

    /// Looks at the folder `text` names, off this thread.
    pub fn check(&self, text: String) {
        self.checks.ask(text);
    }

    /// Opens the native folder chooser on a detached background thread.
    /// Guarded so double-clicking `Browse…` never opens two panels at once.
    pub fn pick_folder(&self, initial_dir: Option<PathBuf>) {
        if self
            .picking
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let picking = Arc::clone(&self.picking);
        let picker = Arc::clone(&self.pick_folder_fn);
        let answered = self.answered.clone();
        std::thread::spawn(move || {
            struct Reset(Arc<AtomicBool>);
            impl Drop for Reset {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _reset = Reset(picking);
            if let Some(path) = picker(initial_dir) {
                answered.send(Answer::Picked(path));
            }
        });
    }

    pub fn viewport(&self) -> (f32, f32) {
        self.viewport.get()
    }

    /// Returns true when the size is another one.
    pub fn set_viewport(&self, width: f32, height: f32) {
        self.viewport.set((width, height));
        // Surface does not know where the pointer is until it moves again.
        for live in self.all_live() {
            live.forget_held();
        }
    }

    /// Gives the keyboard to the node `id`.
    pub fn focus_node(&self, id: &str) {
        if let Some(queue) = &*self.queue.borrow() {
            queue.focus(id);
        }
    }

    /// Selects the first `bytes` of the text of node `id`, with the caret at
    /// the start, which the field then shows.
    pub(crate) fn select_text(&self, id: &str, bytes: usize) {
        self.set_selection(id, bytes, 0);
    }

    pub(crate) fn set_selection(&self, id: &str, anchor: usize, cursor: usize) {
        if let Some(queue) = &*self.queue.borrow() {
            queue.set_text_selection(id, anchor, cursor);
        }
    }

    /// Moves the text caret of node `id` to the end of its value.
    pub fn move_caret_to_end(&self, id: &str) {
        if let Some(queue) = &*self.queue.borrow() {
            queue.move_caret_to_end(id);
        }
    }

    /// Scrolls node `id` into view within its scroll container.
    #[allow(dead_code)]
    pub fn reveal_node(&self, id: &str) {
        if let Some(queue) = &*self.queue.borrow() {
            queue.reveal(id);
        }
    }

    /// Scrolls `container` so `child` is brought into view.
    pub fn scroll_to_child_top(&self, container: &str, child: &str) {
        if let Some(queue) = &*self.queue.borrow() {
            queue.scroll_to_child_top(container, child, 0.);
        }
    }

    pub fn tab(&self, id: SessionId) -> Option<Tab> {
        self.tabs.borrow().get(&id).cloned()
    }

    pub(crate) fn is_tty(&self, id: SessionId) -> bool {
        self.tty_jobs.borrow().contains_key(&id)
    }

    pub(crate) fn check_control_access(&self, id: SessionId) -> Result<(), String> {
        if self.is_tty(id) {
            return Err("temporary TTY input and output are private".into());
        }
        Ok(())
    }

    pub fn live(&self, id: SessionId) -> Option<Rc<Live>> {
        match self.tab(id)? {
            Tab::Running { live, .. } => Some(live),
            Tab::Failed(_) => None,
        }
    }

    /// The terminal of the tab `tab_id`, when its shell is there.
    pub(crate) fn live_of_tab(&self, tab_id: &str) -> Option<Rc<Live>> {
        let ids = self.tab_ids.borrow();
        let mut of_tab = ids.iter().filter(|(_, tab)| *tab == tab_id);
        of_tab.find_map(|(id, _)| self.live(*id))
    }

    fn all_live(&self) -> Vec<Rc<Live>> {
        self.tabs
            .borrow()
            .values()
            .filter_map(|tab| match tab {
                Tab::Running { live, .. } => Some(Rc::clone(live)),
                Tab::Failed(_) => None,
            })
            .collect()
    }

    fn all_parked_live(&self) -> Vec<Rc<Live>> {
        self.parked
            .borrow()
            .values()
            .filter_map(|(tab, _)| match tab {
                Tab::Running { live, .. } => Some(Rc::clone(live)),
                Tab::Failed(_) => None,
            })
            .collect()
    }

    pub fn attach(&self, queue: Queue<Action>) {
        for live in self.all_live() {
            live.attach(queue.clone());
        }
        for live in self.all_parked_live() {
            live.attach(queue.clone());
        }
        *self.queue.borrow_mut() = Some(queue);
    }

    /// Gives the keyboard to the terminal of `id`, if it has one. Without an
    /// `id` the shown tab has no shell: a new one takes the keys all the same.
    pub fn focus(&self, id: Option<SessionId>) {
        if self.background_request.get() {
            return;
        }
        self.start_has_keyboard.set(id.is_none());
        let Some(id) = id else {
            self.focus_node(crate::typed_ahead::FIELD);
            return;
        };
        if let Some(live) = self.live(id) {
            live.focus();
        }
    }

    /// Returns keyboard focus to terminal `id` after leaving an ask panel via `key`,
    /// ignoring any trailing auto-repeats of that same held key.
    pub(crate) fn focus_after_key(&self, id: SessionId, key: crate::live::RepeatKey) {
        if self.background_request.get() {
            return;
        }
        if let Some(live) = self.live(id) {
            live.ignore_next_key_repeat(key);
        }
        self.focus(Some(id));
    }

    /// Says which session the window shows.
    pub fn show(&self, visible: Option<SessionId>) {
        if self.background_request.get() {
            return;
        }
        if let Some(sampler) = &self.sys_metrics {
            sampler.set_shown(visible);
        }
        let shown = visible.and_then(|id| self.live(id));
        for live in self.all_live() {
            live.set_visible(shown.as_ref().is_some_and(|shown| Rc::ptr_eq(shown, &live)));
        }
    }

    /// The terminal of `id` is not in the view, or something covers it.
    pub(crate) fn forget_held(&self, id: Option<SessionId>) {
        if let Some(live) = id.and_then(|id| self.live(id)) {
            live.forget_held();
        }
    }

    /// The fit of a grid. Returns true when the view must be built again.
    pub fn fit(&self, node: &str, fit: CellGridFit) -> bool {
        self.all_live()
            .iter()
            .find(|live| live.grid_id() == node)
            .is_some_and(|live| live.fit(fit))
    }

    /// Updates the terminal font size for all live and future sessions.
    pub fn set_font_size(&self, size: f32) {
        self.font_size.set(size);
        for live in self.all_live() {
            live.set_font_size(size);
        }
    }

    /// Ends the program of `id` and forgets the session (active or parked).
    pub fn close(&self, id: SessionId) {
        self.hard_close(id);
    }

    /// Immediately terminates `id` whether it is active in `tabs` or parked in
    /// the soft-close pool.
    pub fn hard_close(&self, id: SessionId) {
        self.invalidate_mail_session(id);
        self.tty_jobs.borrow_mut().remove(&id);
        self.tab_ids.borrow_mut().remove(&id);
        let active = self.tabs.borrow_mut().remove(&id);
        let parked = self.parked.borrow_mut().remove(&id).map(|(tab, _)| tab);
        self.sync_sys_roots();
        for tab in active.into_iter().chain(parked) {
            if let Tab::Running { live, .. } = tab {
                self.end(live);
            }
        }
    }

    /// Moves a running tab from `tabs` into `parked` for `undo_grace` without
    /// terminating its PTY. Returns `true` if the tab was parked alive, or
    /// `false` if `undo_grace` is zero, the tab already exited, or it was not
    /// running (in which case it is cleaned up immediately).
    pub fn park(&self, id: SessionId) -> bool {
        self.invalidate_mail_session(id);
        if self.undo_grace.get().is_zero() {
            self.hard_close(id);
            return false;
        }
        let tab = self.tabs.borrow_mut().remove(&id);
        match tab {
            Some(Tab::Running { live, fallback }) => {
                if live.exit().is_some() {
                    self.sync_sys_roots();
                    self.end(live);
                    return false;
                }
                // Not typed later into a tab that the user has closed.
                live.transport().drop_input();
                live.set_visible(false);
                self.parked
                    .borrow_mut()
                    .insert(id, (Tab::Running { live, fallback }, Instant::now()));
                self.sync_sys_roots();
                true
            }
            Some(Tab::Failed(_)) | None => {
                self.sync_sys_roots();
                false
            }
        }
    }

    /// Attempts to revive a soft-closed tab from `parked` back into `tabs`.
    /// Returns `true` when the live PTY was still within `undo_grace` and
    /// running; otherwise ends any expired PTY and returns `false`.
    pub fn revive(&self, id: SessionId) -> bool {
        let entry = self.parked.borrow_mut().remove(&id);
        let Some((tab, closed_at)) = entry else {
            return false;
        };
        let expired = Instant::now().saturating_duration_since(closed_at) > self.undo_grace.get();
        match tab {
            Tab::Running { live, fallback } => {
                if expired || live.exit().is_some() {
                    self.end(live);
                    return false;
                }
                live.set_font_size(self.font_size.get());
                if let Some(queue) = &*self.queue.borrow() {
                    live.attach(queue.clone());
                }
                live.set_visible(true);
                live.refresh();
                self.tabs
                    .borrow_mut()
                    .insert(id, Tab::Running { live, fallback });
                self.sync_sys_roots();
                true
            }
            Tab::Failed(_) => false,
        }
    }

    /// Reaps any parked sessions past `undo_grace` (or already exited), ending
    /// their PTYs and returning their reaped IDs.
    pub fn reap_expired_parked(&self, now: Instant) -> Vec<SessionId> {
        let grace = self.undo_grace.get();
        let expired_ids: Vec<SessionId> = self
            .parked
            .borrow()
            .iter()
            .filter_map(|(&id, (tab, closed_at))| {
                let past_grace = now.saturating_duration_since(*closed_at) > grace;
                let exited = match tab {
                    Tab::Running { live, .. } => live.exit().is_some(),
                    Tab::Failed(_) => true,
                };
                (past_grace || exited).then_some(id)
            })
            .collect();
        if expired_ids.is_empty() {
            return expired_ids;
        }
        let mut to_end = Vec::with_capacity(expired_ids.len());
        {
            let mut parked = self.parked.borrow_mut();
            for &id in &expired_ids {
                if let Some((Tab::Running { live, .. }, _)) = parked.remove(&id) {
                    to_end.push(live);
                }
            }
        }
        for live in to_end {
            self.end(live);
        }
        expired_ids
    }

    /// Returns whether `id` is currently parked alive and revivable within
    /// `undo_grace`.
    pub fn is_parked(&self, id: SessionId) -> bool {
        let grace = self.undo_grace.get();
        let now = Instant::now();
        self.parked
            .borrow()
            .get(&id)
            .is_some_and(|(tab, closed_at)| {
                now.saturating_duration_since(*closed_at) <= grace
                    && matches!(tab, Tab::Running { live, .. } if live.exit().is_none())
            })
    }
}

#[cfg(test)]
#[path = "other_rustermd_tests.rs"]
mod other_rustermd;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home::Alone;

    /// (#422) A tab that opens gets the hook of `agy` written again and offered,
    /// and is kept unmarked when the settings of Claude turn hooks off.
    #[test]
    fn a_new_tab_gets_the_start_hook_and_respects_the_settings() {
        let root = std::env::temp_dir().join(format!("rt-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("Library/Application Support/rusterm");
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let settings = home.join(".claude/settings.json");
        let project = root.join("project");
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        let apply = |on| {
            let setup = ClaudeSetup {
                data: data.clone(),
                folders: Some(crate::context_usage::Folders {
                    data: data.clone(),
                    home: home.clone(),
                }),
                on,
                since: SystemTime::now(),
            };
            let mut options = crate::terminal::SpawnOptions::new("/bin/sh", &project);
            setup.apply(&mut options, "tab", &crate::profiles::Binding::default());
            options
        };
        let has = |options: &crate::terminal::SpawnOptions, name: &str| {
            options.env.iter().any(|(k, _)| k == name)
        };
        let hook = data.join("agent-start/agy/.agents/hooks.json");

        let on = apply(true);
        assert!(has(&on, crate::start_hook::ARGS) && hook.is_file());
        assert!(data.join("claude-plugin/hooks/hooks.json").is_file());
        assert!(!has(&on, crate::start_hook::MARK), "rustermd marks it");

        std::fs::write(&hook, "changed by an agent").unwrap();
        std::fs::write(&settings, r#"{"disableAllHooks":true}"#).unwrap();
        let blocked = apply(true);
        assert_ne!(
            std::fs::read_to_string(&hook).unwrap(),
            "changed by an agent"
        );
        assert!(has(&blocked, crate::start_hook::MARK));

        // Also the settings of the project that the tab opens in.
        std::fs::remove_file(&settings).unwrap();
        for name in ["settings.json", "settings.local.json"] {
            let file = project.join(".claude").join(name);
            std::fs::write(&file, r#"{"disableAllHooks":true}"#).unwrap();
            assert!(has(&apply(true), crate::start_hook::MARK), "{name}");
            std::fs::remove_file(file).unwrap();
        }
        assert!(!has(&apply(true), crate::start_hook::MARK));

        let off = apply(false);
        assert!(!has(&off, crate::start_hook::ARGS));
        assert!(off.env_remove.iter().any(|k| k == crate::start_hook::ARGS));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parse_picked_path_strips_newlines_and_trailing_slashes() {
        assert_eq!(
            parse_picked_path("/Users/me/repos/rusterm/\n"),
            Some(PathBuf::from("/Users/me/repos/rusterm"))
        );
        assert_eq!(
            parse_picked_path("/Users/me/my folder 'a' \"b\"/\r\n"),
            Some(PathBuf::from("/Users/me/my folder 'a' \"b\""))
        );
        assert_eq!(parse_picked_path("/\n"), Some(PathBuf::from("/")));
        assert_eq!(parse_picked_path("///\n"), Some(PathBuf::from("/")));
        assert_eq!(parse_picked_path("\n"), None);
        assert_eq!(parse_picked_path(""), None);
    }

    /// Item 13: closing a tab forgets its tab id, so the map does not grow.
    #[test]
    fn closing_a_tab_forgets_its_tab_id() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let ran = Arc::new(AtomicBool::new(false));
        let ran_in = Arc::clone(&ran);
        let (wake_tx, _wake_rx) = std::sync::mpsc::channel::<()>();
        let _app = weave_desktop::WeaveApp::new(
            move || {
                let _ = wake_tx.send(());
            },
            move |cx| {
                let (woken_tx, _woken_rx) = cx.channel::<SessionId>();
                let (answered_tx, _answered_rx) = cx.channel::<Answer>();
                let (telem_tx, _telem_rx) = cx.channel::<TelemetrySnapshot>();
                let (sys_tx, _sys_rx) = cx.channel::<SystemMetrics>();
                let before_read: BeforeRead = Arc::new(|_, _| {});
                let sessions = Sessions::new(
                    || {
                        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp")
                            .env("PATH", "/usr/bin:/bin");
                        opts.alone();
                        Ok(Launch {
                            options: opts,
                            fallback: false,
                        })
                    },
                    Clipboard::memory(),
                    woken_tx,
                    answered_tx,
                    telem_tx,
                    sys_tx,
                    before_read,
                );
                let session = sessions.open(Some(Path::new("/tmp")), Some("ws"));
                let id = session.live.expect("live id");
                assert!(sessions.tab_ids.borrow().contains_key(&id));
                sessions.close(id);
                assert!(!sessions.tab_ids.borrow().contains_key(&id));
                ran_in.store(true, Ordering::SeqCst);
                move || surface_app::View::new(surface::Node::new(surface::Role::Group, "test"))
            },
        );
        assert!(ran.load(Ordering::SeqCst), "the window closure did not run");
    }

    /// The sampler of a window goes by what macOS says of that window (#453).
    #[test]
    fn the_sampler_hears_whether_the_window_is_seen() {
        let seen = crate::seen::Seen::default();
        crate::seen::tell_next_window(&seen);
        let heard = Arc::new(AtomicBool::new(false));
        let ran_in = Arc::clone(&heard);
        let told = seen.clone();
        let _app = weave_desktop::WeaveApp::new(
            || {},
            move |cx| {
                let (woken_tx, _woken_rx) = cx.channel::<SessionId>();
                let (answered_tx, _answered_rx) = cx.channel::<Answer>();
                let (telem_tx, _telem_rx) = cx.channel::<TelemetrySnapshot>();
                let (sys_tx, _sys_rx) = cx.channel::<SystemMetrics>();
                let sessions = Sessions::new(
                    || Err("no tab is started".into()),
                    Clipboard::memory(),
                    woken_tx,
                    answered_tx,
                    telem_tx,
                    sys_tx,
                    Arc::new(|_, _| {}),
                );
                let sampler = sessions.sys_metrics.as_ref().expect("a sampler");
                assert!(sampler.is_seen());
                told.set(false);
                assert!(!sampler.is_seen());
                ran_in.store(true, Ordering::SeqCst);
                move || surface_app::View::new(surface::Node::new(surface::Role::Group, "test"))
            },
        );
        assert!(
            heard.load(Ordering::SeqCst),
            "the window closure did not run"
        );
        // The window takes it, as `of_this_window` does.
        crate::seen::of_this_window();
    }

    /// #298: a tab is closed and opened again while its first start still
    /// waits for the disk. The record that the second shell has written by the
    /// time the first start reads the disk stays.
    #[test]
    fn a_late_start_leaves_the_record_of_a_newer_shell() {
        use crate::context_usage::{read_record, write_record, Record};
        use std::time::{Duration, SystemTime};

        let data = std::env::temp_dir().join(format!("rt-late-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).unwrap();
        let sock = PathBuf::from(format!("/tmp/hg-late-record-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let state = Arc::new(crate::daemon::DaemonState::new());
        let server =
            crate::daemon::DaemonServer::start_with_state(&sock, state).expect("daemon start");
        let client = DaemonClient::connect(&sock).expect("daemon connect");
        crate::restart_window::set_test_dir(Some(data.clone()));

        let _app = weave_desktop::WeaveApp::new(|| {}, {
            let data = data.clone();
            move |cx| {
                let (woken_tx, _) = cx.channel::<SessionId>();
                let (answered_tx, _) = cx.channel::<Answer>();
                let (telem_tx, _) = cx.channel::<TelemetrySnapshot>();
                let (sys_tx, _) = cx.channel::<SystemMetrics>();
                let sessions = Sessions::new_with_daemon(
                    || {
                        Ok(Launch {
                            options: crate::terminal::SpawnOptions::new("/bin/sh", "/tmp"),
                            fallback: false,
                        })
                    },
                    Clipboard::memory(),
                    woken_tx,
                    answered_tx,
                    telem_tx,
                    sys_tx,
                    Arc::new(|_, _| {}),
                    Some((Arc::new(client), std::process::id())),
                );
                let tab = crate::tab_id::new();
                let record = Record::from_status(br#"{"session_id":"s"}"#, 0).unwrap();
                let written = |at: SystemTime| {
                    write_record(&data, &tab, &record).unwrap();
                    let file = data.join("context").join(format!("{tab}.json"));
                    let file = std::fs::File::options().write(true).open(file).unwrap();
                    file.set_modified(at).unwrap();
                };
                let start = || {
                    sessions
                        .asker(&tab, "ws", &crate::profiles::Binding::default())
                        .expect("a rustermd")
                };

                written(SystemTime::now() - Duration::from_secs(60));
                start().ready().map(drop).expect("ready");
                assert_eq!(read_record(&data, &tab), None, "of an earlier shell");

                let late = start();
                written(SystemTime::now());
                late.ready().map(drop).expect("ready");
                assert!(read_record(&data, &tab).is_some(), "of a newer shell");

                move || surface_app::View::new(surface::Node::new(surface::Role::Group, "test"))
            }
        });
        crate::restart_window::set_test_dir(None);
        drop(server);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn daemon_backed_sessions_handles_pushes_controls_park_and_reveal() {
        let sock = PathBuf::from(format!("/tmp/hg-sess-cov-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let state = Arc::new(crate::daemon::DaemonState::new());
        let server = crate::daemon::DaemonServer::start_with_state(&sock, Arc::clone(&state))
            .expect("daemon start");
        let client = DaemonClient::connect(&sock).expect("daemon connect");

        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
        let state_in = Arc::clone(&state);
        let _app = weave_desktop::WeaveApp::new(
            move || {
                let _ = wake_tx.send(());
            },
            move |cx| {
                let (woken_tx, _woken_rx) = cx.channel::<SessionId>();
                let (answered_tx, _answered_rx) = cx.channel::<Answer>();
                let (telem_tx, _telem_rx) = cx.channel::<TelemetrySnapshot>();
                let (sys_tx, _sys_rx) = cx.channel::<SystemMetrics>();
                let before_read: BeforeRead = Arc::new(|_, _| {});
                let sessions = Sessions::new_with_daemon(
                    || {
                        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp")
                            .env("PATH", "/usr/bin:/bin");
                        opts.alone();
                        Ok(Launch {
                            options: opts,
                            fallback: false,
                        })
                    },
                    Clipboard::memory(),
                    woken_tx,
                    answered_tx,
                    telem_tx,
                    sys_tx,
                    before_read,
                    Some((Arc::new(client), std::process::id())),
                );

                // Open a session, verify controls & reveal_node (no queue attached).
                let session = sessions.open(Some(Path::new("/tmp")), Some("ws"));
                let id = session.live.expect("live id");
                sessions.reveal_node("tab-0");
                sessions.set_telemetry_open(true);
                sessions.set_gate(6);
                sessions.set_debug("0", true);
                sessions.reset_stats();
                sessions.set_telemetry_open(false);
                sessions.sync_auto_nudge(true, vec![(id, true)]);

                // Trigger DaemonPush::AutoNudgeFired from daemon -> arrives in Sessions notice map.
                // It is lost until the window has subscribed.
                let deadline = Instant::now() + Duration::from_secs(20);
                while !state_in.has_subscriber() {
                    assert!(Instant::now() < deadline, "no subscription");
                    std::thread::sleep(Duration::from_millis(5));
                }
                state_in.notify_auto_nudge_fired(id, "test_reason".into(), 500);
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut got_notice = None;
                while Instant::now() < deadline {
                    let _ = wake_rx.recv_timeout(Duration::from_millis(20));
                    if let Some(n) = sessions.take_auto_nudge_notice(id) {
                        got_notice = Some(n);
                        break;
                    }
                }
                let notice = got_notice.expect("expected auto-nudge notice");
                assert_eq!(notice.reason, "test_reason");
                assert_eq!(notice.debounce_ms, 500);

                // Park then force-close parked session (exercises parked removal path in `close`).
                assert!(sessions.park(id));
                assert!(sessions.is_parked(id));
                sessions.close(id);
                assert!(!sessions.is_parked(id));

                // Also test non-daemon Sessions launching a fake `rush` symlink to exercise
                // local `ensure_rush_bridge` and bridge telemetry control methods.
                let fake_dir = PathBuf::from(format!("/tmp/hg-sess-rush-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&fake_dir);
                std::fs::create_dir_all(&fake_dir).unwrap();
                let fake_rush = fake_dir.join("rush");
                std::os::unix::fs::symlink("/bin/sh", &fake_rush).unwrap();
                let (w2, _) = cx.channel::<SessionId>();
                let (a2, _) = cx.channel::<Answer>();
                let (t2, _) = cx.channel::<TelemetrySnapshot>();
                let (s2, _) = cx.channel::<SystemMetrics>();
                let mut local_sessions = Sessions::new(
                    move || {
                        let mut opts = crate::terminal::SpawnOptions::new(&fake_rush, "/tmp")
                            .args(["-c", "echo ok; read x"])
                            .env("PATH", "/usr/bin:/bin");
                        opts.alone();
                        Ok(Launch {
                            options: opts,
                            fallback: false,
                        })
                    },
                    Clipboard::memory(),
                    w2,
                    a2,
                    t2,
                    s2,
                    Arc::new(|_, _| {}),
                );
                local_sessions.rush_dirs =
                    Some(rush_bridge::RushDirs::under(fake_dir.join("runtime")));
                let rush_tab = local_sessions.open(Some(Path::new("/tmp")), Some("ws-local"));
                rush_bridge::assert_test_shims(&fake_dir.join("runtime"), &fake_dir.join("rush"));
                local_sessions.set_telemetry_open(true);
                local_sessions.set_gate(4);
                local_sessions.set_debug("0", true);
                local_sessions.reset_stats();
                local_sessions.set_telemetry_open(false);
                if let Some(rid) = rush_tab.live {
                    local_sessions.close(rid);
                }
                drop(local_sessions);
                let _ = std::fs::remove_dir_all(&fake_dir);

                move || surface_app::View::new(surface::Node::new(surface::Role::Group, "test"))
            },
        );

        drop(server);
        let _ = std::fs::remove_file(&sock);
    }

    /// Polls the tab until its Claude session is `want`, asking the window's
    /// way: each look is a sync on wake. Gives up after five seconds.
    fn wait_for_claude(
        sessions: &Sessions,
        id: SessionId,
        want: Option<crate::claude_session::ClaudeSessionInfo>,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            sessions.sync_claude(id);
            let got = sessions.live(id).and_then(|live| live.claude_session());
            if got == want {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn daemon_tabs_detect_their_claude_session_under_the_shell() {
        use crate::claude_session::ClaudeSessionInfo;

        let base = PathBuf::from(format!("/tmp/hg-sess-claude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let claude_dir = base.join("sessions");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let sock = base.join("rustermd.sock");
        let state = Arc::new(crate::daemon::DaemonState::new());
        let server = crate::daemon::DaemonServer::start_with_state(&sock, Arc::clone(&state))
            .expect("daemon start");
        let client = DaemonClient::connect(&sock).expect("daemon connect");
        let sock_again = sock.clone();

        let (wake_tx, _wake_rx) = std::sync::mpsc::channel::<()>();
        let _app = weave_desktop::WeaveApp::new(
            move || {
                let _ = wake_tx.send(());
            },
            move |cx| {
                let (woken_tx, _woken_rx) = cx.channel::<SessionId>();
                let (answered_tx, _answered_rx) = cx.channel::<Answer>();
                let (telem_tx, _telem_rx) = cx.channel::<TelemetrySnapshot>();
                let (sys_tx, _sys_rx) = cx.channel::<SystemMetrics>();
                let before_read: BeforeRead = Arc::new(|_, _| {});
                let sessions = Sessions::new_with_daemon(
                    || {
                        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp")
                            .env("PATH", "/usr/bin:/bin");
                        opts.alone();
                        Ok(Launch {
                            options: opts,
                            fallback: false,
                        })
                    },
                    Clipboard::memory(),
                    woken_tx,
                    answered_tx,
                    telem_tx,
                    sys_tx,
                    Arc::clone(&before_read),
                    Some((Arc::new(client), std::process::id())),
                );
                sessions.set_claude_sessions_dir(claude_dir.clone());

                // Two tabs in the same folder, one of them hidden.
                let first = sessions
                    .open(Some(Path::new("/tmp")), Some("ws"))
                    .live
                    .expect("first id");
                let second = sessions
                    .open(Some(Path::new("/tmp")), Some("ws"))
                    .live
                    .expect("second id");
                sessions.live(first).expect("first live").set_visible(false);
                // Each can ask the window to draw, also with no output.
                assert!(sessions.live(first).expect("first live").has_waker());
                let shell = |id: SessionId| {
                    sessions
                        .live(id)
                        .and_then(|live| live.pid())
                        .expect("shell pid")
                };
                let (first_pid, second_pid) = (shell(first), shell(second));

                // Claude starts in each shell: its session file is under the shell.
                let first_claude = ClaudeSessionInfo {
                    id: "11111111-aaaa-4bbb-8ccc-000000000001".to_owned(),
                    name: Some("first".to_owned()),
                    resumed: None,
                    derived: false,
                };
                let second_claude = ClaudeSessionInfo {
                    id: "22222222-aaaa-4bbb-8ccc-000000000002".to_owned(),
                    name: None,
                    resumed: None,
                    derived: false,
                };
                std::fs::write(
                    claude_dir.join(format!("{first_pid}.json")),
                    br#"{"sessionId":"11111111-aaaa-4bbb-8ccc-000000000001","name":"first"}"#,
                )
                .unwrap();
                std::fs::write(
                    claude_dir.join(format!("{second_pid}.json")),
                    br#"{"sessionId":"22222222-aaaa-4bbb-8ccc-000000000002"}"#,
                )
                .unwrap();
                assert!(
                    wait_for_claude(&sessions, first, Some(first_claude.clone())),
                    "the hidden tab does not know its Claude session"
                );
                assert!(
                    wait_for_claude(&sessions, second, Some(second_claude.clone())),
                    "the second tab does not know its own Claude session"
                );
                assert!(
                    !sessions
                        .claude_scan
                        .as_ref()
                        .unwrap()
                        .scanner()
                        .scanned_here(),
                    "a wake scanned on the thread of the window"
                );

                // Ending Claude in the first tab clears its id; the other stays.
                std::fs::remove_file(claude_dir.join(format!("{first_pid}.json"))).unwrap();
                assert!(
                    wait_for_claude(&sessions, first, None),
                    "the id of an ended Claude session is kept"
                );
                assert_eq!(
                    sessions.live(second).and_then(|l| l.claude_session()),
                    Some(second_claude.clone())
                );

                // The window starts again and attaches the tab that is still running.
                let again_client = DaemonClient::connect(&sock_again).expect("second connect");
                let status = again_client.status().expect("daemon status");
                let info = status
                    .sessions
                    .iter()
                    .find(|s| s.id == second)
                    .expect("the open tab is listed by the daemon");
                let (w2, _) = cx.channel::<SessionId>();
                let (a2, _) = cx.channel::<Answer>();
                let (t2, _) = cx.channel::<TelemetrySnapshot>();
                let (s2, _) = cx.channel::<SystemMetrics>();
                let again = Sessions::new_with_daemon(
                    || Err("no new session".to_owned()),
                    Clipboard::memory(),
                    w2,
                    a2,
                    t2,
                    s2,
                    before_read,
                    Some((Arc::new(again_client), std::process::id())),
                );
                again.set_claude_sessions_dir(claude_dir.clone());
                let _attached = again.attach_existing(info);
                assert!(
                    wait_for_claude(&again, second, Some(second_claude)),
                    "an attached tab does not know its Claude session"
                );

                sessions.close(first);
                sessions.close(second);
                move || surface_app::View::new(surface::Node::new(surface::Role::Group, "test"))
            },
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&base);
    }
    #[test]
    fn stopping_the_daemon_keeps_the_claude_ids_of_its_tabs() {
        let base = PathBuf::from(format!("/tmp/hg-sess-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let claude_dir = base.join("sessions");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let sock = base.join("rustermd.sock");
        let state = Arc::new(crate::daemon::DaemonState::new());
        let server = crate::daemon::DaemonServer::start_with_state(&sock, Arc::clone(&state))
            .expect("daemon start");
        let client = DaemonClient::connect(&sock).expect("daemon connect");

        let (wake_tx, _wake_rx) = std::sync::mpsc::channel::<()>();
        let _app = weave_desktop::WeaveApp::new(
            move || {
                let _ = wake_tx.send(());
            },
            move |cx| {
                let (woken_tx, _woken_rx) = cx.channel::<SessionId>();
                let (answered_tx, _answered_rx) = cx.channel::<Answer>();
                let (telem_tx, _telem_rx) = cx.channel::<TelemetrySnapshot>();
                let (sys_tx, _sys_rx) = cx.channel::<SystemMetrics>();
                let before_read: BeforeRead = Arc::new(|_, _| {});
                let sessions = Sessions::new_with_daemon(
                    || {
                        let mut opts = crate::terminal::SpawnOptions::new("/bin/sh", "/tmp")
                            .env("PATH", "/usr/bin:/bin");
                        opts.alone();
                        Ok(Launch {
                            options: opts,
                            fallback: false,
                        })
                    },
                    Clipboard::memory(),
                    woken_tx,
                    answered_tx,
                    telem_tx,
                    sys_tx,
                    before_read,
                    Some((Arc::new(client), std::process::id())),
                );
                sessions.set_claude_sessions_dir(claude_dir.clone());
                let id = sessions
                    .open(Some(Path::new("/tmp")), Some("ws"))
                    .live
                    .expect("live id");
                let pid = sessions.live(id).and_then(|l| l.pid()).expect("shell pid");
                let file = claude_dir.join(format!("{pid}.json"));
                std::fs::write(
                    &file,
                    br#"{"sessionId":"33333333-aaaa-4bbb-8ccc-000000000003"}"#,
                )
                .unwrap();
                assert!(
                    wait_for_claude(
                        &sessions,
                        id,
                        Some(crate::claude_session::ClaudeSessionInfo {
                            id: "33333333-aaaa-4bbb-8ccc-000000000003".to_owned(),
                            name: None,
                            resumed: None,
                            derived: false,
                        }),
                    ),
                    "the tab does not know its Claude session"
                );

                // Stop all: the daemon goes, and Claude's file goes with its shell.
                sessions.shutdown_all();
                let deadline = Instant::now() + Duration::from_secs(5);
                let daemon = sessions.daemon.as_ref().expect("daemon");
                while daemon.client.status().is_ok() {
                    assert!(Instant::now() < deadline, "the daemon did not stop");
                    std::thread::sleep(Duration::from_millis(20));
                }
                std::fs::remove_file(&file).unwrap();
                // Several passes and wakes later, the id is still there.
                let until = Instant::now() + Duration::from_millis(2500);
                while Instant::now() < until {
                    sessions.sync_claude(id);
                    std::thread::sleep(Duration::from_millis(50));
                }
                assert!(
                    sessions.daemon_unreachable(),
                    "the window does not know the daemon is gone"
                );
                assert!(
                    sessions.live(id).and_then(|l| l.claude_session()).is_some(),
                    "stopping the daemon cleared the Claude id"
                );

                move || surface_app::View::new(surface::Node::new(surface::Role::Group, "test"))
            },
        );

        drop(server);
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
#[path = "agy_wiring_tests.rs"]
mod agy_wiring_tests;
